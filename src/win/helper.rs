//! The Helper (formerly qlited.exe), Win32 side: Space on a file in Explorer, the desktop or an Open/Save dialog previews it.
//!
//! Every decision is in `qlite::helper`, and its loop, settle timer, Viewer watch and
//! hand-over are in `qlite::helper::runtime`. This file only implements the runtime's ports:
//! - a low-level keyboard hook runs `hook_wants` (cheap, never blocks, never swallows a key)
//!   and posts the key to the worker thread's inbox;
//! - the worker thread (COM apartment) runs the runtime. Its one wait is a
//!   `WaitForMultipleObjects` on the inbox's event, the watched Viewer's process handle and,
//!   while a file waits for a starting Viewer, the Viewer-ready event. No polling: an idle
//!   Helper is woken by nothing;
//! - the tray icon (`super::tray`) posts menu picks to the same inbox and shows notices;
//! - a message-only window on the hook thread takes the Viewers' pin reports (pinned,
//!   unpinned, pin refused) and posts them to the same inbox.

use std::{
    collections::HashMap,
    fs::File,
    os::windows::{ffi::OsStrExt, io::IntoRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering},
        mpsc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use qlite::file_dialog::{address, item_in_any, Address};
use qlite::debug::{Event as DebugEvent, KeyFocus};
use qlite::documents::theme::Choice;
use qlite::handover::{How, SHOW_PATH};
use super::container::Delivered;
use qlite::launch::{self, Kind, Launch, Plan, Reason, Security};
use qlite::handover::{
    default_app_reply, install_extension_done, InstallExtRequest, SiblingRequest, ViewerExit, ViewerPathRequest,
    DEFAULT_APP_REPLY, HELPER_WINDOW_CLASS, INSTALL_EXTENSION_DONE, PREVIEW_KEY_CHANGED, RAISE_IF_SHOWING,
    SIBLING_EMPTY, SWITCH_SETTINGS_TAB, THEME, TOGGLE_MEDIA_PAUSE, UI_SETTINGS_CHANGED, VIEW, VIEWER_MUTEX,
};
use qlite::helper::intake::{self, Request};
use qlite::helper::runtime::{Apply, Clock, Delivery, Inbox, Log, Logged, Runtime, Shell, Tray, ViewerProcess, Wake};
use qlite::file_managers::{spec, FileManager, Read};
use qlite::helper::{hook_check, keep_from_app, Event, HookCheck, Key, Modifiers, PinCheck, SeenModifiers, Selection, TrayCommand, HELPER_MUTEX};
use qlite::hotkey::Hotkey;
use windows::{
    core::{Interface, GUID, PCWSTR, PWSTR, VARIANT},
    Win32::{
        Foundation::{CloseHandle, BOOL, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM},
        System::{
            Com::*,
            LibraryLoader::GetModuleHandleW,
            Threading::{
                CreateEventW, GetCurrentProcessId, GetExitCodeProcess, OpenProcess, SetEvent, TerminateProcess,
                WaitForMultipleObjects, WaitForSingleObject, INFINITE, PROCESS_DUP_HANDLE,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            },
        },
        UI::{Accessibility::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

use super::{copy_path, debug, file_managers, instance as win_instance, quicklook_pipe, self_watch, tray};

/// The inbox's sending end: the hook thread and the tray post here.
static TX: OnceLock<mpsc::Sender<Event>> = OnceLock::new();
/// The inbox's auto-reset event (a raw HANDLE), set after each send so the worker wakes.
static INBOX_EVENT: OnceLock<isize> = OnceLock::new();
/// The hook thread's message-only window (a raw HWND): Viewers' pin reports arrive there, and
/// the worker asks it to hook or unhook the mouse.
static PIN_WINDOW: OnceLock<isize> = OnceLock::new();
/// The low-level mouse hook (a raw HHOOK; 0 = none), set and read on the hook thread only.
static MOUSE_HOOK: AtomicIsize = AtomicIsize::new(0);
/// The preview key from the settings file ([`Hotkey::pack`]), set before the hook is installed
/// and again whenever the settings window saves.
static PREVIEW_KEY: AtomicU32 = AtomicU32::new(vk_space_packed());
/// `[apps] space_to_app`: plain Space also reaches File Pilot and One Commander.
static SPACE_TO_APP: AtomicBool = AtomicBool::new(false);
/// Whether the Helper is paused from the tray (checked lock-free on the keyboard hook thread).
static HELPER_PAUSED: AtomicBool = AtomicBool::new(false);
/// Cooldown timestamp for the global `Ctrl+Alt+Space` clipboard preview hotkey.
static LAST_CLIPBOARD_HOTKEY: AtomicU64 = AtomicU64::new(0);
const CLIPBOARD_HOTKEY_GAP_MS: u64 = 400;
/// Posted to [`PIN_WINDOW`]: WPARAM 1 hooks the mouse, 0 unhooks it.
const WM_WATCH_CLICKS: u32 = WM_APP + 2;

const fn vk_space_packed() -> u32 {
    qlite::hotkey::vk::SPACE as u32
}

/// The `[keys]` and `[apps]` values the hook and the shell side go by.
fn apply_hook_settings(k: &qlite::settings::HookKeys) {
    PREVIEW_KEY.store(k.preview_key.pack(), Ordering::Relaxed);
    SPACE_TO_APP.store(k.space_to_app, Ordering::Relaxed);
    file_managers::enable(k.apps);
    quicklook_pipe::enable(k.apps.on(FileManager::QuickLookApps), post);
}

/// Reads the user's `settings.toml`, enriches it with in-memory `[runtime]` custom theme
/// colors and active plugin routes, and broadcasts `UI_SETTINGS_CHANGED` to every open Preview.
fn broadcast_ui_settings(custom_theme_override: Option<&str>) {
    let Some(path) = qlite::settings::default_path() else { return };
    let Ok(raw_text) = std::fs::read_to_string(&path) else { return };
    let custom_theme = match custom_theme_override {
        Some(id) => id.to_string(),
        None => qlite::settings::load_text(&raw_text, super::trust::admin_file().text())
            .settings
            .ui
            .custom_theme,
    };
    let enriched = qlite::settings::enrich_handover_text(
        &raw_text,
        &custom_theme,
        qlite::extensions::extensions_dir().as_deref(),
    );
    let payload = Path::new(&enriched);
    for hwnd in open_previews() {
        win_instance::send(hwnd, UI_SETTINGS_CHANGED, Some(payload));
    }
}

/// Synchronously reloads Helper settings and broadcasts enriched `UI_SETTINGS_CHANGED` to
/// every open Preview. Always called off the keyboard hook thread.
fn reload_settings_sync() {
    let loaded = super::load_settings();
    set_sandbox(loaded.settings.sandbox, loaded.settings.container);
    super::container::set_trusted(loaded.settings.trusted_servers.clone());
    let custom_theme = loaded.settings.ui.custom_theme.clone();
    post(Event::SettingsLoaded(loaded));
    broadcast_ui_settings(Some(&custom_theme));
}

/// The settings window saved: read the file again, off the hook thread (a slow profile
/// folder must never hold up a key press). The worker then applies what changed (see
/// `qlite::helper`'s `SettingsLoaded`), and every open Preview receives the fresh enriched
/// `settings.toml` text so live/pinned Viewers update UI layout, theme, and plugins immediately.
fn reload_settings() {
    std::thread::spawn(reload_settings_sync);
}

/// `[security] sandbox`, as last read: Viewers are then started at low integrity.
static SANDBOX: AtomicBool = AtomicBool::new(false);
/// `[security] container`, as last read: Viewers are then started in an AppContainer
/// (`container`), with the sandbox on.
static CONTAINER: AtomicBool = AtomicBool::new(false);

fn set_sandbox(on: bool, container: bool) {
    SANDBOX.store(on, Ordering::Relaxed);
    CONTAINER.store(container, Ordering::Relaxed);
    super::container::reset();
    if on && container {
        super::container::prepare();
    }
}

/// The kind of Viewer to start next, and why.
fn launch_plan() -> Plan {
    launch::plan(Security {
        sandbox: SANDBOX.load(Ordering::Relaxed),
        container: CONTAINER.load(Ordering::Relaxed),
        container_works: super::container::usable(),
    })
}

/// When the last "Look up on VirusTotal" was accepted, in ms of [`Instant`] time since the
/// first one (plus 1, so 0 means never).
static LAST_LOOK_UP: AtomicU64 = AtomicU64::new(0);
/// The least time between two accepted look-ups.
const LOOK_UP_GAP_MS: u64 = 2000;

/// Opens `url` on a thread of its own (starting a browser can be slow), unless one was
/// opened less than [`LOOK_UP_GAP_MS`] ago. On the hook's thread: takes no locks.
fn look_up(url: String) -> bool {
    static START: OnceLock<Instant> = OnceLock::new();
    let now = START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    let last = LAST_LOOK_UP.load(Ordering::Relaxed);
    // A look-up that comes too soon is dropped but answered yes: a no would send the Viewer
    // to open the page itself.
    if (last != 0 && now.saturating_sub(last) < LOOK_UP_GAP_MS) || LAST_LOOK_UP.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return true;
    }
    // ShellExecute needs more than the usual small stack.
    std::thread::Builder::new().name("look-up".into()).stack_size(256 << 10).spawn(move || super::update::open_url(&url)).is_ok()
}

/// Rate-limit cooldowns for shell actions initiated by Viewers.
static LAST_OPEN_EXTERNAL: AtomicU64 = AtomicU64::new(0);
static LAST_REVEAL_EXPLORER: AtomicU64 = AtomicU64::new(0);
static LAST_NAVIGATE_SIBLING: AtomicU64 = AtomicU64::new(0);
static LAST_INSTALL_EXTENSION: AtomicU64 = AtomicU64::new(0);
static LAST_OPEN_SETTINGS: AtomicU64 = AtomicU64::new(0);
/// Prevents stacking multiple Helper-owned plugin install confirmation dialogs simultaneously.
static INSTALL_PROMPT_OPEN: AtomicBool = AtomicBool::new(false);
const SHELL_ACTION_GAP_MS: u64 = 500;
const SIBLING_ACTION_GAP_MS: u64 = 120;

/// Returns `true` if the action may proceed now, or `false` if still within cooldown.
fn take_cooldown(slot: &AtomicU64, gap_ms: u64) -> bool {
    static START: OnceLock<Instant> = OnceLock::new();
    let now = START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    let last = slot.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < gap_ms {
        return false;
    }
    slot.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
}

/// Files and folders this Helper actually started or handed over to each live Viewer PID,
/// used to authorize `OPEN_EXTERNAL` and `REVEAL_EXPLORER` requests and block arbitrary
/// AppContainer / low-integrity path or UNC NTLM probes.
struct TrackedViewer {
    pid: u32,
    /// `PROCESS_SYNCHRONIZE` handle so Windows cannot reuse `pid` while tracked.
    process: isize,
    paths: Vec<PathBuf>,
}

impl TrackedViewer {
    fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(HANDLE(self.process as *mut _), 0) != WAIT_OBJECT_0 }
    }

    fn close(&self) {
        if self.process != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.process as *mut _));
            }
        }
    }
}

static SHOWN_TO_VIEWER: Mutex<Vec<TrackedViewer>> = Mutex::new(Vec::new());
const MAX_TRACKED_VIEWERS: usize = 16;
const MAX_SHOWN_PER_VIEWER: usize = 8;

fn note_viewer_shown(pid: u32, path: &Path) {
    if pid == 0 {
        return;
    }
    let mut table = SHOWN_TO_VIEWER.lock().unwrap_or_else(|e| e.into_inner());
    table.retain(|v| {
        let keep = v.alive();
        if !keep {
            v.close();
        }
        keep
    });
    if let Some(entry) = table.iter_mut().find(|v| v.pid == pid) {
        entry.paths.retain(|p| !qlite::handover::same_file(p, path));
        if entry.paths.len() >= MAX_SHOWN_PER_VIEWER {
            entry.paths.remove(0);
        }
        entry.paths.push(path.to_path_buf());
        return;
    }
    let Ok(h) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        return;
    };
    if table.len() >= MAX_TRACKED_VIEWERS {
        table.remove(0).close();
    }
    table.push(TrackedViewer { pid, process: h.0 as isize, paths: vec![path.to_path_buf()] });
}

fn viewer_shown_paths(pid: u32) -> Vec<PathBuf> {
    let table = SHOWN_TO_VIEWER.lock().unwrap_or_else(|e| e.into_inner());
    table
        .iter()
        .find(|v| v.pid == pid && v.alive())
        .map(|v| v.paths.clone())
        .unwrap_or_default()
}

fn strip_verbatim(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\").or_else(|| s.strip_prefix(r"\\?\unc\")) {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Case-insensitive path prefix containment check (true when `path` equals or lies inside `base`).
fn path_under_ci(path: &Path, base: &Path) -> bool {
    let p_norm = strip_verbatim(path);
    let b_norm = strip_verbatim(base);
    let mut p_it = p_norm.components();
    let mut any = false;
    for b_comp in b_norm.components() {
        let Some(p_comp) = p_it.next() else {
            return false;
        };
        if p_comp.as_os_str().to_string_lossy().to_lowercase()
            != b_comp.as_os_str().to_string_lossy().to_lowercase()
        {
            return false;
        }
        any = true;
    }
    any
}

/// Fast lexical check (zero disk/network I/O; safe on the keyboard hook thread) for files
/// inside AppContainer `AC\Temp` or `LocalLow` writable directories.
fn in_untrusted_temp_lexical(path: &Path) -> bool {
    if let Some(ac_temp) = super::container::temp_folder() {
        if path_under_ci(path, &ac_temp) {
            return true;
        }
    }
    if let Some(low) = super::low_dir() {
        if path_under_ci(path, &low) {
            return true;
        }
        if let Some(local_low) = low.parent() {
            if path_under_ci(path, local_low) {
                return true;
            }
        }
    }
    let norm = strip_verbatim(path);
    let comps: Vec<String> = norm
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    comps.windows(2).any(|w| {
        (w[0] == "ac" && w[1] == "temp") || (w[0] == "appdata" && w[1] == "locallow")
    })
}

/// Full untrusted-temp check (also compares against canonicalized `AC\Temp` / `LocalLow` roots;
/// called on the background worker thread).
fn in_untrusted_temp_full(path: &Path) -> bool {
    if in_untrusted_temp_lexical(path) {
        return true;
    }
    let roots = [
        super::container::temp_folder(),
        super::low_dir(),
        super::low_dir().and_then(|d| d.parent().map(Path::to_path_buf)),
    ];
    for root in roots.into_iter().flatten() {
        if let Ok(canon) = std::fs::canonicalize(&root) {
            if path_under_ci(path, &canon) {
                return true;
            }
        }
    }
    false
}

/// Shared check for `decoder_broker.rs`: true if `path` lies inside an AppContainer `AC\Temp`
/// or `LocalLow` writable directory.
pub(super) fn is_untrusted_temp_path(path: &Path) -> bool {
    in_untrusted_temp_full(path)
}

/// Shared check for `decoder_broker.rs`: true if `path` lies inside QView's ephemeral
/// `%LOCALAPPDATA%\QView\clipboard_preview` staging folder (lexical or canonicalized),
/// preventing edits from overwriting ephemeral clipboard previews.
pub(super) fn is_clipboard_staging_path(path: &Path) -> bool {
    if let Some(dir) = clipboard_preview_dir() {
        if path_under_ci(path, &dir) {
            return true;
        }
        if let Ok(canon) = std::fs::canonicalize(&dir) {
            if path_under_ci(path, &canon) {
                return true;
            }
        }
    }
    false
}

/// Shared per-PID authorization check for `decoder_broker.rs`: true ONLY if `path`
/// (without `ParentDir`) matches or lies under a file or folder this Helper explicitly
/// handed to the live Viewer `pid` in `SHOWN_TO_VIEWER` (never consulting cross-PID
/// entries or global `GIVEN_BY_US`). Pure in-memory / process-handle check (zero disk/SMB I/O).
pub(super) fn is_authorized_viewer_path_for_pid(pid: u32, path: &Path) -> bool {
    if pid == 0 || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    let norm = strip_verbatim(path);
    let text = norm.to_string_lossy();
    let table = SHOWN_TO_VIEWER.lock().unwrap_or_else(|e| e.into_inner());
    table
        .iter()
        .find(|v| v.pid == pid && v.alive())
        .is_some_and(|v| {
            v.paths.iter().any(|shown| {
                let shown_norm = strip_verbatim(shown);
                let shown_text = shown_norm.to_string_lossy();
                qlite::helper::grant::same(&shown_text, &text)
                    || qlite::helper::grant::child_under_dir(&shown_text, &text).is_some()
                    || path_under_ci(&norm, &shown_norm)
            })
        })
}

/// Shared check for `decoder_broker.rs`: true if `path` matches or lies under a file or folder
/// this Helper actually handed to a live Viewer (or recorded in `container::GIVEN_BY_US`),
/// without parent-directory traversal. Pure in-memory / process-handle check (zero disk/SMB I/O).
pub(super) fn is_authorized_viewer_path(path: &Path) -> bool {
    if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    let norm = strip_verbatim(path);
    let text = norm.to_string_lossy();
    if super::container::given_by_us(&text) {
        return true;
    }
    let table = SHOWN_TO_VIEWER.lock().unwrap_or_else(|e| e.into_inner());
    table.iter().filter(|v| v.alive()).any(|v| {
        v.paths.iter().any(|shown| {
            let shown_norm = strip_verbatim(shown);
            let shown_text = shown_norm.to_string_lossy();
            qlite::helper::grant::same(&shown_text, &text)
                || qlite::helper::grant::child_under_dir(&shown_text, &text).is_some()
                || path_under_ci(&norm, &shown_norm)
        })
    })
}

struct PreparedShellAction {
    pid: u32,
    path: PathBuf,
    anchor_file: Option<File>,
    is_contained: bool,
}

/// Synchronous caller & handle-duplication pre-check on `pin_window_proc` (pure kernel/memory
/// operations, zero disk/network I/O). Duplicates any anchor handle before `SendMessageTimeoutW`
/// returns so the Viewer can release its temporary clone immediately without racing the worker.
fn prepare_shell_action(req: &ViewerPathRequest, is_external_open: bool) -> Option<PreparedShellAction> {
    if is_external_open && (intake::is_blocked_external_ext(&req.path) || in_untrusted_temp_lexical(&req.path)) {
        return None;
    }
    let target_hwnd = HWND(req.hwnd as *mut _);
    if req.pid == unsafe { GetCurrentProcessId() } {
        return None;
    }
    if win_instance::our_preview_pid(target_hwnd, Some(req.pid)).is_none() {
        return None;
    }
    unsafe {
        let Ok(viewer) = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, req.pid) else {
            return None;
        };
        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    unsafe {
                        let _ = CloseHandle(self.0);
                    }
                }
            }
        }
        let _guard = HandleGuard(viewer);
        if !win_instance::same_exe(viewer) {
            return None;
        }
        let is_contained = super::container::is_contained_process(viewer);
        if is_contained && req.anchor == 0 {
            return None;
        }
        let anchor_file = if is_contained || req.anchor != 0 {
            Some(super::container::dup_anchor_handle(viewer, req.anchor)?)
        } else {
            None
        };
        Some(PreparedShellAction { pid: req.pid, path: req.path.clone(), anchor_file, is_contained })
    }
}

/// True if `path` matches or lies under one of the paths this Helper explicitly handed to
/// `pid` (or recorded in `GIVEN_BY_US`).
fn authorized_by_helper_history(pid: u32, path: &Path) -> bool {
    let text = path.to_string_lossy();
    if super::container::given_by_us(&text) {
        return true;
    }
    viewer_shown_paths(pid).iter().any(|shown| {
        qlite::helper::grant::same(&shown.to_string_lossy(), &text)
            || qlite::helper::grant::child_under_dir(&shown.to_string_lossy(), &text).is_some()
            || path_under_ci(path, shown)
    })
}

/// Runs on the background thread: verifies anchor/shown-path authorization, reparse-point safety,
/// UNC trust, and (for `OPEN_EXTERNAL`) blocked extension & untrusted-temp checks on the resolved
/// canonical path. Returns the safe plain path to act on, or `None` to refuse.
fn verify_shell_action(action: PreparedShellAction, is_external_open: bool) -> Option<PathBuf> {
    let canonical = if action.is_contained {
        let af = action.anchor_file.as_ref()?;
        let verified = super::container::verify_anchor_file(af, &action.path, true)?;
        let anchor_real = super::container::anchor_final_path(af)?;
        // Require the anchor (or target) to trace back to a file/folder this Helper handed
        // over, blocking AppContainer-created files (e.g. AC\Temp) and unauthorized UNC paths.
        if !authorized_by_helper_history(action.pid, &anchor_real)
            && !authorized_by_helper_history(action.pid, &verified)
            && !authorized_by_helper_history(action.pid, &action.path)
        {
            return None;
        }
        verified
    } else if let Some(af) = action.anchor_file.as_ref() {
        let verified = super::container::verify_anchor_file(af, &action.path, true)?;
        let anchor_real = super::container::anchor_final_path(af)?;
        if !authorized_by_helper_history(action.pid, &anchor_real)
            && !authorized_by_helper_history(action.pid, &verified)
            && !authorized_by_helper_history(action.pid, &action.path)
        {
            return None;
        }
        verified
    } else {
        // Non-AppContainer Viewer with no anchor handle: verify strictly against the Helper's
        // own shown-path history (checking UNC host compatibility BEFORE touching the network).
        let shown_list = viewer_shown_paths(action.pid);
        shown_list
            .iter()
            .find_map(|shown| super::container::verify_plain_under(shown, &action.path, true))
            .or_else(|| {
                if super::container::given_by_us(&action.path.to_string_lossy()) {
                    super::container::verify_plain_under(&action.path, &action.path, true)
                } else {
                    None
                }
            })?
    };

    if is_external_open {
        if intake::is_blocked_external_ext(&canonical)
            || in_untrusted_temp_full(&action.path)
            || in_untrusted_temp_full(&canonical)
        {
            return None;
        }
    }
    Some(canonical)
}

/// Opens `req.path` in its default Windows application on a background thread after verifying
/// caller identity, anchor/shown-path authorization, extension safety, temp-dir blocks, UNC
/// trust, and 500ms cooldown.
fn open_external(req: ViewerPathRequest) -> bool {
    let Some(prepared) = prepare_shell_action(&req, true) else {
        return false;
    };
    // Rate-limit rapid triggers (silently deduplicate as handled, matching `look_up`).
    if !take_cooldown(&LAST_OPEN_EXTERNAL, SHELL_ACTION_GAP_MS) {
        return true;
    }
    std::thread::Builder::new()
        .name("open-external".into())
        .stack_size(256 << 10)
        .spawn(move || {
            let Some(verified) = verify_shell_action(prepared, true) else {
                return;
            };
            let wide: Vec<u16> = verified.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
                let _ = ShellExecuteW(
                    None,
                    windows::core::w!("open"),
                    PCWSTR(wide.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
                if com_ok {
                    CoUninitialize();
                }
            }
        })
        .is_ok()
}

/// Opens Windows Explorer selecting `req.path` using `%SystemRoot%\explorer.exe` on a background
/// thread after verifying caller identity, anchor/shown-path authorization, and UNC trust.
fn reveal_explorer(req: ViewerPathRequest) -> bool {
    let Some(prepared) = prepare_shell_action(&req, false) else {
        return false;
    };
    if !take_cooldown(&LAST_REVEAL_EXPLORER, SHELL_ACTION_GAP_MS) {
        return true;
    }
    std::thread::Builder::new()
        .name("reveal-explorer".into())
        .spawn(move || {
            let Some(verified) = verify_shell_action(prepared, false) else {
                return;
            };
            let text = verified.to_string_lossy();
            if text.contains('"') {
                return;
            }
            let windir = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
            let explorer = Path::new(&windir).join("explorer.exe");
            let _spawning = super::low_spawn::spawn_lock();
            let mut cmd = Command::new(explorer);
            cmd.raw_arg(format!("/select,\"{text}\""));
            let _ = cmd.spawn();
        })
        .is_ok()
}

/// Extension allowlist for `INSTALL_EXTENSION`: strictly `.qview-ext` or `.qview-theme`, no ADS.
fn is_extension_package_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    if text.get(2..).is_some_and(|rest| rest.contains(':')) {
        return false;
    }
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        ext.eq_ignore_ascii_case("qview-ext") || ext.eq_ignore_ascii_case("qview-theme")
    })
}

fn send_install_ext_done(hwnd_raw: isize, pid: u32, ok: bool, msg: &str) {
    let target_hwnd = HWND(hwnd_raw as *mut _);
    if win_instance::our_preview_pid(target_hwnd, Some(pid)).is_none() {
        return;
    }
    let payload = install_extension_done(ok, msg);
    let _ = win_instance::send(target_hwnd, INSTALL_EXTENSION_DONE, Some(Path::new(&payload)));
}

/// Reads an extension package directly from a single already-opened non-reparse handle
/// (capped at `MAX_EXT_ZIP_BYTES`, eliminating any second path re-open TOCTOU).
fn read_verified_ext_bytes(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    };
    let cap = qlite::extensions::MAX_EXT_ZIP_BYTES;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(|e| format!("无法读取扩展文件：{e}"))?;
    let meta = file.metadata().map_err(|e| format!("无法读取扩展文件信息：{e}"))?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 || !meta.is_file() {
        return Err("扩展包为非普通文件或重解析点，已拦截安装".to_string());
    }
    if meta.len() == 0 {
        return Err("扩展包文件为空".to_string());
    }
    if meta.len() > cap as u64 {
        return Err("扩展包超过 32 MB 体积上限".to_string());
    }
    let real = super::container::anchor_final_path(&file)
        .ok_or_else(|| "无法验证扩展包真实路径".to_string())?;
    if !is_extension_package_path(&real) || in_untrusted_temp_full(&real) {
        return Err("扩展包类型或来源不受信任".to_string());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取扩展文件失败：{e}"))?;
    if bytes.is_empty() {
        return Err("扩展包文件为空".to_string());
    }
    if bytes.len() > cap {
        return Err("扩展包超过 32 MB 体积上限".to_string());
    }
    Ok(bytes)
}

/// Helper-owned modal Win32 confirmation gate required before installing any extension package
/// containing executable plugin code (`ExtKind::Plugin` / `ExtKind::Bundle`).
fn confirm_plugin_install(info: &qlite::extensions::PackageInspection) -> bool {
    let m = &info.manifest;
    let (exts, entry) = match m.plugin.as_ref() {
        Some(p) => (
            p.extensions
                .iter()
                .map(|e| format!(".{e}"))
                .collect::<Vec<_>>()
                .join("、"),
            p.entry.as_str(),
        ),
        None => (String::new(), ""),
    };
    let entry_sha = info.entry_sha256_hex.as_deref().unwrap_or(&info.sha256_hex);
    let text = format!(
        "确定要信任并安装此可执行格式插件吗？\n\n\
         扩展名称：{}\n\
         扩展 ID：{}\n\
         声明接管后缀：{}\n\
         插件入口文件：{}\n\
         扩展包 SHA-256：\n{}\n\
         入口文件 SHA-256：\n{}\n\n\
         警告：格式插件在预览上述后缀文件时会作为本机外部程序运行。\
         仅在您完全信任该扩展来源时选择「是」。",
        m.name, m.id, exts, entry, info.sha256_hex, entry_sha
    );
    let wide_text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let style = MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND;
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wide_text.as_ptr()),
            windows::core::w!("QView 插件安装安全确认"),
            style,
        ) == IDYES
    }
}

/// Installs a `.qview-ext` or `.qview-theme` package currently previewed by a verified Viewer:
/// reads bytes from a single non-reparse handle (no TOCTOU), pins against `req.sha256`,
/// displays a Helper-owned modal confirmation dialog whenever executable plugin code is present,
/// applies any theme immediately, broadcasts enriched settings, and replies via [`INSTALL_EXTENSION_DONE`].
fn install_extension(req: InstallExtRequest) -> bool {
    if !is_extension_package_path(&req.path) || in_untrusted_temp_lexical(&req.path) {
        return false;
    }
    let path_req = ViewerPathRequest {
        pid: req.pid,
        hwnd: req.hwnd,
        anchor: req.anchor,
        path: req.path.clone(),
    };
    let Some(prepared) = prepare_shell_action(&path_req, false) else {
        return false;
    };
    let hwnd_raw = req.hwnd;
    if !take_cooldown(&LAST_INSTALL_EXTENSION, SHELL_ACTION_GAP_MS) {
        // Reply asynchronously off the hook thread so the Viewer never hangs on "正在安装..."
        // and never deadlocks against SMTO_BLOCK.
        let pid = prepared.pid;
        return std::thread::Builder::new()
            .name("install-ext-cooldown".into())
            .spawn(move || {
                send_install_ext_done(hwnd_raw, pid, false, "操作过于频繁，请稍后重试");
            })
            .is_ok();
    }
    let expected_sha256 = req.sha256;
    std::thread::Builder::new()
        .name("install-extension".into())
        .stack_size(256 << 10)
        .spawn(move || {
            struct PromptGuard;
            impl Drop for PromptGuard {
                fn drop(&mut self) {
                    INSTALL_PROMPT_OPEN.store(false, Ordering::Release);
                }
            }

            let pid = prepared.pid;
            let raw_path = prepared.path.clone();
            let Some(verified) = verify_shell_action(prepared, false) else {
                send_install_ext_done(hwnd_raw, pid, false, "扩展包路径安全校验未通过");
                return;
            };
            if !is_extension_package_path(&verified)
                || in_untrusted_temp_full(&raw_path)
                || in_untrusted_temp_full(&verified)
            {
                send_install_ext_done(hwnd_raw, pid, false, "扩展包类型或来源不受信任");
                return;
            }
            let bytes = match read_verified_ext_bytes(&verified) {
                Ok(b) => b,
                Err(reason) => {
                    send_install_ext_done(hwnd_raw, pid, false, &reason);
                    return;
                }
            };
            let filename = verified
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("extension")
                .to_string();
            let info = match qlite::extensions::inspect_bytes(&bytes, &filename) {
                Ok(i) => i,
                Err(reason) => {
                    send_install_ext_done(hwnd_raw, pid, false, &reason);
                    return;
                }
            };
            if info.sha256_hex != expected_sha256 {
                send_install_ext_done(
                    hwnd_raw,
                    pid,
                    false,
                    "扩展包校验指纹（SHA-256）不匹配，文件可能已被篡改",
                );
                return;
            }
            // Executable format plugins / bundles require an explicit Helper-owned confirmation dialog.
            // Pure ExtKind::Theme packages have zero executable code and install smoothly in 1 click.
            if info.manifest.kind.has_plugin() {
                if INSTALL_PROMPT_OPEN
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    send_install_ext_done(hwnd_raw, pid, false, "已有插件安装确认窗口正在等待处理");
                    return;
                }
                let _prompt_guard = PromptGuard;
                if !confirm_plugin_install(&info) {
                    send_install_ext_done(hwnd_raw, pid, false, "已取消插件安装");
                    return;
                }
            }
            let Some(ext_root) = qlite::extensions::extensions_dir() else {
                send_install_ext_done(hwnd_raw, pid, false, "无法定位扩展安装目录");
                return;
            };
            match qlite::extensions::install_from_bytes(&ext_root, &bytes, &filename, Some(&expected_sha256)) {
                Ok(ext) => {
                    if ext.manifest.kind.has_theme() {
                        if let Some(settings_path) = qlite::settings::default_path() {
                            let edits = qlite::settings::unlocked(
                                vec![qlite::settings::Edit::Set {
                                    section: "ui",
                                    key: "custom_theme",
                                    value: format!("\"{}\"", ext.manifest.id),
                                }],
                                &super::locked_keys(),
                            );
                            let _ = super::settings_save::locked(|| {
                                qlite::settings::save_edits(&settings_path, &edits)
                            });
                        }
                    }
                    // Reload Helper settings and broadcast enriched UI_SETTINGS_CHANGED before
                    // sending INSTALL_EXTENSION_DONE so open Viewers immediately receive the new
                    // theme colors and plugin routes.
                    reload_settings_sync();
                    let msg = if ext.manifest.kind.has_theme() && ext.manifest.kind.has_plugin() {
                        format!("已安装组合扩展「{}」并应用主题", ext.manifest.name)
                    } else if ext.manifest.kind.has_theme() {
                        format!("已安装并应用主题「{}」", ext.manifest.name)
                    } else {
                        format!("已安装格式插件「{}」", ext.manifest.name)
                    };
                    send_install_ext_done(hwnd_raw, pid, true, &msg);
                }
                Err(reason) => {
                    send_install_ext_done(hwnd_raw, pid, false, &reason);
                }
            }
        })
        .is_ok()
}

/// Windows Explorer-compatible natural case-insensitive filename comparison
/// (`01_` < `2_` < `10_`, deferred leading-zero tie-break matching `StrCmpLogicalW` so
/// `"1_a.png"` < `"01_z.png"` while `"01.png"` < `"1.png"`, arbitrary-length digit runs
/// without integer overflow, mathematically guaranteed strict total order).
pub(super) fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    fn next_token(s: &str) -> Option<(u8, &str, &str)> {
        let first = s.chars().next()?;
        if first.is_ascii_digit() {
            let end = s
                .bytes()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(s.len());
            Some((1, &s[..end], &s[end..]))
        } else {
            let len = first.len_utf8();
            let cat = if first < '0' { 0 } else { 2 };
            Some((cat, &s[..len], &s[len..]))
        }
    }

    let (mut ra, mut rb) = (a, b);
    let mut zero_tie = Ordering::Equal;
    loop {
        match (next_token(ra), next_token(rb)) {
            (None, None) => return zero_tie.then_with(|| a.cmp(b)),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some((ca, ta, na)), Some((cb, tb, nb))) => {
                if ca != cb {
                    return ca.cmp(&cb);
                }
                let ord = if ca == 1 {
                    let sa = ta.trim_start_matches('0');
                    let sb = tb.trim_start_matches('0');
                    let val_ord = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb));
                    if val_ord == Ordering::Equal && zero_tie == Ordering::Equal {
                        zero_tie = tb.len().cmp(&ta.len());
                    }
                    val_ord
                } else {
                    let cha = ta.chars().next().unwrap();
                    let chb = tb.chars().next().unwrap();
                    cha.to_lowercase().cmp(chb.to_lowercase())
                };
                if ord != Ordering::Equal {
                    return ord;
                }
                ra = na;
                rb = nb;
            }
        }
    }
}

fn is_clutter_name(name_lower: &str) -> bool {
    matches!(name_lower, "desktop.ini" | "thumbs.db" | "$recycle.bin")
}

/// Finds the previous (`dir < 0`) or next (`dir >= 0`) visible sibling in `path`'s parent
/// directory using Windows Explorer natural order, skipping hidden/system clutter and symlinks.
/// Absolutizes relative CLI paths (e.g. `qview.exe photo.png`) before enumerating the parent.
pub(super) fn find_sibling(path: &Path, dir: i8) -> Option<PathBuf> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;

    let abs_path = if path.is_absolute() && path.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        strip_verbatim(path)
    } else {
        let joined = std::env::current_dir().ok()?.join(path);
        std::fs::canonicalize(&joined)
            .map(|c| strip_verbatim(&c))
            .unwrap_or(joined)
    };
    let canonical = abs_path.as_path();
    let parent = canonical.parent().filter(|p| !p.as_os_str().is_empty())?;
    let cur_name_lower = canonical.file_name()?.to_string_lossy().to_lowercase();
    let target_is_dir = std::fs::symlink_metadata(canonical).ok()?.is_dir();

    let read_dir = std::fs::read_dir(parent).ok()?;
    let mut entries: Vec<(String, String, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy().into_owned();
        let name_lower = name.to_lowercase();
        let is_current = name_lower == cur_name_lower;
        if !is_current && is_clutter_name(&name_lower) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if !is_current && (ft.is_symlink() || ft.is_dir() != target_is_dir) {
            continue;
        }
        if !is_current {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 {
                continue;
            }
        }
        entries.push((name, name_lower, entry.path()));
    }
    if entries.len() <= 1 {
        return None;
    }
    entries.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    let idx = entries.iter().position(|e| e.1 == cur_name_lower)?;
    let len = entries.len();
    for step in 1..len {
        let cand_idx = if dir < 0 {
            (idx + len - step) % len
        } else {
            (idx + step) % len
        };
        let cand = &entries[cand_idx].2;
        if let Some(verified) = super::container::verify_plain_under(parent, cand, target_is_dir) {
            return Some(verified);
        }
    }
    None
}

/// Switches a verified Viewer window to the previous or next sibling file in its current
/// folder on a background thread (preserving strict AppContainer anchor verification,
/// supporting non-AppContainer CLI/Open-With Viewers verified via `same_exe` + `our_preview_pid`
/// + `verify_plain_file`, keeping `Helper::shown` synced via `Event::ViewerNavigated`, and
/// reporting `SIBLING_EMPTY` when no other sibling exists).
fn navigate_sibling(req: SiblingRequest) -> bool {
    let path_req = ViewerPathRequest {
        pid: req.pid,
        hwnd: req.hwnd,
        anchor: req.anchor,
        path: req.path,
    };
    let Some(prepared) = prepare_shell_action(&path_req, false) else {
        return false;
    };
    if !take_cooldown(&LAST_NAVIGATE_SIBLING, SIBLING_ACTION_GAP_MS) {
        return true;
    }
    let hwnd_raw = req.hwnd;
    let dir = req.dir;
    std::thread::Builder::new()
        .name("navigate-sibling".into())
        .spawn(move || {
            let pid = prepared.pid;
            let is_contained = prepared.is_contained;
            let raw_path = prepared.path.clone();
            let canonical = if is_contained {
                let Some(c) = verify_shell_action(prepared, false) else {
                    return;
                };
                c
            } else {
                match verify_shell_action(prepared, false) {
                    Some(c) => c,
                    None => {
                        // Non-AppContainer Viewer (including CLI/Open-With standalone Viewers):
                        // caller identity (`same_exe` + `our_preview_pid`) was verified in
                        // `prepare_shell_action`; refuse unverified remote UNC probes.
                        if super::container::is_unc_path(&raw_path) {
                            return;
                        }
                        let Some(c) = super::container::verify_plain_file(&raw_path)
                            .or_else(|| super::container::verify_plain_under(&raw_path, &raw_path, true))
                        else {
                            return;
                        };
                        c
                    }
                }
            };
            let target_hwnd = HWND(hwnd_raw as *mut _);
            if win_instance::our_preview_pid(target_hwnd, Some(pid)).is_none() {
                return;
            }
            let Some(next_path) = find_sibling(&canonical, dir) else {
                let _ = win_instance::send(target_hwnd, SIBLING_EMPTY, None);
                return;
            };
            let (delivered, prompted) = if is_contained {
                super::container::deliver_to_detailed(pid, target_hwnd, How::Show, &next_path)
            } else {
                match win_instance::send_value(target_hwnd, SHOW_PATH, Some(&next_path)) {
                    Ok(0) => (Delivered::Answered(win_instance::Answer::No), false),
                    Ok(qlite::handover::HANDOVER_PROMPTED) => {
                        (Delivered::Answered(win_instance::Answer::Yes), true)
                    }
                    Ok(_) => (Delivered::Answered(win_instance::Answer::Yes), false),
                    Err(silence) => (Delivered::Answered(silence), false),
                }
            };
            if prompted {
                unsafe {
                    let _ = AllowSetForegroundWindow(pid);
                }
            }
            if delivered == Delivered::Answered(win_instance::Answer::Yes) {
                super::container::dismiss_asks(pid);
                if !prompted {
                    super::copy_out::note_shown(pid, &next_path);
                }
                note_viewer_shown(pid, &next_path);
                if !prompted && !win_instance::is_pinned(target_hwnd) {
                    post(Event::ViewerNavigated(next_path));
                }
            }
        })
        .is_ok()
}

/// Queues an asynchronous friendly default-app lookup (`AssocQueryStringW`) on a single
/// persistent background thread, replying to `viewer_hwnd` via [`DEFAULT_APP_REPLY`].
fn query_default_app(viewer_hwnd: isize, ext: String) -> bool {
    static TX: OnceLock<mpsc::SyncSender<(isize, String)>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<(isize, String)>(8);
        let _ = std::thread::Builder::new()
            .name("default-app-query".into())
            .stack_size(128 << 10)
            .spawn(move || default_app_worker(rx));
        tx
    });
    tx.try_send((viewer_hwnd, ext)).is_ok()
}

fn default_app_worker(rx: mpsc::Receiver<(isize, String)>) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    let mut cache: HashMap<String, (String, Instant)> = HashMap::new();
    const CACHE_TTL: Duration = Duration::from_secs(60);
    const CACHE_CAP: usize = 128;

    while let Ok((raw_hwnd, ext)) = rx.recv() {
        let target = HWND(raw_hwnd as *mut _);
        if win_instance::our_preview_pid(target, None).is_none() {
            continue;
        }
        let now = Instant::now();
        let app_name = match cache.get(&ext) {
            Some((name, at)) if now.saturating_duration_since(*at) < CACHE_TTL => name.clone(),
            _ => {
                let name = friendly_app_name(&ext);
                if cache.len() >= CACHE_CAP {
                    cache.clear();
                }
                cache.insert(ext.clone(), (name.clone(), now));
                name
            }
        };
        let payload = default_app_reply(&ext, &app_name);
        let _ = win_instance::send(target, DEFAULT_APP_REPLY, Some(Path::new(&payload)));
    }

    if com_ok {
        unsafe { CoUninitialize() };
    }
}

fn friendly_app_name(ext: &str) -> String {
    let dot_ext = format!(".{ext}");
    let assoc: Vec<u16> = dot_ext.encode_utf16().chain(Some(0)).collect();
    let mut len = 0u32;
    unsafe {
        let hr = AssocQueryStringW(
            ASSOCF_INIT_IGNOREUNKNOWN,
            ASSOCSTR_FRIENDLYAPPNAME,
            PCWSTR(assoc.as_ptr()),
            PCWSTR::null(),
            PWSTR::null(),
            &mut len,
        );
        if hr.is_err() || len <= 1 || len > 512 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize];
        let hr = AssocQueryStringW(
            ASSOCF_INIT_IGNOREUNKNOWN,
            ASSOCSTR_FRIENDLYAPPNAME,
            PCWSTR(assoc.as_ptr()),
            PCWSTR::null(),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        if hr.is_err() {
            return String::new();
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end]).trim().to_string()
    }
}

/// Posts an event to the worker thread. Cheap enough for the hook: a channel send and one
/// `SetEvent`.
fn post(event: Event) {
    if let (Some(tx), Some(&h)) = (TX.get(), INBOX_EVENT.get()) {
        if tx.send(event).is_ok() {
            unsafe {
                let _ = SetEvent(HANDLE(h as *mut _));
            }
        }
    }
}

/// How long a restarted Helper keeps trying for the single-instance lock once the old one has
/// exited (or when it can't wait for it by process id).
const RESTART_CLAIM_WAIT: Duration = Duration::from_secs(5);
/// The same when the old Helper's process couldn't be opened, so its exit can't be waited for.
const RESTART_CLAIM_WAIT_BLIND: Duration = Duration::from_secs(10);

/// Waits for process `pid` to end, however long that takes. False if it can't be opened (it
/// is gone already, or not ours to wait for).
fn wait_for_exit(pid: u32) -> bool {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else { return false };
        let _ = WaitForSingleObject(h, INFINITE);
        let _ = CloseHandle(h);
        true
    }
}

/// [`win_instance::claim`] for [`HELPER_MUTEX`]. A restarted Helper (`--restart <pid>`) first
/// waits for the old Helper's process to exit, with no deadline while it lives, then tries
/// again every 50 ms for [`RESTART_CLAIM_WAIT`]. With no pid, or one it can't open, it just
/// tries for [`RESTART_CLAIM_WAIT_BLIND`]: its parent starts it before it exits, so the lock is
/// held for a moment longer. A handle to a mutex someone else holds is closed between tries,
/// or this one would keep the lock alive after the old Helper is gone.
fn claim_helper(restart: Option<Option<u32>>) -> (Option<HANDLE>, bool) {
    let waited = restart.flatten().is_some_and(wait_for_exit);
    let wait = if waited { RESTART_CLAIM_WAIT } else { RESTART_CLAIM_WAIT_BLIND };
    let deadline = Instant::now() + wait;
    loop {
        let (handle, existed) = win_instance::claim(HELPER_MUTEX);
        if !existed || restart.is_none() || Instant::now() > deadline {
            return (handle, existed);
        }
        if let Some(h) = handle {
            win_instance::release(h);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The Helper's exit, for `self_watch` to call once the new one is up.
/// The administrator's file changed: read the settings again, and move to the other copy if
/// the test users list now says so.
fn admin_changed() {
    reload_settings();
    super::test_copy::check(exit_for_restart);
}

fn exit_for_restart() {
    post(Event::Tray(TrayCommand::Exit));
}

pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let restarted = qlite::cli::restart_flag(&args);
    // The file this Helper started from, looked at before anything else can change it.
    let started_from = self_watch::started_from();
    // One Helper per user session: a second qlite.exe just exits.
    let (_mutex, already_running) = claim_helper(restarted.then(|| qlite::cli::restart_pid(&args)));
    if already_running {
        if restarted {
            debug::emit(|| DebugEvent::RestartGaveUp);
        }
        return;
    }
    // Update now's sign that this is the user's own update, whose `.old` files go once this
    // Helper is up: read now, while the settings window is still waiting for the Helper's
    // window (made below).
    let clean_old = restarted && win_instance::held(qlite::update_cleanup::INTENT);

    let Ok(inbox_event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        debug::emit(|| DebugEvent::InboxEventFailed);
        return;
    };
    let _ = INBOX_EVENT.set(inbox_event.0 as isize);
    // The staging folders' spellings, worked out here once so the hook thread never does it.
    let _ = super::copy_out::plausible_roots();
    let _ = super::low_dir();
    let (tx, rx) = mpsc::channel::<Event>();
    let _ = TX.set(tx);
    // The icon exists before the worker starts, so even a notice at start has somewhere to go.
    tray::create(post);

    // Debug mode: the Helper's own numbers once a minute (its 5 MB idle budget).
    debug::heartbeat(Duration::from_secs(60));

    // Settings are read at start, and again when the settings window saves (a Viewer reads
    // its own on open). The key is needed before the hook goes in.
    let loaded = super::load_settings();
    set_sandbox(loaded.settings.sandbox, loaded.settings.container);
    super::container::set_trusted(loaded.settings.trusted_servers.clone());
    // Older versions left the log folder writable at low integrity; one check once it isn't.
    super::sandbox::restore_folder();
    super::decoder_broker::start();
    apply_hook_settings(&loaded.settings.keys());
    let key_name = loaded.settings.preview_key.name();
    debug::emit(|| DebugEvent::PreviewKey { name: &key_name });

    // Worker thread owns COM (STA). The hook thread must never block on the shell.
    let inbox_event = inbox_event.0 as isize;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let ports = Win32 {
            rx,
            inbox_event: HANDLE(inbox_event as *mut _),
            ready_event: win_instance::ready_event(),
            viewer: None,
        };
        let mut runtime = Runtime::new(ports);
        tray::set_theme(loaded.settings.theme);
        runtime.handle(Event::SettingsLoaded(loaded));
        if tray::quicklook_running() {
            runtime.handle(Event::QuickLookRunning);
        }
        runtime.run();
    });

    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
        create_pin_window(hinst);
        create_cli_gate_window(hinst);
        // Foreground changes, to say once when a switched-on file manager runs as
        // administrator (the keyboard hook never hears from it then). Out of context, so it
        // runs on this thread's message loop and loads nothing into other processes.
        let _foreground = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        check_elevated(GetForegroundWindow());
        let _hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hinst, 0) {
            Ok(h) => {
                debug::emit(|| DebugEvent::HookInstalled);
                // Up and running: after the user's own update its `.old` files can go now.
                if clean_old {
                    // (`start` ignores an exe folder that couldn't be found.)
                    qlite::update_cleanup::start(super::exe_dir());
                }
                // And from now on, follow qlite.exe if it is replaced.
                self_watch::start(exit_for_restart, started_from);
                // On a shared host with a test copy: move to the copy this user belongs on.
                super::test_copy::check(exit_for_restart);
                // And the administrator's settings file, so its changes reach this user live.
                super::admin_watch::start(admin_changed);
                h
            }
            Err(e) => {
                debug::emit(|| DebugEvent::HookFailed { error: &e });
                return;
            }
        };
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

extern "system" fn foreground_changed(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    check_elevated(hwnd);
}

/// Tells the worker if `fg` is a switched-on file manager (not Explorer and the rest, which
/// are part of Windows) running as administrator. The worker says so once per Helper run.
fn check_elevated(fg: HWND) {
    if fg.0.is_null() {
        return;
    }
    let manager = file_managers::manager(fg, &file_managers::class_of(fg));
    if let Some(m) = manager.filter(|m| spec(*m).setting.is_some()) {
        if file_managers::elevated_beyond_us(fg) {
            post(Event::ElevatedApp(m));
        }
    }
}

/// The message-only window Viewers send their pin reports to (`qlite::handover`). It lives on
/// the hook thread, whose message loop already runs, and only forwards to the inbox.
unsafe fn create_pin_window(hinst: HINSTANCE) {
    let class: Vec<u16> = HELPER_WINDOW_CLASS.encode_utf16().chain(Some(0)).collect();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(pin_window_proc),
        hInstance: hinst,
        lpszClassName: windows::core::PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    RegisterClassExW(&wc);
    let made = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        windows::core::PCWSTR(class.as_ptr()),
        windows::core::PCWSTR::null(),
        WINDOW_STYLE(0),
        0,
        0,
        0,
        0,
        HWND_MESSAGE,
        None,
        hinst,
        None,
    );
    if let Ok(h) = made {
        let _ = PIN_WINDOW.set(h.0 as isize);
        // Viewers run at low integrity when sandboxed, and Windows drops WM_COPYDATA sent
        // to a window of a higher-integrity process unless that window allows it.
        let _ = windows::Win32::UI::WindowsAndMessaging::ChangeWindowMessageFilterEx(
            h,
            WM_COPYDATA,
            windows::Win32::UI::WindowsAndMessaging::MSGFLT_ALLOW,
            None,
        );
    }
}

/// UIPI-protected message-only window (`CLI_GATE_WINDOW_CLASS`) that intentionally does NOT
/// allow Low-Integrity or AppContainer `WM_COPYDATA`. Only Medium-integrity CLI / "Open With"
/// stubs can reach it to hand off a file into a Helper-managed AppContainer Viewer.
unsafe fn create_cli_gate_window(hinst: HINSTANCE) {
    let class: Vec<u16> = qlite::handover::CLI_GATE_WINDOW_CLASS
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(cli_gate_proc),
        hInstance: hinst,
        lpszClassName: windows::core::PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    RegisterClassExW(&wc);
    let _ = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        windows::core::PCWSTR(class.as_ptr()),
        windows::core::PCWSTR::null(),
        WINDOW_STYLE(0),
        0,
        0,
        0,
        0,
        HWND_MESSAGE,
        None,
        hinst,
        None,
    );
}

extern "system" fn cli_gate_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        let Some((tag, Some(path))) = (unsafe { win_instance::received(lparam) }) else {
            return LRESULT(0);
        };
        if tag == qlite::handover::CLI_OPEN_PATH {
            if let Some(valid) = intake::preview_path(&path.to_string_lossy()) {
                post(Event::OpenCliPath(valid));
                return LRESULT(1);
            }
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Medium-integrity CLI / "Open With" stub -> resident Helper's UIPI-protected CLI gate.
/// Returns `true` when the Helper accepted the path and will open it in an AppContainer Viewer.
pub fn forward_cli_open(path: &Path) -> bool {
    let class: Vec<u16> = qlite::handover::CLI_GATE_WINDOW_CLASS
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let gate = unsafe {
        FindWindowExW(
            HWND_MESSAGE,
            None,
            windows::core::PCWSTR(class.as_ptr()),
            windows::core::PCWSTR::null(),
        )
        .ok()
        .filter(|h| !h.0.is_null())
    };
    let Some(gate) = gate else { return false };
    win_instance::send(gate, qlite::handover::CLI_OPEN_PATH, Some(path))
}

extern "system" fn pin_window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_WATCH_CLICKS {
        unsafe { set_mouse_hook(wparam.0 != 0) };
        return LRESULT(0);
    }
    if msg == WM_COPYDATA {
        // Handle raw CF_DIB clipboard image copy from verified Viewers before UTF-16 decoding.
        if lparam.0 != 0 {
            let cds = unsafe { &*(lparam.0 as *const windows::Win32::System::DataExchange::COPYDATASTRUCT) };
            if cds.dwData == qlite::handover::COPY_IMAGE {
                let ok = if !cds.lpData.is_null() && cds.cbData >= 40 && cds.cbData <= 16 * 1024 * 1024 {
                    let sender = HWND(wparam.0 as *mut _);
                    let mut sender_pid = 0u32;
                    unsafe {
                        let _ = GetWindowThreadProcessId(sender, Some(&mut sender_pid));
                    }
                    if sender_pid != 0 && win_instance::our_preview_pid(sender, Some(sender_pid)).is_some() {
                        let bytes = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
                        super::viewer::clipboard_dib(hwnd, bytes)
                    } else {
                        false
                    }
                } else {
                    false
                };
                return LRESULT(ok as isize);
            }
        }
        // A sandboxed Viewer, or anything else at low integrity, may have sent it: the inbox
        // decides what it may cause (`qlite::helper::intake`).
        let Some((tag, data)) = (unsafe { win_instance::received(lparam) }) else { return LRESULT(0) };
        let data = data.map(|d| d.to_string_lossy().into_owned());
        let handled = match intake::read(intake::Window::Helper, tag, data.as_deref()) {
            // The settings window saved the file (it writes it itself: see `settings_window`).
            Some(Request::ReloadSettings) => {
                reload_settings();
                true
            }
            // "Copy to..." in an archive's listing: only its spelling is checked here (no file
            // is touched); the worker does the rest and answers the Viewer when it is done or
            // refused.
            Some(Request::CopyOut(req)) => {
                let ok = super::copy_out::plausible(&req);
                if ok {
                    post(Event::CopyOut(req));
                }
                ok
            }
            // A program card's "Look up on VirusTotal", opened off this (the keyboard hook's)
            // thread, since starting a browser can be slow.
            Some(Request::LookUp(url)) => look_up(url),
            // Pin reports and settings saves: the work happens on the worker, never on this
            // (the keyboard hook's) thread.
            Some(Request::Event(e)) => {
                post(e);
                true
            }
            // Copy text from a Viewer in an AppContainer.
            Some(Request::CopyText(text)) => super::viewer::clipboard(hwnd, &text),
            // Open file in default application, reveal in Explorer, or switch sibling file (verified caller/anchor, off the hook thread).
            Some(Request::OpenExternal(req)) => open_external(req),
            Some(Request::RevealExplorer(req)) => reveal_explorer(req),
            Some(Request::NavigateSibling(req)) => navigate_sibling(req),
            // Open QView Settings & Layout Customizer window (optionally targeting a named tab)
            // off the keyboard hook thread so SendMessageTimeoutW / process spawn never blocks input.
            Some(Request::OpenSettings(tab)) => {
                std::thread::Builder::new()
                    .name("open-settings".into())
                    .spawn(move || open_settings_window(tab.as_deref(), true))
                    .is_ok()
            }
            // Install an extension package currently previewed by a verified Viewer (off the hook thread).
            Some(Request::InstallExtension(req)) => install_extension(req),
            // Asynchronous friendly default-app lookup for Viewer Open-button tooltips.
            Some(Request::QueryDefaultApp { hwnd: viewer_hwnd, ext }) => query_default_app(viewer_hwnd, ext),
            Some(
                Request::SpawnDecoder(_)
                | Request::File(_)
                | Request::WordPdf(_)
                | Request::PluginConvert(_)
                | Request::ShellIcon(_)
                | Request::SaveDoc(_)
                | Request::OcrImage(_),
            )
            | None => false,
        };
        return LRESULT(handled as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Hooks or unhooks the mouse, on the hook thread (a low-level hook runs on the thread that
/// set it, through that thread's message loop). Hooked only while a Preview follows the
/// selection, so an idle Helper sees no mouse input at all.
unsafe fn set_mouse_hook(on: bool) {
    let current = MOUSE_HOOK.load(Ordering::Relaxed);
    if on && current == 0 {
        let hinst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
        if let Ok(h) = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinst, 0) {
            MOUSE_HOOK.store(h.0 as isize, Ordering::Relaxed);
        }
    } else if !on && current != 0 {
        let _ = UnhookWindowsHookEx(HHOOK(current as *mut _));
        MOUSE_HOOK.store(0, Ordering::Relaxed);
    }
}

/// Every mouse event passes through here while hooked, so all but a left button release
/// return at once. A release over an items view (Explorer, the desktop, an Open/Save dialog)
/// is a click that may have moved the selection: the Preview follows it like an arrow, once
/// the selection has settled, by asking the shell as it does for arrows.
extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && wparam.0 as u32 == WM_LBUTTONUP {
            // The window under the cursor, not the focus: a low-level hook runs before the
            // click reaches Explorer, so the focus may not have moved there yet.
            let m = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let under = WindowFromPoint(m.pt);
            if !under.0.is_null() {
                let (focus, fg, focused) = file_managers::focus(GetAncestor(under, GA_ROOT), under);
                let mods = modifiers();
                let check = hook_check(Key::Click, mods, focus);
                debug::emit_later(|| DebugEvent::Key {
                    key: Key::Click,
                    waited_ms: waited_ms(m.time),
                    focus: Some(KeyFocus { check, foreground: &fg, focus: &focused, modifier: mods.any() }),
                });
                if check == HookCheck::Wanted {
                    post(Event::Key(Key::Click));
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// The runtime's ports, on the worker thread.
struct Win32 {
    rx: mpsc::Receiver<Event>,
    inbox_event: HANDLE,
    ready_event: Option<HANDLE>,
    /// The Viewer last started or handed a file.
    viewer: Option<Watched>,
}

/// A Viewer the Helper watches: its process id, a handle to wait on, and the kind it runs as
/// (as started, or looked up once for one the Helper didn't start).
#[derive(Clone, Copy)]
struct Watched {
    pid: u32,
    process: HANDLE,
    kind: Kind,
}

impl Win32 {
    /// Watches this Viewer process from now on (and stops watching the previous one).
    fn watch(&mut self, pid: u32, process: HANDLE, kind: Kind) {
        if let Some(old) = self.viewer.replace(Watched { pid, process, kind }) {
            unsafe {
                let _ = CloseHandle(old.process);
            }
        }
    }

    /// The kind the Viewer `pid` runs as: as recorded when it is the one watched, else looked
    /// up (a few microseconds).
    fn kind_of(&self, pid: u32) -> Kind {
        match self.viewer {
            Some(w) if w.pid == pid => w.kind,
            _ if super::container::is_contained(pid) => Kind::Contained,
            _ => Kind::Low,
        }
    }

    /// Starts a Viewer of `plan`'s kind for `path`: its process id and handle, or why not.
    /// `texts` are the settings' text for a Viewer in the container ([`container_texts`]).
    fn start_kind(
        &self,
        plan: Plan,
        exe: &Path,
        args: &[&std::ffi::OsStr],
        base: &Launch,
        texts: Option<&(String, Option<String>)>,
        path: &Path,
    ) -> Result<(u32, HANDLE), (Reason, String)> {
        // Held from making the inheritable handles (the log's, and the container's) until the
        // Viewer exists and they are closed.
        let spawning = super::low_spawn::spawn_lock();
        match plan.kind {
            Kind::Plain => {
                let mut cmd = Command::new(exe);
                cmd.args(args);
                if let Some(value) = base.encode() {
                    cmd.env(launch::ENV, value);
                }
                let child = cmd.spawn().map_err(|e| (Reason::LowStartFailed, e.to_string()))?;
                drop(spawning);
                // Keep only the process handle (std already closed the thread handle).
                Ok((child.id(), HANDLE(child.into_raw_handle())))
            }
            Kind::Low | Kind::Contained => {
                // A sandboxed Viewer can't open the debug log itself: it is given a handle
                // that may only append.
                let log = debug::for_viewer();
                let mut launch = Launch { log: log.map(|h| h.0 as usize), ..base.clone() };
                let started = if plan.kind == Kind::Contained {
                    // The settings' text: the Viewer can't open the files.
                    match texts {
                        Some((user, admin)) => {
                            launch.settings_text = Some(user.clone());
                            launch.admin_text = admin.clone();
                            super::container::start(exe, args, launch, path, log, self.ready_event)
                        }
                        None => Err((Reason::SettingsNotPassed, "settings file unreadable".to_string())),
                    }
                } else {
                    match launch.encode() {
                        Some(value) => {
                            super::low_spawn::start(exe, args, &[(launch::ENV, value.as_os_str())], None, log, false)
                                .map_err(|e| (Reason::LowStartFailed, e))
                        }
                        None => Err((Reason::LowStartFailed, "launch value too long".to_string())),
                    }
                };
                if let Some(handle) = log {
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                }
                drop(spawning);
                started.map(|child| (child.pid, child.process))
            }
        }
    }

    /// Watches the process behind the Preview window, unless it is the one watched already.
    /// Works for a Viewer the Helper didn't start too (double-clicked, or one that kept a
    /// hand-over), so its crash is seen the same way.
    fn watch_window(&mut self, hwnd: HWND) {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 || self.viewer.is_some_and(|w| w.pid == pid) {
            return;
        }
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        if let Ok(h) = unsafe { OpenProcess(access, false, pid) } {
            let kind = if super::container::is_contained_process(h) { Kind::Contained } else { Kind::Low };
            self.watch(pid, h, kind);
        }
    }

    /// The watched Viewer ended: its exit code, and stop watching it.
    fn viewer_exited(&mut self) -> Option<u32> {
        let Watched { pid, process: h, kind } = self.viewer.take()?;
        let mut code = 0u32;
        let read = unsafe { GetExitCodeProcess(h, &mut code) }.is_ok();
        unsafe {
            let _ = CloseHandle(h);
        }
        let code = read.then_some(code);
        if let Some(c) = code.filter(|_| kind == Kind::Contained) {
            if super::container::note_exit(c) {
                let error = format!("{c:#x}");
                debug::emit(|| DebugEvent::ContainerError { step: "exit", error: &error });
            }
        }
        debug::emit(|| DebugEvent::ViewerExit {
            viewer_pid: pid,
            code: code.map(|c| c as i32),
            how: ViewerExit::from_code(code),
        });
        code
    }
}

impl Inbox for Win32 {
    fn wait(&mut self, deadline: Option<Instant>, ready: bool) -> Wake {
        loop {
            match self.rx.try_recv() {
                // A "Copy to...": started here, on the worker, not by the logic.
                Ok(Event::CopyOut(req)) => super::copy_out::requested(req),
                Ok(event) => return Wake::Event(event),
                Err(mpsc::TryRecvError::Disconnected) => return Wake::Closed,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            // Inbox first, so keys are never starved by a Viewer signal.
            let mut handles = [self.inbox_event; 3];
            let mut n = 1;
            let viewer_at = self.viewer.map(|w| {
                handles[n] = w.process;
                n += 1;
                n - 1
            });
            let ready_at = self.ready_event.filter(|_| ready).map(|h| {
                handles[n] = h;
                n += 1;
                n - 1
            });
            let timeout = match deadline {
                // Rounded up, so the runtime never wakes just before its deadline.
                Some(at) => {
                    let us = at.saturating_duration_since(Instant::now()).as_micros();
                    us.div_ceil(1000).min(u128::from(INFINITE - 1)) as u32
                }
                None => INFINITE,
            };
            let r = unsafe { WaitForMultipleObjects(&handles[..n], false, timeout) };
            if r == WAIT_TIMEOUT {
                return Wake::Timeout;
            }
            let i = r.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
            if i == 0 {
                continue; // something was posted: take it from the channel
            }
            if Some(i) == viewer_at {
                return Wake::ViewerExited(self.viewer_exited());
            }
            if Some(i) == ready_at {
                return Wake::ViewerReady;
            }
            // WAIT_FAILED: only a bad handle can cause it. Drop the Viewer's (as gone), then
            // the ready event, rather than spin; with only the inbox left, stop.
            debug::emit(|| DebugEvent::WaitFailed { result: r.0 });
            if let Some(w) = self.viewer.take() {
                unsafe {
                    let _ = CloseHandle(w.process);
                }
                return Wake::ViewerExited(None);
            }
            if self.ready_event.take().is_none() {
                return Wake::Closed;
            }
        }
    }
}

impl Clock for Win32 {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

impl Shell for Win32 {
    fn selection(&mut self) -> Selection {
        let asked = Instant::now();
        let sel = selection();
        debug::emit(|| DebugEvent::Selection { selection: &sel, lookup_ms: asked.elapsed().as_secs_f64() * 1000.0 });
        sel
    }

    fn watch_clicks(&mut self, on: bool) {
        if let Some(&w) = PIN_WINDOW.get() {
            unsafe {
                let _ = PostMessageW(HWND(w as *mut _), WM_WATCH_CLICKS, WPARAM(on as usize), LPARAM(0));
            }
        }
    }
}

/// The text of the user's settings file (enriched with in-memory `[runtime]` custom theme
/// colors and active plugin routes) and of the administrator's (if any), for a Viewer in
/// the AppContainer. None if the user's can't be read: that Viewer then starts at low
/// integrity and reads them itself.
fn container_texts(user: Option<&Path>) -> Option<(String, Option<String>)> {
    let raw_user = match user {
        Some(p) => std::fs::read_to_string(p).ok()?,
        None => String::new(),
    };
    let admin = super::trust::admin_file().text().map(str::to_string);
    let custom_theme = qlite::settings::load_text(&raw_user, admin.as_deref())
        .settings
        .ui
        .custom_theme;
    let enriched = qlite::settings::enrich_handover_text(
        &raw_user,
        &custom_theme,
        qlite::extensions::extensions_dir().as_deref(),
    );
    // Whether both fit in the Viewer's one launch value is checked when it is made.
    Some((enriched, admin))
}

/// Ends the Viewer behind a Preview window that has stopped answering. Its exit code is not
/// a crash code, so nothing is blamed on the file it was showing.
fn end_stuck(hwnd: HWND) {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return;
        }
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(h, 1);
            // The fresh Viewer looks for a Preview window: wait until this one is gone.
            WaitForSingleObject(h, 2000);
            let _ = CloseHandle(h);
        }
    }
    debug::emit(|| DebugEvent::ViewerStuck { viewer_pid: pid });
}

impl ViewerProcess for Win32 {
    fn hand_over(&mut self, path: &Path) -> Delivery {
        match win_instance::our_viewer_window() {
            Some(hwnd) => {
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
                // A Viewer takes the file only if it is of the kind the plan would start now
                // (say the container was turned on or off since): else a fresh Viewer of the
                // right kind takes it.
                let running = self.kind_of(pid);
                let wanted = launch_plan();
                if !launch::fits(running, wanted.kind) {
                    let why = format!("{} Viewer, {} wanted ({}): {}", running.name(), wanted.kind.name(), wanted.reason.name(), path.display());
                    debug::emit(|| DebugEvent::ContainerError { step: "handover_kind", error: &why });
                    win_instance::close(hwnd);
                    super::container::dismiss_asks(pid);
                    return Delivery::NoViewer;
                }
                // One in the AppContainer can't open the file by name: the handle goes with the path.
                let (delivered, prompted) = match running {
                    Kind::Contained => super::container::deliver_to_detailed(pid, hwnd, How::Show, path),
                    _ => match win_instance::send_value(hwnd, SHOW_PATH, Some(path)) {
                        Ok(0) => (Delivered::Answered(win_instance::Answer::No), false),
                        Ok(qlite::handover::HANDOVER_PROMPTED) => {
                            (Delivered::Answered(win_instance::Answer::Yes), true)
                        }
                        Ok(_) => (Delivered::Answered(win_instance::Answer::Yes), false),
                        Err(silence) => (Delivered::Answered(silence), false),
                    },
                };
                let answer = match delivered {
                    Delivered::Answered(answer) => answer,
                    Delivered::NotGiven => {
                        let shown = path.display();
                        debug::emit(|| DebugEvent::ContainerError { step: "deliver", error: &shown });
                        // The file can't be opened here either, or the Viewer refused it: a fresh
                        // Viewer says why.
                        win_instance::close(hwnd);
                        super::container::dismiss_asks(pid);
                        return Delivery::NoViewer;
                    }
                };
                match answer {
                    win_instance::Answer::Yes => {}
                    // Going away, or pinned a moment ago: a fresh Viewer takes the file.
                    win_instance::Answer::No => {
                        debug::emit(|| DebugEvent::Trace { step: "handover: the Viewer said no" });
                        return Delivery::NoViewer;
                    }
                    win_instance::Answer::Silent => {
                        debug::emit(|| DebugEvent::Trace { step: "handover: the Viewer didn't answer" });
                        // Stuck on its file. Left alone it would stay on screen, not
                        // responding and using a processor, behind the fresh Viewer.
                        end_stuck(hwnd);
                        super::container::dismiss_asks(pid);
                        return Delivery::NoViewer;
                    }
                }
                if prompted {
                    // Viewer opened an unsaved-changes confirmation modal and kept its file open:
                    // grant foreground focus without killing or re-spawning it, and authorize
                    // `path` in case the user confirms the switch.
                    unsafe {
                        let _ = AllowSetForegroundWindow(pid);
                    }
                    debug::emit(|| DebugEvent::Trace { step: "handover: Viewer prompted unsaved edits" });
                    note_viewer_shown(pid, path);
                    self.watch_window(hwnd);
                    return Delivery::Delivered;
                }
                debug::emit(|| DebugEvent::Handover { file: path });
                // A "Load the pictures?" box asked about the file it showed before.
                super::container::dismiss_asks(pid);
                // Copies out of an archive carry the mark of the file handed here.
                super::copy_out::note_shown(pid, path);
                note_viewer_shown(pid, path);
                self.watch_window(hwnd);
                Delivery::Delivered
            }
            // A Viewer that is still starting holds the mutex before its window exists (one
            // in the AppContainer, in that container's own namespace).
            None if win_instance::held(VIEWER_MUTEX) || super::container::held_in_container(VIEWER_MUTEX) => Delivery::Starting,
            None => {
                if debug::on() {
                    // Preview windows that aren't ours to hand to (pinned, or another qlite.exe).
                    let others = win_instance::preview_windows().len();
                    let step = format!("handover: no Viewer to take it ({others} other preview windows)");
                    debug::emit(|| DebugEvent::Trace { step: &step });
                }
                Delivery::NoViewer
            }
        }
    }

    fn start(&mut self, path: &Path, failed: bool) {
        let Ok(exe) = std::env::current_exe() else { return };
        let line = qlite::cli::viewer_args(path, failed, debug::on());
        let args: Vec<&std::ffi::OsStr> = line.iter().map(|a| a.as_os_str()).collect();
        let base = Launch { settings_path: qlite::settings::default_path(), ..Launch::default() };
        let started = Instant::now();
        let mut plan = Some(launch_plan());
        // Read before the spawn lock is taken (a roaming profile can be slow).
        let texts = plan.filter(|p| p.kind == Kind::Contained).and_then(|_| container_texts(base.settings_path.as_deref()));
        while let Some(p) = plan {
            match self.start_kind(p, &exe, &args, &base, texts.as_ref(), path) {
                Ok((pid, process)) => {
                    debug::emit(|| DebugEvent::ViewerSpawn {
                        viewer_pid: pid,
                        file: path,
                        failed,
                        spawn_ms: started.elapsed().as_secs_f64() * 1000.0,
                        kind: p.kind.name(),
                        reason: p.reason.name(),
                    });
                    if p.kind == Kind::Contained {
                        super::container::note_started();
                    }
                    super::copy_out::note_shown(pid, path);
                    note_viewer_shown(pid, path);
                    self.watch(pid, process, p.kind);
                    return;
                }
                Err((why, error)) => {
                    let error = format!("{}: {error}", why.name());
                    match p.kind {
                        Kind::Contained => debug::emit(|| DebugEvent::ContainerError { step: "start", error: &error }),
                        _ => debug::emit(|| DebugEvent::ViewerSpawnError { error: &error }),
                    }
                    // Bug A: a container that can't start a Viewer won't start the next one
                    // either, so later previews plan low integrity (and hand-overs fit) until
                    // the settings are read again.
                    if why.gives_up_container() {
                        super::container::give_up();
                    }
                    plan = p.fallback(why);
                }
            }
        }
    }

    fn close(&mut self) -> Delivery {
        match win_instance::viewer_window() {
            Some(hwnd) => {
                // Allow the Viewer to take foreground focus if WM_CLOSE opens an unsaved-edit
                // confirmation modal instead of closing immediately.
                let mut pid = 0u32;
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid != 0 && pid != std::process::id() {
                        let _ = AllowSetForegroundWindow(pid);
                    }
                }
                win_instance::close(hwnd);
                Delivery::Delivered
            }
            None if win_instance::held(VIEWER_MUTEX) => Delivery::Starting,
            None => Delivery::NoViewer,
        }
    }

    fn toggle_media_pause(&mut self) {
        if let Some(hwnd) = win_instance::viewer_window() {
            let _ = win_instance::send(hwnd, TOGGLE_MEDIA_PAUSE, None);
        }
    }

    fn raise_pinned(&mut self, path: &Path) -> PinCheck {
        let pinned = win_instance::our_pinned_windows();
        let raised = pinned.iter().any(|&h| win_instance::send(h, RAISE_IF_SHOWING, Some(path)));
        PinCheck { raised, any_open: !pinned.is_empty() }
    }

    fn forget(&mut self) {
        if let Some(Watched { process: h, .. }) = self.viewer.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }

    fn adopt(&mut self) {
        if let Some(hwnd) = win_instance::our_viewer_window() {
            self.watch_window(hwnd);
        }
    }
}

/// Opens the QView Settings window (or brings an already-open one forward), optionally
/// jumping directly to `tab` via `SWITCH_SETTINGS_TAB` or `--tab <t>`.
fn open_settings_window(tab: Option<&str>, from_ipc: bool) {
    let tab = tab.map(str::trim).filter(|s| !s.is_empty());
    // Bring an already-open Settings window forward instead of spawning a duplicate.
    unsafe {
        if let Ok(open) = FindWindowW(windows::core::w!("qlite_settings"), windows::core::PCWSTR::null()) {
            if !open.0.is_null() {
                let _ = ShowWindow(open, SW_RESTORE);
                let _ = SetForegroundWindow(open);
                if let Some(t) = tab {
                    let _ = win_instance::send(open, SWITCH_SETTINGS_TAB, Some(Path::new(t)));
                }
                return;
            }
        }
    }
    if from_ipc && !take_cooldown(&LAST_OPEN_SETTINGS, SHELL_ACTION_GAP_MS) {
        return;
    }
    // The settings window is a process of its own, so the Helper's memory doesn't grow
    // for it. Should it fail to start, the file opens in Notepad as before.
    let started = std::env::current_exe().and_then(|exe| {
        let mut cmd = Command::new(exe);
        cmd.arg("--settings");
        if let Some(t) = tab {
            cmd.arg("--tab").arg(t);
        }
        // The new settings window after an update gets the flag this one has: only `--debug`.
        if qlite::cli::debug_flag(&std::env::args().skip(1).collect::<Vec<_>>()) {
            cmd.arg("--debug");
        }
        let given = Launch { settings_path: qlite::settings::default_path(), ..Launch::default() };
        if let Some(value) = given.encode() {
            cmd.env(launch::ENV, value);
        }
        // The tray menu made this process the foreground one; let the window take over.
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        let _spawning = super::low_spawn::spawn_lock();
        cmd.spawn()
    });
    if started.is_err() {
        if let Some(path) = qlite::settings::default_path() {
            tray::open_in_notepad(&path);
        }
    }
}

impl Tray for Win32 {
    fn notice(&mut self, text: &str) {
        tray::notify(text);
    }
    fn set_paused(&mut self, paused: bool) {
        HELPER_PAUSED.store(paused, Ordering::Relaxed);
        tray::set_paused(paused);
    }
    fn set_startup(&mut self, command: Option<&str>) {
        tray::set_startup(command);
    }
    fn open_settings(&mut self) {
        open_settings_window(None, false);
    }
    fn preview_clipboard(&mut self) {
        match capture_clipboard_to_staging() {
            ClipboardCapture::Ready(path) => {
                unsafe {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                }
                let delivery = self.hand_over(&path);
                if delivery != Delivery::Delivered {
                    if delivery == Delivery::Starting {
                        if let Some(ev) = self.ready_event {
                            unsafe {
                                let _ = WaitForSingleObject(ev, 1000);
                            }
                            if self.hand_over(&path) == Delivery::Delivered {
                                return;
                            }
                        }
                    }
                    self.start(&path, false);
                }
            }
            ClipboardCapture::Empty => {
                self.notice("剪贴板当前为空或不包含文本/图片内容");
            }
            ClipboardCapture::Failed => {
                self.notice("无法读取当前剪贴板内容，请稍后重试");
            }
        }
    }
    fn save_setting(&mut self, change: &qlite::settings::Change) {
        if let Some(path) = qlite::settings::default_path() {
            // Never a value the administrator's file sets.
            let mut raw_edits = change.edits();
            // Explicitly toggling to a built-in light/dark scheme or "跟随系统" clears any active custom theme override.
            if matches!(change, qlite::settings::Change::Scheme(_) | qlite::settings::Change::Theme(_)) {
                raw_edits.push(qlite::settings::Edit::Set {
                    section: "ui",
                    key: "custom_theme",
                    value: "\"\"".to_string(),
                });
            }
            let edits = qlite::settings::unlocked(raw_edits, &super::locked_keys());
            let _ = super::settings_save::locked(|| qlite::settings::save_edits(&path, &edits));
        }
        if let qlite::settings::Change::Scheme(s) = *change {
            let choice = if s.is_dark() { Choice::Dark } else { Choice::Light };
            tray::set_theme(choice);
            broadcast_ui_settings(None);
        }
    }
    fn push_view(&mut self, key: &'static str, mode: qlite::documents::ViewMode) {
        let Some(data) = qlite::handover::save_message(&qlite::settings::Change::View(key, mode)) else { return };
        let data = std::path::Path::new(&data);
        for hwnd in open_previews() {
            win_instance::send(hwnd, VIEW, Some(data));
        }
    }
    fn set_theme(&mut self, choice: Choice) {
        // The administrator's theme stays.
        if super::locked_keys().contains(&("view", "theme")) {
            return;
        }
        match choice {
            Choice::Light | Choice::Dark => {
                let current = super::load_settings().settings.ui.scheme;
                let target = match choice {
                    Choice::Light => if current.is_dark() { qlite::settings::ColorScheme::LightClassic } else { current },
                    Choice::Dark => if current.is_dark() { current } else { qlite::settings::ColorScheme::DarkGraphite },
                    Choice::System => current,
                };
                self.save_setting(&qlite::settings::Change::Scheme(target));
            }
            Choice::System => {
                self.save_setting(&qlite::settings::Change::Theme(choice));
            }
        }
        self.show_theme(choice);
        broadcast_ui_settings(None);
    }
    fn exit(&mut self) {
        tray::quit();
    }
}

/// Every open Preview: the live one and the pinned ones.
fn open_previews() -> impl Iterator<Item = HWND> {
    win_instance::viewer_window().into_iter().chain(win_instance::pinned_windows())
}

impl Apply for Win32 {
    fn apply_keys(&mut self, keys: &qlite::settings::HookKeys) {
        apply_hook_settings(keys);
        let key_name = keys.preview_key.name();
        debug::emit(|| DebugEvent::PreviewKey { name: &key_name });
    }
    fn send_preview_key(&mut self, key: Hotkey) {
        let name = key.name();
        for hwnd in open_previews() {
            win_instance::send(hwnd, PREVIEW_KEY_CHANGED, Some(std::path::Path::new(&name)));
        }
    }
    fn set_debug(&mut self, on: bool) {
        let cli = qlite::cli::debug_flag(&std::env::args().skip(1).collect::<Vec<_>>());
        debug::set_on(qlite::debug::enabled(cli, on));
    }
    fn show_theme(&mut self, choice: Choice) {
        tray::set_theme(choice);
        // The live Preview and every pinned one redraw now.
        let name = std::path::Path::new(choice.name());
        for hwnd in open_previews() {
            win_instance::send(hwnd, THEME, Some(name));
        }
    }
}

impl Log for Win32 {
    fn debug_on(&self) -> bool {
        debug::on()
    }
    fn log(&mut self, entry: Logged<'_>) {
        debug::emit(|| match entry {
            Logged::Event(what) => DebugEvent::Helper { what },
            Logged::Action(action) => DebugEvent::Action { action },
            Logged::HandOverWaiting(file) => DebugEvent::HandoverWaiting { file },
            Logged::HandOverGaveUp(file) => DebugEvent::HandoverGaveUp { file },
        });
    }
}

/// An arrow the Helper was told about is down, and whether it then repeated (was held).
static ARROW_HELD: AtomicBool = AtomicBool::new(false);
static ARROW_REPEATED: AtomicBool = AtomicBool::new(false);

extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            SEEN.with(|s| {
                let mut seen = s.get();
                seen.key(k.vkCode as u16, down, k.time);
                s.set(seen);
            });
        }
        // A held arrow, let go: the Preview follows where it stopped. A tap sends nothing here.
        if code >= 0 && matches!(wparam.0 as u32, WM_KEYUP | WM_SYSKEYUP) {
            let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if matches!(VIRTUAL_KEY(k.vkCode as u16), VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT)
                && ARROW_HELD.swap(false, Ordering::Relaxed)
                && ARROW_REPEATED.swap(false, Ordering::Relaxed)
            {
                post(Event::ArrowReleased);
            }
        }
        // Alt held turns a key press into WM_SYSKEYDOWN, so an Alt+ preview key comes as one.
        if code >= 0 && matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
            let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            // The copy-path keys the Helper itself sends to File Pilot.
            if k.dwExtraInfo == copy_path::INJECTED {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            let preview_key = Hotkey::unpack(PREVIEW_KEY.load(Ordering::Relaxed));
            let vk = VIRTUAL_KEY(k.vkCode as u16);
            // Global Ctrl+Alt+Space: preview current clipboard content from any window
            // (skipped while paused or if the user bound Ctrl+Alt+Space as their main preview key;
            // avoids conflicts with VS Code parameter hints Ctrl+Shift+Space and CJK IME toggles).
            if vk == VK_SPACE && !HELPER_PAUSED.load(Ordering::Relaxed) {
                let held = key_modifiers(k);
                if held.ctrl && held.alt && !held.shift && !held.win && !preview_key.matches(vk.0, held) {
                    if take_cooldown(&LAST_CLIPBOARD_HOTKEY, CLIPBOARD_HOTKEY_GAP_MS) {
                        post(Event::Tray(TrayCommand::PreviewClipboard));
                    }
                    return CallNextHookEx(None, code, wparam, lparam);
                }
            }
            // The modifiers are read only for the keys the Helper cares about.
            let key = if vk.0 == preview_key.vk {
                let held = key_modifiers(k);
                // The preview key's own modifiers are part of it, not "a modifier held".
                preview_key.matches(vk.0, held).then_some((Key::Space, Modifiers::default()))
            } else {
                match vk {
                    VK_ESCAPE => Some(Key::Escape),
                    // Never swallowed: Explorer moves the selection, the Helper reads it once settled.
                    VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT => Some(Key::Arrow),
                    _ => None,
                }
                .map(|key| (key, key_modifiers(k)))
            };
            if let Some((key, mods)) = key {
                if let Some((fg, focused)) = focus_hwnds() {
                    let (focus, fg, focused) = file_managers::focus(fg, focused);
                    let check = hook_check(key, mods, focus);
                    debug::emit_later(|| DebugEvent::Key {
                        key,
                        waited_ms: waited_ms(k.time),
                        focus: Some(KeyFocus { check, foreground: &fg, focus: &focused, modifier: mods.any() }),
                    });
                    if check == HookCheck::Wanted {
                        if key == Key::Arrow && ARROW_HELD.swap(true, Ordering::Relaxed) {
                            ARROW_REPEATED.store(true, Ordering::Relaxed);
                            post(Event::ArrowRepeat);
                        } else {
                            post(Event::Key(key));
                        }
                        if keep_from_app(key, preview_key.is_plain_space(), SPACE_TO_APP.load(Ordering::Relaxed), focus) {
                            return LRESULT(1);
                        }
                    }
                } else {
                    debug::emit_later(|| DebugEvent::Key { key, waited_ms: waited_ms(k.time), focus: None });
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// How long ago Windows stamped an input whose hook struct carries `time` (the tick count
/// then). Only the debug log asks; the tick count wraps after 49 days, hence the wrapping.
fn waited_ms(time: u32) -> u32 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount() }.wrapping_sub(time)
}

thread_local! {
    /// The modifiers this hook saw go down (the hook runs on the thread that installed it).
    static SEEN: std::cell::Cell<SeenModifiers> = std::cell::Cell::new(SeenModifiers::default());
}

/// The modifiers Windows says are held.
unsafe fn modifiers() -> Modifiers {
    let down = |k: VIRTUAL_KEY| GetAsyncKeyState(k.0 as i32) as u16 & 0x8000 != 0;
    Modifiers {
        ctrl: down(VK_CONTROL),
        shift: down(VK_SHIFT),
        alt: down(VK_MENU),
        win: down(VK_LWIN) || down(VK_RWIN),
    }
}

/// The modifiers held as key `k` went down: Windows' key state, the hook's own Alt flag,
/// and the modifiers the hook saw go down itself, any of which can say "held" when another
/// app's hook swallowed the modifier ([`SeenModifiers`]).
unsafe fn key_modifiers(k: &KBDLLHOOKSTRUCT) -> Modifiers {
    let alt_flag = Modifiers { alt: k.flags.0 & LLKHF_ALTDOWN.0 != 0, ..Default::default() };
    modifiers() | alt_flag | SEEN.with(|s| s.get().held(k.time))
}

/// The foreground window and the window with the keyboard focus inside it.
unsafe fn focus_hwnds() -> Option<(HWND, HWND)> {
    let fg = GetForegroundWindow();
    if fg.0.is_null() {
        return None;
    }
    let tid = GetWindowThreadProcessId(fg, None);
    let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    GetGUIThreadInfo(tid, &mut gti).ok()?;
    if gti.hwndFocus.0.is_null() {
        return None;
    }
    Some((fg, gti.hwndFocus))
}

/// Asks the shell what is selected in whichever Explorer view, desktop or Open/Save dialog
/// has the focus.
fn selection() -> Selection {
    unsafe {
        let Some((fg, focus)) = focus_hwnds() else { return Selection::Unknown };
        // Any other window in front still asks the shell, as before: the focused view is
        // looked for among every Explorer window.
        let read = file_managers::manager(fg, &file_managers::class_of(fg)).map_or(Read::Shell, |m| spec(m).read);
        match read {
            Read::Shell => shell_selection(focus),
            Read::FileDialog => dialog_selection(fg, focus),
            Read::WindowText => file_managers::window_text_selection(fg, PIN_WINDOW.get().map(|&o| HWND(o as *mut _))),
            Read::CopyPathKeys => {
                // The clipboard's owner must pump messages: the hook thread's window does.
                let Some(&owner) = PIN_WINDOW.get() else { return Selection::Unknown };
                copy_path::selection(HWND(owner as *mut _))
            }
            // No window of these apps is ever found (they have no classes or exes).
            Read::QuickLookPipe => Selection::Unknown,
        }
    }
}

/// The selection of whichever Explorer window, tab or desktop view holds the focus.
unsafe fn shell_selection(focus: HWND) -> Selection {
    // Each Explorer window answers on its own thread, and on a busy Shared host a
    // window that isn't the one in use can be slow to answer. So the window that had the
    // focus last time is asked first, then the other windows, and the desktop last.
    if let Some(sel) = LAST_BROWSER.with(|l| l.borrow().as_ref().and_then(|d| selection_if_focused(d, focus))) {
        return sel;
    }
    let Some(windows) = shell_windows() else { return Selection::Unknown };
    let count = match windows.Count() {
        Ok(n) => n,
        // Explorer restarted since: the kept object is gone. Ask a fresh one.
        Err(_) => {
            SHELL_WINDOWS.with(|w| w.borrow_mut().take());
            let Some(w) = shell_windows() else { return Selection::Unknown };
            return found(browsers(&w, w.Count().unwrap_or(0)), focus);
        }
    };
    found(browsers(&windows, count), focus)
}

thread_local! {
    /// The shell's window list, kept on the worker (an STA) between lookups.
    static SHELL_WINDOWS: std::cell::RefCell<Option<IShellWindows>> = const { std::cell::RefCell::new(None) };
    /// The browser whose view had the focus at the last lookup.
    static LAST_BROWSER: std::cell::RefCell<Option<IDispatch>> = const { std::cell::RefCell::new(None) };
}

fn shell_windows() -> Option<IShellWindows> {
    SHELL_WINDOWS.with(|w| {
        let mut w = w.borrow_mut();
        if w.is_none() {
            *w = unsafe { CoCreateInstance::<_, IShellWindows>(&ShellWindows, None, CLSCTX_ALL) }.ok();
        }
        w.clone()
    })
}

/// Every open Explorer window/tab, fetched one at a time as asked for, then the desktop.
fn browsers(windows: &IShellWindows, count: i32) -> impl Iterator<Item = IDispatch> + '_ {
    let explorers = (0..count).filter_map(move |i| unsafe { windows.Item(&VARIANT::from(i)) }.ok());
    let desktop = std::iter::once(()).filter_map(move |_| {
        let mut hwnd_out = 0i32;
        let empty = VARIANT::default();
        unsafe { windows.FindWindowSW(&empty, &empty, SWC_DESKTOP, &mut hwnd_out, SWFO_NEEDDISPATCH) }.ok()
    });
    explorers.chain(desktop)
}

/// The selection in whichever browser's view holds the focus, remembered for next time.
fn found(mut candidates: impl Iterator<Item = IDispatch>, focus: HWND) -> Selection {
    let hit = candidates.find_map(|d| unsafe { selection_if_focused(&d, focus) }.map(|sel| (d, sel)));
    match hit {
        Some((d, sel)) => {
            LAST_BROWSER.with(|l| *l.borrow_mut() = Some(d));
            sel
        }
        None => Selection::Unknown,
    }
}

/// The selection of this browser's active view, if that view contains the keyboard focus
/// (which picks the right Win11 tab).
unsafe fn selection_if_focused(disp: &IDispatch, focus: HWND) -> Option<Selection> {
    let sp: IServiceProvider = disp.cast().ok()?;
    let sb: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser).ok()?;
    let sv = sb.QueryActiveShellView().ok()?;
    let view_hwnd = sv.GetWindow().ok()?;
    if view_hwnd != focus && !IsChild(view_hwnd, focus).as_bool() {
        return None;
    }
    let fv: IFolderView2 = sv.cast().ok()?;
    let Ok(items) = fv.Items::<IShellItemArray>(SVGIO_SELECTION) else {
        // An empty selection can come back as an error rather than an empty array.
        return Some(match fv.ItemCount(SVGIO_SELECTION) {
            Ok(0) => Selection::Nothing,
            _ => Selection::Unknown,
        });
    };
    Some(match items.GetCount().unwrap_or(0) {
        0 => Selection::Nothing,
        1 => items.GetItemAt(0).ok().and_then(|i| file_path(&i)).map_or(Selection::Nothing, Selection::One),
        _ => Selection::Many,
    })
}

unsafe fn file_path(item: &IShellItem) -> Option<PathBuf> {
    display_name(item, SIGDN_FILESYSPATH).map(PathBuf::from)
}

unsafe fn display_name(item: &IShellItem, form: SIGDN) -> Option<String> {
    let name = item.GetDisplayName(form).ok()?;
    let text = name.to_string().ok();
    CoTaskMemFree(Some(name.0 as *const _));
    text
}

/// What is selected in an Open/Save dialog. Its shell view lives in the app that opened it,
/// out of reach of the Helper's COM, so this reads what the dialog shows instead: the
/// folder from the address bar and the selected names through UI Automation.
unsafe fn dialog_selection(dialog: HWND, focus: HWND) -> Selection {
    // Only a dialog whose focus is inside a shell view is a file dialog.
    if !inside_shell_view(dialog, focus) {
        return Selection::Unknown;
    }
    let Some(shown) = dialog_address(dialog) else { return Selection::Unknown };
    let names = (|| -> windows::core::Result<Vec<String>> {
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let view = uia.ElementFromHandle(focus)?;
        let has_selection = uia.CreatePropertyCondition(UIA_IsSelectionPatternAvailablePropertyId, &VARIANT::from(true))?;
        let list = view.FindFirst(TreeScope_Subtree, &has_selection)?;
        let pattern: IUIAutomationSelectionPattern = list.GetCurrentPatternAs(UIA_SelectionPatternId)?;
        let selected = pattern.GetCurrentSelection()?;
        let n = selected.Length()?.min(2);
        (0..n).map(|i| Ok(selected.GetElement(i)?.CurrentName()?.to_string())).collect()
    })();
    match names.as_deref() {
        Ok([name]) => {
            // Only now, on Space: nothing about known folders is kept between presses.
            let found = match shown {
                Address::Path(p) => item_in_any(&[p], name),
                Address::Named(n) => {
                    // The shell is asked only when the name matched no folder at all, not when
                    // it matched one whose item is ambiguous ("download" for .png and .svg).
                    let folders = named_folders(&n);
                    let folders = if folders.is_empty() { shell_named_folders(&n) } else { folders };
                    item_in_any(&folders, name)
                }
            };
            // A name that matched no file is unknown, not empty: a click never closes on it.
            found.map_or(Selection::Unknown, Selection::One)
        }
        Ok([_, _, ..]) => Selection::Many,
        Ok([]) => Selection::Nothing,
        Err(_) => Selection::Unknown,
    }
}

/// Is `focus` a `SHELLDLL_DefView` or inside one, below `dialog`?
unsafe fn inside_shell_view(dialog: HWND, mut focus: HWND) -> bool {
    while !focus.0.is_null() && focus != dialog {
        if file_managers::class_of(focus) == "SHELLDLL_DefView" {
            return true;
        }
        focus = GetParent(focus).unwrap_or_default();
    }
    false
}

/// What a dialog's address bar shows: the breadcrumb's toolbar carries it as its window
/// text ("Address: C:\\..." or, for a known folder, "Address: Downloads").
unsafe fn dialog_address(dialog: HWND) -> Option<Address> {
    unsafe extern "system" fn visit(hwnd: HWND, found: LPARAM) -> BOOL {
        let found = &mut *(found.0 as *mut Option<Address>);
        if file_managers::class_of(hwnd) == "ToolbarWindow32" {
            let mut buf = [0u16; 1024];
            let n = GetWindowTextW(hwnd, &mut buf) as usize;
            let text = String::from_utf16_lossy(&buf[..n]);
            // The other toolbars ("Navigation buttons", "Up band") have no ": ".
            if text.contains(": ") {
                *found = address(&text);
            }
        }
        BOOL::from(found.is_none())
    }
    let mut found: Option<Address> = None;
    let _ = EnumChildWindows(dialog, Some(visit), LPARAM(&mut found as *mut _ as isize));
    found
}

/// Known folders a dialog's address bar can name instead of giving a path, each with the
/// public folder its library also holds. "Libraries\\Documents" carries the same name as
/// Documents, so a library is looked up as its two default folders, without loading the
/// shell's library handler.
const NAMED_FOLDERS: &[(GUID, Option<GUID>)] = &[
    (FOLDERID_Desktop, None),
    (FOLDERID_Downloads, None),
    (FOLDERID_Documents, Some(FOLDERID_PublicDocuments)),
    (FOLDERID_Pictures, Some(FOLDERID_PublicPictures)),
    (FOLDERID_Music, Some(FOLDERID_PublicMusic)),
    (FOLDERID_Videos, Some(FOLDERID_PublicVideos)),
    (FOLDERID_Profile, None),
    (FOLDERID_SkyDrive, None),
];

/// The file system folders a name in the address bar likely stands for, found the cheap
/// way: a known folder whose path (a registry read) ends in the name, which covers English
/// Windows and folders moved into OneDrive, and for an OneDrive root (shown as
/// "<Name> - Personal" or "OneDrive - <Company>") the OneDrive folders from the environment.
/// The caller still checks the selected file exists there; on an OneDrive-like name that
/// isn't the OneDrive root, the file is simply not found. Asked only when Space is pressed.
unsafe fn named_folders(name: &str) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = NAMED_FOLDERS
        .iter()
        .filter(|(id, _)| {
            known_path(id).is_some_and(|p| p.file_name().is_some_and(|l| l.to_string_lossy().eq_ignore_ascii_case(name)))
        })
        .flat_map(with_public)
        .collect();
    if looks_like_onedrive_root(name) {
        for var in ["OneDriveConsumer", "OneDriveCommercial", "OneDrive"] {
            if let Some(p) = std::env::var_os(var).map(PathBuf::from) {
                if !folders.contains(&p) {
                    folders.push(p);
                }
            }
        }
    }
    folders
}

/// The OneDrive root's address-bar names: "<Name> - Personal", "OneDrive - <Company>", "OneDrive".
fn looks_like_onedrive_root(name: &str) -> bool {
    name.contains(" - ") || name.eq_ignore_ascii_case("OneDrive")
}

fn with_public((id, public): &(GUID, Option<GUID>)) -> Vec<PathBuf> {
    unsafe {
        let mut v: Vec<PathBuf> = known_path(id).into_iter().collect();
        v.extend(public.as_ref().and_then(|p| known_path(p)));
        v
    }
}

/// The slow way, when [`named_folders`] matched no folder: the known folders whose shell display
/// name is the name (a localized Windows). This loads shell COM servers (~2 MB), which are
/// let go afterwards.
unsafe fn shell_named_folders(name: &str) -> Vec<PathBuf> {
    let shown_as_name = |id: &GUID| -> bool {
        let Ok(item) = SHGetKnownFolderItem::<_, IShellItem>(id, KF_FLAG_DEFAULT, HANDLE::default()) else {
            return false;
        };
        display_name(&item, SIGDN_NORMALDISPLAY).is_some_and(|d| d.eq_ignore_ascii_case(name))
    };
    let folders = NAMED_FOLDERS.iter().filter(|(id, _)| shown_as_name(id)).flat_map(with_public).collect();
    CoFreeUnusedLibraries();
    folders
}

/// A known folder's path, without going through the shell namespace.
unsafe fn known_path(id: &GUID) -> Option<PathBuf> {
    let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, HANDLE::default()).ok()?;
    let path = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const _));
    path.map(PathBuf::from)
}

// ---- Global Clipboard Preview (`Ctrl+Alt+Space` / tray menu) ------------------------------

const MAX_CLIPBOARD_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 128;

enum ClipboardCapture {
    Ready(PathBuf),
    Empty,
    Failed,
}

struct JsonPretty<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    out: String,
}

impl<'a> JsonPretty<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            out: String::with_capacity(src.len().saturating_add(src.len() / 4)),
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn push_indent(&mut self, depth: usize) {
        for _ in 0..depth {
            self.out.push_str("  ");
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(depth),
            b'[' => self.parse_array(depth),
            b'"' => self.parse_string(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            b't' => self.parse_literal(b"true"),
            b'f' => self.parse_literal(b"false"),
            b'n' => self.parse_literal(b"null"),
            _ => None,
        }
    }

    fn parse_literal(&mut self, lit: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..)?.starts_with(lit) {
            self.out.push_str(std::str::from_utf8(lit).ok()?);
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_string(&mut self) -> Option<()> {
        let start = self.pos;
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                self.out.push_str(&self.src[start..self.pos]);
                return Some(());
            } else if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                match esc {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        self.pos += 1;
                    }
                    b'u' => {
                        self.pos += 1;
                        for _ in 0..4 {
                            let h = *self.bytes.get(self.pos)?;
                            if !h.is_ascii_hexdigit() {
                                return None;
                            }
                            self.pos += 1;
                        }
                    }
                    _ => return None,
                }
            } else if b < 0x20 {
                return None;
            } else {
                let ch = self.src[self.pos..].chars().next()?;
                self.pos += ch.len_utf8();
            }
        }
        None
    }

    fn parse_number(&mut self) -> Option<()> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => {
                self.pos += 1;
            }
            b'1'..=b'9' => {
                self.pos += 1;
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        self.out.push_str(&self.src[start..self.pos]);
        Some(())
    }

    fn parse_object(&mut self, depth: usize) -> Option<()> {
        if depth >= MAX_JSON_DEPTH {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.out.push_str("{}");
            return Some(());
        }
        self.out.push_str("{\n");
        loop {
            self.skip_ws();
            self.push_indent(depth + 1);
            self.parse_string()?;
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            self.out.push_str(": ");
            self.parse_value(depth + 1)?;
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                    self.out.push_str(",\n");
                }
                b'}' => {
                    self.pos += 1;
                    self.out.push('\n');
                    self.push_indent(depth);
                    self.out.push('}');
                    return Some(());
                }
                _ => return None,
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Option<()> {
        if depth >= MAX_JSON_DEPTH {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.out.push_str("[]");
            return Some(());
        }
        self.out.push_str("[\n");
        loop {
            self.skip_ws();
            self.push_indent(depth + 1);
            self.parse_value(depth + 1)?;
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                    self.out.push_str(",\n");
                }
                b']' => {
                    self.pos += 1;
                    self.out.push('\n');
                    self.push_indent(depth);
                    self.out.push(']');
                    return Some(());
                }
                _ => return None,
            }
        }
    }
}

/// Validates a JSON object (`{...}`) or array (`[...]`) and pretty-prints it with 2-space
/// indentation (pure Rust, depth-capped against pathological nesting).
fn pretty_print_json(text: &str) -> Option<String> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if !matches!(trimmed.as_bytes().first(), Some(b'{' | b'[')) {
        return None;
    }
    let mut p = JsonPretty::new(trimmed);
    p.parse_value(0)?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return None;
    }
    p.out.push('\n');
    Some(p.out)
}

fn looks_like_markdown(text: &str) -> bool {
    for raw_line in text.lines().take(200) {
        let line = raw_line.trim_start();
        if line.starts_with("```") {
            return true;
        }
        if line.starts_with('#') {
            let hashes = line.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes)
                && line.as_bytes().get(hashes) == Some(&b' ')
                && line.len() > hashes + 1
            {
                return true;
            }
        }
        if line.starts_with("- [ ] ")
            || line.starts_with("- [x] ")
            || line.starts_with("- [X] ")
            || line.starts_with("* [ ] ")
            || line.starts_with("* [x] ")
            || line.starts_with("* [X] ")
        {
            return true;
        }
        if line.contains('|') && line.contains("---") {
            let stripped = line.trim();
            if stripped.starts_with('|')
                && stripped
                    .chars()
                    .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
            {
                return true;
            }
        }
        if let Some(first) = raw_line.find("**") {
            let rest = &raw_line[first + 2..];
            if let Some(second) = rest.find("**") {
                if second > 0 && !rest[..second].trim().is_empty() {
                    return true;
                }
            }
        }
    }
    false
}

/// Classifies clipboard text into `(extension, formatted_text)`:
/// - Valid JSON object/array -> `("json", pretty_printed_2_spaces)`
/// - HTML / XML documents -> `("html", ...)` / `("xml", ...)`
/// - Markdown heuristics (headings, code fences, task items, tables, bold) -> `("md", ...)`
/// - Everything else -> `("txt", ...)`
pub fn classify_clipboard_text(text: &str) -> (&'static str, String) {
    if let Some(pretty) = pretty_print_json(text) {
        return ("json", pretty);
    }
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    let head_lower: String = trimmed.chars().take(64).collect::<String>().to_ascii_lowercase();
    if head_lower.starts_with("<!doctype html") || head_lower.starts_with("<html") {
        return ("html", text.to_string());
    }
    if head_lower.starts_with("<?xml") {
        return ("xml", text.to_string());
    }
    if looks_like_markdown(trimmed) {
        return ("md", text.to_string());
    }
    ("txt", text.to_string())
}

/// Wraps a Windows clipboard `CF_DIB` / `CF_DIBV5` buffer with a 14-byte `BITMAPFILEHEADER`
/// to form a valid `.bmp` that WIC decodes natively without extra image encoders.
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    const BI_RGB: u32 = 0;
    const BI_RLE8: u32 = 1;
    const BI_RLE4: u32 = 2;
    const BI_BITFIELDS: u32 = 3;
    const BI_ALPHABITFIELDS: u32 = 6;

    if dib.len() < 40 || dib.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    let bi_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return None;
    }
    let width = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let height = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    let bi_planes = u16::from_le_bytes([dib[12], dib[13]]);
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let size_image = u32::from_le_bytes([dib[20], dib[21], dib[22], dib[23]]);
    let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);

    if bi_planes != 1 {
        return None;
    }
    if width <= 0 || width > 32_768 || height == 0 || height.unsigned_abs() > 32_768 {
        return None;
    }
    if !matches!(bit_count, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    if !matches!(
        compression,
        BI_RGB | BI_RLE8 | BI_RLE4 | BI_BITFIELDS | BI_ALPHABITFIELDS
    ) {
        return None;
    }

    let extra_masks: usize = if bi_size == 40 && compression == BI_BITFIELDS {
        12
    } else if bi_size == 40 && compression == BI_ALPHABITFIELDS {
        16
    } else {
        0
    };
    let palette_entries: usize = if bit_count <= 8 {
        let max_entries = 1u32 << bit_count;
        if clr_used > max_entries {
            return None;
        }
        if clr_used > 0 {
            clr_used as usize
        } else {
            max_entries as usize
        }
    } else if (bi_size == 40 || bi_size >= 52)
        && (compression == BI_BITFIELDS || compression == BI_ALPHABITFIELDS)
    {
        // For BITMAPINFOHEADER (40) masks travel in `extra_masks`; for BITMAPV2/V3/V4/V5
        // (>= 52) the channel masks are embedded inside the header itself (fixing CF_DIBV5
        // payloads that still set biClrUsed = 3).
        0
    } else {
        if clr_used > 256 {
            return None;
        }
        clr_used as usize
    };
    let palette_bytes = palette_entries.checked_mul(4)?;
    let pixel_offset_in_dib = bi_size.checked_add(extra_masks)?.checked_add(palette_bytes)?;
    if pixel_offset_in_dib >= dib.len() {
        return None;
    }

    let total_size = 14usize.checked_add(dib.len())?;
    let bf_size = u32::try_from(total_size).ok()?;
    let bf_off_bits = u32::try_from(14usize.checked_add(pixel_offset_in_dib)?).ok()?;

    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&bf_size.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&bf_off_bits.to_le_bytes());
    out.extend_from_slice(dib);

    if size_image == 0
        && (compression == BI_RGB || compression == BI_BITFIELDS || compression == BI_ALPHABITFIELDS)
    {
        let row_bits = (width as u64).checked_mul(bit_count as u64)?;
        let stride = row_bits.checked_add(31)? / 32 * 4;
        let expected = stride.checked_mul(height.unsigned_abs() as u64)?;
        let available = (dib.len() - pixel_offset_in_dib) as u64;
        if expected <= available {
            if let Ok(sz) = u32::try_from(expected) {
                out[14 + 20..14 + 24].copy_from_slice(&sz.to_le_bytes());
            }
        }
    }
    Some(out)
}

fn clipboard_preview_dir() -> Option<PathBuf> {
    qlite::settings::log_dir().map(|d| d.join("clipboard_preview"))
}

fn is_reparse_point_path(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
}

fn stage_clipboard_file(stem: &str, ext: &str, bytes: &[u8]) -> Option<PathBuf> {
    use std::io::Write as _;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    static CLIP_SEQ: AtomicU64 = AtomicU64::new(1);

    let parent_dir = qlite::settings::log_dir()?;
    if is_reparse_point_path(&parent_dir) {
        return None;
    }
    let dir = clipboard_preview_dir()?;
    if let Ok(meta) = std::fs::symlink_metadata(&dir) {
        if !meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return None;
        }
    }
    std::fs::create_dir_all(&dir).ok()?;
    let dir_meta = std::fs::symlink_metadata(&dir).ok()?;
    if !dir_meta.is_dir() || (dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return None;
    }

    // Snapshot paths currently held by live Viewers (including pinned clipboard previews)
    // so cleanup never deletes an open clipboard staging file out from under the user.
    let active_paths: Vec<PathBuf> = {
        let table = SHOWN_TO_VIEWER.lock().unwrap_or_else(|e| e.into_inner());
        table
            .iter()
            .filter(|v| v.alive())
            .flat_map(|v| v.paths.iter().cloned())
            .collect()
    };

    // Clean up prior staging files strictly inside `%LOCALAPPDATA%\QView\clipboard_preview`.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink()) {
                continue;
            }
            let path = entry.path();
            if std::fs::symlink_metadata(&path).is_ok_and(|m| {
                !m.is_file() || (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
            }) {
                continue;
            }
            if active_paths
                .iter()
                .any(|shown| qlite::handover::same_file(shown, &path))
            {
                continue;
            }
            let _ = std::fs::remove_file(&path);
        }
    }

    let primary = dir.join(format!("{stem}.{ext}"));
    let mut opened = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&primary)
        .map(|f| (primary, f));

    // If an open/pinned Preview keeps the prior staging file in use, fall back to a
    // fresh sequenced filename in the same QView staging folder.
    if opened.is_err() {
        for _ in 0..16 {
            let seq = CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
            let fallback = dir.join(format!("{stem}_{seq}.{ext}"));
            if let Ok(f) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(&fallback)
            {
                opened = Ok((fallback, f));
                break;
            }
        }
    }

    let (path, mut file) = opened.ok()?;
    if file.write_all(bytes).is_err() {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(path)
}

unsafe fn read_clipboard_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
    use windows::Win32::{
        Foundation::HGLOBAL,
        System::{
            DataExchange::GetClipboardData,
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        },
    };
    let h = GetClipboardData(format).ok()?;
    let g = HGLOBAL(h.0);
    let size = GlobalSize(g);
    if size == 0 || size > max_bytes {
        return None;
    }
    let ptr = GlobalLock(g) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
    let _ = GlobalUnlock(g);
    Some(bytes)
}

/// Decodes a UTF-16 slice up to the first NUL terminator and at most `max_utf8_bytes` of valid
/// UTF-8 without splitting UTF-16 surrogate pairs. Returns `(decoded_text, was_truncated)`.
fn decode_utf16_bounded(
    units: &[u16],
    truncated_input: bool,
    max_utf8_bytes: usize,
) -> (String, bool) {
    let nul_pos = units.iter().position(|&c| c == 0);
    let mut end = nul_pos.unwrap_or(units.len());
    let mut truncated = nul_pos.is_none() && truncated_input;
    // If input was truncated before NUL right after a high surrogate, drop the incomplete lead
    // unit so we never emit a bogus U+FFFD replacement character.
    if nul_pos.is_none()
        && truncated_input
        && end > 0
        && (0xD800..=0xDBFF).contains(&units[end - 1])
    {
        end -= 1;
    }
    let mut out = String::with_capacity(end.min(max_utf8_bytes));
    for res in char::decode_utf16(units[..end].iter().copied()) {
        let ch = res.unwrap_or('\u{FFFD}');
        if out.len().saturating_add(ch.len_utf8()) > max_utf8_bytes {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    (out, truncated)
}

unsafe fn read_clipboard_text(max_bytes: usize) -> Option<(String, bool)> {
    use windows::Win32::{
        Foundation::HGLOBAL,
        System::{
            DataExchange::GetClipboardData,
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::CF_UNICODETEXT,
        },
    };
    let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
    let g = HGLOBAL(h.0);
    let byte_size = GlobalSize(g);
    if byte_size < 2 {
        return None;
    }
    let ptr = GlobalLock(g) as *const u16;
    if ptr.is_null() {
        return None;
    }
    // Every valid UTF-8 output byte needs at most 1 UTF-16 code unit (surrogate pairs take
    // 2 units for 4 UTF-8 bytes), so scanning at most `max_bytes + 2` units always covers
    // `max_bytes` of UTF-8 without traversing giant clipboard allocations.
    let total_units = byte_size / 2;
    let scan_units = total_units.min(max_bytes.saturating_add(2));
    let truncated_input = scan_units < total_units;
    let wide = std::slice::from_raw_parts(ptr, scan_units);
    let decoded = decode_utf16_bounded(wide, truncated_input, max_bytes);
    let _ = GlobalUnlock(g);
    Some(decoded)
}

fn capture_clipboard_to_staging() -> ClipboardCapture {
    use windows::Win32::System::{
        DataExchange::{CloseClipboard, IsClipboardFormatAvailable, OpenClipboard},
        Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT},
    };

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    let start = Instant::now();
    let opened = loop {
        if unsafe { OpenClipboard(HWND::default()) }.is_ok() {
            break true;
        }
        if start.elapsed() > Duration::from_millis(120) {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !opened {
        return ClipboardCapture::Failed;
    }
    let _clip_guard = ClipboardGuard;

    let mut image_bmp: Option<Vec<u8>> = None;
    for fmt in [CF_DIBV5.0 as u32, CF_DIB.0 as u32] {
        if unsafe { IsClipboardFormatAvailable(fmt) }.is_ok() {
            if let Some(dib) = unsafe { read_clipboard_bytes(fmt, MAX_CLIPBOARD_IMAGE_BYTES) } {
                if let Some(bmp) = dib_to_bmp(&dib) {
                    image_bmp = Some(bmp);
                    break;
                }
            }
        }
    }
    if let Some(bmp) = image_bmp {
        drop(_clip_guard);
        return match stage_clipboard_file("剪贴板图片", "bmp", &bmp) {
            Some(p) => ClipboardCapture::Ready(p),
            None => ClipboardCapture::Failed,
        };
    }

    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32) }.is_ok() {
        let text = unsafe { read_clipboard_text(MAX_CLIPBOARD_TEXT_BYTES) };
        drop(_clip_guard);
        let Some((text, _truncated)) = text else {
            return ClipboardCapture::Empty;
        };
        if text.trim().is_empty() {
            return ClipboardCapture::Empty;
        }
        let (ext, content) = classify_clipboard_text(&text);
        return match stage_clipboard_file("剪贴板", ext, content.as_bytes()) {
            Some(p) => ClipboardCapture::Ready(p),
            None => ClipboardCapture::Failed,
        };
    }

    ClipboardCapture::Empty
}

#[cfg(test)]
mod sibling_tests {
    use super::*;

    #[test]
    fn natural_sort_matches_explorer_numeric_order() {
        let mut names = vec![
            "10_ten.png",
            "2_two.png",
            "01_one.png",
            "IMG_20.jpg",
            "img_3.jpg",
            "IMG_02.jpg",
            "a.txt",
            "B.txt",
            "file-1.md",
            "file1.md",
            "file_a.md",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec![
                "01_one.png",
                "2_two.png",
                "10_ten.png",
                "a.txt",
                "B.txt",
                "file-1.md",
                "file1.md",
                "file_a.md",
                "IMG_02.jpg",
                "img_3.jpg",
                "IMG_20.jpg",
            ]
        );
    }

    #[test]
    fn natural_sort_defers_leading_zero_tiebreak_like_explorer() {
        use std::cmp::Ordering;
        assert_eq!(natural_cmp("01_z.png", "1_a.png"), Ordering::Greater);
        assert_eq!(natural_cmp("1_a.png", "01_z.png"), Ordering::Less);
        assert_eq!(natural_cmp("01.png", "1.png"), Ordering::Less);
        assert_eq!(natural_cmp("001.png", "01.png"), Ordering::Less);
        assert_eq!(natural_cmp("01_a.png", "1_a.png"), Ordering::Less);

        let samples = ["001.png", "01.png", "1.png", "01_a.png", "1_a.png", "01_z.png", "1_z.png", "02.png", "2.png"];
        for &x in &samples {
            for &y in &samples {
                assert_eq!(natural_cmp(x, y), natural_cmp(y, x).reverse(), "{x} vs {y}");
                for &z in &samples {
                    if natural_cmp(x, y) != Ordering::Greater && natural_cmp(y, z) != Ordering::Greater {
                        assert_ne!(natural_cmp(x, z), Ordering::Greater, "transitivity: {x}, {y}, {z}");
                    }
                }
            }
        }
    }

    #[test]
    fn classify_clipboard_text_detects_json_markdown_html_xml_and_plain() {
        let (ext, body) = classify_clipboard_text(r#"{"name":"QView","items":[1,true,null,{}],"nested":{"ok":false}}"#);
        assert_eq!(ext, "json");
        assert_eq!(
            body,
            "{\n  \"name\": \"QView\",\n  \"items\": [\n    1,\n    true,\n    null,\n    {}\n  ],\n  \"nested\": {\n    \"ok\": false\n  }\n}\n"
        );

        let (arr_ext, arr_body) = classify_clipboard_text("[1, 2, []]");
        assert_eq!(arr_ext, "json");
        assert_eq!(arr_body, "[\n  1,\n  2,\n  []\n]\n");

        // Invalid or pathologically nested JSON falls back safely without panicking.
        assert_eq!(classify_clipboard_text("{not_json: 1}").0, "txt");
        assert_eq!(classify_clipboard_text(r#"{"a":1} trailing"#).0, "txt");
        let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
        assert_eq!(classify_clipboard_text(&deep).0, "txt");

        assert_eq!(classify_clipboard_text("# 标题\n正文").0, "md");
        assert_eq!(classify_clipboard_text("```rust\nfn main() {}\n```").0, "md");
        assert_eq!(classify_clipboard_text("- [ ] 待办事项").0, "md");
        assert_eq!(classify_clipboard_text("| A | B |\n| --- | --- |\n| 1 | 2 |").0, "md");
        assert_eq!(classify_clipboard_text("这是**加粗**提示").0, "md");

        assert_eq!(classify_clipboard_text("<!DOCTYPE html><html><body>Hi</body></html>").0, "html");
        assert_eq!(classify_clipboard_text("<html lang=\"zh\"><body>Hi</body></html>").0, "html");
        assert_eq!(classify_clipboard_text("<?xml version=\"1.0\"?><root/>").0, "xml");

        assert_eq!(classify_clipboard_text("plain text 2 ** 8 = 256").0, "txt");
    }

    #[test]
    fn dib_to_bmp_wraps_dib_and_dibv5_and_rejects_malformed() {
        // 2x2 24bpp CF_DIB (biSize = 40, BI_RGB = 0, stride = 8 bytes/row -> 16 bytes pixels).
        let mut dib24 = vec![0u8; 40 + 16];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        let bmp24 = dib_to_bmp(&dib24).expect("valid 24bpp DIB");
        assert_eq!(&bmp24[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp24[2..6].try_into().unwrap()), 14 + 56);
        assert_eq!(u32::from_le_bytes(bmp24[10..14].try_into().unwrap()), 54);
        assert_eq!(u32::from_le_bytes(bmp24[34..38].try_into().unwrap()), 16);

        // 2x2 32bpp CF_DIB with BI_BITFIELDS (biSize = 40 + 12 mask bytes + 16 pixel bytes).
        let mut dib32_bf = vec![0u8; 40 + 12 + 16];
        dib32_bf[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib32_bf[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib32_bf[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib32_bf[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib32_bf[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib32_bf[16..20].copy_from_slice(&3u32.to_le_bytes());
        let bmp32_bf = dib_to_bmp(&dib32_bf).expect("valid 32bpp BI_BITFIELDS DIB");
        assert_eq!(u32::from_le_bytes(bmp32_bf[10..14].try_into().unwrap()), 66);

        // 2x2 32bpp CF_DIBV5 (biSize = 124 includes masks + 16 pixel bytes) WITH biClrUsed = 3.
        let mut dibv5 = vec![0u8; 124 + 16];
        dibv5[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5[4..8].copy_from_slice(&2i32.to_le_bytes());
        dibv5[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        dibv5[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5[16..20].copy_from_slice(&3u32.to_le_bytes());
        dibv5[32..36].copy_from_slice(&3u32.to_le_bytes());
        let bmpv5 = dib_to_bmp(&dibv5).expect("valid 32bpp CF_DIBV5 with clr_used=3");
        assert_eq!(u32::from_le_bytes(bmpv5[10..14].try_into().unwrap()), 138);

        // 2x2 32bpp CF_DIB with BI_ALPHABITFIELDS (compression = 6, 16 mask bytes + 16 pixel bytes).
        let mut dib32_abf = vec![0u8; 40 + 16 + 16];
        dib32_abf[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib32_abf[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib32_abf[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib32_abf[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib32_abf[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib32_abf[16..20].copy_from_slice(&6u32.to_le_bytes());
        let bmp32_abf = dib_to_bmp(&dib32_abf).expect("valid 32bpp BI_ALPHABITFIELDS DIB");
        assert_eq!(u32::from_le_bytes(bmp32_abf[10..14].try_into().unwrap()), 70);

        // Reject invalid biPlanes != 1.
        let mut bad_planes = dib24.clone();
        bad_planes[12..14].copy_from_slice(&2u16.to_le_bytes());
        assert!(dib_to_bmp(&bad_planes).is_none());
        bad_planes[12..14].copy_from_slice(&0u16.to_le_bytes());
        assert!(dib_to_bmp(&bad_planes).is_none());

        // Reject unknown compression (e.g. BI_JPEG = 4, BI_PNG = 5, 99).
        let mut bad_comp = dib24.clone();
        for comp in [4u32, 5, 99] {
            bad_comp[16..20].copy_from_slice(&comp.to_le_bytes());
            assert!(dib_to_bmp(&bad_comp).is_none(), "must reject compression {comp}");
        }

        // Reject oversized palette for 8bpp (clr_used = 257 > 256) and 24bpp BI_RGB (clr_used = 300 > 256).
        let mut bad_pal8 = vec![0u8; 40 + 257 * 4 + 16];
        bad_pal8[0..4].copy_from_slice(&40u32.to_le_bytes());
        bad_pal8[4..8].copy_from_slice(&2i32.to_le_bytes());
        bad_pal8[8..12].copy_from_slice(&2i32.to_le_bytes());
        bad_pal8[12..14].copy_from_slice(&1u16.to_le_bytes());
        bad_pal8[14..16].copy_from_slice(&8u16.to_le_bytes());
        bad_pal8[32..36].copy_from_slice(&257u32.to_le_bytes());
        assert!(dib_to_bmp(&bad_pal8).is_none());

        let mut bad_pal24 = vec![0u8; 40 + 300 * 4 + 16];
        bad_pal24[0..4].copy_from_slice(&40u32.to_le_bytes());
        bad_pal24[4..8].copy_from_slice(&2i32.to_le_bytes());
        bad_pal24[8..12].copy_from_slice(&2i32.to_le_bytes());
        bad_pal24[12..14].copy_from_slice(&1u16.to_le_bytes());
        bad_pal24[14..16].copy_from_slice(&24u16.to_le_bytes());
        bad_pal24[32..36].copy_from_slice(&300u32.to_le_bytes());
        assert!(dib_to_bmp(&bad_pal24).is_none());

        assert!(dib_to_bmp(&[0u8; 20]).is_none());
        assert!(dib_to_bmp(&[0u8; 40]).is_none());
    }

    #[test]
    fn decode_utf16_bounded_never_splits_surrogate_pairs() {
        let sample: Vec<u16> = "A😀B\0".encode_utf16().collect();
        assert_eq!(decode_utf16_bounded(&sample, false, 64), ("A😀B".to_string(), false));
        // 1 byte for 'A' + 4 bytes for '😀' = 5 bytes; cap at 4 bytes must keep only "A".
        let (cut4, trunc4) = decode_utf16_bounded(&sample, false, 4);
        assert_eq!(cut4, "A");
        assert!(trunc4);
        // Cap at 5 bytes fits "A😀" cleanly without 'B'.
        let (cut5, trunc5) = decode_utf16_bounded(&sample, false, 5);
        assert_eq!(cut5, "A😀");
        assert!(trunc5);
        // Externally truncated slice ending on a lone high surrogate must drop it instead of U+FFFD.
        let half_surrogate = [b'A' as u16, 0xD83D];
        let (clean, trunc_half) = decode_utf16_bounded(&half_surrogate, true, 64);
        assert_eq!(clean, "A");
        assert!(trunc_half);
        assert!(!clean.contains('\u{FFFD}'));
    }
}
