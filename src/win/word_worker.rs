//! Background clean Office-to-PDF conversion worker (`--word-worker`).
//!
//! Runs outside the Viewer's AppContainer sandbox as a short-lived child of the Helper.
//! Handles both Word (`docx`/`docm`/`dotx`/`dotm`) and PowerPoint
//! (`pptx`/`pptm`/`ppsx`/`ppsm`/`potx`/`potm`) exact print-page exports.
//! Communicates over UTF-8 stdin/stdout lines:
//! - Request: `<office_path>\n`
//! - Reply:   `OK|<pdf_path>\n` or `ERR|<reason>\n`
//!
//! Design goals:
//! - Cache hits served by [`cached_pdf_path`] in < 5 ms directly inside the Helper without
//!   even spawning this worker.
//! - Cache lives in `%LOCALAPPDATA%\QView\word-pdf-cache`, keyed by a 128-bit FNV-1a hash of
//!   `(lowercased_canonical_path, file_size, modified_unix_nanos)`, bounded to 200 MB via LRU.
//! - Anti-bloat launch for Word: locates `WINWORD.EXE` and spawns a single isolated hidden
//!   instance with `/Automation /Embedding /q /n /a` inside a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
//!   Win32 Job Object, then binds deterministically to that exact child PID via `WaitForInputIdle`
//!   + `AccessibleObjectFromWindow(OBJID_NATIVEOM)` so add-ins and `Normal.dotm` never load and no
//!   duplicate or zombie `WINWORD.EXE` can spawn or survive.
//! - Clean windowless automation for PowerPoint: checks whether a user `POWERPNT.EXE` is already
//!   running before connecting to `PowerPoint.Application`, opens copied decks with
//!   `ReadOnly = msoTrue, Untitled = msoFalse, WithWindow = msoFalse` (zero visible window, zero
//!   focus steal), exports via `Presentation.SaveAs(out_pdf, ppSaveAsPDF)`, always closes the
//!   presentation via RAII guard, and calls `Application.Quit()` on idle/drop only when we started
//!   the instance and no user presentation is open.
//! - Registers a COM `IMessageFilter` on the STA thread and pumps Win32/COM messages via
//!   `MsgWaitForMultipleObjects` so transient `RPC_E_CALL_REJECTED` calls retry automatically.
//! - Validates an explicit Office OpenXML allowlist (`docx`/`docm`/`dotx`/`dotm` and
//!   `pptx`/`pptm`/`ppsx`/`ppsm`/`potx`/`potm`) and rejects reparse points/symlinks before
//!   copying each source file to `_tmp`.
//! - Auto-exits cleanly after 5 minutes of idle (shutting down owned Office sessions).

use std::{
    collections::VecDeque,
    ffi::{c_void, OsStr},
    fs,
    io::{self, BufRead, Read, Write},
    mem::ManuallyDrop,
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{fence, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use windows::{
    core::{s, w, GUID, HRESULT, Interface, IUnknown, PCWSTR, PWSTR, VARIANT},
    Win32::{
        Foundation::{
            CloseHandle, BOOL, DISP_E_PARAMNOTFOUND, E_NOINTERFACE, E_POINTER, ERROR_SUCCESS,
            HANDLE, HWND, LPARAM, S_OK, TRUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            GetFileAttributesW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
        },
        System::{
            Com::{
                CLSIDFromProgID, CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch,
                CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, DISPATCH_FLAGS, DISPATCH_METHOD,
                DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS, EXCEPINFO, INTERFACEINFO,
                PENDINGMSG_WAITDEFPROCESS, SERVERCALL_ISHANDLED, SERVERCALL_RETRYLATER,
            },
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            LibraryLoader::{
                GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
            },
            Ole::{GetActiveObject, DISPID_PROPERTYPUT},
            Registry::{
                RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
                HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_EXPAND_SZ,
                REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
            },
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                CreateEventW, CreateProcessW, GetCurrentProcessId, OpenProcess, ResumeThread,
                SetEvent, TerminateProcess, WaitForInputIdle, WaitForSingleObject,
                CREATE_NO_WINDOW, CREATE_SUSPENDED, PROCESS_INFORMATION, PROCESS_SET_QUOTA,
                PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, STARTF_USESHOWWINDOW, STARTUPINFOW,
            },
            Variant::{VT_DISPATCH, VT_ERROR, VT_UNKNOWN},
        },
        UI::{
            Accessibility::AccessibleObjectFromWindow,
            WindowsAndMessaging::{
                DispatchMessageW, EnumChildWindows, EnumWindows, GetClassNameW,
                GetWindowThreadProcessId, IsWindowVisible, MsgWaitForMultipleObjects, PeekMessageW,
                ShowWindow, TranslateMessage, MSG, OBJID_NATIVEOM, PM_REMOVE, QS_ALLINPUT, SW_HIDE,
            },
        },
    },
};

/// Maximum total size of cached PDFs before LRU eviction (200 MB).
const MAX_CACHE_BYTES: u64 = 200 * 1024 * 1024;
/// Idle time before the background Word worker quits Word and exits (5 minutes).
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Minimum plausible PDF byte length (`%PDF-1.x` + `%%EOF`).
const MIN_PDF_BYTES: u64 = 16;
/// Stale temporary file age cleaned up during cache maintenance.
const STALE_TMP_AGE: Duration = Duration::from_secs(600);
/// Maximum time to wait for our spawned `WINWORD.EXE` child to initialize and expose COM.
const CHILD_WAIT_INPUT_IDLE_MS: u32 = 8_000;
/// Maximum polling window to bind to our spawned `WINWORD.EXE` child's COM object.
const CHILD_BIND_TIMEOUT: Duration = Duration::from_secs(8);
/// Short grace polling window if `WaitForInputIdle` itself already timed out.
const CHILD_BIND_GRACE_AFTER_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Polling interval while waiting for our spawned `WINWORD.EXE` window/COM server.
const CHILD_BIND_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// COM `IMessageFilter` IID (`{00000016-0000-0000-C000-000000000046}`).
const IID_IMESSAGE_FILTER: GUID = GUID::from_u128(0x0000_0016_0000_0000_c000_0000_0000_0046);
/// Retry delay (ms) returned by `IMessageFilter::RetryRejectedCall` on `SERVERCALL_RETRYLATER`.
const COM_RETRY_LATER_DELAY_MS: u32 = 100;

/// Word `WdExportFormat::wdExportFormatPDF`.
const WD_EXPORT_FORMAT_PDF: i32 = 17;
/// Word `WdExportOptimizeFor::wdExportOptimizeForOnScreen` (faster & crisp for screen preview).
const WD_EXPORT_OPTIMIZE_FOR_ON_SCREEN: i32 = 1;
/// Word `WdExportRange::wdExportAllDocument`.
const WD_EXPORT_ALL_DOCUMENT: i32 = 0;
/// Word `WdExportItem::wdExportDocumentContent`.
const WD_EXPORT_DOCUMENT_CONTENT: i32 = 0;
/// Word `WdExportCreateBookmarks::wdExportCreateHeadingBookmarks`.
const WD_EXPORT_CREATE_HEADING_BOOKMARKS: i32 = 1;
/// Word `WdSaveOptions::wdDoNotSaveChanges`.
const WD_DO_NOT_SAVE_CHANGES: i32 = 0;
/// Word `WdAlertLevel::wdAlertsNone`.
const WD_ALERTS_NONE: i32 = 0;
/// Office `MsoAutomationSecurity::msoAutomationSecurityForceDisable`.
const MSO_AUTOMATION_SECURITY_FORCE_DISABLE: i32 = 3;
/// Office `MsoTriState::msoTrue`.
const MSO_TRUE: i32 = -1;
/// Office `MsoTriState::msoFalse`.
const MSO_FALSE: i32 = 0;
/// PowerPoint `PpAlertLevel::ppAlertsNone`.
const PP_ALERTS_NONE: i32 = 1;
/// PowerPoint `PpSaveAsFileType::ppSaveAsPDF` (fallback when ExportAsFixedFormat fails).
const PP_SAVE_AS_PDF: i32 = 32;
/// PowerPoint `PpFixedFormatType::ppFixedFormatTypePDF`.
const PP_FIXED_FORMAT_TYPE_PDF: i32 = 2;
/// PowerPoint `PpFixedFormatIntent::ppFixedFormatIntentScreen`.
const PP_FIXED_FORMAT_INTENT_SCREEN: i32 = 1;
/// PowerPoint `PpPrintHandoutOrder::ppPrintHandoutVerticalFirst`.
const PP_PRINT_HANDOUT_VERTICAL_FIRST: i32 = 1;
/// PowerPoint `PpPrintOutputType::ppPrintOutputSlides`.
const PP_PRINT_OUTPUT_SLIDES: i32 = 1;
/// OLE2 compound document header (encrypted OOXML files are wrapped in OLE2).
const OLE2_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Sequence number for unique temp file names within this process.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------------------------
// Cache helpers (shared by Helper for <5 ms cache hits and by WordWorker).

/// Cache directory: `%LOCALAPPDATA%\QView\word-pdf-cache`.
pub fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .map(|d| d.join("QView").join("word-pdf-cache"))
}

/// Fast cache lookup for the Helper: returns the cached exact-print-page PDF path if it
/// already exists and matches `docx_path`'s canonical path, size and mtime, and refreshes the
/// cached file's mtime (best-effort) so [`evict_cache_lru`] maintains true LRU order.
pub fn cached_pdf_path(docx_path: &Path) -> Option<PathBuf> {
    let dir = cache_dir()?;
    cached_pdf_in(&dir, docx_path)
}

fn cached_pdf_in(dir: &Path, docx_path: &Path) -> Option<PathBuf> {
    let key = cache_key(docx_path)?;
    let pdf = dir.join(format!("{key}.pdf"));
    let meta = fs::metadata(&pdf).ok()?;
    if meta.is_file() && meta.len() >= MIN_PDF_BYTES {
        touch_mtime(&pdf);
        Some(pdf)
    } else {
        None
    }
}

/// Best-effort touch of a cached PDF's mtime so LRU eviction keeps recently read entries.
fn touch_mtime(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Computes a 128-bit FNV-1a hex key from `(lowercased_canonical_path, file_size, mtime_nanos)`.
fn cache_key(docx_path: &Path) -> Option<String> {
    let meta = fs::metadata(docx_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let canonical = fs::canonicalize(docx_path).unwrap_or_else(|_| docx_path.to_path_buf());
    let norm = canonical.to_string_lossy().to_lowercase();
    Some(fnv1a_128_hex(norm.as_bytes(), size, modified))
}

fn fnv1a_128_hex(path_bytes: &[u8], size: u64, modified_nanos: u128) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u128;
            h = h.wrapping_mul(PRIME);
        }
    };
    feed(path_bytes);
    feed(&[0u8]);
    feed(&size.to_le_bytes());
    feed(&modified_nanos.to_le_bytes());
    format!("{h:032x}")
}

/// Evicts oldest cached PDFs by mtime when total size exceeds `max_bytes`, and removes stale
/// `.tmp.pdf` leftovers. Never evicts `keep`.
fn evict_cache_lru(dir: &Path, keep: &Path, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if name_str.ends_with(".tmp.pdf") {
            if now.duration_since(mtime).unwrap_or_default() > STALE_TMP_AGE {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if !name_str.ends_with(".pdf") {
            continue;
        }
        let len = meta.len();
        total = total.saturating_add(len);
        files.push((path, len, mtime));
    }

    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= max_bytes {
            break;
        }
        if path == keep {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Removes stale temp input copies in `<cache_dir>/_tmp`.
fn cleanup_tmp_dir(tmp_dir: &Path) {
    let Ok(entries) = fs::read_dir(tmp_dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if now.duration_since(mtime).unwrap_or_default() > STALE_TMP_AGE {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Deletes a temporary file automatically on drop unless disarmed.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        TempFileGuard { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Worker entry point, STA message pump, and stdin/stdout IPC loop.

struct RequestQueue {
    items: VecDeque<String>,
    closed: bool,
}

struct EventHandle(HANDLE);

// SAFETY: Win32 Event HANDLEs are kernel objects safe to signal and wait on across threads.
unsafe impl Send for EventHandle {}
unsafe impl Sync for EventHandle {}

impl EventHandle {
    fn new_auto_reset() -> Result<Self, windows::core::Error> {
        let h = unsafe { CreateEventW(None, false, false, PCWSTR::null())? };
        Ok(EventHandle(h))
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Drains all queued Win32/COM messages on the current STA thread.
fn pump_sta_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Waits until `deadline` or any kernel handle in `handles` becomes signaled, pumping STA
/// messages whenever Win32/COM messages arrive.
fn wait_and_pump_until(handles: &[HANDLE], deadline: Instant) {
    loop {
        pump_sta_messages();
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .max(1)
            .min(u32::MAX as u128 - 1) as u32;
        let wait = unsafe { MsgWaitForMultipleObjects(Some(handles), false, wait_ms, QS_ALLINPUT) };
        if wait.0 == WAIT_OBJECT_0.0 + handles.len() as u32 {
            pump_sta_messages();
            continue;
        }
        break;
    }
}

/// Entry point for `Role::WordWorker`. Reads UTF-8 Office (`.docx`/`.pptx`...) paths from
/// stdin (one per line), replies `OK|<pdf_path>` or `ERR|<reason>` on stdout, and exits cleanly
/// after 5 minutes idle.
pub fn run() {
    let _com = ComApartment::init();
    if let Some(dir) = cache_dir() {
        cleanup_tmp_dir(&dir.join("_tmp"));
    }

    let Ok(wake_event) = EventHandle::new_auto_reset() else {
        return;
    };
    let shared = Arc::new((
        Mutex::new(RequestQueue { items: VecDeque::new(), closed: false }),
        wake_event,
    ));

    let shared_tx = Arc::clone(&shared);
    let reader = std::thread::Builder::new().name("word-worker-stdin".into()).spawn(move || {
        let push = |item: Option<String>| {
            let mut q = shared_tx.0.lock().unwrap_or_else(|e| e.into_inner());
            match item {
                Some(req) => q.items.push_back(req),
                None => q.closed = true,
            }
            drop(q);
            shared_tx.1.signal();
        };

        let stdin = io::stdin();
        let mut lock = stdin.lock();
        let mut line = String::new();
        loop {
            line.clear();
            match lock.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    push(None);
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim_matches(|c| c == '\r' || c == '\n').trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("QUIT") || trimmed.eq_ignore_ascii_case("EXIT")
                    {
                        push(None);
                        break;
                    }
                    push(Some(trimmed.to_string()));
                }
            }
        }
    });
    if reader.is_err() {
        return;
    }

    let mut engines = OfficeEngines::default();
    let mut idle_deadline = Instant::now() + IDLE_TIMEOUT;
    let wake_handles = [shared.1.raw()];

    loop {
        let next = {
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(req) = q.items.pop_front() {
                Some(Some(req))
            } else if q.closed {
                Some(None)
            } else {
                None
            }
        };

        match next {
            Some(Some(req)) => {
                let reply = match handle_request(Path::new(&req), &mut engines) {
                    Ok(pdf) => format!("OK|{}", pdf.display()),
                    Err(reason) => format!("ERR|{}", sanitize_line(&reason)),
                };
                let mut stdout = io::stdout().lock();
                if writeln!(stdout, "{reply}").is_err() || stdout.flush().is_err() {
                    break;
                }
                idle_deadline = Instant::now() + IDLE_TIMEOUT;
                pump_sta_messages();
            }
            Some(None) => break,
            None => {
                pump_sta_messages();
                let now = Instant::now();
                if now >= idle_deadline {
                    break;
                }
                let wait_ms = idle_deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .max(1)
                    .min(u32::MAX as u128 - 1) as u32;
                let wait = unsafe {
                    MsgWaitForMultipleObjects(Some(&wake_handles[..]), false, wait_ms, QS_ALLINPUT)
                };
                if wait == WAIT_OBJECT_0 {
                    continue;
                } else if wait.0 == WAIT_OBJECT_0.0 + 1 {
                    pump_sta_messages();
                } else if wait == WAIT_FAILED || (wait == WAIT_TIMEOUT && Instant::now() >= idle_deadline) {
                    break;
                }
            }
        }
    }

    engines.shutdown();
}

fn sanitize_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OfficeApp {
    Word,
    PowerPoint,
}

#[derive(Default)]
struct OfficeEngines {
    word: Option<WordEngine>,
    powerpoint: Option<PowerPointSession>,
}

impl OfficeEngines {
    fn shutdown(&mut self) {
        if let Some(mut word) = self.word.take() {
            word.shutdown();
        }
        if let Some(mut ppt) = self.powerpoint.take() {
            ppt.shutdown();
        }
    }
}

/// Returns the Office host and normalized lowercase extension if `path` matches the explicit
/// Office OpenXML allowlist (`docx`/`docm`/`dotx`/`dotm` for Word,
/// `pptx`/`pptm`/`ppsx`/`ppsm`/`potx`/`potm` for PowerPoint, case-insensitive) without NTFS
/// ADS suffixes.
fn validated_office_extension(path: &Path) -> Option<(OfficeApp, &'static str)> {
    let file_name = path.file_name()?;
    // Reject NTFS Alternate Data Streams (e.g. `evil.txt:fake.docx` or `evil.txt:fake.pptx`).
    if file_name.encode_wide().any(|u| u == b':' as u16) {
        return None;
    }
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("docx") {
        Some((OfficeApp::Word, "docx"))
    } else if ext.eq_ignore_ascii_case("docm") {
        Some((OfficeApp::Word, "docm"))
    } else if ext.eq_ignore_ascii_case("dotx") {
        Some((OfficeApp::Word, "dotx"))
    } else if ext.eq_ignore_ascii_case("dotm") {
        Some((OfficeApp::Word, "dotm"))
    } else if ext.eq_ignore_ascii_case("pptx") {
        Some((OfficeApp::PowerPoint, "pptx"))
    } else if ext.eq_ignore_ascii_case("pptm") {
        Some((OfficeApp::PowerPoint, "pptm"))
    } else if ext.eq_ignore_ascii_case("ppsx") {
        Some((OfficeApp::PowerPoint, "ppsx"))
    } else if ext.eq_ignore_ascii_case("ppsm") {
        Some((OfficeApp::PowerPoint, "ppsm"))
    } else if ext.eq_ignore_ascii_case("potx") {
        Some((OfficeApp::PowerPoint, "potx"))
    } else if ext.eq_ignore_ascii_case("potm") {
        Some((OfficeApp::PowerPoint, "potm"))
    } else {
        None
    }
}

fn has_reparse_point_attr(attrs: u32) -> bool {
    (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

/// Defense-in-depth input validation before copying to `_tmp` or invoking Office COM:
/// enforces the extension allowlist (`docx`/`docm`/`dotx`/`dotm` and
/// `pptx`/`pptm`/`ppsx`/`ppsm`/`potx`/`potm`) and rejects reparse points / symlinks and
/// non-regular files.
fn validate_input_file(path: &Path) -> Result<(OfficeApp, &'static str), String> {
    if path.as_os_str().encode_wide().any(|u| u == 0) {
        return Err("无效的文件路径".to_string());
    }
    let validated = validated_office_extension(path).ok_or_else(|| {
        "不支持的 Office 文件类型（仅允许 docx/docm/dotx/dotm/pptx/pptm/ppsx/ppsm/potx/potm）"
            .to_string()
    })?;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err("源文件不存在或不可读取".to_string());
    }
    if has_reparse_point_attr(attrs) {
        return Err("拒绝处理符号链接或重解析点文件".to_string());
    }

    let meta = fs::symlink_metadata(path).map_err(|_| "源文件不存在或不可读取".to_string())?;
    if meta.file_type().is_symlink() || has_reparse_point_attr(meta.file_attributes()) {
        return Err("拒绝处理符号链接或重解析点文件".to_string());
    }
    if !meta.is_file() {
        return Err("源文件不存在或不可读取".to_string());
    }
    Ok(validated)
}

/// Copies ONLY the file's primary data stream to `dst`, stripping NTFS Alternate Data Streams
/// such as `:Zone.Identifier` (Mark of the Web) that `fs::copy`/`CopyFileExW` would preserve
/// and that would otherwise trigger Office Protected View popups or COM open failures.
fn copy_main_stream_without_ads(src: &Path, dst: &Path) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;
    let mut writer = fs::File::create(dst)?;
    io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    Ok(())
}

fn handle_request(src_path: &Path, engines: &mut OfficeEngines) -> Result<PathBuf, String> {
    let (app, ext) = validate_input_file(src_path)?;

    let dir = cache_dir().ok_or_else(|| "无法定位本地缓存目录".to_string())?;
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建缓存目录: {e}"))?;

    let key = cache_key(src_path).ok_or_else(|| "无法读取源文件元数据".to_string())?;
    let final_pdf = dir.join(format!("{key}.pdf"));
    if let Ok(meta) = fs::metadata(&final_pdf) {
        if meta.is_file() && meta.len() >= MIN_PDF_BYTES {
            touch_mtime(&final_pdf);
            return Ok(final_pdf);
        }
    }

    let tmp_dir = dir.join("_tmp");
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("无法创建临时目录: {e}"))?;

    // Copy only the main data stream (stripping `:Zone.Identifier` MotW ADS) to a short temporary
    // file so the user's original document is never locked and Office Protected View won't trigger.
    let pid = std::process::id();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_in = tmp_dir.join(format!("in_{pid}_{seq}.{ext}"));
    copy_main_stream_without_ads(src_path, &temp_in).map_err(|e| format!("复制文档副本失败: {e}"))?;
    let _in_guard = TempFileGuard::new(temp_in.clone());

    let tmp_pdf = dir.join(format!("{key}.{pid}.{seq}.tmp.pdf"));
    let mut pdf_guard = TempFileGuard::new(tmp_pdf.clone());

    match app {
        OfficeApp::Word => convert_with_retry(&mut engines.word, &temp_in, &tmp_pdf)?,
        OfficeApp::PowerPoint => {
            convert_ppt_with_retry(&mut engines.powerpoint, &temp_in, &tmp_pdf)?;
        }
    }

    // Atomic rename into final cache slot so partial files never poison the cache.
    if let Err(err) = fs::rename(&tmp_pdf, &final_pdf) {
        if fs::metadata(&final_pdf).is_ok_and(|m| m.is_file() && m.len() >= MIN_PDF_BYTES) {
            // Another worker already populated the identical cache entry.
            touch_mtime(&final_pdf);
        } else {
            return Err(format!("写入缓存文件失败: {err}"));
        }
    } else {
        pdf_guard.disarm();
    }

    evict_cache_lru(&dir, &final_pdf, MAX_CACHE_BYTES);
    Ok(final_pdf)
}

fn starts_with_ole2_magic(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 8];
    f.read_exact(&mut head).is_ok() && head == OLE2_MAGIC
}

fn convert_ppt_with_retry(
    session: &mut Option<PowerPointSession>,
    temp_in: &Path,
    tmp_pdf: &Path,
) -> Result<(), String> {
    if starts_with_ole2_magic(temp_in) {
        return Err("暂不支持转换受密码保护的 PowerPoint 文档".to_string());
    }
    for attempt in 0..2 {
        if let Some(sess) = session.as_ref() {
            if !sess.is_alive() {
                if let Some(mut dead) = session.take() {
                    dead.shutdown();
                }
            }
        }
        if session.is_none() {
            *session = Some(PowerPointSession::start()?);
        }
        let res = session.as_ref().expect("initialized above").convert(temp_in, tmp_pdf);
        match res {
            Ok(()) => return Ok(()),
            Err(err) => {
                // On first failure, recycle the session in case PowerPoint disconnected.
                let _ = fs::remove_file(tmp_pdf);
                if let Some(mut dead) = session.take() {
                    dead.shutdown();
                }
                if attempt == 1 {
                    return Err(err);
                }
            }
        }
    }
    Err("PowerPoint 转换失败".to_string())
}

fn convert_with_retry(
    engine: &mut Option<WordEngine>,
    temp_in: &Path,
    tmp_pdf: &Path,
) -> Result<(), String> {
    for attempt in 0..2 {
        if let Some(eng) = engine.as_ref() {
            if !eng.is_alive() {
                if let Some(mut dead) = engine.take() {
                    dead.shutdown();
                }
            }
        }
        if engine.is_none() {
            *engine = Some(WordEngine::start()?);
        }
        let res = engine.as_ref().expect("initialized above").convert(temp_in, tmp_pdf);
        match res {
            Ok(()) => return Ok(()),
            Err(err) => {
                // On first failure, recycle Word in case the automation server disconnected.
                let _ = fs::remove_file(tmp_pdf);
                if let Some(mut dead) = engine.take() {
                    dead.shutdown();
                }
                if attempt == 1 {
                    return Err(err);
                }
            }
        }
    }
    Err("Word 转换失败".to_string())
}

// ---------------------------------------------------------------------------------------------
// COM STA apartment + IMessageFilter (auto-retries RPC_E_CALL_REJECTED / SERVERCALL_RETRYLATER).

type CoRegisterMessageFilterFn = unsafe extern "system" fn(
    lp_message_filter: *mut c_void,
    lplp_message_filter: *mut *mut c_void,
) -> HRESULT;

fn load_co_register_message_filter() -> Option<CoRegisterMessageFilterFn> {
    unsafe {
        let lib = GetModuleHandleW(w!("ole32.dll"))
            .or_else(|_| LoadLibraryExW(w!("ole32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32))
            .ok()?;
        let proc = GetProcAddress(lib, s!("CoRegisterMessageFilter"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, CoRegisterMessageFilterFn>(
            proc,
        ))
    }
}

#[repr(C)]
struct MessageFilterVtbl {
    query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    handle_incoming_call: unsafe extern "system" fn(
        this: *mut c_void,
        dw_call_type: u32,
        htask_caller: *mut c_void,
        dw_tick_count: u32,
        lp_interface_info: *const INTERFACEINFO,
    ) -> u32,
    retry_rejected_call: unsafe extern "system" fn(
        this: *mut c_void,
        htask_callee: *mut c_void,
        dw_tick_count: u32,
        dw_reject_type: u32,
    ) -> u32,
    message_pending: unsafe extern "system" fn(
        this: *mut c_void,
        htask_callee: *mut c_void,
        dw_tick_count: u32,
        dw_pending_type: u32,
    ) -> u32,
}

static MESSAGE_FILTER_VTBL: MessageFilterVtbl = MessageFilterVtbl {
    query_interface: OleMessageFilter::query_interface,
    add_ref: OleMessageFilter::add_ref,
    release: OleMessageFilter::release,
    handle_incoming_call: OleMessageFilter::handle_incoming_call,
    retry_rejected_call: OleMessageFilter::retry_rejected_call,
    message_pending: OleMessageFilter::message_pending,
};

/// Minimal COM `IMessageFilter` implementation so Word's transient busy rejections
/// (`SERVERCALL_RETRYLATER` / `RPC_E_CALL_REJECTED`) retry cleanly in 100 ms instead of
/// tearing down and restarting `WINWORD.EXE`.
#[repr(C)]
struct OleMessageFilter {
    vtbl: *const MessageFilterVtbl,
    ref_count: AtomicU32,
}

impl OleMessageFilter {
    fn new_raw() -> *mut c_void {
        Box::into_raw(Box::new(OleMessageFilter {
            vtbl: &MESSAGE_FILTER_VTBL,
            ref_count: AtomicU32::new(1),
        }))
        .cast()
    }

    unsafe fn release_raw(ptr: *mut c_void) -> u32 {
        Self::release(ptr)
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if ppv.is_null() {
            return E_POINTER;
        }
        *ppv = std::ptr::null_mut();
        if riid.is_null() {
            return E_NOINTERFACE;
        }
        let iid = *riid;
        if iid == IUnknown::IID || iid == IID_IMESSAGE_FILTER {
            *ppv = this;
            Self::add_ref(this);
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        let ptr = this as *const OleMessageFilter;
        (*ptr).ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let ptr = this as *mut OleMessageFilter;
        let prev = (*ptr).ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            fence(Ordering::Acquire);
            drop(Box::from_raw(ptr));
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn handle_incoming_call(
        _this: *mut c_void,
        _dw_call_type: u32,
        _htask_caller: *mut c_void,
        _dw_tick_count: u32,
        _lp_interface_info: *const INTERFACEINFO,
    ) -> u32 {
        SERVERCALL_ISHANDLED.0 as u32
    }

    unsafe extern "system" fn retry_rejected_call(
        _this: *mut c_void,
        _htask_callee: *mut c_void,
        _dw_tick_count: u32,
        dw_reject_type: u32,
    ) -> u32 {
        if dw_reject_type == SERVERCALL_RETRYLATER.0 as u32 {
            COM_RETRY_LATER_DELAY_MS
        } else {
            u32::MAX
        }
    }

    unsafe extern "system" fn message_pending(
        _this: *mut c_void,
        _htask_callee: *mut c_void,
        _dw_tick_count: u32,
        _dw_pending_type: u32,
    ) -> u32 {
        PENDINGMSG_WAITDEFPROCESS.0 as u32
    }
}

struct ComApartment {
    initialized: bool,
    co_register_filter: Option<CoRegisterMessageFilterFn>,
    filter_registered: bool,
}

impl ComApartment {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let initialized = hr.is_ok();
        let mut co_register_filter = None;
        let mut filter_registered = false;
        if initialized {
            if let Some(register_fn) = load_co_register_message_filter() {
                let raw_filter = OleMessageFilter::new_raw();
                let reg_hr = unsafe { register_fn(raw_filter, std::ptr::null_mut()) };
                // Drop our initial reference; COM holds its own AddRef when registration succeeds.
                unsafe {
                    let _ = OleMessageFilter::release_raw(raw_filter);
                }
                if reg_hr.is_ok() {
                    co_register_filter = Some(register_fn);
                    filter_registered = true;
                }
            }
        }
        ComApartment { initialized, co_register_filter, filter_registered }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.filter_registered {
            if let Some(register_fn) = self.co_register_filter {
                unsafe {
                    let _ = register_fn(std::ptr::null_mut(), std::ptr::null_mut());
                }
            }
            self.filter_registered = false;
        }
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Clean no-addin Word COM automation engine inside a KILL_ON_JOB_CLOSE Job Object.

struct JobGuard(HANDLE);

impl JobGuard {
    fn create_kill_on_close() -> Result<Self, String> {
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null())
                .map_err(|e| format!("创建作业对象失败: {e}"))?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            if let Err(e) = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                size,
            ) {
                let _ = CloseHandle(job);
                return Err(format!("配置作业对象失败: {e}"));
            }
            Ok(JobGuard(job))
        }
    }

    fn assign(&self, process: HANDLE) -> Result<(), String> {
        unsafe {
            AssignProcessToJobObject(self.0, process)
                .map_err(|e| format!("绑定作业对象失败: {e}"))
        }
    }

    fn set_kill_on_close(&self, enabled: bool) -> Result<(), String> {
        unsafe {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags =
                if enabled { JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE } else { JOB_OBJECT_LIMIT(0) };
            let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            SetInformationJobObject(
                self.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                size,
            )
            .map_err(|e| format!("更新作业对象标志失败: {e}"))
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct ChildProcess {
    process: HANDLE,
    pid: u32,
}

impl ChildProcess {
    fn is_running(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
    }

    fn wait_exit(&self, ms: u32) {
        unsafe {
            let _ = WaitForSingleObject(self.process, ms);
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        if !self.process.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.process);
            }
        }
    }
}

struct WordEngine {
    app: Option<IDispatch>,
    child: Option<ChildProcess>,
    _job: Option<JobGuard>,
}

impl WordEngine {
    fn start() -> Result<Self, String> {
        let clsid = unsafe { CLSIDFromProgID(w!("Word.Application")) }
            .map_err(|_| "未检测到 Microsoft Word 组件".to_string())?;

        // Check whether the user already has an interactive Word registered in the ROT so we
        // NEVER hijack, hide, or quit the user's open Word window.
        let user_word_running = unsafe {
            let mut existing: Option<IUnknown> = None;
            GetActiveObject(&clsid, None, &mut existing).is_ok()
        };

        let job = JobGuard::create_kill_on_close().ok();
        let child = match (&job, find_winword_exe()) {
            (Some(j), Some(exe)) => spawn_clean_word(&exe, j),
            _ => None,
        };

        // Deterministically bind to OUR JobGuard-owned child process whenever we spawned it.
        // Only fall back to CoCreateInstance if spawning clean WINWORD.EXE itself failed.
        let app = match &child {
            Some(c) => connect_child_word(&clsid, c, user_word_running)?,
            None => unsafe { CoCreateInstance::<_, IDispatch>(&clsid, None, CLSCTX_LOCAL_SERVER) }
                .map_err(|e| format!("启动 Word 自动化服务失败: {e}"))?,
        };
        configure_word_app(&app);
        if let Some(c) = &child {
            hide_child_word_windows(c.pid);
        }

        Ok(WordEngine { app: Some(app), child, _job: job })
    }

    fn is_alive(&self) -> bool {
        if self.app.is_none() {
            return false;
        }
        match &self.child {
            Some(child) => child.is_running(),
            None => true,
        }
    }

    fn convert(&self, temp_in: &Path, out_tmp_pdf: &Path) -> Result<(), String> {
        let app = self.app.as_ref().ok_or_else(|| "Word 会话未就绪".to_string())?;
        let docs_var = disp_get(app, "Documents")?;
        let docs = unsafe { variant_to_dispatch(&docs_var)? };

        let in_str = temp_in.to_string_lossy();
        let out_str = out_tmp_pdf.to_string_lossy();

        // Documents.Open(FileName, ConfirmConversions, ReadOnly, AddToRecentFiles,
        //   PasswordDocument, PasswordTemplate, Revert, WritePasswordDocument,
        //   WritePasswordTemplate, Format, Encoding, Visible, OpenAndRepair,
        //   DocumentDirection, NoEncodingDialog)
        let open_args = [
            VARIANT::from(in_str.as_ref()),
            VARIANT::from(false), // ConfirmConversions
            VARIANT::from(true),  // ReadOnly
            VARIANT::from(false), // AddToRecentFiles
            VARIANT::from(""),    // PasswordDocument (fail fast on encrypted docs)
            VARIANT::from(""),    // PasswordTemplate
            VARIANT::from(false), // Revert
            VARIANT::from(""),    // WritePasswordDocument
            VARIANT::from(""),    // WritePasswordTemplate
            missing_arg(),        // Format
            missing_arg(),        // Encoding
            VARIANT::from(false), // Visible
            VARIANT::from(false), // OpenAndRepair
            missing_arg(),        // DocumentDirection
            VARIANT::from(true),  // NoEncodingDialog
        ];
        let doc_var = disp_call(docs.clone(), "Open", &open_args)?;
        let doc = unsafe { variant_to_dispatch(&doc_var)? };

        struct DocCloseGuard(IDispatch);
        impl Drop for DocCloseGuard {
            fn drop(&mut self) {
                let _ = disp_call(self.0.clone(), "Close", &[VARIANT::from(WD_DO_NOT_SAVE_CHANGES)]);
            }
        }
        let guard = DocCloseGuard(doc);

        // Document.ExportAsFixedFormat(...)
        let export_args = [
            VARIANT::from(out_str.as_ref()),                   // OutputFileName
            VARIANT::from(WD_EXPORT_FORMAT_PDF),               // ExportFormat = 17
            VARIANT::from(false),                              // OpenAfterExport
            VARIANT::from(WD_EXPORT_OPTIMIZE_FOR_ON_SCREEN),   // OptimizeFor = 1
            VARIANT::from(WD_EXPORT_ALL_DOCUMENT),             // Range = 0
            VARIANT::from(1i32),                               // From = 1
            VARIANT::from(1i32),                               // To = 1
            VARIANT::from(WD_EXPORT_DOCUMENT_CONTENT),         // Item = 0
            VARIANT::from(false),                              // IncludeDocProps
            VARIANT::from(false),                              // KeepIRM
            VARIANT::from(WD_EXPORT_CREATE_HEADING_BOOKMARKS), // CreateBookmarks = 1
            VARIANT::from(false),                              // DocStructureTags
            VARIANT::from(false),                              // BitmapMissingFonts
            VARIANT::from(false),                              // UseISO19005_1
        ];
        let export_res = disp_call(guard.0.clone(), "ExportAsFixedFormat", &export_args);
        drop(guard);
        export_res?;

        let meta = fs::metadata(out_tmp_pdf)
            .map_err(|e| format!("Word 未生成输出 PDF: {e}"))?;
        if !meta.is_file() || meta.len() < MIN_PDF_BYTES {
            return Err("Word 输出的 PDF 文件无效".to_string());
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        if let Some(app) = self.app.take() {
            let _ = disp_call(app, "Quit", &[VARIANT::from(WD_DO_NOT_SAVE_CHANGES)]);
        }
        if let Some(child) = self.child.take() {
            child.wait_exit(400);
            drop(child);
        }
        // Dropping JobGuard with KILL_ON_JOB_CLOSE guarantees zero lingering WINWORD.EXE.
        self._job.take();
    }
}

impl Drop for WordEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------------------------
// Clean windowless PowerPoint COM automation session (zero visible window, zero focus steal).

struct PowerPointSession {
    app: Option<IDispatch>,
    /// True only when no user `POWERPNT.EXE` was running in this session before we connected,
    /// so idle/drop may call `Quit()` without ever touching a user's open PowerPoint.
    owned_by_us: bool,
    /// Unambiguous PID of the `POWERPNT.EXE` process spawned by our `CoCreateInstance` call.
    tracked_pid: Option<u32>,
    /// Best-effort Job Object attached to `tracked_pid`; `KILL_ON_JOB_CLOSE` stays disarmed while
    /// idle and is armed ONLY during active `convert()` calls when `tracked_pid` has zero visible
    /// top-level windows, preventing both zombie processes on timeout and accidental user kills.
    job: Option<JobGuard>,
}

impl PowerPointSession {
    fn start() -> Result<Self, String> {
        let clsid = unsafe { CLSIDFromProgID(w!("PowerPoint.Application")) }
            .map_err(|_| "未检测到 Microsoft PowerPoint 组件".to_string())?;

        // Snapshot existing POWERPNT.EXE PIDs before connecting so we never quit or disrupt an
        // interactive PowerPoint session and can unambiguously track a self-spawned PID.
        let before_pids = list_process_pids("POWERPNT.EXE");
        let already_running = !before_pids.is_empty()
            || unsafe {
                let mut existing: Option<IUnknown> = None;
                GetActiveObject(&clsid, None, &mut existing).is_ok()
            };

        let app = if already_running {
            match try_get_active_object(&clsid) {
                Some(disp) => disp,
                None => unsafe {
                    CoCreateInstance::<_, IDispatch>(&clsid, None, CLSCTX_LOCAL_SERVER)
                }
                .map_err(|e| format!("连接 PowerPoint 自动化服务失败: {e}"))?,
            }
        } else {
            unsafe { CoCreateInstance::<_, IDispatch>(&clsid, None, CLSCTX_LOCAL_SERVER) }
                .map_err(|e| format!("启动 PowerPoint 自动化服务失败: {e}"))?
        };

        let owned_by_us = !already_running;
        // Identify the newly created POWERPNT.EXE PID only when a single unambiguous PID appeared.
        let tracked_pid = if owned_by_us {
            let new_pids: Vec<u32> = list_process_pids("POWERPNT.EXE")
                .into_iter()
                .filter(|p| !before_pids.contains(p))
                .collect();
            (new_pids.len() == 1).then_some(new_pids[0])
        } else {
            None
        };

        // Best-effort attach our self-spawned POWERPNT.EXE to a JobGuard (initially disarmed so
        // an idle or user-adopted PowerPoint is never killed; armed strictly during `convert()`).
        let mut job = None;
        if let Some(pid) = tracked_pid {
            if let Ok(hproc) = unsafe {
                OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid)
            } {
                if let Ok(j) = JobGuard::create_kill_on_close() {
                    if j.set_kill_on_close(false).is_ok() && j.assign(hproc).is_ok() {
                        job = Some(j);
                    }
                }
                unsafe {
                    let _ = CloseHandle(hproc);
                }
            }
        }

        // Do NOT permanently mutate global DisplayAlerts / AutomationSecurity here: PowerPoint
        // is single-instance and the user may open a deck while we idle. `convert()` applies and
        // unconditionally restores those flags via RAII guard for every conversion.
        Ok(PowerPointSession { app: Some(app), owned_by_us, tracked_pid, job })
    }

    fn is_alive(&self) -> bool {
        if self.app.is_none() {
            return false;
        }
        match self.tracked_pid {
            Some(pid) => list_process_pids("POWERPNT.EXE").contains(&pid),
            None => is_process_running("POWERPNT.EXE"),
        }
    }

    fn convert(&self, temp_in: &Path, out_tmp_pdf: &Path) -> Result<(), String> {
        let app = self.app.as_ref().ok_or_else(|| "PowerPoint 会话未就绪".to_string())?;

        struct PptJobArmGuard<'a> {
            job: &'a JobGuard,
        }
        impl Drop for PptJobArmGuard<'_> {
            fn drop(&mut self) {
                let _ = self.job.set_kill_on_close(false);
            }
        }
        // Arm KILL_ON_JOB_CLOSE strictly for this conversion call (only when owned_by_us and
        // our tracked PID currently has zero visible top-level windows), so if the broker kills
        // this worker on timeout, the hung headless POWERPNT.EXE is terminated immediately.
        let _job_arm = if self.owned_by_us
            && self.tracked_pid.is_some_and(|pid| !pid_has_visible_top_level_window(pid))
        {
            self.job
                .as_ref()
                .filter(|j| j.set_kill_on_close(true).is_ok())
                .map(|j| PptJobArmGuard { job: j })
        } else {
            None
        };

        struct PptAppStateGuard<'a> {
            app: &'a IDispatch,
            restore_security: Option<VARIANT>,
            restore_alerts: Option<VARIANT>,
        }
        impl Drop for PptAppStateGuard<'_> {
            fn drop(&mut self) {
                if let Some(prev) = self.restore_security.take() {
                    let _ = disp_put(self.app, "AutomationSecurity", prev);
                }
                if let Some(prev) = self.restore_alerts.take() {
                    let _ = disp_put(self.app, "DisplayAlerts", prev);
                }
            }
        }

        // Disable macros and alert popups strictly during this conversion and unconditionally
        // restore prior values on scope exit, even when `owned_by_us == true`, so if the user
        // opens a `.pptx` during idle lifetime PowerPoint keeps normal alerts & security.
        let restore_security = disp_get(app, "AutomationSecurity").ok();
        let restore_alerts = disp_get(app, "DisplayAlerts").ok();
        let _ = disp_put(
            app,
            "AutomationSecurity",
            VARIANT::from(MSO_AUTOMATION_SECURITY_FORCE_DISABLE),
        );
        let _ = disp_put(app, "DisplayAlerts", VARIANT::from(PP_ALERTS_NONE));
        let _state_guard = PptAppStateGuard { app, restore_security, restore_alerts };

        let pres_coll_var = disp_get(app, "Presentations")?;
        let pres_coll = unsafe { variant_to_dispatch(&pres_coll_var)? };

        let in_str = temp_in.to_string_lossy();
        let out_str = out_tmp_pdf.to_string_lossy();

        // Presentations.Open(FileName, ReadOnly = msoTrue (-1), Untitled = msoFalse (0),
        //   WithWindow = msoFalse (0)) — opens completely invisibly with zero focus steal.
        let open_args = [
            VARIANT::from(in_str.as_ref()),
            VARIANT::from(MSO_TRUE),
            VARIANT::from(MSO_FALSE),
            VARIANT::from(MSO_FALSE),
        ];
        let pres_var = disp_call(pres_coll, "Open", &open_args)?;
        let pres = unsafe { variant_to_dispatch(&pres_var)? };

        struct PresCloseGuard(IDispatch);
        impl Drop for PresCloseGuard {
            fn drop(&mut self) {
                let _ = disp_put(&self.0, "Saved", VARIANT::from(MSO_TRUE));
                let _ = disp_call(self.0.clone(), "Close", &[]);
            }
        }
        let guard = PresCloseGuard(pres);

        // Prefer Presentation.ExportAsFixedFormat with PrintHiddenSlides = msoTrue (-1) so
        // exported PDF page count matches native slides; fall back to SaveAs(ppSaveAsPDF) if
        // ExportAsFixedFormat fails.
        let export_args = [
            VARIANT::from(out_str.as_ref()),
            VARIANT::from(PP_FIXED_FORMAT_TYPE_PDF),
            VARIANT::from(PP_FIXED_FORMAT_INTENT_SCREEN),
            VARIANT::from(MSO_FALSE),
            VARIANT::from(PP_PRINT_HANDOUT_VERTICAL_FIRST),
            VARIANT::from(PP_PRINT_OUTPUT_SLIDES),
            VARIANT::from(MSO_TRUE),
        ];
        let save_res = disp_call(guard.0.clone(), "ExportAsFixedFormat", &export_args).or_else(|_| {
            let _ = fs::remove_file(out_tmp_pdf);
            let save_args = [VARIANT::from(out_str.as_ref()), VARIANT::from(PP_SAVE_AS_PDF)];
            disp_call(guard.0.clone(), "SaveAs", &save_args)
        });
        drop(guard);
        save_res?;

        let meta = fs::metadata(out_tmp_pdf)
            .map_err(|e| format!("PowerPoint 未生成输出 PDF: {e}"))?;
        if !meta.is_file() || meta.len() < MIN_PDF_BYTES {
            return Err("PowerPoint 输出的 PDF 文件无效".to_string());
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        if let Some(j) = self.job.as_ref() {
            let _ = j.set_kill_on_close(false);
        }
        let tracked_pid = self.tracked_pid.take();
        let owned = self.owned_by_us;
        self.owned_by_us = false;
        let mut quit_attempted = false;
        if let Some(app) = self.app.take() {
            let no_visible = tracked_pid.is_none_or(|pid| !pid_has_visible_top_level_window(pid));
            if owned && no_visible && can_safely_quit_powerpoint(&app) {
                let _ = disp_call(app, "Quit", &[]);
                quit_attempted = true;
            }
        }
        // Only terminate our tracked PID if we owned it, confirmed safe quit, it did not exit
        // promptly, AND it still has zero visible top-level windows.
        if owned && quit_attempted {
            if let Some(pid) = tracked_pid {
                if list_process_pids("POWERPNT.EXE").contains(&pid) {
                    if let Ok(hproc) = unsafe {
                        OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid)
                    } {
                        let exited = unsafe { WaitForSingleObject(hproc, 400) != WAIT_TIMEOUT };
                        if !exited && !pid_has_visible_top_level_window(pid) {
                            unsafe {
                                let _ = TerminateProcess(hproc, 1);
                            }
                        }
                        unsafe {
                            let _ = CloseHandle(hproc);
                        }
                    }
                }
            }
        }
        self.job.take();
    }
}

impl Drop for PowerPointSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Fail-closed check: returns `true` ONLY when BOTH `Visible == msoFalse` (0) AND
/// `Presentations.Count == 0` are positively confirmed. Any COM or conversion error returns
/// `false` so we never quit a busy or user-adopted PowerPoint instance.
fn can_safely_quit_powerpoint(app: &IDispatch) -> bool {
    let Ok(vis_var) = disp_get(app, "Visible") else {
        return false;
    };
    let Ok(vis) = i32::try_from(&vis_var) else {
        return false;
    };
    if vis != MSO_FALSE {
        return false;
    }
    let Ok(coll_var) = disp_get(app, "Presentations") else {
        return false;
    };
    let Ok(coll) = (unsafe { variant_to_dispatch(&coll_var) }) else {
        return false;
    };
    let Ok(cnt_var) = disp_get(&coll, "Count") else {
        return false;
    };
    let Ok(cnt) = i32::try_from(&cnt_var) else {
        return false;
    };
    cnt == 0
}

struct VisibleWinSearch {
    target_pid: u32,
    found: bool,
}

unsafe extern "system" fn enum_visible_win_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut VisibleWinSearch);
    let mut owner_pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut owner_pid));
    if owner_pid == state.target_pid && IsWindowVisible(hwnd).as_bool() {
        state.found = true;
        return BOOL(0);
    }
    TRUE
}

fn pid_has_visible_top_level_window(pid: u32) -> bool {
    let mut search = VisibleWinSearch { target_pid: pid, found: false };
    unsafe {
        let _ = EnumWindows(
            Some(enum_visible_win_proc),
            LPARAM(std::ptr::from_mut(&mut search) as isize),
        );
    }
    search.found
}

/// Lists all PIDs of processes named `exe_name` (ASCII, case-insensitive) running in the
/// current user session.
fn list_process_pids(exe_name: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return pids;
        };
        struct SnapshotGuard(HANDLE);
        impl Drop for SnapshotGuard {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    unsafe {
                        let _ = CloseHandle(self.0);
                    }
                }
            }
        }
        let _guard = SnapshotGuard(snapshot);

        let mut our_session = 0u32;
        let has_our_session =
            ProcessIdToSessionId(GetCurrentProcessId(), &mut our_session).is_ok();

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_err() {
            return pids;
        }
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&u| u == 0)
                .unwrap_or(entry.szExeFile.len());
            if wide_eq_ascii_ignore_case(&entry.szExeFile[..len], exe_name) {
                if !has_our_session {
                    pids.push(entry.th32ProcessID);
                } else {
                    let mut proc_session = 0u32;
                    if ProcessIdToSessionId(entry.th32ProcessID, &mut proc_session).is_err()
                        || proc_session == our_session
                    {
                        pids.push(entry.th32ProcessID);
                    }
                }
            }
            if Process32NextW(snapshot, &mut entry).is_err() {
                break;
            }
        }
    }
    pids
}

/// Returns true if a process named `exe_name` (ASCII, case-insensitive) is currently running
/// in the current user session.
fn is_process_running(exe_name: &str) -> bool {
    !list_process_pids(exe_name).is_empty()
}

/// Deterministically binds to our pre-spawned `JobGuard`-owned `WINWORD.EXE` child process
/// without ever calling `CoCreateInstance` (which would launch a second plugin-heavy Word
/// outside `JobGuard`).
fn connect_child_word(
    clsid: &GUID,
    child: &ChildProcess,
    user_word_running: bool,
) -> Result<IDispatch, String> {
    let idle_res = unsafe { WaitForInputIdle(child.process, CHILD_WAIT_INPUT_IDLE_MS) };
    if !child.is_running() {
        return Err("Word 后台进程启动后提前退出".to_string());
    }

    let poll_budget = if idle_res == WAIT_TIMEOUT.0 {
        CHILD_BIND_GRACE_AFTER_IDLE_TIMEOUT
    } else {
        CHILD_BIND_TIMEOUT
    };
    let poll_deadline = Instant::now() + poll_budget;
    let child_handles = [child.process];

    loop {
        if !child.is_running() {
            return Err("Word 后台进程启动后提前退出".to_string());
        }

        // 1. Primary deterministic path: bind to our exact child PID via OpusApp / _WwG
        //    `AccessibleObjectFromWindow(..., OBJID_NATIVEOM)`. Works even when the user
        //    already has an interactive Word window open.
        if let Some(app) = try_bind_child_window(child.pid) {
            return Ok(app);
        }

        // 2. When no pre-existing user Word was in the ROT and `/n` launched our child
        //    without a `_WwG` document pane, bind to our child's ROT entry if published.
        if !user_word_running {
            if let Some(app) = try_get_active_object(clsid) {
                return Ok(app);
            }
        }

        let now = Instant::now();
        if now >= poll_deadline {
            return Err("等待 Word 后台进程就绪超时".to_string());
        }
        let step_until = (now + CHILD_BIND_POLL_INTERVAL).min(poll_deadline);
        wait_and_pump_until(&child_handles, step_until);
    }
}

fn try_get_active_object(clsid: &GUID) -> Option<IDispatch> {
    let mut unk: Option<IUnknown> = None;
    if unsafe { GetActiveObject(clsid, None, &mut unk) }.is_ok() {
        if let Some(u) = unk {
            if let Ok(disp) = u.cast::<IDispatch>() {
                return Some(disp);
            }
        }
    }
    None
}

struct OpusSearch {
    target_pid: u32,
    opus_hwnds: Vec<HWND>,
}

unsafe extern "system" fn enum_opus_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut OpusSearch);
    let mut owner_pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut owner_pid));
    if owner_pid == state.target_pid && window_class_eq_ascii(hwnd, "OpusApp") {
        state.opus_hwnds.push(hwnd);
    }
    TRUE
}

struct ChildWwgSearch {
    wwg_hwnds: Vec<HWND>,
}

unsafe extern "system" fn enum_wwg_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut ChildWwgSearch);
    if window_class_eq_ascii(hwnd, "_WwG") {
        state.wwg_hwnds.push(hwnd);
    }
    TRUE
}

fn wide_eq_ascii_ignore_case(slice: &[u16], expected: &str) -> bool {
    slice.len() == expected.len()
        && slice
            .iter()
            .zip(expected.bytes())
            .all(|(&w, b)| w <= 0x7F && (w as u8).eq_ignore_ascii_case(&b))
}

fn window_class_eq_ascii(hwnd: HWND, expected: &str) -> bool {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let slice = &buf[..(len as usize).min(buf.len())];
    wide_eq_ascii_ignore_case(slice, expected)
}

fn find_child_opus_windows(pid: u32) -> Vec<HWND> {
    let mut search = OpusSearch { target_pid: pid, opus_hwnds: Vec::new() };
    unsafe {
        let _ = EnumWindows(
            Some(enum_opus_proc),
            LPARAM(std::ptr::from_mut(&mut search) as isize),
        );
    }
    search.opus_hwnds
}

/// Keeps our child Word's `OpusApp` window hidden (`SW_HIDE`) so it never steals focus.
fn hide_child_word_windows(pid: u32) {
    for opus in find_child_opus_windows(pid) {
        unsafe {
            if IsWindowVisible(opus).as_bool() {
                let _ = ShowWindow(opus, SW_HIDE);
            }
        }
    }
}

fn try_bind_child_window(pid: u32) -> Option<IDispatch> {
    let opus_hwnds = find_child_opus_windows(pid);
    for opus in opus_hwnds {
        unsafe {
            if IsWindowVisible(opus).as_bool() {
                let _ = ShowWindow(opus, SW_HIDE);
            }
        }
        // Prefer child `_WwG` panes (Word's primary OBJID_NATIVEOM host -> Window -> Application).
        let mut child_search = ChildWwgSearch { wwg_hwnds: Vec::new() };
        unsafe {
            let _ = EnumChildWindows(
                opus,
                Some(enum_wwg_proc),
                LPARAM(std::ptr::from_mut(&mut child_search) as isize),
            );
        }
        for wwg in child_search.wwg_hwnds {
            if let Some(app) = try_accessible_native_om(wwg) {
                return Some(app);
            }
        }
        // Also try `OpusApp` directly in case it exposes `Window` or `Application`.
        if let Some(app) = try_accessible_native_om(opus) {
            return Some(app);
        }
    }
    None
}

fn try_accessible_native_om(hwnd: HWND) -> Option<IDispatch> {
    let mut raw: *mut c_void = std::ptr::null_mut();
    let res = unsafe {
        AccessibleObjectFromWindow(hwnd, OBJID_NATIVEOM.0 as u32, &IDispatch::IID, &mut raw)
    };
    if res.is_err() || raw.is_null() {
        return None;
    }
    // SAFETY: AccessibleObjectFromWindow succeeded with IID_IDispatch and transferred an
    // owned reference (refcount >= 1) into `raw`.
    let disp = unsafe { IDispatch::from_raw(raw) };
    dispatch_to_application(disp)
}

/// Resolves a COM `IDispatch` returned by `OBJID_NATIVEOM` (either `Word.Window` or
/// `Word.Application`) to `Word.Application`.
fn dispatch_to_application(disp: IDispatch) -> Option<IDispatch> {
    // Both `Word.Window` and `Word.Application` expose `.Application` -> `Word.Application`.
    if let Ok(app_var) = disp_get(&disp, "Application") {
        if let Ok(app_disp) = unsafe { variant_to_dispatch(&app_var) } {
            return Some(app_disp);
        }
    }
    // If `OpusApp` directly returned `Word.Application` and `.Application` lookup failed,
    // verify it exposes `Documents` before accepting it.
    if get_dispid(&disp, "Documents").is_ok() {
        return Some(disp);
    }
    None
}

fn configure_word_app(app: &IDispatch) {
    let _ = disp_put(app, "Visible", VARIANT::from(false));
    let _ = disp_put(app, "DisplayAlerts", VARIANT::from(WD_ALERTS_NONE));
    let _ = disp_put(app, "ScreenUpdating", VARIANT::from(false));
    let _ = disp_put(
        app,
        "AutomationSecurity",
        VARIANT::from(MSO_AUTOMATION_SECURITY_FORCE_DISABLE),
    );
    if let Ok(opts_var) = disp_get(app, "Options") {
        if let Ok(opts) = unsafe { variant_to_dispatch(&opts_var) } {
            let _ = disp_put(&opts, "CheckSpellingAsYouType", VARIANT::from(false));
            let _ = disp_put(&opts, "CheckGrammarAsYouType", VARIANT::from(false));
        }
    }
}

/// Spawns `WINWORD.EXE /Automation /Embedding /q /n /a` hidden inside `job`.
fn spawn_clean_word(exe: &Path, job: &JobGuard) -> Option<ChildProcess> {
    let app_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut cmd_w: Vec<u16> = Vec::new();
    cmd_w.push(b'"' as u16);
    cmd_w.extend(exe.as_os_str().encode_wide());
    cmd_w.push(b'"' as u16);
    cmd_w.extend(OsStr::new(" /Automation /Embedding /q /n /a").encode_wide());
    cmd_w.push(0);

    let mut si = STARTUPINFOW::default();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_HIDE.0 as u16;

    let mut pi = PROCESS_INFORMATION::default();
    let created = unsafe {
        CreateProcessW(
            PCWSTR(app_w.as_ptr()),
            PWSTR(cmd_w.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_SUSPENDED | CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
    };
    if created.is_err() {
        return None;
    }

    if job.assign(pi.hProcess).is_err() {
        unsafe {
            let _ = TerminateProcess(pi.hProcess, 1);
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
        }
        return None;
    }

    unsafe {
        let _ = ResumeThread(pi.hThread);
        let _ = CloseHandle(pi.hThread);
    }
    Some(ChildProcess { process: pi.hProcess, pid: pi.dwProcessId })
}

// ---------------------------------------------------------------------------------------------
// Locating WINWORD.EXE.

fn find_winword_exe() -> Option<PathBuf> {
    const SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\Winword.exe";
    for (root, view) in [
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_32KEY),
        (HKEY_CURRENT_USER, KEY_READ),
    ] {
        if let Some(raw) = read_reg_default_string(root, SUBKEY, view) {
            let cleaned = raw.trim().trim_matches('"');
            let path = PathBuf::from(cleaned);
            if path.is_file() {
                return Some(path);
            }
        }
    }

    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        let Some(base) = std::env::var_os(env_key).map(PathBuf::from) else { continue };
        for rel in [
            r"Microsoft Office\root\Office16\WINWORD.EXE",
            r"Microsoft Office\Office16\WINWORD.EXE",
            r"Microsoft Office\root\Office15\WINWORD.EXE",
            r"Microsoft Office\Office15\WINWORD.EXE",
        ] {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn read_reg_default_string(root: HKEY, subkey: &str, sam: REG_SAM_FLAGS) -> Option<String> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
    let mut hkey = HKEY::default();
    if unsafe { RegOpenKeyExW(root, PCWSTR(subkey_w.as_ptr()), 0, sam, &mut hkey) } != ERROR_SUCCESS {
        return None;
    }
    let result = query_reg_string(hkey);
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    result
}

fn query_reg_string(hkey: HKEY) -> Option<String> {
    let mut ty = REG_VALUE_TYPE::default();
    let mut bytes = 0u32;
    let err = unsafe {
        RegQueryValueExW(hkey, PCWSTR::null(), None, Some(&mut ty), None, Some(&mut bytes))
    };
    if err != ERROR_SUCCESS || bytes < 2 || bytes > 65_536 {
        return None;
    }
    if ty != REG_SZ && ty != REG_EXPAND_SZ {
        return None;
    }
    let mut buf = vec![0u8; bytes as usize];
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR::null(),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut bytes),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let valid = (bytes as usize).min(buf.len()) & !1;
    let mut units: Vec<u16> = buf[..valid]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if let Some(nul) = units.iter().position(|&u| u == 0) {
        units.truncate(nul);
    }
    let text = String::from_utf16_lossy(&units);
    Some(if ty == REG_EXPAND_SZ { expand_env_vars(&text) } else { text })
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty() {
                if let Ok(val) = std::env::var(var) {
                    out.push_str(&val);
                    rest = &after[end + 1..];
                    continue;
                }
            }
            out.push('%');
            out.push_str(var);
            out.push('%');
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------------------------
// Minimal IDispatch automation helpers (zero extra crates).

fn missing_arg() -> VARIANT {
    unsafe {
        let mut raw: windows_core::imp::VARIANT = std::mem::zeroed();
        raw.Anonymous.Anonymous.vt = VT_ERROR.0;
        raw.Anonymous.Anonymous.Anonymous.scode = DISP_E_PARAMNOTFOUND.0;
        VARIANT::from_raw(raw)
    }
}

unsafe fn variant_to_dispatch(v: &VARIANT) -> Result<IDispatch, String> {
    let raw = v.as_raw();
    let vt = raw.Anonymous.Anonymous.vt;
    if vt == VT_DISPATCH.0 {
        let ptr = raw.Anonymous.Anonymous.Anonymous.pdispVal;
        IDispatch::from_raw_borrowed(&ptr)
            .cloned()
            .ok_or_else(|| "COM 返回空的 IDispatch".to_string())
    } else if vt == VT_UNKNOWN.0 {
        let unk = IUnknown::try_from(v).map_err(|e| e.to_string())?;
        unk.cast::<IDispatch>().map_err(|e| e.to_string())
    } else {
        Err(format!("COM 返回非预期类型 vt={vt}"))
    }
}

fn get_dispid(disp: &IDispatch, name: &str) -> Result<i32, String> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let names = [PCWSTR(wide.as_ptr())];
    let mut dispid = 0i32;
    let iid_null = GUID::zeroed();
    unsafe {
        disp.GetIDsOfNames(&iid_null, names.as_ptr(), 1, 0, &mut dispid)
            .map_err(|e| format!("查询 COM 成员 {name} 失败: {e}"))?;
    }
    Ok(dispid)
}

fn disp_get(disp: &IDispatch, name: &str) -> Result<VARIANT, String> {
    let dispid = get_dispid(disp, name)?;
    invoke_raw(disp, name, dispid, DISPATCH_PROPERTYGET, &mut [], &mut [])
}

fn disp_put(disp: &IDispatch, name: &str, value: VARIANT) -> Result<(), String> {
    let dispid = get_dispid(disp, name)?;
    let mut args = [value];
    let mut named = [DISPID_PROPERTYPUT];
    let _ = invoke_raw(disp, name, dispid, DISPATCH_PROPERTYPUT, &mut args, &mut named)?;
    Ok(())
}

fn disp_call(disp: IDispatch, name: &str, args_forward: &[VARIANT]) -> Result<VARIANT, String> {
    let dispid = get_dispid(&disp, name)?;
    // IDispatch::Invoke expects positional arguments in reverse order.
    let mut reversed: Vec<VARIANT> = args_forward.iter().rev().cloned().collect();
    invoke_raw(&disp, name, dispid, DISPATCH_METHOD, &mut reversed, &mut [])
}

fn invoke_raw(
    disp: &IDispatch,
    name: &str,
    dispid: i32,
    flags: DISPATCH_FLAGS,
    args: &mut [VARIANT],
    named: &mut [i32],
) -> Result<VARIANT, String> {
    let params = DISPPARAMS {
        rgvarg: if args.is_empty() { std::ptr::null_mut() } else { args.as_mut_ptr() },
        rgdispidNamedArgs: if named.is_empty() { std::ptr::null_mut() } else { named.as_mut_ptr() },
        cArgs: args.len() as u32,
        cNamedArgs: named.len() as u32,
    };
    let mut result = VARIANT::default();
    let mut excep = EXCEPINFO::default();
    let mut arg_err = 0u32;
    let iid_null = GUID::zeroed();
    let res = unsafe {
        disp.Invoke(
            dispid,
            &iid_null,
            0,
            flags,
            &params,
            Some(&mut result),
            Some(&mut excep),
            Some(&mut arg_err),
        )
    };
    let excep_desc = take_excep_description(&mut excep);
    match res {
        Ok(()) => Ok(result),
        Err(e) => {
            if let Some(desc) = excep_desc {
                Err(format!("调用 Office.{name} 失败: {desc} ({e})"))
            } else {
                Err(format!("调用 Office.{name} 失败: {e} (arg={arg_err})"))
            }
        }
    }
}

fn take_excep_description(excep: &mut EXCEPINFO) -> Option<String> {
    let desc = if !excep.bstrDescription.is_empty() {
        Some(excep.bstrDescription.to_string())
    } else {
        None
    };
    unsafe {
        ManuallyDrop::drop(&mut excep.bstrSource);
        ManuallyDrop::drop(&mut excep.bstrDescription);
        ManuallyDrop::drop(&mut excep.bstrHelpFile);
    }
    desc
}

// ---------------------------------------------------------------------------------------------
// Unit tests.

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("qview_word_worker_{tag}_{pid}_{seq}"));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn fnv1a_key_changes_with_path_size_and_mtime() {
        let k1 = fnv1a_128_hex(br"c:\docs\a.docx", 100, 123456);
        let k2 = fnv1a_128_hex(br"c:\docs\a.docx", 100, 123456);
        let k3 = fnv1a_128_hex(br"c:\docs\a.docx", 101, 123456);
        let k4 = fnv1a_128_hex(br"c:\docs\a.docx", 100, 123457);
        let k5 = fnv1a_128_hex(br"c:\docs\b.docx", 100, 123456);
        assert_eq!(k1.len(), 32);
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        assert_ne!(k1, k5);
    }

    #[test]
    fn cached_pdf_lookup_and_lru_eviction() {
        let dir = temp_test_dir("cache");
        let src = dir.join("sample.docx");
        fs::write(&src, b"dummy docx bytes").unwrap();

        // Miss before PDF exists.
        assert!(cached_pdf_in(&dir, &src).is_none());

        let key = cache_key(&src).unwrap();
        let pdf = dir.join(format!("{key}.pdf"));
        // Too-small/corrupt PDF rejected.
        fs::write(&pdf, b"tiny").unwrap();
        assert!(cached_pdf_in(&dir, &src).is_none());

        // Valid-size PDF hits cache.
        fs::write(&pdf, b"%PDF-1.7\n0123456789\n%%EOF\n").unwrap();
        assert_eq!(cached_pdf_in(&dir, &src), Some(pdf.clone()));

        // Create older big files and verify LRU eviction respects `keep`.
        let old1 = dir.join("00000000000000000000000000000001.pdf");
        let old2 = dir.join("00000000000000000000000000000002.pdf");
        fs::write(&old1, vec![b'a'; 100]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&old2, vec![b'b'; 100]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&pdf, vec![b'c'; 60]).unwrap();

        evict_cache_lru(&dir, &pdf, 120);
        assert!(pdf.exists(), "kept newest file must survive");
        assert!(!old1.exists(), "oldest file must be evicted");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_object_and_missing_arg_construct_cleanly() {
        let job = JobGuard::create_kill_on_close().expect("JobObject creation");
        job.set_kill_on_close(false).expect("disarm KILL_ON_JOB_CLOSE");
        job.set_kill_on_close(true).expect("re-arm KILL_ON_JOB_CLOSE");
        job.set_kill_on_close(false).expect("disarm again");
        drop(job);
        let m = missing_arg();
        assert_eq!(unsafe { m.as_raw().Anonymous.Anonymous.vt }, VT_ERROR.0);
        assert_eq!(unsafe { m.as_raw().Anonymous.Anonymous.Anonymous.scode }, DISP_E_PARAMNOTFOUND.0);
        assert_eq!(sanitize_line("line1\r\nline2\n"), "line1  line2");
    }

    #[test]
    fn copy_main_stream_strips_zone_identifier_ads() {
        let dir = temp_test_dir("motw_strip");
        let src = dir.join("downloaded.pptx");
        let dst = dir.join("clean.pptx");
        let payload = b"PK\x03\x04pptx-main-stream-payload";
        fs::write(&src, payload).unwrap();

        let src_ads = format!("{}:Zone.Identifier", src.display());
        let ads_created = fs::write(&src_ads, "[ZoneTransfer]\r\nZoneId=3\r\n").is_ok();

        copy_main_stream_without_ads(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), payload);
        if ads_created {
            let dst_ads = format!("{}:Zone.Identifier", dst.display());
            assert!(
                fs::read(&dst_ads).is_err(),
                "copied temp file must NOT preserve :Zone.Identifier MotW ADS"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extension_allowlist_and_reparse_validation() {
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;

        // Allowed Word OpenXML extensions (case-insensitive).
        assert_eq!(
            validated_office_extension(Path::new(r"C:\docs\a.docx")),
            Some((OfficeApp::Word, "docx"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\docs\a.DOCX")),
            Some((OfficeApp::Word, "docx"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\docs\a.DocM")),
            Some((OfficeApp::Word, "docm"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\docs\a.dotx")),
            Some((OfficeApp::Word, "dotx"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\docs\a.DOTM")),
            Some((OfficeApp::Word, "dotm"))
        );

        // Allowed PowerPoint OpenXML extensions (case-insensitive).
        assert_eq!(
            validated_office_extension(Path::new(r"C:\decks\slides.pptx")),
            Some((OfficeApp::PowerPoint, "pptx"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\decks\slides.PPTX")),
            Some((OfficeApp::PowerPoint, "pptx"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\decks\macro.pptm")),
            Some((OfficeApp::PowerPoint, "pptm"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\decks\show.ppsx")),
            Some((OfficeApp::PowerPoint, "ppsx"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\decks\show.PPSM")),
            Some((OfficeApp::PowerPoint, "ppsm"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\decks\tpl.potx")),
            Some((OfficeApp::PowerPoint, "potx"))
        );
        assert_eq!(
            validated_office_extension(Path::new(r"C:\decks\tpl.POTM")),
            Some((OfficeApp::PowerPoint, "potm"))
        );

        // Disallowed extensions, missing extensions, trailing punctuation, and NTFS ADS.
        for bad in [
            r"C:\docs\legacy.doc",
            r"C:\decks\legacy.ppt",
            r"C:\docs\notes.txt",
            r"C:\docs\rich.rtf",
            r"C:\docs\page.html",
            r"C:\docs\page.htm",
            r"C:\docs\doc.xml",
            r"C:\docs\doc.pdf",
            r"C:\docs\script.exe",
            r"C:\docs\noext",
            r"C:\docs\trail.docx.",
            r"C:\docs\space.docx ",
            r"C:\decks\trail.pptx.",
            r"C:\docs\evil.txt:fake.docx",
            r"C:\decks\evil.txt:fake.pptx",
        ] {
            assert_eq!(validated_office_extension(Path::new(bad)), None, "must reject {bad}");
        }

        // Reparse point attribute predicate.
        assert!(has_reparse_point_attr(FILE_ATTRIBUTE_REPARSE_POINT.0));
        assert!(has_reparse_point_attr(
            FILE_ATTRIBUTE_NORMAL.0 | FILE_ATTRIBUTE_REPARSE_POINT.0
        ));
        assert!(!has_reparse_point_attr(FILE_ATTRIBUTE_NORMAL.0));

        // End-to-end file validation and handle_request fail-fast before Office starts.
        let dir = temp_test_dir("validate");
        let good_word = dir.join("valid.DOCX");
        let good_ppt = dir.join("deck.PPTX");
        let disallowed = dir.join("disallowed.rtf");
        let sub_dir = dir.join("folder.docx");
        fs::write(&good_word, b"docx bytes").unwrap();
        fs::write(&good_ppt, b"pptx bytes").unwrap();
        fs::write(&disallowed, b"rtf bytes").unwrap();
        fs::create_dir_all(&sub_dir).unwrap();

        assert_eq!(validate_input_file(&good_word), Ok((OfficeApp::Word, "docx")));
        assert_eq!(validate_input_file(&good_ppt), Ok((OfficeApp::PowerPoint, "pptx")));
        assert!(validate_input_file(&disallowed).is_err());
        assert!(validate_input_file(&sub_dir).is_err());
        assert!(validate_input_file(&dir.join("missing.docx")).is_err());
        assert!(validate_input_file(&dir.join("missing.pptx")).is_err());

        let mut engines = OfficeEngines::default();
        assert!(handle_request(&disallowed, &mut engines).is_err());
        assert!(
            engines.word.is_none() && engines.powerpoint.is_none(),
            "disallowed extension must fail before starting Office"
        );

        // Test real symlink rejection when OS allows creating file symlinks.
        let link = dir.join("symlink.docx");
        if std::os::windows::fs::symlink_file(&good_word, &link).is_ok() {
            assert!(validate_input_file(&link).is_err());
            assert!(handle_request(&link, &mut engines).is_err());
            assert!(
                engines.word.is_none() && engines.powerpoint.is_none(),
                "symlink must fail before starting Office"
            );
        }

        // Encrypted OLE2-wrapped PPTX fails fast before starting PowerPoint COM.
        let encrypted_ppt = dir.join("encrypted.pptx");
        fs::write(&encrypted_ppt, OLE2_MAGIC).unwrap();
        assert!(starts_with_ole2_magic(&encrypted_ppt));
        assert!(!starts_with_ole2_magic(&good_ppt));
        assert!(convert_ppt_with_retry(&mut engines.powerpoint, &encrypted_ppt, &dir.join("out.pdf")).is_err());
        assert!(
            engines.powerpoint.is_none(),
            "encrypted pptx must fail before starting PowerPoint"
        );

        // Process helper sanity check (non-existent image must return false).
        assert!(!is_process_running("qview_nonexistent_process_999999.exe"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_pdf_hit_touches_mtime_for_true_lru() {
        let dir = temp_test_dir("lru_touch");
        let src_a = dir.join("a.docx");
        let src_b = dir.join("b.docx");
        fs::write(&src_a, b"document A content").unwrap();
        fs::write(&src_b, b"document B content").unwrap();

        let key_a = cache_key(&src_a).unwrap();
        let key_b = cache_key(&src_b).unwrap();
        let pdf_a = dir.join(format!("{key_a}.pdf"));
        let pdf_b = dir.join(format!("{key_b}.pdf"));
        let pdf_keep = dir.join("ffffffffffffffffffffffffffffffff.pdf");

        fs::write(&pdf_a, vec![b'a'; 80]).unwrap();
        fs::write(&pdf_b, vec![b'b'; 80]).unwrap();
        fs::write(&pdf_keep, vec![b'k'; 80]).unwrap();

        // Make `pdf_a` older than `pdf_b` initially (FIFO would evict `pdf_a`).
        let now = SystemTime::now();
        let t_old = now - Duration::from_secs(120);
        let t_mid = now - Duration::from_secs(60);
        fs::OpenOptions::new().write(true).open(&pdf_a).unwrap().set_modified(t_old).unwrap();
        fs::OpenOptions::new().write(true).open(&pdf_b).unwrap().set_modified(t_mid).unwrap();

        // Cache hit on `src_a` must touch `pdf_a`'s mtime so it becomes newer than `pdf_b`.
        assert_eq!(cached_pdf_in(&dir, &src_a), Some(pdf_a.clone()));
        let mtime_a = fs::metadata(&pdf_a).unwrap().modified().unwrap();
        let mtime_b = fs::metadata(&pdf_b).unwrap().modified().unwrap();
        assert!(mtime_a > mtime_b, "cache hit must refresh mtime for true LRU");

        // Total = 240 bytes, cap = 160 -> evict 1 file (`pdf_b`, now least recently used).
        evict_cache_lru(&dir, &pdf_keep, 160);
        assert!(pdf_keep.exists(), "kept file must survive");
        assert!(pdf_a.exists(), "recently hit file must survive true LRU eviction");
        assert!(!pdf_b.exists(), "least-recently-used file must be evicted");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn message_filter_vtable_behaves_per_com_contract() {
        use windows::Win32::System::Com::SERVERCALL_REJECTED;

        let raw = OleMessageFilter::new_raw();
        unsafe {
            let vtbl = &*(*(raw as *const *const MessageFilterVtbl));

            // QueryInterface for IUnknown and IMessageFilter succeeds and increments refcount.
            let mut out: *mut c_void = std::ptr::null_mut();
            assert_eq!((vtbl.query_interface)(raw, &IUnknown::IID, &mut out), S_OK);
            assert_eq!(out, raw);
            assert_eq!((vtbl.release)(out), 1);

            out = std::ptr::null_mut();
            assert_eq!((vtbl.query_interface)(raw, &IID_IMESSAGE_FILTER, &mut out), S_OK);
            assert_eq!(out, raw);
            assert_eq!((vtbl.release)(out), 1);

            // Unknown IID returns E_NOINTERFACE and clears out pointer; null ppv returns E_POINTER.
            let other = GUID::from_u128(0x1234_5678_1234_5678_1234_5678_1234_5678);
            assert_eq!((vtbl.query_interface)(raw, &other, &mut out), E_NOINTERFACE);
            assert!(out.is_null());
            assert_eq!((vtbl.query_interface)(raw, &IID_IMESSAGE_FILTER, std::ptr::null_mut()), E_POINTER);

            // IMessageFilter methods return expected COM values.
            assert_eq!(
                (vtbl.handle_incoming_call)(raw, 0, std::ptr::null_mut(), 0, std::ptr::null()),
                SERVERCALL_ISHANDLED.0 as u32
            );
            assert_eq!(
                (vtbl.retry_rejected_call)(raw, std::ptr::null_mut(), 0, SERVERCALL_RETRYLATER.0 as u32),
                COM_RETRY_LATER_DELAY_MS
            );
            assert_eq!(
                (vtbl.retry_rejected_call)(raw, std::ptr::null_mut(), 0, SERVERCALL_REJECTED.0 as u32),
                u32::MAX
            );
            assert_eq!(
                (vtbl.message_pending)(raw, std::ptr::null_mut(), 0, 0),
                PENDINGMSG_WAITDEFPROCESS.0 as u32
            );

            // Final release frees the filter cleanly.
            assert_eq!((vtbl.release)(raw), 0);
        }
    }
}
