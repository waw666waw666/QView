//! The Viewer: one window showing one document. It turns window messages into viewports
//! and navigation, asks the document what is visible, and paints the returned frame.
//!
//! One Viewer per user session: a second one hands its file to the open Preview and exits,
//! and the Helper swaps files the same way (WM_COPYDATA, see `qlite::handover`).
//!
//! Pinning (P, or Pin in the window menu) detaches this window: it gives up the Viewer
//! mutex, stops taking hand-overs and keeps its file, reloading it when it is saved. The next
//! Space opens a fresh Viewer. Unpinning closes it, or makes it the live Preview again when
//! none is open.

use std::{
    cell::RefCell,
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

use qlite::{
    bench::Run,
    cli::ViewerArgs,
    host_frame::HostSpec,
    documents::{
        self,
        file_icons::FileIconKind,
        select::Kind,
        theme::{Choice, Scheme},
        Bitmap, Document, Nav, Rect, SearchHit, ViewMode, Viewport,
    },
    preview::{PaintKind, Pointer},
    shown::{Pin, ShownFile},
    settings::{Change, Settings, UiSettings, WindowRect},
    handover::{self, Unpin, PINNED, PIN_REFUSED, PREVIEW_KEY_CHANGED, RAISE_IF_SHOWING, SHOW_PATH, THEME, UNPINNED, VIEW, VIEWER_MUTEX, VIEWER_WINDOW_CLASS},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::{
            LibraryLoader::GetModuleHandleW,
            ProcessStatus::EmptyWorkingSet,
            SystemInformation::GetTickCount,
            Threading::GetCurrentProcess,
        },
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Input::{
                Ime::{
                    ImmAssociateContextEx, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
                    ImmSetCandidateWindow, ImmSetCompositionWindow, CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT,
                    COMPOSITIONFORM, GCS_COMPSTR, GCS_RESULTSTR, HIMC, IACE_DEFAULT,
                },
                KeyboardAndMouse::*,
            },
            WindowsAndMessaging::*,
        },
    },
};

use super::{
    chrome::{ChromeAction, ChromeContext, ChromeState, CursorKind},
    debug, instance as win_instance,
    paint::{Canvas, Gdi, RectSnapshot, TransitionBlend, TransitionKind},
    placement,
    theme as win_theme, set_trace, start_time, trace,
    watch::{Watch, WM_FILE_CHANGED},
};
use qlite::debug::Event;

struct ActiveTransition {
    old: RectSnapshot,
    kind: TransitionKind,
    started: Instant,
    duration_ms: u32,
}

#[derive(Clone, Debug)]
enum PendingLeaveAction {
    Dismiss,
    ClosePreviewKey,
    NavigateSibling(i8),
    GoBack,
    GoBackTo(usize),
    SwapPath(PathBuf),
    Reload,
    Pin,
    Unpin,
    OpenAsText,
    OpenAsHex,
    ShowAll,
    SaveConflict,
}

/// Process-wide reading position LRU memory (last 64 long documents: `(lowercase_path, scroll_y)`).
static SCROLL_MEMORY: std::sync::Mutex<Vec<(String, i32)>> = std::sync::Mutex::new(Vec::new());
const MAX_SCROLL_MEMORY: usize = 64;

fn remembers_scroll_kind(kind: &str) -> bool {
    matches!(kind, "markdown" | "pdf" | "docx" | "doc" | "rtf" | "odt" | "text" | "epub" | "html")
}

fn remember_reading_pos(path: &Path, kind: &str, scroll_y: i32) {
    if !remembers_scroll_kind(kind) {
        return;
    }
    let key = path.to_string_lossy().to_lowercase();
    let mut mem = SCROLL_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    mem.retain(|(k, _)| k != &key);
    if scroll_y > 40 {
        if mem.len() >= MAX_SCROLL_MEMORY {
            mem.remove(0);
        }
        mem.push((key, scroll_y));
    }
}

fn lookup_reading_pos(path: &Path, kind: &str) -> Option<i32> {
    if !remembers_scroll_kind(kind) {
        return None;
    }
    let key = path.to_string_lossy().to_lowercase();
    let mem = SCROLL_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    mem.iter().rev().find(|(k, _)| k == &key).map(|(_, y)| *y)
}

struct Viewer {
    /// The file on show, its document, and whether it is pinned.
    shown: ShownFile,
    gdi: Gdi,
    /// Reusable 32-bit top-down off-screen DIB canvas for compositing and 60fps transitions.
    canvas: Canvas,
    /// Modern QView custom chrome state (topbar, rail/dock, outline sidebar, scrollbar, tooltips).
    chrome: ChromeState,
    /// Pending click-on-release mouse press inside an interactive list row.
    list_press: Option<(i32, i32)>,
    /// Active 60fps slide/crossfade document transition (dropped immediately on completion).
    transition: Option<ActiveTransition>,
    /// Optional pdfium.dll path from CLI args (needed for hot-swapping Word exact PDFs).
    pdfium: Option<PathBuf>,
    /// Cached byte size of the shown file (avoids filesystem syscalls on WM_PAINT).
    file_size: Option<u64>,
    /// Cached `(ext, friendly_app_name)` replied by the Helper for the Open button tooltip.
    default_app: Option<(String, String)>,
    start: Instant,
    bench: bool,
    bench_scroll: bool,
    /// Debug mode: when the current file was handed over, until its first paint is logged.
    swapped_at: Option<Instant>,
    /// The live Preview was closed and this Viewer waits, hidden and empty, for the next file.
    hidden: bool,
    /// The Viewer mutex, held while this is the live Preview and released while pinned.
    mutex: Option<HANDLE>,
    /// While pinned: the watch on the file, for reloading it when it is saved.
    watch: Option<Watch>,
    /// The settings read when this Viewer started, kept current by the Helper: the theme
    /// (tray menu), Fill/Fit choices, and `[ui]` chrome layout.
    settings: Settings,
    /// High-resolution wheel and precision touchpad accumulators (sub-notch pixel remainders).
    wheel_accum_y: i32,
    wheel_accum_x: i32,
    zoom_wheel_accum: i32,
    toc_wheel_accum: i32,
    tab_wheel_accum: i32,
    /// In-document `Ctrl+F` search capsule state.
    search_open: bool,
    search_focused: bool,
    search_select_all: bool,
    search_query: String,
    /// Live uncommitted IME composition string (e.g. Pinyin) displayed underlined inside the search box.
    ime_comp: String,
    search_hits: Vec<SearchHit>,
    search_index: Option<usize>,
    /// Pending UTF-16 high surrogate from `WM_CHAR` for astral characters (e.g. emoji).
    high_surrogate: Option<u16>,
    /// Suppresses the follow-up `WM_SYSCHAR` beep/menu when `WM_SYSKEYDOWN` already handled an Alt+ hotkey.
    suppress_next_syschar: bool,
    /// Inline page-jump digit buffer while bottom-right page pill is in jump mode.
    page_jump: Option<String>,
    /// Last chosen light and dark schemes, preserved across `T` toggle and Follow-System switches.
    last_light_scheme: Scheme,
    last_dark_scheme: Scheme,
    /// Cached outline presence (`outline.len() >= 2`) so `paint` calls `outline()` once per frame.
    has_outline: bool,
    /// Native borderless Win32 RichEdit child overlay for Markdown block / plain-text editing.
    editor: super::md_editor::InlineEditor,
    /// True while interactive editing mode is active for the current document.
    edit_mode: bool,
    /// True once the user modifies text inside an open `RICHEDIT50W` child before committing.
    editor_dirty: bool,
    /// Deferred leave/save action awaiting user choice in the unsaved/conflict confirmation modal.
    pending_leave: Option<PendingLeaveAction>,
    /// Last known `(mtime_ns, byte_len)` of the active editable file for conflict detection.
    disk_stamp: Option<(u128, u64)>,
    /// Suppresses self-triggered `Watch` reload events immediately after QView saves a pinned file.
    suppress_watch_until: Option<Instant>,
    /// True while an off-thread Windows 11 offline OCR request is running.
    ocr_running: bool,
}

/// The window menu's Pin item (a system command id: below 0xF000, low four bits clear).
const IDM_PIN: usize = 0x0010;
/// Timer that lets a burst of writes settle before a pinned window reloads.
const RELOAD_TIMER: usize = 1;
/// A hidden, lingering live Viewer ends when this fires (see [`handover::LINGER_MS`]).
const LINGER_TIMER: usize = 4;
/// Ticks while a text drag is held past the window's top or bottom edge, scrolling it.
const AUTOSCROLL_TIMER: usize = 2;
const AUTOSCROLL_MS: u32 = 30;
const RELOAD_SETTLE_MS: u32 = 300;
/// Repaints an audio preview's clock while it plays (see `Document::repaint_after`).
const MEDIA_TIMER: usize = 3;
/// Shows the custom themed tooltip after 220ms hover on a chrome button.
const TOOLTIP_TIMER: usize = 5;
const TOOLTIP_MS: u32 = 220;
/// Clears the top-center toast pill after 1450ms.
const TOAST_TIMER: usize = 6;
const TOAST_MS: u32 = 1450;
/// Animates the 2px accent progress bar while background Word PDF conversion is running.
const UPGRADE_TIMER: usize = 7;
const UPGRADE_MS: u32 = 45;
/// Clears the subtle outline-jump flash highlight.
const FLASH_TIMER: usize = 8;
const FLASH_MS: u32 = 550;
/// Drives 60fps smooth document transitions (drill-in, back, file swap).
const TRANSITION_TIMER: usize = 9;
const TRANSITION_FRAME_MS: u32 = 16;
const TRANSITION_NAV_MS: u32 = 175;
const TRANSITION_SWAP_MS: u32 = 115;
/// Watchdog timer for off-thread Windows 11 offline OCR requests (ID 10 to avoid colliding with TRANSITION_TIMER = 9).
const OCR_TIMEOUT_TIMER: usize = 10;
const OCR_TIMEOUT_MS: u32 = 25_000;
/// Sent once the mouse leaves the window, after a `TrackMouseEvent` (in Win32::UI::Controls,
/// a feature this crate does not otherwise need).
const WM_MOUSELEAVE: u32 = 0x02A3;

fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Captures the current `doc_rect` pixels from the off-screen canvas before a view change.
fn capture_doc_snapshot(v: &Viewer) -> Option<RectSnapshot> {
    if hosted() || v.bench || v.hidden {
        return None;
    }
    let dr = v.chrome.doc_rect();
    if dr.w <= 0 || dr.h <= 0 {
        return None;
    }
    v.canvas.snapshot_rect(dr)
}

/// Starts a 60fps ease-out-cubic transition from a captured snapshot.
unsafe fn start_transition(hwnd: HWND, old: Option<RectSnapshot>, kind: TransitionKind, duration_ms: u32) {
    let Some(old) = old else { return };
    if hosted() {
        return;
    }
    let started = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        if v.bench || v.hidden {
            return false;
        }
        v.transition = Some(ActiveTransition { old, kind, started: Instant::now(), duration_ms });
        true
    });
    if started {
        let _ = SetTimer(hwnd, TRANSITION_TIMER, TRANSITION_FRAME_MS, None);
    }
}

/// Immediately stops any active transition timer and frees its snapshot buffer.
unsafe fn cancel_transition(hwnd: HWND) {
    let _ = KillTimer(hwnd, TRANSITION_TIMER);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.transition = None;
        }
    });
}

/// The preview key from the settings file ([`qlite::hotkey::Hotkey::pack`]): it closes the
/// Preview as Space does. Read when the Preview opens, and changed by the Helper when the
/// settings window saves a new one.
static PREVIEW_KEY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(qlite::hotkey::vk::SPACE as u32);

unsafe fn current_mods() -> qlite::helper::Modifiers {
    let down = |k: VIRTUAL_KEY| GetKeyState(k.0 as i32) < 0;
    qlite::helper::Modifiers {
        ctrl: down(VK_CONTROL),
        shift: down(VK_SHIFT),
        alt: down(VK_MENU),
        win: down(VK_LWIN) || down(VK_RWIN),
    }
}

/// What this key press does, from the shared key map (the preview key comes first).
unsafe fn key_action(vk: VIRTUAL_KEY) -> Option<qlite::hotkey::Action> {
    let held = current_mods();
    qlite::hotkey::Hotkey::unpack(PREVIEW_KEY.load(std::sync::atomic::Ordering::Relaxed)).action(vk.0, held)
}

fn qview_title(shown: &ShownFile) -> String {
    let trail = shown.preview().document().subview_trail();
    let name = if trail.is_empty() {
        shown.title().to_string()
    } else {
        format!("{} / {}", shown.title(), trail.join(" / "))
    };
    if shown.pinned() {
        format!("已钉住: {name} - QView")
    } else {
        format!("{name} - QView")
    }
}

/// Active on-disk path: prefers the innermost drilled-in folder child over the outer container.
fn active_path(v: &Viewer) -> PathBuf {
    v.shown
        .preview()
        .document()
        .subview_path()
        .unwrap_or_else(|| v.shown.path().to_path_buf())
}

/// Cached file size for the currently displayed document (folder child or top-level file;
/// `None` for folders and archive subviews that have no direct on-disk path).
fn active_file_size(v: &Viewer) -> Option<u64> {
    let doc = v.shown.preview().document();
    if doc.in_subview() {
        doc.subview_path().and_then(|p| query_file_size(&p))
    } else {
        query_file_size(v.shown.path())
    }
}

/// True when viewing an entry extracted inside an archive (has no real on-disk source path).
fn in_archive_subview(v: &Viewer) -> bool {
    let doc = v.shown.preview().document();
    doc.in_subview() && doc.subview_path().is_none()
}

/// Synchronizes cached metadata (`disk_stamp`, `file_size`, `has_outline`) with the currently
/// active document (outer file or drilled-in folder child).
fn sync_doc_meta(v: &mut Viewer) {
    let ap = active_path(v);
    v.disk_stamp = if in_archive_subview(v) {
        None
    } else {
        super::decoder_broker::file_mtime_and_len(&ap)
    };
    v.file_size = active_file_size(v);
    v.has_outline = v.shown.preview().outline().len() >= 2;
}

/// Unified edit eligibility check: document supports editing, not inside an archive subview,
/// extension is on the strict edit allowlist, and not a temporary clipboard-staging file.
fn can_edit_active(v: &Viewer) -> bool {
    if in_archive_subview(v) || !v.shown.preview().supports_edit() {
        return false;
    }
    let ap = active_path(v);
    handover::is_allowed_edit_ext(&ap) && !super::helper::is_clipboard_staging_path(&ap)
}

/// Unified OCR eligibility check: image document, not inside an archive subview, and extension
/// is on the strict OCR allowlist.
fn can_ocr_active(v: &Viewer) -> bool {
    if in_archive_subview(v) || v.shown.preview().document().view_key() != Some("image") {
        return false;
    }
    handover::is_allowed_ocr_ext(&active_path(v))
}

/// True while the modal unsaved-changes or save-conflict prompt is displayed.
fn is_prompt_open() -> bool {
    !hosted() && STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.chrome.is_prompt_open()))
}

/// Temporarily detaches the active [`InlineEditor`] out of `STATE` so Win32 RichEdit calls
/// never execute while `STATE`'s `RefCell` is borrowed.
fn take_editor() -> super::md_editor::InlineEditor {
    STATE.with(|s| {
        s.borrow_mut()
            .as_mut()
            .map(|v| std::mem::take(&mut v.editor))
            .unwrap_or_default()
    })
}

/// Restores a detached [`InlineEditor`] back into `STATE`.
fn put_editor(ed: super::md_editor::InlineEditor) {
    let mut stray = Some(ed);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            if let Some(ed) = stray.take() {
                v.editor = ed;
            }
        }
    });
}

/// Closes any open `InlineEditor` strictly outside any `STATE` borrow.
fn close_editor_detached() {
    let mut ed = take_editor();
    ed.close();
    put_editor(ed);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.editor_dirty = false;
        }
    });
}

/// Applies the active QView theme to an open `InlineEditor` strictly outside any `STATE` borrow.
fn apply_editor_theme_detached() {
    let ui = documents::theme::ui_colors();
    let pal = documents::theme::palette();
    let ed = take_editor();
    if ed.is_open() {
        ed.apply_theme(&ui, &pal);
    }
    put_editor(ed);
}

/// Resolves the active colour scheme from `theme` (`System` / `Light` / `Dark`), `ui_scheme`,
/// and the remembered light/dark scheme preferences.
fn resolve_effective_scheme(theme: Choice, ui_scheme: Scheme, last_light: Scheme, last_dark: Scheme) -> Scheme {
    match theme {
        Choice::System => {
            if win_theme::system_dark() {
                last_dark
            } else {
                last_light
            }
        }
        Choice::Light => {
            if ui_scheme.is_dark() {
                last_light
            } else {
                ui_scheme
            }
        }
        Choice::Dark => {
            if ui_scheme.is_dark() {
                ui_scheme
            } else {
                last_dark
            }
        }
    }
}

/// Associates or detaches the Win32 IME context on the Viewer window.
/// Disabled during normal browsing so single-key shortcuts (`M`, `R`, `B`, `T`, `Space`, `F`)
/// are never intercepted by Chinese IME; enabled only while `Ctrl+F` search input has focus.
/// Must NEVER be called while `STATE` is borrowed.
unsafe fn set_ime_enabled(hwnd: HWND, enabled: bool) {
    let flags = if enabled { IACE_DEFAULT } else { 0 };
    let _ = ImmAssociateContextEx(hwnd, HIMC::default(), flags);
}

/// Positions the Windows IME composition & candidate popup right below the active search capsule.
/// Must NEVER be called while `STATE` is borrowed.
unsafe fn update_ime_pos(hwnd: HWND) {
    let anchor = STATE.with(|s| {
        let s = s.borrow();
        let v = s.as_ref()?;
        if !v.search_open || !v.search_focused {
            return None;
        }
        v.chrome.search_ime_anchor().or_else(|| {
            let dr = v.chrome.doc_rect();
            let scale = v.shown.preview().viewport().scale;
            let x = (dr.right() - (280.0 * scale).round() as i32).max(dr.x + 12);
            let y = dr.y + (50.0 * scale).round() as i32;
            Some((x, y))
        })
    });
    let Some((x, y)) = anchor else { return };
    let himc = ImmGetContext(hwnd);
    if !himc.is_invalid() {
        let pt = POINT { x, y };
        let cf = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: pt, rcArea: RECT::default() };
        let _ = ImmSetCompositionWindow(himc, &cf);
        let cand = CANDIDATEFORM {
            dwIndex: 0,
            dwStyle: CFS_CANDIDATEPOS,
            ptCurrentPos: pt,
            rcArea: RECT::default(),
        };
        let _ = ImmSetCandidateWindow(himc, &cand);
        let _ = ImmReleaseContext(hwnd, himc);
    }
}

/// Reads the live IME pre-commit composition string (`GCS_COMPSTR`) from `hwnd`.
/// Must NEVER be called while `STATE` is borrowed.
unsafe fn read_ime_comp_str(hwnd: HWND) -> String {
    let himc = ImmGetContext(hwnd);
    if himc.is_invalid() {
        return String::new();
    }
    let bytes = ImmGetCompositionStringW(himc, GCS_COMPSTR, None, 0);
    let text = if bytes > 0 {
        let units = (bytes as usize) / 2;
        let mut buf = vec![0u16; units];
        let got = ImmGetCompositionStringW(
            himc,
            GCS_COMPSTR,
            Some(buf.as_mut_ptr().cast()),
            (units * 2) as u32,
        );
        if got > 0 {
            let got_units = ((got as usize) / 2).min(buf.len());
            String::from_utf16_lossy(&buf[..got_units])
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let _ = ImmReleaseContext(hwnd, himc);
    text
}

/// Clears all transient chrome state (toast, overflow menu, context menu, hover/tooltip,
/// outline scroll, jump flash, wheel accumulators, search bar, inline page-jump) and stops
/// their async timers so stale UI never leaks across document switches.
fn reset_transient_chrome(hwnd: HWND) {
    close_editor_detached();
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.chrome.reset_transient();
            v.wheel_accum_y = 0;
            v.wheel_accum_x = 0;
            v.zoom_wheel_accum = 0;
            v.toc_wheel_accum = 0;
            v.tab_wheel_accum = 0;
            v.search_open = false;
            v.search_focused = false;
            v.search_select_all = false;
            v.search_query.clear();
            v.ime_comp.clear();
            v.search_hits.clear();
            v.search_index = None;
            v.high_surrogate = None;
            v.page_jump = None;
            v.shown.preview_mut().set_search_highlight("", None);
            v.edit_mode = false;
            v.pending_leave = None;
            v.ocr_running = false;
            sync_doc_meta(v);
        }
    });
    unsafe {
        set_ime_enabled(hwnd, false);
        let _ = KillTimer(hwnd, MEDIA_TIMER);
        let _ = KillTimer(hwnd, TOAST_TIMER);
        let _ = KillTimer(hwnd, UPGRADE_TIMER);
        let _ = KillTimer(hwnd, TOOLTIP_TIMER);
        let _ = KillTimer(hwnd, FLASH_TIMER);
        let _ = KillTimer(hwnd, OCR_TIMEOUT_TIMER);
    }
}

fn query_file_size(path: &Path) -> Option<u64> {
    let meta = qlite::documents::file_access::metadata(path).ok()?;
    meta.is_file().then_some(meta.len())
}

fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Counts pages in a paged document via O(log N) binary search over `page_scroll`.
fn count_pages(doc: &dyn Document, vp: &Viewport) -> usize {
    if doc.page_scroll(vp, 0).is_none() {
        return 0;
    }
    let mut lo = 1usize;
    let mut hi = 1usize;
    while hi < 100_000 && doc.page_scroll(vp, hi).is_some() {
        lo = hi + 1;
        hi *= 2;
    }
    let mut right = hi.min(100_000);
    while lo < right {
        let mid = lo + (right - lo) / 2;
        if doc.page_scroll(vp, mid).is_some() {
            lo = mid + 1;
        } else {
            right = mid;
        }
    }
    lo
}

fn build_meta_text(file_size: Option<u64>, doc: &dyn Document, page_info: Option<(usize, usize)>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if doc.kind() != "folder" {
        if let Some(sz) = file_size {
            parts.push(format_file_size(sz));
        }
    }
    if let Some(badge) = doc.meta_badge() {
        if !badge.is_empty() {
            parts.push(badge);
        }
    }
    let is_pptx = doc.kind() == "pptx";
    if doc.docx_upgrading() {
        parts.push(if is_pptx { "精确打印页转换中...".into() } else { "Word 精确页转换中...".into() });
    } else if let Some(exact) = doc.docx_exact_mode() {
        if is_pptx {
            parts.push(if exact { "精确打印页".into() } else { "极速原生".into() });
        } else {
            parts.push(if exact { "Word 精确页".into() } else { "极速流式".into() });
        }
    }
    if let Some((_, name)) = doc.plugin_pending() {
        parts.push(format!("插件「{name}」转换中..."));
    }
    if let Some(rendered) = doc.html_rendered_mode() {
        parts.push(if rendered { "网页视图".into() } else { "HTML 源码".into() });
    }
    if let Some((_, total)) = page_info {
        if total > 0 {
            parts.push(format!("共 {total} 页"));
        }
    }
    if let Some(enc) = doc.encoding_label() {
        parts.push(enc.into());
    }
    parts.join(" · ")
}

/// Sets Windows 11 rounded corners (attribute 33 = DWMWCP_ROUND) and themed 1px border (34).
unsafe fn apply_win_chrome_attrs(hwnd: HWND) {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
    let round: u32 = 2;
    let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(33), (&round as *const u32).cast(), 4);
    let b = documents::theme::ui_colors().border_strong;
    let border: u32 = b.r as u32 | (b.g as u32) << 8 | (b.b as u32) << 16;
    let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(34), (&border as *const u32).cast(), 4);
}

thread_local! {
    static STATE: RefCell<Option<Viewer>> = const { RefCell::new(None) };
    /// Set while the Preview sits in another program's frame (`--host`, see `qlite::host_frame`).
    static HOSTED: RefCell<Option<HostSpec>> = const { RefCell::new(None) };
    /// A `--host` spec sent just before its path (HOST, then SHOW/TOGGLE/SWITCH): applied only
    /// if that path is shown, so a closed or refused hand-over leaves no hosted window behind.
    static PENDING_HOST: RefCell<Option<HostSpec>> = const { RefCell::new(None) };
    /// Where the window was before a host moved it, to go back there when it closes.
    static BEFORE_HOST: std::cell::Cell<Option<RECT>> = const { std::cell::Cell::new(None) };
}

/// What a path message does to hosting: with a spec just before it, the Preview goes into
/// that frame; without one, a hosted Preview becomes an ordinary one again (Explorer's Space
/// on another file must not land in the host's frame).
unsafe fn host_for_next_show(hwnd: HWND) {
    match PENDING_HOST.with(|p| p.borrow_mut().take()) {
        Some(spec) => {
            let theme = STATE.with(|s| s.borrow().as_ref().map_or(Choice::System, |v| v.settings.theme));
            apply_host(hwnd, spec, theme);
        }
        None => leave_host(hwnd),
    }
}

fn hosted() -> bool {
    HOSTED.with(|h| h.borrow().is_some())
}

/// Puts the Preview in the host's frame: no title bar or border, the host's corners and
/// colours. Works on a window that is open, hidden (lingering) or about to be shown.
unsafe fn apply_host(hwnd: HWND, spec: HostSpec, user_theme: Choice) {
    let dark = spec.dark.unwrap_or_else(|| win_theme::resolve(user_theme));
    documents::theme::set_dark(dark);
    documents::theme::set_host_colours(Some(spec.colours));
    win_theme::title_bar(hwnd, dark);
    let visible = IsWindowVisible(hwnd).as_bool();
    if !hosted() {
        let mut was = RECT::default();
        if GetWindowRect(hwnd, &mut was).is_ok() {
            BEFORE_HOST.with(|b| b.set(Some(was)));
        }
    }
    let style = WS_POPUP.0 | WS_CLIPCHILDREN.0 | if visible { WS_VISIBLE.0 } else { 0 };
    SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);
    let (corners, frame) = (spec.corners, spec.frame);
    HOSTED.with(|h| *h.borrow_mut() = Some(spec));
    host_corners(hwnd, corners);
    let flags = SWP_NOACTIVATE | SWP_FRAMECHANGED;
    match frame {
        Some(f) => {
            // No bigger than all the screens together: the back buffer follows the window size.
            let (w, h) = (GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1), GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1));
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, f.x, f.y, f.width.min(w), f.height.min(h), flags);
        }
        None => {
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags | SWP_NOMOVE | SWP_NOSIZE);
        }
    }
    // The host owns the frame: no Pin button inside it, and restore legacy overlays for hosted mode.
    cancel_transition(hwnd);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.canvas.release();
            v.list_press = None;
            v.shown.preview_mut().set_pinned(None);
            v.shown.preview_mut().set_legacy_overlays(true);
        }
    });
    let _ = InvalidateRect(hwnd, None, false);
}

/// Back to an ordinary Preview where the user last left one (the host's frame is not saved).
unsafe fn leave_host(hwnd: HWND) {
    if HOSTED.with(|h| h.borrow_mut().take()).is_none() {
        return;
    }
    documents::theme::set_host_colours(None);
    let (scheme, accent, saved, ui_cfg) = STATE.with(|s| {
        s.borrow().as_ref().map_or_else(
            || (Scheme::LightClassic, documents::theme::Accent::Ink, None, UiSettings::default()),
            |v| {
                let eff = resolve_effective_scheme(
                    v.settings.theme,
                    v.settings.ui.scheme,
                    v.last_light_scheme,
                    v.last_dark_scheme,
                );
                (eff, v.settings.ui.accent, v.settings.window, v.settings.ui.clone())
            },
        )
    });
    qlite::settings::apply_ui_theme(&ui_cfg);
    if documents::theme::custom_ui().is_none() {
        documents::theme::set_scheme(scheme);
        documents::theme::set_accent(accent);
    }
    win_theme::title_bar(hwnd, documents::theme::is_dark());
    let visible = IsWindowVisible(hwnd).as_bool();
    let style = WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0 | if visible { WS_VISIBLE.0 } else { 0 };
    SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);
    apply_win_chrome_attrs(hwnd);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.shown.preview_mut().set_legacy_overlays(false);
            if !v.bench {
                v.shown.preview_mut().set_pinned(Some(false));
            }
        }
    });
    let flags = SWP_NOACTIVATE | SWP_FRAMECHANGED;
    match BEFORE_HOST.with(|b| b.take()) {
        // Where it was before the host moved it.
        Some(r) => {
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
        }
        // Opened hosted: where an ordinary Preview would open.
        None => {
            let at = placement::initial_rect_for(saved, &ui_cfg);
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, at.x, at.y, at.width, at.height, flags);
        }
    }
}

/// Windows 11 corners (attribute 33) and no coloured border (34); older Windows ignores both.
unsafe fn host_corners(hwnd: HWND, corners: qlite::host_frame::Corners) {
    use qlite::host_frame::Corners;
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
    let pref: u32 = match corners {
        Corners::Round => 2,
        Corners::Small => 3,
        Corners::Square => 1,
    };
    let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(33), (&pref as *const u32).cast(), 4);
    let border: u32 = if hosted() || corners != Corners::Round { 0xFFFF_FFFE } else { 0xFFFF_FFFF };
    let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(34), (&border as *const u32).cast(), 4);
}

/// Tells the host the Preview now shows its file in the frame (`ready=` in the spec), once
/// Windows has composed that frame, so it is on screen when the host hands over.
fn host_ready() {
    let Some(name) = HOSTED.with(|h| h.borrow().as_ref().and_then(|s| s.ready.clone())) else { return };
    // Waits for the next composition pass (one refresh at most).
    let _ = unsafe { windows::Win32::Graphics::Dwm::DwmFlush() };
    set_host_event(&name);
    trace("host ready");
}

/// Tells the host the Preview closed (`closed=` in the spec), so it can animate back.
fn host_closed() {
    let Some(name) = HOSTED.with(|h| h.borrow().as_ref().and_then(|s| s.closed.clone())) else { return };
    set_host_event(&name);
    trace("host closed");
}

fn set_host_event(name: &str) {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr())) {
            let _ = SetEvent(event);
            let _ = windows::Win32::Foundation::CloseHandle(event);
        }
    }
}

pub fn run(args: ViewerArgs, settings: Settings) {
    let start = start_time();
    set_trace(args.trace);
    trace(&format!("start {}", args.file.display()));

    // Held until exit, so the Helper and later Viewers know a Preview is open or opening.
    let (mutex, another) = win_instance::claim(handover::VIEWER_MUTEX);
    if handover::viewer_start(another, args.bench) == handover::ViewerStart::HandOver {
        if let Some(hwnd) = win_instance::viewer_window() {
            if let Some(spec) = &args.host {
                win_instance::send(hwnd, handover::HOST, Some(Path::new(spec)));
            }
            let how = if args.toggle { handover::How::Toggle } else { handover::How::Show };
            let delivered = super::container::deliver(hwnd, how, &args.file);
            if delivered == super::container::Delivered::Answered(win_instance::Answer::Yes) {
                return;
            }
        }
        // The other Viewer is still starting or is going away, or (from inside the
        // AppContainer) couldn't be given the file: show our own window.
    }

    set_date_locale();
    // Window creation pays one-time costs (theme and DWM DLLs, the shell font) that do not
    // depend on the document: pay them on a second thread while the document opens.
    std::thread::spawn(|| unsafe { warm_up() });

    PREVIEW_KEY.store(settings.preview_key.pack(), std::sync::atomic::Ordering::Relaxed);
    let last_light_scheme = if !settings.ui.scheme.is_dark() {
        settings.ui.scheme
    } else {
        Scheme::LightPaper
    };
    let last_dark_scheme = if settings.ui.scheme.is_dark() {
        settings.ui.scheme
    } else {
        Scheme::DarkGraphite
    };
    let initial_scheme = resolve_effective_scheme(
        settings.theme,
        settings.ui.scheme,
        last_light_scheme,
        last_dark_scheme,
    );
    // Before the document opens: apply custom theme (if active) or QView scheme + accent so
    // pictures blend onto the surround.
    qlite::settings::apply_ui_theme(&settings.ui);
    if documents::theme::custom_ui().is_none() {
        documents::theme::set_scheme(initial_scheme);
        documents::theme::set_accent(settings.ui.accent);
    }
    let mut ctx = settings.open_context(args.pdfium.clone());
    // Threads, this window and Windows.
    ctx.host = super::platform::host();
    let opening = Instant::now();
    // After a failed Viewer, a card says so rather than trying the file again.
    let shown = ShownFile::open(&args.file, ctx, args.failed);
    // Where copies out of it come from, should this Viewer copy them itself.
    super::copy_out::note_shown(std::process::id(), &args.file);
    trace(&format!("loaded {}", shown.preview().document().kind()));
    log_open(false, &shown, opening, args.failed);
    let title = qview_title(&shown);
    let file_size = query_file_size(shown.path());
    let disk_stamp = super::decoder_broker::file_mtime_and_len(shown.path());
    let has_outline = shown.preview().outline().len() >= 2;
    let mut shown = shown;
    shown.preview_mut().set_legacy_overlays(false);
    if let Some(key) = shown.preview().document().view_key() {
        shown.preview_mut().set_mode(settings.view_mode(key));
    }
    if !args.bench {
        if let Some(saved_y) = lookup_reading_pos(shown.path(), shown.preview().document().kind()) {
            shown.preview_mut().set_pending_scroll_y(saved_y);
        }
    }
    if args.bench {
        // A bench run cannot be pinned: no Pin button.
        shown.preview_mut().set_pinned(None);
    }
    let window = settings.window;
    let ui_cfg = settings.ui.clone();
    let host = args.host.as_deref().map(HostSpec::parse);
    let user_theme = settings.theme;
    let toc_width = settings.ui.toc_width;
    let pdfium = args.pdfium.clone();
    STATE.with(|s| {
        *s.borrow_mut() = Some(Viewer {
            shown,
            gdi: Gdi::new(),
            canvas: Canvas::new(),
            chrome: ChromeState::new(toc_width),
            list_press: None,
            transition: None,
            pdfium,
            file_size,
            default_app: None,
            start,
            bench: args.bench,
            bench_scroll: args.bench_scroll,
            swapped_at: None,
            hidden: false,
            mutex,
            watch: None,
            settings,
            wheel_accum_y: 0,
            wheel_accum_x: 0,
            zoom_wheel_accum: 0,
            toc_wheel_accum: 0,
            tab_wheel_accum: 0,
            search_open: false,
            search_focused: false,
            search_select_all: false,
            search_query: String::new(),
            ime_comp: String::new(),
            search_hits: Vec::new(),
            search_index: None,
            high_surrogate: None,
            suppress_next_syschar: false,
            page_jump: None,
            last_light_scheme,
            last_dark_scheme,
            has_outline,
            editor: super::md_editor::InlineEditor::new(),
            edit_mode: false,
            editor_dirty: false,
            pending_leave: None,
            disk_stamp,
            suppress_watch_until: None,
            ocr_running: false,
        })
    });

    unsafe { run_window(&title, window, &ui_cfg, host, user_theme) };

    // The window is gone: the next Space may start a fresh Viewer right away.
    if let Some(m) = STATE.with(|s| s.borrow_mut().as_mut().and_then(|v| v.mutex.take())) {
        win_instance::release(m);
    }
    // Audio and video are stopped and let go here, while Media Foundation's threads still
    // run. Left to the process exit, the player's teardown ran after Windows had ended those
    // threads: the Viewer never finished exiting, kept playing with no window, and held
    // qlite.exe and the Viewer mutex.
    let stop = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.preview().document().stop_before_exit()));
    if stop {
        // If letting the player go ever hangs, the process ends anyway.
        std::thread::spawn(|| {
            std::thread::sleep(MEDIA_EXIT_LIMIT);
            end_now();
        });
        drop(STATE.with(|s| s.borrow_mut().take()));
        // Dropping the player only starts its close; let it finish before ending.
        super::media::wait_closed();
    }
    // Every document is let go here (an email deletes the attachment copies it wrote), then
    // the process ends without the DLLs' own exit work. On a Citrix host that work took over
    // three seconds after the window closed, and until the process was gone the Helper took
    // the Preview for still open: the next Space "closed" it and nothing appeared. The debug
    // log is written unbuffered, and window placement was sent to the Helper on WM_DESTROY.
    drop(STATE.with(|s| s.borrow_mut().take()));
    end_now();
}

/// How long a media Viewer may take to stop its player once its window has closed.
const MEDIA_EXIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Ends this Viewer at once, skipping the DLLs' exit work.
fn end_now() {
    unsafe {
        let _ = windows::Win32::System::Threading::TerminateProcess(GetCurrentProcess(), 0);
    }
}

/// Debug mode: a document has opened, in a new Viewer or swapped into this one.
fn log_open(swap: bool, shown: &ShownFile, opening: Instant, failed: bool) {
    debug::emit(|| {
        let (path, doc) = (shown.path(), shown.preview().document());
        let meta = qlite::documents::file_access::metadata(path).ok();
        Event::Open {
            swap,
            file: path,
            size: meta.as_ref().map(|m| m.len()),
            folder: meta.as_ref().is_some_and(|m| m.is_dir()),
            kind: doc.kind(),
            failed,
            open_ms: opening.elapsed().as_secs_f64() * 1000.0,
        }
    });
}

unsafe fn set_title(hwnd: HWND) {
    let Some(title) = STATE.with(|s| s.borrow().as_ref().map(|v| qview_title(&v.shown))) else { return };
    let wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
}

/// A path handed to this Preview: [`SHOW_PATH`] shows it; [`handover::TOGGLE_PATH`] closes the
/// Preview if it shows that path already; [`handover::SWITCH_PATH`] shows it only if the
/// Preview is open. Nonzero if taken, or [`handover::HANDOVER_PROMPTED`] when held by an
/// unsaved-changes confirmation modal.
unsafe fn path_message(hwnd: HWND, tag: usize, path: &Path) -> LRESULT {
    match tag {
        handover::TOGGLE_PATH => {
            let same = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| !v.hidden && same_path(v.shown.path(), path)));
            if same {
                // Closing: the frame stays as it was, and the host hears `closed`.
                PENDING_HOST.with(|p| p.borrow_mut().take());
                if !close_on_preview_key(hwnd) {
                    raise(hwnd);
                    let _ = SetFocus(hwnd);
                    return LRESULT(handover::HANDOVER_PROMPTED as isize);
                }
                LRESULT(1)
            } else {
                if STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.pinned())) {
                    return LRESULT(0);
                }
                if !guard_unsaved(hwnd, PendingLeaveAction::SwapPath(path.to_path_buf())) {
                    PENDING_HOST.with(|p| p.borrow_mut().take());
                    raise(hwnd);
                    let _ = SetFocus(hwnd);
                    return LRESULT(handover::HANDOVER_PROMPTED as isize);
                }
                host_for_next_show(hwnd);
                LRESULT(swap_to_unchecked(hwnd, path) as isize)
            }
        }
        handover::SWITCH_PATH => {
            let open = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| !v.hidden));
            if open {
                if STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.pinned())) {
                    return LRESULT(0);
                }
                if !guard_unsaved(hwnd, PendingLeaveAction::SwapPath(path.to_path_buf())) {
                    PENDING_HOST.with(|p| p.borrow_mut().take());
                    raise(hwnd);
                    let _ = SetFocus(hwnd);
                    return LRESULT(handover::HANDOVER_PROMPTED as isize);
                }
                // Switching keeps the frame unless the switch brings a new spec.
                if PENDING_HOST.with(|p| p.borrow().is_some()) {
                    host_for_next_show(hwnd);
                }
                LRESULT(swap_to_unchecked(hwnd, path) as isize)
            } else {
                PENDING_HOST.with(|p| p.borrow_mut().take());
                LRESULT(1)
            }
        }
        _ => {
            if STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.pinned())) {
                return LRESULT(0);
            }
            if !guard_unsaved(hwnd, PendingLeaveAction::SwapPath(path.to_path_buf())) {
                PENDING_HOST.with(|p| p.borrow_mut().take());
                raise(hwnd);
                let _ = SetFocus(hwnd);
                return LRESULT(handover::HANDOVER_PROMPTED as isize);
            }
            host_for_next_show(hwnd);
            LRESULT(swap_to_unchecked(hwnd, path) as isize)
        }
    }
}

/// Shows another file in this Preview (handed over by the Helper or a second Viewer). A pinned
/// window keeps its file and answers false.
fn swap_to(hwnd: HWND, path: &Path) -> bool {
    if STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.pinned())) {
        return false;
    }
    if !guard_unsaved(hwnd, PendingLeaveAction::SwapPath(path.to_path_buf())) {
        return true;
    }
    swap_to_unchecked(hwnd, path)
}

fn swap_to_unchecked(hwnd: HWND, path: &Path) -> bool {
    if STATE.with(|s| s.borrow().as_ref().is_none_or(|v| v.shown.pinned())) {
        return false;
    }
    trace(&format!("swap {}", path.display()));
    close_editor_detached();
    let mut was_hidden = false;
    let mut recenter_ui: Option<UiSettings> = None;
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let mut old_snap: Option<RectSnapshot> = None;
    let swapped = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        if !v.hidden {
            remember_reading_pos(&active_path(v), v.shown.preview().document().kind(), v.shown.preview().viewport().scroll_y);
        }
        v.edit_mode = false;
        let should_transition = visible && !v.hidden && !v.bench && !hosted() && !v.shown.pinned() && !same_path(v.shown.path(), path);
        let pre_snap = if should_transition { capture_doc_snapshot(v) } else { None };
        let opening = Instant::now();
        if !v.shown.swap(path) {
            return false;
        }
        old_snap = pre_snap;
        v.list_press = None;
        super::copy_out::note_shown(std::process::id(), path);
        was_hidden = std::mem::take(&mut v.hidden);
        sync_doc_meta(v);
        v.shown.preview_mut().set_legacy_overlays(hosted());
        if hosted() {
            // The host owns the frame: no Pin button inside it.
            v.shown.preview_mut().set_pinned(None);
        } else if was_hidden && !v.settings.ui.remember_window_size {
            recenter_ui = Some(v.settings.ui.clone());
        }
        if let Some(key) = v.shown.preview().document().view_key() {
            // As last saved: a change in a pinned window or the settings window is sent here.
            v.shown.preview_mut().set_mode(v.settings.view_mode(key));
        }
        if !v.bench {
            if let Some(saved_y) = lookup_reading_pos(path, v.shown.preview().document().kind()) {
                v.shown.preview_mut().set_pending_scroll_y(saved_y);
            }
        }
        log_open(true, &v.shown, opening, false);
        v.swapped_at = Some(opening);
        true
    });
    if swapped {
        reset_transient_chrome(hwnd);
        maybe_start_word_pdf(hwnd);
        query_default_app(hwnd);
        unsafe {
            if old_snap.is_some() {
                start_transition(hwnd, old_snap, TransitionKind::Swap, TRANSITION_SWAP_MS);
            } else {
                cancel_transition(hwnd);
            }
            set_title(hwnd);
            if let Some(ui) = &recenter_ui {
                if !IsZoomed(hwnd).as_bool() {
                    let at = placement::off_pinned(placement::initial_rect_for(None, ui), &win_instance::pinned_windows());
                    let _ = SetWindowPos(hwnd, None, at.x, at.y, at.width, at.height, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
            // The live Preview stays above pinned windows, even one clicked since it opened.
            raise(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            if was_hidden {
                // Back from lingering: shown without activation, first frame drawn at once.
                let _ = KillTimer(hwnd, LINGER_TIMER);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = UpdateWindow(hwnd);
            }
            if hosted() {
                let _ = UpdateWindow(hwnd);
                host_ready();
            }
        }
    }
    swapped
}

/// F or a click on the Fill / Fit toggle: saves the choice the Preview just made, for the
/// next Preview of that kind (this window and pinned ones keep what they show).
fn save_view_change() {
    let change = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut().filter(|v| !v.bench)?;
        let (key, mode) = v.shown.preview_mut().take_view_change()?;
        // The next file handed to this window opens the same way.
        v.settings.set_view_mode(key, mode);
        Some((key, mode))
    });
    let Some((key, mode)) = change else { return };
    trace(&format!("view {key} = {}", mode.name()));
    super::settings_save::save(Change::View(key, mode));
}

/// Saves a volume set on the media preview's slider or speaker, once the mouse button is up
/// (a drag along the slider is one save). The next file this window opens plays as loud.
fn save_volume_change() {
    let volume = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut().filter(|v| !v.bench)?;
        let volume = v.shown.take_volume()?;
        v.settings.volume = volume;
        Some(volume)
    });
    let Some(volume) = volume else { return };
    trace(&format!("volume = {volume}"));
    super::settings_save::save(Change::Volume(volume));
}

/// F: switches between Fill and Fit.
fn toggle_view(hwnd: HWND) {
    let switched = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        v.shown.preview_mut().toggle_view().then(|| v.shown.preview().viewport().mode)
    });
    if let Some(mode) = switched {
        save_view_change();
        show_toast(hwnd, if mode == ViewMode::Fit { "适应整页" } else { "铺满宽度" });
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// The mouse moved with no button down, or left the window (-1, -1): updates interactive
/// hover state across overlay buttons, sheet tabs and document rows, syncing the cursor.
fn hover(hwnd: HWND, x: i32, y: i32) {
    if STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.shown.preview_mut().hover_doc(x, y, &v.gdi))) {
        unsafe {
            if x >= 0 && y >= 0 {
                set_pointer(hwnd);
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// To the top of the topmost band, without taking the focus.
/// Windows paths compare without regard to case.
fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
}

/// Space or the preview key: closes the Preview. A pinned window stays open; Esc or the close
/// box close it. Returns `false` when deferred by the unsaved-changes confirmation modal.
unsafe fn close_on_preview_key(hwnd: HWND) -> bool {
    if STATE.with(|s| s.borrow().as_ref().is_none_or(|v| v.shown.closes_on_space())) {
        if !guard_unsaved(hwnd, PendingLeaveAction::ClosePreviewKey) {
            return false;
        }
        dismiss_unchecked(hwnd);
    }
    true
}

/// The live Preview closes. Its Viewer does not exit at once: it hides, lets go of the document
/// and gives its pages back, and waits [`handover::LINGER_MS`] for the next file, which the
/// Helper then hands over to it (no process start). Pinned windows, audio and video (the
/// player must be fully stopped), bench runs and a Viewer already hidden end as before.
unsafe fn dismiss(hwnd: HWND) {
    if !guard_unsaved(hwnd, PendingLeaveAction::Dismiss) {
        return;
    }
    dismiss_unchecked(hwnd);
}

unsafe fn dismiss_unchecked(hwnd: HWND) {
    // Already hidden (the Helper's Esc came after the window's own): nothing to do.
    if STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.hidden)) {
        return;
    }
    close_editor_detached();
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            remember_reading_pos(&active_path(v), v.shown.preview().document().kind(), v.shown.preview().viewport().scroll_y);
            v.edit_mode = false;
        }
    });
    let lingers = STATE.with(|s| {
        s.borrow().as_ref().is_some_and(|v| {
            !v.bench && v.shown.lingers() && !v.shown.preview().document().stop_before_exit()
        })
    });
    cancel_transition(hwnd);
    if !lingers {
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                v.list_press = None;
                v.canvas.release();
            }
        });
        reset_transient_chrome(hwnd);
        let _ = DestroyWindow(hwnd);
        return;
    }
    // Placement is remembered as it would be on exit.
    // Call placement::save(hwnd) OUTSIDE the STATE borrow so SAVE_SETTING IPC never runs
    // while STATE is mutably borrowed (preventing RefCell reentrancy aborts).
    let save_place = STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            let should_save = v.shown.remembers_place() && v.settings.ui.remember_window_size && !hosted();
            v.list_press = None;
            v.canvas.release();
            v.shown.retire();
            v.hidden = true;
            should_save
        } else {
            false
        }
    });
    if save_place {
        placement::save(hwnd);
    }
    reset_transient_chrome(hwnd);
    let _ = ShowWindow(hwnd, SW_HIDE);
    host_closed();
    // The next file may come from Explorer: an ordinary Preview again.
    leave_host(hwnd);
    let _ = EmptyWorkingSet(GetCurrentProcess());
    let _ = SetTimer(hwnd, LINGER_TIMER, handover::LINGER_MS, None);
    debug::emit(|| Event::Retired);
    // The Helper may not know: the close can come from this window's own key.
    if let Some(helper) = win_instance::helper_window() {
        win_instance::send_blocking(helper, handover::RETIRED, None);
    }
    trace("retired");
}

unsafe fn raise(hwnd: HWND) {
    let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
}

/// Opens the file on show again, keeping the scroll position and zoom (F5, or a pinned
/// window's file was saved). Returns `true` when reload executed, `false` if blocked by prompt.
fn reload(hwnd: HWND) -> bool {
    if !guard_unsaved(hwnd, PendingLeaveAction::Reload) {
        return false;
    }
    reload_unchecked(hwnd);
    true
}

fn reload_unchecked(hwnd: HWND) {
    close_editor_detached();
    unsafe {
        cancel_transition(hwnd);
    }
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            trace(&format!("reload {}", v.shown.path().display()));
            let opening = Instant::now();
            v.list_press = None;
            v.edit_mode = false;
            v.pending_leave = None;
            // An editor may have replaced the file: a contained Viewer's handle on it points at
            // the old one, so file access reaches for the new one.
            qlite::documents::file_access::refresh(v.shown.path());
            v.shown.reload();
            v.shown.preview_mut().set_legacy_overlays(hosted());
            sync_doc_meta(v);
            log_open(true, &v.shown, opening, false);
        }
    });
    reset_transient_chrome(hwnd);
    maybe_start_word_pdf(hwnd);
    query_default_app(hwnd);
    unsafe {
        set_title(hwnd);
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// "Show all" on a preview that stopped at a cap: the file opens again with every part, kept
/// where it was. A document that reads its rest on a thread (a sheet) shows its first rows
/// straight away; one that doesn't holds the window for as long as reading it takes.
fn show_all(hwnd: HWND) {
    if !guard_unsaved(hwnd, PendingLeaveAction::ShowAll) {
        return;
    }
    show_all_unchecked(hwnd);
}

fn show_all_unchecked(hwnd: HWND) {
    close_editor_detached();
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            trace(&format!("show all {}", v.shown.path().display()));
            let opening = Instant::now();
            v.edit_mode = false;
            qlite::documents::file_access::refresh(v.shown.path());
            v.shown.show_all();
            sync_doc_meta(v);
            log_open(true, &v.shown, opening, false);
        }
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// P or the window menu's Pin: pins the live Preview, or unpins a pinned one.
fn toggle_pin(hwnd: HWND) {
    // A hosted Preview belongs to its host's frame.
    if hosted() {
        return;
    }
    let (pinned, bench) = STATE.with(|s| s.borrow().as_ref().map_or((false, true), |v| (v.shown.pinned(), v.bench)));
    if bench {
        return;
    }
    if pinned {
        unpin(hwnd);
    } else {
        pin(hwnd);
    }
}

fn pin(hwnd: HWND) {
    let others = win_instance::pinned_windows().len();
    let (already_pinned, allowed) = STATE.with(|s| {
        let pinned = s.borrow().as_ref().is_some_and(|v| v.shown.pinned());
        (pinned, !pinned && handover::pin_allowed(others))
    });
    if already_pinned {
        return;
    }
    if !allowed {
        show_toast(hwnd, "最多同时钉住 3 个窗口");
        if let Some(helper) = win_instance::helper_window() {
            win_instance::send(helper, PIN_REFUSED, None);
        }
        return;
    }
    if !guard_unsaved(hwnd, PendingLeaveAction::Pin) {
        return;
    }
    pin_unchecked(hwnd);
}

fn pin_unchecked(hwnd: HWND) {
    close_editor_detached();
    let others = win_instance::pinned_windows().len();
    let pinned = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let opening = Instant::now();
        let outcome = v.shown.pin(others);
        if outcome == (Pin::Pinned { reloaded: true }) {
            v.edit_mode = false;
            v.shown.preview_mut().set_legacy_overlays(hosted());
            sync_doc_meta(v);
            log_open(true, &v.shown, opening, false);
        }
        Some(outcome)
    });
    let Some(Pin::Pinned { .. }) = pinned else {
        if pinned == Some(Pin::Refused) {
            show_toast(hwnd, "最多同时钉住 3 个窗口");
            if let Some(helper) = win_instance::helper_window() {
                win_instance::send(helper, PIN_REFUSED, None);
            }
        }
        return;
    };
    win_instance::set_pinned(hwnd, true);
    let path = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        // The next Viewer claims the mutex afresh and opens its own window.
        if let Some(m) = v.mutex.take() {
            win_instance::release(m);
        }
        Some(v.shown.path().to_path_buf())
    });
    let Some(path) = path else { return };
    if let Some(helper) = win_instance::helper_window() {
        win_instance::send(helper, PINNED, None);
    }
    let watch = Watch::start(hwnd, &path);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.watch = watch;
        }
    });
    show_toast(hwnd, "已钉住独立窗口");
    unsafe {
        set_title(hwnd);
        check_pin_item(hwnd, true);
        // The Pin button now says Pinned (and the document may have been reopened as a copy).
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn unpin(hwnd: HWND) {
    let live_open = win_instance::held(VIEWER_MUTEX);
    if handover::unpin(live_open) == Unpin::Close && !guard_unsaved(hwnd, PendingLeaveAction::Unpin) {
        return;
    }
    unpin_unchecked(hwnd);
}

fn unpin_unchecked(hwnd: HWND) {
    let live_open = win_instance::held(VIEWER_MUTEX);
    if handover::unpin(live_open) == Unpin::Close {
        close_editor_detached();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    }
    let (mutex, another) = win_instance::claim(VIEWER_MUTEX);
    if another {
        // A Viewer started in the meantime: it is the live Preview, so this one closes.
        if let Some(m) = mutex {
            win_instance::release(m);
        }
        if !guard_unsaved(hwnd, PendingLeaveAction::Unpin) {
            return;
        }
        close_editor_detached();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    }
    let what = STATE.with(|s| s.borrow_mut().as_mut().map_or(Unpin::Close, |v| v.shown.unpin(false)));
    if what == Unpin::Close {
        if let Some(m) = mutex {
            win_instance::release(m);
        }
        close_editor_detached();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    }
    win_instance::set_pinned(hwnd, false);
    let path = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        v.mutex = mutex;
        if let Some(w) = v.watch.take() {
            w.stop();
        }
        Some(v.shown.path().to_path_buf())
    });
    let Some(path) = path else { return };
    if let Some(helper) = win_instance::helper_window() {
        win_instance::send(helper, UNPINNED, Some(&path));
    }
    show_toast(hwnd, "已取消钉住");
    unsafe {
        let _ = KillTimer(hwnd, RELOAD_TIMER);
        set_title(hwnd);
        check_pin_item(hwnd, false);
        let _ = InvalidateRect(hwnd, None, false);
        raise(hwnd);
    }
}

/// Adds Pin to the window menu (right-click the title bar, or Alt+Space).
unsafe fn add_pin_item(hwnd: HWND) {
    let menu = GetSystemMenu(hwnd, false);
    if menu.0.is_null() {
        return;
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, IDM_PIN, w!("置顶窗口\tP"));
}

unsafe fn check_pin_item(hwnd: HWND, checked: bool) {
    let menu = GetSystemMenu(hwnd, false);
    if !menu.0.is_null() {
        let flag = if checked { MF_CHECKED } else { MF_UNCHECKED };
        CheckMenuItem(menu, IDM_PIN as u32, (MF_BYCOMMAND | flag).0);
    }
}

/// Creates and destroys a hidden window and measures text in the UI font, so the main
/// thread's real window and first paint find the DLLs loaded and the font cached.
unsafe fn warm_up() {
    trace("warm-up begin");
    let hinst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
    let class = w!("qlite_warmup");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(warm_up_proc),
        hInstance: hinst,
        lpszClassName: class,
        ..Default::default()
    };
    RegisterClassExW(&wc);
    if let Ok(hwnd) =
        CreateWindowExW(WINDOW_EX_STYLE(0), class, w!(""), WS_OVERLAPPEDWINDOW, 0, 0, 100, 100, None, None, hinst, None)
    {
        let _ = DestroyWindow(hwnd);
    }
    let mdc = CreateCompatibleDC(None);
    let font = CreateFontW(
        -15,
        0,
        0,
        0,
        FW_NORMAL.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        0,
        w!("Microsoft YaHei UI"),
    );
    let old = SelectObject(mdc, font);
    let mut size = windows::Win32::Foundation::SIZE::default();
    let sample: Vec<u16> = "Ag".encode_utf16().collect();
    let _ = GetTextExtentPoint32W(mdc, &sample, &mut size);
    SelectObject(mdc, old);
    let _ = DeleteObject(font);
    let _ = DeleteDC(mdc);
    trace("warm-up done");
}

extern "system" fn warm_up_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe fn run_window(
    title: &str,
    saved: Option<WindowRect>,
    ui: &UiSettings,
    host: Option<HostSpec>,
    user_theme: Choice,
) {
    let hinst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
    let class_name: Vec<u16> = VIEWER_WINDOW_CLASS.encode_utf16().chain(Some(0)).collect();
    let class = PCWSTR(class_name.as_ptr());
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        lpszClassName: class,
        // Double-clicks select a word (or toggle image Fit/Fill).
        style: CS_DBLCLKS,
        ..Default::default()
    };
    RegisterClassExW(&wc);

    let wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    // QuickLook-style dead-center opening (or saved placement when remembered), stepped off pinned windows.
    let at = placement::off_pinned(placement::initial_rect_for(saved, ui), &win_instance::pinned_windows());
    let Ok(hwnd) = CreateWindowExW(
        // Topmost: the Viewer is started from the background (the Helper) and shown without
        // activation, so Windows would otherwise put it behind the Explorer window that has
        // the focus. A Preview is short-lived and closes on Space/Esc.
        WS_EX_TOPMOST,
        class,
        PCWSTR(wide.as_ptr()),
        // Not WS_VISIBLE: show and paint in one step below rather than waiting for WM_PAINT
        // to come off the queue after everything else. WS_CLIPCHILDREN keeps parent repaints
        // from painting over an active child RICHEDIT50W overlay.
        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        at.x,
        at.y,
        at.width,
        at.height,
        None,
        None,
        hinst,
        None,
    ) else {
        return;
    };
    // Detach IME during normal browsing so single-key shortcuts are never eaten by Chinese IME;
    // re-attached dynamically only while Ctrl+F search input has focus.
    set_ime_enabled(hwnd, false);
    // Title bar & Win11 rounded corners to match, before the window is first shown.
    win_theme::title_bar(hwnd, documents::theme::is_dark());
    if let Some(spec) = host {
        apply_host(hwnd, spec, user_theme);
    } else {
        apply_win_chrome_attrs(hwnd);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
    // Pictures decoded off the paint path repaint this window when they are ready.
    super::platform::set_wake_window(hwnd);
    // If initial DOCX open ran before `hwnd` existed, kick off Word exact PDF conversion now.
    maybe_start_word_pdf(hwnd);
    query_default_app(hwnd);
    // The window exists: a Helper waiting to hand over a file can do it now.
    win_instance::signal_ready();
    trace("window created");
    let scale = placement::scale_of(hwnd);
    let slop = GetSystemMetrics(SM_CXDRAG).max(GetSystemMetrics(SM_CYDRAG));
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.shown.preview_mut().set_scale(scale);
            v.shown.preview_mut().set_drag_slop(slop);
        }
    });
    // Shown without activation: Explorer keeps the keyboard, so Space/Esc and (later) the
    // arrow keys still go there. Clicking the Preview gives it focus as usual.
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    // And raised to the top of the topmost band, still without taking the focus.
    raise(hwnd);
    // Sends WM_PAINT straight to wndproc: the first frame is drawn before the loop starts.
    let _ = UpdateWindow(hwnd);
    host_ready();
    // The icon after the first frame, so loading it never delays the first pixel.
    set_icons(hwnd);
    add_pin_item(hwnd);

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

/// The app icon on the title bar, taskbar and Alt+Tab, at the window's DPI. Windows keeps
/// the handles until the process ends, which is when a Viewer's window closes.
unsafe fn set_icons(hwnd: HWND) {
    let dpi = GetDpiForWindow(hwnd);
    for (which, px) in [(ICON_SMALL, super::icon::small_px(dpi)), (ICON_BIG, super::icon::big_px(dpi))] {
        if let Some(h) = super::icon::load(px) {
            SendMessageW(hwnd, WM_SETICON, WPARAM(which as usize), LPARAM(h.0 as isize));
        }
    }
}

/// Mouse message key state (MK_*; their feature module is not enabled).
const MK_LBUTTON: usize = 0x0001;
const MK_SHIFT: usize = 0x0004;
const MK_CONTROL: usize = 0x0008;
const MK_MBUTTON: usize = 0x0010;

/// Shows a non-intrusive top-center toast pill for 1450ms.
fn show_toast(hwnd: HWND, msg: impl Into<String>) {
    if hosted() {
        return;
    }
    let text = msg.into();
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.chrome.show_toast(text);
        }
    });
    unsafe {
        let _ = SetTimer(hwnd, TOAST_TIMER, TOAST_MS, None);
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// Asks the Helper for the friendly default app name for the current file extension.
fn query_default_app(hwnd: HWND) {
    if hosted() {
        return;
    }
    let ext = STATE.with(|s| {
        s.borrow().as_ref().and_then(|v| {
            let ext = documents::extension(&active_path(v));
            if ext.is_empty() {
                return None;
            }
            if v.default_app.as_ref().is_some_and(|(cached, _)| cached == &ext) {
                return None;
            }
            Some(ext)
        })
    });
    let Some(ext) = ext else { return };
    if let Some(helper) = win_instance::helper_window() {
        let payload = handover::query_default_app(hwnd.0 as isize, &ext);
        let _ = win_instance::send_blocking(helper, handover::QUERY_DEFAULT_APP, Some(Path::new(&payload)));
    }
}

/// If a hybrid DOCX opened before `hwnd` existed (so `request_word_pdf` had no HWND yet),
/// starts the background Word exact-page conversion once `hwnd` is registered.
fn maybe_start_word_pdf(hwnd: HWND) {
    let started = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        if !v.settings.ui.docx_exact_mode {
            return false;
        }
        let doc = v.shown.preview().document();
        if doc.docx_exact_mode() == Some(false) && !doc.docx_upgrading() {
            return v.shown.preview_mut().document_mut().toggle_docx_mode();
        }
        doc.docx_upgrading()
    });
    if started {
        unsafe {
            let _ = SetTimer(hwnd, UPGRADE_TIMER, UPGRADE_MS, None);
        }
    }
}

/// Opens QView settings window via Helper (optionally jumping to `tab`), falling back to
/// raising an open settings window or spawning `--settings [--tab <t>]` when unsandboxed.
fn open_settings(hwnd: HWND, tab: Option<&str>) {
    let tab = tab.map(str::trim).filter(|s| !s.is_empty());
    if let Some(helper) = win_instance::helper_window() {
        let payload = tab.map(Path::new);
        if win_instance::send_blocking(helper, handover::OPEN_SETTINGS, payload) {
            return;
        }
    }
    if !super::container::active() {
        unsafe {
            if let Ok(open) = FindWindowW(w!("qlite_settings"), PCWSTR::null()) {
                if !open.0.is_null() {
                    let _ = ShowWindow(open, SW_RESTORE);
                    let _ = SetForegroundWindow(open);
                    if let Some(t) = tab {
                        let _ = win_instance::send(open, handover::SWITCH_SETTINGS_TAB, Some(Path::new(t)));
                    }
                    return;
                }
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--settings");
            if let Some(t) = tab {
                cmd.arg("--tab").arg(t);
            }
            if cmd.spawn().is_ok() {
                return;
            }
        }
    }
    show_toast(hwnd, "无法打开设置窗口");
}

/// Ctrl+Shift+L or TOC button: toggles the resizable outline sidebar and persists `toc_visible`.
fn toggle_toc(hwnd: HWND) {
    if hosted() {
        return;
    }
    commit_active_editor(hwnd, false);
    let next = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        if v.shown.preview().document().outline().len() < 2 {
            return Some(None);
        }
        v.settings.ui.toc_visible = !v.settings.ui.toc_visible;
        Some(Some(v.settings.ui.toc_visible))
    });
    match next {
        Some(Some(visible)) => {
            super::settings_save::save(Change::TocVisible(visible));
            show_toast(hwnd, if visible { "已展开目录" } else { "已收起目录" });
        }
        Some(None) => show_toast(hwnd, "当前文档无目录大纲"),
        None => {}
    }
}

/// Enter (non-media) or Open button: opens the current file (or drilled-in folder child) with its default Windows application.
fn open_external(hwnd: HWND) {
    use std::os::windows::io::AsRawHandle;
    if STATE.with(|s| s.borrow().as_ref().is_some_and(in_archive_subview)) {
        show_toast(hwnd, "压缩包内文件请先返回列表或导出");
        return;
    }
    let Some(path) = STATE.with(|s| s.borrow().as_ref().map(active_path)) else { return };
    if let Some(helper) = win_instance::helper_window() {
        let anchor_file = super::container::anchor_for(&path);
        let anchor = anchor_file.as_ref().map_or(0, |f| f.as_raw_handle() as isize);
        let payload = handover::viewer_path_request(std::process::id(), hwnd.0 as isize, anchor, &path);
        let accepted = win_instance::send_blocking(helper, handover::OPEN_EXTERNAL, Some(Path::new(&payload)));
        drop(anchor_file);
        if accepted {
            show_toast(hwnd, "正在使用默认应用打开...");
            return;
        }
        if qlite::helper::intake::is_blocked_external_ext(&path) {
            show_toast(hwnd, "出于安全限制，禁止直接运行此类型文件");
            return;
        }
        if super::container::active() || super::sandbox::active() {
            show_toast(hwnd, "出于安全限制，无法打开此文件");
            return;
        }
    }
    if !super::container::active() && !super::sandbox::active() {
        if qlite::helper::intake::is_blocked_external_ext(&path) {
            show_toast(hwnd, "出于安全限制，禁止直接运行此类型文件");
            return;
        }
        let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
        unsafe {
            windows::Win32::UI::Shell::ShellExecuteW(
                hwnd,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
        show_toast(hwnd, "正在使用默认应用打开...");
    }
}

/// Ctrl+L or Folder button: opens Windows Explorer with the current file (or drilled-in folder child) selected.
fn reveal_in_explorer(hwnd: HWND) {
    use std::os::windows::io::AsRawHandle;
    if STATE.with(|s| s.borrow().as_ref().is_some_and(in_archive_subview)) {
        show_toast(hwnd, "压缩包内文件请先返回列表或导出");
        return;
    }
    let Some(path) = STATE.with(|s| s.borrow().as_ref().map(active_path)) else { return };
    if let Some(helper) = win_instance::helper_window() {
        let anchor_file = super::container::anchor_for(&path);
        let anchor = anchor_file.as_ref().map_or(0, |f| f.as_raw_handle() as isize);
        let payload = handover::viewer_path_request(std::process::id(), hwnd.0 as isize, anchor, &path);
        let accepted = win_instance::send_blocking(helper, handover::REVEAL_EXPLORER, Some(Path::new(&payload)));
        drop(anchor_file);
        if accepted {
            show_toast(hwnd, "已在资源管理器中定位");
            return;
        }
        if super::container::active() || super::sandbox::active() {
            show_toast(hwnd, "无法在资源管理器中定位此文件");
            return;
        }
    }
    if !super::container::active() && !super::sandbox::active() {
        let text = path.to_string_lossy();
        if text.contains('"') {
            return;
        }
        let args = format!("/select,\"{text}\"");
        let wide: Vec<u16> = args.encode_utf16().chain(Some(0)).collect();
        unsafe {
            windows::Win32::UI::Shell::ShellExecuteW(
                hwnd,
                w!("open"),
                w!("explorer.exe"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
        show_toast(hwnd, "已在资源管理器中定位");
    }
}

/// Forces opening the currently shown file (or drilled-in folder child) as plain text.
fn open_as_text(hwnd: HWND) {
    if !guard_unsaved(hwnd, PendingLeaveAction::OpenAsText) {
        return;
    }
    open_as_text_unchecked(hwnd);
}

fn open_as_text_unchecked(hwnd: HWND) {
    close_editor_detached();
    let switched = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        let path = active_path(v);
        let mut ctx = v.settings.open_context(v.pdfium.clone());
        ctx.host = super::platform::host();
        ctx.copy_files = v.shown.pinned();
        ctx.show_all = v.shown.shows_all();
        let doc = documents::open_as_text(&path, &ctx);
        v.shown.preview_mut().swap(doc);
        v.shown.preview_mut().set_legacy_overlays(hosted());
        v.list_press = None;
        v.edit_mode = false;
        sync_doc_meta(v);
        true
    });
    if switched {
        reset_transient_chrome(hwnd);
        show_toast(hwnd, "已按纯文本视图打开");
        unsafe {
            cancel_transition(hwnd);
            set_title(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// Switches to the previous (`dir < 0`) or next (`dir > 0`) sibling file in the same folder.
/// Runs strictly OUTSIDE `STATE.borrow_mut()` so Helper IPC never causes RefCell reentrancy.
fn navigate_sibling(hwnd: HWND, dir: i8) {
    if !guard_unsaved(hwnd, PendingLeaveAction::NavigateSibling(dir)) {
        return;
    }
    navigate_sibling_unchecked(hwnd, dir);
}

fn navigate_sibling_unchecked(hwnd: HWND, dir: i8) {
    let info = STATE.with(|s| {
        let s = s.borrow();
        let v = s.as_ref()?;
        Some((
            v.shown.pinned(),
            v.shown.preview().document().in_subview(),
            v.shown.path().to_path_buf(),
        ))
    });
    let Some((pinned, in_subview, path)) = info else { return };
    if in_subview {
        show_toast(hwnd, "子视图中请先返回上级列表");
        return;
    }
    if pinned {
        show_toast(hwnd, "已钉住窗口不支持切换相邻文件");
        return;
    }
    let abs_path = if !super::container::active() && path.is_relative() {
        std::env::current_dir().map(|cwd| cwd.join(&path)).unwrap_or(path)
    } else {
        path
    };
    if let Some(helper) = win_instance::helper_window() {
        use std::os::windows::io::AsRawHandle;
        let anchor_file = super::container::anchor_for(&abs_path);
        let anchor = anchor_file.as_ref().map_or(0, |f| f.as_raw_handle() as isize);
        let payload = handover::sibling_request(std::process::id(), hwnd.0 as isize, anchor, dir, &abs_path);
        let accepted = win_instance::send_blocking(helper, handover::NAVIGATE_SIBLING, Some(Path::new(&payload)));
        drop(anchor_file);
        if accepted {
            return;
        }
        if super::container::active() {
            show_toast(hwnd, "无法切换相邻文件");
            return;
        }
    } else if super::container::active() {
        show_toast(hwnd, "无法切换相邻文件");
        return;
    }
    match super::helper::find_sibling(&abs_path, dir) {
        Some(next_path) => {
            let _ = swap_to(hwnd, &next_path);
        }
        None => {
            show_toast(hwnd, "当前目录没有可切换的相邻文件");
        }
    }
}

/// Forces opening the currently shown file (or drilled-in folder child) in the virtualized Hex viewer.
fn open_as_hex(hwnd: HWND) {
    let precheck = STATE.with(|s| {
        let s = s.borrow();
        let v = s.as_ref()?;
        if v.shown.preview().is_hex() {
            return Some(0u8);
        }
        if in_archive_subview(v) || v.shown.preview().document().kind() == "folder" || v.file_size.is_none() {
            return Some(1u8);
        }
        Some(2u8)
    });
    match precheck {
        None | Some(0) => return,
        Some(1) => {
            show_toast(hwnd, "文件夹或压缩包内文件暂不支持直接切换 Hex 视图");
            return;
        }
        _ => {}
    }
    if !guard_unsaved(hwnd, PendingLeaveAction::OpenAsHex) {
        return;
    }
    open_as_hex_unchecked(hwnd);
}

fn open_as_hex_unchecked(hwnd: HWND) {
    close_editor_detached();
    let outcome = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return None };
        if v.shown.preview().is_hex() {
            return None;
        }
        if in_archive_subview(v) || v.shown.preview().document().kind() == "folder" || v.file_size.is_none() {
            return Some((None, true, false));
        }
        let path = active_path(v);
        let old_snap = capture_doc_snapshot(v);
        let mut ctx = v.settings.open_context(v.pdfium.clone());
        ctx.host = super::platform::host();
        ctx.copy_files = v.shown.pinned();
        ctx.show_all = v.shown.shows_all();
        let doc = documents::open_as_hex(&path, &ctx);
        let is_hex_doc = doc.kind() == "hex";
        v.shown.preview_mut().swap(doc);
        v.shown.preview_mut().set_legacy_overlays(hosted());
        v.list_press = None;
        v.edit_mode = false;
        sync_doc_meta(v);
        Some((old_snap, false, is_hex_doc))
    });
    match outcome {
        Some((_, true, _)) => {
            show_toast(hwnd, "文件夹或压缩包内文件暂不支持直接切换 Hex 视图");
        }
        Some((old_snap, false, is_hex_doc)) => {
            reset_transient_chrome(hwnd);
            show_toast(
                hwnd,
                if is_hex_doc {
                    "已切换十六进制 (Hex) 视图"
                } else {
                    "无法以 Hex 模式打开该文件"
                },
            );
            unsafe {
                if old_snap.is_some() {
                    start_transition(hwnd, old_snap, TransitionKind::Swap, TRANSITION_SWAP_MS);
                } else {
                    cancel_transition(hwnd);
                }
                set_title(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        None => {}
    }
}

/// Ctrl+Shift+H or right-click menu: toggles between virtualized Hex view and normal preview.
fn toggle_hex_mode(hwnd: HWND) {
    let hex_snap = STATE.with(|s| {
        let s = s.borrow();
        let v = s.as_ref()?;
        v.shown.preview().is_hex().then(|| capture_doc_snapshot(v))
    });
    if let Some(old_snap) = hex_snap {
        if reload(hwnd) {
            show_toast(hwnd, "已返回常规预览");
            unsafe {
                if old_snap.is_some() {
                    start_transition(hwnd, old_snap, TransitionKind::Swap, TRANSITION_SWAP_MS);
                }
            }
        }
    } else {
        open_as_hex(hwnd);
    }
}

/// Installs the currently previewed `.qview-ext` or `.qview-theme` extension package.
/// Routes through Helper (`INSTALL_EXTENSION`) when running with Helper/AppContainer,
/// or installs directly in standalone unsandboxed CLI mode.
fn install_extension_action(hwnd: HWND) {
    use std::os::windows::io::AsRawHandle;
    if STATE.with(|s| s.borrow().as_ref().is_some_and(in_archive_subview)) {
        let msg = "压缩包内的扩展文件请先导出后再安装";
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                let _ = v.shown.preview_mut().document_mut().install_extension_done(false, msg);
            }
        });
        show_toast(hwnd, msg);
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    }
    let Some((path, sha)) = STATE.with(|s| {
        let s = s.borrow();
        let v = s.as_ref()?;
        let sha = v.shown.preview().document().extension_sha256().map(str::to_string);
        Some((active_path(v), sha))
    }) else {
        return;
    };
    let Some(sha) = sha else {
        let msg = "无法获取扩展包校验指纹（SHA-256），已拒绝安装";
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                let _ = v.shown.preview_mut().document_mut().install_extension_done(false, msg);
            }
        });
        show_toast(hwnd, msg);
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    };
    let abs_path = if !super::container::active() && path.is_relative() {
        std::env::current_dir().map(|cwd| cwd.join(&path)).unwrap_or(path)
    } else {
        path
    };
    if let Some(helper) = win_instance::helper_window() {
        let anchor_file = super::container::anchor_for(&abs_path);
        let anchor = anchor_file.as_ref().map_or(0, |f| f.as_raw_handle() as isize);
        let payload = handover::install_ext_request(std::process::id(), hwnd.0 as isize, anchor, &sha, &abs_path);
        let accepted = win_instance::send_blocking(helper, handover::INSTALL_EXTENSION, Some(Path::new(&payload)));
        drop(anchor_file);
        if accepted {
            show_toast(hwnd, "正在安装扩展...");
            return;
        }
        if super::container::active() || super::sandbox::active() {
            let msg = "出于安全限制，无法安装此扩展包";
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    let _ = v.shown.preview_mut().document_mut().install_extension_done(false, msg);
                }
            });
            show_toast(hwnd, msg);
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
            return;
        }
    }
    if super::container::active() || super::sandbox::active() {
        let msg = "沙盒模式下需要后台服务运行才能安装扩展";
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                let _ = v.shown.preview_mut().document_mut().install_extension_done(false, msg);
            }
        });
        show_toast(hwnd, msg);
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    }
    let ext_ok = abs_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("qview-ext") || e.eq_ignore_ascii_case("qview-theme"));
    if !ext_ok {
        let msg = "仅支持安装 .qview-ext 或 .qview-theme 扩展包";
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                let _ = v.shown.preview_mut().document_mut().install_extension_done(false, msg);
            }
        });
        show_toast(hwnd, msg);
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    }
    let Some(ext_root) = qlite::extensions::extensions_dir() else {
        let msg = "无法定位扩展安装目录";
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                let _ = v.shown.preview_mut().document_mut().install_extension_done(false, msg);
            }
        });
        show_toast(hwnd, msg);
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    };
    match qlite::extensions::install_from_file(&ext_root, &abs_path, Some(&sha)) {
        Ok(ext) => {
            let has_theme = ext.manifest.kind.has_theme();
            if has_theme {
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
            let msg = if has_theme && ext.manifest.kind.has_plugin() {
                format!("已安装组合扩展「{}」并应用主题", ext.manifest.name)
            } else if has_theme {
                format!("已安装并应用主题「{}」", ext.manifest.name)
            } else {
                format!("已安装格式插件「{}」", ext.manifest.name)
            };
            let was_dark = documents::theme::is_dark();
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    if has_theme {
                        v.settings.ui.custom_theme = ext.manifest.id.clone();
                    }
                    v.settings.ui.runtime_theme_colors = None;
                    v.settings.ui.runtime_plugin_routes.clear();
                    qlite::settings::hydrate_runtime_extensions(&mut v.settings, Some(&ext_root));
                    v.shown.update_context(&v.settings);
                    if has_theme && !hosted() {
                        qlite::settings::apply_ui_theme(&v.settings.ui);
                        if documents::theme::is_dark() != was_dark
                            && !v.shown.preview().document().in_subview()
                            && !v.shown.preview().edit_dirty()
                            && !v.editor.is_open()
                        {
                            v.shown.reload();
                            v.shown.preview_mut().set_legacy_overlays(false);
                            sync_doc_meta(v);
                        }
                    }
                    let _ = v.shown.preview_mut().document_mut().install_extension_done(true, &msg);
                }
            });
            if has_theme && !hosted() {
                win_theme::title_bar(hwnd, documents::theme::is_dark());
                apply_editor_theme_detached();
                unsafe {
                    apply_win_chrome_attrs(hwnd);
                }
            }
            show_toast(hwnd, msg);
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        Err(reason) => {
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    let _ = v.shown.preview_mut().document_mut().install_extension_done(false, &reason);
                }
            });
            show_toast(hwnd, reason);
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
    }
}

/// Executes document side effects queued inside `Document::click` / `Preview::press` safely
/// OUTSIDE `STATE.borrow_mut()` so outgoing IPC / shell calls never cause RefCell reentrancy.
fn run_deferred_actions(hwnd: HWND) {
    use super::platform::DeferredAction;
    for action in super::platform::take_deferred_actions() {
        match action {
            DeferredAction::CopyText(text) => {
                put_on_clipboard(hwnd, &text);
                show_toast(hwnd, "已复制内容");
            }
            DeferredAction::LookUpHash(hex) => {
                let sent = win_instance::helper_window()
                    .is_some_and(|h| win_instance::send_blocking(h, handover::LOOK_UP_HASH, Some(Path::new(&hex))));
                if !sent && !super::container::active() {
                    if let Some(url) = handover::virustotal_url(&hex) {
                        super::update::open_url(&url);
                    }
                }
            }
            DeferredAction::OpenUrl(url) => {
                let trimmed = url.trim();
                if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
                    if !super::container::active() {
                        super::update::open_url(trimmed);
                    } else {
                        show_toast(hwnd, "沙盒模式下无法直接打开外部链接");
                    }
                }
            }
            DeferredAction::ViewerAction(act) => {
                if act == "open_external" {
                    open_external(hwnd);
                } else if act == "reveal_explorer" {
                    reveal_in_explorer(hwnd);
                } else if act == "open_as_text" {
                    open_as_text(hwnd);
                } else if act == "open_as_hex" {
                    open_as_hex(hwnd);
                } else if act == "copy_image" {
                    copy_image_action(hwnd);
                } else if act == "install_extension" {
                    install_extension_action(hwnd);
                } else if act == "open_settings_extensions" {
                    open_settings(hwnd, Some("extensions"));
                } else if act == "open_settings" {
                    open_settings(hwnd, None);
                } else if act == "retry_plugin" {
                    let in_sub = STATE.with(|s| {
                        s.borrow().as_ref().is_some_and(|v| v.shown.preview().document().in_subview())
                    });
                    if !in_sub {
                        reload(hwnd);
                    } else {
                        let retried = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return false };
                            let path = active_path(v);
                            let mut ctx = v.settings.open_context(v.pdfium.clone());
                            ctx.host = super::platform::host();
                            ctx.copy_files = v.shown.pinned();
                            ctx.show_all = v.shown.shows_all();
                            let doc = documents::open(&path, &ctx);
                            v.shown.preview_mut().swap(doc);
                            v.shown.preview_mut().set_legacy_overlays(hosted());
                            true
                        });
                        if retried {
                            reset_transient_chrome(hwnd);
                            unsafe {
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                    }
                } else if let Some(msg) = act.strip_prefix("toast:") {
                    let msg = msg.trim();
                    if !msg.is_empty() {
                        show_toast(hwnd, msg.to_string());
                    }
                }
            }
        }
    }
}

/// M or Office context button: switches between exact print page and fast native mode (DOCX & PPTX).
fn toggle_docx_mode(hwnd: HWND) {
    let outcome = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        if v.shown.preview().document().docx_exact_mode().is_none() {
            return None;
        }
        let is_pptx = v.shown.preview().document().kind() == "pptx";
        let ratio = v.shown.preview().scroll_ratio();
        if !v.shown.preview_mut().document_mut().toggle_docx_mode() {
            return Some((is_pptx, false, None, false));
        }
        let upgrading = v.shown.preview().document().docx_upgrading();
        let exact = v.shown.preview().document().docx_exact_mode();
        let mut rerun_search = false;
        if !upgrading {
            if exact == Some(true) {
                let vkey = v.shown.preview().document().view_key().unwrap_or("pdf");
                v.shown.preview_mut().set_mode(v.settings.view_mode(vkey));
            }
            let dr = v.chrome.doc_rect();
            if dr.w > 0 && dr.h > 0 {
                let (frame, _) = v.shown.preview_mut().paint(dr.w, dr.h, &v.gdi);
                let max_y = (frame.extent.height - dr.h).max(0);
                let target_y = (ratio * max_y as f64).round() as i32;
                v.shown.preview_mut().scroll_to_y(target_y);
            }
            rerun_search = v.search_open && !v.search_query.is_empty();
            if v.search_open {
                v.search_hits.clear();
                v.search_index = None;
                v.shown.preview_mut().set_search_highlight("", None);
            }
        }
        v.has_outline = v.shown.preview().outline().len() >= 2;
        Some((is_pptx, upgrading, exact, rerun_search))
    });
    match outcome {
        Some((is_pptx, true, _, _)) => {
            unsafe {
                let _ = SetTimer(hwnd, UPGRADE_TIMER, UPGRADE_MS, None);
            }
            show_toast(
                hwnd,
                if is_pptx { "正在转换精确打印页..." } else { "正在转换 Word 精确打印页..." },
            );
        }
        Some((is_pptx, false, Some(true), rerun_search)) => {
            if rerun_search {
                run_search_query(hwnd, false);
            }
            show_toast(
                hwnd,
                if is_pptx { "已切换精确打印页" } else { "已切换 Word 精确打印页" },
            );
        }
        Some((is_pptx, false, Some(false), rerun_search)) => {
            if rerun_search {
                run_search_query(hwnd, false);
            }
            show_toast(
                hwnd,
                if is_pptx { "已切换极速原生" } else { "已切换极速流式排版" },
            );
        }
        Some((is_pptx, false, None, _)) => show_toast(
            hwnd,
            if is_pptx { "当前未检测到可用 Office 精确页" } else { "当前未检测到可用 Word 精确页" },
        ),
        None => {}
    }
}

/// M or HTML context button/menu: switches standalone HTML between rendered web view and HTML source.
fn toggle_html_mode(hwnd: HWND) {
    commit_active_editor(hwnd, false);
    let outcome = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        if v.shown.preview().html_rendered_mode().is_none() {
            return None;
        }
        let old_snap = capture_doc_snapshot(v);
        if !v.shown.preview_mut().toggle_html_mode() {
            return None;
        }
        let rerun_search = v.search_open && !v.search_query.is_empty();
        if v.search_open {
            v.search_hits.clear();
            v.search_index = None;
            v.shown.preview_mut().set_search_highlight("", None);
        }
        v.has_outline = v.shown.preview().outline().len() >= 2;
        let rendered = v.shown.preview().html_rendered_mode()?;
        Some((old_snap, rendered, rerun_search))
    });
    if let Some((old_snap, rendered, rerun_search)) = outcome {
        if rerun_search {
            run_search_query(hwnd, false);
        }
        unsafe {
            start_transition(hwnd, old_snap, TransitionKind::Swap, TRANSITION_SWAP_MS);
            let _ = InvalidateRect(hwnd, None, false);
        }
        show_toast(
            hwnd,
            if rendered { "已切换网页渲染视图" } else { "已切换 HTML 源码" },
        );
    }
}

/// C or Clean button: toggles Markdown AI `<think>` / `<UpdateVariable>` default folding.
fn toggle_md_filter_ai(hwnd: HWND) {
    commit_active_editor(hwnd, false);
    let next = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let cur = v.shown.preview().document().md_filter_ai()?;
        let target = !cur;
        v.shown.preview_mut().document_mut().set_md_filter_ai(target).then_some(target)
    });
    if let Some(on) = next {
        show_toast(hwnd, if on { "已折叠 AI 思考块" } else { "已展开 AI 思考块" });
    }
}

/// R or Rotate menu item: rotates an image or PDF document 90 degrees clockwise.
fn rotate_image(hwnd: HWND) {
    let outcome = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        if !v.shown.preview_mut().document_mut().rotate_image_cw() {
            return None;
        }
        let rerun_search = v.search_open && !v.search_query.is_empty();
        Some(rerun_search)
    });
    if let Some(rerun_search) = outcome {
        if rerun_search {
            run_search_query(hwnd, false);
        }
        show_toast(hwnd, "已顺时针旋转 90°");
    }
}

/// `1` key on an image: toggles between true 1:1 native pixel scale and Fit (`1.0`).
fn toggle_actual_size(hwnd: HWND) {
    let msg = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let z1 = v.shown.preview().actual_size_zoom()?;
        let cur = v.shown.preview().viewport().zoom;
        if (cur - z1).abs() < 0.05 {
            if (z1 - 1.0).abs() < 0.05 {
                Some("当前已是 1:1 原始尺寸")
            } else {
                v.shown.preview_mut().set_zoom(1.0);
                Some("适应窗口")
            }
        } else {
            v.shown.preview_mut().set_zoom(z1);
            Some("原始尺寸 1:1")
        }
    });
    if let Some(text) = msg {
        show_toast(hwnd, text);
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// `I` key or image right-click "查看图片信息": toggles the on-demand EXIF / image metadata card.
fn toggle_exif_info(hwnd: HWND) {
    if hosted() {
        return;
    }
    let changed = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        if v.chrome.is_exif_open() {
            v.chrome.close_exif();
            return true;
        }
        let rows = v.shown.preview_mut().exif_info();
        if rows.is_empty() {
            return false;
        }
        v.chrome.close_more_menu();
        v.chrome.close_context_menu();
        v.chrome.close_help();
        v.chrome.close_ocr();
        v.chrome.open_exif(rows);
        true
    });
    if changed {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// `?` / `F1` / `···` menu "快捷键速查": toggles the centered shortcut cheat-sheet overlay.
fn toggle_help_overlay(hwnd: HWND) {
    if hosted() {
        return;
    }
    let changed = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        v.chrome.close_ocr();
        v.chrome.toggle_help();
        true
    });
    if changed {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// Search capsule "仅看匹配" pill: toggles match-only filtering on folder/archive listings.
fn toggle_search_filter(hwnd: HWND) {
    let outcome = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let active = v.shown.preview_mut().toggle_search_filter()?;
        let rerun = v.search_open && !v.search_query.is_empty();
        if active && !rerun {
            v.shown.preview_mut().scroll_to_y(0);
        }
        Some((active, rerun))
    });
    if let Some((active, rerun)) = outcome {
        if rerun {
            run_search_query(hwnd, active);
        }
        show_toast(hwnd, if active { "仅显示匹配项" } else { "显示全部条目" });
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// B or Checkerboard menu item: toggles transparent checkerboard backdrop on an image.
fn toggle_image_checker(hwnd: HWND) {
    let state = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let doc = v.shown.preview_mut().document_mut();
        doc.toggle_image_checker().then(|| doc.image_checker())
    });
    if let Some(on) = state {
        show_toast(hwnd, if on { "已开启透明棋盘格" } else { "已关闭透明棋盘格" });
    }
}

/// T or Theme button: toggles between the remembered light and dark schemes, persisting
/// via `Change::Scheme` so the choice survives restarts and keeps the tray synced.
fn quick_toggle_theme(hwnd: HWND) {
    if hosted() {
        return;
    }
    let (next, had_custom) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return (None, false) };
        let cur_dark = documents::theme::is_dark();
        let had_custom = !v.settings.ui.custom_theme.is_empty() || documents::theme::custom_ui().is_some();
        if !had_custom {
            let cur = documents::theme::scheme();
            if cur.is_dark() {
                v.last_dark_scheme = cur;
            } else {
                v.last_light_scheme = cur;
            }
        }
        let next_scheme = if cur_dark {
            v.last_light_scheme
        } else {
            v.last_dark_scheme
        };
        v.settings.ui.custom_theme.clear();
        v.settings.ui.runtime_theme_colors = None;
        v.settings.ui.scheme = next_scheme;
        v.settings.theme = if next_scheme.is_dark() { Choice::Dark } else { Choice::Light };
        documents::theme::set_custom_ui(None);
        documents::theme::set_scheme(next_scheme);
        (Some(next_scheme), had_custom)
    });
    if let Some(scheme) = next {
        apply_editor_theme_detached();
        win_theme::title_bar(hwnd, scheme.is_dark());
        unsafe {
            apply_win_chrome_attrs(hwnd);
        }
        // Persist strictly outside STATE.borrow_mut() so Helper IPC never re-enters RefCell.
        if had_custom && win_instance::helper_window().is_none() && !super::sandbox::active() {
            if let Some(path) = qlite::settings::default_path() {
                let edits = qlite::settings::unlocked(
                    vec![qlite::settings::Edit::Set {
                        section: "ui",
                        key: "custom_theme",
                        value: "\"\"".to_string(),
                    }],
                    &super::locked_keys(),
                );
                let _ = super::settings_save::locked(|| qlite::settings::save_edits(&path, &edits));
            }
        }
        super::settings_save::save(Change::Scheme(scheme));
        show_toast(hwnd, format!("主题已切换：{}", scheme.label()));
    }
}

/// Ctrl+C or Copy button: copies open OCR text if any, else selected text/cells, else image/video
/// frame (`CF_DIB`), and with `fallback_path` falls back to copying the active file path.
fn copy_action(hwnd: HWND, fallback_path: bool) {
    if !hosted() {
        let ocr_text = STATE.with(|s| {
            let s = s.borrow();
            let v = s.as_ref()?;
            (v.chrome.is_ocr_open() && !v.chrome.ocr_text().is_empty())
                .then(|| v.chrome.ocr_text().to_string())
        });
        if let Some(text) = ocr_text {
            put_on_clipboard(hwnd, &text);
            show_toast(hwnd, "已复制识别文字");
            return;
        }
    }
    let copied = STATE.with(|s| s.borrow_mut().as_mut().and_then(|v| v.shown.preview_mut().copy(&v.gdi)));
    if let Some(text) = copied {
        put_on_clipboard(hwnd, &text);
        show_toast(hwnd, "已复制选中内容");
        return;
    }
    let (img, is_media) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return (None, false) };
        let is_media = v.shown.preview().is_media();
        (v.shown.preview_mut().copy_image(), is_media)
    });
    if let Some(bmp) = img {
        if put_image_on_clipboard(hwnd, &bmp) {
            show_toast(hwnd, if is_media { "已复制视频帧" } else { "已复制图片" });
            return;
        }
        if !fallback_path {
            show_toast(hwnd, if is_media { "复制视频帧失败" } else { "复制图片失败" });
            return;
        }
    }
    if fallback_path {
        copy_file_path_action(hwnd);
    }
}

fn copy_image_action(hwnd: HWND) {
    let (img, is_media) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return (None, false) };
        let is_media = v.shown.preview().is_media();
        (v.shown.preview_mut().copy_image(), is_media)
    });
    if let Some(bmp) = img {
        if put_image_on_clipboard(hwnd, &bmp) {
            show_toast(hwnd, if is_media { "已复制视频帧" } else { "已复制图片" });
        } else {
            show_toast(hwnd, if is_media { "复制视频帧失败" } else { "复制图片失败" });
        }
    } else if is_media {
        show_toast(hwnd, "暂无可截取的视频帧");
    }
}

fn copy_file_path_action(hwnd: HWND) {
    if let Some(path) = STATE.with(|s| s.borrow().as_ref().map(|v| active_path(v).to_string_lossy().into_owned())) {
        put_on_clipboard(hwnd, &path);
        show_toast(hwnd, "已复制路径");
    }
}

fn copy_markdown_table_action(hwnd: HWND) {
    let md = STATE.with(|s| s.borrow_mut().as_mut().and_then(|v| v.shown.preview_mut().copy_markdown()));
    if let Some(text) = md {
        put_on_clipboard(hwnd, &text);
        show_toast(hwnd, "已复制为 Markdown 表格");
    } else {
        show_toast(hwnd, "请先框选需要复制的表格单元格");
    }
}

fn copy_pdf_page_image_action(hwnd: HWND) {
    let bmp = STATE.with(|s| s.borrow_mut().as_mut().and_then(|v| v.shown.preview_mut().copy_page_image()));
    if let Some(bmp) = bmp {
        if put_image_on_clipboard(hwnd, &bmp) {
            show_toast(hwnd, "已复制当前页为高清图片");
        } else {
            show_toast(hwnd, "复制当前页图片失败");
        }
    } else {
        show_toast(hwnd, "复制当前页图片失败");
    }
}

// ---- Inline Markdown / Plain-Text Editing, Atomic Save & Offline OCR ----------------------

/// Commits any live RichEdit text into the document buffer (closing the editor unless
/// `keep_whole_doc` is true and the active editor is a whole-document editor).
fn commit_active_editor(hwnd: HWND, keep_whole_doc: bool) -> bool {
    let mut ed = take_editor();
    if !ed.is_open() {
        put_editor(ed);
        return false;
    }
    let span = ed.active_span().cloned();
    let text = ed.current_text();
    let whole = ed.is_whole_doc();
    let closed = !(keep_whole_doc && whole);
    if closed {
        ed.close();
    }
    put_editor(ed);

    let changed = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        v.editor_dirty = false;
        if let (Some(span), Some(text)) = (span, text) {
            let applied = v.shown.preview_mut().apply_edit_span(&span, &text);
            if applied {
                v.has_outline = v.shown.preview().outline().len() >= 2;
            }
            applied
        } else {
            false
        }
    });
    if closed {
        unsafe {
            if IsWindowVisible(hwnd).as_bool() && GetForegroundWindow() == hwnd {
                let _ = SetFocus(hwnd);
            }
        }
    }
    if changed || closed {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
    changed
}

/// Opens the native RichEdit child editor on `target`.
fn open_editor_for_target(hwnd: HWND, target: qlite::documents::EditTarget) {
    commit_active_editor(hwnd, false);
    let prep = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        if !can_edit_active(v) {
            return None;
        }
        v.chrome.close_more_menu();
        v.chrome.close_context_menu();
        v.chrome.close_exif();
        v.chrome.close_ocr();
        v.chrome.close_help();
        v.page_jump = None;
        let dr = v.chrome.doc_rect();
        let wrap = v.shown.preview().wrap_enabled();
        Some((dr, wrap))
    });
    let Some((dr, wrap)) = prep else { return };
    let ui = documents::theme::ui_colors();
    let pal = documents::theme::palette();
    let mut ed = take_editor();
    let opened = ed.open(hwnd, &target, dr, &ui, &pal, wrap);
    put_editor(ed);
    if opened {
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                v.edit_mode = true;
                v.editor_dirty = false;
            }
        });
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// `Ctrl+E` or topbar "编辑" button: enters or exits edit mode cleanly.
fn toggle_edit_mode(hwnd: HWND) {
    if hosted() {
        return;
    }
    let already_edit = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.edit_mode));
    if already_edit {
        exit_edit_mode(hwnd);
        return;
    }
    let target = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        if !can_edit_active(v) {
            return None;
        }
        v.shown.preview_mut().edit_first_target(&v.gdi)
    });
    if let Some(t) = target {
        let whole = t.whole_doc;
        open_editor_for_target(hwnd, t);
        show_toast(
            hwnd,
            if whole {
                "编辑模式：Ctrl+S 保存 · Esc 完成"
            } else {
                "编辑模式：单击/双击段落可改 · Ctrl+Enter 确认 · Ctrl+S 保存"
            },
        );
    } else {
        show_toast(hwnd, "当前文档不支持直接编辑");
    }
}

fn exit_edit_mode(hwnd: HWND) {
    commit_active_editor(hwnd, false);
    close_editor_detached();
    let dirty = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        v.edit_mode = false;
        v.shown.preview().edit_dirty()
    });
    unsafe {
        if IsWindowVisible(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            let _ = SetFocus(hwnd);
        }
        let _ = InvalidateRect(hwnd, None, false);
    }
    if dirty {
        show_toast(hwnd, "已退出编辑（有未保存更改，按 Ctrl+S 保存）");
    }
}

/// Atomically saves the active edited document via Helper broker (when sandboxed/AppContainer)
/// or directly via [`super::decoder_broker::save_bytes_atomically`] in standalone Medium integrity.
fn save_active_doc(hwnd: HWND, force: bool) -> bool {
    commit_active_editor(hwnd, true);
    let payload = STATE.with(|s| {
        let s = s.borrow();
        let v = s.as_ref()?;
        if !can_edit_active(v) {
            return None;
        }
        let bytes = v.shown.preview().edit_save_bytes()?;
        let path = active_path(v);
        let stamp = v.disk_stamp.unwrap_or((0, 0));
        let dirty = v.shown.preview().edit_dirty();
        Some((path, bytes, stamp, dirty))
    });
    let Some((path, bytes, (mtime_ns, expected_len), dirty)) = payload else {
        return false;
    };
    if !dirty && !force {
        show_toast(hwnd, "当前没有需要保存的更改");
        return true;
    }
    let abs_path = if !super::container::active() && path.is_relative() {
        std::env::current_dir().map(|cwd| cwd.join(&path)).unwrap_or(path)
    } else {
        path
    };
    let status = if super::container::active() || super::sandbox::active() {
        super::decoder_broker::request_save_doc(hwnd, &abs_path, &bytes, mtime_ns, expected_len, force)
    } else {
        super::decoder_broker::save_bytes_atomically(&abs_path, &bytes, mtime_ns, expected_len, force)
    };

    match status {
        handover::SAVE_DOC_OK => {
            // Refresh AppContainer GIVEN handle BEFORE re-reading mtime/len so the new file
            // inode from ReplaceFileW is visible on subsequent saves/conflict checks.
            qlite::documents::file_access::refresh(&abs_path);
            let new_stamp = super::decoder_broker::file_mtime_and_len(&abs_path);
            let new_size = new_stamp.map(|(_, len)| len).or(Some(bytes.len() as u64));
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    v.shown.preview_mut().mark_edit_saved();
                    v.disk_stamp = new_stamp;
                    v.file_size = new_size;
                    v.suppress_watch_until = Some(Instant::now() + std::time::Duration::from_millis(1200));
                }
            });
            show_toast(hwnd, "已保存更改");
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
            true
        }
        handover::SAVE_DOC_CONFLICT => {
            close_editor_detached();
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    v.pending_leave = Some(PendingLeaveAction::SaveConflict);
                    v.chrome.open_prompt(
                        "检测到外部修改冲突",
                        "此文件在打开后已被其他程序修改。是否用当前内容覆盖保存？",
                        "覆盖保存",
                        "放弃并重载",
                        "取消",
                    );
                }
            });
            unsafe {
                let _ = SetFocus(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
            }
            false
        }
        _ => {
            show_toast(hwnd, "保存失败：文件可能为只读或已被其他程序占用");
            false
        }
    }
}

/// Checks for unsaved changes before closing or switching files. Returns `true` if safe to
/// proceed immediately; returns `false` after opening the confirmation modal.
fn guard_unsaved(hwnd: HWND, action: PendingLeaveAction) -> bool {
    let already_prompted = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|v| v.chrome.is_prompt_open() || v.pending_leave.is_some())
    });
    if already_prompted {
        unsafe {
            raise(hwnd);
            let _ = SetFocus(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
        return false;
    }

    commit_active_editor(hwnd, false);
    let dirty = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.preview().edit_dirty()));
    if !dirty {
        return true;
    }
    close_editor_detached();
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.pending_leave = Some(action);
            v.chrome.open_prompt(
                "当前文档有未保存的更改",
                "是否先保存修改再继续？关闭或切换后未保存的内容将会丢失。",
                "保存并继续",
                "放弃更改",
                "取消",
            );
        }
    });
    unsafe {
        raise(hwnd);
        let _ = SetFocus(hwnd);
        let _ = InvalidateRect(hwnd, None, false);
    }
    false
}

/// Executes user choice on the unsaved/conflict modal (`0 = Primary`, `1 = Secondary`, `2 = Cancel`).
fn handle_prompt_choice(hwnd: HWND, choice: u8) {
    let pending = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        v.chrome.close_prompt();
        v.pending_leave.take()
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
    let Some(action) = pending else { return };
    if choice == 2 {
        return;
    }
    if matches!(action, PendingLeaveAction::SaveConflict) {
        if choice == 0 {
            let _ = save_active_doc(hwnd, true);
        } else {
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    v.shown.preview_mut().discard_edits();
                    v.edit_mode = false;
                }
            });
            reload_unchecked(hwnd);
            show_toast(hwnd, "已放弃更改并重新加载最新文件");
        }
        return;
    }
    if choice == 0 {
        if !save_active_doc(hwnd, false) {
            return;
        }
    } else {
        STATE.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                v.shown.preview_mut().discard_edits();
                v.edit_mode = false;
            }
        });
    }
    match action {
        PendingLeaveAction::Dismiss => unsafe { dismiss_unchecked(hwnd) },
        PendingLeaveAction::ClosePreviewKey => unsafe { dismiss_unchecked(hwnd) },
        PendingLeaveAction::NavigateSibling(dir) => navigate_sibling_unchecked(hwnd, dir),
        PendingLeaveAction::GoBack => go_back_subview_unchecked(hwnd),
        PendingLeaveAction::GoBackTo(depth) => go_back_to_depth_unchecked(hwnd, depth),
        PendingLeaveAction::SwapPath(p) => {
            let _ = swap_to_unchecked(hwnd, &p);
        }
        PendingLeaveAction::Reload => reload_unchecked(hwnd),
        PendingLeaveAction::Pin => pin_unchecked(hwnd),
        PendingLeaveAction::Unpin => unpin_unchecked(hwnd),
        PendingLeaveAction::OpenAsText => open_as_text_unchecked(hwnd),
        PendingLeaveAction::OpenAsHex => open_as_hex_unchecked(hwnd),
        PendingLeaveAction::ShowAll => show_all_unchecked(hwnd),
        PendingLeaveAction::SaveConflict => {}
    }
}

/// Drains queued events posted by the subclassed Win32 RichEdit child control,
/// discarding any stale event whose `session_id` does not match the active editor session.
fn handle_editor_events(hwnd: HWND) {
    use super::md_editor::{EditorEvent, InlineEditor};
    for ev in InlineEditor::take_events() {
        let active_id = STATE.with(|s| s.borrow().as_ref().map_or(0, |v| v.editor.active_session_id()));
        if active_id == 0 || ev.session_id() != active_id {
            continue;
        }
        match ev {
            EditorEvent::Commit { span, text, .. } => {
                let mut ed = take_editor();
                let whole = ed.is_whole_doc();
                ed.close();
                put_editor(ed);
                let mut repaint = false;
                STATE.with(|s| {
                    if let Some(v) = s.borrow_mut().as_mut() {
                        if whole {
                            v.edit_mode = false;
                        }
                        if v.shown.preview_mut().apply_edit_span(&span, &text) {
                            v.has_outline = v.shown.preview().outline().len() >= 2;
                        }
                        repaint = true;
                    }
                });
                if repaint {
                    unsafe {
                        if IsWindowVisible(hwnd).as_bool() && GetForegroundWindow() == hwnd {
                            let _ = SetFocus(hwnd);
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            EditorEvent::SaveRequested { span, text, .. } => {
                let mut ed = take_editor();
                let whole = ed.is_whole_doc();
                if !whole {
                    ed.close();
                }
                put_editor(ed);
                STATE.with(|s| {
                    if let Some(v) = s.borrow_mut().as_mut() {
                        if v.shown.preview_mut().apply_edit_span(&span, &text) {
                            v.has_outline = v.shown.preview().outline().len() >= 2;
                        }
                    }
                });
                let _ = save_active_doc(hwnd, false);
                if !whole {
                    unsafe {
                        if IsWindowVisible(hwnd).as_bool() && GetForegroundWindow() == hwnd {
                            let _ = SetFocus(hwnd);
                        }
                    }
                }
            }
            EditorEvent::Cancel { .. } => {
                let mut ed = take_editor();
                let whole = ed.is_whole_doc();
                ed.close();
                put_editor(ed);
                STATE.with(|s| {
                    if let Some(v) = s.borrow_mut().as_mut() {
                        if whole {
                            v.edit_mode = false;
                        }
                    }
                });
                unsafe {
                    if IsWindowVisible(hwnd).as_bool() && GetForegroundWindow() == hwnd {
                        let _ = SetFocus(hwnd);
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
        }
    }
}

/// Repositions an open inline/whole-doc editor after scrolling or window resize.
fn sync_editor_after_scroll(hwnd: HWND, old_sx: i32, old_sy: i32) {
    let info = STATE.with(|s| {
        let s = s.borrow();
        let v = s.as_ref()?;
        if !v.editor.is_open() {
            return None;
        }
        let vp = v.shown.preview().viewport();
        let dr = v.chrome.doc_rect();
        Some((dr, vp.scroll_x - old_sx, vp.scroll_y - old_sy))
    });
    if let Some((dr, dx, dy)) = info {
        let mut ed = take_editor();
        ed.reposition(dr, dx, dy);
        put_editor(ed);
    }
    let _ = hwnd;
}

/// `O` key or image OCR button/menu: runs Windows 11 native offline OCR on the shown image.
fn trigger_ocr(hwnd: HWND) {
    if hosted() {
        return;
    }
    let req_info = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        if v.ocr_running {
            return None;
        }
        if !can_ocr_active(v) {
            return None;
        }
        if v.chrome.is_ocr_open() {
            v.chrome.close_ocr();
            return Some(None);
        }
        let path = active_path(v);
        let rot = v.shown.preview().document().image_rotate_steps();
        v.ocr_running = true;
        Some(Some((path, rot)))
    });
    match req_info {
        None => return,
        Some(None) => {
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
            return;
        }
        Some(Some((path, rot))) => {
            let abs_path = if !super::container::active() && path.is_relative() {
                std::env::current_dir().map(|cwd| cwd.join(&path)).unwrap_or(path)
            } else {
                path
            };
            show_toast(hwnd, "正在离线识别图中文字...");
            unsafe {
                let _ = SetTimer(hwnd, OCR_TIMEOUT_TIMER, OCR_TIMEOUT_MS, None);
            }
            if super::decoder_broker::window().is_some() {
                if !super::decoder_broker::request_ocr_image(hwnd, &abs_path, rot) {
                    unsafe {
                        let _ = KillTimer(hwnd, OCR_TIMEOUT_TIMER);
                    }
                    STATE.with(|s| {
                        if let Some(v) = s.borrow_mut().as_mut() {
                            v.ocr_running = false;
                        }
                    });
                    show_toast(hwnd, "OCR 识别服务繁忙，请稍后重试");
                }
            } else if !super::container::active() {
                let target_hwnd = hwnd.0 as isize;
                let spawned = std::thread::Builder::new().name("viewer-ocr".into()).spawn(move || {
                    let (ok, text) = match super::ocr::recognize_path_rotated(&abs_path, rot) {
                        Ok(t) => (true, t),
                        Err(e) => (false, e),
                    };
                    let payload = handover::ocr_image_ready(ok, &abs_path, &text);
                    let _ = win_instance::send(
                        HWND(target_hwnd as *mut _),
                        handover::OCR_IMAGE_READY,
                        Some(Path::new(&payload)),
                    );
                });
                if spawned.is_err() {
                    unsafe {
                        let _ = KillTimer(hwnd, OCR_TIMEOUT_TIMER);
                    }
                    STATE.with(|s| {
                        if let Some(v) = s.borrow_mut().as_mut() {
                            v.ocr_running = false;
                        }
                    });
                    show_toast(hwnd, "启动文字识别线程失败，请重试");
                }
            } else {
                unsafe {
                    let _ = KillTimer(hwnd, OCR_TIMEOUT_TIMER);
                }
                STATE.with(|s| {
                    if let Some(v) = s.borrow_mut().as_mut() {
                        v.ocr_running = false;
                    }
                });
                show_toast(hwnd, "沙盒模式下需要 QView 后台托盘服务才能运行 OCR");
            }
        }
    }
}

/// Maximum total CF_DIB byte size accepted by the Helper (`COPY_IMAGE` IPC limit = 16 MiB).
const MAX_CLIPBOARD_DIB_BYTES: usize = 16 * 1024 * 1024;

/// Encodes a top-down 32-bit BGRx [`Bitmap`] into a Windows `CF_DIB` buffer (40-byte
/// `BITMAPINFOHEADER`, `biBitCount = 32`, `biCompression = BI_RGB`, positive `biHeight`
/// bottom-up rows with opaque alpha byte `0xFF`) so WeChat, Feishu, Word and Paint paste upright.
fn bitmap_to_dib(bmp: &Bitmap) -> Option<Vec<u8>> {
    if bmp.width <= 0 || bmp.height <= 0 {
        return None;
    }
    let sw = bmp.width as usize;
    let sh = bmp.height as usize;
    let src_row_bytes = sw.checked_mul(4)?;
    let src_total = src_row_bytes.checked_mul(sh)?;
    if bmp.bgrx.len() < src_total {
        return None;
    }

    // Fit cleanly inside the 16 MiB IPC ceiling (e.g. a 2048x2048 image + 40B header).
    let max_pixels = (MAX_CLIPBOARD_DIB_BYTES - 40) / 4;
    let (dw, dh, downscale) = if sw.saturating_mul(sh) > max_pixels {
        let ratio = (max_pixels as f64 / (sw as f64 * sh as f64)).sqrt();
        let nw = ((sw as f64 * ratio).floor() as usize).max(1);
        let nh = ((sh as f64 * ratio).floor() as usize).max(1);
        (nw, nh, true)
    } else {
        (sw, sh, false)
    };

    let dst_row_bytes = dw.checked_mul(4)?;
    let pixel_bytes = dst_row_bytes.checked_mul(dh)?;
    let total_bytes = 40usize.checked_add(pixel_bytes)?;
    let mut dib = Vec::with_capacity(total_bytes);

    // 40-byte BITMAPINFOHEADER (little-endian).
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(dw as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(dh as i32).to_le_bytes()); // biHeight (>0 = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    if !downscale {
        for row in (0..sh).rev() {
            let start = row * src_row_bytes;
            let row_slice = &bmp.bgrx[start..start + src_row_bytes];
            for px in row_slice.chunks_exact(4) {
                dib.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
            }
        }
    } else {
        for dy in (0..dh).rev() {
            let sy = (dy * sh / dh).min(sh - 1);
            let row_off = sy * src_row_bytes;
            for dx in 0..dw {
                let sx = (dx * sw / dw).min(sw - 1);
                let i = row_off + sx * 4;
                dib.extend_from_slice(&[bmp.bgrx[i], bmp.bgrx[i + 1], bmp.bgrx[i + 2], 0xFF]);
            }
        }
    }
    Some(dib)
}

/// Puts packed `CF_DIB` bytes on the clipboard, owned by `hwnd`. Also called by `helper.rs`
/// when relaying `COPY_IMAGE` from an AppContainer Viewer.
pub(crate) fn clipboard_dib(hwnd: HWND, dib: &[u8]) -> bool {
    if dib.len() < 40 {
        return false;
    }
    unsafe {
        use windows::Win32::{
            Foundation::{GlobalFree, HANDLE, HGLOBAL},
            System::{DataExchange::*, Memory::*, Ole::CF_DIB},
        };
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, dib.len()) else { return false };
        let ptr = GlobalLock(mem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(mem);
            return false;
        }
        std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr, dib.len());
        let _ = GlobalUnlock(mem);
        if OpenClipboard(hwnd).is_err() {
            let _ = GlobalFree(mem);
            return false;
        }
        let _ = EmptyClipboard();
        let ok = SetClipboardData(CF_DIB.0 as u32, HANDLE(mem.0)).is_ok();
        if !ok {
            let _ = GlobalFree(HGLOBAL(mem.0));
        }
        let _ = CloseClipboard();
        ok
    }
}

/// Puts `bmp` on the Windows clipboard (`CF_DIB`). Must NEVER be called while `STATE` is borrowed.
fn put_image_on_clipboard(hwnd: HWND, bmp: &Bitmap) -> bool {
    let Some(dib) = bitmap_to_dib(bmp) else { return false };
    if !super::container::active() && clipboard_dib(hwnd, &dib) {
        return true;
    }
    let Some(helper) = win_instance::helper_window() else { return false };
    unsafe {
        use windows::Win32::System::DataExchange::COPYDATASTRUCT;
        let cds = COPYDATASTRUCT {
            dwData: handover::COPY_IMAGE,
            cbData: dib.len() as u32,
            lpData: dib.as_ptr() as *mut _,
        };
        let mut result = 0usize;
        let ok = SendMessageTimeoutW(
            helper,
            WM_COPYDATA,
            WPARAM(hwnd.0 as usize),
            LPARAM(&cds as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            3000,
            Some(&mut result),
        );
        ok.0 != 0 && result != 0
    }
}

/// Reads plain UTF-16 text from the Windows clipboard (`CF_UNICODETEXT`), for `Ctrl+V` in search.
fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        use windows::Win32::{
            Foundation::HGLOBAL,
            System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT},
        };
        if OpenClipboard(hwnd).is_err() {
            return None;
        }
        let out = GetClipboardData(CF_UNICODETEXT.0 as u32).ok().and_then(|h| {
            let hmem = HGLOBAL(h.0);
            let ptr = GlobalLock(hmem) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_units = (GlobalSize(hmem) / 2).min(4096);
            let slice = std::slice::from_raw_parts(ptr, max_units);
            let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..len]);
            let _ = GlobalUnlock(hmem);
            Some(text)
        });
        let _ = CloseClipboard();
        out
    }
}

fn scroll_to_search_hit(v: &mut Viewer, hit: &SearchHit) {
    let vp = v.shown.preview().viewport();
    let target_y = if let Some(page) = hit.page {
        if hit.y > 0 {
            hit.y
        } else {
            v.shown.preview().document().page_scroll(&vp, page).unwrap_or(0)
        }
    } else {
        (hit.y - vp.height / 3).max(0)
    };
    v.shown.preview_mut().scroll_to_y(target_y);
}

fn open_search(hwnd: HWND) {
    if hosted() {
        return;
    }
    commit_active_editor(hwnd, false);
    let changed = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        let selected = v
            .shown
            .preview_mut()
            .copy(&v.gdi)
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty() && !t.contains(['\r', '\n']) && t.chars().count() <= 80);

        v.chrome.close_more_menu();
        v.chrome.close_context_menu();
        v.chrome.close_help();
        v.page_jump = None;
        v.search_open = true;
        v.search_focused = true;
        v.ime_comp.clear();
        v.high_surrogate = None;

        if let Some(sel) = selected {
            v.search_query = sel;
            v.search_select_all = true;
            let q = v.search_query.clone();
            let hits = v.shown.preview_mut().search(&q, &v.gdi);
            let idx = (!hits.is_empty()).then_some(0);
            v.shown.preview_mut().set_search_highlight(&q, idx);
            if let Some(hit) = idx.and_then(|i| hits.get(i)) {
                scroll_to_search_hit(v, hit);
            }
            v.search_hits = hits;
            v.search_index = idx;
        } else if !v.search_query.is_empty() {
            v.search_select_all = true;
            let q = v.search_query.clone();
            if v.search_hits.is_empty() {
                let hits = v.shown.preview_mut().search(&q, &v.gdi);
                let idx = (!hits.is_empty()).then_some(0);
                v.shown.preview_mut().set_search_highlight(&q, idx);
                v.search_hits = hits;
                v.search_index = idx;
            } else {
                v.shown.preview_mut().set_search_highlight(&q, v.search_index);
            }
        }
        true
    });
    if changed {
        unsafe {
            set_ime_enabled(hwnd, true);
            update_ime_pos(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn close_search(hwnd: HWND) {
    let closed = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        if !v.search_open {
            return false;
        }
        v.search_open = false;
        v.search_focused = false;
        v.search_select_all = false;
        v.ime_comp.clear();
        v.search_hits.clear();
        v.search_index = None;
        v.high_surrogate = None;
        v.shown.preview_mut().set_search_highlight("", None);
        true
    });
    if closed {
        unsafe {
            set_ime_enabled(hwnd, false);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn run_search_query(hwnd: HWND, jump: bool) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return };
        let q = v.search_query.clone();
        if q.is_empty() {
            v.search_hits.clear();
            v.search_index = None;
            v.shown.preview_mut().set_search_highlight("", None);
            return;
        }
        let hits = v.shown.preview_mut().search(&q, &v.gdi);
        if hits.is_empty() {
            v.search_hits = hits;
            v.search_index = None;
            v.shown.preview_mut().set_search_highlight(&q, None);
            return;
        }
        let cur_y = v.shown.preview().viewport().scroll_y;
        let idx = hits.iter().position(|h| h.y >= cur_y).unwrap_or(0);
        v.shown.preview_mut().set_search_highlight(&q, Some(idx));
        if jump {
            if let Some(hit) = hits.get(idx) {
                scroll_to_search_hit(v, hit);
            }
        }
        v.search_hits = hits;
        v.search_index = Some(idx);
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn step_search_match(hwnd: HWND, forward: bool) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return };
        if v.search_query.is_empty() {
            return;
        }
        if v.search_hits.is_empty() {
            let q = v.search_query.clone();
            let hits = v.shown.preview_mut().search(&q, &v.gdi);
            if hits.is_empty() {
                v.search_index = None;
                v.shown.preview_mut().set_search_highlight(&q, None);
                return;
            }
            v.search_hits = hits;
            v.search_index = None;
        }
        let len = v.search_hits.len();
        let next_idx = match v.search_index {
            Some(cur) if forward => (cur + 1) % len,
            Some(cur) => (cur + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        };
        v.search_index = Some(next_idx);
        let q = v.search_query.clone();
        v.shown.preview_mut().set_search_highlight(&q, Some(next_idx));
        let hit = v.search_hits[next_idx].clone();
        scroll_to_search_hit(v, &hit);
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn paste_into_search(hwnd: HWND) {
    // Read clipboard strictly outside STATE borrow.
    let Some(raw) = read_clipboard_text(hwnd) else { return };
    let clean: String = raw
        .chars()
        .take_while(|&c| c != '\r' && c != '\n')
        .filter(|&c| c >= ' ' && c != '\x7F')
        .take(128)
        .collect();
    if clean.is_empty() {
        return;
    }
    let updated = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        if !v.search_open || !v.search_focused {
            return false;
        }
        if v.search_select_all {
            v.search_query.clear();
            v.search_select_all = false;
        }
        let room = 128usize.saturating_sub(v.search_query.chars().count());
        for ch in clean.chars().take(room) {
            v.search_query.push(ch);
        }
        true
    });
    if updated {
        run_search_query(hwnd, true);
    }
}

fn toggle_page_jump(hwnd: HWND) {
    let toggled = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return false };
        v.search_focused = false;
        v.search_select_all = false;
        v.ime_comp.clear();
        if v.page_jump.is_some() {
            v.page_jump = None;
        } else {
            v.page_jump = Some(String::new());
        }
        true
    });
    if toggled {
        unsafe {
            set_ime_enabled(hwnd, false);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn commit_page_jump(hwnd: HWND) {
    commit_active_editor(hwnd, false);
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return };
        let Some(buf) = v.page_jump.take() else { return };
        let Ok(page) = buf.trim().parse::<usize>() else { return };
        if page == 0 {
            return;
        }
        let vp = v.shown.preview().viewport();
        let doc = v.shown.preview().document();
        let total = v.shown.preview().page_count().unwrap_or_else(|| count_pages(doc, &vp));
        if total == 0 {
            return;
        }
        let target_page = page.clamp(1, total) - 1;
        let target_y = doc.page_scroll(&vp, target_page);
        if let Some(y) = target_y {
            v.shown.preview_mut().scroll_to_y(y);
        }
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn zoom_step(hwnd: HWND, notches: i32) {
    commit_active_editor(hwnd, false);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.shown.preview_mut().zoom_step(notches);
        }
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn zoom_reset(hwnd: HWND) {
    commit_active_editor(hwnd, false);
    let outcome = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let has_native = v.shown.preview().actual_size_zoom().is_some();
        v.shown.preview_mut().zoom_reset().then_some(has_native)
    });
    if let Some(has_native) = outcome {
        show_toast(hwnd, if has_native { "适应窗口" } else { "已重置缩放 100%" });
    }
}

fn cycle_sheet_tab(hwnd: HWND, forward: bool) {
    let switched = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let name = v.shown.preview_mut().cycle_tab(forward)?;
        if v.search_open {
            v.search_hits.clear();
            v.search_index = None;
            v.shown.preview_mut().set_search_highlight("", None);
        }
        Some(name)
    });
    if let Some(name) = switched {
        show_toast(hwnd, format!("工作表：{name}"));
    }
}

fn toggle_wrap(hwnd: HWND) {
    commit_active_editor(hwnd, false);
    let next = STATE.with(|s| {
        s.borrow_mut().as_mut().and_then(|v| v.shown.preview_mut().toggle_wrap())
    });
    if let Some(on) = next {
        show_toast(hwnd, if on { "已开启自动换行" } else { "已关闭自动换行" });
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// Jumps directly back to breadcrumb `depth` (`0` = root container, `1..` = nested folders),
/// with reverse slide/crossfade transition and full transient state cleanup.
fn go_back_to_depth(hwnd: HWND, depth: usize) {
    if !guard_unsaved(hwnd, PendingLeaveAction::GoBackTo(depth)) {
        return;
    }
    go_back_to_depth_unchecked(hwnd, depth);
}

fn go_back_to_depth_unchecked(hwnd: HWND, depth: usize) {
    let returned = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return None };
        if !v.shown.preview().document().in_subview() {
            return None;
        }
        if !v.bench && !in_archive_subview(v) {
            remember_reading_pos(
                &active_path(v),
                v.shown.preview().document().kind(),
                v.shown.preview().viewport().scroll_y,
            );
        }
        let old_snap = capture_doc_snapshot(v);
        if !v.shown.preview_mut().go_back_to(depth) {
            return None;
        }
        v.list_press = None;
        sync_doc_meta(v);
        if let Some(key) = v.shown.preview().document().view_key() {
            v.shown.preview_mut().set_mode(v.settings.view_mode(key));
        }
        Some(old_snap)
    });
    if let Some(old_snap) = returned {
        reset_transient_chrome(hwnd);
        query_default_app(hwnd);
        unsafe {
            start_transition(hwnd, old_snap, TransitionKind::Back, TRANSITION_NAV_MS);
            set_title(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn reload_with_toast(hwnd: HWND) {
    if reload(hwnd) {
        show_toast(hwnd, "已刷新");
    }
}

/// Pops one level of drilled-in folder/archive subview, restores the parent listing's scroll
/// position, clears transient UI overlays/timers, and updates the title & topbar breadcrumb.
fn go_back_subview(hwnd: HWND) {
    if !guard_unsaved(hwnd, PendingLeaveAction::GoBack) {
        return;
    }
    go_back_subview_unchecked(hwnd);
}

fn go_back_subview_unchecked(hwnd: HWND) {
    let returned = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return None };
        if !v.shown.preview().document().in_subview() {
            return None;
        }
        if !v.bench && !in_archive_subview(v) {
            remember_reading_pos(
                &active_path(v),
                v.shown.preview().document().kind(),
                v.shown.preview().viewport().scroll_y,
            );
        }
        let old_snap = capture_doc_snapshot(v);
        if !v.shown.preview_mut().go_back() {
            return None;
        }
        v.list_press = None;
        sync_doc_meta(v);
        if let Some(key) = v.shown.preview().document().view_key() {
            v.shown.preview_mut().set_mode(v.settings.view_mode(key));
        }
        Some(old_snap)
    });
    if let Some(old_snap) = returned {
        reset_transient_chrome(hwnd);
        query_default_app(hwnd);
        unsafe {
            start_transition(hwnd, old_snap, TransitionKind::Back, TRANSITION_NAV_MS);
            set_title(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn handle_chrome_action(hwnd: HWND, action: ChromeAction) {
    match action {
        ChromeAction::Minimize => unsafe {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        },
        ChromeAction::ToggleMaximize => unsafe {
            let cmd = if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE };
            let _ = ShowWindow(hwnd, cmd);
        },
        ChromeAction::Close => unsafe {
            dismiss(hwnd);
        },
        ChromeAction::GoBack => go_back_subview(hwnd),
        ChromeAction::GoBackTo(depth) => go_back_to_depth(hwnd, depth),
        ChromeAction::PrevSibling => navigate_sibling(hwnd, -1),
        ChromeAction::NextSibling => navigate_sibling(hwnd, 1),
        ChromeAction::OpenSettings => open_settings(hwnd, None),
        ChromeAction::JumpOutline(idx) => {
            commit_active_editor(hwnd, false);
            let jumped = STATE.with(|s| {
                let mut s = s.borrow_mut();
                let v = s.as_mut()?;
                let vp = v.shown.preview().viewport();
                let doc = v.shown.preview().document();
                let items = doc.outline();
                let item = items.get(idx)?;
                let target_y = doc.outline_scroll(&vp, item);
                v.shown.preview_mut().scroll_to_y(target_y);
                v.chrome.trigger_flash(unsafe { GetTickCount() });
                Some(())
            });
            if jumped.is_some() {
                unsafe {
                    let _ = SetTimer(hwnd, FLASH_TIMER, FLASH_MS, None);
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
        }
        ChromeAction::ResizeToc(_) => {
            commit_active_editor(hwnd, false);
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        ChromeAction::ScrollToY(y) => {
            let (old_sx, old_sy) = STATE.with(|s| {
                s.borrow().as_ref().map_or((0, 0), |v| {
                    let vp = v.shown.preview().viewport();
                    (vp.scroll_x, vp.scroll_y)
                })
            });
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    v.shown.preview_mut().scroll_to_y(y);
                }
            });
            sync_editor_after_scroll(hwnd, old_sx, old_sy);
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        ChromeAction::ScrollToX(x) => {
            let (old_sx, old_sy) = STATE.with(|s| {
                s.borrow().as_ref().map_or((0, 0), |v| {
                    let vp = v.shown.preview().viewport();
                    (vp.scroll_x, vp.scroll_y)
                })
            });
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    v.shown.preview_mut().scroll_to_x(x);
                }
            });
            sync_editor_after_scroll(hwnd, old_sx, old_sy);
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        ChromeAction::ToggleMoreMenu => unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        },
        ChromeAction::ResetZoom => zoom_reset(hwnd),
        ChromeAction::TogglePageJump => toggle_page_jump(hwnd),
        ChromeAction::FocusSearch => {
            STATE.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    v.search_focused = true;
                    v.search_select_all = false;
                    v.page_jump = None;
                }
            });
            unsafe {
                set_ime_enabled(hwnd, true);
                update_ime_pos(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        ChromeAction::ToggleSearchFilter => toggle_search_filter(hwnd),
        ChromeAction::SearchPrev => step_search_match(hwnd, false),
        ChromeAction::SearchNext => step_search_match(hwnd, true),
        ChromeAction::CloseSearch => close_search(hwnd),
        ChromeAction::ToggleExifInfo => toggle_exif_info(hwnd),
        ChromeAction::ToggleHelpOverlay => toggle_help_overlay(hwnd),
        ChromeAction::CopySelection => copy_action(hwnd, false),
        ChromeAction::CopyMarkdownTable => copy_markdown_table_action(hwnd),
        ChromeAction::CopyImage => copy_image_action(hwnd),
        ChromeAction::CopyPdfPageImage => copy_pdf_page_image_action(hwnd),
        ChromeAction::CopyFilePath => copy_file_path_action(hwnd),
        ChromeAction::OpenSearch => open_search(hwnd),
        ChromeAction::ToggleWrap => toggle_wrap(hwnd),
        ChromeAction::ToggleHtmlMode => toggle_html_mode(hwnd),
        ChromeAction::ToggleHexMode => toggle_hex_mode(hwnd),
        ChromeAction::ToggleEdit => toggle_edit_mode(hwnd),
        ChromeAction::SaveDoc => {
            let _ = save_active_doc(hwnd, false);
        }
        ChromeAction::DoneEdit => exit_edit_mode(hwnd),
        ChromeAction::RunOcr => trigger_ocr(hwnd),
        ChromeAction::CopyOcrText => {
            let text = STATE.with(|s| s.borrow().as_ref().map(|v| v.chrome.ocr_text().to_string()).unwrap_or_default());
            if !text.is_empty() {
                put_on_clipboard(hwnd, &text);
                show_toast(hwnd, "已复制全部识别文字");
            }
        }
        ChromeAction::PromptPrimary => handle_prompt_choice(hwnd, 0),
        ChromeAction::PromptSecondary => handle_prompt_choice(hwnd, 1),
        ChromeAction::PromptCancel => handle_prompt_choice(hwnd, 2),
        ChromeAction::Brick(id) => match id.as_str() {
            "toc" => toggle_toc(hwnd),
            "pin" => toggle_pin(hwnd),
            "open" => open_external(hwnd),
            "context" => {
                let kind = STATE.with(|s| {
                    s.borrow().as_ref().map(|v| {
                        if v.shown.preview().document().docx_exact_mode().is_some() {
                            1u8
                        } else if v.shown.preview().html_rendered_mode().is_some() {
                            2u8
                        } else {
                            0u8
                        }
                    })
                });
                match kind {
                    Some(1) => toggle_docx_mode(hwnd),
                    Some(2) => toggle_html_mode(hwnd),
                    Some(_) => toggle_view(hwnd),
                    None => {}
                }
            }
            "clean" => toggle_md_filter_ai(hwnd),
            "folder" => reveal_in_explorer(hwnd),
            "copy" => copy_action(hwnd, true),
            "reload" => reload_with_toast(hwnd),
            "theme" => quick_toggle_theme(hwnd),
            "img_rotate" => rotate_image(hwnd),
            "img_checker" => toggle_image_checker(hwnd),
            _ => {}
        },
        ChromeAction::None => {}
    }
}

/// Translates client coordinates `(x, y)` into document-local coordinates when custom chrome is active.
fn to_doc_coords(x: i32, y: i32) -> (i32, i32) {
    if hosted() {
        return (x, y);
    }
    let dr = STATE.with(|s| s.borrow().as_ref().map_or(Rect::default(), |v| v.chrome.doc_rect()));
    (x - dr.x, y - dr.y)
}

/// Puts `text` on the clipboard, owned by `hwnd`.
pub(super) fn put_on_clipboard(hwnd: HWND, text: &str) {
    if !clipboard(hwnd, text) && super::container::active() {
        // A Viewer in an AppContainer may not write the clipboard: the Helper does it.
        if let Some(helper) = win_instance::helper_window() {
            win_instance::send(helper, handover::COPY_TEXT, Some(Path::new(text)));
        }
    }
}

/// Puts `text` on the clipboard as this window's; false if the clipboard can't be opened.
pub(super) fn clipboard(hwnd: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        use windows::Win32::{
            Foundation::{GlobalFree, HANDLE, HGLOBAL},
            System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT},
        };
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) else { return false };
        let ptr = GlobalLock(mem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(mem);
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(mem);
        if OpenClipboard(hwnd).is_err() {
            let _ = GlobalFree(mem);
            return false;
        }
        let _ = EmptyClipboard();
        // On success the clipboard owns the memory; otherwise it is ours to free.
        if SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(mem.0)).is_err() {
            let _ = GlobalFree(HGLOBAL(mem.0));
        }
        let _ = CloseClipboard();
    }
    true
}

/// Enter, Left and Right for audio and video: play or pause, and jump back or forward.
/// False for other documents.
fn media_key(hwnd: HWND, key: qlite::documents::media::PlayKey) -> bool {
    let took = STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.shown.preview_mut().document_mut().media_key(key)));
    if took {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
    took
}

fn navigate(hwnd: HWND, nav: Nav) {
    commit_active_editor(hwnd, false);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.shown.preview_mut().navigate(nav);
        }
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// Ctrl+wheel: zoom around the cursor at client point (`x`, `y`); paint clamps the scroll.
fn zoom(hwnd: HWND, notches: i32, x: i32, y: i32) {
    commit_active_editor(hwnd, false);
    STATE.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.shown.preview_mut().zoom_wheel(notches, x, y);
        }
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// A click on a sheet tab switches to that sheet, scrolled to its top-left corner; anywhere
/// else the document decides (an email's attachment name scrolls to that attachment, a grid
/// selects the cell, or with `shift` extends the selection to it).
fn click(hwnd: HWND, x: i32, y: i32, shift: bool) {
    let (switched, subview_changed, in_subview) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return (false, false, false) };
        let before_trail = v.shown.preview().document().subview_trail();
        let switched = v.shown.preview_mut().press(x, y, shift, &v.gdi);
        let after_trail = v.shown.preview().document().subview_trail();
        let subview_changed = after_trail != before_trail;
        if subview_changed {
            v.shown.preview_mut().reset_wrap_state();
            sync_doc_meta(v);
            if let Some(key) = v.shown.preview().document().view_key() {
                v.shown.preview_mut().set_mode(v.settings.view_mode(key));
            }
            if !v.bench && after_trail.len() > before_trail.len() && !in_archive_subview(v) {
                let ap = active_path(v);
                let kind = v.shown.preview().document().kind();
                if let Some(saved_y) = lookup_reading_pos(&ap, kind) {
                    v.shown.preview_mut().set_pending_scroll_y(saved_y);
                }
            }
        }
        (switched, subview_changed, !after_trail.is_empty())
    });
    save_view_change();
    if STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.shown.preview_mut().take_show_all())) {
        show_all(hwnd);
        return;
    }
    if subview_changed {
        reset_transient_chrome(hwnd);
        if in_subview {
            maybe_start_word_pdf(hwnd);
        }
        query_default_app(hwnd);
        unsafe {
            set_title(hwnd);
        }
    }
    if switched || subview_changed {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// The mouse at document-local point (`x`, `y`) with the button down: the selection follows it.
/// Past the top or bottom edge of the document viewport, it scrolls towards it, faster the
/// further out it is, and keeps scrolling on a timer while the mouse stays there.
fn drag(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let view_h = if hosted() {
            client.bottom
        } else {
            STATE.with(|s| s.borrow().as_ref().map_or(client.bottom, |v| v.chrome.doc_rect().h.max(1)))
        };
        let over = if y < 0 { y } else if y >= view_h { y - view_h + 1 } else { 0 };
        let (repaint, scrolls) = STATE.with(|s| {
            let mut s = s.borrow_mut();
            let Some(v) = s.as_mut() else { return (false, false) };
            let p = v.shown.preview_mut();
            let scrolls = over != 0 && !p.panning() && !p.dragging_internal() && p.selects() != Kind::Nothing;
            if scrolls {
                v.shown.preview_mut().scroll_by(over.clamp(-200, 200));
            }
            (v.shown.preview_mut().drag(x, y, &v.gdi) || scrolls, scrolls)
        });
        if scrolls {
            SetTimer(hwnd, AUTOSCROLL_TIMER, AUTOSCROLL_MS, None);
        } else {
            let _ = KillTimer(hwnd, AUTOSCROLL_TIMER);
        }
        if repaint {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// Shows the mouse cursor for chrome (EW-resize on TOC edge, hand on buttons/TOC/scrollbar)
/// or for the Preview content (I-beam over text, open/closed hand over pannable content).
fn set_pointer(hwnd: HWND) {
    unsafe {
        if GetCapture() == hwnd
            && STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.preview().dragging_internal()))
        {
            SetCursor(LoadCursorW(None, IDC_SIZEWE).unwrap_or_default());
            return;
        }
        let mut pt = windows::Win32::Foundation::POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = ScreenToClient(hwnd, &mut pt);
        if !hosted() {
            let chrome_cur = STATE.with(|s| s.borrow().as_ref().and_then(|v| v.chrome.cursor_at(pt.x, pt.y)));
            if let Some(kind) = chrome_cur {
                let cursor = match kind {
                    CursorKind::ResizeEW => LoadCursorW(None, IDC_SIZEWE).unwrap_or_default(),
                    CursorKind::Pointer => LoadCursorW(None, IDC_HAND).unwrap_or_default(),
                    CursorKind::Default => LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                };
                SetCursor(cursor);
                return;
            }
        }
        let (dx, dy) = to_doc_coords(pt.x, pt.y);
        let pointer = STATE.with(|s| {
            let mut s = s.borrow_mut();
            let v = s.as_mut()?;
            // Asked of the keyboard as a whole: Explorer usually has the focus.
            let ctrl = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
            Some(v.shown.preview_mut().pointer(dx, dy, ctrl, &v.gdi))
        });
        let cursor = match pointer.unwrap_or(Pointer::Arrow) {
            Pointer::Arrow => LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            Pointer::Link => LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            Pointer::Text => LoadCursorW(None, IDC_IBEAM).unwrap_or_default(),
            Pointer::Hand => super::cursor::open_hand(),
            Pointer::Grab => super::cursor::closed_hand(),
            Pointer::ResizeEW => LoadCursorW(None, IDC_SIZEWE).unwrap_or_default(),
        };
        SetCursor(cursor);
    }
}

/// Draws in the theme the Viewer's choice means now (Windows' app mode for "system"), title
/// bar included, preserving remembered light/dark scheme preferences. Repaints only if changed.
fn apply_theme(hwnd: HWND) {
    // A hosted Preview keeps the host's theme; an active custom theme ignores Windows dark-mode switches.
    if hosted() || documents::theme::custom_ui().is_some() {
        return;
    }
    let next_scheme = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let v = s.as_mut()?;
        let eff = resolve_effective_scheme(
            v.settings.theme,
            v.settings.ui.scheme,
            v.last_light_scheme,
            v.last_dark_scheme,
        );
        if eff == documents::theme::scheme() {
            return None;
        }
        documents::theme::set_scheme(eff);
        if v.settings.theme != Choice::System {
            v.settings.ui.scheme = eff;
        }
        Some(eff)
    });
    let Some(scheme) = next_scheme else { return };
    win_theme::title_bar(hwnd, scheme.is_dark());
    apply_editor_theme_detached();
    unsafe {
        apply_win_chrome_attrs(hwnd);
        let _ = InvalidateRect(hwnd, None, false);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            // Custom Win11 borderless-caption frame: client area fills the entire window,
            // with maximized windows inset by the standard frame thickness so they never bleed off-screen.
            WM_NCCALCSIZE if wparam.0 != 0 && !hosted() => {
                if IsZoomed(hwnd).as_bool() {
                    let dpi = GetDpiForWindow(hwnd);
                    let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    let cx = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + pad;
                    let cy = GetSystemMetricsForDpi(SM_CYFRAME, dpi) + pad;
                    let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                    params.rgrc[0].left += cx;
                    params.rgrc[0].right -= cx;
                    params.rgrc[0].top += cy;
                    params.rgrc[0].bottom -= cy;
                }
                LRESULT(0)
            }
            // Prevent classic non-client border flicker when activation state toggles.
            WM_NCACTIVATE if !hosted() && !IsIconic(hwnd).as_bool() => {
                DefWindowProcW(hwnd, msg, wparam, LPARAM(-1))
            }
            WM_GETMINMAXINFO if !hosted() => {
                let scale = placement::scale_of(hwnd);
                let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
                mmi.ptMinTrackSize.x = (360.0 * scale).round() as i32;
                mmi.ptMinTrackSize.y = (260.0 * scale).round() as i32;
                LRESULT(0)
            }
            WM_NCHITTEST if !hosted() => {
                let sx = (lparam.0 & 0xFFFF) as i16 as i32;
                let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if !IsZoomed(hwnd).as_bool() {
                    let mut wr = RECT::default();
                    if GetWindowRect(hwnd, &mut wr).is_ok() {
                        let scale = placement::scale_of(hwnd);
                        let edge = (6.0 * scale).round().max(5.0) as i32;
                        let top_edge = (5.0 * scale).round().max(4.0) as i32;
                        let left = sx < wr.left + edge;
                        let right = sx >= wr.right - edge;
                        let top = sy < wr.top + top_edge;
                        let bottom = sy >= wr.bottom - edge;
                        match (left, right, top, bottom) {
                            (true, _, true, _) => return LRESULT(HTTOPLEFT as isize),
                            (_, true, true, _) => return LRESULT(HTTOPRIGHT as isize),
                            (true, _, _, true) => return LRESULT(HTBOTTOMLEFT as isize),
                            (_, true, _, true) => return LRESULT(HTBOTTOMRIGHT as isize),
                            (true, _, _, _) => return LRESULT(HTLEFT as isize),
                            (_, true, _, _) => return LRESULT(HTRIGHT as isize),
                            (_, _, true, _) => return LRESULT(HTTOP as isize),
                            (_, _, _, true) => return LRESULT(HTBOTTOM as isize),
                            _ => {}
                        }
                    }
                }
                let mut pt = windows::Win32::Foundation::POINT { x: sx, y: sy };
                let _ = ScreenToClient(hwnd, &mut pt);
                let (caption, reveal_repaint) = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return (false, false) };
                    let reveal = v.chrome.note_hover_top(pt.y);
                    (v.chrome.is_caption_drag(pt.x, pt.y), reveal)
                });
                if reveal_repaint {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                if caption {
                    return LRESULT(HTCAPTION as isize);
                }
                LRESULT(HTCLIENT as isize)
            }
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_SIZE => {
                cancel_transition(hwnd);
                let client_w = (lparam.0 & 0xFFFF) as i16 as i32;
                let client_h = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let dr_opt = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let v = s.as_mut()?;
                    if v.editor.is_open() && client_w > 0 && client_h > 0 {
                        let scale = v.shown.preview().viewport().scale;
                        let is_image = v.shown.preview().document().view_key() == Some("image");
                        Some(v.chrome.compute_doc_rect(client_w, client_h, scale, &v.settings.ui, v.has_outline, is_image))
                    } else {
                        None
                    }
                });
                if let Some(dr) = dr_opt {
                    let mut ed = take_editor();
                    ed.reposition(dr, 0, 0);
                    put_editor(ed);
                }
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(0)
            }
            WM_NOTIFY => {
                let dr_opt = STATE.with(|s| {
                    let s = s.borrow();
                    let v = s.as_ref()?;
                    v.editor.is_open().then(|| v.chrome.doc_rect())
                });
                let resized = if let Some(dr) = dr_opt {
                    let mut ed = take_editor();
                    let r = ed.handle_notify(lparam, dr);
                    put_editor(ed);
                    r
                } else {
                    false
                };
                if resized {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                const EN_CHANGE: u32 = 0x0300;
                if ((wparam.0 >> 16) as u32) == EN_CHANGE && lparam.0 != 0 {
                    let changed = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return false };
                        if v.editor.is_open() && !v.editor_dirty {
                            v.editor_dirty = true;
                            return true;
                        }
                        false
                    });
                    if changed {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                LRESULT(0)
            }
            super::md_editor::WM_APP_EDITOR_EVENT => {
                handle_editor_events(hwnd);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                use qlite::hotkey::Action;
                let vk = VIRTUAL_KEY(wparam.0 as u16);
                let mods = current_mods();

                // Highest priority: Unsaved / Conflict confirmation modal handles Enter/Esc only.
                if !hosted() && STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.chrome.is_prompt_open())) {
                    if vk == VK_RETURN && !mods.any() {
                        handle_prompt_choice(hwnd, 0);
                    } else if vk == VK_ESCAPE {
                        handle_prompt_choice(hwnd, 2);
                    }
                    return LRESULT(0);
                }

                // Pressing Esc dismisses transient overlays first (never closing the window while one is open).
                if vk == VK_ESCAPE && !hosted() {
                    let dismissed = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return 0u8 };
                        if v.chrome.close_help() {
                            return 1;
                        }
                        if v.chrome.close_ocr() {
                            return 1;
                        }
                        if v.chrome.close_exif() {
                            return 1;
                        }
                        if v.chrome.close_context_menu() {
                            return 1;
                        }
                        if v.chrome.close_more_menu() {
                            return 1;
                        }
                        if v.page_jump.take().is_some() {
                            return 1;
                        }
                        if v.search_open {
                            return 2;
                        }
                        if v.edit_mode {
                            return 3;
                        }
                        0
                    });
                    if dismissed == 1 {
                        let _ = InvalidateRect(hwnd, None, false);
                        return LRESULT(0);
                    }
                    if dismissed == 2 {
                        close_search(hwnd);
                        return LRESULT(0);
                    }
                    if dismissed == 3 {
                        exit_edit_mode(hwnd);
                        return LRESULT(0);
                    }
                }

                // While the Shortcut Cheat-Sheet modal is open, only Esc / ? / F1 dismiss it.
                if !hosted() && STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.chrome.is_help_open())) {
                    if (vk == VK_F1 && !mods.any())
                        || (vk == VK_OEM_2 && mods.shift && !mods.ctrl && !mods.alt && !mods.win)
                    {
                        toggle_help_overlay(hwnd);
                    }
                    return LRESULT(0);
                }

                // Inline page-jump input mode inside the bottom-right page pill.
                let jumping_page = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.page_jump.is_some()));
                if jumping_page {
                    if vk == VK_RETURN {
                        commit_page_jump(hwnd);
                        return LRESULT(0);
                    }
                    if vk == VK_BACK {
                        STATE.with(|s| {
                            if let Some(buf) = s.borrow_mut().as_mut().and_then(|v| v.page_jump.as_mut()) {
                                buf.pop();
                            }
                        });
                        let _ = InvalidateRect(hwnd, None, false);
                        return LRESULT(0);
                    }
                    if !mods.ctrl && !mods.alt && !mods.win {
                        return LRESULT(0);
                    }
                }

                // In-document Ctrl+F search capsule keyboard handling.
                let (search_open, search_focused) = STATE.with(|s| {
                    s.borrow().as_ref().map_or((false, false), |v| (v.search_open, v.search_focused))
                });
                if search_open && vk == VK_F3 && !mods.ctrl && !mods.alt && !mods.win {
                    step_search_match(hwnd, !mods.shift);
                    return LRESULT(0);
                }
                if search_open && search_focused {
                    if vk == VK_RETURN && !mods.ctrl && !mods.alt && !mods.win {
                        step_search_match(hwnd, !mods.shift);
                        return LRESULT(0);
                    }
                    if vk == VK_BACK && !mods.alt && !mods.win {
                        let changed = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return false };
                            if v.search_query.is_empty() {
                                return false;
                            }
                            if mods.ctrl || v.search_select_all {
                                v.search_query.clear();
                                v.search_select_all = false;
                            } else {
                                v.search_query.pop();
                            }
                            true
                        });
                        if changed {
                            run_search_query(hwnd, true);
                        }
                        return LRESULT(0);
                    }
                    if vk == VK_DELETE && !mods.ctrl && !mods.alt && !mods.win {
                        let changed = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return false };
                            if v.search_query.is_empty() {
                                return false;
                            }
                            v.search_query.clear();
                            v.search_select_all = false;
                            true
                        });
                        if changed {
                            run_search_query(hwnd, true);
                        }
                        return LRESULT(0);
                    }
                    if mods.ctrl && !mods.alt && !mods.win {
                        match vk {
                            VK_F if !mods.shift => {
                                open_search(hwnd);
                                return LRESULT(0);
                            }
                            VK_V if !mods.shift => {
                                paste_into_search(hwnd);
                                return LRESULT(0);
                            }
                            VK_A if !mods.shift => {
                                STATE.with(|s| {
                                    if let Some(v) = s.borrow_mut().as_mut() {
                                        v.search_select_all = !v.search_query.is_empty();
                                    }
                                });
                                let _ = InvalidateRect(hwnd, None, false);
                                return LRESULT(0);
                            }
                            VK_C if !mods.shift => {
                                let text = STATE.with(|s| {
                                    s.borrow()
                                        .as_ref()
                                        .filter(|v| !v.search_query.is_empty())
                                        .map(|v| v.search_query.clone())
                                });
                                if let Some(q) = text {
                                    put_on_clipboard(hwnd, &q);
                                }
                                return LRESULT(0);
                            }
                            VK_G => {
                                step_search_match(hwnd, !mods.shift);
                                return LRESULT(0);
                            }
                            _ => {}
                        }
                    } else if !mods.alt && !mods.win && !matches!(vk, VK_PRIOR | VK_NEXT) {
                        // Let TranslateMessage -> WM_CHAR handle printable characters without
                        // firing Space/P/F/T/M/C/R/B window shortcuts.
                        return LRESULT(0);
                    }
                }

                let media_keys_ok = !search_focused && !jumping_page;
                match key_action(vk) {
                    Some(Action::PreviewKey) => {
                        let space_pause = media_keys_ok
                            && vk == VK_SPACE
                            && !mods.any()
                            && STATE.with(|s| {
                                s.borrow()
                                    .as_ref()
                                    .is_some_and(|v| v.settings.ui.media_space_pause && v.shown.preview().is_media())
                            });
                        if space_pause {
                            media_key(hwnd, qlite::documents::media::PlayKey::Toggle);
                        } else {
                            close_on_preview_key(hwnd);
                        }
                    }
                    Some(Action::Close) => dismiss(hwnd),
                    Some(Action::SelectAll) => {
                        if STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.shown.preview_mut().select_all())) {
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                    Some(Action::Copy) => copy_action(hwnd, false),
                    Some(Action::Pin) => toggle_pin(hwnd),
                    Some(Action::ToggleView) => toggle_view(hwnd),
                    Some(Action::Reload) => reload_with_toast(hwnd),
                    Some(Action::ZoomIn) => zoom_step(hwnd, 1),
                    Some(Action::ZoomOut) => zoom_step(hwnd, -1),
                    Some(Action::ZoomReset) => zoom_reset(hwnd),
                    Some(Action::Play(key)) => {
                        if key == qlite::documents::media::PlayKey::Toggle && !mods.any() {
                            let outcome = STATE.with(|s| {
                                let mut s = s.borrow_mut();
                                let Some(v) = s.as_mut() else { return None };
                                let before_trail = v.shown.preview().document().subview_trail();
                                let old_snap = capture_doc_snapshot(v);
                                if !v.shown.preview_mut().list_key(0, &v.gdi) {
                                    return None;
                                }
                                let after_trail = v.shown.preview().document().subview_trail();
                                let subview_changed = after_trail != before_trail;
                                let drilled_in = after_trail.len() > before_trail.len();
                                if subview_changed {
                                    v.shown.preview_mut().reset_wrap_state();
                                    sync_doc_meta(v);
                                    if let Some(vkey) = v.shown.preview().document().view_key() {
                                        v.shown.preview_mut().set_mode(v.settings.view_mode(vkey));
                                    }
                                    if !v.bench && drilled_in && !in_archive_subview(v) {
                                        let ap = active_path(v);
                                        let kind = v.shown.preview().document().kind();
                                        if let Some(saved_y) = lookup_reading_pos(&ap, kind) {
                                            v.shown.preview_mut().set_pending_scroll_y(saved_y);
                                        }
                                    }
                                }
                                Some((old_snap, subview_changed, drilled_in, !after_trail.is_empty()))
                            });
                            if let Some((old_snap, subview_changed, drilled_in, in_subview)) = outcome {
                                if subview_changed {
                                    reset_transient_chrome(hwnd);
                                    if drilled_in {
                                        start_transition(hwnd, old_snap, TransitionKind::Forward, TRANSITION_NAV_MS);
                                    }
                                    if in_subview {
                                        maybe_start_word_pdf(hwnd);
                                    }
                                    query_default_app(hwnd);
                                    set_title(hwnd);
                                }
                                let _ = InvalidateRect(hwnd, None, false);
                                return LRESULT(0);
                            }
                        }
                        if !(media_keys_ok && media_key(hwnd, key))
                            && key == qlite::documents::media::PlayKey::Toggle
                            && !mods.any()
                        {
                            open_external(hwnd);
                        }
                    }
                    Some(Action::Move { play, nav }) => {
                        if !mods.any() && media_keys_ok && matches!(nav, Nav::LineUp | Nav::LineDown) {
                            let is_media = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.preview().is_media()));
                            if is_media {
                                let pk = if nav == Nav::LineUp {
                                    qlite::documents::media::PlayKey::VolumeUp
                                } else {
                                    qlite::documents::media::PlayKey::VolumeDown
                                };
                                if media_key(hwnd, pk) {
                                    save_volume_change();
                                }
                                return LRESULT(0);
                            }
                            let cmd = if nav == Nav::LineUp { -1 } else { 1 };
                            let took = STATE.with(|s| {
                                s.borrow_mut()
                                    .as_mut()
                                    .is_some_and(|v| v.shown.preview_mut().list_key(cmd, &v.gdi))
                            });
                            if took {
                                let _ = InvalidateRect(hwnd, None, false);
                                return LRESULT(0);
                            }
                        }
                        if !play.is_some_and(|key| media_keys_ok && media_key(hwnd, key)) {
                            navigate(hwnd, nav);
                        }
                    }
                    None => {
                        if vk == VK_F && mods.ctrl && !mods.shift && !mods.alt && !mods.win {
                            open_search(hwnd);
                        } else if vk == VK_E && mods.ctrl && !mods.shift && !mods.alt && !mods.win {
                            toggle_edit_mode(hwnd);
                        } else if vk == VK_S && mods.ctrl && !mods.shift && !mods.alt && !mods.win {
                            let _ = save_active_doc(hwnd, false);
                        } else if vk == VK_Z && mods.ctrl && !mods.shift && !mods.alt && !mods.win {
                            commit_active_editor(hwnd, false);
                            let undone = STATE.with(|s| {
                                let mut s = s.borrow_mut();
                                let v = s.as_mut()?;
                                v.shown.preview_mut().edit_undo().then(|| {
                                    v.has_outline = v.shown.preview().outline().len() >= 2;
                                })
                            });
                            if undone.is_some() {
                                show_toast(hwnd, "已撤销");
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        } else if ((vk == VK_Y && mods.ctrl && !mods.shift) || (vk == VK_Z && mods.ctrl && mods.shift))
                            && !mods.alt
                            && !mods.win
                        {
                            commit_active_editor(hwnd, false);
                            let redone = STATE.with(|s| {
                                let mut s = s.borrow_mut();
                                let v = s.as_mut()?;
                                v.shown.preview_mut().edit_redo().then(|| {
                                    v.has_outline = v.shown.preview().outline().len() >= 2;
                                })
                            });
                            if redone.is_some() {
                                show_toast(hwnd, "已重做");
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        } else if vk == VK_C && mods.ctrl && mods.shift && !mods.alt && !mods.win {
                            let can_copy_page = STATE.with(|s| {
                                s.borrow().as_ref().is_some_and(|v| {
                                    let doc = v.shown.preview().document();
                                    doc.kind() == "pdf" || doc.docx_exact_mode() == Some(true)
                                })
                            });
                            if can_copy_page {
                                copy_pdf_page_image_action(hwnd);
                            }
                        } else if vk == VK_TAB && mods.ctrl && !mods.alt && !mods.win {
                            cycle_sheet_tab(hwnd, !mods.shift);
                        } else if vk == VK_OEM_COMMA && mods.ctrl && !mods.shift && !mods.alt && !mods.win {
                            open_settings(hwnd, None);
                        } else if vk == VK_H && mods.ctrl && mods.shift && !mods.alt && !mods.win {
                            toggle_hex_mode(hwnd);
                        } else if vk == VK_L && mods.ctrl && mods.shift && !mods.alt && !mods.win {
                            toggle_toc(hwnd);
                        } else if vk == VK_L && mods.ctrl && !mods.shift && !mods.alt && !mods.win {
                            reveal_in_explorer(hwnd);
                        } else if vk == VK_OEM_2 && mods.shift && !mods.ctrl && !mods.alt && !mods.win {
                            toggle_help_overlay(hwnd);
                        } else if !mods.any() {
                            let is_media = media_keys_ok
                                && STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.preview().is_media()));
                            match vk {
                                VK_F1 => toggle_help_overlay(hwnd),
                                VK_O => trigger_ocr(hwnd),
                                VK_K if is_media => {
                                    media_key(hwnd, qlite::documents::media::PlayKey::Toggle);
                                }
                                VK_S if is_media => {
                                    media_key(hwnd, qlite::documents::media::PlayKey::CycleSpeed);
                                }
                                VK_OEM_4 if is_media => {
                                    media_key(hwnd, qlite::documents::media::PlayKey::SpeedDown);
                                }
                                VK_OEM_6 if is_media => {
                                    media_key(hwnd, qlite::documents::media::PlayKey::SpeedUp);
                                }
                                VK_M if is_media => {
                                    if media_key(hwnd, qlite::documents::media::PlayKey::Mute) {
                                        save_volume_change();
                                    }
                                }
                                VK_M => {
                                    let is_html = STATE.with(|s| {
                                        s.borrow().as_ref().is_some_and(|v| {
                                            v.shown.preview().document().docx_exact_mode().is_none()
                                                && v.shown.preview().html_rendered_mode().is_some()
                                        })
                                    });
                                    if is_html {
                                        toggle_html_mode(hwnd);
                                    } else {
                                        toggle_docx_mode(hwnd);
                                    }
                                }
                                VK_1 | VK_NUMPAD1 => toggle_actual_size(hwnd),
                                VK_I => toggle_exif_info(hwnd),
                                VK_C => toggle_md_filter_ai(hwnd),
                                VK_R => rotate_image(hwnd),
                                VK_B => toggle_image_checker(hwnd),
                                VK_T => quick_toggle_theme(hwnd),
                                VK_BACK => go_back_subview(hwnd),
                                _ => {}
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            WM_CHAR => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                let unit = (wparam.0 & 0xFFFF) as u16;
                // Inline page-jump accepts ASCII digits only.
                let page_jump_handled = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return false };
                    let Some(buf) = v.page_jump.as_mut() else { return false };
                    if (b'0' as u16..=b'9' as u16).contains(&unit) && buf.len() < 6 {
                        buf.push(unit as u8 as char);
                    }
                    true
                });
                if page_jump_handled {
                    let _ = InvalidateRect(hwnd, None, false);
                    return LRESULT(0);
                }
                // Ctrl+F search input text entry (filters control characters < 0x20 and 0x7F).
                let appended = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return false };
                    if !v.search_open || !v.search_focused {
                        return false;
                    }
                    if (0xD800..=0xDBFF).contains(&unit) {
                        v.high_surrogate = Some(unit);
                        return false;
                    }
                    let ch = if (0xDC00..=0xDFFF).contains(&unit) {
                        let Some(hi) = v.high_surrogate.take() else { return false };
                        let cp = 0x10000 + (((hi as u32 - 0xD800) << 10) | (unit as u32 - 0xDC00));
                        match char::from_u32(cp) {
                            Some(c) => c,
                            None => return false,
                        }
                    } else {
                        v.high_surrogate = None;
                        if unit < 0x20 || unit == 0x7F {
                            return false;
                        }
                        match char::from_u32(unit as u32) {
                            Some(c) => c,
                            None => return false,
                        }
                    };
                    if v.search_select_all {
                        v.search_query.clear();
                        v.search_select_all = false;
                    }
                    if v.search_query.chars().count() < 128 {
                        v.search_query.push(ch);
                        return true;
                    }
                    false
                });
                if appended {
                    run_search_query(hwnd, true);
                }
                LRESULT(0)
            }
            WM_IME_STARTCOMPOSITION => {
                let active = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return false };
                    if !v.search_open || !v.search_focused {
                        return false;
                    }
                    if v.search_select_all {
                        v.search_query.clear();
                        v.search_select_all = false;
                    }
                    v.ime_comp.clear();
                    true
                });
                if active {
                    update_ime_pos(hwnd);
                    let _ = InvalidateRect(hwnd, None, false);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_IME_COMPOSITION => {
                let active = STATE.with(|s| {
                    s.borrow().as_ref().is_some_and(|v| v.search_open && v.search_focused)
                });
                if active {
                    let flags = lparam.0 as u32;
                    let mut repaint = false;
                    if flags & GCS_COMPSTR.0 != 0 {
                        let comp = read_ime_comp_str(hwnd);
                        STATE.with(|s| {
                            if let Some(v) = s.borrow_mut().as_mut() {
                                if v.ime_comp != comp {
                                    v.ime_comp = comp;
                                    repaint = true;
                                }
                            }
                        });
                    }
                    if flags & GCS_RESULTSTR.0 != 0 {
                        STATE.with(|s| {
                            if let Some(v) = s.borrow_mut().as_mut() {
                                if !v.ime_comp.is_empty() {
                                    v.ime_comp.clear();
                                    repaint = true;
                                }
                            }
                        });
                    }
                    update_ime_pos(hwnd);
                    if repaint {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                // Let DefWindowProcW translate committed GCS_RESULTSTR into WM_CHAR messages.
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_IME_ENDCOMPOSITION => {
                let cleared = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return false };
                    if v.ime_comp.is_empty() {
                        return false;
                    }
                    v.ime_comp.clear();
                    true
                });
                if cleared {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            // An Alt+ preview key, Alt+Z line-wrap toggle, or Alt+Left/Right sibling switch arrives as a system key.
            WM_SYSKEYDOWN => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                let vk = VIRTUAL_KEY(wparam.0 as u16);
                if key_action(vk) == Some(qlite::hotkey::Action::PreviewKey) {
                    STATE.with(|s| {
                        if let Some(v) = s.borrow_mut().as_mut() {
                            v.suppress_next_syschar = true;
                        }
                    });
                    close_on_preview_key(hwnd);
                    return LRESULT(0);
                }
                let mods = current_mods();
                if mods.alt && !mods.ctrl && !mods.shift && !mods.win {
                    match vk {
                        VK_Z => {
                            STATE.with(|s| {
                                if let Some(v) = s.borrow_mut().as_mut() {
                                    v.suppress_next_syschar = true;
                                }
                            });
                            toggle_wrap(hwnd);
                            return LRESULT(0);
                        }
                        VK_LEFT => {
                            STATE.with(|s| {
                                if let Some(v) = s.borrow_mut().as_mut() {
                                    v.suppress_next_syschar = true;
                                }
                            });
                            navigate_sibling(hwnd, -1);
                            return LRESULT(0);
                        }
                        VK_RIGHT => {
                            STATE.with(|s| {
                                if let Some(v) = s.borrow_mut().as_mut() {
                                    v.suppress_next_syschar = true;
                                }
                            });
                            navigate_sibling(hwnd, 1);
                            return LRESULT(0);
                        }
                        _ => {}
                    }
                }
                STATE.with(|s| {
                    if let Some(v) = s.borrow_mut().as_mut() {
                        v.suppress_next_syschar = false;
                    }
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            // Suppress Windows error beep / system menu when WM_SYSKEYDOWN handled an Alt+ hotkey,
            // while keeping normal Alt+Space system menu intact when not bound as PreviewKey.
            WM_SYSCHAR => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                let suppress = STATE.with(|s| {
                    s.borrow_mut()
                        .as_mut()
                        .is_some_and(|v| std::mem::take(&mut v.suppress_next_syschar))
                });
                if suppress || matches!(wparam.0 as u16, 0x5A | 0x7A | 0x25 | 0x27) {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_LBUTTONDOWN => {
                let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                let mut overlay_changed = false;
                if !hosted() {
                    let (chrome_hit, cleared_input, blurred_search) = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return (None, false, false) };
                        let mut cleared = false;
                        let mut blurred = false;
                        if v.page_jump.is_some() && !v.chrome.is_over_page_pill(x, y) {
                            v.page_jump = None;
                            cleared = true;
                        }
                        if v.search_focused && !v.chrome.is_over_search(x, y) {
                            v.search_focused = false;
                            v.search_select_all = false;
                            v.ime_comp.clear();
                            cleared = true;
                            blurred = true;
                        }
                        if !v.chrome.is_prompt_open()
                            && !v.chrome.is_help_open()
                            && !v.chrome.is_ocr_open()
                            && !v.chrome.is_exif_open()
                            && !v.chrome.is_context_menu_open()
                            && !v.chrome.is_more_open()
                            && !v.chrome.hit_chrome(x, y)
                        {
                            return (None, cleared, blurred);
                        }
                        let extent = v.shown.preview().extent();
                        let scroll_y = v.shown.preview().viewport().scroll_y;
                        let action = v.chrome.on_mouse_down(x, y, extent, scroll_y);
                        let dragging = v.chrome.is_chrome_dragging();
                        (Some((action, dragging)), cleared, blurred)
                    });
                    if blurred_search {
                        set_ime_enabled(hwnd, false);
                    }
                    overlay_changed = cleared_input;
                    if let Some((action, dragging)) = chrome_hit {
                        let _ = KillTimer(hwnd, TOOLTIP_TIMER);
                        if dragging {
                            SetCapture(hwnd);
                        }
                        handle_chrome_action(hwnd, action);
                        let _ = InvalidateRect(hwnd, None, false);
                        set_pointer(hwnd);
                        return LRESULT(0);
                    }
                }
                let (dx, dy) = to_doc_coords(x, y);
                // If an inline block editor is open and the user clicks outside it on the document,
                // commit the current block first and refresh layout before hit-testing.
                if commit_active_editor(hwnd, false) {
                    super::md_editor::purge_events();
                    STATE.with(|s| {
                        if let Some(v) = s.borrow_mut().as_mut() {
                            let dr = v.chrome.doc_rect();
                            if dr.w > 0 && dr.h > 0 {
                                let _ = v.shown.preview_mut().paint(dr.w, dr.h, &v.gdi);
                            }
                        }
                    });
                }
                // In Markdown edit mode, a single click on a non-clickable block opens it directly.
                if !hosted() && wparam.0 & (MK_CONTROL | MK_SHIFT) == 0 {
                    let direct_target = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let v = s.as_mut()?;
                        if !v.edit_mode
                            || !can_edit_active(v)
                            || v.shown.preview().document().kind() != "markdown"
                        {
                            return None;
                        }
                        if v.shown.preview_mut().clickable_at(dx, dy, &v.gdi) {
                            return None;
                        }
                        v.shown.preview_mut().edit_hit_at(dx, dy, &v.gdi)
                    });
                    if let Some(target) = direct_target {
                        open_editor_for_target(hwnd, target);
                        return LRESULT(0);
                    }
                }
                // Legacy Pin button in hosted mode: the same as P.
                if STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.preview().over_pin(dx, dy))) {
                    toggle_pin(hwnd);
                    return LRESULT(0);
                }
                // Click-on-release list rows: show pressed feedback immediately and activate on mouse-up.
                if wparam.0 & (MK_CONTROL | MK_SHIFT) == 0 {
                    let arm_release = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return false };
                        if v.shown.preview_mut().click_on_release_at(dx, dy, &v.gdi) {
                            v.shown.preview_mut().press_visual(dx, dy, &v.gdi);
                            v.list_press = Some((dx, dy));
                            true
                        } else {
                            false
                        }
                    });
                    if arm_release {
                        SetCapture(hwnd);
                        let _ = InvalidateRect(hwnd, None, false);
                        set_pointer(hwnd);
                        return LRESULT(0);
                    }
                }
                // Keep getting the mouse while the button is down, so a drag can leave the window.
                SetCapture(hwnd);
                if wparam.0 & MK_CONTROL != 0 {
                    // Ctrl+drag moves the content, even over text and cells.
                    let (repaint, subview_changed, in_subview) = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return (false, false, false) };
                        let before_trail = v.shown.preview().document().subview_trail();
                        let repaint = v.shown.preview_mut().ctrl_press(dx, dy, &v.gdi);
                        let after_trail = v.shown.preview().document().subview_trail();
                        let subview_changed = after_trail != before_trail;
                        if subview_changed {
                            v.shown.preview_mut().reset_wrap_state();
                            sync_doc_meta(v);
                            if let Some(key) = v.shown.preview().document().view_key() {
                                v.shown.preview_mut().set_mode(v.settings.view_mode(key));
                            }
                            if !v.bench && after_trail.len() > before_trail.len() && !in_archive_subview(v) {
                                let ap = active_path(v);
                                let kind = v.shown.preview().document().kind();
                                if let Some(saved_y) = lookup_reading_pos(&ap, kind) {
                                    v.shown.preview_mut().set_pending_scroll_y(saved_y);
                                }
                            }
                        }
                        (repaint, subview_changed, !after_trail.is_empty())
                    });
                    save_view_change();
                    if subview_changed {
                        reset_transient_chrome(hwnd);
                        if in_subview {
                            maybe_start_word_pdf(hwnd);
                        }
                        query_default_app(hwnd);
                        set_title(hwnd);
                    }
                    if repaint || subview_changed || overlay_changed {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                } else {
                    click(hwnd, dx, dy, wparam.0 & MK_SHIFT != 0);
                    if overlay_changed {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                set_pointer(hwnd);
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                if !hosted() {
                    let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                    let (repaint, blurred_search) = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return (false, false) };
                        let mut rep = false;
                        let mut blurred = false;
                        if v.chrome.close_ocr() {
                            rep = true;
                        }
                        if v.chrome.close_exif() {
                            rep = true;
                        }
                        if v.chrome.close_context_menu() {
                            rep = true;
                        }
                        if v.chrome.close_more_menu() {
                            rep = true;
                        }
                        if v.page_jump.take().is_some() {
                            rep = true;
                        }
                        if v.search_focused && !v.chrome.is_over_search(x, y) {
                            v.search_focused = false;
                            v.search_select_all = false;
                            v.ime_comp.clear();
                            rep = true;
                            blurred = true;
                        }
                        (rep, blurred)
                    });
                    if blurred_search {
                        set_ime_enabled(hwnd, false);
                    }
                    if repaint {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                if !hosted() {
                    let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                    let (opened, closed_help) = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return (false, false) };
                        if v.chrome.close_help() {
                            return (false, true);
                        }
                        let dr = v.chrome.doc_rect();
                        let in_doc = x >= dr.x && x < dr.right() && y >= dr.y && y < dr.bottom();
                        if in_doc && !v.chrome.hit_chrome(x, y) {
                            v.chrome.open_context_menu(x, y);
                            (true, false)
                        } else {
                            (false, false)
                        }
                    });
                    if opened || closed_help {
                        let _ = KillTimer(hwnd, TOOLTIP_TIMER);
                        let _ = InvalidateRect(hwnd, None, false);
                        set_pointer(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_XBUTTONDOWN => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                // Mouse side Back button (XBUTTON1 = 1) navigates back out of drilled-in subviews.
                if ((wparam.0 >> 16) & 0xFFFF) == 1 {
                    go_back_subview(hwnd);
                    return LRESULT(1);
                }
                LRESULT(0)
            }
            // The middle button moves the content in any Preview, over text and cells too.
            WM_MBUTTONDOWN => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                if !hosted() {
                    let consumed = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return false };
                        if v.chrome.close_help()
                            || v.chrome.close_ocr()
                            || v.chrome.close_exif()
                            || v.chrome.close_context_menu()
                            || v.chrome.close_more_menu()
                        {
                            return true;
                        }
                        v.chrome.hit_chrome(x, y)
                    });
                    if consumed {
                        let _ = InvalidateRect(hwnd, None, false);
                        return LRESULT(0);
                    }
                }
                let (dx, dy) = to_doc_coords(x, y);
                SetCapture(hwnd);
                STATE.with(|s| {
                    if let Some(v) = s.borrow_mut().as_mut() {
                        v.shown.preview_mut().pan_press(dx, dy);
                    }
                });
                set_pointer(hwnd);
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                if !hosted() {
                    let on_chrome = STATE.with(|s| {
                        s.borrow().as_ref().is_some_and(|v| {
                            v.chrome.is_prompt_open()
                                || v.chrome.is_help_open()
                                || v.chrome.is_ocr_open()
                                || v.chrome.is_exif_open()
                                || v.chrome.is_context_menu_open()
                                || v.chrome.is_more_open()
                                || v.chrome.hit_chrome(x, y)
                        })
                    });
                    if on_chrome {
                        return LRESULT(0);
                    }
                }
                let (dx, dy) = to_doc_coords(x, y);
                // Commit any open editor, drop stale queued events, and refresh layout BEFORE
                // hit-testing so `edit_hit_at` always sees post-commit byte offsets.
                if !hosted() && STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.editor.is_open())) {
                    let committed = commit_active_editor(hwnd, false);
                    super::md_editor::purge_events();
                    if committed {
                        STATE.with(|s| {
                            if let Some(v) = s.borrow_mut().as_mut() {
                                let dr = v.chrome.doc_rect();
                                if dr.w > 0 && dr.h > 0 {
                                    let _ = v.shown.preview_mut().paint(dr.w, dr.h, &v.gdi);
                                }
                            }
                        });
                    }
                }
                let (is_image, on_clickable, is_release_row) = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return (false, false, false) };
                    let clickable = v.shown.preview_mut().clickable_at(dx, dy, &v.gdi);
                    let release = clickable && v.shown.preview_mut().click_on_release_at(dx, dy, &v.gdi);
                    let is_img = v.shown.preview().document().view_key() == Some("image");
                    (is_img, clickable, release)
                });
                if on_clickable {
                    // Rapid clicks on interactive document controls (e.g. GIF/Media Play/Pause)
                    // must trigger normal click behavior, never Fill/Fit zoom or word selection.
                    if !is_release_row {
                        click(hwnd, dx, dy, wparam.0 & MK_SHIFT != 0);
                    }
                    return LRESULT(0);
                }
                if is_image {
                    toggle_view(hwnd);
                    return LRESULT(0);
                }
                // Double-clicking an editable Markdown block (or plain text) opens the native
                // inline editor right at the clicked character!
                if !hosted() {
                    let edit_target = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let v = s.as_mut()?;
                        if !can_edit_active(v) {
                            return None;
                        }
                        v.shown.preview_mut().edit_hit_at(dx, dy, &v.gdi)
                    });
                    if let Some(target) = edit_target {
                        open_editor_for_target(hwnd, target);
                        return LRESULT(0);
                    }
                }
                if STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.shown.preview_mut().double_click(dx, dy, &v.gdi))) {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                save_view_change();
                LRESULT(0)
            }
            WM_MOUSEMOVE if wparam.0 & (MK_LBUTTON | MK_MBUTTON) != 0 && GetCapture() == hwnd => {
                let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                if !hosted() {
                    let chrome_drag = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let v = s.as_mut()?;
                        if !v.chrome.is_chrome_dragging() {
                            return None;
                        }
                        let extent = v.shown.preview().extent();
                        Some(v.chrome.on_mouse_drag(x, y, extent))
                    });
                    if let Some(maybe_action) = chrome_drag {
                        if let Some(action) = maybe_action {
                            handle_chrome_action(hwnd, action);
                        }
                        return LRESULT(0);
                    }
                }
                let (dx, dy) = to_doc_coords(x, y);
                let list_press_handled = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return None };
                    if v.list_press.is_none() {
                        return None;
                    }
                    let dr = v.chrome.doc_rect();
                    let in_doc = hosted() || (x >= dr.x && x < dr.right() && y >= dr.y && y < dr.bottom());
                    let (px, py) = if in_doc { (dx, dy) } else { (-1, -1) };
                    Some(v.shown.preview_mut().press_visual(px, py, &v.gdi))
                });
                if let Some(repaint) = list_press_handled {
                    if repaint {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                    return LRESULT(0);
                }
                drag(hwnd, dx, dy);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                // Ask for WM_MOUSELEAVE, to clear hover & tooltip when the mouse leaves the window.
                let mut track =
                    TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut track);
                if !hosted() {
                    let (repaint, start_tip, pending_tip, on_chrome, dr) = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return (false, false, false, false, Rect::default()) };
                        let (rep, tip, _) = v.chrome.on_mouse_move(x, y);
                        (rep, tip, v.chrome.has_pending_tooltip(), v.chrome.hit_chrome(x, y), v.chrome.doc_rect())
                    });
                    if start_tip {
                        SetTimer(hwnd, TOOLTIP_TIMER, TOOLTIP_MS, None);
                    } else if !pending_tip {
                        let _ = KillTimer(hwnd, TOOLTIP_TIMER);
                    }
                    if on_chrome {
                        hover(hwnd, -1, -1);
                    } else {
                        hover(hwnd, x - dr.x, y - dr.y);
                    }
                    if repaint {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                } else {
                    hover(hwnd, x, y);
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                let _ = KillTimer(hwnd, TOOLTIP_TIMER);
                if !hosted() {
                    let repaint = STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.chrome.on_mouse_leave()));
                    if repaint {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                hover(hwnd, -1, -1);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == MEDIA_TIMER => {
                let _ = KillTimer(hwnd, MEDIA_TIMER);
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TOOLTIP_TIMER => {
                let _ = KillTimer(hwnd, TOOLTIP_TIMER);
                let show = STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.chrome.show_tooltip()));
                if show {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TOAST_TIMER => {
                let _ = KillTimer(hwnd, TOAST_TIMER);
                let cleared = STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.chrome.clear_toast()));
                if cleared {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == UPGRADE_TIMER => {
                let still_upgrading = STATE.with(|s| {
                    s.borrow().as_ref().is_some_and(|v| {
                        let doc = v.shown.preview().document();
                        doc.docx_upgrading() || doc.plugin_pending().is_some()
                    })
                });
                if still_upgrading {
                    let _ = InvalidateRect(hwnd, None, false);
                } else {
                    let _ = KillTimer(hwnd, UPGRADE_TIMER);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == FLASH_TIMER => {
                let _ = KillTimer(hwnd, FLASH_TIMER);
                let cleared = STATE.with(|s| s.borrow_mut().as_mut().is_some_and(|v| v.chrome.clear_flash()));
                if cleared {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TRANSITION_TIMER => {
                let (kill, repaint) = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return (true, false) };
                    let Some(tr) = &v.transition else { return (true, false) };
                    if tr.started.elapsed().as_millis() >= tr.duration_ms as u128 {
                        v.transition = None;
                        (true, true)
                    } else {
                        (false, true)
                    }
                });
                if kill {
                    let _ = KillTimer(hwnd, TRANSITION_TIMER);
                }
                if repaint {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == OCR_TIMEOUT_TIMER => {
                let _ = KillTimer(hwnd, OCR_TIMEOUT_TIMER);
                let was_running = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return false };
                    std::mem::replace(&mut v.ocr_running, false)
                });
                if was_running {
                    show_toast(hwnd, "文字识别超时，请重试");
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == AUTOSCROLL_TIMER => {
                let mut pt = windows::Win32::Foundation::POINT::default();
                if GetCapture() == hwnd && GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool() {
                    let (dx, dy) = to_doc_coords(pt.x, pt.y);
                    drag(hwnd, dx, dy);
                } else {
                    let _ = KillTimer(hwnd, AUTOSCROLL_TIMER);
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
                let _ = KillTimer(hwnd, AUTOSCROLL_TIMER);
                let had_list_press = STATE.with(|s| {
                    s.borrow_mut().as_mut().and_then(|v| v.list_press.take()).is_some()
                });
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
                if had_list_press {
                    let (dx, dy) = to_doc_coords(x, y);
                    let action = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let v = s.as_mut()?;
                        v.shown.preview_mut().press_visual(-1, -1, &v.gdi);
                        let dr = v.chrome.doc_rect();
                        let in_doc = hosted() || (x >= dr.x && x < dr.right() && y >= dr.y && y < dr.bottom());
                        if in_doc && v.shown.preview_mut().click_on_release_at(dx, dy, &v.gdi) {
                            let old_snap = capture_doc_snapshot(v);
                            let before_depth = v.shown.preview().document().subview_trail().len();
                            Some((old_snap, before_depth))
                        } else {
                            None
                        }
                    });
                    if let Some((old_snap, before_depth)) = action {
                        click(hwnd, dx, dy, false);
                        let after_depth = STATE.with(|s| {
                            s.borrow()
                                .as_ref()
                                .map_or(0, |v| v.shown.preview().document().subview_trail().len())
                        });
                        if after_depth > before_depth {
                            start_transition(hwnd, old_snap, TransitionKind::Forward, TRANSITION_NAV_MS);
                        }
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                    set_pointer(hwnd);
                    return LRESULT(0);
                }
                let clear_chrome = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return false };
                    let had = v.chrome.has_pressed();
                    if had {
                        let _ = v.chrome.on_mouse_up();
                    }
                    had
                });
                if clear_chrome {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_MBUTTONUP => {
                let _ = KillTimer(hwnd, AUTOSCROLL_TIMER);
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
                LRESULT(0)
            }
            WM_CANCELMODE => {
                let _ = KillTimer(hwnd, AUTOSCROLL_TIMER);
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
                let repaint = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return false };
                    let mut rep = false;
                    if v.list_press.take().is_some() && v.shown.preview_mut().press_visual(-1, -1, &v.gdi) {
                        rep = true;
                    }
                    v.shown.preview_mut().release();
                    let had_chrome_press = v.chrome.has_pressed();
                    let _ = v.chrome.on_mouse_up();
                    rep || had_chrome_press
                });
                if repaint {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            // The button went up, or something else took the mouse: end chrome drag, list press or pan.
            WM_CAPTURECHANGED => {
                let (resized_toc, repaint) = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return (None, false) };
                    let mut rep = false;
                    if v.list_press.take().is_some() && v.shown.preview_mut().press_visual(-1, -1, &v.gdi) {
                        rep = true;
                    }
                    v.shown.preview_mut().release();
                    let had_chrome_press = v.chrome.has_pressed();
                    let final_w = v.chrome.on_mouse_up();
                    if let Some(w) = final_w {
                        v.settings.ui.toc_width = w;
                        rep = true;
                    }
                    if had_chrome_press {
                        rep = true;
                    }
                    (final_w, rep)
                });
                if let Some(final_w) = resized_toc {
                    super::settings_save::save(Change::TocWidth(final_w));
                }
                if repaint {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                save_volume_change();
                set_pointer(hwnd);
                LRESULT(0)
            }
            WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
                set_pointer(hwnd);
                LRESULT(1)
            }
            // Windows sends the wheel to the window under the cursor, so this scrolls the
            // Preview while Explorer keeps the focus. Accumulates raw sub-notch deltas for
            // precision touchpads and high-resolution wheels.
            WM_MOUSEWHEEL => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                let delta = ((wparam.0 >> 16) as i16) as i32;
                if delta != 0 {
                    let mut pt = windows::Win32::Foundation::POINT {
                        x: (lparam.0 & 0xFFFF) as i16 as i32,
                        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                    };
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let ctrl = wparam.0 & MK_CONTROL != 0;
                    let shift = wparam.0 & MK_SHIFT != 0;

                    if !hosted() {
                        let modal_wheel = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return None };
                            let help_open = v.chrome.is_help_open();
                            let ocr_open = !help_open && v.chrome.is_ocr_open();
                            if !help_open && !ocr_open {
                                return None;
                            }
                            if v.toc_wheel_accum != 0 && delta.signum() != v.toc_wheel_accum.signum() {
                                v.toc_wheel_accum = 0;
                            }
                            let step = ((42.0 * v.shown.preview().viewport().scale).round() as i32).max(16);
                            let total = v.toc_wheel_accum.saturating_add(delta.saturating_mul(step));
                            let pixels = total / 120;
                            v.toc_wheel_accum = total % 120;
                            let moved = if pixels == 0 {
                                false
                            } else if help_open {
                                v.chrome.scroll_help_pixels(-pixels)
                            } else {
                                v.chrome.scroll_ocr_pixels(-pixels)
                            };
                            Some(moved)
                        });
                        if let Some(moved) = modal_wheel {
                            if moved {
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                            return LRESULT(0);
                        }
                    }

                    if !hosted() && !ctrl && !shift {
                        let toc_handled = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return None };
                            if !v.chrome.is_over_toc(pt.x, pt.y) {
                                return None;
                            }
                            if v.toc_wheel_accum != 0 && delta.signum() != v.toc_wheel_accum.signum() {
                                v.toc_wheel_accum = 0;
                            }
                            let step = ((42.0 * v.shown.preview().viewport().scale).round() as i32).max(16);
                            let total = v.toc_wheel_accum.saturating_add(delta.saturating_mul(step));
                            let pixels = total / 120;
                            v.toc_wheel_accum = total % 120;
                            let moved = pixels != 0 && v.chrome.scroll_toc_pixels(-pixels);
                            Some(moved)
                        });
                        if let Some(moved) = toc_handled {
                            if moved {
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                            return LRESULT(0);
                        }
                    }

                    let (dx, dy) = to_doc_coords(pt.x, pt.y);
                    if !ctrl {
                        let tab_handled = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return None };
                            let p = v.shown.preview();
                            if !p.has_tabs() || !p.is_over_tabs(dy) {
                                return None;
                            }
                            if v.tab_wheel_accum != 0 && delta.signum() != v.tab_wheel_accum.signum() {
                                v.tab_wheel_accum = 0;
                            }
                            let total = v.tab_wheel_accum.saturating_add(delta);
                            let notches = total / 120;
                            v.tab_wheel_accum = total % 120;
                            let moved = notches != 0 && v.shown.preview().scroll_tab_wheel(dy, notches);
                            Some(moved)
                        });
                        if let Some(moved) = tab_handled {
                            if moved {
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                            return LRESULT(0);
                        }
                    }

                    let (old_sx, old_sy) = STATE.with(|s| {
                        s.borrow().as_ref().map_or((0, 0), |v| {
                            let vp = v.shown.preview().viewport();
                            (vp.scroll_x, vp.scroll_y)
                        })
                    });
                    if shift {
                        // Shift+wheel scrolls sideways: away from the user (delta > 0) goes left.
                        let h_delta = -delta;
                        let moved = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return false };
                            if v.wheel_accum_x != 0 && h_delta.signum() != v.wheel_accum_x.signum() {
                                v.wheel_accum_x = 0;
                            }
                            let step = v.shown.preview().steps().line_x.saturating_mul(3).max(1);
                            let total = v.wheel_accum_x.saturating_add(h_delta.saturating_mul(step));
                            let pixels = total / 120;
                            v.wheel_accum_x = total % 120;
                            pixels != 0 && v.shown.preview_mut().scroll_pixels_x(pixels)
                        });
                        if moved {
                            sync_editor_after_scroll(hwnd, old_sx, old_sy);
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    } else if ctrl {
                        let notches = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return 0 };
                            if v.zoom_wheel_accum != 0 && delta.signum() != v.zoom_wheel_accum.signum() {
                                v.zoom_wheel_accum = 0;
                            }
                            let total = v.zoom_wheel_accum.saturating_add(delta);
                            let n = total / 120;
                            v.zoom_wheel_accum = total % 120;
                            n
                        });
                        if notches != 0 {
                            zoom(hwnd, notches, dx, dy);
                        }
                    } else {
                        let moved = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return false };
                            if v.wheel_accum_y != 0 && delta.signum() != v.wheel_accum_y.signum() {
                                v.wheel_accum_y = 0;
                            }
                            let step = v.shown.preview().steps().wheel_y.max(1);
                            let total = v.wheel_accum_y.saturating_add(delta.saturating_mul(step));
                            let pixels = total / 120;
                            v.wheel_accum_y = total % 120;
                            pixels != 0 && v.shown.preview_mut().scroll_pixels_y(-pixels)
                        });
                        if moved {
                            sync_editor_after_scroll(hwnd, old_sx, old_sy);
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
                LRESULT(0)
            }
            // A tilt wheel or a touchpad's sideways swipe: positive is to the right.
            WM_MOUSEHWHEEL => {
                if is_prompt_open() {
                    return LRESULT(0);
                }
                if !hosted()
                    && STATE.with(|s| {
                        s.borrow()
                            .as_ref()
                            .is_some_and(|v| v.chrome.is_help_open() || v.chrome.is_ocr_open())
                    })
                {
                    return LRESULT(0);
                }
                let delta = ((wparam.0 >> 16) as i16) as i32;
                if delta != 0 {
                    let mut pt = windows::Win32::Foundation::POINT {
                        x: (lparam.0 & 0xFFFF) as i16 as i32,
                        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                    };
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let (_, dy) = to_doc_coords(pt.x, pt.y);
                    let tab_handled = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return None };
                        let p = v.shown.preview();
                        if !p.has_tabs() || !p.is_over_tabs(dy) {
                            return None;
                        }
                        if v.tab_wheel_accum != 0 && (-delta).signum() != v.tab_wheel_accum.signum() {
                            v.tab_wheel_accum = 0;
                        }
                        let total = v.tab_wheel_accum.saturating_add(-delta);
                        let notches = total / 120;
                        v.tab_wheel_accum = total % 120;
                        let moved = notches != 0 && v.shown.preview().scroll_tab_wheel(dy, notches);
                        Some(moved)
                    });
                    if let Some(moved) = tab_handled {
                        if moved {
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        return LRESULT(0);
                    }
                    let (old_sx, old_sy) = STATE.with(|s| {
                        s.borrow().as_ref().map_or((0, 0), |v| {
                            let vp = v.shown.preview().viewport();
                            (vp.scroll_x, vp.scroll_y)
                        })
                    });
                    let moved = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let Some(v) = s.as_mut() else { return false };
                        if v.wheel_accum_x != 0 && delta.signum() != v.wheel_accum_x.signum() {
                            v.wheel_accum_x = 0;
                        }
                        let step = v.shown.preview().steps().line_x.saturating_mul(3).max(1);
                        let total = v.wheel_accum_x.saturating_add(delta.saturating_mul(step));
                        let pixels = total / 120;
                        v.wheel_accum_x = total % 120;
                        pixels != 0 && v.shown.preview_mut().scroll_pixels_x(pixels)
                    });
                    if moved {
                        sync_editor_after_scroll(hwnd, old_sx, old_sy);
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                LRESULT(0)
            }
            WM_COPYDATA => {
                match win_instance::received(lparam) {
                    // A pinned window keeps its file: it never takes a hand-over.
                    Some((tag @ (SHOW_PATH | handover::TOGGLE_PATH | handover::SWITCH_PATH), Some(path))) => path_message(hwnd, tag, &path),
                    // A path message with its file, for a Viewer in an AppContainer.
                    Some((handover::GIVEN_PATH, Some(data))) => match handover::parse_given_path(&data.to_string_lossy()) {
                        Some((how, value, path)) if super::container::take(value, &path) => path_message(hwnd, how.tag(), &path),
                        _ => LRESULT(handover::FILE_REFUSED as isize),
                    },
                    // The Helper finished a "Copy to...".
                    Some((handover::COPY_DONE, Some(data))) => LRESULT(super::copy_out::finished(&data.to_string_lossy()) as isize),
                    // The user answered the Helper's "Load the pictures?" box for this Preview.
                    Some((handover::SERVERS_ANSWERED, Some(data))) => {
                        let Some((ask, yes)) = handover::parse_servers_answer(&data.to_string_lossy()) else { return LRESULT(0) };
                        let mine = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            s.as_mut().is_some_and(|v| v.shown.preview_mut().document_mut().servers_answered(ask, yes))
                        });
                        if mine {
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        LRESULT(mine as isize)
                    }
                    // Kept for the path message that follows it (see `host_for_next_show`).
                    Some((handover::HOST, Some(spec))) => {
                        let spec = spec.to_string_lossy();
                        let parsed = (spec.len() <= qlite::host_frame::MAX_SPEC).then(|| HostSpec::parse(&spec));
                        PENDING_HOST.with(|p| *p.borrow_mut() = parsed);
                        LRESULT(1)
                    }
                    Some((RAISE_IF_SHOWING, Some(path))) => {
                        let mine = STATE.with(|s| s.borrow().as_ref().is_some_and(|v| v.shown.shows_pinned(&path)));
                        if mine {
                            raise(hwnd);
                            let _ = FlashWindow(hwnd, true);
                        }
                        LRESULT(mine as isize)
                    }
                    Some((THEME, Some(name))) => {
                        let choice = name.to_str().and_then(Choice::from_name);
                        if let Some(choice) = choice {
                            STATE.with(|s| {
                                if let Some(v) = s.borrow_mut().as_mut() {
                                    v.settings.theme = choice;
                                }
                            });
                            apply_theme(hwnd);
                        }
                        LRESULT(choice.is_some() as isize)
                    }
                    Some((PREVIEW_KEY_CHANGED, Some(name))) => {
                        let key = name.to_str().and_then(|n| qlite::hotkey::Hotkey::parse(n).ok());
                        if let Some(key) = key {
                            PREVIEW_KEY.store(key.pack(), std::sync::atomic::Ordering::Relaxed);
                        }
                        LRESULT(key.is_some() as isize)
                    }
                    // Checked like a Viewer's save: only a known Fill/Fit choice is taken.
                    Some((VIEW, Some(data))) => match data.to_str().and_then(handover::parse_save) {
                        Some(Change::View(key, mode)) => {
                            STATE.with(|s| {
                                if let Some(v) = s.borrow_mut().as_mut() {
                                    v.settings.set_view_mode(key, mode);
                                }
                            });
                            LRESULT(1)
                        }
                        _ => LRESULT(0),
                    },
                    // Live UI settings broadcast from the settings window / Helper.
                    Some((handover::UI_SETTINGS_CHANGED, Some(data))) => {
                        let text = data.to_string_lossy();
                        let loaded = if super::container::active() {
                            qlite::settings::load_text(&text, qlite::launch::given().admin_text.as_deref())
                        } else {
                            qlite::settings::load_text(&text, super::trust::admin_file().text())
                        };
                        let mut resize_dims: Option<(i32, i32)> = None;
                        let was_dark = documents::theme::is_dark();
                        let mut polarity_changed = false;
                        let mut plugin_route_changed = false;
                        STATE.with(|s| {
                            if let Some(v) = s.borrow_mut().as_mut() {
                                let ext = documents::extension(v.shown.path());
                                let old_route = (!ext.is_empty()).then(|| {
                                    v.settings
                                        .ui
                                        .runtime_plugin_routes
                                        .iter()
                                        .find(|r| r.ext.eq_ignore_ascii_case(&ext))
                                        .cloned()
                                }).flatten();
                                let size_changed = v.settings.ui.win_size != loaded.settings.ui.win_size
                                    || v.settings.ui.custom_width != loaded.settings.ui.custom_width
                                    || v.settings.ui.custom_height != loaded.settings.ui.custom_height;
                                v.settings.ui = loaded.settings.ui;
                                v.settings.theme = loaded.settings.theme;
                                v.settings.window = loaded.settings.window;
                                v.settings.types = loaded.settings.types;
                                v.settings.autoplay = loaded.settings.autoplay;
                                v.settings.program_hash = loaded.settings.program_hash;
                                v.settings.virustotal = loaded.settings.virustotal;
                                v.settings.trusted_servers = loaded.settings.trusted_servers;
                                v.shown.update_context(&v.settings);
                                let new_route = (!ext.is_empty()).then(|| {
                                    v.settings
                                        .ui
                                        .runtime_plugin_routes
                                        .iter()
                                        .find(|r| r.ext.eq_ignore_ascii_case(&ext))
                                        .cloned()
                                }).flatten();
                                plugin_route_changed = old_route != new_route;
                                if v.settings.ui.scheme.is_dark() {
                                    v.last_dark_scheme = v.settings.ui.scheme;
                                } else {
                                    v.last_light_scheme = v.settings.ui.scheme;
                                }
                                v.chrome.set_toc_width(v.settings.ui.toc_width);
                                if size_changed {
                                    resize_dims = Some(v.settings.ui.effective_dimensions());
                                }
                                if !hosted() {
                                    qlite::settings::apply_ui_theme(&v.settings.ui);
                                    if documents::theme::custom_ui().is_none() {
                                        let eff = resolve_effective_scheme(
                                            v.settings.theme,
                                            v.settings.ui.scheme,
                                            v.last_light_scheme,
                                            v.last_dark_scheme,
                                        );
                                        documents::theme::set_scheme(eff);
                                        documents::theme::set_accent(v.settings.ui.accent);
                                    }
                                    polarity_changed = documents::theme::is_dark() != was_dark;
                                }
                            }
                        });
                        if !hosted() {
                            win_theme::title_bar(hwnd, documents::theme::is_dark());
                            apply_win_chrome_attrs(hwnd);
                            if let Some(dims) = resize_dims {
                                placement::resize_to(hwnd, dims);
                            }
                        }
                        if plugin_route_changed || (!hosted() && polarity_changed) {
                            let is_hosted = hosted();
                            STATE.with(|s| {
                                if let Some(v) = s.borrow_mut().as_mut() {
                                    let doc = v.shown.preview().document();
                                    let editing = v.shown.preview().edit_dirty() || v.editor.is_open();
                                    let should_reload = if editing {
                                        false
                                    } else if plugin_route_changed {
                                        !v.hidden && !doc.in_subview()
                                    } else {
                                        !v.hidden
                                            && !doc.in_subview()
                                            && !doc.is_media()
                                            && !doc.docx_upgrading()
                                            && doc.plugin_pending().is_none()
                                    };
                                    if should_reload {
                                        v.shown.reload();
                                        v.shown.preview_mut().set_legacy_overlays(is_hosted);
                                        if let Some(key) = v.shown.preview().document().view_key() {
                                            v.shown.preview_mut().set_mode(v.settings.view_mode(key));
                                        }
                                        sync_doc_meta(v);
                                        if v.search_open {
                                            v.search_hits.clear();
                                            v.search_index = None;
                                            v.shown.preview_mut().set_search_highlight("", None);
                                        }
                                    }
                                }
                            });
                        }
                        if !hosted() {
                            apply_editor_theme_detached();
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                        LRESULT(1)
                    }
                    // Helper finished installing a previewed extension package.
                    Some((handover::INSTALL_EXTENSION_DONE, Some(data))) => {
                        let Some((ok, msg)) = handover::parse_install_extension_done(&data.to_string_lossy()) else {
                            return LRESULT(0);
                        };
                        STATE.with(|s| {
                            if let Some(v) = s.borrow_mut().as_mut() {
                                let _ = v.shown.preview_mut().document_mut().install_extension_done(ok, &msg);
                            }
                        });
                        if !msg.is_empty() {
                            show_toast(hwnd, msg);
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                        LRESULT(1)
                    }
                    // DecoderBroker finished running a trusted format-converter plugin.
                    Some((handover::PLUGIN_CONVERT_READY, Some(data))) => {
                        let Some(ready) = handover::parse_plugin_convert_ready(&data.to_string_lossy()) else {
                            return LRESULT(0);
                        };
                        let (matched, rerun_search) = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return (false, false) };
                            if v.hidden {
                                return (false, false);
                            }
                            let path_matches = handover::same_file(v.shown.path(), &ready.path)
                                || v.shown
                                    .preview()
                                    .document()
                                    .subview_path()
                                    .is_some_and(|p| handover::same_file(&p, &ready.path));
                            if !path_matches || v.shown.preview().document().plugin_pending().is_none() {
                                // Stale response: return 0 without closing `ready.handle`
                                // (decoder_broker closes it via DUPLICATE_CLOSE_SOURCE).
                                return (false, false);
                            }
                            if ready.handle == 0 || ready.status != "ok" {
                                v.shown.preview_mut().document_mut().plugin_failed(ready.status);
                                return (true, false);
                            }
                            let Some(kind) = qlite::extensions::PluginOutputKind::from_str(&ready.output_kind) else {
                                v.shown
                                    .preview_mut()
                                    .document_mut()
                                    .plugin_failed("不支持的插件输出格式".to_string());
                                return (true, false);
                            };
                            use std::io::Read;
                            use std::os::windows::io::FromRawHandle;
                            use windows::Win32::{
                                Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, GENERIC_READ},
                                Storage::FileSystem::{GetFileType, FILE_TYPE_DISK},
                            };
                            // Duplicate `ready.handle` into our own local handle so the Broker
                            // retains exclusive ownership to close `ready.handle` via
                            // DUPLICATE_CLOSE_SOURCE (prevents double-close crashes under
                            // ProcessStrictHandleCheckPolicy).
                            let mut local_h = HANDLE::default();
                            let me = GetCurrentProcess();
                            let dup_ok = DuplicateHandle(
                                me,
                                HANDLE(ready.handle as *mut _),
                                me,
                                &mut local_h,
                                GENERIC_READ.0,
                                false,
                                DUPLICATE_SAME_ACCESS,
                            )
                            .is_ok();
                            if !dup_ok {
                                v.shown
                                    .preview_mut()
                                    .document_mut()
                                    .plugin_failed("无法读取插件输出句柄".to_string());
                                return (true, false);
                            }
                            let f = std::fs::File::from_raw_handle(local_h.0);
                            if GetFileType(local_h) != FILE_TYPE_DISK {
                                drop(f);
                                v.shown
                                    .preview_mut()
                                    .document_mut()
                                    .plugin_failed("插件输出句柄类型无效".to_string());
                                return (true, false);
                            }
                            let mut ctx = v.settings.open_context(v.pdfium.clone());
                            ctx.host = super::platform::host();
                            ctx.copy_files = v.shown.pinned();
                            ctx.show_all = v.shown.shows_all();
                            let opened = if kind == qlite::extensions::PluginOutputKind::Pdf {
                                qlite::documents::pdf::open_from_file(f, &ctx)
                            } else {
                                let cap = qlite::extensions::MAX_PLUGIN_OUTPUT_BYTES;
                                let mut bytes = Vec::new();
                                match f.take(cap as u64 + 1).read_to_end(&mut bytes) {
                                    Ok(_) if bytes.len() > cap => Err("插件输出文件超过 32 MB 上限".to_string()),
                                    Ok(_) if bytes.is_empty() => Err("插件输出内容为空".to_string()),
                                    Ok(_) => qlite::documents::open_plugin_output(bytes, kind, &ready.path, &ctx),
                                    Err(e) => Err(format!("读取插件输出失败：{e}")),
                                }
                            };
                            match opened {
                                Ok(converted_doc) => {
                                    if v.shown.preview_mut().document_mut().apply_plugin_output(converted_doc) {
                                        if let Some(vkey) = v.shown.preview().document().view_key() {
                                            v.shown.preview_mut().set_mode(v.settings.view_mode(vkey));
                                        }
                                        let rerun = v.search_open && !v.search_query.is_empty();
                                        if v.search_open {
                                            v.search_hits.clear();
                                            v.search_index = None;
                                            v.shown.preview_mut().set_search_highlight("", None);
                                        }
                                        v.has_outline = v.shown.preview().outline().len() >= 2;
                                        return (true, rerun);
                                    }
                                    v.shown
                                        .preview_mut()
                                        .document_mut()
                                        .plugin_failed("当前视图拒绝加载插件结果".to_string());
                                }
                                Err(reason) => {
                                    v.shown.preview_mut().document_mut().plugin_failed(reason);
                                }
                            }
                            (true, false)
                        });
                        if matched {
                            let _ = KillTimer(hwnd, UPGRADE_TIMER);
                            if rerun_search {
                                run_search_query(hwnd, false);
                            }
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        LRESULT(matched as isize)
                    }
                    // Background clean Word COM -> PDF conversion finished.
                    Some((handover::WORD_PDF_READY, Some(data))) => {
                        let Some(ready) = handover::parse_word_pdf_ready(&data.to_string_lossy()) else {
                            return LRESULT(0);
                        };
                        let (matched, toast_msg, rerun_search) = STATE.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(v) = s.as_mut() else { return (false, None, false) };
                            if v.hidden {
                                return (false, None, false);
                            }
                            let path_matches = handover::same_file(v.shown.path(), &ready.path)
                                || v.shown
                                    .preview()
                                    .document()
                                    .subview_path()
                                    .is_some_and(|p| handover::same_file(&p, &ready.path));
                            let doc = v.shown.preview().document();
                            let accepts_docx = match doc.docx_exact_mode() {
                                None => false,
                                Some(true) if !doc.docx_upgrading() => false,
                                Some(_) => true,
                            };
                            if !path_matches || !accepts_docx {
                                // Return 0 without closing `ready.handle`: decoder_broker closes it via DUPLICATE_CLOSE_SOURCE.
                                return (false, None, false);
                            }
                            if ready.handle != 0 && ready.status == "ok" {
                                use std::os::windows::io::FromRawHandle;
                                use windows::Win32::{
                                    Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, GENERIC_READ},
                                    Storage::FileSystem::{GetFileType, FILE_TYPE_DISK},
                                };
                                // Duplicate `ready.handle` into our own local handle so the Broker
                                // retains exclusive ownership to close `ready.handle` via
                                // DUPLICATE_CLOSE_SOURCE (prevents double-close crashes under
                                // ProcessStrictHandleCheckPolicy).
                                let mut local_h = HANDLE::default();
                                let me = GetCurrentProcess();
                                let dup_ok = DuplicateHandle(
                                    me,
                                    HANDLE(ready.handle as *mut _),
                                    me,
                                    &mut local_h,
                                    GENERIC_READ.0,
                                    false,
                                    DUPLICATE_SAME_ACCESS,
                                )
                                .is_ok();
                                if dup_ok {
                                    let f = std::fs::File::from_raw_handle(local_h.0);
                                    if GetFileType(local_h) == FILE_TYPE_DISK {
                                        let ctx = v.settings.open_context(v.pdfium.clone());
                                        match qlite::documents::pdf::open_from_file(f, &ctx) {
                                            Ok(pdf_doc) => {
                                                let ratio = v.shown.preview().scroll_ratio();
                                                if v.shown.preview_mut().document_mut().apply_word_pdf(pdf_doc) {
                                                    let is_pptx = v.shown.preview().document().kind() == "pptx";
                                                    let vkey = v.shown.preview().document().view_key().unwrap_or("pdf");
                                                    v.shown.preview_mut().set_mode(v.settings.view_mode(vkey));
                                                    let dr = v.chrome.doc_rect();
                                                    if dr.w > 0 && dr.h > 0 {
                                                        let (frame, _) = v.shown.preview_mut().paint(dr.w, dr.h, &v.gdi);
                                                        let max_y = (frame.extent.height - dr.h).max(0);
                                                        let target_y = (ratio * max_y as f64).round() as i32;
                                                        v.shown.preview_mut().scroll_to_y(target_y);
                                                    }
                                                    let rerun = v.search_open && !v.search_query.is_empty();
                                                    if v.search_open {
                                                        v.search_hits.clear();
                                                        v.search_index = None;
                                                        v.shown.preview_mut().set_search_highlight("", None);
                                                    }
                                                    v.has_outline = v.shown.preview().outline().len() >= 2;
                                                    return (
                                                        true,
                                                        Some(if is_pptx { "已切换精确打印页" } else { "已切换 Word 精确打印页" }),
                                                        rerun,
                                                    );
                                                }
                                            }
                                            Err(_) => {
                                                v.shown.preview_mut().document_mut().word_pdf_failed();
                                            }
                                        }
                                    } else {
                                        drop(f);
                                        v.shown.preview_mut().document_mut().word_pdf_failed();
                                    }
                                } else {
                                    v.shown.preview_mut().document_mut().word_pdf_failed();
                                }
                            } else {
                                v.shown.preview_mut().document_mut().word_pdf_failed();
                            }
                            (true, None, false)
                        });
                        if matched {
                            let _ = KillTimer(hwnd, UPGRADE_TIMER);
                            if rerun_search {
                                run_search_query(hwnd, false);
                            }
                            if let Some(msg) = toast_msg {
                                show_toast(hwnd, msg);
                            } else {
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                        LRESULT(matched as isize)
                    }
                    // Helper Spacebar media pause toggle when Explorer holds focus (B2).
                    Some((handover::TOGGLE_MEDIA_PAUSE, _)) => {
                        let _ = media_key(hwnd, qlite::documents::media::PlayKey::Toggle);
                        LRESULT(1)
                    }
                    // Helper reports no sibling files exist in the current directory (B5).
                    Some((handover::SIBLING_EMPTY, _)) => {
                        show_toast(hwnd, "当前目录没有可切换的相邻文件");
                        LRESULT(1)
                    }
                    // Helper replied with offline Windows 11 OCR recognition result.
                    Some((handover::OCR_IMAGE_READY, Some(data))) => {
                        if let Some(ready) = handover::parse_ocr_image_ready(&data.to_string_lossy()) {
                            let matched = STATE.with(|s| {
                                let mut s = s.borrow_mut();
                                let Some(v) = s.as_mut() else { return false };
                                if v.hidden || !handover::same_file(&active_path(v), &ready.path) {
                                    return false;
                                }
                                v.ocr_running = false;
                                if ready.ok && !ready.text.trim().is_empty() {
                                    v.chrome.open_ocr(ready.text.clone());
                                }
                                true
                            });
                            if matched {
                                let _ = KillTimer(hwnd, OCR_TIMEOUT_TIMER);
                                if !ready.ok {
                                    show_toast(hwnd, ready.text);
                                } else if ready.text.trim().is_empty() {
                                    show_toast(hwnd, "图片中未识别到文字");
                                } else {
                                    show_toast(hwnd, "文字识别完成，点击「复制全部」即可复制");
                                }
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                            LRESULT(matched as isize)
                        } else {
                            LRESULT(0)
                        }
                    }
                    // Helper replied with friendly default app name for an extension.
                    Some((handover::DEFAULT_APP_REPLY, Some(data))) => {
                        if let Some((ext, name)) = handover::parse_default_app_reply(&data.to_string_lossy()) {
                            STATE.with(|s| {
                                if let Some(v) = s.borrow_mut().as_mut() {
                                    v.default_app = Some((ext, name));
                                }
                            });
                            let _ = InvalidateRect(hwnd, None, false);
                            LRESULT(1)
                        } else {
                            LRESULT(0)
                        }
                    }
                    _ => LRESULT(0),
                }
            }
            // Windows switched between light and dark apps: follow it if set to.
            WM_SETTINGCHANGE if win_theme::is_color_change(lparam) => {
                apply_theme(hwnd);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SYSCOMMAND if wparam.0 & 0xFFF0 == IDM_PIN => {
                toggle_pin(hwnd);
                LRESULT(0)
            }
            WM_FILE_CHANGED => {
                // Saves come as bursts of writes: reload once they settle (unless QView itself
                // just saved this file or the user is actively editing / holds unsaved edits).
                let action = STATE.with(|s| {
                    let s = s.borrow();
                    let v = s.as_ref()?;
                    let suppressed = v.suppress_watch_until.is_some_and(|t| Instant::now() < t);
                    if !v.shown.reloads_on_change() || suppressed {
                        return None;
                    }
                    if v.editor.is_open() || v.shown.preview().edit_dirty() {
                        Some(false)
                    } else {
                        Some(true)
                    }
                });
                match action {
                    Some(true) => {
                        SetTimer(hwnd, RELOAD_TIMER, RELOAD_SETTLE_MS, None);
                    }
                    Some(false) => {
                        show_toast(hwnd, "文件已在外部更新，按 Ctrl+S 可处理冲突或按 F5 重载");
                    }
                    None => {}
                }
                LRESULT(0)
            }
            super::platform::WM_APP_DEFERRED_ACTION => {
                run_deferred_actions(hwnd);
                LRESULT(0)
            }
            WM_CLOSE => {
                dismiss(hwnd);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == LINGER_TIMER => {
                let _ = KillTimer(hwnd, LINGER_TIMER);
                if STATE.with(|s| s.borrow().as_ref().is_none_or(|v| v.hidden)) {
                    // Nothing came: the Viewer ends as a closed one always did.
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == RELOAD_TIMER => {
                let _ = KillTimer(hwnd, RELOAD_TIMER);
                let editing = STATE.with(|s| {
                    s.borrow()
                        .as_ref()
                        .is_some_and(|v| v.editor.is_open() || v.shown.preview().edit_dirty())
                });
                if editing {
                    show_toast(hwnd, "文件已在外部更新，按 Ctrl+S 可处理冲突或按 F5 重载");
                } else {
                    let _ = reload(hwnd);
                }
                LRESULT(0)
            }
            // A pinned window sits beside the user's work: when they leave it, hand its pages
            // back to Windows. They come back as it is scrolled.
            WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
                let (trim, repaint) = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(v) = s.as_mut() else { return (false, false) };
                    let mut rep = false;
                    if v.list_press.take().is_some() && v.shown.preview_mut().press_visual(-1, -1, &v.gdi) {
                        rep = true;
                    }
                    let had_chrome_press = v.chrome.has_pressed();
                    if had_chrome_press {
                        let _ = v.chrome.on_mouse_up();
                        rep = true;
                    }
                    if v.chrome.close_context_menu() {
                        rep = true;
                    }
                    (v.shown.trims_when_inactive(), rep)
                });
                if repaint {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                if trim {
                    let _ = EmptyWorkingSet(GetCurrentProcess());
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DPICHANGED => {
                commit_active_editor(hwnd, false);
                cancel_transition(hwnd);
                let _ = KillTimer(hwnd, TOOLTIP_TIMER);
                let scale = placement::dpi_changed(hwnd, wparam.0, lparam);
                let dpi = ((wparam.0 & 0xFFFF) as i32).max(96);
                let slop = (GetSystemMetrics(SM_CXDRAG).max(GetSystemMetrics(SM_CYDRAG)).max(4) * dpi / 96).max(4);
                STATE.with(|s| {
                    if let Some(v) = s.borrow_mut().as_mut() {
                        v.shown.preview_mut().set_scale(scale);
                        v.shown.preview_mut().set_drag_slop(slop);
                        v.chrome.dismiss_popups();
                        v.canvas.release();
                    }
                });
                // Re-sync title/taskbar icons, DWM frame border, and IME anchor outside STATE borrow.
                set_icons(hwnd);
                if !hosted() {
                    apply_win_chrome_attrs(hwnd);
                }
                update_ime_pos(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(0)
            }
            WM_DESTROY => {
                // A hosted Preview that ends instead of lingering (audio, video) closes here.
                host_closed();
                debug::emit(|| Event::Exit {
                    previews: STATE.with(|s| s.borrow().as_ref().map_or(0, |v| v.shown.previews())),
                });
                // Only the live Preview's place is remembered (when enabled); a pinned window's isn't.
                let keep = !hosted()
                    && STATE.with(|s| {
                        s.borrow().as_ref().is_some_and(|v| {
                            !v.bench && v.shown.remembers_place() && v.settings.ui.remember_window_size
                        })
                    });
                if keep {
                    placement::save(hwnd);
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn paint(hwnd: HWND) {
    trace("paint begin");
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let client_w = rc.right - rc.left;
    let client_h = rc.bottom - rc.top;
    let is_hosted = hosted();

    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(v) = s.as_mut() else { return };
        let painting = Instant::now();

        let kind = if is_hosted {
            let (frame, kind) = v.shown.preview_mut().paint(client_w, client_h, &v.gdi);
            if v.shown.preview().document().busy() {
                let _ = InvalidateRect(hwnd, None, false);
            }
            if let Some(ms) = v.shown.preview().document().repaint_after() {
                SetTimer(hwnd, MEDIA_TIMER, ms, None);
            } else {
                let _ = KillTimer(hwnd, MEDIA_TIMER);
            }
            trace("view done");
            let viewed = Instant::now();
            let stats = super::paint::paint_buffered(hdc, &v.gdi, &frame, rc);
            trace("draw done");
            emit_paint_debug(v, kind, painting, viewed, frame.items.len(), stats);
            kind
        } else {
            let scale = v.shown.preview().viewport().scale;
            let is_image = v.shown.preview().document().view_key() == Some("image");
            let doc_rect = v.chrome.compute_doc_rect(client_w, client_h, scale, &v.settings.ui, v.has_outline, is_image);

            let (doc_frame, kind) = v.shown.preview_mut().paint(doc_rect.w.max(1), doc_rect.h.max(1), &v.gdi);
            if v.shown.preview().document().busy() {
                let _ = InvalidateRect(hwnd, None, false);
            }
            if let Some(ms) = v.shown.preview().document().repaint_after() {
                SetTimer(hwnd, MEDIA_TIMER, ms, None);
            } else {
                let _ = KillTimer(hwnd, MEDIA_TIMER);
            }
            if v.shown.preview().document().docx_upgrading() || v.shown.preview().document().plugin_pending().is_some() {
                SetTimer(hwnd, UPGRADE_TIMER, UPGRADE_MS, None);
            } else {
                let _ = KillTimer(hwnd, UPGRADE_TIMER);
            }
            trace("view done");
            let viewed = Instant::now();

            // Single-call outline fetch per frame + O(1) page_count (A8).
            let outline = v.shown.preview().outline();
            let now_has_outline = outline.len() >= 2;
            if now_has_outline != v.has_outline {
                v.has_outline = now_has_outline;
                let _ = InvalidateRect(hwnd, None, false);
            }
            let active_outline = v.shown.preview().active_outline_in(&outline);
            let vp = v.shown.preview().viewport();
            let extent = v.shown.preview().extent();
            let has_tabs = v.shown.preview().has_tabs();
            let has_selection = v.shown.preview().has_selection();
            let page_count = v.shown.preview().page_count();
            let actual_size_zoom = v.shown.preview().actual_size_zoom();
            let search_filter_active = v.shown.preview().search_filter_active();
            let doc = v.shown.preview().document();
            let can_filter_search = matches!(
                doc.kind(),
                "folder" | "zip" | "7z" | "rar" | "tar" | "iso" | "gzip" | "xz" | "bzip2"
            );
            let page_info = doc.page_at(&vp).and_then(|p| {
                let total = page_count.unwrap_or_else(|| count_pages(doc, &vp));
                (total > 0).then_some((p + 1, total))
            });
            let meta = build_meta_text(v.file_size, doc, page_info);
            let subview_trail = doc.subview_trail();
            let subview_path = doc.subview_path();
            let in_archive_subview = doc.in_subview() && subview_path.is_none();
            let active_p = subview_path.as_deref().unwrap_or(v.shown.path());
            let is_dir = doc.kind() == "folder";
            let file_icon = FileIconKind::for_path(active_p, is_dir);
            let ext = documents::extension(active_p);
            let default_app = v
                .default_app
                .as_ref()
                .filter(|(e, _)| *e == ext)
                .map(|(_, name)| name.as_str());
            let search_match = if !v.search_query.is_empty() {
                if v.search_hits.is_empty() {
                    Some((0, 0))
                } else {
                    Some((v.search_index.map_or(1, |i| i + 1), v.search_hits.len()))
                }
            } else {
                None
            };

            let is_hex = doc.kind() == "hex";
            let can_toggle_hex = is_hex
                || (!in_archive_subview
                    && doc.kind() != "folder"
                    && doc.kind() != "zip"
                    && v.file_size.is_some());
            let supports_edit = can_edit_active(v);
            let edit_dirty = supports_edit && (doc.edit_dirty() || v.editor_dirty);
            let can_ocr = can_ocr_active(v);
            let is_grid_selection = v.shown.preview().is_cell_selection();
            let inline_edit_frame = if v.editor.is_open() && !v.editor.is_whole_doc() {
                v.editor.current_frame_rect()
            } else {
                None
            };

            let ctx = ChromeContext {
                client_w,
                client_h,
                scale: vp.scale,
                ui_cfg: &v.settings.ui,
                title: v.shown.title(),
                meta: &meta,
                file_icon,
                doc_kind: doc.kind(),
                subview_trail,
                view_key: doc.view_key(),
                view_mode: vp.mode,
                pinned: v.shown.pinned(),
                maximized: IsZoomed(hwnd).as_bool(),
                extent,
                scroll_x: vp.scroll_x,
                scroll_y: vp.scroll_y,
                zoom: vp.zoom,
                actual_size_zoom,
                has_tabs,
                has_selection,
                in_archive_subview,
                outline: &outline,
                active_outline,
                page_info,
                page_jump_input: v.page_jump.as_deref(),
                search_open: v.search_open,
                search_focused: v.search_focused,
                search_select_all: v.search_select_all,
                search_query: &v.search_query,
                ime_comp: &v.ime_comp,
                search_match,
                can_filter_search,
                search_filter_active,
                docx_exact_mode: doc.docx_exact_mode(),
                docx_upgrading: doc.docx_upgrading() || doc.plugin_pending().is_some(),
                html_rendered_mode: doc.html_rendered_mode(),
                is_hex,
                can_toggle_hex,
                md_filter_ai: doc.md_filter_ai(),
                image_checker: doc.image_checker(),
                default_app,
                now_ticks: GetTickCount(),
                supports_edit,
                edit_mode: v.edit_mode,
                edit_dirty,
                can_ocr,
                ocr_running: v.ocr_running,
                is_grid_selection,
                inline_edit_frame,
            };
            let chrome_frame = v.chrome.build(&ctx, &v.gdi);
            let ui_bg = documents::theme::ui_colors().win_bg;
            let mut finish_transition = false;
            let stats = {
                let transition = match v.transition.as_ref() {
                    Some(tr) => {
                        let elapsed_ms = tr.started.elapsed().as_secs_f32() * 1000.0;
                        let size_ok = tr.old.width == doc_rect.w
                            && tr.old.height == doc_rect.h
                            && doc_rect.w > 0
                            && doc_rect.h > 0;
                        if !size_ok || elapsed_ms >= tr.duration_ms as f32 {
                            finish_transition = true;
                            None
                        } else {
                            let t = (elapsed_ms / tr.duration_ms.max(1) as f32).clamp(0.0, 1.0);
                            Some(TransitionBlend {
                                old: &tr.old,
                                kind: tr.kind,
                                eased: ease_out_cubic(t),
                                scale: vp.scale,
                            })
                        }
                    }
                    None => None,
                };
                super::paint::paint_composite(
                    hdc,
                    &mut v.canvas,
                    &v.gdi,
                    ui_bg,
                    &doc_frame,
                    doc_rect,
                    &chrome_frame,
                    rc,
                    transition,
                )
            };
            if finish_transition {
                v.transition = None;
                let _ = KillTimer(hwnd, TRANSITION_TIMER);
            }
            trace("draw done");
            emit_paint_debug(v, kind, painting, viewed, doc_frame.items.len() + chrome_frame.items.len(), stats);
            kind
        };

        // Time-to-first-pixel: measured once, after the first complete paint.
        if kind == PaintKind::First {
            let ttfp_ms = v.start.elapsed().as_secs_f64() * 1000.0;
            if v.bench {
                trace("report");
                report(v.shown.title(), ttfp_ms);
                if v.bench_scroll {
                    trace("scroll");
                    let vp = v.shown.preview().viewport();
                    let times = qlite::bench::scroll_script(v.shown.preview_mut().document_mut(), vp, &v.gdi);
                    report_scroll(v.shown.title(), times);
                }
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    });
    let _ = EndPaint(hwnd, &ps);
}

fn emit_paint_debug(
    v: &mut Viewer,
    kind: PaintKind,
    painting: Instant,
    viewed: Instant,
    items: usize,
    ps_stats: super::paint::PaintStats,
) {
    debug::emit(|| {
        let since = match (kind, v.swapped_at.take()) {
            (PaintKind::First, _) => Some(v.start),
            (PaintKind::AfterSwap, at) => at,
            (PaintKind::Repeat, _) => None,
        };
        let vp = v.shown.preview().viewport();
        Event::Paint {
            kind,
            view_ms: (viewed - painting).as_secs_f64() * 1000.0,
            draw_ms: viewed.elapsed().as_secs_f64() * 1000.0,
            items,
            texts: ps_stats.texts,
            text_ms: ps_stats.text_ms,
            fill_ms: ps_stats.fill_ms,
            bitmap_ms: ps_stats.bitmap_ms,
            new_fonts: ps_stats.fonts_created,
            width: vp.width,
            height: vp.height,
            scroll_y: vp.scroll_y,
            zoom: vp.zoom,
            scale: vp.scale,
            since_ms: since.map_or(0.0, |at| at.elapsed().as_secs_f64() * 1000.0),
        }
    });
}

fn report_scroll(title: &str, t: qlite::bench::ScrollTimes) {
    let m = debug::metrics();
    let line = qlite::bench::ScrollRun {
        file: title.to_string(),
        end_ms: t.end_ms,
        page_up_ms: t.page_up_ms,
        end_views: t.end_views,
        peak_ws_mb: m.peak_working_set as f64 / 1_048_576.0,
        private_mb: m.private as f64 / 1_048_576.0,
    }
    .csv_row();
    if let Ok(mut f) = super::trust::open_checked(&super::own_path("qlite-bench-scroll.csv"), super::trust::How::Append, super::trust::Whose::Anyone) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn report(title: &str, ttfp_ms: f64) {
    let m = debug::metrics();
    let (peak_ws, private) = (m.peak_working_set, m.private);
    let line = Run {
        file: title.to_string(),
        ttfp_ms,
        peak_ws_mb: peak_ws as f64 / 1_048_576.0,
        private_mb: private as f64 / 1_048_576.0,
    }
    .csv_row();
    if let Ok(mut f) = super::trust::open_checked(&super::own_path("qlite-bench.csv"), super::trust::How::Append, super::trust::Whose::Anyone) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Gives sheets the user's short date, which Excel uses for its built-in date formats.
fn set_date_locale() {
    use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_SSHORTDATE};
    let mut buf = [0u16; 80];
    let n = unsafe { GetLocaleInfoEx(windows::core::PCWSTR::null(), LOCALE_SSHORTDATE, Some(&mut buf)) };
    if n > 1 {
        documents::sheet::set_date_locale(&String::from_utf16_lossy(&buf[..n as usize - 1]));
    }
}
