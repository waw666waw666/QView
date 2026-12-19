//! The Helper intake: every message a lower-trust process can send the Helper, turned into a
//! request or a refusal.
//!
//! Two Helper windows take WM_COPYDATA from low integrity: the one Viewers report pins,
//! saves and "Copy to..." to, and the broker (photo decoders, and files for Viewers in an
//! AppContainer). Windows doesn't say who sent a
//! WM_COPYDATA, so every message is read as if a stranger at low integrity wrote it: each
//! tag says what such a sender may cause, and anything else is refused. The Win32 window
//! procedures only hand the tag and bytes here and act on what comes back. QuickLook's pipe
//! and the command line keep their own parsers: neither can be reached from low integrity.

use std::path::{Path, PathBuf};

use super::Event;
use crate::handover::{
    parse_copy_out, parse_decoder_request, parse_file_request, parse_save, parse_word_pdf_request, virustotal_url,
    CopyOutRequest, DecoderRequest, FileRequest, WordPdfRequest, COPY_OUT, COPY_TEXT, FILE_REQUEST, LOOK_UP_HASH,
    OPEN_EXTERNAL, OPEN_SETTINGS, PINNED, PIN_REFUSED, RELOAD_SETTINGS, RETIRED, REVEAL_EXPLORER, SAVE_SETTING,
    SPAWN_DECODER, UNPINNED, WORD_PDF_REQUEST,
};

/// Which of the Helper's windows the message reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// The Helper's own message window (`handover::HELPER_WINDOW_CLASS`).
    Helper,
    /// The decoder broker (`handover::DECODER_BROKER_CLASS`).
    DecoderBroker,
}

/// What a message may make the Helper do.
#[derive(Debug)]
pub enum Request {
    /// For the Helper's decisions: a pin report, a settings save, a Viewer retiring.
    Event(Event),
    /// Read the settings file again. Anyone may ask: it reads only the user's own file.
    ReloadSettings,
    /// Open VirusTotal's page: the Helper built the URL from a hash, nothing else.
    LookUp(String),
    /// "Copy to..." from an archive's listing. Where it may copy from is still the copy-out
    /// module's check.
    CopyOut(CopyOutRequest),
    /// Put text on the clipboard for a Viewer that may not (Copy text in an AppContainer).
    CopyText(String),
    /// Open a previewed file in its default Windows application (for sandboxed Viewers).
    OpenExternal(PathBuf),
    /// Open Windows Explorer and select a previewed file (for sandboxed Viewers).
    RevealExplorer(PathBuf),
    /// Open the QView settings and layout customizer window.
    OpenSettings,
    /// Start a photo decoder. Which process the handles may come from is the broker's check.
    SpawnDecoder(DecoderRequest),
    /// Open a file for a Viewer in an AppContainer. What it may have is the broker's check.
    File(FileRequest),
    /// Convert a Word document to an exact print-page PDF in the background.
    WordPdf(WordPdfRequest),
}

/// The request in a message with `tag` and `data` that reached `window`, or None to refuse it.
pub fn read(window: Window, tag: usize, data: Option<&str>) -> Option<Request> {
    match window {
        Window::DecoderBroker => match tag {
            SPAWN_DECODER => parse_decoder_request(data?).map(Request::SpawnDecoder),
            FILE_REQUEST => parse_file_request(data?).map(Request::File),
            WORD_PDF_REQUEST => parse_word_pdf_request(data?).map(Request::WordPdf),
            _ => None,
        },
        Window::Helper => match tag {
            PINNED => Some(Request::Event(Event::PreviewPinned)),
            UNPINNED => preview_path(data?).map(|p| Request::Event(Event::PreviewUnpinned(p))),
            PIN_REFUSED => Some(Request::Event(Event::PinRefused)),
            RETIRED => Some(Request::Event(Event::ViewerGone)),
            SAVE_SETTING => parse_save(data?).map(|c| Request::Event(Event::SaveSetting(c))),
            RELOAD_SETTINGS => Some(Request::ReloadSettings),
            LOOK_UP_HASH => virustotal_url(data?).map(Request::LookUp),
            COPY_OUT => parse_copy_out(data?).map(Request::CopyOut),
            COPY_TEXT => data.filter(|t| !t.is_empty() && t.len() <= crate::documents::select::COPY_CAP).map(|t| Request::CopyText(t.to_string())),
            OPEN_EXTERNAL => preview_path(data?).map(Request::OpenExternal),
            REVEAL_EXPLORER => preview_path(data?).map(Request::RevealExplorer),
            OPEN_SETTINGS => Some(Request::OpenSettings),
            _ => None,
        },
    }
}

/// `text` as a file to preview, or None: a full path on a drive (`C:\...`) or a share
/// (`\\server\share\...`). Refused: anything that could be read as a flag on a Viewer's
/// command line, relative paths, device and `\\?\` paths, and NULs. Shape only: nothing is
/// opened, so a path on a slow share never holds up the thread that asks.
pub fn preview_path(text: &str) -> Option<PathBuf> {
    let b = text.as_bytes();
    let drive = b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    let share = text.strip_prefix(r"\\").is_some_and(|rest| {
        let mut parts = rest.splitn(3, '\\');
        let (server, share) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        // `\\.\` and `\\?\` are device and verbatim paths, not servers.
        !server.is_empty() && server != "." && server != "?" && !share.is_empty() && parts.next().is_some_and(|f| !f.is_empty())
    });
    ((drive || share) && !text.contains('\0')).then(|| PathBuf::from(text))
}

/// Whether `path` is one [`preview_path`] accepts.
pub fn is_preview_path(path: &Path) -> bool {
    path.to_str().is_some_and(|t| preview_path(t).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handover::word_pdf_request;

    #[test]
    fn open_external_and_reveal_explorer_validate_paths_and_window() {
        let valid_drive = r"D:\Docs\报告 2026.docx";
        let valid_unc = r"\\fileserver\share\spec.pdf";
        assert!(matches!(
            read(Window::Helper, OPEN_EXTERNAL, Some(valid_drive)),
            Some(Request::OpenExternal(p)) if p == Path::new(valid_drive)
        ));
        assert!(matches!(
            read(Window::Helper, REVEAL_EXPLORER, Some(valid_unc)),
            Some(Request::RevealExplorer(p)) if p == Path::new(valid_unc)
        ));

        // Wrong window refused.
        assert!(read(Window::DecoderBroker, OPEN_EXTERNAL, Some(valid_drive)).is_none());
        assert!(read(Window::DecoderBroker, REVEAL_EXPLORER, Some(valid_drive)).is_none());

        // Missing or unsafe paths refused.
        for bad in [
            None,
            Some(""),
            Some("relative\\a.txt"),
            Some("C:\\"),
            Some(r"\\.\pipe\qview"),
            Some(r"\\?\C:\a.txt"),
            Some("C:\\a\0b.txt"),
            Some("--flag"),
        ] {
            assert!(read(Window::Helper, OPEN_EXTERNAL, bad).is_none(), "OPEN_EXTERNAL accepted {bad:?}");
            assert!(read(Window::Helper, REVEAL_EXPLORER, bad).is_none(), "REVEAL_EXPLORER accepted {bad:?}");
        }
    }

    #[test]
    fn open_settings_only_on_helper() {
        assert!(matches!(read(Window::Helper, OPEN_SETTINGS, None), Some(Request::OpenSettings)));
        assert!(matches!(read(Window::Helper, OPEN_SETTINGS, Some("")), Some(Request::OpenSettings)));
        assert!(read(Window::DecoderBroker, OPEN_SETTINGS, None).is_none());
    }

    #[test]
    fn word_pdf_only_on_broker_and_refuses_bad_handles_or_paths() {
        let path = Path::new(r"C:\Work\设计文档.docx");
        let msg = word_pdf_request(4321, 0x0020_1000, path);
        assert!(matches!(
            read(Window::DecoderBroker, WORD_PDF_REQUEST, Some(&msg)),
            Some(Request::WordPdf(req)) if req.pid == 4321 && req.hwnd == 0x0020_1000 && req.path == path
        ));
        assert!(read(Window::Helper, WORD_PDF_REQUEST, Some(&msg)).is_none());

        for bad in [
            None,
            Some(""),
            Some("0|100|C:\\a.docx"),
            Some("12|0|C:\\a.docx"),
            Some("12|100|relative.docx"),
            Some(r"12|100|\\.\pipe\x"),
            Some("12|100|C:\\a\0.docx"),
            Some("abc|100|C:\\a.docx"),
        ] {
            assert!(read(Window::DecoderBroker, WORD_PDF_REQUEST, bad).is_none(), "WORD_PDF_REQUEST accepted {bad:?}");
        }
    }
}
