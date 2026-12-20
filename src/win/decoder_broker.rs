//! Photo decoders for sandboxed Viewers, started by the Helper. A sandboxed Viewer may start
//! no process at all (so a file that takes it over can't either); when it needs a decoder it
//! makes the two pipes and asks the Helper, which starts `qlite.exe --decode-photo...` at low
//! integrity on those pipes and gives the Viewer a handle that can only end or wait for it.
//!
//! At most `MAX_RUNNING` decoders run at once, for all Viewers together.
//!
//! The Helper's end is a message-only window on a thread of its own, so a slow process start
//! never holds up the keyboard hook.

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex, Once, OnceLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use qlite::{
    documents::Bitmap,
    extensions::{self, MAX_EXT_EXTRACTED_BYTES, MAX_PLUGIN_OUTPUT_BYTES, MAX_PLUGIN_TIMEOUT_SECS},
    handover::{
        self, PluginConvertRequest, ShellIconRequest, WordPdfRequest, DECODER_BROKER_CLASS,
        PLUGIN_CONVERT_READY, PLUGIN_CONVERT_REQUEST, SHELL_ICON_REQUEST, SPAWN_DECODER,
        WORD_PDF_READY, WORD_PDF_REQUEST,
    },
    helper::intake::{self, Request},
    photo_pipe::{PhotoInput, Pipes, Process},
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{
            CloseHandle, DuplicateHandle, DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS,
            DUPLICATE_SAME_ACCESS, GENERIC_READ, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
            LRESULT, WAIT_TIMEOUT, WPARAM,
        },
        Storage::FileSystem::{
            GetFileType, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_TYPE_PIPE,
        },
        System::{
            DataExchange::COPYDATASTRUCT,
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
                JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            LibraryLoader::GetModuleHandleW,
            Memory::{
                CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE,
                PAGE_READWRITE,
            },
            Pipes::CreatePipe,
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, OpenProcess, TerminateProcess, WaitForSingleObject,
                PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            },
        },
        UI::WindowsAndMessaging::{
            ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowExW, GetMessageW,
            GetWindowThreadProcessId, RegisterClassW, SendMessageTimeoutW, TranslateMessage, HWND_MESSAGE, MSG,
            MSGFLT_ALLOW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COPYDATA, WNDCLASSW,
        },
    },
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

// ---- the Helper's end ---------------------------------------------------------------------

/// Starts the broker's thread and window. Called once by the Helper.
pub fn start() {
    let _ = std::thread::Builder::new().name("decoder-broker".into()).spawn(|| unsafe {
        let class = wide(DECODER_BROKER_CLASS);
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(h) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            hinst,
            None,
        ) else {
            return;
        };
        // Viewers are at low integrity: WM_COPYDATA from them is dropped unless allowed.
        let _ = ChangeWindowMessageFilterEx(h, WM_COPYDATA, MSGFLT_ALLOW, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        let Some((tag, data)) = (unsafe { super::instance::received(lparam) }) else { return LRESULT(0) };
        let data = data.map(|d| d.to_string_lossy().into_owned());
        let handle = match intake::read(intake::Window::DecoderBroker, tag, data.as_deref()) {
            Some(Request::SpawnDecoder(r)) => unsafe { serve(&r) },
            // Files for a Viewer in an AppContainer: on this thread too, so a slow share holds
            // up only the Viewer that asked (and decoders), never the keyboard hook.
            Some(Request::File(r)) => super::container::serve(&r),
            // Clean Word COM -> PDF conversion: validated synchronously, processed on a single
            // persistent latest-wins worker thread.
            Some(Request::WordPdf(req)) => {
                return LRESULT(dispatch_word_pdf(req) as isize);
            }
            // Trusted format-converter extension plugin: validated synchronously, executed on
            // a bounded worker thread inside a Kill-on-Close JobObject.
            Some(Request::PluginConvert(req)) => {
                return LRESULT(dispatch_plugin_convert(req) as isize);
            }
            // Native Windows Shell / UWP icon bitmap for a sandboxed Viewer, delivered via an
            // anonymous FILE_MAP_READ shared-memory section (zero disk writes).
            Some(Request::ShellIcon(req)) => unsafe { serve_shell_icon(&req) },
            _ => None,
        };
        return LRESULT(handle.unwrap_or(0));
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Whether the broker may copy handles out of `process`: a process other than the Helper,
/// at low integrity, running this same qlite.exe. A sandboxed Viewer sends the request, but
/// nothing says who sent it, so the process it names is checked instead. Copying handles
/// only out of low-integrity processes means a request can never take anything from the
/// Helper, the settings window or another normal-integrity process: what a low process gets
/// from another low one it could have opened itself.
unsafe fn may_take_from(process: HANDLE, pid: u32) -> bool {
    pid != GetCurrentProcessId()
        && super::sandbox::integrity(process).is_some_and(|level| level <= super::sandbox::LOW_LEVEL)
        && super::instance::same_exe(process)
}

/// Whether `handle` (now ours) is a pipe: the decoder is given nothing else.
unsafe fn is_pipe(handle: HANDLE) -> bool {
    GetFileType(handle) == FILE_TYPE_PIPE
}

/// Most decoders the broker keeps running at once, for all Viewers together. A Viewer uses
/// one at a time, or two while a document's pictures decode beside its main photo; each
/// decoder may take up to its own memory cap, so a Viewer taken over can't ask for dozens and
/// fill a shared host's memory.
const MAX_RUNNING: usize = 4;

/// The decoders started and maybe still running (process handles as numbers). Only the
/// broker's thread touches it.
static RUNNING: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());

/// Forgets decoders that have exited; whether there is room for one more.
unsafe fn room_for_one() -> bool {
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    running.retain(|&h| {
        let gone = WaitForSingleObject(HANDLE(h as *mut _), 0) != WAIT_TIMEOUT;
        if gone {
            let _ = CloseHandle(HANDLE(h as *mut _));
        }
        !gone
    });
    running.len() < MAX_RUNNING
}

/// Starts a decoder on the Viewer's pipe ends; the decoder's handle in the Viewer, or None.
unsafe fn serve(r: &qlite::handover::DecoderRequest) -> Option<isize> {
    if !room_for_one() {
        return None;
    }
    let viewer = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, r.pid).ok()?;
    let out = (|| {
        if !may_take_from(viewer, r.pid) {
            return None;
        }
        // Held while the inheritable copies below exist (see `low_spawn::spawn_lock`).
        let _spawning = super::low_spawn::spawn_lock();
        let me = GetCurrentProcess();
        let mut input = HANDLE::default();
        let mut output = HANDLE::default();
        DuplicateHandle(viewer, HANDLE(r.stdin as *mut _), me, &mut input, 0, true, DUPLICATE_SAME_ACCESS).ok()?;
        if DuplicateHandle(viewer, HANDLE(r.stdout as *mut _), me, &mut output, 0, true, DUPLICATE_SAME_ACCESS).is_err() {
            let _ = CloseHandle(input);
            return None;
        }
        if !is_pipe(input) || !is_pipe(output) {
            let _ = CloseHandle(input);
            let _ = CloseHandle(output);
            return None;
        }
        // A Viewer in an AppContainer gets a decoder in the container too, and sends it the
        // photo: one started by path, at plain low integrity, would read a file the Viewer
        // can't, and a decoder bug would lead out of the container.
        let contained = super::container::is_contained_process(viewer);
        if contained && r.path.is_some() {
            let _ = CloseHandle(input);
            let _ = CloseHandle(output);
            return None;
        }
        let exe = std::env::current_exe().ok();
        let mut args: Vec<&OsStr> = Vec::new();
        match &r.path {
            Some(path) => {
                args.push(OsStr::new("--decode-photo"));
                args.push(path.as_os_str());
            }
            None => args.push(OsStr::new("--decode-photo-stdin")),
        }
        let env = [(super::sandbox::DECODER_ENV, OsStr::new("1"))];
        let started = exe.ok_or_else(String::new).and_then(|exe| {
            if contained {
                super::container::start_decoder(&exe, &args, &env, (input, output))
            } else {
                super::low_spawn::start(&exe, &args, &env, Some((input, output)), None, true)
            }
        });
        let _ = CloseHandle(input);
        let _ = CloseHandle(output);
        let started = started.ok()?;
        // The Viewer's handle may only end the decoder and wait for it.
        let mut theirs = HANDLE::default();
        let given = DuplicateHandle(
            me,
            started.process,
            viewer,
            &mut theirs,
            (PROCESS_TERMINATE | PROCESS_SYNCHRONIZE).0,
            false,
            Default::default(),
        );
        if given.is_err() {
            let _ = TerminateProcess(started.process, 1);
        }
        // Kept until it has exited, to count it (see `room_for_one`).
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).push(started.process.0 as isize);
        given.ok().map(|()| theirs.0 as isize)
    })();
    let _ = CloseHandle(viewer);
    out
}

// ---- Word COM -> PDF background broker ----------------------------------------------------

/// Hard timeout for the first (cold-start) conversion of an Office app on a fresh worker.
const WORD_COLD_TIMEOUT: Duration = Duration::from_secs(25);
/// Hard timeout for subsequent (warm) conversions on an already-initialized worker.
const WORD_WARM_TIMEOUT: Duration = Duration::from_secs(15);

/// Persistent background `qview.exe --word-worker` process, respawned lazily if it exited
/// after its 5-minute idle timeout or was killed after timing out.
struct WordWorkerProc {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<io::Result<Option<String>>>,
    /// True once Word has completed a conversion in this worker process.
    warm_word: bool,
    /// True once PowerPoint has completed a conversion in this worker process.
    warm_ppt: bool,
}

static WORD_WORKER: Mutex<Option<WordWorkerProc>> = Mutex::new(None);

/// Pending Word PDF conversion request in the single-slot Latest-Wins queue.
struct PendingWordReq {
    req: WordPdfRequest,
    /// Synchronously duplicated anchor handle from the Viewer (`Some` whenever the Viewer is
    /// in an AppContainer or supplied a non-zero anchor).
    anchor: Option<File>,
    is_contained: bool,
}

/// Single-slot Latest-Wins queue: `(generation, latest_pending_request)`.
static WORD_QUEUE: Mutex<(u64, Option<PendingWordReq>)> = Mutex::new((0, None));
static WORD_QUEUE_CV: Condvar = Condvar::new();
static WORD_WORKER_THREAD: Once = Once::new();

/// RAII wrapper for Win32 HANDLEs inside the broker.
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

/// Strict extension allowlist for Office COM -> PDF conversion (Word + PowerPoint OpenXML;
/// rejects arbitrary file read oracles and alternate data streams).
fn is_allowed_office_ext(path: &Path) -> bool {
    let text = path.to_string_lossy();
    if text.get(2..).is_some_and(|rest| rest.contains(':')) {
        return false;
    }
    if path.file_name().is_some_and(|n| n.to_string_lossy().contains(':')) {
        return false;
    }
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "docx" | "docm" | "dotx" | "dotm" | "pptx" | "pptm" | "ppsx" | "ppsm" | "potx" | "potm"
        )
    })
}

fn is_ppt_ext(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "pptx" | "pptm" | "ppsx" | "ppsm" | "potx" | "potm"
        )
    })
}

fn spawn_word_worker() -> Result<WordWorkerProc, String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
    let _spawning = super::low_spawn::spawn_lock();
    let mut child = Command::new(exe)
        .arg("--word-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("无法启动 Word 转换进程: {e}"))?;
    let stdin = child.stdin.take().ok_or_else(|| "无法连接转换进程输入管道".to_string())?;
    let stdout = child.stdout.take().ok_or_else(|| "无法连接转换进程输出管道".to_string())?;
    let (tx, rx) = mpsc::channel();
    if std::thread::Builder::new()
        .name("word-worker-stdout".into())
        .stack_size(64 << 10)
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Ok(None));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        })
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err("无法启动 Word 转换输出读取线程".to_string());
    }
    Ok(WordWorkerProc { child, stdin, replies: rx, warm_word: false, warm_ppt: false })
}

fn kill_word_worker(mut dead: WordWorkerProc) {
    drop(dead.stdin);
    drop(dead.replies);
    let _ = dead.child.kill();
    let _ = dead.child.wait();
}

fn convert_via_worker(docx_path: &Path) -> Result<PathBuf, String> {
    let mut guard = WORD_WORKER.lock().unwrap_or_else(|e| e.into_inner());
    // Re-check cache after acquiring the worker lock in case a prior call populated it.
    if let Some(pdf) = super::word_worker::cached_pdf_path(docx_path) {
        return Ok(pdf);
    }
    for attempt in 0..2 {
        let alive = guard.as_mut().is_some_and(|w| matches!(w.child.try_wait(), Ok(None)));
        if !alive {
            if let Some(mut old) = guard.take() {
                drop(old.stdin);
                drop(old.replies);
                let _ = old.child.wait();
            }
            *guard = Some(spawn_word_worker()?);
        }
        let worker = guard.as_mut().expect("worker spawned above");
        let is_ppt = is_ppt_ext(docx_path);
        let timeout = if is_ppt {
            if worker.warm_ppt { WORD_WARM_TIMEOUT } else { WORD_COLD_TIMEOUT }
        } else if worker.warm_word {
            WORD_WARM_TIMEOUT
        } else {
            WORD_COLD_TIMEOUT
        };
        let req_line = format!("{}\n", docx_path.display());
        if worker.stdin.write_all(req_line.as_bytes()).is_err() || worker.stdin.flush().is_err() {
            if let Some(dead) = guard.take() {
                kill_word_worker(dead);
            }
            if attempt == 1 {
                return Err("向 Word 转换进程发送请求失败".to_string());
            }
            continue;
        }
        match worker.replies.recv_timeout(timeout) {
            Ok(Ok(Some(reply))) => {
                let line = reply.trim_matches(|c| c == '\r' || c == '\n');
                if let Some(pdf) = line.strip_prefix("OK|") {
                    let p = PathBuf::from(pdf.trim());
                    if !p.as_os_str().is_empty() {
                        if is_ppt {
                            worker.warm_ppt = true;
                        } else {
                            worker.warm_word = true;
                        }
                        return Ok(p);
                    }
                    return Err("Word 转换返回了空路径".to_string());
                }
                if let Some(reason) = line.strip_prefix("ERR|") {
                    return Err(reason.trim().to_string());
                }
                return Err("Word 转换返回了无效响应".to_string());
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(dead) = guard.take() {
                    kill_word_worker(dead);
                }
                if attempt == 1 {
                    return Err("Word 转换进程意外退出".to_string());
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Hard timeout: terminate the stuck word-worker (which tears down its JobObject
                // Office process) and clear WORD_WORKER so the next request spawns a fresh worker.
                if let Some(dead) = guard.take() {
                    kill_word_worker(dead);
                }
                return Err(format!("Office 转换超时（{} 秒），已终止后台进程", timeout.as_secs()));
            }
        }
    }
    Err("Word 转换失败".to_string())
}

fn hwnd_belongs_to(hwnd: HWND, pid: u32) -> bool {
    let mut owner_pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
    owner_pid == pid
}

fn is_stale_generation(generation: u64) -> bool {
    WORD_QUEUE.lock().unwrap_or_else(|e| e.into_inner()).0 != generation
}

fn notify_word_pdf_error(target_hwnd: HWND, req_path: &Path, reason: &str) {
    let err = handover::word_pdf_ready(0, reason, req_path);
    let _ = super::instance::send(target_hwnd, WORD_PDF_READY, Some(Path::new(&err)));
}

fn word_worker_loop() {
    loop {
        let (generation, pending) = {
            let mut guard = WORD_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            while guard.1.is_none() {
                guard = WORD_QUEUE_CV.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            let generation = guard.0;
            let item = guard.1.take().expect("checked above");
            (generation, item)
        };
        process_word_pdf(generation, pending);
    }
}

/// Shared Helper-side source-path authorization for `process_word_pdf` and
/// `process_plugin_convert`:
/// 1. Rejects `AC\Temp` / `LocalLow` paths (`is_untrusted_temp_path`) even when an AppContainer
///    Viewer creates a file there and passes a real handle.
/// 2. When non-AppContainer (`anchor` is `None`), checks `is_authorized_viewer_path(req_path)`
///    BEFORE touching the filesystem (prevents unauthenticated Low-Integrity UNC NTLM coercion).
/// 3. Verifies non-reparse regular disk file via `verify_anchor_file` / `verify_plain_file`.
/// 4. Requires `!is_untrusted_temp_path(&verified)` AND `is_authorized_viewer_path(&verified)`.
fn authorize_broker_source(
    req_path: &Path,
    anchor: Option<&File>,
    is_contained: bool,
) -> Option<PathBuf> {
    if super::helper::is_untrusted_temp_path(req_path) {
        return None;
    }
    let verified_path = if is_contained || anchor.is_some() {
        let anchor_file = anchor?;
        let anchor_real = super::container::anchor_final_path(anchor_file)?;
        if super::helper::is_untrusted_temp_path(&anchor_real) {
            return None;
        }
        super::container::verify_anchor_file(anchor_file, req_path, false)?
    } else {
        if !super::helper::is_authorized_viewer_path(req_path) {
            return None;
        }
        super::container::verify_plain_file(req_path)?
    };
    if super::helper::is_untrusted_temp_path(&verified_path)
        || !super::helper::is_authorized_viewer_path(&verified_path)
    {
        return None;
    }
    Some(verified_path)
}

fn process_word_pdf(generation: u64, pending: PendingWordReq) {
    if is_stale_generation(generation) {
        return;
    }
    let PendingWordReq { req, anchor, is_contained } = pending;
    let target_hwnd = HWND(req.hwnd as *mut _);

    // Full Helper-side authorization & anchor/plain verification off the broker message loop.
    let verified_path = authorize_broker_source(&req.path, anchor.as_ref(), is_contained);

    let Some(source_path) = verified_path.filter(|p| is_allowed_office_ext(p)) else {
        if !is_stale_generation(generation) && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_word_pdf_error(target_hwnd, &req.path, "文件路径安全校验未通过");
        }
        return;
    };

    if is_stale_generation(generation) {
        return;
    }

    // Fast cache hit (<5 ms): bypass Word COM worker completely.
    let result = match super::word_worker::cached_pdf_path(&source_path) {
        Some(pdf) => Ok(pdf),
        None => convert_via_worker(&source_path),
    };

    if is_stale_generation(generation) || !hwnd_belongs_to(target_hwnd, req.pid) {
        return;
    }

    unsafe {
        let Ok(viewer) = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, req.pid) else {
            return;
        };
        let _viewer_guard = HandleGuard(viewer);
        if req.pid == GetCurrentProcessId()
            || !super::instance::same_exe(viewer)
            || !hwnd_belongs_to(target_hwnd, req.pid)
        {
            return;
        }

        match result {
            Ok(pdf_path) => match File::open(&pdf_path) {
                Ok(file) => {
                    let mut dup = HANDLE::default();
                    let duplicated = DuplicateHandle(
                        GetCurrentProcess(),
                        HANDLE(file.as_raw_handle()),
                        viewer,
                        &mut dup,
                        GENERIC_READ.0,
                        false,
                        DUPLICATE_HANDLE_OPTIONS(0),
                    );
                    drop(file);
                    match duplicated {
                        Ok(()) => {
                            let msg = handover::word_pdf_ready(dup.0 as isize, "ok", &req.path);
                            let _ = super::instance::send(target_hwnd, WORD_PDF_READY, Some(Path::new(&msg)));
                            // Unconditionally close `dup` in the Viewer process (matching
                            // `container::give` for `GIVEN_PATH`): the Viewer takes its own
                            // DuplicateHandle copy and never closes `dup` directly.
                            let mut none = HANDLE::default();
                            let _ = DuplicateHandle(
                                viewer,
                                dup,
                                HANDLE::default(),
                                &mut none,
                                0,
                                false,
                                DUPLICATE_CLOSE_SOURCE,
                            );
                        }
                        Err(e) => {
                            notify_word_pdf_error(target_hwnd, &req.path, &format!("复制 PDF 句柄失败: {e}"));
                        }
                    }
                }
                Err(e) => {
                    notify_word_pdf_error(target_hwnd, &req.path, &format!("无法打开转换后的 PDF: {e}"));
                }
            },
            Err(reason) => {
                notify_word_pdf_error(target_hwnd, &req.path, &reason);
            }
        }
    }
}

fn dispatch_word_pdf(req: WordPdfRequest) -> bool {
    if !is_allowed_office_ext(&req.path) {
        return false;
    }
    let target_hwnd = HWND(req.hwnd as *mut _);
    let (anchor, is_contained) = unsafe {
        if req.pid == GetCurrentProcessId()
            || !hwnd_belongs_to(target_hwnd, req.pid)
            || super::instance::our_preview_pid(target_hwnd, Some(req.pid)).is_none()
        {
            return false;
        }
        let Ok(viewer) = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, req.pid) else {
            return false;
        };
        let _viewer_guard = HandleGuard(viewer);
        if !super::instance::same_exe(viewer) {
            return false;
        }
        let is_contained = super::container::is_contained_process(viewer);
        if is_contained && req.anchor == 0 {
            // AppContainer callers MUST supply a valid anchor handle.
            return false;
        }
        let anchor = if is_contained || req.anchor != 0 {
            // Duplicate the anchor handle synchronously before SendMessageTimeoutW returns
            // so the Viewer can safely release its temporary clone immediately.
            let Some(h) = super::container::dup_anchor_handle(viewer, req.anchor) else {
                return false;
            };
            Some(h)
        } else {
            None
        };
        (anchor, is_contained)
    };

    WORD_WORKER_THREAD.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("word-pdf-broker".into())
            .spawn(word_worker_loop);
    });

    {
        let mut guard = WORD_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.wrapping_add(1);
        guard.1 = Some(PendingWordReq { req, anchor, is_contained });
    }
    WORD_QUEUE_CV.notify_one();
    true
}

/// Viewer -> Helper broker: request background clean Word COM -> PDF conversion for `path`.
/// Non-blocking: the broker validates caller/anchor, enqueues into its single-slot latest-wins
/// worker, returns `1` immediately, and delivers [`WORD_PDF_READY`] to `hwnd`.
pub fn request_word_pdf(hwnd: HWND, path: &Path) -> bool {
    let Some(broker) = window() else {
        return false;
    };
    let anchor_file = super::container::anchor_for(path);
    let anchor = anchor_file.as_ref().map_or(0, |f| f.as_raw_handle() as isize);
    let msg = handover::word_pdf_request(unsafe { GetCurrentProcessId() }, hwnd.0 as isize, anchor, path);
    let ok = ask(broker, WORD_PDF_REQUEST, &msg, 1500) == Some(1);
    drop(anchor_file);
    ok
}

// ---- Format-converter extension plugin broker ---------------------------------------------

/// Maximum concurrent distinct Viewers executing converter plugins at once.
const MAX_ACTIVE_PLUGINS: usize = 2;
/// Hard ceiling on total live plugin worker threads (including dying cancelled workers) so
/// rapid per-Viewer latest-wins cancellation never falsely fails on `MAX_ACTIVE_PLUGINS`
/// while still blocking thread-flood DoS.
const MAX_PLUGIN_THREADS: usize = 8;
/// Hard per-plugin JobObject memory cap (512 MiB).
const PLUGIN_JOB_MEMORY_LIMIT: usize = 512 * 1024 * 1024;
/// Hard per-plugin JobObject active process cap (prevents fork-bombs).
const PLUGIN_JOB_PROCESS_LIMIT: u32 = 8;
/// Bounded stderr capture cap (bytes) surfaced on non-zero plugin exit.
const MAX_PLUGIN_STDERR_BYTES: usize = 512;
/// Age threshold for sweeping stale leftover files in `%LOCALAPPDATA%\QView\plugin_cache`.
const STALE_PLUGIN_CACHE_AGE: Duration = Duration::from_secs(600);

static ACTIVE_PLUGIN_THREADS: AtomicUsize = AtomicUsize::new(0);
static PLUGIN_GEN: AtomicU64 = AtomicU64::new(1);
static PLUGIN_OUT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Owned Win32 JobObject handle (`Send + Sync` via `isize`). Dropping it terminates the
/// entire process tree and closes the handle exactly once.
struct JobHandle(isize);

impl JobHandle {
    fn as_handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let h = HANDLE(self.0 as *mut _);
                let _ = TerminateJobObject(h, 1);
                let _ = CloseHandle(h);
            }
            self.0 = 0;
        }
    }
}

struct JobSlotState {
    cancelled: bool,
    job: Option<JobHandle>,
}

#[derive(Clone)]
struct ActiveViewerPlugin {
    generation: u64,
    state: Arc<Mutex<JobSlotState>>,
}

impl ActiveViewerPlugin {
    fn cancel(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cancelled = true;
        // Drops JobHandle immediately -> terminates & closes the superseded JobObject.
        let _ = st.job.take();
    }
}

static VIEWER_PLUGIN_JOBS: OnceLock<Mutex<HashMap<isize, ActiveViewerPlugin>>> = OnceLock::new();

fn viewer_plugin_jobs() -> &'static Mutex<HashMap<isize, ActiveViewerPlugin>> {
    VIEWER_PLUGIN_JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Per-Viewer latest-wins plugin execution slot:
/// - A new request for the same `hwnd` immediately cancels/closes the superseded JobObject
///   and replaces its slot without failing on `MAX_ACTIVE_PLUGINS`.
/// - Distinct Viewers remain bounded to `MAX_ACTIVE_PLUGINS`.
struct ViewerPluginGuard {
    hwnd: isize,
    generation: u64,
    state: Arc<Mutex<JobSlotState>>,
}

impl ViewerPluginGuard {
    fn acquire(hwnd: isize) -> Option<Self> {
        let mut cur = ACTIVE_PLUGIN_THREADS.load(Ordering::Acquire);
        loop {
            if cur >= MAX_PLUGIN_THREADS {
                return None;
            }
            match ACTIVE_PLUGIN_THREADS.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }

        let generation = PLUGIN_GEN.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(Mutex::new(JobSlotState { cancelled: false, job: None }));
        let entry = ActiveViewerPlugin { generation, state: Arc::clone(&state) };

        let superseded = {
            let mut map = viewer_plugin_jobs().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = map.insert(hwnd, entry) {
                Some(prev)
            } else if map.len() > MAX_ACTIVE_PLUGINS {
                map.remove(&hwnd);
                ACTIVE_PLUGIN_THREADS.fetch_sub(1, Ordering::AcqRel);
                return None;
            } else {
                None
            }
        };

        // Terminate & close any superseded JobObject outside the global map lock.
        if let Some(prev) = superseded {
            prev.cancel();
        }

        Some(ViewerPluginGuard { hwnd, generation, state })
    }

    fn is_cancelled(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).cancelled
    }

    /// Atomically checks cancellation, assigns `child_handle` to `job`, and registers `job`
    /// for instant cancellation. Returns `Ok(false)` if superseded before assignment, or
    /// `Err(...)` if `AssignProcessToJobObject` failed.
    fn attach_job(&self, job: JobHandle, child_handle: HANDLE) -> Result<bool, String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            drop(job);
            return Ok(false);
        }
        if let Err(e) = unsafe { AssignProcessToJobObject(job.as_handle(), child_handle) } {
            drop(job);
            return Err(format!("插件进程隔离失败，已中止运行: {e}"));
        }
        st.job = Some(job);
        Ok(true)
    }

    fn finish_job(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let _ = st.job.take();
    }
}

impl Drop for ViewerPluginGuard {
    fn drop(&mut self) {
        self.finish_job();
        {
            let mut map = viewer_plugin_jobs().lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&self.hwnd).is_some_and(|e| e.generation == self.generation) {
                map.remove(&self.hwnd);
            }
        }
        ACTIVE_PLUGIN_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PluginTempGuard(PathBuf);

impl Drop for PluginTempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn has_ads(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.get(2..).is_some_and(|rest| rest.contains(':'))
        || path.file_name().is_some_and(|n| n.to_string_lossy().contains(':'))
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

fn system_tool(rel: &str) -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot")?;
    let full = PathBuf::from(root).join(rel);
    (full.is_absolute() && full.is_file()).then_some(full)
}

/// Locates an absolute system `python.exe` from PATH or standard Windows install roots.
/// Fails closed if none exists; NEVER returns a bare relative `"python.exe"`.
fn find_python() -> Result<PathBuf, String> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if !dir.is_absolute() {
                continue;
            }
            let lower = dir.to_string_lossy().to_ascii_lowercase();
            if lower.ends_with(r"microsoft\windowsapps") || lower.ends_with(r"microsoft\windowsapps\") {
                continue;
            }
            let cand = dir.join("python.exe");
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }

    let mut search_roots: Vec<PathBuf> = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local).join("Programs").join("Python");
        if p.is_absolute() {
            search_roots.push(p);
        }
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(pf) = std::env::var_os(var) {
            let p = PathBuf::from(pf);
            if p.is_absolute() {
                search_roots.push(p);
            }
        }
    }
    let sys_drive = std::env::var_os("SystemDrive")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("C:"));
    let root_drive = PathBuf::from(format!("{}\\", sys_drive.to_string_lossy().trim_end_matches('\\')));
    if root_drive.is_absolute() {
        search_roots.push(root_drive);
    }

    for root in search_roots {
        let Ok(entries) = fs::read_dir(&root) else { continue };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                (name.starts_with("python") && e.file_type().is_ok_and(|t| t.is_dir())).then(|| e.path())
            })
            .collect();
        dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
        for dir in dirs {
            let cand = dir.join("python.exe");
            if cand.is_absolute() && cand.is_file() {
                return Ok(cand);
            }
        }
    }

    Err("未找到系统 Python 运行环境".to_string())
}

fn expand_plugin_args(args: &[String], input: &Path, output: &Path) -> Vec<OsString> {
    args.iter()
        .map(|arg| {
            if arg == "{input}" {
                input.as_os_str().to_os_string()
            } else if arg == "{output}" {
                output.as_os_str().to_os_string()
            } else {
                let replaced = arg
                    .replace("{input}", &input.to_string_lossy())
                    .replace("{output}", &output.to_string_lossy());
                OsString::from(replaced)
            }
        })
        .collect()
}

/// Creates a hardened Win32 JobObject for a plugin process tree:
/// - Kill-on-close (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)
/// - 512 MiB total job memory cap (`JOB_OBJECT_LIMIT_JOB_MEMORY`)
/// - Max 8 active processes (`JOB_OBJECT_LIMIT_ACTIVE_PROCESS`)
/// - Fail-fast unhandled exceptions (`JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`)
fn create_plugin_job() -> Result<JobHandle, String> {
    unsafe {
        let job = CreateJobObjectW(None, PCWSTR::null())
            .map_err(|e| format!("创建插件隔离作业对象失败: {e}"))?;
        let guard = JobHandle(job.0 as isize);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_JOB_MEMORY
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        info.BasicLimitInformation.ActiveProcessLimit = PLUGIN_JOB_PROCESS_LIMIT;
        info.JobMemoryLimit = PLUGIN_JOB_MEMORY_LIMIT;
        let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            size,
        )
        .map_err(|e| format!("配置插件隔离作业限制失败: {e}"))?;
        Ok(guard)
    }
}

/// Opens `canon_entry` with `FILE_SHARE_READ`-only (blocking write/rename/delete on disk),
/// re-verifies non-reparse + trusted SHA-256 directly on that handle, and returns the open
/// `File` to hold across `cmd.spawn()` until child exit (prevents on-disk TOCTOU swaps).
fn lock_and_verify_entry(canon_entry: &Path, expected_sha256: &str) -> Result<File, String> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(canon_entry)
        .map_err(|e| format!("无法锁定插件入口文件：{e}"))?;
    let meta = file.metadata().map_err(|e| format!("无法读取插件入口元数据：{e}"))?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 || !meta.is_file() {
        return Err("插件入口为非普通文件或重解析点，已拦截执行".to_string());
    }
    if meta.len() > MAX_EXT_EXTRACTED_BYTES {
        return Err("插件入口文件体积超限，已拦截执行".to_string());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take(MAX_EXT_EXTRACTED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取插件入口失败：{e}"))?;
    if bytes.len() as u64 > MAX_EXT_EXTRACTED_BYTES {
        return Err("插件入口文件体积超限，已拦截执行".to_string());
    }
    if extensions::sha256_hex(&bytes) != expected_sha256 {
        return Err("插件入口文件已被外部修改（SHA-256 不一致），已拦截执行".to_string());
    }
    Ok(file)
}

/// Drains plugin `stderr` asynchronously to EOF while capturing at most 512 bytes so verbose
/// plugins never deadlock on full pipe buffers.
fn spawn_stderr_drainer(stderr: Option<std::process::ChildStderr>) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    let mut stderr = stderr?;
    std::thread::Builder::new()
        .name("plugin-stderr".into())
        .stack_size(64 << 10)
        .spawn(move || {
            let mut captured = Vec::new();
            let mut buf = [0u8; 512];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = MAX_PLUGIN_STDERR_BYTES.saturating_sub(captured.len());
                        if room > 0 {
                            captured.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
            }
            captured
        })
        .ok()
}

fn format_plugin_stderr(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let raw = match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let ansi = qlite::documents::locale::ansi_decode(bytes);
            if ansi.trim().is_empty() {
                String::from_utf8_lossy(bytes).into_owned()
            } else {
                ansi
            }
        }
    };
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.trim_start_matches('\u{feff}').chars() {
        let c = if ch == '|' || ch == '\r' || ch == '\n' || ch == '\t' || ch.is_control() {
            ' '
        } else {
            ch
        };
        if c == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
        if out.len() >= 360 {
            break;
        }
    }
    out.trim().to_string()
}

fn sweep_stale_plugin_cache(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if now.duration_since(mtime).unwrap_or_default() > STALE_PLUGIN_CACHE_AGE {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn notify_plugin_error(target_hwnd: HWND, req_path: &Path, reason: &str) {
    let err = handover::plugin_convert_ready(0, "", reason, req_path);
    let _ = super::instance::send(target_hwnd, PLUGIN_CONVERT_READY, Some(Path::new(&err)));
}

fn build_plugin_command(
    entry_path: &Path,
    work_dir: &Path,
    source_path: &Path,
    out_path: &Path,
    args: &[String],
) -> Result<Command, String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exec_entry = strip_verbatim(entry_path);
    let expanded = expand_plugin_args(args, source_path, out_path);
    let ext = exec_entry
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let mut cmd = match ext.as_str() {
        "exe" => {
            let mut c = Command::new(&exec_entry);
            c.args(&expanded);
            c
        }
        "ps1" => {
            let ps = system_tool(r"System32\WindowsPowerShell\v1.0\powershell.exe")
                .ok_or_else(|| "未找到系统 PowerShell 运行环境".to_string())?;
            let mut c = Command::new(ps);
            c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&exec_entry)
                .args(&expanded);
            c
        }
        "py" => {
            let py = find_python()?;
            let mut c = Command::new(py);
            // Isolated mode (`-I`) ignores PYTHONPATH and cwd imports.
            c.arg("-I").arg(&exec_entry).args(&expanded);
            c
        }
        _ => {
            return Err("出于安全限制，插件入口仅支持 .exe、.ps1 或 .py".into());
        }
    };

    cmd.current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .env("QVIEW_INPUT", source_path)
        .env("QVIEW_OUTPUT", out_path)
        .env("QVIEW_EXT_DIR", work_dir)
        .creation_flags(CREATE_NO_WINDOW);
    Ok(cmd)
}

fn process_plugin_convert(
    req: PluginConvertRequest,
    anchor: Option<File>,
    is_contained: bool,
    slot: ViewerPluginGuard,
) {
    if slot.is_cancelled() {
        return;
    }
    let target_hwnd = HWND(req.hwnd as *mut _);

    // 1. Full Helper-side source authorization off the broker message loop.
    let verified_path = authorize_broker_source(&req.path, anchor.as_ref(), is_contained);
    let Some(source_path) = verified_path.filter(|p| !has_ads(p)) else {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "文件路径安全校验未通过");
        }
        return;
    };

    if slot.is_cancelled() {
        return;
    }

    // 2. Look up installed extension and verify enabled state + live entry SHA-256.
    let Some(ext_root) = extensions::extensions_dir() else {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "无法定位扩展安装目录");
        }
        return;
    };
    let Some(ext) = extensions::list_installed(&ext_root)
        .into_iter()
        .find(|e| e.manifest.id == req.plugin_id)
    else {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "未找到指定的已安装插件");
        }
        return;
    };
    let entry_path = match extensions::verify_plugin_entry(&ext) {
        Ok(p) => p,
        Err(reason) => {
            if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                notify_plugin_error(target_hwnd, &req.path, &reason);
            }
            return;
        }
    };
    let Some(want_entry_sha) = ext.trusted_entry_sha256.as_deref() else {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "插件缺少信任指纹，请通过扩展中心重新安装授权");
        }
        return;
    };
    let Some(spec) = ext.manifest.plugin.as_ref() else {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "该扩展不包含格式转换插件定义");
        }
        return;
    };

    // Hold a FILE_SHARE_READ-only handle on `canon_entry` across `cmd.spawn()` until child exit
    // (re-verifying SHA-256 on this locked handle) to prevent on-disk TOCTOU swaps during launch.
    let _entry_lock = match lock_and_verify_entry(&entry_path, want_entry_sha) {
        Ok(f) => f,
        Err(reason) => {
            if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                notify_plugin_error(target_hwnd, &req.path, &reason);
            }
            return;
        }
    };

    // 3. Enforce declared extension allowlist on the verified source path.
    let src_ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if src_ext.is_empty() || !spec.extensions.iter().any(|e| e.eq_ignore_ascii_case(&src_ext)) {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "该插件未声明支持此文件后缀");
        }
        return;
    }

    // 4. Prepare unique output path under %LOCALAPPDATA%\QView\plugin_cache\.
    let Some(cache_dir) = extensions::plugin_cache_dir() else {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "无法定位插件缓存目录");
        }
        return;
    };
    if let Err(e) = fs::create_dir_all(&cache_dir) {
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, &format!("创建插件缓存目录失败: {e}"));
        }
        return;
    }
    sweep_stale_plugin_cache(&cache_dir);

    let seq = PLUGIN_OUT_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let out_path = cache_dir.join(format!(
        "plugin_{}_{}_{}.{}",
        std::process::id(),
        seq,
        ts_ms,
        spec.output.ext()
    ));
    let _out_guard = PluginTempGuard(out_path.clone());

    // 5. Build allowlisted command, create hardened JobObject BEFORE spawn (fail closed),
    //    assign child immediately, drain bounded stderr, and enforce hard timeout.
    let work_dir = strip_verbatim(&ext.dir);
    let mut cmd = match build_plugin_command(&entry_path, &work_dir, &source_path, &out_path, &spec.args) {
        Ok(c) => c,
        Err(reason) => {
            if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                notify_plugin_error(target_hwnd, &req.path, &reason);
            }
            return;
        }
    };

    let job = match create_plugin_job() {
        Ok(j) => j,
        Err(reason) => {
            if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                notify_plugin_error(target_hwnd, &req.path, &reason);
            }
            return;
        }
    };

    if slot.is_cancelled() {
        return;
    }

    let mut child = {
        let _spawning = super::low_spawn::spawn_lock();
        match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                    notify_plugin_error(target_hwnd, &req.path, &format!("启动插件进程失败: {e}"));
                }
                return;
            }
        }
    };

    let child_handle = HANDLE(child.as_raw_handle());
    match slot.attach_job(job, child_handle) {
        Ok(true) => {}
        Ok(false) => {
            // Superseded by a newer request for this Viewer while spawning.
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        Err(reason) => {
            // Fail closed: kill child immediately if JobObject assignment failed.
            let _ = child.kill();
            let _ = child.wait();
            if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                notify_plugin_error(target_hwnd, &req.path, &reason);
            }
            return;
        }
    }

    let stderr_handle = spawn_stderr_drainer(child.stderr.take());

    let timeout_secs = spec.timeout_secs.clamp(1, MAX_PLUGIN_TIMEOUT_SECS);
    let wait = unsafe { WaitForSingleObject(child_handle, (timeout_secs * 1000) as u32) };
    if wait == WAIT_TIMEOUT {
        // Closing the JobObject kills the entire process tree; child.kill() is a fallback.
        slot.finish_job();
        let _ = child.kill();
        let _ = child.wait();
        drop(_entry_lock);
        if let Some(h) = stderr_handle {
            let _ = h.join();
        }
        if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
            notify_plugin_error(target_hwnd, &req.path, "插件转换超时");
        }
        return;
    }
    let exit_status = child.wait();
    // Reap any lingering descendant processes before joining the stderr drainer.
    slot.finish_job();
    drop(_entry_lock);
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if slot.is_cancelled() {
        return;
    }

    match exit_status {
        Ok(st) if st.success() => {}
        Ok(st) => {
            let detail = format_plugin_stderr(&stderr_bytes);
            let msg = match (st.code(), detail.is_empty()) {
                (Some(code), false) => format!("插件转换失败（退出码 {code}）：{detail}"),
                (Some(code), true) => format!("插件转换失败（退出码 {code}）"),
                (None, false) => format!("插件进程异常中止：{detail}"),
                (None, true) => "插件进程异常中止".to_string(),
            };
            if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                notify_plugin_error(target_hwnd, &req.path, &msg);
            }
            return;
        }
        Err(e) => {
            if !slot.is_cancelled() && hwnd_belongs_to(target_hwnd, req.pid) {
                notify_plugin_error(target_hwnd, &req.path, &format!("等待插件进程失败: {e}"));
            }
            return;
        }
    }

    if slot.is_cancelled() || !hwnd_belongs_to(target_hwnd, req.pid) {
        return;
    }

    // 6. Validate output file (non-reparse regular file, 0 < size <= 32 MiB) without TOCTOU.
    let file = match fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&out_path)
    {
        Ok(f) => f,
        Err(_) => {
            if !slot.is_cancelled() {
                notify_plugin_error(target_hwnd, &req.path, "插件未生成输出文件");
            }
            return;
        }
    };
    let Ok(meta) = file.metadata() else {
        if !slot.is_cancelled() {
            notify_plugin_error(target_hwnd, &req.path, "无法读取插件输出文件元数据");
        }
        return;
    };
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 || !meta.is_file() {
        if !slot.is_cancelled() {
            notify_plugin_error(target_hwnd, &req.path, "插件输出为非普通文件或重解析点，已拦截");
        }
        return;
    }
    let size = meta.len();
    if size == 0 {
        if !slot.is_cancelled() {
            notify_plugin_error(target_hwnd, &req.path, "插件输出内容为空");
        }
        return;
    }
    if size > MAX_PLUGIN_OUTPUT_BYTES as u64 {
        if !slot.is_cancelled() {
            notify_plugin_error(target_hwnd, &req.path, "插件输出超过 32 MB 体积上限");
        }
        return;
    }

    // 7. Re-verify Viewer process, duplicate read-only handle, unlink temp file, and deliver.
    if slot.is_cancelled() {
        return;
    }
    unsafe {
        let Ok(viewer) = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, req.pid) else {
            return;
        };
        let _viewer_guard = HandleGuard(viewer);
        if slot.is_cancelled()
            || req.pid == GetCurrentProcessId()
            || !super::instance::same_exe(viewer)
            || !hwnd_belongs_to(target_hwnd, req.pid)
        {
            return;
        }

        let mut dup = HANDLE::default();
        let duplicated = DuplicateHandle(
            GetCurrentProcess(),
            HANDLE(file.as_raw_handle()),
            viewer,
            &mut dup,
            GENERIC_READ.0,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        );
        if let Err(e) = duplicated {
            drop(file);
            if !slot.is_cancelled() {
                notify_plugin_error(target_hwnd, &req.path, &format!("复制插件输出句柄失败: {e}"));
            }
            return;
        }
        // Mark temp file delete-pending while FILE_SHARE_DELETE is open and before any Mmap;
        // Windows automatically reclaims the file as soon as the Viewer closes its copy.
        let _ = fs::remove_file(&out_path);
        drop(file);

        let msg = handover::plugin_convert_ready(dup.0 as isize, spec.output.as_str(), "ok", &req.path);
        let _ = super::instance::send(target_hwnd, PLUGIN_CONVERT_READY, Some(Path::new(&msg)));
        // Unconditionally close `dup` in the Viewer process (Viewer duplicates into its own
        // local handle and never closes `dup` directly, preventing handle leaks and strict
        // handle-check crashes).
        let mut none = HANDLE::default();
        let _ = DuplicateHandle(
            viewer,
            dup,
            HANDLE::default(),
            &mut none,
            0,
            false,
            DUPLICATE_CLOSE_SOURCE,
        );
    }
}

fn dispatch_plugin_convert(req: PluginConvertRequest) -> bool {
    if !extensions::is_valid_ext_id(&req.plugin_id) || has_ads(&req.path) {
        return false;
    }
    let target_hwnd = HWND(req.hwnd as *mut _);
    let (anchor, is_contained) = unsafe {
        if req.pid == GetCurrentProcessId()
            || !hwnd_belongs_to(target_hwnd, req.pid)
            || super::instance::our_preview_pid(target_hwnd, Some(req.pid)).is_none()
        {
            return false;
        }
        let Ok(viewer) = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, req.pid) else {
            return false;
        };
        let _viewer_guard = HandleGuard(viewer);
        if !super::instance::same_exe(viewer) {
            return false;
        }
        let is_contained = super::container::is_contained_process(viewer);
        if is_contained && req.anchor == 0 {
            return false;
        }
        let anchor = if is_contained || req.anchor != 0 {
            let Some(h) = super::container::dup_anchor_handle(viewer, req.anchor) else {
                return false;
            };
            Some(h)
        } else {
            None
        };
        (anchor, is_contained)
    };

    let Some(slot) = ViewerPluginGuard::acquire(req.hwnd) else {
        return false;
    };
    std::thread::Builder::new()
        .name("plugin-convert".into())
        .spawn(move || process_plugin_convert(req, anchor, is_contained, slot))
        .is_ok()
}

/// Viewer -> Helper broker: request background trusted converter plugin execution for `path`.
/// Non-blocking: validates caller/anchor, spawns a bounded worker thread (<= 2 concurrent),
/// returns `1` immediately, and delivers [`PLUGIN_CONVERT_READY`] to `hwnd`.
pub fn request_plugin_convert(hwnd: HWND, plugin_id: &str, path: &Path) -> bool {
    let Some(broker) = window() else {
        return false;
    };
    let anchor_file = super::container::anchor_for(path);
    let anchor = anchor_file.as_ref().map_or(0, |f| f.as_raw_handle() as isize);
    let msg = handover::plugin_convert_request(
        unsafe { GetCurrentProcessId() },
        hwnd.0 as isize,
        anchor,
        plugin_id,
        path,
    );
    let ok = ask(broker, PLUGIN_CONVERT_REQUEST, &msg, 1500) == Some(1);
    drop(anchor_file);
    ok
}

// ---- Native Windows Shell/UWP icon broker (zero disk writes) ------------------------------

/// Helper-side handler for [`SHELL_ICON_REQUEST`]: verifies caller, resolves & caches the
/// native Windows icon in Helper RAM, writes `[width: i32, height: i32, bgrx...]` into an
/// anonymous page-file-backed section, and duplicates a `FILE_MAP_READ`-only handle into the
/// Viewer process.
unsafe fn serve_shell_icon(req: &ShellIconRequest) -> Option<isize> {
    let viewer = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, req.pid).ok()?;
    let _viewer_guard = HandleGuard(viewer);
    if !may_take_from(viewer, req.pid) {
        return None;
    }
    let bmp = super::shell_icons::resolve_local(&req.key, req.px)?;
    let expected_pixels = (req.px as usize).checked_mul(req.px as usize)?.checked_mul(4)?;
    if bmp.width != req.px || bmp.height != req.px || bmp.bgrx.len() != expected_pixels {
        return None;
    }
    let total = 8usize.checked_add(expected_pixels)?;
    let mapping = CreateFileMappingW(
        INVALID_HANDLE_VALUE,
        None,
        PAGE_READWRITE,
        0,
        total as u32,
        PCWSTR::null(),
    )
    .ok()?;
    let _map_guard = HandleGuard(mapping);

    let view = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, total);
    if view.Value.is_null() {
        return None;
    }
    let dst = std::slice::from_raw_parts_mut(view.Value as *mut u8, total);
    dst[0..4].copy_from_slice(&bmp.width.to_le_bytes());
    dst[4..8].copy_from_slice(&bmp.height.to_le_bytes());
    dst[8..total].copy_from_slice(&bmp.bgrx);
    let _ = UnmapViewOfFile(view);

    let mut theirs = HANDLE::default();
    DuplicateHandle(
        GetCurrentProcess(),
        mapping,
        viewer,
        &mut theirs,
        FILE_MAP_READ.0,
        false,
        DUPLICATE_HANDLE_OPTIONS(0),
    )
    .ok()?;
    Some(theirs.0 as isize)
}

/// Viewer-side client for [`SHELL_ICON_REQUEST`]: requests a cached Windows native icon from
/// the Helper broker, maps the returned `FILE_MAP_READ` section, validates exact dimensions,
/// copies the premultiplied BGRA pixels into RAM, and closes the section handle.
pub fn request_shell_icon(broker: HWND, key: &str, px: i32) -> Option<Arc<Bitmap>> {
    let px = px.clamp(16, 128);
    let msg = handover::shell_icon_request(unsafe { GetCurrentProcessId() }, px, key);
    let raw = ask(broker, SHELL_ICON_REQUEST, &msg, 2000).filter(|&h| h != 0)?;
    let handle = HANDLE(raw as *mut _);
    let _guard = HandleGuard(handle);

    let expected_pixels = (px as usize).checked_mul(px as usize)?.checked_mul(4)?;
    let total = 8usize.checked_add(expected_pixels)?;
    unsafe {
        let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, total);
        if view.Value.is_null() {
            return None;
        }
        let src = std::slice::from_raw_parts(view.Value as *const u8, total);
        let w = i32::from_le_bytes([src[0], src[1], src[2], src[3]]);
        let h = i32::from_le_bytes([src[4], src[5], src[6], src[7]]);
        let out = if w == px && h == px {
            let mut bgrx = Vec::with_capacity(expected_pixels);
            bgrx.extend_from_slice(&src[8..total]);
            Some(Arc::new(Bitmap { alpha: true, width: w, height: h, bgrx }))
        } else {
            None
        };
        let _ = UnmapViewOfFile(view);
        out
    }
}

// ---- the Viewer's end ---------------------------------------------------------------------

/// The Helper's broker window, if a Helper is running.
pub fn window() -> Option<HWND> {
    let class = wide(DECODER_BROKER_CLASS);
    unsafe { FindWindowExW(HWND_MESSAGE, None, PCWSTR(class.as_ptr()), PCWSTR::null()).ok().filter(|h| !h.0.is_null()) }
}

/// Sends the broker a tagged WM_COPYDATA with `data` and waits up to `timeout_ms` for the
/// answer, or None if none came. Every ask the Viewer makes of the Helper goes through here.
///
/// The wait takes no message sent to this thread meanwhile (`SMTO_BLOCK`): the Viewer often
/// asks in the middle of opening a file, with its state borrowed, and a hand-over or settings
/// change handled then would borrow it again and abort the Viewer. A Viewer that waits longer
/// than the Helper's hand-over allows is ended as stuck instead, as one reading a slow share
/// by itself is.
pub fn ask(broker: HWND, tag: usize, data: &str, timeout_ms: u32) -> Option<usize> {
    let data: Vec<u16> = OsStr::new(data).encode_wide().collect();
    let cds = COPYDATASTRUCT { dwData: tag, cbData: (data.len() * 2) as u32, lpData: data.as_ptr() as *mut _ };
    let mut result = 0usize;
    let flags = SMTO_ABORTIFHUNG | SMTO_BLOCK;
    let ok = unsafe {
        SendMessageTimeoutW(broker, WM_COPYDATA, WPARAM(0), LPARAM(&cds as *const COPYDATASTRUCT as isize), flags, timeout_ms, Some(&mut result))
    };
    (ok.0 != 0).then_some(result)
}

/// A decoder the Helper started for this Viewer. Our handle can end it and wait for it.
struct Brokered(HANDLE);

impl Process for Brokered {
    fn end(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = TerminateProcess(self.0, 1);
                WaitForSingleObject(self.0, 5000);
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

impl Drop for Brokered {
    fn drop(&mut self) {
        self.end();
    }
}

/// Asks the Helper for a decoder for `input`, on two new pipes.
pub fn spawn(broker: HWND, input: &PhotoInput) -> io::Result<Pipes> {
    unsafe {
        // The decoder reads child_in and writes child_out; this Viewer keeps the other ends.
        let (mut child_in, mut to_child) = (HANDLE::default(), HANDLE::default());
        let (mut from_child, mut child_out) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut child_in, &mut to_child, None, 0).map_err(io::Error::other)?;
        if let Err(e) = CreatePipe(&mut from_child, &mut child_out, None, 0) {
            let _ = CloseHandle(child_in);
            let _ = CloseHandle(to_child);
            return Err(io::Error::other(e));
        }
        let path: Option<&Path> = match input {
            PhotoInput::File(p) => Some(p),
            PhotoInput::Stdin => None,
        };
        let request = qlite::handover::decoder_request(GetCurrentProcessId(), child_in.0 as isize, child_out.0 as isize, path);
        let answer = ask(broker, SPAWN_DECODER, &request, 10_000);
        // The decoder has its own copies of these now (or none was started).
        let _ = CloseHandle(child_in);
        let _ = CloseHandle(child_out);
        let Some(result) = answer.filter(|&r| r != 0) else {
            let _ = CloseHandle(to_child);
            let _ = CloseHandle(from_child);
            return Err(io::Error::other("the Helper didn't start a photo decoder"));
        };
        Ok(Pipes {
            stdin: Box::new(File::from_raw_handle(to_child.0)),
            stdout: Box::new(File::from_raw_handle(from_child.0)),
            process: Box::new(Brokered(HANDLE(result as *mut _))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn office_extension_allowlist_covers_word_and_powerpoint_only() {
        for good in [
            r"C:\docs\a.docx",
            r"C:\docs\a.DOCM",
            r"C:\docs\a.dotx",
            r"C:\docs\a.DOTM",
            r"C:\decks\slides.pptx",
            r"C:\decks\slides.PPTM",
            r"C:\decks\show.ppsx",
            r"C:\decks\show.PPSM",
            r"C:\decks\tpl.potx",
            r"C:\decks\tpl.POTM",
        ] {
            assert!(is_allowed_office_ext(Path::new(good)), "must allow {good}");
        }
        for bad in [
            r"C:\docs\old.doc",
            r"C:\decks\old.ppt",
            r"C:\docs\note.txt",
            r"C:\docs\doc.pdf",
            r"C:\docs\run.exe",
            r"C:\docs\evil.txt:fake.docx",
            r"C:\decks\evil.txt:fake.pptx",
            r"C:\decks\noext",
        ] {
            assert!(!is_allowed_office_ext(Path::new(bad)), "must reject {bad}");
        }
        assert!(is_ppt_ext(Path::new(r"C:\decks\slides.PPTX")));
        assert!(!is_ppt_ext(Path::new(r"C:\docs\a.docx")));
        assert_eq!(WORD_COLD_TIMEOUT, Duration::from_secs(25));
        assert_eq!(WORD_WARM_TIMEOUT, Duration::from_secs(15));
    }

    #[test]
    fn plugin_helpers_enforce_bounds_and_safe_arg_expansion() {
        assert_eq!(strip_verbatim(Path::new(r"\\?\C:\Users\demo\run.ps1")), PathBuf::from(r"C:\Users\demo\run.ps1"));
        assert_eq!(strip_verbatim(Path::new(r"\\?\UNC\srv\share\a.txt")), PathBuf::from(r"\\srv\share\a.txt"));
        assert!(has_ads(Path::new(r"C:\tmp\a.xmind:evil")));
        assert!(!has_ads(Path::new(r"C:\tmp\a.xmind")));

        let args = vec!["--in".to_string(), "{input}".to_string(), "--out={output}".to_string()];
        let expanded = expand_plugin_args(&args, Path::new(r"D:\a b\in.xmind"), Path::new(r"C:\cache\out.md"));
        assert_eq!(
            expanded,
            vec![
                OsString::from("--in"),
                OsString::from(r"D:\a b\in.xmind"),
                OsString::from(r"--out=C:\cache\out.md"),
            ]
        );

        // S1: .bat / .cmd and unknown entry extensions must be refused.
        let dummy_dir = Path::new(r"C:\ext");
        let dummy_in = Path::new(r"D:\a.xmind");
        let dummy_out = Path::new(r"C:\cache\out.md");
        for bad in [r"C:\ext\run.bat", r"C:\ext\run.CMD", r"C:\ext\run.vbs", r"C:\ext\run"] {
            let err = build_plugin_command(Path::new(bad), dummy_dir, dummy_in, dummy_out, &args)
                .expect_err("must reject non-allowlisted entry");
            assert!(err.contains(".exe、.ps1 或 .py"), "{err}");
        }
        assert!(build_plugin_command(Path::new(r"C:\ext\tool.exe"), dummy_dir, dummy_in, dummy_out, &args).is_ok());
        assert_eq!(format_plugin_stderr(b"err line 1\r\nerr|line\t2"), "err line 1 err line 2");

        // U5: per-Viewer latest-wins cancellation replaces same-HWND slot while capping distinct Viewers at 2.
        let s1 = ViewerPluginGuard::acquire(0x1001).expect("viewer 1 slot");
        let s2 = ViewerPluginGuard::acquire(0x1002).expect("viewer 2 slot");
        assert!(ViewerPluginGuard::acquire(0x1003).is_none(), "must cap at 2 concurrent distinct Viewers");
        let s1_new = ViewerPluginGuard::acquire(0x1001).expect("latest-wins replaces same viewer");
        assert!(s1.is_cancelled(), "superseded slot must be marked cancelled");
        assert!(!s1_new.is_cancelled());
        drop(s1);
        assert!(ViewerPluginGuard::acquire(0x1003).is_none(), "dropping superseded slot must not release active viewer 1");
        drop(s2);
        let s3 = ViewerPluginGuard::acquire(0x1003).expect("slot freed after viewer 2 drop");
        drop(s1_new);
        drop(s3);
    }
}
