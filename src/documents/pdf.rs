//! PDF via pdfium (Windows-only): memory-mapped, pages scrolled continuously and fitted to
//! the window width, Ctrl+wheel zoom. The paged document, the tile loop and the tile cache
//! live in the platform-free [`page_stack`](super::page_stack); this module only asks
//! pdfium to render the tiles that are missing.

use std::{
    cell::OnceCell,
    collections::HashSet,
    ffi::c_ulong,
    fs::File,
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
};

use pdfium_render::prelude::{
    PdfAction, PdfDocument, PdfPageIndex, Pdfium, PdfiumLibraryBindings, PdfiumLibraryBindingsAccessor,
    FPDF_BOOKMARK, FPDF_DOCUMENT, FPDF_PAGE, FS_RECTF,
};

use super::{
    file_access::Opened,
    media,
    outline::OutlineItem,
    page_stack::{self, PageSource, PageStack, PagedDocument, PlacedPage, TextLine, TileCache},
    show_all, theme, Bitmap, Color, Document, Format, Frame, Item, Measure, OpenContext, Rect, SearchHit, Selectable,
    Size, TextStyle, Viewport, Wrapped,
};

pub const EXTENSIONS: &[&str] = &["pdf"];

pub const FORMAT: Format = Format { name: "pdf", extensions: EXTENSIONS, folders: false, open };

/// Rendered tiles kept for scrolling back. Tiles on screen are kept even over this, and a
/// screen's worth is bounded by the tile size (see `page_stack::TILE_MAX_PIXELS`).
const CACHE_BYTES: usize = 4 * 1024 * 1024;

/// pdfium render flag: draw annotations (not form widgets).
const FPDF_ANNOT: i32 = 0x01;

/// High-resolution "Copy current page as image" targets & memory caps (< 16 MiB BGRx).
const COPY_TARGET_LONG_EDGE: f64 = 1800.0;
const COPY_MAX_SIDE: i32 = 2400;
const COPY_MAX_PIXELS: i64 = 4_000_000;

/// Computes crisp high-resolution pixel dimensions for copying a PDF page rotated by
/// `rotate_steps & 3`, rejecting degenerate boxes (`< 4 pt`), capping upscale at `4.0x`,
/// and staying strictly within per-side and 4M-pixel (16 MiB DIB) caps.
fn copy_page_pixel_size(orig_w: f32, orig_h: f32, rotate_steps: u8) -> Option<(i32, i32)> {
    if !orig_w.is_finite() || !orig_h.is_finite() || orig_w < 4.0 || orig_h < 4.0 {
        return None;
    }
    let (rw, rh) = if rotate_steps & 1 == 1 {
        (orig_h as f64, orig_w as f64)
    } else {
        (orig_w as f64, orig_h as f64)
    };
    let long_edge = rw.max(rh);
    let mut scale = (COPY_TARGET_LONG_EDGE / long_edge).clamp(0.25, 4.0);
    if rw * scale > COPY_MAX_SIDE as f64 {
        scale = COPY_MAX_SIDE as f64 / rw;
    }
    if rh * scale > COPY_MAX_SIDE as f64 {
        scale = COPY_MAX_SIDE as f64 / rh;
    }
    let area = (rw * scale) * (rh * scale);
    if area > COPY_MAX_PIXELS as f64 {
        scale *= (COPY_MAX_PIXELS as f64 / area).sqrt();
    }
    let mut w = (rw * scale).round().clamp(1.0, COPY_MAX_SIDE as f64) as i32;
    let mut h = (rh * scale).round().clamp(1.0, COPY_MAX_SIDE as f64) as i32;
    if (w as i64) * (h as i64) > COPY_MAX_PIXELS {
        let shrink = (COPY_MAX_PIXELS as f64 / ((w as f64) * (h as f64))).sqrt();
        w = ((w as f64 * shrink).floor() as i32).clamp(1, COPY_MAX_SIDE);
        h = ((h as f64 * shrink).floor() as i32).clamp(1, COPY_MAX_SIDE);
    }
    Some((w, h))
}

/// Outline walk caps.
const MAX_OUTLINE_DEPTH: u8 = 3;
const MAX_OUTLINE_ITEMS: usize = 200;
const MAX_FALLBACK_PAGES: usize = 100;
const MAX_TITLE_BYTES: usize = 4096;

/// Soft paper colour used behind PDF pages in dark mode (matches v6 prototype).
const DARK_PAPER: Color = Color::hex(0xEDEDED);

/// Cap on `Ctrl+F` matches scanned across a PDF so single-letter queries on huge files stay snappy.
const MAX_SEARCH_HITS: usize = 500;
/// Number of pages whose internal GoTo link rects are cached for hover/click hit-testing.
const LINK_PAGES: usize = 8;
/// Cap on links enumerated per page so adversarial PDFs never stall hover/click.
const MAX_PAGE_LINKS: usize = 512;

#[derive(Clone, Copy, Debug)]
struct InternalLink {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    target_page: usize,
}

/// Maps a PDF-space box `(left, top, right, bottom)` (origin bottom-left on unrotated
/// `(orig_w, orig_h)` page points) to window-pixel `(x0, y0, x1, y1)` inside `page_rect`
/// under clockwise rotation `rotate_steps & 3` (0°, 90°, 180°, 270°).
fn pdf_rect_to_screen(
    page_rect: Rect,
    orig_w: f32,
    orig_h: f32,
    scale: f64,
    rotate_steps: u8,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
) -> (i32, i32, i32, i32) {
    let (ow, oh) = (orig_w as f64, orig_h as f64);
    let (l, t, r, b) = (left as f64, top as f64, right as f64, bottom as f64);
    let (rx0, ry0, rx1, ry1) = match rotate_steps & 3 {
        0 => (l, oh - t, r, oh - b),
        1 => (b, l, t, r),
        2 => (ow - r, b, ow - l, t),
        _ => (oh - t, ow - r, oh - b, ow - l),
    };
    let x0 = page_rect.x + (rx0 * scale).round() as i32;
    let y0 = page_rect.y + (ry0 * scale).round() as i32;
    let x1 = page_rect.x + (rx1 * scale).round() as i32;
    let y1 = page_rect.y + (ry1 * scale).round() as i32;
    (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
}

#[derive(Clone, Debug)]
struct PdfMatch {
    page: usize,
    /// Line-grouped bounding boxes `(left, top, right, bottom)` in PDF page points (origin bottom-left).
    rects: Vec<(f32, f32, f32, f32)>,
}

fn highlight_bitmap(active: bool) -> Arc<Bitmap> {
    let bgrx = if active {
        // Vivid translucent amber (#FF9800 @ alpha 132), premultiplied BGRA.
        vec![0, 78, 132, 132]
    } else {
        // Soft translucent yellow (#FFE650 @ alpha 96), premultiplied BGRA.
        vec![30, 86, 96, 96]
    };
    Arc::new(Bitmap { alpha: true, width: 1, height: 1, bgrx })
}

pub struct PdfPages {
    pdfium: &'static Pdfium,
    doc: PdfDocument<'static>,
    cache: TileCache,
    /// Unrotated page sizes `(width, height)` in PDF points, indexed by page.
    orig_sizes: Vec<(f32, f32)>,
    /// Clockwise 90-degree rotation steps (`0..=3`: 0°, 90°, 180°, 270°).
    rotate_steps: u8,
    /// The words of the last few pages whose text was asked for (selecting or copying), by
    /// page. Empty until the user selects.
    words: Vec<(usize, Vec<Word>)>,
    /// Cached internal GoTo destination links for recently hovered/clicked pages.
    links: Vec<(usize, Vec<InternalLink>)>,
    /// Last theme mode used for cached tiles; a change clears the tile cache.
    last_dark: bool,
    /// Active `Ctrl+F` query (lowercased, trimmed).
    search_query: String,
    /// Matches for `search_query` across pages in document order.
    search_matches: Vec<PdfMatch>,
    /// Active match index in `search_matches`.
    search_active: Option<usize>,
    /// Shared 1x1 translucent highlight bitmaps for inactive / active search hits.
    hl_match: Arc<Bitmap>,
    hl_active: Arc<Bitmap>,
}

/// Thin wrapper around `PagedDocument<PdfPages>` that exposes extracted PDF bookmarks/outline,
/// 90° clockwise rotation (`R`), and internal GoTo link navigation.
pub struct PdfDocumentView {
    inner: PagedDocument<PdfPages>,
    outline: Vec<OutlineItem>,
}

impl PdfDocumentView {
    pub fn inner(&self) -> &PagedDocument<PdfPages> {
        &self.inner
    }

    fn link_target_at(&mut self, vp: &Viewport, x: i32, y: i32) -> Option<usize> {
        let layout = self.inner.stack().layout(vp);
        let placed = layout.visible.iter().find(|p| {
            let r = p.rect;
            x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
        })?;
        let page_index = placed.index;
        let page_rect = placed.rect;
        let page_count = self.inner.stack().len();
        let src = self.inner.source_mut();
        let (orig_w, orig_h) = src.orig_size(page_index);
        let rot = src.rotate_steps;
        let links = src.links_for_page(page_index, page_count);
        for lnk in links {
            let (x0, y0, x1, y1) = pdf_rect_to_screen(
                page_rect,
                orig_w,
                orig_h,
                layout.scale,
                rot,
                lnk.left,
                lnk.top,
                lnk.right,
                lnk.bottom,
            );
            if x >= x0 && x < x1 && y >= y0 && y < y1 {
                return Some(lnk.target_page);
            }
        }
        None
    }
}

impl Document for PdfDocumentView {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    fn view(&mut self, vp: &Viewport, measure: &dyn Measure) -> Frame {
        self.inner.view(vp, measure)
    }

    fn tabs(&self) -> Vec<String> {
        self.inner.tabs()
    }

    fn active_tab(&self) -> usize {
        self.inner.active_tab()
    }

    fn select_tab(&mut self, index: usize) -> bool {
        self.inner.select_tab(index)
    }

    fn click(&mut self, vp: &Viewport, _measure: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        let target = self.link_target_at(vp, x, y)?;
        let y_scroll = self.inner.page_scroll(vp, target)?;
        Some(vp.scrolled(0, y_scroll))
    }

    fn click_with(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        if !ctrl && !shift {
            return self.click(vp, measure, x, y);
        }
        self.inner.click_with(vp, measure, x, y, ctrl, shift)
    }

    fn clickable_at(&mut self, vp: &Viewport, _measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.link_target_at(vp, x, y).is_some()
    }

    fn rotate_image_cw(&mut self) -> bool {
        self.inner.stack_mut().swap_dimensions();
        let src = self.inner.source_mut();
        src.rotate_steps = (src.rotate_steps + 1) & 3;
        src.cache.clear();
        true
    }

    fn selectable(&mut self) -> Selectable<'_> {
        self.inner.selectable()
    }

    fn busy(&self) -> bool {
        self.inner.busy()
    }

    fn capped(&self) -> bool {
        self.inner.capped()
    }

    fn show_all(&self) -> Option<show_all::AllCost> {
        self.inner.show_all()
    }

    fn view_key(&self) -> Option<&'static str> {
        self.inner.view_key()
    }

    fn stop_before_exit(&self) -> bool {
        self.inner.stop_before_exit()
    }

    fn page_count(&self) -> Option<usize> {
        self.inner.page_count()
    }

    fn page_at(&self, vp: &Viewport) -> Option<usize> {
        self.inner.page_at(vp)
    }

    fn page_scroll(&self, vp: &Viewport, page: usize) -> Option<i32> {
        self.inner.page_scroll(vp, page)
    }

    fn media_key(&mut self, key: media::PlayKey) -> bool {
        self.inner.media_key(key)
    }

    fn drag(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        self.inner.drag(vp, x, y)
    }

    fn take_volume(&mut self) -> Option<u8> {
        self.inner.take_volume()
    }

    fn repaint_after(&self) -> Option<u32> {
        self.inner.repaint_after()
    }

    fn servers_answered(&mut self, ask: u32, yes: bool) -> bool {
        self.inner.servers_answered(ask, yes)
    }

    fn outline(&self) -> Vec<OutlineItem> {
        self.outline.clone()
    }

    fn active_outline(&self, vp: &Viewport) -> Option<usize> {
        if self.outline.is_empty() {
            return None;
        }
        let cur_page = self.inner.page_at(vp)?;
        let mut active = 0;
        for (i, it) in self.outline.iter().enumerate() {
            if it.page.is_some_and(|p| p <= cur_page) {
                active = i;
            }
        }
        Some(active)
    }

    fn search(&mut self, query: &str, vp: &Viewport, _measure: &dyn Measure) -> Vec<SearchHit> {
        let count = self.inner.stack().len();
        self.inner.source_mut().run_search(query, count);
        let stack = self.inner.stack();
        let src = self.inner.source();
        let scale = stack.scale(vp);
        let rot = src.rotate_steps;
        let top_pad = vp.zoomed(1.0).px(80);
        src.search_matches
            .iter()
            .map(|m| {
                let y = if let Some(&(left, top, right, bottom)) = m.rects.first() {
                    let page_top = stack.page_top_y(vp, m.page).unwrap_or(0.0);
                    let (orig_w, orig_h) = src.orig_size(m.page);
                    let (_, ry0, _, _) = pdf_rect_to_screen(
                        Rect::new(0, 0, 0, 0),
                        orig_w,
                        orig_h,
                        scale,
                        rot,
                        left,
                        top,
                        right,
                        bottom,
                    );
                    let match_y = (page_top + ry0 as f64).round() as i32;
                    (match_y - top_pad).max(0)
                } else {
                    stack.page_scroll(vp, m.page).unwrap_or(0)
                };
                SearchHit {
                    y,
                    page: Some(m.page),
                    label: Some(format!("第 {} 页", m.page + 1)),
                }
            })
            .collect()
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        let count = self.inner.stack().len();
        let src = self.inner.source_mut();
        if query.trim().is_empty() {
            src.search_query.clear();
            src.search_matches.clear();
            src.search_active = None;
        } else {
            src.run_search(query, count);
            src.search_active = active;
        }
    }

    fn copy_page_image(&mut self, vp: &Viewport) -> Option<Bitmap> {
        let page_count = self.inner.stack().len();
        if page_count == 0 {
            return None;
        }
        let page_idx = self.page_at(vp).unwrap_or(0).min(page_count - 1);
        let pdf_idx = PdfPageIndex::try_from(page_idx).ok()?;
        let src = self.inner.source();
        let (orig_w, orig_h) = src.orig_sizes.get(page_idx).copied()?;
        let rot = src.rotate_steps & 3;
        let (page_w, page_h) = copy_page_pixel_size(orig_w, orig_h, rot)?;
        let b = src.pdfium.bindings();
        let page = src.doc.pages().get(pdf_idx).ok()?;
        render_tile(
            b,
            b.get_handle_from_page(&page),
            page_w,
            page_h,
            rot,
            Rect::new(0, 0, page_w, page_h),
            false,
        )
    }
}

/// Pages whose words are kept: a screen or two of them while a selection is painted.
const WORD_PAGES: usize = 6;

/// A run of non-space characters on one line, its box in page points (origin bottom-left).
struct Word {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    text: String,
    /// For the first word of a line, how the line follows the one above (for copying).
    wrapped: Wrapped,
}

/// The words of a loaded page, from pdfium's text layer. A scanned page has none.
fn page_words(b: &dyn PdfiumLibraryBindings, page: FPDF_PAGE) -> Vec<Word> {
    // SAFETY: `page` is a page handle pdfium-render holds loaded for this call, and the text
    // page opened from it is closed below before returning.
    let tp = unsafe { b.FPDFText_LoadPage(page) };
    if tp.is_null() {
        return Vec::new();
    }
    let mut words: Vec<Word> = Vec::new();
    let mut cur: Option<Word> = None;
    let n = unsafe { b.FPDFText_CountChars(tp) }.max(0);
    for i in 0..n {
        let u = unsafe { b.FPDFText_GetUnicode(tp, i) };
        // pdfium reports a hyphen it found at a line end as U+0002.
        let c = if u == 2 { '-' } else { char::from_u32(u).unwrap_or('\u{FFFD}') };
        let mut r = FS_RECTF { left: 0.0, top: 0.0, right: 0.0, bottom: 0.0 };
        let boxed = unsafe { b.FPDFText_GetLooseCharBox(tp, i, &mut r) } != 0 && r.top > r.bottom;
        if c.is_whitespace() || c.is_control() || !boxed {
            words.extend(cur.take());
            continue;
        }
        let h = r.top - r.bottom;
        if let Some(w) = cur.as_mut() {
            let mid = (r.top + r.bottom) / 2.0;
            let same_line = mid < w.top && mid > w.bottom;
            // Letters placed apart with no space between them are still separate words.
            let touching = r.left >= w.right - h * 0.5 && r.left <= w.right + h * 0.3;
            if same_line && touching {
                w.right = w.right.max(r.right);
                w.top = w.top.max(r.top);
                w.bottom = w.bottom.min(r.bottom);
                w.text.push(c);
                continue;
            }
            words.extend(cur.take());
        }
        cur = Some(Word { left: r.left, top: r.top, right: r.right, bottom: r.bottom, text: c.to_string(), wrapped: Wrapped::No });
    }
    words.extend(cur);
    unsafe { b.FPDFText_ClosePage(tp) };
    join_lines(&mut words);
    words
}

/// Marks the first word of each line with how the line follows the one above, so a copy
/// joins a paragraph's wrapped lines back together.
fn join_lines(words: &mut [Word]) {
    // Lines as word ranges: a word starts a new line when its middle is outside the previous
    // word's height.
    let mut starts = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let mid = (w.top + w.bottom) / 2.0;
        if i == 0 || !(mid < words[i - 1].top && mid > words[i - 1].bottom) {
            starts.push(i);
        }
    }
    let lines: Vec<TextLine> = starts
        .iter()
        .enumerate()
        .map(|(n, &s)| {
            let line = &words[s..starts.get(n + 1).copied().unwrap_or(words.len())];
            let last = &line[line.len() - 1].text;
            TextLine {
                left: line.iter().map(|w| w.left).fold(f32::MAX, f32::min),
                top: line.iter().map(|w| w.top).fold(f32::MIN, f32::max),
                right: line.iter().map(|w| w.right).fold(f32::MIN, f32::max),
                bottom: line.iter().map(|w| w.bottom).fold(f32::MAX, f32::min),
                hyphen: last.len() > 1 && last.ends_with(['-', '\u{AD}']),
            }
        })
        .collect();
    for (&s, wrapped) in starts.iter().zip(page_stack::line_joins(&lines)) {
        words[s].wrapped = wrapped;
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default()
}

// pdfium, bound on the first PDF and kept for the Viewer's life: a Preview swaps between
// files in place, and binding again for each would load the library again. Documents are
// opened on the Viewer's UI thread only, and the bindings are not `Sync`, hence per thread.
thread_local! {
    static PDFIUM: OnceCell<&'static Pdfium> = const { OnceCell::new() };
}

fn pdfium(ctx: &OpenContext) -> Result<&'static Pdfium, String> {
    if let Some(p) = PDFIUM.with(|c| c.get().copied()) {
        return Ok(p);
    }
    let lib = match &ctx.pdfium {
        Some(p) => p.clone(),
        None => exe_dir().join(Pdfium::pdfium_platform_library_name()),
    };
    let bindings = Pdfium::bind_to_library(&lib).map_err(|e| format!("Could not load {}: {e}", lib.display()))?;
    // Leaked once: it lives as long as the Viewer.
    let p: &'static Pdfium = Box::leak(Box::new(Pdfium::new(bindings)));
    PDFIUM.with(|c| c.set(p).ok());
    Ok(p)
}

impl PdfPages {
    fn orig_size(&self, page_index: usize) -> (f32, f32) {
        self.orig_sizes.get(page_index).copied().unwrap_or((1.0, 1.0))
    }

    fn extract_page_links(&self, page_index: usize, page_count: usize) -> Vec<InternalLink> {
        let Ok(page) = self.doc.pages().get(page_index as PdfPageIndex) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for link in page.links().iter().take(MAX_PAGE_LINKS) {
            // Only internal GoTo destinations within this document are interactive;
            // external URIs, launches, and remote/embedded actions are ignored.
            let target_idx = link
                .destination()
                .and_then(|d| d.page_index().ok())
                .or_else(|| match link.action()? {
                    PdfAction::LocalDestination(local) => local.destination().ok()?.page_index().ok(),
                    _ => None,
                });
            let Some(target_page) = target_idx
                .filter(|&p| p >= 0 && (p as usize) < page_count)
                .map(|p| p as usize)
            else {
                continue;
            };
            if let Ok(r) = link.rect() {
                if r.right().value > r.left().value && r.top().value > r.bottom().value {
                    out.push(InternalLink {
                        left: r.left().value,
                        top: r.top().value,
                        right: r.right().value,
                        bottom: r.bottom().value,
                        target_page,
                    });
                }
            }
        }
        out
    }

    fn links_for_page(&mut self, page_index: usize, page_count: usize) -> &[InternalLink] {
        if let Some(pos) = self.links.iter().position(|(p, _)| *p == page_index) {
            return &self.links[pos].1;
        }
        let extracted = self.extract_page_links(page_index, page_count);
        if self.links.len() >= LINK_PAGES {
            self.links.remove(0);
        }
        self.links.push((page_index, extracted));
        &self.links.last().expect("pushed").1
    }

    /// Runs case-insensitive search across PDF pages via PDFium's text layer (cached by query).
    fn run_search(&mut self, query: &str, page_count: usize) {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            self.search_query.clear();
            self.search_matches.clear();
            self.search_active = None;
            return;
        }
        if needle == self.search_query {
            return;
        }
        self.search_query = needle.clone();
        self.search_matches.clear();
        let b = self.pdfium.bindings();
        for p in 0..page_count {
            if self.search_matches.len() >= MAX_SEARCH_HITS {
                break;
            }
            if let Ok(page) = self.doc.pages().get(p as PdfPageIndex) {
                find_page_matches(b, b.get_handle_from_page(&page), p, &needle, MAX_SEARCH_HITS, &mut self.search_matches);
            }
        }
    }

    /// Extracts PDF bookmarks (up to depth 3, max 200 items), falling back to clean per-page
    /// entries ("第 1 页" ..) on multi-page PDFs with fewer than 2 bookmarks.
    pub fn extract_outline(&self, page_count: usize) -> Vec<OutlineItem> {
        let b = self.pdfium.bindings();
        let doc_handle = b.get_handle_from_document(&self.doc);
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        // SAFETY: `doc_handle` is owned by `self.doc` for the lifetime of this call.
        let root = unsafe { b.FPDFBookmark_GetFirstChild(doc_handle, std::ptr::null_mut()) };
        walk_bookmarks(b, doc_handle, root, 1, page_count, &mut visited, &mut out);
        if out.len() < 2 && page_count >= 2 {
            out.clear();
            for i in 0..page_count.min(MAX_FALLBACK_PAGES) {
                out.push(OutlineItem {
                    level: 1,
                    title: format!("第 {} 页", i + 1),
                    target_y: 0,
                    page: Some(i),
                });
            }
        }
        out
    }
}

fn find_page_matches(
    b: &dyn PdfiumLibraryBindings,
    page: FPDF_PAGE,
    page_index: usize,
    needle: &str,
    limit: usize,
    out: &mut Vec<PdfMatch>,
) {
    if out.len() >= limit || needle.is_empty() {
        return;
    }
    // SAFETY: `page` is valid for this call; `tp` is closed before returning.
    let tp = unsafe { b.FPDFText_LoadPage(page) };
    if tp.is_null() {
        return;
    }
    let n = unsafe { b.FPDFText_CountChars(tp) }.max(0);
    if n == 0 {
        unsafe { b.FPDFText_ClosePage(tp) };
        return;
    }
    let mut hay = String::with_capacity(n as usize);
    let mut byte_to_char: Vec<(usize, i32)> = Vec::with_capacity(n as usize);
    for i in 0..n {
        let u = unsafe { b.FPDFText_GetUnicode(tp, i) };
        let c = if u == 2 { '-' } else { char::from_u32(u).unwrap_or(' ') };
        for lc in c.to_lowercase() {
            byte_to_char.push((hay.len(), i));
            hay.push(lc);
        }
    }
    let mut pos = 0usize;
    while out.len() < limit {
        let Some(rel) = hay[pos..].find(needle) else { break };
        let start_byte = pos + rel;
        let end_byte = start_byte + needle.len();
        let i0_pos = byte_to_char.partition_point(|&(off, _)| off < start_byte);
        let i1_pos = byte_to_char.partition_point(|&(off, _)| off < end_byte).saturating_sub(1);
        if let (Some(&(_, ci0)), Some(&(_, ci1))) = (byte_to_char.get(i0_pos), byte_to_char.get(i1_pos)) {
            let mut rects: Vec<(f32, f32, f32, f32)> = Vec::new();
            for ci in ci0..=ci1 {
                let mut r = FS_RECTF { left: 0.0, top: 0.0, right: 0.0, bottom: 0.0 };
                if unsafe { b.FPDFText_GetLooseCharBox(tp, ci, &mut r) } != 0 && r.top > r.bottom {
                    if let Some(last) = rects.last_mut() {
                        let mid = (r.top + r.bottom) * 0.5;
                        if mid < last.1 && mid > last.3 {
                            last.0 = last.0.min(r.left);
                            last.1 = last.1.max(r.top);
                            last.2 = last.2.max(r.right);
                            last.3 = last.3.min(r.bottom);
                            continue;
                        }
                    }
                    rects.push((r.left, r.top, r.right, r.bottom));
                }
            }
            out.push(PdfMatch { page: page_index, rects });
        }
        pos = end_byte;
    }
    unsafe { b.FPDFText_ClosePage(tp) };
}

fn walk_bookmarks(
    b: &dyn PdfiumLibraryBindings,
    doc: FPDF_DOCUMENT,
    first: FPDF_BOOKMARK,
    depth: u8,
    page_count: usize,
    visited: &mut HashSet<usize>,
    out: &mut Vec<OutlineItem>,
) {
    let mut cur = first;
    while !cur.is_null() && out.len() < MAX_OUTLINE_ITEMS {
        if !visited.insert(cur as usize) {
            break;
        }
        let title = bookmark_title(b, cur);
        let page = bookmark_page(b, doc, cur, page_count);
        if !title.is_empty() {
            out.push(OutlineItem { level: depth, title, target_y: 0, page });
        }
        if depth < MAX_OUTLINE_DEPTH && out.len() < MAX_OUTLINE_ITEMS {
            // SAFETY: `doc` and `cur` are valid pdfium handles.
            let child = unsafe { b.FPDFBookmark_GetFirstChild(doc, cur) };
            if !child.is_null() {
                walk_bookmarks(b, doc, child, depth + 1, page_count, visited, out);
            }
        }
        // SAFETY: `doc` and `cur` are valid pdfium handles.
        cur = unsafe { b.FPDFBookmark_GetNextSibling(doc, cur) };
    }
}

fn bookmark_title(b: &dyn PdfiumLibraryBindings, bm: FPDF_BOOKMARK) -> String {
    // SAFETY: `bm` is a valid bookmark handle; first call queries required byte length.
    let len = unsafe { b.FPDFBookmark_GetTitle(bm, std::ptr::null_mut(), 0) } as usize;
    let cap = len.min(MAX_TITLE_BYTES) & !1;
    if cap < 2 {
        return String::new();
    }
    let mut buf = vec![0u8; cap];
    let got = unsafe { b.FPDFBookmark_GetTitle(bm, buf.as_mut_ptr().cast(), cap as c_ulong) } as usize;
    let valid = got.min(buf.len()) & !1;
    let mut units: Vec<u16> = buf[..valid]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if let Some(nul) = units.iter().position(|&u| u == 0) {
        units.truncate(nul);
    }
    String::from_utf16_lossy(&units)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn bookmark_page(
    b: &dyn PdfiumLibraryBindings,
    doc: FPDF_DOCUMENT,
    bm: FPDF_BOOKMARK,
    page_count: usize,
) -> Option<usize> {
    // SAFETY: `doc` and `bm` are valid pdfium handles.
    let mut dest = unsafe { b.FPDFBookmark_GetDest(doc, bm) };
    if dest.is_null() {
        let action = unsafe { b.FPDFBookmark_GetAction(bm) };
        if !action.is_null() {
            dest = unsafe { b.FPDFAction_GetDest(doc, action) };
        }
    }
    if dest.is_null() {
        return None;
    }
    let idx = unsafe { b.FPDFDest_GetDestPageIndex(doc, dest) };
    (idx >= 0 && (idx as usize) < page_count).then_some(idx as usize)
}

/// Opens a PDF directly from an already-opened read-only `File` handle so an AppContainer
/// Viewer can load converted exact-print-page PDFs without touching disk paths.
pub fn open_from_file(file: File, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let pdfium = pdfium(ctx)?;
    // Memory-map instead of copying the whole file into a Vec/MemoryStream. The document owns
    // the map (through the reader), so swapping to another file unmaps and unlocks this one.
    let map = crate::documents::map_file(&file, ctx).map_err(|e| e.to_string())?;
    let doc = pdfium.load_pdf_from_reader(Cursor::new(map), None).map_err(|e| format!("PDF error: {e}"))?;
    // Page sizes come from the page tree without loading or parsing any page.
    let sizes = doc.pages().page_sizes().map_err(|e| format!("PDF error: {e}"))?;
    let orig_sizes: Vec<(f32, f32)> = sizes
        .iter()
        .map(|r| (r.width().value.max(1.0), r.height().value.max(1.0)))
        .collect();
    let stack = PageStack::new(orig_sizes.iter().copied());
    let pages = PdfPages {
        pdfium,
        doc,
        cache: TileCache::new(CACHE_BYTES),
        orig_sizes,
        rotate_steps: 0,
        words: Vec::new(),
        links: Vec::new(),
        last_dark: theme::is_dark(),
        search_query: String::new(),
        search_matches: Vec::new(),
        search_active: None,
        hl_match: highlight_bitmap(false),
        hl_active: highlight_bitmap(true),
    };
    let outline = pages.extract_outline(sizes.len());
    let inner = PagedDocument::new(stack, pages);
    Ok(Box::new(PdfDocumentView { inner, outline }))
}

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let file = match crate::documents::file_access::open(path).map_err(|e| e.to_string())? {
        Opened::Own(f) | Opened::Shared { file: f, .. } => f,
    };
    open_from_file(file, ctx)
}

/// Renders `src` (in rotated page pixels) of a loaded page whose full rotated pixel size is
/// `(page_w, page_h)` at clockwise rotation `rotate_steps & 3`.
fn render_tile(
    b: &dyn PdfiumLibraryBindings,
    page: FPDF_PAGE,
    page_w: i32,
    page_h: i32,
    rotate_steps: u8,
    src: Rect,
    dark: bool,
) -> Option<Bitmap> {
    if src.w <= 0 || src.h <= 0 || page_w <= 0 || page_h <= 0 {
        return None;
    }
    // SAFETY: `page` is a page handle pdfium-render holds loaded for this call; the bitmap is
    // created here, read within its stride and height, and destroyed before returning.
    let bmp = unsafe { b.FPDFBitmap_Create(src.w, src.h, 0) };
    if bmp.is_null() {
        return None;
    }
    let _ = unsafe { b.FPDFBitmap_FillRect(bmp, 0, 0, src.w, src.h, 0xFFFF_FFFF) };
    unsafe {
        b.FPDF_RenderPageBitmap(
            bmp,
            page,
            -src.x,
            -src.y,
            page_w,
            page_h,
            (rotate_steps & 3) as i32,
            FPDF_ANNOT,
        );
    }

    // FPDFBitmap_Create without alpha is BGRx, which is what GDI wants.
    let stride = unsafe { b.FPDFBitmap_GetStride(bmp) } as usize;
    let row = src.w as usize * 4;
    let buf = unsafe { b.FPDFBitmap_GetBuffer(bmp) } as *const u8;
    let mut bgrx = Vec::with_capacity(row * src.h as usize);
    if !buf.is_null() {
        for y in 0..src.h as usize {
            bgrx.extend_from_slice(unsafe { std::slice::from_raw_parts(buf.add(y * stride), row) });
        }
    }
    unsafe { b.FPDFBitmap_Destroy(bmp) };
    if bgrx.len() != row * src.h as usize {
        return None;
    }
    if dark {
        // Soften pure white (#FFFFFF -> #EDEDED) across the whole tile so both transparent
        // page paper and explicit white rectangles match DARK_PAPER without seams.
        for px in bgrx.chunks_exact_mut(4) {
            px[0] = ((px[0] as u16 * 238) >> 8) as u8;
            px[1] = ((px[1] as u16 * 238) >> 8) as u8;
            px[2] = ((px[2] as u16 * 238) >> 8) as u8;
        }
    }
    Some(Bitmap { alpha: false, width: src.w, height: src.h, bgrx })
}

impl PageSource for PdfPages {
    const KIND: &'static str = "pdf";
    const VIEW_KEY: &'static str = "pdf";
    const PAPER_SHADOW: bool = true;

    fn draw_page(&mut self, f: &mut Frame, placed: &PlacedPage, scale: f64, window: Size, _m: &dyn Measure) {
        self.cache.set_budget(page_stack::tile_cache_budget(window));
        let dark = theme::is_dark();
        if dark != self.last_dark {
            self.cache.clear();
            self.last_dark = dark;
        }
        // Paper colour under the page, so a tile that fails or is still missing shows cleanly.
        f.fill(placed.rect, if dark { DARK_PAPER } else { Color::WHITE });
        {
            let PdfPages { pdfium, doc, cache, rotate_steps, .. } = self;
            let b = pdfium.bindings();
            let rot = *rotate_steps;
            let page_w = placed.rect.w;
            let page_h = placed.rect.h;
            let mut page = None;
            page_stack::draw_tiled(f, cache, placed, window, |src| {
                // Load (parse) the page once per paint, only if a tile is missing.
                if page.is_none() {
                    page = doc.pages().get(placed.index as PdfPageIndex).ok();
                }
                page.as_ref().and_then(|p| {
                    render_tile(b, b.get_handle_from_page(p), page_w, page_h, rot, src, dark)
                })
            });
        }
        if !self.search_matches.is_empty() {
            let r = placed.rect;
            let (orig_w, orig_h) = self.orig_size(placed.index);
            let rot = self.rotate_steps;
            let win = Rect::new(0, 0, window.width, window.height);
            for (idx, m) in self.search_matches.iter().enumerate() {
                if m.page != placed.index {
                    continue;
                }
                let bmp = if self.search_active == Some(idx) {
                    self.hl_active.clone()
                } else {
                    self.hl_match.clone()
                };
                for &(left, top, right, bottom) in &m.rects {
                    let (x0, y0, x1, y1) =
                        pdf_rect_to_screen(r, orig_w, orig_h, scale, rot, left, top, right, bottom);
                    let cx0 = x0.max(win.x);
                    let cy0 = y0.max(win.y);
                    let cx1 = x1.min(win.right());
                    let cy1 = y1.min(win.bottom());
                    if cx1 > cx0 && cy1 > cy0 {
                        f.items.push(Item::Bitmap {
                            rect: Rect::new(cx0, cy0, cx1 - cx0, cy1 - cy0),
                            bitmap: bmp.clone(),
                        });
                    }
                }
            }
        }
    }

    fn end_frame(&mut self) {
        self.cache.end_frame();
    }

    fn draw_text(&mut self, f: &mut Frame, placed: &PlacedPage, scale: f64, _m: &dyn Measure) {
        let i = placed.index;
        if !self.words.iter().any(|(p, _)| *p == i) {
            let b = self.pdfium.bindings();
            let words = match self.doc.pages().get(i as PdfPageIndex) {
                Ok(page) => page_words(b, b.get_handle_from_page(&page)),
                Err(_) => Vec::new(),
            };
            if self.words.len() >= WORD_PAGES {
                self.words.remove(0);
            }
            self.words.push((i, words));
        }
        let Some((_, words)) = self.words.iter().find(|(p, _)| *p == i) else { return };
        let r = placed.rect;
        let (orig_w, orig_h) = self.orig_size(i);
        let rot = self.rotate_steps;
        for w in words {
            let (x0, y0, x1, y1) =
                pdf_rect_to_screen(r, orig_w, orig_h, scale, rot, w.left, w.top, w.right, w.bottom);
            let style = TextStyle { size: (y1 - y0).max(1), hidden: true, wrapped: w.wrapped, ..TextStyle::default() };
            f.text(Rect::new(x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)), w.text.clone(), style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_rect_to_screen_rotates_all_four_orientations_cleanly() {
        let page_0 = Rect::new(10, 20, 600, 800);
        let page_90 = Rect::new(10, 20, 800, 600);
        // Box near top-left of a 600x800 page (origin bottom-left): x=[60..160], y=[700..750].
        assert_eq!(pdf_rect_to_screen(page_0, 600.0, 800.0, 1.0, 0, 60.0, 750.0, 160.0, 700.0), (70, 70, 170, 120));
        // 90° CW: top-left moves to top-right: x=[700..750], y=[60..160].
        assert_eq!(pdf_rect_to_screen(page_90, 600.0, 800.0, 1.0, 1, 60.0, 750.0, 160.0, 700.0), (710, 80, 760, 180));
        // 180°: top-left moves to bottom-right: x=[440..540], y=[700..750].
        assert_eq!(pdf_rect_to_screen(page_0, 600.0, 800.0, 1.0, 2, 60.0, 750.0, 160.0, 700.0), (450, 720, 550, 770));
        // 270° CW: top-left moves to bottom-left: x=[50..100], y=[440..540].
        assert_eq!(pdf_rect_to_screen(page_90, 600.0, 800.0, 1.0, 3, 60.0, 750.0, 160.0, 700.0), (60, 460, 110, 560));
    }

    #[test]
    fn copy_page_pixel_size_scales_rotates_and_caps() {
        // Standard A4 portrait (~595x842 pt): long edge ~1800px, aspect ratio preserved.
        let (w0, h0) = copy_page_pixel_size(595.0, 842.0, 0).unwrap();
        assert_eq!(h0, 1800);
        assert!((w0 - 1272).abs() <= 1, "got {w0}x{h0}");
        assert!((w0 as i64) * (h0 as i64) <= COPY_MAX_PIXELS);

        // 90° and 270° swap output dimensions; 180° keeps portrait.
        assert_eq!(copy_page_pixel_size(595.0, 842.0, 1), Some((h0, w0)));
        assert_eq!(copy_page_pixel_size(595.0, 842.0, 2), Some((w0, h0)));
        assert_eq!(copy_page_pixel_size(595.0, 842.0, 3), Some((h0, w0)));

        // Landscape A4 (~842x595 pt) stays crisp under 4M pixels.
        let (wl, hl) = copy_page_pixel_size(842.0, 595.0, 0).unwrap();
        assert_eq!((wl, hl), (h0, w0));
        assert!((wl as i64) * (hl as i64) <= COPY_MAX_PIXELS);

        // Square and oversized pages stay within side & 4M pixel caps.
        let (ws, hs) = copy_page_pixel_size(5000.0, 5000.0, 0).unwrap();
        assert!(ws <= COPY_MAX_SIDE && hs <= COPY_MAX_SIDE);
        assert!((ws as i64) * (hs as i64) <= COPY_MAX_PIXELS);

        // Small valid pages cap upscaling at 4x instead of blowing up to 1800px.
        assert_eq!(copy_page_pixel_size(50.0, 50.0, 0), Some((200, 200)));

        // Extreme aspect ratio stays within side/pixel caps and >= 1px on short edge.
        let (wb, hb) = copy_page_pixel_size(10000.0, 10.0, 0).unwrap();
        assert!(wb <= COPY_MAX_SIDE && wb >= 1800, "got {wb}x{hb}");
        assert!(hb >= 1);
        assert!((wb as i64) * (hb as i64) <= COPY_MAX_PIXELS);

        // Degenerate (< 4 pt) and invalid dimensions return None instead of upscaling corrupt pages.
        assert_eq!(copy_page_pixel_size(1.0, 1.0, 0), None);
        assert_eq!(copy_page_pixel_size(3.5, 800.0, 0), None);
        assert_eq!(copy_page_pixel_size(800.0, 3.5, 0), None);
        assert_eq!(copy_page_pixel_size(0.0, 800.0, 0), None);
        assert_eq!(copy_page_pixel_size(-10.0, 800.0, 0), None);
        assert_eq!(copy_page_pixel_size(f32::NAN, 800.0, 0), None);
    }
}
