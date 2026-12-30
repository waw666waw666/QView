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
    parse_copy_out, parse_decoder_request, parse_file_request, parse_install_ext_request,
    parse_ocr_image_request, parse_plugin_convert_request, parse_query_default_app, parse_save,
    parse_save_doc_request, parse_shell_icon_request, parse_sibling_request,
    parse_viewer_path_request, parse_word_pdf_request, virustotal_url, CopyOutRequest,
    DecoderRequest, FileRequest, InstallExtRequest, OcrImageRequest, PluginConvertRequest,
    SaveDocRequest, ShellIconRequest, SiblingRequest, ViewerPathRequest, WordPdfRequest, COPY_OUT,
    COPY_TEXT, FILE_REQUEST, INSTALL_EXTENSION, LOOK_UP_HASH, NAVIGATE_SIBLING, OCR_IMAGE_REQUEST,
    OPEN_EXTERNAL, OPEN_SETTINGS, PINNED, PIN_REFUSED, PLUGIN_CONVERT_REQUEST, QUERY_DEFAULT_APP,
    RELOAD_SETTINGS, RETIRED, REVEAL_EXPLORER, SAVE_DOC_REQUEST, SAVE_SETTING, SHELL_ICON_REQUEST,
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
    /// Open a previewed file in its default Windows application (verified caller + anchor).
    OpenExternal(ViewerPathRequest),
    /// Open Windows Explorer and select a previewed file (verified caller + anchor).
    RevealExplorer(ViewerPathRequest),
    /// Navigate to previous or next sibling file in the same folder (verified caller + anchor).
    NavigateSibling(SiblingRequest),
    /// Open the QView settings and layout customizer window (optional target tab name).
    OpenSettings(Option<String>),
    /// Install an extension package currently previewed by the Viewer (verified caller + anchor + SHA-256).
    InstallExtension(InstallExtRequest),
    /// Query the friendly default application name for an extension and reply to `hwnd`.
    QueryDefaultApp { hwnd: isize, ext: String },
    /// Start a photo decoder. Which process the handles may come from is the broker's check.
    SpawnDecoder(DecoderRequest),
    /// Open a file for a Viewer in an AppContainer. What it may have is the broker's check.
    File(FileRequest),
    /// Convert a Word document to an exact print-page PDF in the background.
    WordPdf(WordPdfRequest),
    /// Convert a file through a trusted installed extension plugin in the background.
    PluginConvert(PluginConvertRequest),
    /// Fetch a native Windows Shell/UWP icon bitmap for a sandboxed Viewer.
    ShellIcon(ShellIconRequest),
    /// Atomically save edited Markdown/plain-text bytes back to disk for a verified Viewer.
    SaveDoc(SaveDocRequest),
    /// Run offline Windows 11 native OCR on a previewed image off the hook thread.
    OcrImage(OcrImageRequest),
}

/// The request in a message with `tag` and `data` that reached `window`, or None to refuse it.
pub fn read(window: Window, tag: usize, data: Option<&str>) -> Option<Request> {
    match window {
        Window::DecoderBroker => match tag {
            SPAWN_DECODER => parse_decoder_request(data?).map(Request::SpawnDecoder),
            FILE_REQUEST => parse_file_request(data?).map(Request::File),
            WORD_PDF_REQUEST => parse_word_pdf_request(data?).map(Request::WordPdf),
            PLUGIN_CONVERT_REQUEST => parse_plugin_convert_request(data?).map(Request::PluginConvert),
            SHELL_ICON_REQUEST => parse_shell_icon_request(data?).map(Request::ShellIcon),
            SAVE_DOC_REQUEST => parse_save_doc_request(data?).map(Request::SaveDoc),
            OCR_IMAGE_REQUEST => parse_ocr_image_request(data?).map(Request::OcrImage),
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
            OPEN_EXTERNAL => parse_viewer_path_request(data?).map(Request::OpenExternal),
            REVEAL_EXPLORER => parse_viewer_path_request(data?).map(Request::RevealExplorer),
            NAVIGATE_SIBLING => parse_sibling_request(data?).map(Request::NavigateSibling),
            OPEN_SETTINGS => {
                let tab = data.map(str::trim).filter(|s| {
                    !s.is_empty()
                        && s.len() <= 24
                        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
                });
                Some(Request::OpenSettings(tab.map(str::to_string)))
            }
            INSTALL_EXTENSION => parse_install_ext_request(data?).map(Request::InstallExtension),
            QUERY_DEFAULT_APP => parse_query_default_app(data?).map(|(hwnd, ext)| Request::QueryDefaultApp { hwnd, ext }),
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

/// Extensions that [`OPEN_EXTERNAL`] must never shell-execute (executables, scripts,
/// installers, shortcuts, control panel applets).
const BLOCKED_EXTERNAL_EXTS: &[&str] = &[
    "exe", "bat", "cmd", "ps1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "msi", "msp", "lnk", "scr", "com", "pif",
    "hta", "cpl",
];

/// True if `path` has a blocked executable/script extension or an alternate data stream suffix.
pub fn is_blocked_external_ext(path: &Path) -> bool {
    let text = path.to_string_lossy();
    // Reject alternate data streams (e.g. `doc.txt:evil.exe` or `a.exe::$DATA`).
    if text.get(2..).is_some_and(|rest| rest.contains(':')) {
        return true;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let trimmed = name.trim_end_matches(['.', ' ']);
    let Some((_, ext)) = trimmed.rsplit_once('.') else {
        return false;
    };
    let ext_lower = ext.to_ascii_lowercase();
    BLOCKED_EXTERNAL_EXTS.contains(&ext_lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handover::{query_default_app, sibling_request, viewer_path_request, word_pdf_request};

    #[test]
    fn open_external_and_reveal_explorer_require_structured_payload_and_window() {
        let valid_drive = Path::new(r"D:\Docs\报告 2026.docx");
        let valid_unc = Path::new(r"\\fileserver\share\spec.pdf");
        let open_msg = viewer_path_request(1234, 0x0010_0420, 0x1a4, valid_drive);
        let reveal_msg = viewer_path_request(1234, 0x0010_0420, 0, valid_unc);
        assert!(matches!(
            read(Window::Helper, OPEN_EXTERNAL, Some(&open_msg)),
            Some(Request::OpenExternal(req)) if req.pid == 1234 && req.hwnd == 0x0010_0420 && req.anchor == 0x1a4 && req.path == valid_drive
        ));
        assert!(matches!(
            read(Window::Helper, REVEAL_EXPLORER, Some(&reveal_msg)),
            Some(Request::RevealExplorer(req)) if req.pid == 1234 && req.hwnd == 0x0010_0420 && req.anchor == 0 && req.path == valid_unc
        ));

        // Wrong window refused.
        assert!(read(Window::DecoderBroker, OPEN_EXTERNAL, Some(&open_msg)).is_none());
        assert!(read(Window::DecoderBroker, REVEAL_EXPLORER, Some(&reveal_msg)).is_none());

        // Unauthenticated raw paths, bad handles, missing fields, or unsafe paths refused.
        for bad in [
            None,
            Some(""),
            Some(r"D:\Docs\raw_path_bypass.pdf"),
            Some(r"\\attacker\share\ntlm.pdf"),
            Some("0|100|4|C:\\a.txt"),
            Some("12|0|4|C:\\a.txt"),
            Some("12|100|-4|C:\\a.txt"),
            Some("12|100|6|C:\\a.txt"),
            Some("12|100|4|relative\\a.txt"),
            Some("12|100|4|C:\\"),
            Some(r"12|100|4|\\.\pipe\qview"),
            Some(r"12|100|4|\\?\C:\a.txt"),
            Some("12|100|4|C:\\a\0b.txt"),
            Some("12|100|4|--flag"),
        ] {
            assert!(read(Window::Helper, OPEN_EXTERNAL, bad).is_none(), "OPEN_EXTERNAL accepted {bad:?}");
            assert!(read(Window::Helper, REVEAL_EXPLORER, bad).is_none(), "REVEAL_EXPLORER accepted {bad:?}");
        }
    }

    #[test]
    fn blocked_external_extensions_are_caught() {
        for blocked in [
            r"C:\Temp\evil.exe",
            r"C:\Temp\evil.BAT",
            r"C:\Temp\evil.cmd",
            r"C:\Temp\evil.ps1",
            r"C:\Temp\evil.vbs",
            r"C:\Temp\evil.vbe",
            r"C:\Temp\evil.js",
            r"C:\Temp\evil.jse",
            r"C:\Temp\evil.wsf",
            r"C:\Temp\evil.wsh",
            r"C:\Temp\evil.msi",
            r"C:\Temp\evil.msp",
            r"C:\Temp\evil.lnk",
            r"C:\Temp\evil.scr",
            r"C:\Temp\evil.com",
            r"C:\Temp\evil.pif",
            r"C:\Temp\evil.hta",
            r"C:\Temp\evil.cpl",
            r"C:\Temp\evil.exe. ",
            r"C:\Temp\safe.txt:evil.exe",
        ] {
            assert!(is_blocked_external_ext(Path::new(blocked)), "must block {blocked}");
        }
        for safe in [r"D:\Docs\report.pdf", r"D:\Docs\notes.md", r"D:\Docs\sheet.xlsx", r"D:\Docs\README"] {
            assert!(!is_blocked_external_ext(Path::new(safe)), "must allow {safe}");
        }
    }

    #[test]
    fn open_settings_and_query_default_app_only_on_helper() {
        assert!(matches!(read(Window::Helper, OPEN_SETTINGS, None), Some(Request::OpenSettings(None))));
        assert!(matches!(read(Window::Helper, OPEN_SETTINGS, Some("")), Some(Request::OpenSettings(None))));
        assert!(matches!(
            read(Window::Helper, OPEN_SETTINGS, Some("extensions")),
            Some(Request::OpenSettings(Some(ref t))) if t == "extensions"
        ));
        assert!(read(Window::DecoderBroker, OPEN_SETTINGS, None).is_none());

        let q = query_default_app(0x1234, ".md");
        assert!(matches!(
            read(Window::Helper, QUERY_DEFAULT_APP, Some(&q)),
            Some(Request::QueryDefaultApp { hwnd: 0x1234, ext }) if ext == "md"
        ));
        assert!(read(Window::DecoderBroker, QUERY_DEFAULT_APP, Some(&q)).is_none());
        assert!(read(Window::Helper, QUERY_DEFAULT_APP, Some("0|md")).is_none());
    }

    #[test]
    fn word_pdf_only_on_broker_and_refuses_bad_handles_or_paths() {
        let path = Path::new(r"C:\Work\设计文档.docx");
        let msg = word_pdf_request(4321, 0x0020_1000, 0x1a4, path);
        assert!(matches!(
            read(Window::DecoderBroker, WORD_PDF_REQUEST, Some(&msg)),
            Some(Request::WordPdf(req)) if req.pid == 4321 && req.hwnd == 0x0020_1000 && req.anchor == 0x1a4 && req.path == path
        ));
        assert!(read(Window::Helper, WORD_PDF_REQUEST, Some(&msg)).is_none());

        for bad in [
            None,
            Some(""),
            Some("12|100|C:\\a.docx"),
            Some("0|100|4|C:\\a.docx"),
            Some("12|0|4|C:\\a.docx"),
            Some("12|100|-4|C:\\a.docx"),
            Some("12|100|6|C:\\a.docx"),
            Some("12|100|4|relative.docx"),
            Some(r"12|100|4|\\.\pipe\x"),
            Some("12|100|4|C:\\a\0.docx"),
            Some("abc|100|4|C:\\a.docx"),
        ] {
            assert!(read(Window::DecoderBroker, WORD_PDF_REQUEST, bad).is_none(), "WORD_PDF_REQUEST accepted {bad:?}");
        }
    }

    #[test]
    fn navigate_sibling_only_on_helper_and_validates_payload() {
        let local = Path::new(r"D:\Photos\01_cover.png");
        let unc = Path::new(r"\\fileserver\share\slides\10_end.pptx");
        let prev_msg = sibling_request(2468, 0x0010_0800, 0x1a4, -1, local);
        let next_msg = sibling_request(2468, 0x0010_0800, 0, 1, unc);

        assert!(matches!(
            read(Window::Helper, NAVIGATE_SIBLING, Some(&prev_msg)),
            Some(Request::NavigateSibling(req))
                if req.pid == 2468 && req.hwnd == 0x0010_0800 && req.anchor == 0x1a4 && req.dir == -1 && req.path == local
        ));
        assert!(matches!(
            read(Window::Helper, NAVIGATE_SIBLING, Some(&next_msg)),
            Some(Request::NavigateSibling(req))
                if req.pid == 2468 && req.hwnd == 0x0010_0800 && req.anchor == 0 && req.dir == 1 && req.path == unc
        ));

        // Must never be accepted on the decoder broker window.
        assert!(read(Window::DecoderBroker, NAVIGATE_SIBLING, Some(&prev_msg)).is_none());
        assert!(read(Window::DecoderBroker, NAVIGATE_SIBLING, Some(&next_msg)).is_none());

        for bad in [
            None,
            Some(""),
            Some(r"D:\Photos\01_cover.png"),
            Some(r"0|100|4|1|C:\a.txt"),
            Some(r"12|0|4|1|C:\a.txt"),
            Some(r"12|100|-4|1|C:\a.txt"),
            Some(r"12|100|6|1|C:\a.txt"),
            Some(r"12|100|zz|1|C:\a.txt"),
            Some(r"12|100|4|0|C:\a.txt"),
            Some(r"12|100|4|2|C:\a.txt"),
            Some(r"12|100|4|-2|C:\a.txt"),
            Some(r"12|100|4|next|C:\a.txt"),
            Some(r"12|100|4|1|relative\a.txt"),
            Some(r"12|100|4|1|C:\"),
            Some(r"12|100|4|1|\\.\pipe\qview"),
            Some(r"12|100|4|1|\\?\C:\a.txt"),
            Some("12|100|4|1|C:\\a\0b.txt"),
            Some("12|100|4|1|--flag"),
        ] {
            assert!(
                read(Window::Helper, NAVIGATE_SIBLING, bad).is_none(),
                "NAVIGATE_SIBLING accepted {bad:?}"
            );
        }
    }
}
