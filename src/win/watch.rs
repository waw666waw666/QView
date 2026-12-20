//! Watches a pinned window's file for saves, renames and deletes, so the window can reload.
//!
//! One small thread per pinned window, asleep in `ReadDirectoryChangesW` on the file's folder
//! until something in that folder changes; it never polls. When a change names the file
//! (written, created, renamed to or away from it, or deleted), or the folder itself goes away,
//! it posts [`WM_FILE_CHANGED`] to the window, which waits for writes to settle and reloads.
//! The folder is opened for listing only, sharing read, write and delete, so it never stands
//! in the way of the user renaming, moving or deleting anything.

use std::{
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use windows::{
    core::{HRESULT, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM},
        Storage::FileSystem::{
            CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
            FILE_NOTIFY_INFORMATION, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE},
        },
        UI::WindowsAndMessaging::{PostMessageW, WM_APP},
    },
};

/// Posted to the window when its file may have changed.
pub const WM_FILE_CHANGED: u32 = WM_APP + 1;

/// Owned Win32 event handle closed automatically once both [`Watch`] and the watcher thread
/// release it.
struct EventHandle(HANDLE);

// SAFETY: Win32 event handles are thread-safe kernel objects.
unsafe impl Send for EventHandle {}
unsafe impl Sync for EventHandle {}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub struct Watch {
    stop_event: Arc<EventHandle>,
    stop: Arc<AtomicBool>,
}

impl Watch {
    /// Starts watching `path` for `hwnd`. None if its folder can't be opened (a network share
    /// that refuses change notifications, say): F5 still reloads.
    pub fn start(hwnd: HWND, path: &Path) -> Option<Watch> {
        let dir = path.parent()?;
        let name: Vec<u16> = path.file_name()?.to_string_lossy().to_lowercase().encode_utf16().collect();
        // Open with FILE_FLAG_OVERLAPPED (through the Helper broker when in an AppContainer)
        // so `stop()` can deterministically wake the thread via `stop_event` + `CancelIoEx`.
        let handle = if super::container::active() {
            super::container::open_folder_overlapped(dir)?
        } else {
            open_dir_overlapped(dir)?
        };
        let stop_raw = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
        };
        let stop_event = Arc::new(EventHandle(stop_raw));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_stop_event = stop_event.clone();
        let (hwnd_raw, dir_raw) = (hwnd.0 as isize, handle.0 as isize);
        let spawned = std::thread::Builder::new()
            .name("file-watch".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                watch(
                    HWND(hwnd_raw as *mut _),
                    HANDLE(dir_raw as *mut _),
                    &name,
                    &thread_stop,
                    &thread_stop_event,
                )
            });
        if spawned.is_err() {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Watch { stop_event, stop })
    }

    /// Stops watching (the window was unpinned or is closing). Signals the manual-reset stop
    /// event immediately so the watcher thread cancels its overlapped I/O and closes the
    /// directory handle deterministically without blocking the UI thread.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        unsafe {
            let _ = SetEvent(self.stop_event.0);
        }
    }
}

/// `dir` opened for listing only, sharing read, write and delete, so it never stands in the
/// way of anyone renaming, moving or deleting inside it. None if it can't be opened.
pub(super) fn open_dir(dir: &Path) -> Option<HANDLE> {
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .ok()
}

/// Like [`open_dir`], opened with `FILE_FLAG_OVERLAPPED` for cancellable overlapped
/// `ReadDirectoryChangesW`.
fn open_dir_overlapped(dir: &Path) -> Option<HANDLE> {
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            (FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .ok()
}

fn watch(hwnd: HWND, dir: HANDLE, name: &[u16], stop: &AtomicBool, stop_event: &EventHandle) {
    struct DirGuard(HANDLE);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }
    let _dir_guard = DirGuard(dir);

    let Ok(io_raw) = (unsafe { CreateEventW(None, true, false, None) }) else {
        return;
    };
    let _io_event = EventHandle(io_raw);

    // u32-aligned, as FILE_NOTIFY_INFORMATION needs.
    let mut buf = [0u32; 1024];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        unsafe {
            let _ = ResetEvent(io_raw);
        }
        let mut overlapped = OVERLAPPED { hEvent: io_raw, ..Default::default() };
        let issued = unsafe {
            ReadDirectoryChangesW(
                dir,
                buf.as_mut_ptr().cast(),
                (buf.len() * 4) as u32,
                false,
                filter,
                None,
                Some(std::ptr::from_mut(&mut overlapped)),
                None,
            )
        };
        if let Err(err) = issued {
            if err.code() != HRESULT::from_win32(ERROR_IO_PENDING.0) {
                if !stop.load(Ordering::SeqCst) {
                    unsafe {
                        let _ = PostMessageW(hwnd, WM_FILE_CHANGED, WPARAM(0), LPARAM(0));
                    }
                }
                break;
            }
        }

        let handles = [stop_event.0, io_raw];
        let waited = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if waited == WAIT_OBJECT_0 || stop.load(Ordering::SeqCst) || waited.0 != WAIT_OBJECT_0.0 + 1 {
            // Cancel the pending overlapped request and wait until the kernel finishes
            // referencing `buf` and `overlapped` before unwinding this stack frame.
            unsafe {
                let _ = CancelIoEx(dir, Some(std::ptr::from_ref(&overlapped)));
                let mut ignored = 0u32;
                let _ = GetOverlappedResult(dir, &overlapped, &mut ignored, true);
            }
            break;
        }

        let mut bytes = 0u32;
        let res = unsafe { GetOverlappedResult(dir, &overlapped, &mut bytes, false) };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // An error means the folder went away; zero bytes means too many changes to list
        // (one of them may be ours).
        let ours = res.is_err() || bytes == 0 || names_file(&buf, bytes as usize, name);
        if ours {
            unsafe {
                let _ = PostMessageW(hwnd, WM_FILE_CHANGED, WPARAM(0), LPARAM(0));
            }
        }
        if res.is_err() {
            break;
        }
    }
}

/// Whether any record in the buffer names the file (case-insensitively, as Windows does).
pub(super) fn names_file(buf: &[u32], len: usize, name: &[u16]) -> bool {
    let base = buf.as_ptr() as *const u8;
    let mut offset = 0usize;
    loop {
        if offset + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() > len {
            return false;
        }
        let info = unsafe { &*(base.add(offset) as *const FILE_NOTIFY_INFORMATION) };
        let chars = info.FileNameLength as usize / 2;
        let units = unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), chars) };
        if String::from_utf16_lossy(units).to_lowercase().encode_utf16().eq(name.iter().copied()) {
            return true;
        }
        if info.NextEntryOffset == 0 {
            return false;
        }
        offset += info.NextEntryOffset as usize;
    }
}
