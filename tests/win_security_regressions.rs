//! Wave 1 & Wave 2 security and functional regression tests through `qlite`'s public APIs:
//! - Helper IPC intake & handover validation (`OPEN_EXTERNAL`, `REVEAL_EXPLORER`, `WORD_PDF_REQUEST`,
//!   `WORD_PDF_READY`, `QUERY_DEFAULT_APP`, dangerous external extensions).
//! - AppContainer folder-anchor grant rules (`:Zone.Identifier` vs arbitrary ADS, traversal, sibling prefix).
//! - CLI `file:///` URI normalization vs plain local paths containing `#`.
//! - Document engine regressions (CJK wrapping & search, UTF-8/GBK CSV search, Markdown links/checkboxes/search,
//!   and FileCard `force_text_available` + compact size formatting).

mod support;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

use qlite::cli::{normalize_file_arg, parse, Remote, Role};
use qlite::documents::{
    self, file_card,
    locale::{self, Locale},
    page_stack,
    platform::{Platform, PORTABLE},
    Color, FixedMeasure, Host, Item, Measure, OpenContext, Rect, TextStyle, Viewport,
};
use qlite::handover::{
    default_app_reply, parse_default_app_reply, parse_query_default_app, parse_shell_icon_request,
    parse_viewer_path_request, parse_word_pdf_ready, parse_word_pdf_request, query_default_app,
    shell_icon_request, viewer_path_request, word_pdf_ready, word_pdf_request, FileKind,
    WordPdfReady, OPEN_EXTERNAL, OPEN_SETTINGS, QUERY_DEFAULT_APP, REVEAL_EXPLORER,
    SHELL_ICON_REQUEST, WORD_PDF_REQUEST,
};
use qlite::helper::grant::{anchor_for, child_under_dir, grant, Anchor, Grant, Refusal};
use qlite::helper::intake::{is_blocked_external_ext, read, Request, Window};
use support::TempDir;

// ---------------------------------------------------------------------------------------------
// 1. Helper intake & handover security contracts

#[test]
fn open_external_and_reveal_explorer_reject_raw_paths_bad_handles_and_wrong_window() {
    let valid_local = Path::new(r"D:\Docs\项目报告.pdf");
    let valid_unc = Path::new(r"\\fileserver\share\spec.docx");
    let open_msg = viewer_path_request(2468, 0x0012_0400, 0x1a4, valid_local);
    let reveal_msg = viewer_path_request(2468, 0x0012_0400, 0, valid_unc);

    assert!(matches!(
        read(Window::Helper, OPEN_EXTERNAL, Some(&open_msg)),
        Some(Request::OpenExternal(req))
            if req.pid == 2468 && req.hwnd == 0x0012_0400 && req.anchor == 0x1a4 && req.path == valid_local
    ));
    assert!(matches!(
        read(Window::Helper, REVEAL_EXPLORER, Some(&reveal_msg)),
        Some(Request::RevealExplorer(req))
            if req.pid == 2468 && req.hwnd == 0x0012_0400 && req.anchor == 0 && req.path == valid_unc
    ));

    // Must never be accepted on the decoder broker window.
    assert!(read(Window::DecoderBroker, OPEN_EXTERNAL, Some(&open_msg)).is_none());
    assert!(read(Window::DecoderBroker, REVEAL_EXPLORER, Some(&reveal_msg)).is_none());

    // Raw paths, pseudo-handles (-1/-2/-4), unaligned handles, zero pid/hwnd, and unsafe paths.
    for bad in [
        None,
        Some(""),
        Some(r"D:\Docs\raw_path_bypass.pdf"),
        Some(r"\\attacker\share\ntlm.docx"),
        Some(r"0|100|4|C:\a.pdf"),
        Some(r"42|0|4|C:\a.pdf"),
        Some(r"42|100|-1|C:\a.pdf"),
        Some(r"42|100|-2|C:\a.pdf"),
        Some(r"42|100|-4|C:\a.pdf"),
        Some(r"42|100|6|C:\a.pdf"),
        Some(r"42|100|3|C:\a.pdf"),
        Some(r"42|100||C:\a.pdf"),
        Some(r"42|100|zz|C:\a.pdf"),
        Some(r"42|100|4|relative\doc.pdf"),
        Some(r"42|100|4|\\.\pipe\qview"),
        Some(r"42|100|4|\\?\C:\a.pdf"),
        Some("42|100|4|C:\\a\0b.pdf"),
        Some("42|100|4|--helper"),
    ] {
        assert!(read(Window::Helper, OPEN_EXTERNAL, bad).is_none(), "OPEN_EXTERNAL accepted {bad:?}");
        assert!(read(Window::Helper, REVEAL_EXPLORER, bad).is_none(), "REVEAL_EXPLORER accepted {bad:?}");
        if let Some(raw) = bad {
            assert!(parse_viewer_path_request(raw).is_none(), "parse_viewer_path_request accepted {raw:?}");
        }
    }
}

#[test]
fn open_external_blocks_executable_extensions_trailing_dots_and_ads() {
    for dangerous in [
        r"C:\Temp\dropper.exe",
        r"C:\Temp\dropper.EXE",
        r"C:\Temp\run.bat",
        r"C:\Temp\run.cmd",
        r"C:\Temp\script.ps1",
        r"C:\Temp\script.Ps1",
        r"C:\Temp\hook.vbs",
        r"C:\Temp\hook.vbe",
        r"C:\Temp\payload.js",
        r"C:\Temp\payload.jse",
        r"C:\Temp\job.wsf",
        r"C:\Temp\job.wsh",
        r"C:\Temp\install.msi",
        r"C:\Temp\patch.msp",
        r"C:\Temp\shortcut.lnk",
        r"C:\Temp\saver.scr",
        r"C:\Temp\legacy.com",
        r"C:\Temp\legacy.pif",
        r"C:\Temp\app.hta",
        r"C:\Temp\panel.cpl",
        r"C:\Temp\tricky.exe.",
        r"C:\Temp\tricky.bat. . ",
        r"C:\Temp\safe.txt:evil.exe",
        r"C:\Temp\safe.pdf:Zone.Identifier",
        r"C:\Temp\safe.md::$DATA",
    ] {
        assert!(is_blocked_external_ext(Path::new(dangerous)), "must block {dangerous}");
    }

    for safe in [
        r"D:\Docs\spec.pdf",
        r"D:\Docs\README.md",
        r"D:\Docs\table.xlsx",
        r"D:\Docs\photo.png",
        r"D:\Docs\Makefile",
    ] {
        assert!(!is_blocked_external_ext(Path::new(safe)), "must allow {safe}");
    }
}

#[test]
fn word_pdf_request_requires_valid_anchor_and_broker_window() {
    let doc_path = Path::new(r"D:\Work\方案评审.docx");
    let valid = word_pdf_request(4321, 0x0020_1000, 0x1c0, doc_path);

    assert!(matches!(
        read(Window::DecoderBroker, WORD_PDF_REQUEST, Some(&valid)),
        Some(Request::WordPdf(req))
            if req.pid == 4321 && req.hwnd == 0x0020_1000 && req.anchor == 0x1c0 && req.path == doc_path
    ));
    // Helper window must reject WORD_PDF_REQUEST.
    assert!(read(Window::Helper, WORD_PDF_REQUEST, Some(&valid)).is_none());

    // Old 3-field payload without anchor, zero pid/hwnd, negative/pseudo/odd anchor, bad paths.
    for bad in [
        None,
        Some(""),
        Some(r"4321|1000|D:\Work\missing_anchor.docx"),
        Some(r"0|1000|4|D:\Work\a.docx"),
        Some(r"4321|0|4|D:\Work\a.docx"),
        Some(r"4321|1000|-1|D:\Work\a.docx"),
        Some(r"4321|1000|-4|D:\Work\a.docx"),
        Some(r"4321|1000|6|D:\Work\a.docx"),
        Some(r"4321|1000|abc|D:\Work\a.docx"),
        Some(r"4321|1000|4|relative.docx"),
        Some(r"4321|1000|4|\\.\pipe\word"),
        Some(r"4321|1000|4|\\?\D:\Work\a.docx"),
        Some("4321|1000|4|D:\\Work\\a\0.docx"),
    ] {
        assert!(read(Window::DecoderBroker, WORD_PDF_REQUEST, bad).is_none(), "WORD_PDF_REQUEST accepted {bad:?}");
        if let Some(raw) = bad {
            assert!(parse_word_pdf_request(raw).is_none(), "parse_word_pdf_request accepted {raw:?}");
        }
    }

    // WORD_PDF_READY round-trip and malformed-payload rejection.
    let ok_ready = word_pdf_ready(0x1a4, "ok", doc_path);
    assert_eq!(
        parse_word_pdf_ready(&ok_ready),
        Some(WordPdfReady { handle: 0x1a4, status: "ok".into(), path: doc_path.to_path_buf() })
    );
    let err_ready = word_pdf_ready(0, "Word unavailable", doc_path);
    assert_eq!(
        parse_word_pdf_ready(&err_ready),
        Some(WordPdfReady { handle: 0, status: "Word unavailable".into(), path: doc_path.to_path_buf() })
    );
    for bad_ready in [
        r"0||D:\Work\a.docx",
        r"-4|ok|D:\Work\a.docx",
        r"6|ok|D:\Work\a.docx",
        r"8|error|D:\Work\a.docx",
        r"8|ok|relative.docx",
    ] {
        assert!(parse_word_pdf_ready(bad_ready).is_none(), "parse_word_pdf_ready accepted {bad_ready:?}");
    }

    // OPEN_SETTINGS and QUERY_DEFAULT_APP stay Helper-only and validated.
    assert!(matches!(read(Window::Helper, OPEN_SETTINGS, None), Some(Request::OpenSettings(None))));
    assert!(matches!(
        read(Window::Helper, OPEN_SETTINGS, Some("extensions")),
        Some(Request::OpenSettings(Some(ref t))) if t == "extensions"
    ));

    // SHELL_ICON_REQUEST is DecoderBroker-only and strictly bounds pid, pixel size, and icon key.
    let dir_icon = shell_icon_request(4321, 25, "__dir__");
    assert!(matches!(
        read(Window::DecoderBroker, SHELL_ICON_REQUEST, Some(&dir_icon)),
        Some(Request::ShellIcon(req)) if req.pid == 4321 && req.px == 25 && req.key == "__dir__"
    ));
    let ext_icon = shell_icon_request(4321, 60, "docx");
    assert!(matches!(
        read(Window::DecoderBroker, SHELL_ICON_REQUEST, Some(&ext_icon)),
        Some(Request::ShellIcon(req)) if req.pid == 4321 && req.px == 60 && req.key == "docx"
    ));
    assert!(read(Window::Helper, SHELL_ICON_REQUEST, Some(&dir_icon)).is_none());
    for bad_icon in [
        None,
        Some(""),
        Some("0|25|txt"),
        Some("4321|15|txt"),
        Some("4321|129|txt"),
        Some("4321|25|../etc"),
        Some("4321|25|a\\b"),
        Some("4321|25|DOCX"),
        Some("4321|25|__fake__"),
        Some("4321|25|txt|extra"),
    ] {
        assert!(read(Window::DecoderBroker, SHELL_ICON_REQUEST, bad_icon).is_none(), "SHELL_ICON_REQUEST accepted {bad_icon:?}");
        if let Some(raw) = bad_icon {
            assert!(parse_shell_icon_request(raw).is_none(), "parse_shell_icon_request accepted {raw:?}");
        }
    }
    assert!(read(Window::DecoderBroker, OPEN_SETTINGS, None).is_none());
    let query = query_default_app(0x2222, ".MD");
    assert_eq!(parse_query_default_app(&query), Some((0x2222, "md".to_string())));
    assert!(matches!(
        read(Window::Helper, QUERY_DEFAULT_APP, Some(&query)),
        Some(Request::QueryDefaultApp { hwnd: 0x2222, ext }) if ext == "md"
    ));
    assert!(read(Window::DecoderBroker, QUERY_DEFAULT_APP, Some(&query)).is_none());
    let reply = default_app_reply(".md", "QView");
    assert_eq!(parse_default_app_reply(&reply), Some(("md".to_string(), "QView".to_string())));
}

// ---------------------------------------------------------------------------------------------
// 2. Folder-anchor grant rules (ADS, traversal, sibling-prefix protection)

#[test]
fn folder_anchor_permits_zone_identifier_while_blocking_evil_ads_traversal_and_sibling_prefixes() {
    let anchor = Some(Anchor { real: r"C:\dir", is_dir: true });

    // Direct and nested children, plus exact `:Zone.Identifier` ADS on direct and nested children.
    assert_eq!(
        grant(FileKind::File, r"C:\dir\report.pdf", anchor, false),
        Grant::OpenBeside(PathBuf::from(r"C:\dir\report.pdf"))
    );
    assert_eq!(
        grant(FileKind::File, r"C:\dir\sub\deep\note.md", anchor, false),
        Grant::OpenBeside(PathBuf::from(r"C:\dir\sub\deep\note.md"))
    );
    assert_eq!(
        grant(FileKind::File, r"C:\dir\tool.exe:Zone.Identifier", anchor, false),
        Grant::OpenBeside(PathBuf::from(r"C:\dir\tool.exe:Zone.Identifier"))
    );
    assert_eq!(
        grant(FileKind::File, r"c:/DIR/sub/nested.zip:Zone.Identifier", anchor, false),
        Grant::OpenBeside(PathBuf::from(r"C:\dir\sub\nested.zip:Zone.Identifier"))
    );

    // Arbitrary ADS (`:evil`, wrong case, `:$DATA`, double colon), `..` traversal, and sibling prefix (`C:\dir2`).
    for blocked in [
        r"C:\dir\tool.exe:evil",
        r"C:\dir\sub\note.md:evil",
        r"C:\dir\tool.exe:zone.identifier",
        r"C:\dir\tool.exe:Zone.Identifier:$DATA",
        r"C:\dir\tool.exe:extra:Zone.Identifier",
        r"C:\dir\sub\:Zone.Identifier",
        r"C:\dir:Zone.Identifier",
        r"C:\dir\:Zone.Identifier",
        r"C:\dir\..\secret.txt",
        r"C:\dir\sub\..\secret.txt",
        r"C:\dir\..\secret.txt:Zone.Identifier",
        r"C:\dir\.\note.md",
        r"C:\dir\\note.md",
        r"C:\dir2\escape.txt",
        r"C:\dir2\escape.txt:Zone.Identifier",
        r"C:\dir_sibling\a.md",
    ] {
        assert_eq!(
            grant(FileKind::File, blocked, anchor, false),
            Grant::Refuse(Refusal::NotBeside),
            "folder anchor must refuse {blocked}"
        );
    }

    // `child_under_dir` itself blocks every ADS, traversal, and sibling prefix.
    assert_eq!(child_under_dir(r"C:\dir", r"C:\dir2\a.txt"), None);
    assert_eq!(child_under_dir(r"C:\dir", r"C:\dir\..\secret.txt"), None);
    assert_eq!(child_under_dir(r"C:\dir", r"C:\dir\a.txt:Zone.Identifier"), None);

    // Folder and Picture kinds never accept `:Zone.Identifier` or sibling prefixes.
    assert_eq!(
        grant(FileKind::Folder, r"C:\dir\sub:Zone.Identifier", anchor, false),
        Grant::Refuse(Refusal::OtherFolder)
    );
    assert_eq!(
        grant(FileKind::Folder, r"C:\dir2\sub", anchor, false),
        Grant::Refuse(Refusal::OtherFolder)
    );
    assert_eq!(
        grant(FileKind::Picture, r"C:\dir\img.png:Zone.Identifier", anchor, false),
        Grant::Refuse(Refusal::NotAPicture)
    );

    // `anchor_for` picks the folder anchor for nested children and their `:Zone.Identifier` streams.
    let given = [Path::new(r"C:\dir"), Path::new(r"D:\other\recent.txt")];
    assert_eq!(anchor_for(&given, FileKind::File, Path::new(r"C:\dir\sub\tool.exe:Zone.Identifier")), Some(0));
    assert_eq!(anchor_for(&given, FileKind::File, Path::new(r"C:\dir2\other.txt")), Some(1));
}

// ---------------------------------------------------------------------------------------------
// 3. CLI `file:///` URI & `#L...` anchor normalization

#[test]
fn cli_normalizes_file_uris_and_preserves_plain_local_hash_paths() {
    assert_eq!(
        normalize_file_arg("file:///C:/Docs/QView/%E4%B8%AD%E6%96%87.md#L12-L34"),
        PathBuf::from(r"C:\Docs\QView\中文.md")
    );
    assert_eq!(
        normalize_file_arg("file:///C:/Users/foo/hello%20world/%E4%B8%AD%E6%96%87.md?mode=raw#L10-L20"),
        PathBuf::from(r"C:\Users\foo\hello world\中文.md")
    );
    assert_eq!(
        normalize_file_arg("file:///C:/docs/C%23Guide.md#L5-L9"),
        PathBuf::from(r"C:\docs\C#Guide.md")
    );
    assert_eq!(
        normalize_file_arg("file://localhost/D:/Docs/%E6%B5%8B%E8%AF%95.pdf#page=2"),
        PathBuf::from(r"D:\Docs\测试.pdf")
    );
    assert_eq!(
        normalize_file_arg("file://server/share/%E6%B5%8B%E8%AF%95/doc%201.pdf#L1"),
        PathBuf::from(r"\\server\share\测试\doc 1.pdf")
    );

    // Normal local paths (including literal `#` in filenames) stay completely untouched.
    assert_eq!(normalize_file_arg(r"C:\docs\C#Guide.md"), PathBuf::from(r"C:\docs\C#Guide.md"));
    assert_eq!(normalize_file_arg(r"D:\foo\bar.md"), PathBuf::from(r"D:\foo\bar.md"));
    assert_eq!(normalize_file_arg(r"\\server\share\C#Note.txt"), PathBuf::from(r"\\server\share\C#Note.txt"));

    // End-to-end `cli::parse` across Viewer, `--toggle`, and `--switch`.
    let uri = "file:///C:/Docs/QView/%E4%B8%AD%E6%96%87.md#L12-L34".to_string();
    let want = PathBuf::from(r"C:\Docs\QView\中文.md");
    assert!(matches!(parse(vec![uri.clone()]), Role::Viewer(v) if v.file == want && !v.toggle));
    assert!(matches!(parse(vec!["--toggle".into(), uri.clone()]), Role::Viewer(v) if v.file == want && v.toggle));
    assert_eq!(parse(vec!["--switch".into(), uri]), Role::Remote(Remote::Switch(want, None)));
}

// ---------------------------------------------------------------------------------------------
// 4. Document engine regressions: CJK text wrapping & search, UTF-8/GBK CSV, Markdown, FileCard

fn is_cjk_wide(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x2E80..=0x303E
            | 0x3040..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
    )
}

struct CjkMeasure;

impl Measure for CjkMeasure {
    fn text_width(&self, text: &str, style: &TextStyle) -> i32 {
        let narrow = (style.size as f32 * 0.6).ceil() as i32;
        let wide = narrow * 2;
        text.chars().map(|c| if is_cjk_wide(c) { wide } else { narrow }).sum()
    }

    fn line_height(&self, style: &TextStyle) -> i32 {
        FixedMeasure.line_height(style)
    }
}

#[test]
fn cjk_text_wrapping_and_ctrl_f_search_hits() {
    let dir = TempDir::new("reg-cjk-text");
    let p = dir.join("cjk.txt");
    let body = format!("{}\n第二行说明文本\n第三行包含目标关键词与EnglishMixed\n", "中文排版换行测试".repeat(12));
    std::fs::write(&p, body.as_bytes()).unwrap();

    let mut doc = documents::open(&p, &OpenContext::default());
    assert_eq!(doc.kind(), "text");
    assert_eq!(doc.encoding_label(), Some("UTF-8"));

    let narrow = Viewport::new(220, 400);
    let f = doc.view(&narrow, &CjkMeasure);
    assert!(f.texts().len() > 3, "long CJK line must wrap cleanly: {:?}", f.texts());
    for item in &f.items {
        if let Item::Text { rect, text, style } = item {
            assert!(
                CjkMeasure.text_width(text.trim_end(), style) <= rect.w,
                "wrapped CJK row overflowed rect: {text:?}"
            );
        }
    }

    let vp = Viewport::new(600, 500);
    let hits = doc.search("目标关键词", &vp, &CjkMeasure);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label.as_deref(), Some("第 3 行"));
    assert!(hits[0].y > 0);

    let ascii_hits = doc.search("englishmixed", &vp, &CjkMeasure);
    assert_eq!(ascii_hits.len(), 1);
    assert_eq!(ascii_hits[0].label.as_deref(), Some("第 3 行"));

    doc.set_search_highlight("目标关键词", Some(0));
    let hf = doc.view(&vp, &CjkMeasure);
    assert!(
        hf.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == Color::hex(0xFFBF47))),
        "active Chinese search match must paint highlight fill"
    );

    assert_eq!(doc.toggle_wrap(), Some(false));
    let unwrapped = doc.view(&narrow, &CjkMeasure);
    assert!(unwrapped.extent.width > narrow.width);
    assert_eq!(doc.toggle_wrap(), Some(true));
}

#[cfg(windows)]
fn gbk_decode(bytes: &[u8]) -> String {
    use windows::Win32::Globalization::{MultiByteToWideChar, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
    if bytes.is_empty() {
        return String::new();
    }
    const CP_GBK: u32 = 936;
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    let n = unsafe { MultiByteToWideChar(CP_GBK, flags, bytes, None) };
    if n <= 0 {
        return String::new();
    }
    let mut wide = vec![0u16; n as usize];
    let n = unsafe { MultiByteToWideChar(CP_GBK, flags, bytes, Some(&mut wide)) };
    String::from_utf16_lossy(&wide[..n.max(0) as usize])
}

#[cfg(not(windows))]
fn gbk_decode(bytes: &[u8]) -> String {
    match bytes {
        b"\xB3\xC7\xCA\xD0" => "城市".to_string(),
        b"\xCF\xFA\xC1\xBF" => "销量".to_string(),
        b"\xB1\xB1\xBE\xA9" => "北京".to_string(),
        b"\xC9\xCF\xBA\xA3" => "上海".to_string(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn ensure_gbk_locale() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = locale::install(Locale {
            local_time: |utc| utc,
            ansi_decode: gbk_decode,
            codepage_decode: |_, _| None,
        });
    });
}

#[test]
fn utf8_and_gbk_csv_search_find_and_highlight_chinese_cells() {
    ensure_gbk_locale();
    let dir = TempDir::new("reg-csv-search");
    let vp = Viewport::new(800, 400);

    // UTF-8 CSV (with BOM).
    let utf8_path = dir.join("utf8.csv");
    std::fs::write(&utf8_path, "\u{feff}城市,负责人,备注\n北京,张三,核心研发\n上海,李四,Alpha测试\n").unwrap();
    let mut utf8_doc = documents::open(&utf8_path, &OpenContext::default());
    assert_eq!(utf8_doc.kind(), "csv");
    let hits = utf8_doc.search("核心研发", &vp, &FixedMeasure);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label.as_deref(), Some("C2"));
    let ci_hits = utf8_doc.search("alpha", &vp, &FixedMeasure);
    assert_eq!(ci_hits.len(), 1);
    assert_eq!(ci_hits[0].label.as_deref(), Some("C3"));
    utf8_doc.set_search_highlight("核心研发", Some(0));
    let uf = utf8_doc.view(&vp, &FixedMeasure);
    assert!(uf.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == Color::hex(0xFFBF47))));

    // GBK (CP936) CSV: "城市,销量\r\n北京,120\r\n上海,350\r\n".
    let gbk_path = dir.join("gbk.csv");
    let gbk_bytes: &[u8] = b"\xB3\xC7\xCA\xD0,\xCF\xFA\xC1\xBF\r\n\xB1\xB1\xBE\xA9,120\r\n\xC9\xCF\xBA\xA3,350\r\n";
    std::fs::write(&gbk_path, gbk_bytes).unwrap();
    let mut gbk_doc = documents::open(&gbk_path, &OpenContext::default());
    assert_eq!(gbk_doc.kind(), "csv");
    let gbk_hits = gbk_doc.search("上海", &vp, &FixedMeasure);
    assert_eq!(gbk_hits.len(), 1);
    assert_eq!(gbk_hits[0].label.as_deref(), Some("A3"));
    gbk_doc.set_search_highlight("上海", Some(0));
    let gf = gbk_doc.view(&vp, &FixedMeasure);
    let gbk_texts = gf.texts();
    assert!(gbk_texts.contains(&"城市") && gbk_texts.contains(&"北京") && gbk_texts.contains(&"上海"), "{gbk_texts:?}");
    assert!(gf.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == Color::hex(0xFFBF47))));
}

#[test]
fn markdown_links_uniform_checkboxes_and_ctrl_f_search() {
    static OPENED_URL: Mutex<Option<String>> = Mutex::new(None);
    fn capture_url(url: &str) {
        *OPENED_URL.lock().unwrap() = Some(url.to_string());
    }
    static LINK_PLATFORM: Platform = Platform { open_url: capture_url, ..PORTABLE };
    const LINK_HOST: Host = Host { platform: &LINK_PLATFORM, ..Host::INLINE };

    let dir = TempDir::new("reg-md");
    let p = dir.join("guide.md");
    let md = "\
# 回归指南

打开 [官方主页](https://example.com/qview) 或 [恶意脚本](javascript:alert(1))。

- [x] 已完成安全加固
- [ ] 待补齐回归用例
";
    std::fs::write(&p, md).unwrap();

    let ctx = OpenContext { host: LINK_HOST, ..OpenContext::default() };
    let mut doc = documents::open(&p, &ctx);
    assert_eq!(doc.kind(), "markdown");
    let vp = Viewport::new(900, 800);
    let f = doc.view(&vp, &FixedMeasure);

    // Safe HTTPS link is clickable and dispatches to `open_url`.
    let safe_rect = f
        .items
        .iter()
        .find_map(|i| match i {
            Item::Text { rect, text, .. } if text == "官方主页" => Some(*rect),
            _ => None,
        })
        .expect("safe link text");
    let (sx, sy) = (safe_rect.x + safe_rect.w / 2, safe_rect.y + safe_rect.h / 2);
    *OPENED_URL.lock().unwrap() = None;
    assert!(doc.clickable_at(&vp, &FixedMeasure, sx, sy));
    assert!(doc.click(&vp, &FixedMeasure, sx, sy).is_some());
    assert_eq!(OPENED_URL.lock().unwrap().as_deref(), Some("https://example.com/qview"));

    // Unsafe `javascript:` link is never clickable.
    let unsafe_rect = f
        .items
        .iter()
        .find_map(|i| match i {
            Item::Text { rect, text, .. } if text == "恶意脚本" => Some(*rect),
            _ => None,
        })
        .expect("unsafe link text");
    assert!(!doc.clickable_at(&vp, &FixedMeasure, unsafe_rect.x + 2, unsafe_rect.y + 2));

    // Checked and unchecked vector task-list boxes share identical square geometry.
    let boxes: Vec<Rect> = f
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Text { rect, text, style } if style.hidden && (text == "\u{2611}" || text == "\u{2610}") => Some(*rect),
            _ => None,
        })
        .collect();
    assert_eq!(boxes.len(), 2);
    assert_eq!(boxes[0].w, boxes[0].h);
    assert_eq!((boxes[0].w, boxes[0].h), (boxes[1].w, boxes[1].h));

    // In-document search locates Chinese text and highlights the active match.
    let hits = doc.search("安全加固", &vp, &FixedMeasure);
    assert_eq!(hits.len(), 1);
    doc.set_search_highlight("安全加固", Some(0));
    let hf = doc.view(&vp, &FixedMeasure);
    assert!(hf.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == Color::hex(0xFFBF47))));
}

#[test]
fn file_card_force_text_eligibility_and_size_unit_formatting() {
    assert_eq!(file_card::size_text(0), "0 bytes");
    assert_eq!(file_card::size_text(1), "1 byte");
    assert_eq!(file_card::size_text(107), "107 bytes");
    assert_eq!(file_card::size_text(1024), "1.0 KB");
    assert_eq!(file_card::size_text(3 * 1024 * 1024), "3.0 MB");

    assert_eq!(file_card::size_text_short(0), "0 B");
    assert_eq!(file_card::size_text_short(1), "1 B");
    assert_eq!(file_card::size_text_short(107), "107 B");
    assert_eq!(file_card::size_text_short(1024), "1.0 KB");
    assert_eq!(file_card::size_text_short(3 * 1024 * 1024), "3.0 MB");

    let dir = TempDir::new("reg-file-card");
    let vp = Viewport::new(700, 500);

    // Non-empty unknown binary file <= 2 MB offers force-text preview.
    let small = dir.join("blob.unknownbin");
    std::fs::write(&small, vec![0u8; 107]).unwrap();
    let mut small_doc = documents::open(&small, &OpenContext::default());
    assert_eq!(small_doc.kind(), "file-card");
    assert!(small_doc.force_text_available());

    // Modern chrome renders compact `B` units alongside all three action buttons.
    page_stack::set_show_label(false);
    let modern_texts = small_doc.view(&vp, &FixedMeasure).texts().into_iter().map(str::to_string).collect::<Vec<_>>();
    page_stack::set_show_label(true);
    assert!(modern_texts.iter().any(|t| t.contains("107 B")), "{modern_texts:?}");
    assert!(modern_texts.iter().any(|t| t == "用默认应用打开"));
    assert!(modern_texts.iter().any(|t| t == "定位文件"));
    assert!(modern_texts.iter().any(|t| t == "按纯文本查看"));

    // Legacy headless mode preserves `bytes` unit formatting.
    let legacy_texts = small_doc.view(&vp, &FixedMeasure).texts().into_iter().map(str::to_string).collect::<Vec<_>>();
    assert!(legacy_texts.iter().any(|t| t.contains("107 bytes")), "{legacy_texts:?}");

    // Empty unknown file, > 2 MB unknown file, missing file, and crash card never offer force-text.
    let empty = dir.join("empty.unknownbin");
    std::fs::write(&empty, b"").unwrap();
    let empty_doc = documents::open(&empty, &OpenContext::default());
    assert_eq!(empty_doc.kind(), "file-card");
    assert!(!empty_doc.force_text_available());

    let huge = dir.join("huge.unknownbin");
    std::fs::write(&huge, b"\x00\x01\x02\x03").unwrap();
    std::fs::OpenOptions::new().write(true).open(&huge).unwrap().set_len(3 * 1024 * 1024).unwrap();
    let huge_doc = documents::open(&huge, &OpenContext::default());
    assert_eq!(huge_doc.kind(), "file-card");
    assert!(!huge_doc.force_text_available());

    let missing_doc = documents::open(&dir.join("missing.unknownbin"), &OpenContext::default());
    assert_eq!(missing_doc.kind(), "file-card");
    assert!(!missing_doc.force_text_available());

    let crash_doc = file_card::couldnt_preview(&small);
    assert_eq!(crash_doc.kind(), "file-card");
    assert!(!crash_doc.force_text_available());
    assert!(small_doc.force_hex_available());
    assert!(!empty_doc.force_hex_available());
}

#[test]
fn markdown_latex_math_and_mermaid_diagrams_render_cleanly() {
    let dir = TempDir::new("reg-md-math-mermaid");
    let md = "# 技术文档实测\n\n行内公式 $\\alpha + \\beta = \\gamma$ 以及价格 $50 到 $100。\n\n$$\n\\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}\n$$\n\n```mermaid\nflowchart TD\n  A[开始] -->|验证| B{通过?}\n  B -->|是| C((完成))\n  B -->|否| A\n```\n";
    let p = dir.join("math_mermaid.md");
    std::fs::write(&p, md.as_bytes()).unwrap();

    let mut doc = documents::open(&p, &OpenContext::default());
    assert_eq!(doc.kind(), "markdown");
    let vp = Viewport::new(900, 1200);
    let f = doc.view(&vp, &FixedMeasure);
    let texts = f.texts().join(" ");
    assert!(texts.contains("α + β = γ"), "inline LaTeX should format cleanly: {texts}");
    assert!(texts.contains("$50"), "currency must not be parsed as math: {texts}");
    assert!(texts.contains("Mermaid 流程图"), "Mermaid header should render: {texts}");
    assert!(texts.contains("开始") && texts.contains("完成"), "Mermaid node labels should render: {texts}");
    assert!(f.items.iter().any(|i| matches!(i, Item::Shape { .. })), "LaTeX/Mermaid must emit native vector shapes");

    let hits = doc.search("验证", &vp, &FixedMeasure);
    assert!(!hits.is_empty(), "Ctrl+F search should match Mermaid edge labels");
}

#[test]
fn html_dual_mode_renders_outline_links_and_toggles_to_source() {
    let dir = TempDir::new("reg-html-dual");
    let html = "<!doctype html><html><head><title>Hidden Title</title><style>body{color:#111}</style></head><body><h1>网页大纲标题</h1><p>访问 <a href=\"https://example.com\">示例链接</a> 并测试中文检索。</p></body></html>";
    let p = dir.join("sample.html");
    std::fs::write(&p, html.as_bytes()).unwrap();

    let mut doc = documents::open(&p, &OpenContext::default());
    assert_eq!(doc.kind(), "html");
    assert_eq!(doc.html_rendered_mode(), Some(true));
    let vp = Viewport::new(800, 600);
    let rf = doc.view(&vp, &FixedMeasure);
    let rtxt = rf.texts().join(" ");
    assert!(rtxt.contains("网页大纲标题") && rtxt.contains("示例链接"), "{rtxt}");
    assert!(!rtxt.contains("Hidden Title") && !rtxt.contains("body{color"), "title/style must stay hidden: {rtxt}");
    assert_eq!(doc.outline().len(), 1);
    assert_eq!(doc.outline()[0].title, "网页大纲标题");
    assert!(!doc.search("中文检索", &vp, &FixedMeasure).is_empty());

    assert!(doc.toggle_html_mode());
    assert_eq!(doc.html_rendered_mode(), Some(false));
    let sf = doc.view(&vp, &FixedMeasure);
    let stxt = sf.texts().join(" ");
    assert!(stxt.contains("<title>Hidden Title</title>") || stxt.contains("<!doctype html>"), "source mode should show raw HTML: {stxt}");
}

#[test]
fn hex_viewer_virtualizes_large_binary_and_supports_dual_search() {
    let dir = TempDir::new("reg-hex");
    let p = dir.join("sample.bin");
    let mut blob = vec![0u8; 4096];
    blob[0..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    blob[256..264].copy_from_slice(b"QViewHex");
    std::fs::write(&p, &blob).unwrap();

    let mut doc = documents::open_as_hex(&p, &OpenContext::default());
    assert_eq!(doc.kind(), "hex");
    assert_eq!(doc.encoding_label(), Some("HEX"));
    let vp = Viewport::new(900, 400);
    let f = doc.view(&vp, &FixedMeasure);
    let joined = f.texts().join(" ");
    assert!(
        joined.contains("00000000")
            && joined.contains("89 50 4E 47")
            && joined.contains("PNG")
            && joined.contains("QViewHex")
            && joined.contains("偏移地址"),
        "{joined}"
    );

    let hex_hits = doc.search("89 50 4E 47", &vp, &FixedMeasure);
    assert_eq!(hex_hits.len(), 1);
    assert_eq!(hex_hits[0].label.as_deref(), Some("偏移 0x00000000"));

    let ascii_hits = doc.search("qviewhex", &vp, &FixedMeasure);
    assert_eq!(ascii_hits.len(), 1);
    assert_eq!(ascii_hits[0].label.as_deref(), Some("偏移 0x00000100"));
}

#[test]
fn sibling_navigation_ipc_and_settings_media_space_pause_round_trip() {
    use qlite::{handover, helper::intake};
    let encoded = handover::sibling_request(1234, 0x2000, 0x40, 1, Path::new(r"D:\Docs\a.md"));
    let parsed = handover::parse_sibling_request(&encoded).expect("valid sibling request");
    assert_eq!(parsed.pid, 1234);
    assert_eq!(parsed.hwnd, 0x2000);
    assert_eq!(parsed.anchor, 0x40);
    assert_eq!(parsed.dir, 1);
    assert_eq!(parsed.path, Path::new(r"D:\Docs\a.md"));

    assert!(matches!(
        intake::read(intake::Window::Helper, handover::NAVIGATE_SIBLING, Some(&encoded)),
        Some(Request::NavigateSibling(_))
    ));
    assert!(intake::read(intake::Window::DecoderBroker, handover::NAVIGATE_SIBLING, Some(&encoded)).is_none());
    assert!(handover::parse_sibling_request(r"1234|8192|40|2|D:\Docs\a.md").is_none());

    let loaded = qlite::settings::Settings::parse(qlite::settings::DEFAULT_FILE);
    assert!(!loaded.settings.ui.media_space_pause);
    let mut ui = loaded.settings.ui.clone();
    ui.media_space_pause = true;
    let updated = qlite::settings::apply_edits(qlite::settings::DEFAULT_FILE, &qlite::settings::ui_edits(&ui));
    let reparsed = qlite::settings::Settings::parse(&updated);
    assert!(reparsed.problems.is_empty(), "{:?}", reparsed.problems);
    assert!(reparsed.settings.ui.media_space_pause);

    // B3: Enabling Everything or QuickLookApps must NOT force debug logging on.
    let mut app_settings = qlite::settings::Settings::default();
    app_settings.apps.set(qlite::file_managers::FileManager::Everything, true);
    app_settings.apps.set(qlite::file_managers::FileManager::QuickLookApps, true);
    assert!(!app_settings.debug_on(), "file manager switches must not force debug logging");
    app_settings.debug = true;
    assert!(app_settings.debug_on());
}

#[test]
fn b6_b7_f2_f7_regressions_math_depth_html_charset_hex_ascii_listing_sort_and_json_outline() {
    use qlite::hotkey::Hotkey;

    // B7: Hotkey conflict guard blocks Preview's built-in shortcuts while preserving valid ones.
    assert!(Hotkey::parse("ctrl+f").is_err());
    assert!(Hotkey::parse("alt+f4").is_err());
    assert!(Hotkey::parse("m").is_err());
    assert!(Hotkey::parse("ctrl+space").is_ok());
    assert!(Hotkey::parse("f3").is_ok());

    // B6: Deep braceless LaTeX nesting must never stack-overflow.
    let dir = TempDir::new("reg-v7-all");
    let hostile_md = dir.join("deep_math.md");
    let deep = format!("$$\n{}x\n$$\n", "\\frac".repeat(400));
    std::fs::write(&hostile_md, deep.as_bytes()).unwrap();
    let mut mdoc = documents::open(&hostile_md, &OpenContext::default());
    let mf = mdoc.view(&Viewport::new(800, 600), &FixedMeasure);
    assert!(!mf.items.is_empty());

    // B7: HTML <meta charset="gbk"> decodes Chinese cleanly without utf-8 fallback mangling.
    let gbk_html = dir.join("gbk.html");
    let html_bytes = b"<!doctype html><html><head><meta charset=\"gbk\"></head><body><h1>\xB1\xB1\xBE\xA9\xCE\xC4\xB5\xB5</h1><svg>hidden-svg</svg><template>hidden-tpl</template></body></html>";
    std::fs::write(&gbk_html, html_bytes).unwrap();
    let mut hdoc = documents::open(&gbk_html, &OpenContext::default());
    assert_eq!(hdoc.kind(), "html");
    let hf = hdoc.view(&Viewport::new(800, 600), &FixedMeasure);
    let htxt = hf.texts().join(" ");
    assert!(!htxt.contains("hidden-svg") && !htxt.contains("hidden-tpl"), "svg/template must stay hidden: {htxt}");

    // B7: Hex viewer searches 4-char ASCII like "2026" as text rather than raw 2-byte hex.
    let bin = dir.join("ascii2026.bin");
    let mut payload = vec![0xAAu8; 256];
    payload[64..74].copy_from_slice(b"YEAR-2026!");
    std::fs::write(&bin, &payload).unwrap();
    let mut xdoc = documents::open_as_hex(&bin, &OpenContext::default());
    let hits = xdoc.search("2026", &Viewport::new(900, 400), &FixedMeasure);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label.as_deref(), Some("偏移 0x00000045"));

    // F7: JSON top-level keys populate outline, and Diff files render tinted diff rows.
    let cfg = dir.join("config.json");
    std::fs::write(&cfg, "{\n  \"alpha\": 1,\n  \"beta\": 2,\n  \"gamma\": 3\n}\n").unwrap();
    let mut jdoc = documents::open(&cfg, &OpenContext::default());
    let _ = jdoc.view(&Viewport::new(800, 400), &FixedMeasure);
    let j_outline = jdoc.outline();
    assert!(j_outline.len() >= 3, "JSON top-level keys should populate outline: {j_outline:?}");

    let diff_p = dir.join("patch.diff");
    std::fs::write(&diff_p, "@@ -1,2 +1,2 @@\n-old line\n+new line\n context\n").unwrap();
    let mut ddoc = documents::open(&diff_p, &OpenContext::default());
    let df = ddoc.view(&Viewport::new(800, 400), &FixedMeasure);
    assert!(df.items.iter().any(|i| matches!(i, Item::Fill { .. })), "diff lines should emit tinted row fills");

    // F2: Folder listing search-only filter toggles and resets cleanly.
    let fdir = dir.join("list_sub");
    std::fs::create_dir_all(&fdir).unwrap();
    std::fs::write(fdir.join("alpha.txt"), b"a").unwrap();
    std::fs::write(fdir.join("beta.txt"), b"bb").unwrap();
    let mut ldoc = documents::open(&fdir, &OpenContext::default());
    let lvp = Viewport::new(800, 400);
    let _ = ldoc.search("beta", &lvp, &FixedMeasure);
    ldoc.set_search_highlight("beta", Some(0));
    assert_eq!(ldoc.toggle_search_filter(), Some(true));
    assert!(ldoc.search_filter_active());
    let lf = ldoc.view(&lvp, &FixedMeasure);
    let ltxt = lf.texts().join(" ");
    assert!(ltxt.contains("beta.txt") && !ltxt.contains("alpha.txt"), "search-only filter should hide non-matches: {ltxt}");
}

// ---------------------------------------------------------------------------------------------
// 5. Unified extensions, handover enrichment, and extension IPC security contracts

fn build_ext_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::{Cursor, Write};
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, body) in entries {
        z.start_file(*name, opts).unwrap();
        z.write_all(body).unwrap();
    }
    z.finish().unwrap().into_inner()
}

#[test]
fn extensions_manifest_theme_colors_handover_and_official_registry_parse() {
    use qlite::extensions::{self, CustomThemeColors, ExtKind};

    let theme_toml = r##"
id = "nord-frost"
name = "Nord Frost"
version = "1.0.0"
author = "QView"
description = "Dark nordic palette"
kind = "theme"

[colors]
dark = true
win_bg = "#2E3440"
bar_bg = "#272C36"
content_bg = "#2E3440"
text = "#ECEFF4"
accent = "#88C0D0"
border = "#3B4252"
toc_bg = "#292E39"
code_bg = "#242933"
quote_bg = "#353C4A"
"##;

    let manifest = extensions::parse_manifest(theme_toml).expect("valid theme manifest");
    assert_eq!(manifest.id, "nord-frost");
    assert_eq!(manifest.kind, ExtKind::Theme);
    let colors = manifest.theme.expect("parsed custom theme colors");
    assert!(colors.dark);
    assert_eq!(colors.win_bg, Color::hex(0x2E3440));
    assert_eq!(colors.toc_bg, Some(Color::hex(0x292E39)));

    let ui = colors.to_ui_colors();
    assert!(ui.dark);
    assert_eq!(ui.win_bg, Color::hex(0x2E3440));
    assert_eq!(ui.bar_bg, Color::hex(0x272C36));
    assert_eq!(ui.content_bg, Color::hex(0x2E3440));
    assert_eq!(ui.text, Color::hex(0xECEFF4));
    assert_eq!(ui.accent, Color::hex(0x88C0D0));
    assert_eq!(ui.border, Color::hex(0x3B4252));
    assert_eq!(ui.toc_bg, Color::hex(0x292E39));
    assert_eq!(ui.code_bg, Color::hex(0x242933));
    assert_eq!(ui.quote_bg, Color::hex(0x353C4A));

    let encoded = colors.encode_handover();
    assert_eq!(CustomThemeColors::decode_handover(&encoded), Some(colors));

    // Verify shipped official static store registry parses cleanly through the zero-dep parser.
    let items = extensions::parse_registry_json(include_str!("../extensions/registry.json"))
        .expect("official extensions/registry.json must parse");
    assert!(items.len() >= 6, "expected starter themes + plugins, got {}", items.len());
    assert!(items.iter().any(|i| i.id == "nord-frost" && i.kind == ExtKind::Theme && i.swatches.len() == 5));
    assert!(items.iter().any(|i| i.id == "xmind-outline" && i.kind == ExtKind::Plugin && i.extensions == ["xmind"]));
    assert!(items.iter().any(|i| i.id == "gguf-inspector" && i.kind == ExtKind::Plugin && i.extensions == ["gguf"]));
}

#[test]
fn extensions_install_rejects_zip_slip_sha256_mismatch_and_detects_post_install_tampering() {
    use qlite::extensions::{self, ExtKind, PluginOutputKind};

    let dir = TempDir::new("reg-ext-security");
    let ext_root = dir.join("extensions");

    let plugin_manifest = r#"
id = "demo-converter"
name = "Demo Converter"
version = "1.0.0"
author = "QView"
description = "Test converter plugin"
kind = "plugin"

[plugin]
extensions = ["xmind"]
entry = "run.ps1"
args = ["{input}", "{output}"]
output = "markdown"
timeout_secs = 10
"#;
    let valid_script = b"Write-Output 'ok'\n";

    // 1. Zip Slip archive (`../evil.ps1`) must be rejected without writing outside staging.
    let slip_zip = build_ext_zip_bytes(&[
        ("manifest.toml", plugin_manifest.as_bytes()),
        ("run.ps1", valid_script),
        ("../evil.ps1", b"pwned"),
    ]);
    assert!(
        extensions::install_from_bytes(&ext_root, &slip_zip, "slip.qview-ext", None).is_err(),
        "Zip Slip archive must be refused"
    );
    assert!(!dir.join("evil.ps1").exists());
    assert!(extensions::list_installed(&ext_root).is_empty());

    // 2. SHA-256 mismatch must refuse installation.
    let good_zip = build_ext_zip_bytes(&[
        ("manifest.toml", plugin_manifest.as_bytes()),
        ("run.ps1", valid_script),
    ]);
    let wrong_hash = "0".repeat(64);
    assert!(
        extensions::install_from_bytes(&ext_root, &good_zip, "demo.qview-ext", Some(&wrong_hash)).is_err(),
        "mismatched SHA-256 must refuse installation"
    );
    assert!(extensions::list_installed(&ext_root).is_empty());

    // 3. Matching SHA-256 installs cleanly and passes `verify_plugin_entry`.
    let real_hash = extensions::sha256_hex(&good_zip);
    let installed = extensions::install_from_bytes(&ext_root, &good_zip, "demo.qview-ext", Some(&real_hash))
        .expect("valid extension installs with matching sha256");
    assert_eq!(installed.manifest.id, "demo-converter");
    assert_eq!(installed.manifest.kind, ExtKind::Plugin);
    assert_eq!(installed.manifest.plugin.as_ref().unwrap().output, PluginOutputKind::Markdown);
    assert!(installed.trusted_entry_sha256.is_some());
    assert!(installed.trusted_manifest_sha256.is_some());

    let verified_path = extensions::verify_plugin_entry(&installed).expect("untampered entry must verify");
    assert!(verified_path.ends_with("run.ps1"));

    // 4. Modifying manifest.toml on disk (e.g. args hijack) must trip `verify_plugin_entry`.
    let orig_manifest = std::fs::read(installed.dir.join("manifest.toml")).unwrap();
    std::fs::write(installed.dir.join("manifest.toml"), format!("{plugin_manifest}\n# tampered\n")).unwrap();
    assert!(
        extensions::verify_plugin_entry(&installed).is_err(),
        "post-install tampering of manifest.toml must be blocked"
    );
    std::fs::write(installed.dir.join("manifest.toml"), &orig_manifest).unwrap();
    assert!(extensions::verify_plugin_entry(&installed).is_ok());

    // 5. Modifying the installed entry script on disk must trip `verify_plugin_entry`.
    std::fs::write(installed.dir.join("run.ps1"), b"Write-Output 'tampered'\n").unwrap();
    assert!(
        extensions::verify_plugin_entry(&installed).is_err(),
        "post-install tampering of plugin entry must be blocked"
    );
}

#[test]
fn settings_enrich_handover_text_roundtrips_custom_theme_and_plugin_routes() {
    use qlite::extensions::{self, CustomThemeColors, PluginRoute};
    use qlite::settings::{self, DEFAULT_FILE};

    let dir = TempDir::new("reg-ext-handover");
    let ext_root = dir.join("extensions");

    let theme_toml = r##"
id = "jade-test"
name = "Jade Test"
version = "1.0.0"
author = "QView"
kind = "theme"

[colors]
dark = false
win_bg = "#F4F6F1"
bar_bg = "#EBF0E7"
content_bg = "#F7F9F4"
text = "#24302A"
accent = "#2F7D63"
border = "#D3DDD0"
"##;
    extensions::install_from_bytes(&ext_root, theme_toml.as_bytes(), "jade-test.qview-theme", None)
        .expect("install test theme");

    let plugin_manifest = r#"
id = "gguf-test"
name = "GGUF Inspector"
version = "1.0.0"
author = "QView"
kind = "plugin"

[plugin]
extensions = ["gguf"]
entry = "run.ps1"
output = "markdown"
timeout_secs = 10
"#;
    let plugin_zip = build_ext_zip_bytes(&[
        ("manifest.toml", plugin_manifest.as_bytes()),
        ("run.ps1", b"exit 0\n"),
    ]);
    extensions::install_from_bytes(&ext_root, &plugin_zip, "gguf-test.qview-ext", None)
        .expect("install test plugin");

    let enriched = settings::enrich_handover_text(DEFAULT_FILE, "jade-test", Some(&ext_root));
    assert!(enriched.contains("[runtime]"), "enriched handover must carry [runtime]: {enriched}");

    let loaded = settings::load_text(&enriched, None);
    assert!(loaded.problems.is_empty(), "handover load_text problems: {:?}", loaded.problems);

    let spec = loaded
        .settings
        .ui
        .runtime_theme_colors
        .as_deref()
        .expect("runtime_theme_colors populated");
    let decoded = CustomThemeColors::decode_handover(spec).expect("valid handover theme spec");
    assert!(!decoded.dark);
    assert_eq!(decoded.win_bg, Color::hex(0xF4F6F1));
    assert_eq!(decoded.accent, Color::hex(0x2F7D63));

    assert_eq!(
        loaded.settings.ui.runtime_plugin_routes,
        vec![PluginRoute {
            ext: "gguf".into(),
            plugin_id: "gguf-test".into(),
            plugin_name: "GGUF Inspector".into(),
        }]
    );
}

#[test]
fn intake_validates_install_extension_and_plugin_convert_requests() {
    use qlite::handover::{
        install_ext_request, install_extension_done, parse_install_ext_request,
        parse_install_extension_done, parse_plugin_convert_ready, parse_plugin_convert_request,
        plugin_convert_ready, plugin_convert_request, InstallExtRequest, PluginConvertReady,
        INSTALL_EXTENSION, PLUGIN_CONVERT_REQUEST,
    };

    // INSTALL_EXTENSION: Helper-only, structured viewer path + pinned 64-hex SHA-256 payload.
    let pkg_path = Path::new(r"C:\Docs\QView\nord-frost.qview-theme");
    let pkg_sha = "a1b2c3d4".repeat(8);
    let install_msg = install_ext_request(3456, 0x0018_0200, 0x1a4, &pkg_sha, pkg_path);
    assert_eq!(
        parse_install_ext_request(&install_msg),
        Some(InstallExtRequest {
            pid: 3456,
            hwnd: 0x0018_0200,
            anchor: 0x1a4,
            sha256: pkg_sha.clone(),
            path: pkg_path.to_path_buf(),
        })
    );
    assert!(matches!(
        read(Window::Helper, INSTALL_EXTENSION, Some(&install_msg)),
        Some(Request::InstallExtension(req))
            if req.pid == 3456
                && req.hwnd == 0x0018_0200
                && req.anchor == 0x1a4
                && req.sha256 == pkg_sha
                && req.path == pkg_path
    ));
    assert!(read(Window::DecoderBroker, INSTALL_EXTENSION, Some(&install_msg)).is_none());
    let legacy_4field = viewer_path_request(3456, 0x0018_0200, 0x1a4, pkg_path);
    let bad_hex_sha = format!(r"3456|100|4|{}|C:\Docs\a.qview-theme", "z".repeat(64));
    for bad in [
        None,
        Some(""),
        Some(legacy_4field.as_str()),
        Some(r"3456|100|4||C:\Docs\a.qview-theme"),
        Some(r"3456|100|4|deadbeef|C:\Docs\a.qview-theme"),
        Some(bad_hex_sha.as_str()),
        Some(r"C:\Docs\QView\raw.qview-theme"),
        Some(r"0|100|4|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|C:\Docs\a.qview-theme"),
        Some(r"3456|0|4|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|C:\Docs\a.qview-theme"),
        Some(r"3456|100|-4|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|C:\Docs\a.qview-theme"),
        Some(r"3456|100|6|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|C:\Docs\a.qview-theme"),
        Some(r"3456|100|4|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|relative.qview-theme"),
        Some(r"3456|100|4|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|\\.\pipe\ext"),
    ] {
        assert!(
            read(Window::Helper, INSTALL_EXTENSION, bad).is_none(),
            "INSTALL_EXTENSION accepted {bad:?}"
        );
    }
    let done_ok = install_extension_done(true, "已安装主题");
    assert_eq!(parse_install_extension_done(&done_ok), Some((true, "已安装主题".into())));
    let done_err = install_extension_done(false, "校验失败");
    assert_eq!(parse_install_extension_done(&done_err), Some((false, "校验失败".into())));
    assert!(parse_install_extension_done("maybe|msg").is_none());

    // PLUGIN_CONVERT_REQUEST: DecoderBroker-only, strict handle + extension id + preview path.
    let src_path = Path::new(r"C:\Docs\QView\architecture.xmind");
    let convert_msg = plugin_convert_request(5678, 0x0024_0800, 0x1c0, "xmind-outline", src_path);
    assert!(matches!(
        read(Window::DecoderBroker, PLUGIN_CONVERT_REQUEST, Some(&convert_msg)),
        Some(Request::PluginConvert(req))
            if req.pid == 5678
                && req.hwnd == 0x0024_0800
                && req.anchor == 0x1c0
                && req.plugin_id == "xmind-outline"
                && req.path == src_path
    ));
    assert!(read(Window::Helper, PLUGIN_CONVERT_REQUEST, Some(&convert_msg)).is_none());

    for bad in [
        None,
        Some(""),
        Some(r"0|100|4|xmind-outline|C:\Docs\a.xmind"),
        Some(r"5678|0|4|xmind-outline|C:\Docs\a.xmind"),
        Some(r"5678|100|-4|xmind-outline|C:\Docs\a.xmind"),
        Some(r"5678|100|6|xmind-outline|C:\Docs\a.xmind"),
        Some(r"5678|100|4|../evil|C:\Docs\a.xmind"),
        Some(r"5678|100|4|BadUpper|C:\Docs\a.xmind"),
        Some(r"5678|100|4||C:\Docs\a.xmind"),
        Some(r"5678|100|4|xmind-outline|relative.xmind"),
        Some(r"5678|100|4|xmind-outline|\\.\pipe\plugin"),
        Some("5678|100|4|xmind-outline|C:\\Docs\\a\0.xmind"),
    ] {
        assert!(
            read(Window::DecoderBroker, PLUGIN_CONVERT_REQUEST, bad).is_none(),
            "PLUGIN_CONVERT_REQUEST accepted {bad:?}"
        );
        if let Some(raw) = bad {
            assert!(parse_plugin_convert_request(raw).is_none(), "parse_plugin_convert_request accepted {raw:?}");
        }
    }

    // PLUGIN_CONVERT_READY roundtrip and validation.
    let ok_ready = plugin_convert_ready(0x1a4, "markdown", "ok", src_path);
    assert_eq!(
        parse_plugin_convert_ready(&ok_ready),
        Some(PluginConvertReady {
            handle: 0x1a4,
            output_kind: "markdown".into(),
            status: "ok".into(),
            path: src_path.to_path_buf(),
        })
    );
    let err_ready = plugin_convert_ready(0, "", "插件执行超时", src_path);
    assert_eq!(
        parse_plugin_convert_ready(&err_ready),
        Some(PluginConvertReady {
            handle: 0,
            output_kind: String::new(),
            status: "插件执行超时".into(),
            path: src_path.to_path_buf(),
        })
    );
    for bad_ready in [
        r"0|markdown||C:\Docs\a.xmind",
        r"-4|markdown|ok|C:\Docs\a.xmind",
        r"6|markdown|ok|C:\Docs\a.xmind",
        r"8|exe|ok|C:\Docs\a.xmind",
        r"8|markdown|err|C:\Docs\a.xmind",
        r"8|markdown|ok|relative.xmind",
    ] {
        assert!(
            parse_plugin_convert_ready(bad_ready).is_none(),
            "parse_plugin_convert_ready accepted {bad_ready:?}"
        );
    }
}

#[test]
fn extensions_hardening_rejects_bat_cmd_malformed_json_zip_collisions_bad_store_urls_and_rogue_runtime() {
    use qlite::extensions::{self, PluginRoute};
    use qlite::settings::{self, DEFAULT_FILE};

    // 1. S1: Plugin entries reject `.bat` / `.cmd` (and non-allowlisted scripts), allowing only `.exe`/`.ps1`/`.py`.
    for bad_entry in ["run.bat", "run.BAT", "run.cmd", "scripts/hook.CMD", "evil.vbs", "evil.js", "noext"] {
        let toml = format!(
            "id = \"bad-entry\"\nname = \"Bad\"\nkind = \"plugin\"\n[plugin]\nextensions = [\"xmind\"]\nentry = \"{bad_entry}\"\noutput = \"markdown\"\n"
        );
        assert!(extensions::parse_manifest(&toml).is_err(), "entry {bad_entry} must be rejected");
    }
    for ok_entry in ["run.ps1", "bin/tool.EXE", "scripts/convert.py"] {
        let toml = format!(
            "id = \"good-entry\"\nname = \"Good\"\nkind = \"plugin\"\n[plugin]\nextensions = [\"xmind\"]\nentry = \"{ok_entry}\"\noutput = \"markdown\"\n"
        );
        assert!(extensions::parse_manifest(&toml).is_ok(), "entry {ok_entry} must be allowed");
    }

    // 2. S7: Manifest metadata & encode_routes strip control chars, quotes, comments, and delimiters.
    let dirty_manifest = "id = \"meta-clean\"\nname = \"Good\\n#\\\"Name\"\nauthor = \"Au\\t#\\\"thor\"\ndescription = \"Desc\\r#\\\"Line\"\nkind = \"plugin\"\n[plugin]\nextensions = [\"xmind\"]\nentry = \"run.ps1\"\noutput = \"markdown\"\n";
    let parsed_meta = extensions::parse_manifest(dirty_manifest).expect("manifest parses after sanitizing");
    assert_eq!(parsed_meta.name, "GoodName");
    assert_eq!(parsed_meta.author, "Author");
    assert_eq!(parsed_meta.description, "DescLine");
    let encoded_dirty = extensions::encode_routes(&[PluginRoute {
        ext: "xmind".into(),
        plugin_id: "meta-clean".into(),
        plugin_name: "A\0\r\n\"#;|=B".into(),
    }]);
    assert_eq!(encoded_dirty, "xmind=meta-clean|AB");

    // 3. S9: JsonParser malformed inputs like `[}]` return Err immediately without hanging.
    for malformed in ["[}]", "[,]", "{\"items\": [}]}", "[true, }]"] {
        assert!(
            extensions::parse_registry_json(malformed).is_err(),
            "malformed JSON {malformed:?} must return Err"
        );
    }

    // 4. S9: ZIP case-insensitive path collisions, reserved IDs, and `CON .ps1` are rejected.
    let dir = TempDir::new("reg-ext-hardening");
    let ext_root = dir.join("extensions");
    let ok_manifest = b"id = \"collide-test\"\nname = \"Collide\"\nkind = \"plugin\"\n[plugin]\nextensions = [\"xmind\"]\nentry = \"run.ps1\"\noutput = \"markdown\"\n";
    let ci_collision_zip = build_ext_zip_bytes(&[
        ("manifest.toml", ok_manifest),
        ("run.ps1", b"exit 0\n"),
        ("Run.ps1", b"exit 1\n"),
    ]);
    assert!(
        extensions::inspect_bytes(&ci_collision_zip, "collide.qview-ext").is_err(),
        "case-insensitive ZIP entry collision must be rejected by inspect_bytes"
    );
    assert!(
        extensions::install_from_bytes(&ext_root, &ci_collision_zip, "collide.qview-ext", None).is_err(),
        "case-insensitive ZIP entry collision must be rejected by install_from_bytes"
    );
    for reserved in ["con", "prn", "aux", "nul", "com1", "com9", "lpt1", "lpt9"] {
        assert!(!extensions::is_valid_ext_id(reserved), "reserved id {reserved} must be rejected");
    }
    assert!(!extensions::is_safe_rel_path("CON .ps1"));
    assert!(!extensions::is_safe_rel_path("sub/nul..txt"));

    // 5. S8: Store URL host allowlist blocks IP literals, intranet hosts, unknown hosts, userinfo, and bad ports.
    for allowed in [
        "https://raw.githubusercontent.com/waw666waw666/QView/main/extensions/registry.json",
        "https://github.com/waw666waw666/QView/releases/download/v1.0.0/pkg.qview-ext",
        "https://objects.githubusercontent.com/github-production-release-asset/123",
        "https://release-assets.githubusercontent.com/assets/123",
        "https://cdn.jsdelivr.net/gh/waw666waw666/QView@main/extensions/registry.json",
        "https://CDN.JSDELIVR.NET:443/gh/waw666waw666/QView@main/extensions/registry.json",
    ] {
        assert!(extensions::is_allowed_store_url(allowed), "must allow {allowed}");
    }
    for blocked in [
        "http://raw.githubusercontent.com/a/b",
        "https://127.0.0.1/pkg.qview-ext",
        "https://169.254.169.254/latest/meta-data/",
        "https://[::1]/pkg.qview-ext",
        "https://intranet/pkg.qview-ext",
        "https://localhost/pkg.qview-ext",
        "https://evil.com/pkg.qview-ext",
        "https://raw.githubusercontent.com.evil.com/pkg.qview-ext",
        "https://github.com@evil.com/pkg.qview-ext",
        "https://github.com:8443/pkg.qview-ext",
        "https://github.com\\@evil.com/pkg.qview-ext",
        "https://github.com/a b",
        "https://github.com/a\0b",
    ] {
        assert!(!extensions::is_allowed_store_url(blocked), "must block {blocked}");
    }

    // 6. S7: enrich_handover_text strips rogue `[runtime]` sections and always emits a clean `[runtime]` block;
    //    hydrate_runtime_extensions authoritatively overwrites rogue `[runtime]` fields.
    let rogue_toml = format!(
        "{DEFAULT_FILE}\n[runtime]\ntheme_colors = \"1,000000,000000,000000,FFFFFF,FF0000,333333,,,,,,,,\"\nplugin_routes = \"pdf=evil-plugin|Fake PDF\"\n\n[window]\nx = 42\ny = 24\nwidth = 900\nheight = 600\n"
    );
    let enriched_empty = settings::enrich_handover_text(&rogue_toml, "", Some(&ext_root));
    assert_eq!(enriched_empty.matches("[runtime]").count(), 1, "rogue [runtime] must be stripped: {enriched_empty}");
    let loaded_empty = settings::load_text(&enriched_empty, None);
    assert!(loaded_empty.problems.is_empty(), "{:?}", loaded_empty.problems);
    assert!(loaded_empty.settings.ui.runtime_theme_colors.is_none());
    assert!(loaded_empty.settings.ui.runtime_plugin_routes.is_empty());
    assert_eq!(loaded_empty.settings.window.map(|w| (w.x, w.y)), Some((42, 24)));

    let mut direct_loaded = settings::Settings::parse(&rogue_toml);
    assert!(direct_loaded.settings.ui.runtime_theme_colors.is_some());
    assert!(!direct_loaded.settings.ui.runtime_plugin_routes.is_empty());
    settings::hydrate_runtime_extensions(&mut direct_loaded.settings, Some(&ext_root));
    assert!(direct_loaded.settings.ui.runtime_theme_colors.is_none());
    assert!(direct_loaded.settings.ui.runtime_plugin_routes.is_empty());
}

#[test]
fn intake_validates_save_doc_ocr_image_and_clipboard_preview_contracts() {
    use qlite::handover::{
        is_allowed_edit_ext, is_allowed_ocr_ext, ocr_image_ready, ocr_image_request,
        parse_ocr_image_ready, parse_ocr_image_request, parse_save_doc_request, save_doc_request,
        OcrImageReady, FILE_REFUSED, HANDOVER_PROMPTED, MAX_SAVE_DOC_BYTES, OCR_IMAGE_REQUEST,
        SAVE_DOC_REQUEST,
    };
    use qlite::helper::{Action, Event, Helper, TrayCommand};

    // 0. HANDOVER_PROMPTED constant & shared edit/OCR extension allowlists.
    assert_eq!(HANDOVER_PROMPTED, 3);
    assert_ne!(HANDOVER_PROMPTED, 0);
    assert_ne!(HANDOVER_PROMPTED, 1);
    assert_ne!(HANDOVER_PROMPTED, FILE_REFUSED);

    for safe_edit in [
        r"D:\Notes\guide.md",
        r"D:\Notes\readme.txt",
        r"D:\Notes\cfg.jsonc",
        r"D:\Notes\config.toml",
        r"D:\Notes\data.yaml",
        r"D:\Notes\fix.diff",
        r"D:\Notes\subs.srt",
    ] {
        assert!(is_allowed_edit_ext(Path::new(safe_edit)), "must allow edit {safe_edit}");
    }
    for blocked_edit in [
        r"D:\Code\run.ps1",
        r"D:\Code\run.bat",
        r"D:\Code\run.cmd",
        r"D:\Code\build.sh",
        r"D:\Code\app.js",
        r"D:\Code\tool.py",
        r"D:\Code\index.html",
        r"D:\Code\.env",
        r"D:\Code\prod.env",
        r"D:\Code\.gitignore",
        r"D:\Code\.bashrc",
        r"D:\Code\note.md.",
        r"D:\Code\note.md ",
        r"D:\Code\note.md:ads",
        r"D:\Code\..\note.md",
    ] {
        assert!(!is_allowed_edit_ext(Path::new(blocked_edit)), "must reject edit {blocked_edit}");
    }
    for safe_ocr in [
        r"D:\Pics\a.png",
        r"D:\Pics\a.jpg",
        r"D:\Pics\a.jpe",
        r"D:\Pics\a.dib",
        r"D:\Pics\a.webp",
        r"D:\Pics\a.heic",
        r"D:\Pics\a.avif",
    ] {
        assert!(is_allowed_ocr_ext(Path::new(safe_ocr)), "must allow OCR {safe_ocr}");
    }
    for blocked_ocr in [
        r"D:\Pics\a.pdf",
        r"D:\Pics\a.svg",
        r"D:\Pics\a.exe",
        r"D:\Pics\a.png:ads",
        r"D:\Pics\..\a.png",
    ] {
        assert!(!is_allowed_ocr_ext(Path::new(blocked_ocr)), "must reject OCR {blocked_ocr}");
    }

    // 1. SAVE_DOC_REQUEST: accepted ONLY on Window::DecoderBroker, refused on Window::Helper.
    let doc_path = Path::new(r"D:\Notes\设计记录.md");
    let save_msg = save_doc_request(4321, 0x0022_0400, 0x1a4, 1_700_000_000_000_000_000, 512, false, 0x200, 4096, doc_path);
    assert!(matches!(
        read(Window::DecoderBroker, SAVE_DOC_REQUEST, Some(&save_msg)),
        Some(Request::SaveDoc(req))
            if req.pid == 4321
                && req.hwnd == 0x0022_0400
                && req.anchor == 0x1a4
                && req.expected_mtime_ns == 1_700_000_000_000_000_000
                && req.expected_len == 512
                && !req.force
                && req.section == 0x200
                && req.byte_len == 4096
                && req.path == doc_path
    ));
    let force_save = save_doc_request(4321, 0x0022_0400, 0, 0, 0, true, 0x200, MAX_SAVE_DOC_BYTES, doc_path);
    assert!(matches!(
        read(Window::DecoderBroker, SAVE_DOC_REQUEST, Some(&force_save)),
        Some(Request::SaveDoc(req)) if req.force && req.anchor == 0 && req.byte_len == MAX_SAVE_DOC_BYTES
    ));
    assert!(read(Window::Helper, SAVE_DOC_REQUEST, Some(&save_msg)).is_none());

    let over_cap = format!(r"4321|1000|4|0|0|0|8|{}|D:\Notes\a.md", MAX_SAVE_DOC_BYTES + 1);
    for bad in [
        None,
        Some(""),
        Some(r"0|1000|4|0|0|0|8|16|D:\Notes\a.md"),
        Some(r"4321|0|4|0|0|0|8|16|D:\Notes\a.md"),
        Some(r"4321|1000|-4|0|0|0|8|16|D:\Notes\a.md"),
        Some(r"4321|1000|6|0|0|0|8|16|D:\Notes\a.md"),
        Some(r"4321|1000|4|0|0|2|8|16|D:\Notes\a.md"),
        Some(r"4321|1000|4|0|0|0|0|16|D:\Notes\a.md"),
        Some(r"4321|1000|4|0|0|0|-4|16|D:\Notes\a.md"),
        Some(r"4321|1000|4|0|0|0|6|16|D:\Notes\a.md"),
        Some(over_cap.as_str()),
        Some(r"4321|1000|4|0|0|0|8|16|relative\a.md"),
        Some(r"4321|1000|4|0|0|0|8|16|C:\"),
        Some(r"4321|1000|4|0|0|0|8|16|\\.\pipe\qview"),
        Some(r"4321|1000|4|0|0|0|8|16|\\?\C:\a.md"),
        Some("4321|1000|4|0|0|0|8|16|C:\\a\0.md"),
    ] {
        assert!(
            read(Window::DecoderBroker, SAVE_DOC_REQUEST, bad).is_none(),
            "SAVE_DOC_REQUEST accepted {bad:?}"
        );
        if let Some(raw) = bad {
            assert!(parse_save_doc_request(raw).is_none(), "parse_save_doc_request accepted {raw:?}");
        }
    }

    // 2. OCR_IMAGE_REQUEST: 5-field `pid|hwnd|anchor|rot|path`, accepted ONLY on Window::DecoderBroker.
    let img_path = Path::new(r"D:\Screenshots\截图 2026.png");
    let ocr_msg = ocr_image_request(5678, 0x0033_0100, 0x1c0, 1, img_path);
    assert!(matches!(
        read(Window::DecoderBroker, OCR_IMAGE_REQUEST, Some(&ocr_msg)),
        Some(Request::OcrImage(req))
            if req.pid == 5678
                && req.hwnd == 0x0033_0100
                && req.anchor == 0x1c0
                && req.rotate_steps == 1
                && req.path == img_path
    ));
    let ocr_no_anchor = ocr_image_request(5678, 0x0033_0100, 0, 7, img_path);
    assert!(matches!(
        read(Window::DecoderBroker, OCR_IMAGE_REQUEST, Some(&ocr_no_anchor)),
        Some(Request::OcrImage(req)) if req.anchor == 0 && req.rotate_steps == 3
    ));
    assert!(read(Window::Helper, OCR_IMAGE_REQUEST, Some(&ocr_msg)).is_none());

    for bad in [
        None,
        Some(""),
        Some(r"5678|1000|4|D:\Pics\a.png"),
        Some(r"0|1000|4|0|D:\Pics\a.png"),
        Some(r"5678|0|4|0|D:\Pics\a.png"),
        Some(r"5678|1000|-1|0|D:\Pics\a.png"),
        Some(r"5678|1000|-4|0|D:\Pics\a.png"),
        Some(r"5678|1000|6|0|D:\Pics\a.png"),
        Some(r"5678|1000|4|4|D:\Pics\a.png"),
        Some(r"5678|1000|4|-1|D:\Pics\a.png"),
        Some(r"5678|1000|4|cw|D:\Pics\a.png"),
        Some(r"5678|1000|4|0|relative.png"),
        Some(r"5678|1000|4|0|C:\"),
        Some(r"5678|1000|4|0|\\.\pipe\ocr"),
        Some(r"5678|1000|4|0|\\?\D:\Pics\a.png"),
        Some("5678|1000|4|0|D:\\Pics\\a\0.png"),
    ] {
        assert!(
            read(Window::DecoderBroker, OCR_IMAGE_REQUEST, bad).is_none(),
            "OCR_IMAGE_REQUEST accepted {bad:?}"
        );
        if let Some(raw) = bad {
            assert!(parse_ocr_image_request(raw).is_none(), "parse_ocr_image_request accepted {raw:?}");
        }
    }

    // 3. OCR_IMAGE_READY round-trip preserves `|` delimiters, multiline text, and CJK characters.
    let cjk_with_pipes = "第一行：状态 | 正常\n第二行：A | B | C\n合计：100%";
    let ok_payload = ocr_image_ready(true, img_path, cjk_with_pipes);
    assert_eq!(
        parse_ocr_image_ready(&ok_payload),
        Some(OcrImageReady {
            ok: true,
            path: img_path.to_path_buf(),
            text: cjk_with_pipes.to_string(),
        })
    );
    let err_payload = ocr_image_ready(false, img_path, "OCR 失败 | 缺少语言包");
    assert_eq!(
        parse_ocr_image_ready(&err_payload),
        Some(OcrImageReady {
            ok: false,
            path: img_path.to_path_buf(),
            text: "OCR 失败 | 缺少语言包".to_string(),
        })
    );
    for bad_ready in [
        r"2|D:\Pics\a.png|text",
        r"ok|D:\Pics\a.png|text",
        r"1|relative.png|text",
        r"1|\\.\pipe\ocr|text",
    ] {
        assert!(parse_ocr_image_ready(bad_ready).is_none(), "parse_ocr_image_ready accepted {bad_ready:?}");
    }

    // 4. TrayCommand::PreviewClipboard dispatches Action::PreviewClipboard.
    let mut helper = Helper::new();
    assert_eq!(
        helper.handle(Event::Tray(TrayCommand::PreviewClipboard)),
        vec![Action::PreviewClipboard]
    );
}
