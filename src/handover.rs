//! The Viewer hand-over protocol: how the Helper and a second Viewer give a file to the
//! open Preview instead of starting another one, and how the Helper learns that a Viewer is
//! ready or gone. Both roles use these names; the Win32 plumbing is in `src/win/instance.rs`.
//!
//! The protocol, end to end:
//! - A Viewer claims [`VIEWER_MUTEX`] as it starts and holds it until it exits, so "the
//!   mutex is held" means a Preview is open or opening in this session.
//! - Once its window ([`VIEWER_WINDOW_CLASS`]) exists, the Viewer sets [`VIEWER_READY_EVENT`].
//!   The Helper waits on that event, never polls, when it has a file for a Viewer that is
//!   still starting.
//! - A file is handed over as a `WM_COPYDATA` tagged [`SHOW_PATH`], carrying the UTF-16 path.
//! - The Helper watches the Viewer's process and reads its exit code: see [`ViewerExit`].

use std::path::{Path, PathBuf};

use crate::documents::ViewMode;
use crate::settings::{Change, WindowRect, TOC_WIDTH_MAX, TOC_WIDTH_MIN, VIEWS};

/// Named objects under `Local\` live in the session's own namespace, so each user on a
/// Shared host gets their own Viewer and never blocks anyone else's.
pub const VIEWER_MUTEX: &str = "Local\\qlite-viewer";

/// Set (auto-reset) by a Viewer once its Preview window exists and can take a hand-over.
/// The Helper creates it; a Viewer started with no Helper running finds none and skips it.
pub const VIEWER_READY_EVENT: &str = "Local\\qlite-viewer-ready";

/// Window class of the Preview window. The Helper finds the Viewer by it, and a second
/// Viewer hands its path to the first through it.
pub const VIEWER_WINDOW_CLASS: &str = "qlite_window";

/// `COPYDATASTRUCT::dwData` tag for "show this path" (the bytes are the UTF-16 path).
pub const SHOW_PATH: usize = 0x716c_7368; // "qlsh"

/// `COPYDATASTRUCT::dwData` tag for "close if you show this path, else show it" (the bytes
/// are the UTF-16 path): `qlite.exe --toggle <path>`, which other file managers bind to a
/// key, so the same key opens and closes the Preview.
pub const TOGGLE_PATH: usize = 0x716c_7467; // "qltg"

/// `COPYDATASTRUCT::dwData` tag for "show this path if you are showing something" (the bytes
/// are the UTF-16 path): `qlite.exe --switch <path>`, sent as an app's selection changes. A
/// closed Preview whose Viewer still lingers stays closed. (`--close` sends WM_CLOSE, as the
/// Helper does.)
pub const SWITCH_PATH: usize = 0x716c_7377; // "qlsw"

/// `COPYDATASTRUCT::dwData` tag for "sit in this host's frame" (the bytes are the UTF-16
/// `--host` spec, see [`crate::host_frame`]), sent just before the path it goes with.
pub const HOST: usize = 0x716c_6873; // "qlhs"

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerStart {
    /// Open a Preview window.
    OwnWindow,
    /// A Preview is already open in this session: give it the file and exit.
    HandOver,
}

/// What a starting Viewer does, given whether another Viewer already holds
/// [`VIEWER_MUTEX`]. A bench run measures its own window regardless.
pub fn viewer_start(another_running: bool, bench: bool) -> ViewerStart {
    if another_running && !bench {
        ViewerStart::HandOver
    } else {
        ViewerStart::OwnWindow
    }
}

/// How a Viewer process ended, from its exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerExit {
    /// Exit code 0: the Preview was closed (Esc, the close box, or the Helper's Close), or
    /// the Viewer handed its file over and left.
    Closed,
    /// An NTSTATUS error code (0xC0000000 and up): an access violation, a stack overflow, or
    /// a Rust panic, which aborts with a fail-fast code. The file it was showing is to blame.
    Crashed,
    /// Any other code, or none could be read: ended from outside (Task Manager, logoff) or
    /// refused its arguments. Nothing to blame on the file.
    Killed,
}

impl ViewerExit {
    pub fn from_code(code: Option<u32>) -> Self {
        match code {
            Some(0) => ViewerExit::Closed,
            Some(c) if c >= 0xC000_0000 => ViewerExit::Crashed,
            _ => ViewerExit::Killed,
        }
    }
}

/// Most memory one Viewer may commit (not a photo decoder it starts). No real preview comes
/// near it; a file made to unpack without end stops here, the Viewer ends as a crash, and
/// the next Space shows a "couldn't be previewed" card. Files mapped for reading (big text
/// and CSV) don't count toward it.
pub const VIEWER_MEMORY_CAP: usize = 1 << 30;

// Pinned Previews.
//
// Pinning detaches the open Preview: its Viewer gives up [`VIEWER_MUTEX`], marks its window
// with [`PINNED_PROP`] and stops taking hand-overs, so the next Space starts a fresh Viewer.
// Pinned windows are found by enumerating [`VIEWER_WINDOW_CLASS`] windows and checking the
// property; the live Preview is the one window of that class without it.

/// Window property set on a pinned Preview's window.
pub const PINNED_PROP: &str = "qlite_pinned";

/// At most this many pinned windows per session: each is a whole Viewer (6-8 MB private,
/// more at peak), and on a Shared host that is per user.
pub const MAX_PINNED: usize = 3;

/// Class of the Helper's message-only window, where Viewers report pin changes.
pub const HELPER_WINDOW_CLASS: &str = "qlite_helper";

/// Class of the Helper's UIPI-protected message-only CLI gate window (never relaxed via
/// `ChangeWindowMessageFilterEx`), so only Medium-integrity (or higher) processes can forward
/// "Open With" / CLI file opens into an AppContainer Viewer managed by the Helper.
pub const CLI_GATE_WINDOW_CLASS: &str = "qlite_cli_gate";

/// Medium-integrity CLI/Open-With stub -> Helper's `CLI_GATE_WINDOW_CLASS`: open this path in
/// an AppContainer Viewer managed by the Helper.
pub const CLI_OPEN_PATH: usize = 0x7176_636f; // "qvco"

/// `COPYDATASTRUCT::dwData` tags. To the Helper's window:
/// - [`PINNED`]: the live Preview was pinned (no payload).
/// - [`UNPINNED`]: a pinned window became the live Preview again (payload: its UTF-16 path).
/// - [`PIN_REFUSED`]: a pin was refused, [`MAX_PINNED`] windows are already pinned.
///
/// To a pinned window, from the Helper:
/// - [`RAISE_IF_SHOWING`]: payload is a UTF-16 path; a pinned window showing that file comes
///   to the front and answers 1.
pub const PINNED: usize = 0x716c_7070; // "qlpp"
pub const UNPINNED: usize = 0x716c_7575; // "qluu"
pub const PIN_REFUSED: usize = 0x716c_7072; // "qlpr"
/// Viewer -> Helper: the live Preview closed itself but its process stays, hidden, for
/// [`LINGER_MS`] so the next Space reuses it (no payload).
pub const RETIRED: usize = 0x716c_7274; // "qlrt"
/// How long a closed live Preview's Viewer waits, hidden and empty, for the next file before
/// it exits. A hand-over into it skips the process start (about 12 ms).
pub const LINGER_MS: u32 = 5000;
pub const RAISE_IF_SHOWING: usize = 0x716c_7266; // "qlrf"
/// Helper -> every Preview: the theme choice changed; the data is its settings name.
pub const THEME: usize = 0x716c_7468; // "qlth"
/// Helper -> every Preview: the preview key changed; the data is its settings name
/// ([`crate::hotkey::Hotkey::name`]).
pub const PREVIEW_KEY_CHANGED: usize = 0x716c_706b; // "qlpk"

/// Helper -> every Preview: a Fill/Fit choice changed (F in another Preview, or the settings
/// window); the data is [`save_message`] of the [`Change::View`]. A Preview keeps the settings
/// it read at start and takes this instead of reading the file again on each hand-over.
pub const VIEW: usize = 0x716c_7677; // "qlvw"

/// Viewer -> Helper: make a [`Change`] in the settings file ([`save_message`]). The Helper
/// writes qlite's own changes: a sandboxed Viewer can't write the file. The settings window
/// writes the user's edits itself; both hold the settings lock while they save.
pub const SAVE_SETTING: usize = 0x716c_7373; // "qlss"

/// Viewer -> Helper: open VirusTotal's page for a file's SHA-256 in the user's browser (the
/// "Look up on VirusTotal" link on a program's card). The data is the 64 hex digits only: the
/// Helper builds the address itself ([`virustotal_url`]), so a Viewer can open that one page
/// and nothing else. A sandboxed Viewer may not be able to start a browser on its own.
pub const LOOK_UP_HASH: usize = 0x716c_7674; // "qlvt"

/// VirusTotal's page for a SHA-256 given as 64 hex digits, or `None` for anything else. Only
/// opens a page in the browser: qlite itself never sends VirusTotal (or anyone) anything.
pub fn virustotal_url(hex: &str) -> Option<String> {
    let hex = hex.trim();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("https://www.virustotal.com/gui/file/{}", hex.to_ascii_lowercase()))
}

/// Viewer -> Helper: "Copy to..." in an archive's listing. The Viewer has unpacked the
/// picked files into a staging folder ([`crate::copy_out`]); the Helper asks the user for a
/// folder and copies them there, which a sandboxed Viewer can't. The data is
/// [`copy_out_request`]. Answered at once (1 if taken); the outcome comes back as
/// [`COPY_DONE`].
pub const COPY_OUT: usize = 0x716c_636f; // "qlco"

/// Helper -> the Viewer that sent [`COPY_OUT`]: how the copy went ([`copy_done`]). The Viewer
/// deletes its staging folder then.
pub const COPY_DONE: usize = 0x716c_6364; // "qlcd"

/// What a [`COPY_OUT`] message asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyOutRequest {
    /// The Viewer's window, to own the folder dialog and hear [`COPY_DONE`].
    pub hwnd: isize,
    /// How many files and folders were picked, for the dialog's title.
    pub items: usize,
    pub staging: PathBuf,
}

/// The data of a [`COPY_OUT`] message: `hwnd|items|staging`.
pub fn copy_out_request(hwnd: isize, items: usize, staging: &Path) -> String {
    format!("{hwnd}|{items}|{}", staging.display())
}

/// The request in a [`COPY_OUT`] message, or `None` if malformed or if the staging folder is
/// not spelled like one ([`crate::copy_out::staging_shape`]). Where it really is gets checked
/// separately ([`crate::copy_out::is_staging`]).
pub fn parse_copy_out(data: &str) -> Option<CopyOutRequest> {
    let mut parts = data.splitn(3, '|');
    let hwnd = parts.next()?.parse().ok().filter(|&h: &isize| h != 0)?;
    let items = parts.next()?.parse().ok()?;
    // Spelling only: nothing is opened until the Helper's worker takes the request.
    let staging = PathBuf::from(parts.next().filter(|p| crate::copy_out::staging_shape(p))?);
    Some(CopyOutRequest { hwnd, items, staging })
}

/// How a "Copy to..." ended.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum CopyOutcome {
    /// Copied: what to tell the user ("Copied 3 files (1.2 MB) to D:\Docs").
    Done(String),
    /// Went wrong: why.
    Failed(String),
    /// The user closed the folder dialog.
    Cancelled,
}

/// The data of a [`COPY_DONE`] message: `staging|done|text`, `staging|failed|text` or
/// `staging|cancelled|`. A path can't hold `|`.
pub fn copy_done(staging: &Path, outcome: &CopyOutcome) -> String {
    let (kind, text) = match outcome {
        CopyOutcome::Done(t) => ("done", t.as_str()),
        CopyOutcome::Failed(t) => ("failed", t.as_str()),
        CopyOutcome::Cancelled => ("cancelled", ""),
    };
    format!("{}|{kind}|{text}", staging.display())
}

pub fn parse_copy_done(data: &str) -> Option<(PathBuf, CopyOutcome)> {
    let mut parts = data.splitn(3, '|');
    let staging = PathBuf::from(parts.next()?);
    let kind = parts.next()?;
    let text = parts.next().unwrap_or("").chars().take(500).collect::<String>();
    let outcome = match kind {
        "done" => CopyOutcome::Done(text),
        "failed" => CopyOutcome::Failed(text),
        "cancelled" => CopyOutcome::Cancelled,
        _ => return None,
    };
    Some((staging, outcome))
}

/// Settings window -> Helper: the settings file was saved; read it again (the preview key,
/// file types, `[apps]` switches, theme and debug mode change at once). No payload: the
/// Helper only ever re-reads its own settings file, so any sender can do no more than that.
pub const RELOAD_SETTINGS: usize = 0x716c_726c; // "qlrl"

/// Class of the Helper's message-only window that starts photo decoders for sandboxed
/// Viewers, which may start no process themselves (`win::decoder_broker`).
pub const DECODER_BROKER_CLASS: &str = "qlite_decoder_broker";

/// Viewer -> the decoder broker: start a photo decoder on these pipe ends. The data is
/// [`decoder_request`]; the answer is the decoder's process handle in the Viewer, or 0.
pub const SPAWN_DECODER: usize = 0x716c_6463; // "qldc"

/// What a [`SPAWN_DECODER`] message asks for: the Viewer's process id, the handle values (in
/// the Viewer) of the pipe ends the decoder reads and writes, and the photo's path, or none
/// for a photo sent on the pipe.
#[derive(Debug, PartialEq, Eq)]
pub struct DecoderRequest {
    pub pid: u32,
    pub stdin: isize,
    pub stdout: isize,
    pub path: Option<PathBuf>,
}

/// The data of a [`SPAWN_DECODER`] message: `pid|stdin|stdout|path`. A Windows path can't
/// hold `|`.
pub fn decoder_request(pid: u32, stdin: isize, stdout: isize, path: Option<&Path>) -> String {
    let path = path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{pid}|{stdin}|{stdout}|{path}")
}

/// The request in a [`SPAWN_DECODER`] message. A sandboxed Viewer sends it, so anything
/// malformed is refused: a path must be absolute and the handles real ones. Who may be named
/// is the broker's check: it copies handles only out of a low-integrity process.
pub fn parse_decoder_request(data: &str) -> Option<DecoderRequest> {
    let mut parts = data.splitn(4, '|');
    let pid = parts.next()?.parse().ok()?;
    let stdin = parts.next()?.parse().ok()?;
    let stdout = parts.next()?.parse().ok()?;
    let path = parts.next()?;
    let path = if path.is_empty() {
        None
    } else {
        // A file to preview: a drive or share path, never a device or `\\?\` path.
        Some(crate::helper::intake::preview_path(path)?)
    };
    // A handle value names an entry in the Viewer's table: positive, a multiple of 4. The
    // negative pseudo-handles (-1 "this process", -2 "this thread") would be read in whichever
    // process the broker opens, so they are refused here as well as by the broker's own checks.
    let real = |h: isize| h > 0 && h % 4 == 0;
    (pid != 0 && real(stdin) && real(stdout)).then_some(DecoderRequest { pid, stdin, stdout, path })
}

/// Viewer -> the decoder broker: fetch a Windows native Shell/UWP icon rendered to `px × px`
/// premultiplied BGRA pixels for a folder (`"__dir__"`) or lowercase extension key.
/// The data is [`shell_icon_request`]; the answer is a `FILE_MAP_READ`-only anonymous section
/// handle duplicated into the Viewer (holding `[w: i32, h: i32, bgrx...]`), or 0 on failure.
pub const SHELL_ICON_REQUEST: usize = 0x7176_7369; // "qvsi"

/// What a [`SHELL_ICON_REQUEST`] message asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellIconRequest {
    pub pid: u32,
    pub px: i32,
    pub key: String,
}

/// Encodes a [`SHELL_ICON_REQUEST`] payload: `pid|px|key`.
pub fn shell_icon_request(pid: u32, px: i32, key: &str) -> String {
    format!("{pid}|{px}|{key}")
}

/// Parses a [`SHELL_ICON_REQUEST`] payload (`pid|px|key`), validating bounds and key safety.
pub fn parse_shell_icon_request(data: &str) -> Option<ShellIconRequest> {
    let mut parts = data.split('|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let px: i32 = parts.next()?.parse().ok().filter(|&p| (16..=128).contains(&p))?;
    let key = parts.next()?;
    if parts.next().is_some() || !crate::documents::file_icons::is_valid_icon_key(key) {
        return None;
    }
    Some(ShellIconRequest { pid, px, key: key.to_string() })
}

/// Viewer -> the decoder broker: atomically save edited UTF-8 bytes of a previewed Markdown
/// or small plain-text/config file back to disk. Bytes travel via an anonymous shared-memory
/// section duplicated out of the Viewer (`section`), verified against caller PID, preview
/// HWND, AppContainer anchor handle, extension allowlist, and original file `(mtime, len)`.
/// Returns [`SAVE_DOC_OK`], [`SAVE_DOC_CONFLICT`], or [`SAVE_DOC_FAILED`].
pub const SAVE_DOC_REQUEST: usize = 0x7176_7364; // "qvsd"
pub const SAVE_DOC_FAILED: usize = 0;
pub const SAVE_DOC_OK: usize = 1;
pub const SAVE_DOC_CONFLICT: usize = 2;
/// Maximum byte size accepted by [`SAVE_DOC_REQUEST`] (4 MiB).
pub const MAX_SAVE_DOC_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveDocRequest {
    pub pid: u32,
    pub hwnd: isize,
    pub anchor: isize,
    pub expected_mtime_ns: u128,
    pub expected_len: u64,
    pub force: bool,
    pub section: isize,
    pub byte_len: usize,
    pub path: PathBuf,
}

/// Encodes [`SAVE_DOC_REQUEST`]: `pid|hwnd|anchor|mtime_ns|expected_len|force|section|byte_len|path`.
#[allow(clippy::too_many_arguments)]
pub fn save_doc_request(
    pid: u32,
    hwnd: isize,
    anchor: isize,
    expected_mtime_ns: u128,
    expected_len: u64,
    force: bool,
    section: isize,
    byte_len: usize,
    path: &Path,
) -> String {
    let f = if force { 1 } else { 0 };
    format!(
        "{pid}|{hwnd}|{anchor}|{expected_mtime_ns}|{expected_len}|{f}|{section}|{byte_len}|{}",
        path.to_string_lossy()
    )
}

/// Parses and strictly validates [`SAVE_DOC_REQUEST`].
pub fn parse_save_doc_request(data: &str) -> Option<SaveDocRequest> {
    let mut parts = data.splitn(9, '|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let hwnd: isize = parts.next()?.parse().ok().filter(|&h| h != 0)?;
    let anchor: isize = parts.next()?.parse().ok()?;
    let expected_mtime_ns: u128 = parts.next()?.parse().ok()?;
    let expected_len: u64 = parts.next()?.parse().ok()?;
    let force = match parts.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let section: isize = parts.next()?.parse().ok()?;
    let byte_len: usize = parts.next()?.parse().ok().filter(|&n| n <= MAX_SAVE_DOC_BYTES)?;
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    let anchor_ok = anchor == 0 || (anchor > 0 && anchor % 4 == 0);
    let section_ok = section > 0 && section % 4 == 0;
    (anchor_ok && section_ok).then_some(SaveDocRequest {
        pid,
        hwnd,
        anchor,
        expected_mtime_ns,
        expected_len,
        force,
        section,
        byte_len,
        path,
    })
}

/// Returns `true` if `path` contains an NTFS Alternate Data Stream (`:` outside a leading
/// drive prefix like `C:\`) or an embedded NUL character.
fn has_path_ads(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return true;
    }
    let bytes = raw.as_bytes();
    let rest = if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        &raw[2..]
    } else {
        raw.as_ref()
    };
    rest.contains(':') || path.file_name().is_some_and(|n| n.to_string_lossy().contains(':'))
}

/// Strict extension allowlist for inline document editing & atomic save back to disk.
/// Rejects ADS, parent-directory traversal (`..`), trailing `.` or space on the filename,
/// dotfiles without a safe extension (e.g. `.env`, `.bashrc`, `.ssh`, `.gitignore`), and all
/// runnable scripts/binaries/web-active files.
pub fn is_allowed_edit_ext(path: &Path) -> bool {
    if has_path_ads(path) || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.is_empty() || name.ends_with('.') || name.ends_with(' ') || name.contains(':') {
        return false;
    }
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "md" | "markdown"
                | "mdown"
                | "mkd"
                | "mkdn"
                | "txt"
                | "log"
                | "rst"
                | "json"
                | "jsonl"
                | "jsonc"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "config"
                | "properties"
                | "csv"
                | "tsv"
                | "xml"
                | "css"
                | "scss"
                | "less"
                | "sql"
                | "diff"
                | "patch"
                | "srt"
                | "nfo"
        )
    })
}

/// Strict extension allowlist for offline Windows OCR (WIC raster formats only).
/// Rejects ADS, parent-directory traversal (`..`), and trailing `.` or space.
pub fn is_allowed_ocr_ext(path: &Path) -> bool {
    if has_path_ads(path) || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.is_empty() || name.ends_with('.') || name.ends_with(' ') || name.contains(':') {
        return false;
    }
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "jpe"
                | "jfif"
                | "webp"
                | "bmp"
                | "dib"
                | "gif"
                | "tif"
                | "tiff"
                | "heic"
                | "avif"
                | "ico"
        )
    })
}

/// Viewer -> the decoder broker: run offline Windows 11 native OCR (`Windows.Media.Ocr`) on
/// the previewed image file off the hook thread; result comes back via [`OCR_IMAGE_READY`].
pub const OCR_IMAGE_REQUEST: usize = 0x7176_6f63; // "qvoc"
/// Helper -> Viewer: result of [`OCR_IMAGE_REQUEST`] (`ok|path|text`).
pub const OCR_IMAGE_READY: usize = 0x7176_6f72; // "qvor"

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrImageRequest {
    pub pid: u32,
    pub hwnd: isize,
    pub anchor: isize,
    pub rotate_steps: u8,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrImageReady {
    pub ok: bool,
    pub path: PathBuf,
    pub text: String,
}

/// Encodes [`OCR_IMAGE_REQUEST`]: `pid|hwnd|anchor|rot|path` (`rot` masked to `0..=3`).
pub fn ocr_image_request(
    pid: u32,
    hwnd: isize,
    anchor: isize,
    rotate_steps: u8,
    path: &Path,
) -> String {
    let rot = rotate_steps & 3;
    format!("{pid}|{hwnd}|{anchor}|{rot}|{}", path.to_string_lossy())
}

/// Parses and validates [`OCR_IMAGE_REQUEST`] (`pid|hwnd|anchor|rot|path`, `rot` in `0..=3`).
pub fn parse_ocr_image_request(data: &str) -> Option<OcrImageRequest> {
    let mut parts = data.splitn(5, '|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let hwnd: isize = parts.next()?.parse().ok().filter(|&h| h != 0)?;
    let anchor: isize = parts.next()?.parse().ok()?;
    let rotate_steps: u8 = parts.next()?.parse().ok().filter(|&r| r <= 3)?;
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    let anchor_ok = anchor == 0 || (anchor > 0 && anchor % 4 == 0);
    anchor_ok.then_some(OcrImageRequest { pid, hwnd, anchor, rotate_steps, path })
}

/// Encodes [`OCR_IMAGE_READY`]: `1|path|text` or `0|path|error_msg`.
/// Windows paths never contain `|`, so `text` preserves arbitrary lines, Unicode, and `|`.
pub fn ocr_image_ready(ok: bool, path: &Path, text: &str) -> String {
    let flag = if ok { 1 } else { 0 };
    let bounded: String = text.chars().filter(|&c| c != '\0').take(65_536).collect();
    format!("{flag}|{}|{bounded}", path.to_string_lossy())
}

/// Parses [`OCR_IMAGE_READY`].
pub fn parse_ocr_image_ready(data: &str) -> Option<OcrImageReady> {
    let mut parts = data.splitn(3, '|');
    let ok = match parts.next()? {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    let text = parts.next()?.chars().filter(|&c| c != '\0').take(65_536).collect();
    Some(OcrImageReady { ok, path, text })
}

/// Anyone -> a Viewer in an AppContainer: a path message ([`SHOW_PATH`], [`TOGGLE_PATH`],
/// [`SWITCH_PATH`], said by [`How`]) with the file, already open. Such a Viewer can't open the
/// user's files by name, so whoever hands it a file opens it and copies the handle in, and
/// both travel in this one message. The Viewer makes its own copy of the handle and never
/// closes the one named: the sender closes that once the message is answered, so a message
/// naming one of the Viewer's own handles can't make it close one. The data is
/// [`given_path_message`]; the answer is the path message's, or [`FILE_REFUSED`]. Proof of
/// nothing: the sender could already read the file, and the Viewer only reads through it.
pub const GIVEN_PATH: usize = 0x716c_6770; // "qlgp"

/// The answer to [`GIVEN_PATH`] when the Viewer refused the handle (not a file on a disk, or
/// not the file named), as opposed to 0, which says no to the path itself (pinned, or going
/// away).
pub const FILE_REFUSED: usize = 2;

/// The answer to [`SHOW_PATH`], [`TOGGLE_PATH`], [`SWITCH_PATH`], or [`GIVEN_PATH`] when the
/// Viewer holds unsaved inline edits, opened its confirmation modal, and kept the current
/// file open. Distinct from `0` (refused), `1` (switched), and [`FILE_REFUSED`] (`2`).
pub const HANDOVER_PROMPTED: usize = 3;

/// Which path message a [`GIVEN_PATH`] carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Show,
    Toggle,
    Switch,
}

impl How {
    /// The plain path message's tag, for a Viewer that opens files itself.
    pub fn tag(self) -> usize {
        match self {
            How::Show => SHOW_PATH,
            How::Toggle => TOGGLE_PATH,
            How::Switch => SWITCH_PATH,
        }
    }

    fn letter(self) -> char {
        match self {
            How::Show => 's',
            How::Toggle => 't',
            How::Switch => 'w',
        }
    }
}

/// The data of a [`GIVEN_PATH`] message: `how|handle|path`, the handle's value in the Viewer.
pub fn given_path_message(how: How, handle: isize, path: &Path) -> String {
    format!("{}|{handle}|{}", how.letter(), path.to_string_lossy())
}

/// The path message, handle and path in a [`GIVEN_PATH`] message, or None: the handle must look
/// like a real one (positive, a multiple of 4) and the path like a file to preview.
pub fn parse_given_path(data: &str) -> Option<(How, isize, PathBuf)> {
    let mut parts = data.splitn(3, '|');
    let how = match parts.next()? {
        "s" => How::Show,
        "t" => How::Toggle,
        "w" => How::Switch,
        _ => return None,
    };
    let handle: isize = parts.next()?.parse().ok()?;
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    (handle > 0 && handle % 4 == 0).then_some((how, handle, path))
}

/// A Viewer in an AppContainer -> the broker (the decoder broker's window): open a file for
/// me. Such a Viewer can't open the user's files by name, so the Helper opens what it may and
/// copies the handle in. The data is [`file_request`]; the answer is the handle's value in
/// the Viewer, or 0 (refused, or not there). For [`FileKind::AllowServers`] the answer is 1
/// if the user said yes before, 0 for no, or [`ASKING`]: the user is being asked, and the
/// answer follows in a [`SERVERS_ANSWERED`] message.
pub const FILE_REQUEST: usize = 0x716c_6672; // "qlfr"

/// The answer to a [`FileKind::AllowServers`] request while the Helper asks the user. The
/// Viewer doesn't wait for the user: it would stop answering, and the Helper would end it.
pub const ASKING: usize = 2;

/// The Helper -> a Viewer in an AppContainer: the user answered the question of an
/// [`FileKind::AllowServers`] request (see [`servers_answer`]). Only a nudge to ask again:
/// a yes is recorded in the Helper, so a forged one loads nothing.
pub const SERVERS_ANSWERED: usize = 0x716c_7361; // "qlsa"

/// The text of a [`FileKind::AllowServers`] request: the Viewer's number for this question
/// and the computers, `ask:\\a;\\b`.
pub fn allow_servers_text(ask: u32, servers: &[String]) -> String {
    format!("{ask}:{}", servers.join(";"))
}

/// The question's number and the computers in [`allow_servers_text`], or None. Each must look
/// like `\\name`.
pub fn parse_allow_servers(text: &str) -> Option<(u32, Vec<String>)> {
    let (ask, servers) = text.split_once(':')?;
    let ask: u32 = ask.parse().ok()?;
    let server = |s: &str| {
        s.strip_prefix(r"\\").is_some_and(|h| !h.is_empty() && h.len() <= 255 && h.chars().all(|c| c.is_alphanumeric() || "-._@".contains(c)))
    };
    (!servers.is_empty() && servers.split(';').all(server)).then(|| (ask, servers.split(';').map(str::to_string).collect()))
}

/// The data of a [`SERVERS_ANSWERED`] message: `ask|y` or `ask|n`.
pub fn servers_answer(ask: u32, yes: bool) -> String {
    format!("{ask}|{}", if yes { 'y' } else { 'n' })
}

/// The question's number and the answer in a [`SERVERS_ANSWERED`] message, or None.
pub fn parse_servers_answer(data: &str) -> Option<(u32, bool)> {
    match data.split_once('|')? {
        (ask, "y") => Some((ask.parse().ok()?, true)),
        (ask, "n") => Some((ask.parse().ok()?, false)),
        _ => None,
    }
}

/// What a [`FILE_REQUEST`] asks for. Each is judged against the *anchor*: a file the Viewer
/// was given, named by its handle there (the Helper reads where it really is from the handle,
/// so the Viewer can't lie about it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// A file beside the anchor: the anchor itself again (a pinned window's file, saved),
    /// its Mark of the Web, or a checksum file for it (by name). Or a file the Helper gave.
    File,
    /// The folder the anchor is in (to watch it), or the anchor itself if it is a folder.
    Folder,
    /// Like [`FileKind::Folder`], opened with `FILE_FLAG_OVERLAPPED` so a pinned Viewer can
    /// watch the directory with cancellable overlapped `ReadDirectoryChangesW`.
    WatchFolder,
    /// Whichever of [`FileKind::File`] and [`FileKind::Folder`] the path is, in one question
    /// (for its metadata, or whether it is there at all).
    Any,
    /// A picture the anchor (Markdown, SVG, a notebook) links to, judged by the link rules.
    Picture,
    /// Ask the user whether the anchor may load pictures from these computers.
    AllowServers,
}

impl FileKind {
    fn letter(self) -> char {
        match self {
            FileKind::File => 'f',
            FileKind::Folder => 'd',
            FileKind::WatchFolder => 'w',
            FileKind::Any => 'e',
            FileKind::Picture => 'p',
            FileKind::AllowServers => 'a',
        }
    }
}

/// What a [`FILE_REQUEST`] message asks for: the Viewer's process id, what kind, the anchor's
/// handle value in the Viewer (0 for none), and the path, or for
/// [`FileKind::AllowServers`] the question's number and the computers ([`allow_servers_text`]).
#[derive(Debug, PartialEq, Eq)]
pub struct FileRequest {
    pub pid: u32,
    pub kind: FileKind,
    pub anchor: isize,
    pub text: String,
}

/// The data of a [`FILE_REQUEST`] message: `pid|kind|anchor|text`.
pub fn file_request(pid: u32, kind: FileKind, anchor: isize, text: &str) -> String {
    format!("{pid}|{}|{anchor}|{text}", kind.letter())
}

/// The request in a [`FILE_REQUEST`] message, or None. Shape only: a path must look like a file
/// to preview (a drive or share path, nothing that reads as a device), servers like `\\name`.
/// Whether the Viewer may have it is the broker's check.
pub fn parse_file_request(data: &str) -> Option<FileRequest> {
    let mut parts = data.splitn(4, '|');
    let pid: u32 = parts.next()?.parse().ok()?;
    let kind = match parts.next()? {
        "f" => FileKind::File,
        "d" => FileKind::Folder,
        "w" => FileKind::WatchFolder,
        "e" => FileKind::Any,
        "p" => FileKind::Picture,
        "a" => FileKind::AllowServers,
        _ => return None,
    };
    let anchor: isize = parts.next()?.parse().ok()?;
    let text = parts.next()?;
    let shaped = match kind {
        FileKind::AllowServers => parse_allow_servers(text).is_some(),
        _ => crate::helper::intake::preview_path(text).is_some(),
    };
    (pid != 0 && anchor >= 0 && anchor % 4 == 0 && shaped).then(|| FileRequest { pid, kind, anchor, text: text.to_string() })
}

/// A Viewer in an AppContainer -> the Helper: put this text on the clipboard (the Viewer's
/// Copy text; such a Viewer may not write the clipboard itself). At most
/// [`crate::documents::select::COPY_CAP`] bytes, as a copy is capped anyway. A sandboxed Viewer
/// could write the clipboard before, so this lets it do nothing new.
pub const COPY_TEXT: usize = 0x716c_6374; // "qlct"

/// A Viewer in an AppContainer -> the Helper: put raw CF_DIB image bytes on the clipboard.
/// Payload is a packed `BITMAPINFOHEADER` + bottom-up 32bpp/24bpp pixel data (capped at 16 MiB).
pub const COPY_IMAGE: usize = 0x7176_6369; // "qvci"

/// Viewer -> Helper: open this file with its default Windows application.
/// Payload is [`viewer_path_request`]: `pid|hwnd|anchor_hex|path`.
/// Needed because an AppContainer Viewer cannot call `ShellExecuteW` directly; the Helper
/// verifies caller identity, anchor authorization, extension safety, and UNC trust.
pub const OPEN_EXTERNAL: usize = 0x7176_6f65; // "qvoe"

/// Viewer -> Helper: open Explorer and select this file.
/// Payload is [`viewer_path_request`]: `pid|hwnd|anchor_hex|path`.
pub const REVEAL_EXPLORER: usize = 0x7176_7276; // "qvrv"

/// What an [`OPEN_EXTERNAL`] or [`REVEAL_EXPLORER`] message asks for: the Viewer's process
/// id, its window handle, the anchor handle value in that Viewer (`0` when unsandboxed),
/// and the target path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerPathRequest {
    pub pid: u32,
    pub hwnd: isize,
    pub anchor: isize,
    pub path: PathBuf,
}

/// Encodes an [`OPEN_EXTERNAL`] / [`REVEAL_EXPLORER`] payload: `pid|hwnd|anchor_hex|path`.
pub fn viewer_path_request(pid: u32, hwnd: isize, anchor: isize, path: &Path) -> String {
    format!("{pid}|{hwnd}|{anchor:x}|{}", path.to_string_lossy())
}

/// Parses an [`OPEN_EXTERNAL`] / [`REVEAL_EXPLORER`] payload (`pid|hwnd|anchor_hex|path`),
/// rejecting malformed values, pseudo/unaligned handles, and non-preview paths.
pub fn parse_viewer_path_request(data: &str) -> Option<ViewerPathRequest> {
    let mut parts = data.splitn(4, '|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let hwnd: isize = parts.next()?.parse().ok().filter(|&h| h != 0)?;
    let anchor_str = parts.next()?;
    let anchor_hex = anchor_str
        .strip_prefix("0x")
        .or_else(|| anchor_str.strip_prefix("0X"))
        .unwrap_or(anchor_str);
    if anchor_hex.is_empty() || !anchor_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let anchor = isize::from_str_radix(anchor_hex, 16).ok()?;
    if anchor < 0 || anchor % 4 != 0 {
        return None;
    }
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    Some(ViewerPathRequest { pid, hwnd, anchor, path })
}

/// Viewer -> Helper: launch the QView settings window (optional UTF-16 tab name payload, e.g. `"extensions"`).
pub const OPEN_SETTINGS: usize = 0x7176_6f73; // "qvos"

/// Helper -> existing Settings window: switch the open settings window to a named tab.
pub const SWITCH_SETTINGS_TAB: usize = 0x7176_7374; // "qvst"

/// Viewer -> Helper: navigate to previous (`dir = -1`) or next (`dir = 1`) sibling file in the
/// same folder as the Viewer's currently shown file. Payload is [`sibling_request`]:
/// `pid|hwnd|anchor_hex|dir|path`.
pub const NAVIGATE_SIBLING: usize = 0x7176_6e73; // "qvns"

/// Helper -> Viewer: notify the Viewer that the current directory has no other sibling file to switch to.
pub const SIBLING_EMPTY: usize = 0x7176_7365; // "qvse"

/// Helper -> live Viewer: toggle media play/pause when `media_space_pause = true` and Explorer holds focus.
pub const TOGGLE_MEDIA_PAUSE: usize = 0x7176_6d70; // "qvmp"

/// What a [`NAVIGATE_SIBLING`] message asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiblingRequest {
    pub pid: u32,
    pub hwnd: isize,
    pub anchor: isize,
    /// `-1` for previous sibling, `+1` for next sibling.
    pub dir: i8,
    pub path: PathBuf,
}

/// Encodes a [`NAVIGATE_SIBLING`] payload: `pid|hwnd|anchor_hex|dir|path`.
pub fn sibling_request(pid: u32, hwnd: isize, anchor: isize, dir: i8, path: &Path) -> String {
    let d = if dir < 0 { -1 } else { 1 };
    format!("{pid}|{hwnd}|{anchor:x}|{d}|{}", path.to_string_lossy())
}

/// Parses a [`NAVIGATE_SIBLING`] payload, rejecting malformed values, bad handles, or non-preview paths.
pub fn parse_sibling_request(data: &str) -> Option<SiblingRequest> {
    let mut parts = data.splitn(5, '|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let hwnd: isize = parts.next()?.parse().ok().filter(|&h| h != 0)?;
    let anchor_str = parts.next()?;
    let anchor_hex = anchor_str
        .strip_prefix("0x")
        .or_else(|| anchor_str.strip_prefix("0X"))
        .unwrap_or(anchor_str);
    if anchor_hex.is_empty() || !anchor_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let anchor = isize::from_str_radix(anchor_hex, 16).ok()?;
    if anchor < 0 || anchor % 4 != 0 {
        return None;
    }
    let dir: i8 = match parts.next()? {
        "-1" => -1,
        "1" | "+1" => 1,
        _ => return None,
    };
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    Some(SiblingRequest { pid, hwnd, anchor, dir, path })
}

/// Helper -> every Preview: UI settings changed; payload is the UTF-16 text of `settings.toml`
/// so AppContainer Viewers can re-parse and repaint live without disk access.
pub const UI_SETTINGS_CHANGED: usize = 0x7176_7569; // "qvui"

/// Viewer -> Helper: request background clean Word COM -> PDF conversion for an Office document.
/// Payload is [`word_pdf_request`]: `pid|hwnd|anchor|path`.
pub const WORD_PDF_REQUEST: usize = 0x7176_7772; // "qvwr"

/// Helper -> Viewer: result of a [`WORD_PDF_REQUEST`] conversion.
/// Payload is [`word_pdf_ready`]: `handle|status|path` (`handle = 0` on error, `status = "ok"` on success).
pub const WORD_PDF_READY: usize = 0x7176_7779; // "qvwy"

/// Viewer -> Helper: ask for the friendly display name of the default Windows app for an extension.
/// Payload is [`query_default_app`]: `hwnd|ext`.
pub const QUERY_DEFAULT_APP: usize = 0x7176_616e; // "qvan"

/// Helper -> Viewer: reply to [`QUERY_DEFAULT_APP`].
/// Payload is [`default_app_reply`]: `ext|app_name`.
pub const DEFAULT_APP_REPLY: usize = 0x7176_6172; // "qvar"

/// Viewer -> Helper: install the `.qview-ext` / `.qview-theme` file currently previewed by the Viewer.
/// Payload is [`install_ext_request`]: `pid|hwnd|anchor_hex|sha256|path`.
pub const INSTALL_EXTENSION: usize = 0x7176_6965; // "qvie"

/// What an [`INSTALL_EXTENSION`] message asks the Helper to install (with pinned SHA-256).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallExtRequest {
    pub pid: u32,
    pub hwnd: isize,
    pub anchor: isize,
    /// 64 lowercase ASCII hex digits of the package bytes inspected by the Viewer.
    pub sha256: String,
    pub path: PathBuf,
}

/// Encodes an [`INSTALL_EXTENSION`] payload: `pid|hwnd|anchor_hex|sha256|path`.
pub fn install_ext_request(pid: u32, hwnd: isize, anchor: isize, sha256: &str, path: &Path) -> String {
    format!("{pid}|{hwnd}|{anchor:x}|{}|{}", sha256.trim().to_ascii_lowercase(), path.to_string_lossy())
}

/// Parses an [`INSTALL_EXTENSION`] payload, validating handles, 64-hex SHA-256, and preview path.
pub fn parse_install_ext_request(data: &str) -> Option<InstallExtRequest> {
    let mut parts = data.splitn(5, '|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let hwnd: isize = parts.next()?.parse().ok().filter(|&h| h != 0)?;
    let anchor_str = parts.next()?;
    let anchor_hex = anchor_str
        .strip_prefix("0x")
        .or_else(|| anchor_str.strip_prefix("0X"))
        .unwrap_or(anchor_str);
    if anchor_hex.is_empty() || !anchor_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let anchor = isize::from_str_radix(anchor_hex, 16).ok()?;
    if anchor < 0 || anchor % 4 != 0 {
        return None;
    }
    let sha = parts.next()?.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    Some(InstallExtRequest { pid, hwnd, anchor, sha256: sha, path })
}

/// Helper -> Viewer: result of [`INSTALL_EXTENSION`].
/// Payload is [`install_extension_done`]: `ok|message` or `err|message`.
pub const INSTALL_EXTENSION_DONE: usize = 0x7176_6964; // "qvid"

/// Viewer -> DecoderBroker: run a trusted installed format-converter plugin on the previewed file.
/// Payload is [`plugin_convert_request`]: `pid|hwnd|anchor|plugin_id|path`.
pub const PLUGIN_CONVERT_REQUEST: usize = 0x7176_7072; // "qvpr"

/// DecoderBroker -> Viewer: result of [`PLUGIN_CONVERT_REQUEST`].
/// Payload is [`plugin_convert_ready`]: `handle|output_kind|status|path`.
pub const PLUGIN_CONVERT_READY: usize = 0x7176_7079; // "qvpy"

/// What a [`PLUGIN_CONVERT_REQUEST`] asks the DecoderBroker to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConvertRequest {
    pub pid: u32,
    pub hwnd: isize,
    pub anchor: isize,
    pub plugin_id: String,
    pub path: PathBuf,
}

/// Encodes a [`PLUGIN_CONVERT_REQUEST`] payload: `pid|hwnd|anchor|plugin_id|path`.
pub fn plugin_convert_request(pid: u32, hwnd: isize, anchor: isize, plugin_id: &str, path: &Path) -> String {
    format!("{pid}|{hwnd}|{anchor}|{plugin_id}|{}", path.to_string_lossy())
}

/// Parses a [`PLUGIN_CONVERT_REQUEST`] payload, validating handles, extension id, and preview path.
pub fn parse_plugin_convert_request(data: &str) -> Option<PluginConvertRequest> {
    let mut parts = data.splitn(5, '|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let hwnd: isize = parts.next()?.parse().ok().filter(|&h| h != 0)?;
    let anchor: isize = parts.next()?.parse().ok().filter(|&a| a >= 0 && a % 4 == 0)?;
    let plugin_id = parts.next()?.trim();
    if !crate::extensions::is_valid_ext_id(plugin_id) {
        return None;
    }
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    Some(PluginConvertRequest { pid, hwnd, anchor, plugin_id: plugin_id.to_string(), path })
}

/// What a [`PLUGIN_CONVERT_READY`] message delivers from the DecoderBroker back to the Viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConvertReady {
    /// Duplicated read-only converted output handle in the Viewer process, or `0` on failure.
    pub handle: isize,
    /// Native output kind (`"markdown"`, `"html"`, `"text"`, `"image"`, `"pdf"`), empty on failure.
    pub output_kind: String,
    /// `"ok"` when `handle != 0`, otherwise an error description.
    pub status: String,
    /// Original source file path to prevent stale swaps after switching files.
    pub path: PathBuf,
}

/// Encodes a [`PLUGIN_CONVERT_READY`] payload: `handle|output_kind|status|path`.
pub fn plugin_convert_ready(handle: isize, output_kind: &str, status: &str, path: &Path) -> String {
    let clean_status: String = status
        .chars()
        .map(|c| if c == '|' || c == '\r' || c == '\n' { ' ' } else { c })
        .take(500)
        .collect();
    let clean_kind = output_kind.trim().to_ascii_lowercase();
    format!("{handle}|{clean_kind}|{}|{}", clean_status.trim(), path.to_string_lossy())
}

/// Parses a [`PLUGIN_CONVERT_READY`] payload.
pub fn parse_plugin_convert_ready(data: &str) -> Option<PluginConvertReady> {
    let mut parts = data.splitn(4, '|');
    let handle: isize = parts.next()?.parse().ok()?;
    let output_kind = parts.next()?.trim().to_ascii_lowercase();
    let status = parts.next()?.trim();
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    if handle == 0 {
        if status.is_empty() {
            return None;
        }
    } else if handle < 0
        || handle % 4 != 0
        || status != "ok"
        || crate::extensions::PluginOutputKind::from_str(&output_kind).is_none()
    {
        return None;
    }
    Some(PluginConvertReady { handle, output_kind, status: status.chars().take(500).collect(), path })
}

/// Encodes an [`INSTALL_EXTENSION_DONE`] payload: `ok|msg` or `err|msg`.
pub fn install_extension_done(ok: bool, msg: &str) -> String {
    let clean: String = msg
        .chars()
        .map(|c| if c == '|' || c == '\r' || c == '\n' { ' ' } else { c })
        .take(300)
        .collect();
    format!("{}|{}", if ok { "ok" } else { "err" }, clean.trim())
}

/// Parses an [`INSTALL_EXTENSION_DONE`] payload.
pub fn parse_install_extension_done(data: &str) -> Option<(bool, String)> {
    let (tag, msg) = data.split_once('|')?;
    let ok = match tag {
        "ok" => true,
        "err" => false,
        _ => return None,
    };
    Some((ok, msg.trim().chars().take(300).collect()))
}

/// What a [`WORD_PDF_REQUEST`] message asks for: the Viewer's process id, its window handle
/// (to receive [`WORD_PDF_READY`]), the anchor handle value in the Viewer (`0` when unsandboxed),
/// and the document path to convert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordPdfRequest {
    pub pid: u32,
    pub hwnd: isize,
    pub anchor: isize,
    pub path: PathBuf,
}

/// Encodes a [`WORD_PDF_REQUEST`] payload: `pid|hwnd|anchor|path`. A Windows path can't hold `|`.
pub fn word_pdf_request(pid: u32, hwnd: isize, anchor: isize, path: &Path) -> String {
    format!("{pid}|{hwnd}|{anchor}|{}", path.to_string_lossy())
}

/// Parses a [`WORD_PDF_REQUEST`] payload, rejecting malformed values, bad handles, or non-preview paths.
pub fn parse_word_pdf_request(data: &str) -> Option<WordPdfRequest> {
    let mut parts = data.splitn(4, '|');
    let pid: u32 = parts.next()?.parse().ok().filter(|&p| p != 0)?;
    let hwnd: isize = parts.next()?.parse().ok().filter(|&h| h != 0)?;
    let anchor: isize = parts.next()?.parse().ok().filter(|&a| a >= 0 && a % 4 == 0)?;
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    Some(WordPdfRequest { pid, hwnd, anchor, path })
}

/// What a [`WORD_PDF_READY`] message delivers from the Helper back to the Viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordPdfReady {
    /// Duplicated read-only PDF file handle in the Viewer process, or `0` on failure.
    pub handle: isize,
    /// `"ok"` when `handle != 0`, otherwise an error description.
    pub status: String,
    /// Original source document path (prevents applying a stale conversion after switching files).
    pub path: PathBuf,
}

/// Encodes a [`WORD_PDF_READY`] payload: `handle|status|path`.
pub fn word_pdf_ready(handle: isize, status: &str, path: &Path) -> String {
    let clean_status: String = status
        .chars()
        .map(|c| if c == '|' || c == '\r' || c == '\n' { ' ' } else { c })
        .take(500)
        .collect();
    format!("{handle}|{}|{}", clean_status.trim(), path.to_string_lossy())
}

/// Parses a [`WORD_PDF_READY`] payload.
/// On success (`handle != 0`), requires a real handle value (positive multiple of 4) and `status == "ok"`.
/// On failure (`handle == 0`), requires a non-empty error description.
pub fn parse_word_pdf_ready(data: &str) -> Option<WordPdfReady> {
    let mut parts = data.splitn(3, '|');
    let handle: isize = parts.next()?.parse().ok()?;
    let status = parts.next()?.trim();
    let path = crate::helper::intake::preview_path(parts.next()?)?;
    if handle == 0 {
        if status.is_empty() {
            return None;
        }
    } else if handle < 0 || handle % 4 != 0 || status != "ok" {
        return None;
    }
    let status = status.chars().take(500).collect();
    Some(WordPdfReady { handle, status, path })
}

fn valid_ext(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 32 && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Encodes a [`QUERY_DEFAULT_APP`] payload: `hwnd|ext`.
pub fn query_default_app(hwnd: isize, ext: &str) -> String {
    let clean = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    format!("{hwnd}|{clean}")
}

/// Parses a [`QUERY_DEFAULT_APP`] payload (`hwnd|ext`).
pub fn parse_query_default_app(data: &str) -> Option<(isize, String)> {
    let (hwnd, ext) = data.split_once('|')?;
    let hwnd: isize = hwnd.parse().ok().filter(|&h| h != 0)?;
    let ext = ext.trim().trim_start_matches('.');
    valid_ext(ext).then(|| (hwnd, ext.to_ascii_lowercase()))
}

/// Encodes a [`DEFAULT_APP_REPLY`] payload: `ext|app_name`.
pub fn default_app_reply(ext: &str, app_name: &str) -> String {
    let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let clean_name: String = app_name
        .chars()
        .map(|c| if c == '|' || c == '\r' || c == '\n' { ' ' } else { c })
        .take(128)
        .collect();
    format!("{clean_ext}|{}", clean_name.trim())
}

/// Parses a [`DEFAULT_APP_REPLY`] payload (`ext|app_name`).
pub fn parse_default_app_reply(data: &str) -> Option<(String, String)> {
    let (ext, name) = data.split_once('|')?;
    let ext = ext.trim().trim_start_matches('.');
    if !valid_ext(ext) || name.contains('\0') {
        return None;
    }
    Some((ext.to_ascii_lowercase(), name.trim().chars().take(128).collect()))
}

/// The data of a [`SAVE_SETTING`] message, or `None` for a change a Viewer never asks for
/// (the theme is the tray's).
pub fn save_message(change: &Change) -> Option<String> {
    match *change {
        Change::Window(r) => Some(format!("window:{},{},{},{}", r.x, r.y, r.width, r.height)),
        Change::View(key, mode) => Some(format!("view:{key}={}", mode.name())),
        Change::Volume(v) => Some(format!("volume:{v}")),
        Change::TocWidth(w) => Some(format!("toc_width:{}", w.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX))),
        Change::TocVisible(v) => Some(format!("toc_visible:{v}")),
        Change::Scheme(s) => Some(format!("scheme:{}", s.name())),
        Change::Theme(_) => None,
    }
}

/// The change a [`SAVE_SETTING`] message asks for. The sender is a process that reads files
/// nobody vouches for, so anything outside the whitelisted shapes is refused.
pub fn parse_save(data: &str) -> Option<Change> {
    match data.split_once(':')? {
        ("window", rect) => parse_window(rect).map(Change::Window),
        ("view", view) => parse_view(view).map(|(key, mode)| Change::View(key, mode)),
        ("volume", v) => crate::settings::parse_volume(v).map(Change::Volume),
        ("toc_width", w) => parse_toc_width_strict(w).map(Change::TocWidth),
        ("toc_visible", "true") => Some(Change::TocVisible(true)),
        ("toc_visible", "false") => Some(Change::TocVisible(false)),
        ("scheme", name) => crate::settings::ColorScheme::from_name(name).map(Change::Scheme),
        _ => None,
    }
}

fn parse_toc_width_strict(v: &str) -> Option<i32> {
    (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .then(|| v.parse::<i32>().ok())
        .flatten()
        .filter(|&n| (TOC_WIDTH_MIN..=TOC_WIDTH_MAX).contains(&n))
}

/// Farthest from the origin, and largest, a saved placement may be: far beyond any desktop.
const MAX_PLACE: i32 = 1_000_000;

fn parse_window(data: &str) -> Option<WindowRect> {
    let mut n = data.split(',').map(|v| v.parse::<i32>().ok());
    let (x, y, width, height) = (n.next()??, n.next()??, n.next()??, n.next()??);
    let ok = n.next().is_none()
        && (-MAX_PLACE..=MAX_PLACE).contains(&x)
        && (-MAX_PLACE..=MAX_PLACE).contains(&y)
        && (1..=MAX_PLACE).contains(&width)
        && (1..=MAX_PLACE).contains(&height);
    ok.then_some(WindowRect { x, y, width, height })
}

fn parse_view(data: &str) -> Option<(&'static str, ViewMode)> {
    let (key, mode) = data.split_once('=')?;
    let &(key, _) = VIEWS.iter().find(|(k, _)| *k == key)?;
    Some((key, ViewMode::from_name(mode)?))
}

/// Whether a Preview may be pinned, given how many other windows are pinned already.
pub fn pin_allowed(others_pinned: usize) -> bool {
    others_pinned < MAX_PINNED
}

/// What unpinning a window does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unpin {
    /// A live Preview is open (or opening): the unpinned window closes, so only one window
    /// follows the selection.
    Close,
    /// No live Preview: the window becomes it, keeping its file until the next Space or arrow.
    BecomeLive,
}

/// Unpinning, given whether a live Preview is open or opening. Other pinned windows don't count.
pub fn unpin(live_open: bool) -> Unpin {
    if live_open {
        Unpin::Close
    } else {
        Unpin::BecomeLive
    }
}

/// Whether two file paths name the same file, as Windows compares them (case-insensitive).
pub fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b || a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
}

#[cfg(test)]
mod decoder_request_tests {
    use super::*;

    #[test]
    fn round_trips() {
        let path = Path::new(r"C:\Photos\IMG 1.heic");
        let data = decoder_request(42, 0x1a4, 0x1b0, Some(path));
        assert_eq!(
            parse_decoder_request(&data),
            Some(DecoderRequest { pid: 42, stdin: 0x1a4, stdout: 0x1b0, path: Some(path.to_path_buf()) })
        );
        assert_eq!(parse_decoder_request(&decoder_request(7, 4, 8, None)).unwrap().path, None);
    }

    #[test]
    fn refuses_nonsense() {
        for bad in ["", "1|2", "x|2|3|", "0|2|3|", "1|0|3|", "1|2|3|relative\\file.heic", "1|2|3|C:\\a|b"] {
            assert_eq!(parse_decoder_request(bad), None, "{bad}");
        }
    }

    #[test]
    fn refuses_pseudo_and_odd_handles() {
        // -1 is "this process" and -2 "this thread" in whichever process the broker reads it
        // from; real handle values are positive multiples of 4.
        for bad in ["1|-1|8|", "1|4|-1|", "1|-2|8|", "1|4|-6|", "1|5|8|", "1|4|10|"] {
            assert_eq!(parse_decoder_request(bad), None, "{bad}");
        }
    }
}

#[cfg(test)]
mod given_path_tests {
    use super::*;

    #[test]
    fn round_trips_and_refuses_odd_handles() {
        let path = Path::new(r"C:\Users\a\photo.jpg");
        for how in [How::Show, How::Toggle, How::Switch] {
            assert_eq!(parse_given_path(&given_path_message(how, 0x1a4, path)), Some((how, 0x1a4, path.to_path_buf())));
        }
        assert_eq!(parse_given_path(&given_path_message(How::Show, -1, path)), None);
        assert_eq!(parse_given_path(&given_path_message(How::Show, 6, path)), None);
        assert_eq!(parse_given_path("s|8|relative.txt"), None);
        assert_eq!(parse_given_path(r"s|8|\\.\pipe\x"), None);
        assert_eq!(parse_given_path("x|8|C:\\a.txt"), None);
        assert_eq!(parse_given_path("s|8"), None);
    }
}

#[cfg(test)]
mod qview_ipc_tests {
    use super::*;

    #[test]
    fn viewer_path_request_round_trips_and_validates() {
        let path = Path::new(r"D:\Docs\报告 2026.pdf");
        let msg = viewer_path_request(1234, 0x0010_0420, 0x1a4, path);
        assert_eq!(
            parse_viewer_path_request(&msg),
            Some(ViewerPathRequest { pid: 1234, hwnd: 0x0010_0420, anchor: 0x1a4, path: path.to_path_buf() })
        );
        let unsandboxed = viewer_path_request(1234, 0x100, 0, path);
        assert_eq!(
            parse_viewer_path_request(&unsandboxed),
            Some(ViewerPathRequest { pid: 1234, hwnd: 0x100, anchor: 0, path: path.to_path_buf() })
        );
        for bad in [
            "",
            r"D:\Docs\raw_path_only.pdf",
            "0|100|4|C:\\a.pdf",
            "10|0|4|C:\\a.pdf",
            "10|100|-4|C:\\a.pdf",
            "10|100|6|C:\\a.pdf",
            "10|100|zz|C:\\a.pdf",
            "10|100|4|relative.pdf",
            r"10|100|4|\\.\pipe\x",
        ] {
            assert_eq!(parse_viewer_path_request(bad), None, "{bad}");
        }
    }

    #[test]
    fn word_pdf_request_round_trips_and_validates() {
        let path = Path::new(r"D:\Docs\报告 2026.docx");
        let msg = word_pdf_request(1234, 0x0010_0420, 0x1a4, path);
        assert_eq!(
            parse_word_pdf_request(&msg),
            Some(WordPdfRequest { pid: 1234, hwnd: 0x0010_0420, anchor: 0x1a4, path: path.to_path_buf() })
        );
        let unsandboxed = word_pdf_request(1234, 0x0010_0420, 0, path);
        assert_eq!(
            parse_word_pdf_request(&unsandboxed),
            Some(WordPdfRequest { pid: 1234, hwnd: 0x0010_0420, anchor: 0, path: path.to_path_buf() })
        );
        for bad in [
            "",
            "10|100|C:\\a.docx",
            "0|100|4|C:\\a.docx",
            "10|0|4|C:\\a.docx",
            "10|100|-4|C:\\a.docx",
            "10|100|6|C:\\a.docx",
            "10|100|4|relative.docx",
            r"10|100|4|\\.\pipe\x",
            "x|100|4|C:\\a.docx",
        ] {
            assert_eq!(parse_word_pdf_request(bad), None, "{bad}");
        }
    }

    #[test]
    fn word_pdf_ready_round_trips_success_and_error() {
        let path = Path::new(r"C:\Work\spec.docx");
        let ok = word_pdf_ready(0x1a4, "ok", path);
        assert_eq!(
            parse_word_pdf_ready(&ok),
            Some(WordPdfReady { handle: 0x1a4, status: "ok".into(), path: path.to_path_buf() })
        );
        let err = word_pdf_ready(0, "Word not installed", path);
        assert_eq!(
            parse_word_pdf_ready(&err),
            Some(WordPdfReady { handle: 0, status: "Word not installed".into(), path: path.to_path_buf() })
        );
        // Refuses invalid handles, empty error status, mismatched status on handle, and bad paths.
        for bad in [
            "",
            "0||C:\\a.docx",
            "-4|ok|C:\\a.docx",
            "6|ok|C:\\a.docx",
            "8|failed|C:\\a.docx",
            "8|ok|relative.docx",
            r"8|ok|\\.\pipe\x",
        ] {
            assert_eq!(parse_word_pdf_ready(bad), None, "{bad}");
        }
    }

    #[test]
    fn default_app_query_and_reply_round_trip() {
        let q = query_default_app(0x1234, ".DOCX");
        assert_eq!(parse_query_default_app(&q), Some((0x1234, "docx".into())));
        assert_eq!(parse_query_default_app("0|docx"), None);
        assert_eq!(parse_query_default_app("12|"), None);
        assert_eq!(parse_query_default_app("12|bad ext"), None);

        let r = default_app_reply(".md", "Typora");
        assert_eq!(parse_default_app_reply(&r), Some(("md".into(), "Typora".into())));
        let empty_name = default_app_reply("xyz", "");
        assert_eq!(parse_default_app_reply(&empty_name), Some(("xyz".into(), String::new())));
        assert_eq!(parse_default_app_reply("|Typora"), None);
        assert_eq!(parse_default_app_reply("bad ext|App"), None);
    }

    #[test]
    fn toc_save_messages_round_trip_and_reject_out_of_range() {
        assert_eq!(parse_save(&save_message(&Change::TocWidth(220)).unwrap()), Some(Change::TocWidth(220)));
        assert_eq!(parse_save(&save_message(&Change::TocWidth(50)).unwrap()), Some(Change::TocWidth(TOC_WIDTH_MIN)));
        assert_eq!(parse_save(&save_message(&Change::TocWidth(999)).unwrap()), Some(Change::TocWidth(TOC_WIDTH_MAX)));
        assert_eq!(parse_save(&save_message(&Change::TocVisible(true)).unwrap()), Some(Change::TocVisible(true)));
        assert_eq!(parse_save(&save_message(&Change::TocVisible(false)).unwrap()), Some(Change::TocVisible(false)));
        for bad in ["toc_width:", "toc_width:155", "toc_width:301", "toc_width:-10", "toc_width: 200", "toc_visible:yes", "toc_visible:1"] {
            assert_eq!(parse_save(bad), None, "{bad}");
        }
    }

    #[test]
    fn shell_icon_request_round_trips_and_validates() {
        let dir_msg = shell_icon_request(4321, 25, "__dir__");
        assert_eq!(
            parse_shell_icon_request(&dir_msg),
            Some(ShellIconRequest { pid: 4321, px: 25, key: "__dir__".into() })
        );
        let ext_msg = shell_icon_request(4321, 60, "docx");
        assert_eq!(
            parse_shell_icon_request(&ext_msg),
            Some(ShellIconRequest { pid: 4321, px: 60, key: "docx".into() })
        );
        let empty_ext = shell_icon_request(4321, 20, "");
        assert_eq!(
            parse_shell_icon_request(&empty_ext),
            Some(ShellIconRequest { pid: 4321, px: 20, key: String::new() })
        );
        for bad in [
            "",
            "0|20|txt",
            "12|15|txt",
            "12|129|txt",
            "12|-20|txt",
            "12|20|TXT",
            "12|20|../txt",
            "12|20|a|b",
            "12|20|__evil__",
            "12|20",
        ] {
            assert_eq!(parse_shell_icon_request(bad), None, "{bad}");
        }
    }

    #[test]
    fn save_doc_and_ocr_requests_round_trip_and_validate() {
        let md = Path::new(r"D:\Notes\日记.md");
        let msg = save_doc_request(1234, 0x2000, 0x1a4, 1_700_000_000_000_000_000, 512, false, 0x208, 600, md);
        assert_eq!(
            parse_save_doc_request(&msg),
            Some(SaveDocRequest {
                pid: 1234,
                hwnd: 0x2000,
                anchor: 0x1a4,
                expected_mtime_ns: 1_700_000_000_000_000_000,
                expected_len: 512,
                force: false,
                section: 0x208,
                byte_len: 600,
                path: md.to_path_buf(),
            })
        );
        for bad in [
            "",
            r"0|100|4|0|10|0|8|10|C:\a.md",
            r"12|0|4|0|10|0|8|10|C:\a.md",
            r"12|100|-4|0|10|0|8|10|C:\a.md",
            r"12|100|6|0|10|0|8|10|C:\a.md",
            r"12|100|4|0|10|2|8|10|C:\a.md",
            r"12|100|4|0|10|0|0|10|C:\a.md",
            r"12|100|4|0|10|0|-4|10|C:\a.md",
            r"12|100|4|0|10|0|6|10|C:\a.md",
            r"12|100|4|0|10|0|8|5000000|C:\a.md",
            r"12|100|4|0|10|0|8|10|relative.md",
        ] {
            assert_eq!(parse_save_doc_request(bad), None, "{bad}");
        }

        let img = Path::new(r"D:\Shots\screen.png");
        let ocr_req = ocr_image_request(2468, 0x3000, 0x1c0, 2, img);
        assert_eq!(
            parse_ocr_image_request(&ocr_req),
            Some(OcrImageRequest {
                pid: 2468,
                hwnd: 0x3000,
                anchor: 0x1c0,
                rotate_steps: 2,
                path: img.to_path_buf(),
            })
        );
        // Encoder masks rotate_steps with `& 3`.
        let wrapped = ocr_image_request(2468, 0x3000, 0, 5, img);
        assert_eq!(
            parse_ocr_image_request(&wrapped),
            Some(OcrImageRequest {
                pid: 2468,
                hwnd: 0x3000,
                anchor: 0,
                rotate_steps: 1,
                path: img.to_path_buf(),
            })
        );
        for bad in [
            r"0|100|4|0|C:\a.png",
            r"12|0|4|0|C:\a.png",
            r"12|100|6|0|C:\a.png",
            r"12|100|4|4|C:\a.png",
            r"12|100|4|-1|C:\a.png",
            r"12|100|4|C:\a.png",
        ] {
            assert_eq!(parse_ocr_image_request(bad), None, "{bad}");
        }

        let ready = ocr_image_ready(true, img, "第一行 | 带竖线\n第二行");
        assert_eq!(
            parse_ocr_image_ready(&ready),
            Some(OcrImageReady { ok: true, path: img.to_path_buf(), text: "第一行 | 带竖线\n第二行".into() })
        );
        assert_eq!(parse_ocr_image_ready("2|C:\\a.png|hi"), None);
    }

    #[test]
    fn handover_prompted_is_distinct_and_ext_allowlists_are_strict() {
        assert_eq!(HANDOVER_PROMPTED, 3);
        assert_ne!(HANDOVER_PROMPTED, 0);
        assert_ne!(HANDOVER_PROMPTED, 1);
        assert_ne!(HANDOVER_PROMPTED, FILE_REFUSED);

        for ok_edit in [
            r"C:\docs\README.md",
            r"C:\docs\guide.MARKDOWN",
            r"C:\docs\note.mdown",
            r"C:\docs\note.mkd",
            r"C:\docs\note.mkdn",
            r"C:\docs\a.txt",
            r"C:\docs\run.log",
            r"C:\docs\doc.rst",
            r"C:\docs\data.json",
            r"C:\docs\events.jsonl",
            r"C:\docs\tsconfig.jsonc",
            r"C:\docs\ci.yaml",
            r"C:\docs\ci.yml",
            r"C:\docs\Cargo.toml",
            r"C:\docs\app.ini",
            r"C:\docs\app.cfg",
            r"C:\docs\nginx.conf",
            r"C:\docs\web.config",
            r"C:\docs\app.properties",
            r"C:\docs\table.csv",
            r"C:\docs\table.tsv",
            r"C:\docs\pom.xml",
            r"C:\docs\style.css",
            r"C:\docs\theme.scss",
            r"C:\docs\vars.less",
            r"C:\docs\schema.sql",
            r"C:\docs\fix.diff",
            r"C:\docs\fix.patch",
            r"C:\docs\subs.srt",
            r"C:\docs\info.nfo",
        ] {
            assert!(is_allowed_edit_ext(Path::new(ok_edit)), "must allow edit {ok_edit}");
        }
        for bad_edit in [
            r"C:\docs\deploy.ps1",
            r"C:\docs\mod.psm1",
            r"C:\docs\mod.psd1",
            r"C:\docs\run.bat",
            r"C:\docs\run.cmd",
            r"C:\docs\build.sh",
            r"C:\docs\build.bash",
            r"C:\docs\app.js",
            r"C:\docs\mod.mjs",
            r"C:\docs\mod.cjs",
            r"C:\docs\App.jsx",
            r"C:\docs\app.ts",
            r"C:\docs\App.tsx",
            r"C:\docs\script.py",
            r"C:\docs\tool.rb",
            r"C:\docs\index.php",
            r"C:\docs\script.pl",
            r"C:\docs\hook.vbs",
            r"C:\docs\hook.vbe",
            r"C:\docs\keys.reg",
            r"C:\docs\setup.inf",
            r"C:\docs\index.html",
            r"C:\docs\index.htm",
            r"C:\docs\index.xhtml",
            r"C:\docs\app.exe",
            r"C:\docs\lib.dll",
            r"C:\docs\setup.msi",
            r"C:\docs\shortcut.lnk",
            r"C:\docs\saver.scr",
            r"C:\docs\legacy.com",
            r"C:\docs\legacy.pif",
            r"C:\docs\app.hta",
            r"C:\docs\panel.cpl",
            r"C:\docs\prod.env",
            r"C:\docs\.env",
            r"C:\docs\.gitignore",
            r"C:\docs\.bashrc",
            r"C:\docs\.ssh",
            r"C:\docs\noext",
            r"C:\docs\note.md.",
            r"C:\docs\note.md ",
            r"C:\docs\note.md:evil",
            r"C:\docs\note.txt::$DATA",
            r"C:\docs\..\note.md",
            "中.md:evil",
        ] {
            assert!(!is_allowed_edit_ext(Path::new(bad_edit)), "must reject edit {bad_edit}");
        }

        for ok_ocr in [
            r"C:\pics\a.png",
            r"C:\pics\a.JPG",
            r"C:\pics\a.jpeg",
            r"C:\pics\a.jpe",
            r"C:\pics\a.jfif",
            r"C:\pics\a.webp",
            r"C:\pics\a.bmp",
            r"C:\pics\a.dib",
            r"C:\pics\a.gif",
            r"C:\pics\a.tif",
            r"C:\pics\a.tiff",
            r"C:\pics\a.heic",
            r"C:\pics\a.avif",
            r"C:\pics\a.ico",
        ] {
            assert!(is_allowed_ocr_ext(Path::new(ok_ocr)), "must allow OCR {ok_ocr}");
        }
        for bad_ocr in [
            r"C:\pics\doc.pdf",
            r"C:\pics\note.md",
            r"C:\pics\vec.svg",
            r"C:\pics\app.exe",
            r"C:\pics\a.png.",
            r"C:\pics\a.png ",
            r"C:\pics\a.png:evil",
            r"C:\pics\..\a.png",
            r"C:\pics\noext",
        ] {
            assert!(!is_allowed_ocr_ext(Path::new(bad_ocr)), "must reject OCR {bad_ocr}");
        }
    }
}
