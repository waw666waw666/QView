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
    ffi::OsStr,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{mpsc, Condvar, Mutex, Once},
    time::Duration,
};

use qlite::{
    handover::{self, WordPdfRequest, DECODER_BROKER_CLASS, SPAWN_DECODER, WORD_PDF_READY, WORD_PDF_REQUEST},
    helper::intake::{self, Request},
    photo_pipe::{PhotoInput, Pipes, Process},
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{
            CloseHandle, DuplicateHandle, DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS, DUPLICATE_SAME_ACCESS,
            GENERIC_READ, HANDLE, HWND, LPARAM, LRESULT, WAIT_TIMEOUT, WPARAM,
        },
        Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE},
        System::{
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleHandleW,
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

fn process_word_pdf(generation: u64, pending: PendingWordReq) {
    if is_stale_generation(generation) {
        return;
    }
    let PendingWordReq { req, anchor, is_contained } = pending;
    let target_hwnd = HWND(req.hwnd as *mut _);

    // Verify anchor & target path on the worker thread (off the broker message loop).
    let verified_path = if is_contained || anchor.is_some() {
        let Some(anchor_file) = anchor.as_ref() else {
            return;
        };
        super::container::verify_anchor_file(anchor_file, &req.path, false)
    } else {
        super::container::verify_plain_file(&req.path)
    };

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
        if req.pid == GetCurrentProcessId() || !hwnd_belongs_to(target_hwnd, req.pid) {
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
}
