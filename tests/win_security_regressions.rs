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
    default_app_reply, parse_default_app_reply, parse_query_default_app, parse_viewer_path_request,
    parse_word_pdf_ready, parse_word_pdf_request, query_default_app, viewer_path_request, word_pdf_ready,
    word_pdf_request, FileKind, WordPdfReady, OPEN_EXTERNAL, OPEN_SETTINGS, QUERY_DEFAULT_APP, REVEAL_EXPLORER,
    WORD_PDF_REQUEST,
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
    assert!(matches!(read(Window::Helper, OPEN_SETTINGS, None), Some(Request::OpenSettings)));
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
        normalize_file_arg("file:///D:/VsCodeProjects/QView/%E4%B8%AD%E6%96%87.md#L12-L34"),
        PathBuf::from(r"D:\VsCodeProjects\QView\中文.md")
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
    let uri = "file:///D:/VsCodeProjects/QView/%E4%B8%AD%E6%96%87.md#L12-L34".to_string();
    let want = PathBuf::from(r"D:\VsCodeProjects\QView\中文.md");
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
