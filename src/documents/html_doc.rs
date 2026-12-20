//! Standalone HTML pages (`.html`, `.htm`, `.xhtml`): pure-Rust dual-mode preview with zero
//! WebView2 overhead.
//!
//! Opens immediately in a crisp rendered reading view (820 px centered column, 165% line
//! spacing, headings wired into the Outline sidebar, clickable external HTTP(S) links,
//! local and inline `data:` pictures, responsive to light/dark theme changes) and toggles
//! instantaneously to the syntax-highlighted HTML source view (`TextDocument`) and back.
//!
//! Files over [`MAX_BYTES`] fall back directly to the memory-mapped [`text`](super::text) view.

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::codec::picture;
use super::flow::{budget, Budget, FlowDocument, Flowed, PictureSource};
use super::linked::{Check, Target};
use super::mail::html;
use super::media;
use super::outline::OutlineItem;
use super::show_all;
use super::theme::{self, Palette};
use super::{Document, Frame, Measure, OpenContext, SearchHit, Selectable, Viewport};

/// Larger HTML files fall back directly to the O(1)-RAM plain-text/syntax view.
pub const MAX_BYTES: u64 = 4 << 20;
/// Default character budget for standalone HTML previews (2.5M chars, matching Markdown).
const DEFAULT_MAX_CHARS: usize = 2_500_000;
/// Maximum local picture size loaded from disk.
const MAX_PICTURE: u64 = 16 << 20;
/// Centered reading column width (logical px) and comfortable line spacing for web pages.
const READING_MAX_WIDTH: i32 = 820;
const READING_LINE_SPACING_PCT: u16 = 165;

/// True for `.html`, `.htm`, and `.xhtml` paths (case-insensitive).
pub fn is_html_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm") || e.eq_ignore_ascii_case("xhtml"))
}

fn budget_for(show_all: bool) -> Budget {
    if show_all {
        Budget::for_all(true)
    } else {
        Budget::new(DEFAULT_MAX_CHARS)
    }
}

/// Opens a standalone HTML page in dual mode (rendered view + syntax-highlighted source view).
/// Files larger than [`MAX_BYTES`] fall back directly to [`super::text::open_text`].
pub fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let len = super::file_access::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_BYTES {
        return super::text::open_text(path, ctx).map(|d| Box::new(d) as Box<dyn Document>);
    }
    let rendered = super::link_strip::open(path, ctx, open_rendered)?;
    let source = Box::new(super::text::open_text(path, ctx)?) as Box<dyn Document>;
    Ok(Box::new(HtmlDocument { rendered, source, rendered_mode: true }))
}

fn open_rendered(path: &Path, ctx: &OpenContext, links: Arc<Check>) -> Result<Box<dyn Document>, String> {
    let bytes = super::file_access::read(path).map_err(|e| format!("无法读取此 HTML 文件：{e}"))?;
    let text = decode_html_bytes(&bytes);
    let pal = theme::palette();
    let (flowed, data_pictures) = parse_with_budget(&text, &links, &pal, budget_for(ctx.show_all), ctx.show_all);
    let doc = FlowDocument::plain(
        "html",
        flowed,
        pal,
        LocalPictures { path: path.to_path_buf(), links, data_pictures, show_all: ctx.show_all },
        reparse,
        ctx.host,
    )
    .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT);
    Ok(Box::new(doc))
}

/// Re-parses the HTML file when the active light/dark theme palette changes.
fn reparse(src: &LocalPictures, pal: &Palette) -> Option<Flowed> {
    let bytes = super::file_access::read(&src.path).ok()?;
    let text = decode_html_bytes(&bytes);
    Some(parse_with_budget(&text, &src.links, pal, budget_for(src.show_all), src.show_all).0)
}

fn parse_with_budget(
    source: &str,
    links: &Arc<Check>,
    pal: &Palette,
    budget: Budget,
    show_all: bool,
) -> (Flowed, Vec<Vec<u8>>) {
    let mut size_of = |key: &str| picture_size(links, Path::new(key));
    let mut local = |src: &str| match links.resolve(src) {
        Target::Open(path) => Some(path.to_string_lossy().into_owned()),
        Target::Skipped(_) | Target::Never => None,
    };
    let parsed = html::page_blocks_in(source, budget, pal, &mut size_of, &mut local);
    let used = parsed.budget.used();
    let mut flowed = parsed.budget.finish_in(parsed.blocks, pal);
    if flowed.capped && !show_all {
        let more = source.chars().count().saturating_sub(used) as u64;
        flowed.offer = Some(budget::cost(used, Some(more), budget::CHAR_BYTES));
    }
    (flowed, parsed.data_pictures)
}

fn decode_html_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]));
        return char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units = rest.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]]));
        return char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => (super::locale::get().ansi_decode)(bytes),
    }
}

fn picture_size(links: &Check, path: &Path) -> Option<(i32, i32)> {
    let mut head = Vec::new();
    links.open_picture(path).ok()?.take(picture::HEAD as u64).read_to_end(&mut head).ok()?;
    picture::size(&head)
}

struct LocalPictures {
    path: PathBuf,
    links: Arc<Check>,
    data_pictures: Vec<Vec<u8>>,
    show_all: bool,
}

impl PictureSource for LocalPictures {
    fn load(&mut self, key: &str) -> Option<Vec<u8>> {
        if let Some(i) = key.strip_prefix("data:").and_then(|n| n.parse::<usize>().ok()) {
            return self.data_pictures.get(i).cloned();
        }
        self.links.read_picture(Path::new(key), MAX_PICTURE)
    }
}

/// Dual-mode standalone HTML document: rendered reading view <-> syntax-highlighted source view.
pub struct HtmlDocument {
    rendered: Box<dyn Document>,
    source: Box<dyn Document>,
    rendered_mode: bool,
}

impl HtmlDocument {
    fn active(&self) -> &dyn Document {
        if self.rendered_mode {
            self.rendered.as_ref()
        } else {
            self.source.as_ref()
        }
    }

    fn active_mut(&mut self) -> &mut dyn Document {
        if self.rendered_mode {
            self.rendered.as_mut()
        } else {
            self.source.as_mut()
        }
    }
}

impl Document for HtmlDocument {
    fn kind(&self) -> &'static str {
        "html"
    }

    fn view(&mut self, vp: &Viewport, measure: &dyn Measure) -> Frame {
        self.active_mut().view(vp, measure)
    }

    fn tabs(&self) -> Vec<String> {
        self.active().tabs()
    }

    fn active_tab(&self) -> usize {
        self.active().active_tab()
    }

    fn select_tab(&mut self, index: usize) -> bool {
        self.active_mut().select_tab(index)
    }

    fn click(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        self.active_mut().click(vp, measure, x, y)
    }

    fn click_with(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        self.active_mut().click_with(vp, measure, x, y, ctrl, shift)
    }

    fn clickable_at(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().clickable_at(vp, measure, x, y)
    }

    fn selectable(&mut self) -> Selectable<'_> {
        self.active_mut().selectable()
    }

    fn busy(&self) -> bool {
        self.active().busy()
    }

    fn capped(&self) -> bool {
        self.active().capped()
    }

    fn show_all(&self) -> Option<show_all::AllCost> {
        self.active().show_all()
    }

    fn view_key(&self) -> Option<&'static str> {
        self.active().view_key()
    }

    fn stop_before_exit(&self) -> bool {
        self.active().stop_before_exit()
    }

    fn page_at(&self, vp: &Viewport) -> Option<usize> {
        self.active().page_at(vp)
    }

    fn page_count(&self) -> Option<usize> {
        self.active().page_count()
    }

    fn page_scroll(&self, vp: &Viewport, page: usize) -> Option<i32> {
        self.active().page_scroll(vp, page)
    }

    fn media_key(&mut self, key: media::PlayKey) -> bool {
        self.active_mut().media_key(key)
    }

    fn drag(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        self.active_mut().drag(vp, x, y)
    }

    fn take_volume(&mut self) -> Option<u8> {
        self.active_mut().take_volume()
    }

    fn repaint_after(&self) -> Option<u32> {
        self.active().repaint_after()
    }

    fn servers_answered(&mut self, ask: u32, yes: bool) -> bool {
        self.rendered.servers_answered(ask, yes)
    }

    fn outline(&self) -> Vec<OutlineItem> {
        self.active().outline()
    }

    fn outline_scroll(&self, vp: &Viewport, item: &OutlineItem) -> i32 {
        self.active().outline_scroll(vp, item)
    }

    fn active_outline(&self, vp: &Viewport) -> Option<usize> {
        self.active().active_outline(vp)
    }

    fn hover(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().hover(vp, measure, x, y)
    }

    fn press_visual(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().press_visual(vp, measure, x, y)
    }

    fn click_on_release_at(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().click_on_release_at(vp, measure, x, y)
    }

    fn list_key(&mut self, vp: &Viewport, measure: &dyn Measure, cmd: i32) -> Option<Viewport> {
        self.active_mut().list_key(vp, measure, cmd)
    }

    fn toggle_wrap(&mut self) -> Option<bool> {
        self.active_mut().toggle_wrap()
    }

    fn encoding_label(&self) -> Option<&'static str> {
        self.active().encoding_label()
    }

    fn search(&mut self, query: &str, vp: &Viewport, measure: &dyn Measure) -> Vec<SearchHit> {
        self.active_mut().search(query, vp, measure)
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        if query.is_empty() {
            self.rendered.set_search_highlight("", None);
            self.source.set_search_highlight("", None);
            return;
        }
        self.active_mut().set_search_highlight(query, active);
    }

    fn html_rendered_mode(&self) -> Option<bool> {
        Some(self.rendered_mode)
    }

    fn toggle_html_mode(&mut self) -> bool {
        self.rendered_mode = !self.rendered_mode;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{
        self,
        platform::{Platform, PORTABLE},
        Color, FixedMeasure, Host, Item,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "qlite-html-doc-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn is_html_path_matches_case_insensitively() {
        for ok in ["index.html", "PAGE.HTM", "doc.Xhtml", "a/b/c.HTML"] {
            assert!(is_html_path(Path::new(ok)), "{ok}");
        }
        for no in ["a.xml", "a.md", "a.txt", "html", "a.html.bak"] {
            assert!(!is_html_path(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn rendered_html_populates_outline_skips_title_and_opens_https_links() {
        static OPENED: Mutex<Option<String>> = Mutex::new(None);
        fn fake_open_url(url: &str) {
            *OPENED.lock().unwrap() = Some(url.to_string());
        }
        static LINK_PLATFORM: Platform = Platform { open_url: fake_open_url, ..PORTABLE };
        const LINK_HOST: Host = Host { platform: &LINK_PLATFORM, ..Host::INLINE };

        let dir = TempDir::new("outline-links");
        let p = dir.join("guide.html");
        let html = r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8">
  <title>Hidden Document Title</title>
  <style>body { color: #111; background: #fff; }</style>
  <script>console.log("never shown");</script>
</head>
<body>
  <h1>第一章 架构总览</h1>
  <p>访问 <a href="https://example.com/docs">官方指南</a> 或 <a href="javascript:alert(1)">脚本链接</a>。</p>
  <h2>1.1 核心模块</h2>
  <p>支持 <code>纯 Rust</code> 零依赖渲染。</p>
  <h3>1.1.1 细节</h3>
</body>
</html>"#;
        std::fs::write(&p, html).unwrap();

        let ctx = OpenContext { host: LINK_HOST, ..OpenContext::default() };
        let mut doc = documents::open(&p, &ctx);
        assert_eq!(doc.kind(), "html");
        assert_eq!(doc.html_rendered_mode(), Some(true));

        let vp = Viewport::new(1000, 900);
        let f = doc.view(&vp, &FixedMeasure);
        let joined = f.texts().join(" ");
        assert!(joined.contains("第一章 架构总览"), "{joined}");
        assert!(joined.contains("官方指南"), "{joined}");
        assert!(joined.contains("1.1 核心模块"), "{joined}");
        assert!(!joined.contains("Hidden Document Title"), "title must not render in body: {joined}");
        assert!(!joined.contains("never shown"), "script must not render: {joined}");
        assert!(!joined.contains("color: #111"), "style must not render: {joined}");

        let outline: Vec<(u8, String)> = doc.outline().into_iter().map(|o| (o.level, o.title)).collect();
        assert_eq!(
            outline,
            vec![
                (1, "第一章 架构总览".to_string()),
                (2, "1.1 核心模块".to_string()),
                (3, "1.1.1 细节".to_string()),
            ]
        );
        let raw_outline = doc.outline();
        for w in raw_outline.windows(2) {
            assert!(w[1].target_y > w[0].target_y, "outline Ys must increase: {raw_outline:?}");
        }

        // Clickable HTTPS link opens browser via Platform::open_url.
        let link_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "官方指南" => Some(*rect),
                _ => None,
            })
            .expect("link rect");
        let (lx, ly) = (link_rect.x + link_rect.w / 2, link_rect.y + link_rect.h / 2);
        *OPENED.lock().unwrap() = None;
        assert!(doc.clickable_at(&vp, &FixedMeasure, lx, ly));
        assert!(doc.click(&vp, &FixedMeasure, lx, ly).is_some());
        assert_eq!(OPENED.lock().unwrap().as_deref(), Some("https://example.com/docs"));

        // Non-HTTP javascript: link is never clickable.
        let bad_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "脚本链接" => Some(*rect),
                _ => None,
            })
            .expect("bad link rect");
        assert!(!doc.clickable_at(&vp, &FixedMeasure, bad_rect.x + 2, bad_rect.y + 2));
    }

    #[test]
    fn search_and_toggle_between_rendered_and_source_work() {
        let dir = TempDir::new("toggle");
        let p = dir.join("demo.htm");
        let html = "<html><head><title>Skip</title></head><body><h1>Hello HTML</h1><p>搜索关键词测试</p></body></html>\n";
        std::fs::write(&p, html).unwrap();

        let ctx = OpenContext { host: Host::INLINE, ..OpenContext::default() };
        let mut doc = open(&p, &ctx).expect("open html");
        let vp = Viewport::new(900, 600);

        // Starts in rendered mode.
        assert_eq!(doc.kind(), "html");
        assert_eq!(doc.html_rendered_mode(), Some(true));
        assert_eq!(doc.encoding_label(), None);
        assert_eq!(doc.toggle_wrap(), None);
        assert_eq!(doc.outline().len(), 1);

        let rf = doc.view(&vp, &FixedMeasure);
        let rtext = rf.texts().join(" ");
        assert!(rtext.contains("Hello HTML") && !rtext.contains("<h1>"), "{rtext}");

        // Ctrl+F search in rendered mode.
        let hits = doc.search("关键词", &vp, &FixedMeasure);
        assert_eq!(hits.len(), 1);
        doc.set_search_highlight("关键词", Some(0));
        let rhf = doc.view(&vp, &FixedMeasure);
        assert!(rhf.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == Color::hex(0xFFBF47))));

        // Toggle to syntax-highlighted source mode.
        assert!(doc.toggle_html_mode());
        assert_eq!(doc.kind(), "html");
        assert_eq!(doc.html_rendered_mode(), Some(false));
        assert_eq!(doc.encoding_label(), Some("UTF-8"));
        assert_eq!(doc.toggle_wrap(), Some(false));
        assert_eq!(doc.toggle_wrap(), Some(true));
        assert!(doc.outline().is_empty());

        let sf = doc.view(&vp, &FixedMeasure);
        let stext = sf.texts().concat();
        assert!(stext.contains("<h1>Hello HTML</h1>"), "source mode shows raw tags: {stext}");

        let src_hits = doc.search("<h1>", &vp, &FixedMeasure);
        assert_eq!(src_hits.len(), 1);
        doc.set_search_highlight("", None);

        // Toggle back to rendered mode.
        assert!(doc.toggle_html_mode());
        assert_eq!(doc.html_rendered_mode(), Some(true));
        assert_eq!(doc.outline().len(), 1);
    }

    #[test]
    fn rendered_html_follows_dark_and_light_theme() {
        let dir = TempDir::new("theme");
        let p = dir.join("themed.xhtml");
        std::fs::write(&p, "<html><body style=\"color:#111;background:#fff\"><h1>Title</h1><p>Body</p></body></html>").unwrap();

        let prev_dark = theme::is_dark();
        theme::set_dark(true);
        let ctx = OpenContext { host: Host::INLINE, ..OpenContext::default() };
        let mut doc = open(&p, &ctx).expect("open html");
        let vp = Viewport::new(800, 600);
        let dark_frame = doc.view(&vp, &FixedMeasure);
        assert_eq!(dark_frame.background, theme::palette().paper);
        for item in &dark_frame.items {
            if let Item::Text { style, text, .. } = item {
                let luma = (0.299 * style.color.r as f32 + 0.587 * style.color.g as f32 + 0.114 * style.color.b as f32) / 255.0;
                assert!(luma > 0.45, "dark text on dark bg: {text:?} {:?}", style.color);
            }
        }

        theme::set_dark(false);
        let light_frame = doc.view(&vp, &FixedMeasure);
        assert_eq!(light_frame.background, Color::WHITE);
        theme::set_dark(prev_dark);
    }
}
