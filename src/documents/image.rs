//! Images: PNG, JPG, GIF, BMP, TIFF, WebP, icons, WMF/EMF and JPEG XR, plus HEIC and AVIF where Windows has the codec.
//!
//! Decoded by Windows Imaging Component straight to window size (a 50-megapixel photo costs a
//! window's worth of pixels, not 200 MB), first frame only, EXIF orientation applied. The WIC
//! code lives on the Windows side (`src/win/wic.rs`) and reaches this module through
//! [`platform`](super::platform); sizing, orientation, alpha and the [`Document`] itself are
//! plain Rust, tested on Linux through a [`Source`] stand-in. WebP is decoded in Rust
//! ([`webp`](super::webp)), by its header, so it needs no Store extension.
//!
//! Which reader a picture goes to (this module's WIC, or WebP, icons, metafiles, Photoshop,
//! RAW, SVG, a photo decoder process) is decided in [`picture_decoding`](super::picture_decoding),
//! for files and for pictures inside other files alike.
//!
//! A multi-page TIFF (scans, faxes) is shown as a stack of pages like a PDF, with a page label.
//! Only the tiles of pages on screen are decoded, under a 4 MB cache like PDF's.

use std::{path::Path, sync::Arc, time::Instant};

use super::platform::Platform;
use super::{
    theme, ui_icons,
    page_stack::{self, PageSource, PageStack, PagedDocument, PlacedPage, TileCache},
    Align, Bitmap, Brush, Color, Dash, Document, Format, Frame, Item, Measure, OpenContext, Rect, Seg, Selectable, Size, Steps, TextStyle, Vector,
    ViewMode, Viewport, MAX_ZOOM, MIN_ZOOM,
};

pub const EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "jpe", "jfif", "gif", "bmp", "dib", "tif", "tiff", "webp", "heic", "heif", "avif", "ico", "cur",
    "emf", "wmf", "jxr", "wdp", "hdp",
];

pub const FORMAT: Format = Format { name: "image", extensions: EXTENSIONS, folders: false, open };


/// Rendered page tiles kept for scrolling back through a multi-page TIFF.
const PAGE_CACHE_BYTES: usize = 4 * 1024 * 1024;

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let picture = super::picture_decoding::PictureFile::new(path, ctx.host.platform);
    // The header may pick another type's reader (a Photoshop file named .png): its switch holds.
    if let Some(shown) = super::switched(picture.reader().type_name(), path, ctx) {
        return shown;
    }
    open_picture(path, picture.open(ctx)?)
}

/// The document for picture file `path` opened as `src`: a stack of pages for a multi-page
/// TIFF, else the picture fitted to the window (its File card if it later fails to decode).
pub fn open_picture(path: &Path, src: Box<dyn Source>) -> Result<Box<dyn Document>, String> {
    if src.pages() > 1 {
        return Ok(pages_document(src));
    }
    let mut doc = ImageDoc::new(src, surround_bg);
    doc.path = Some(path.to_path_buf());
    Ok(Box::new(doc))
}

/// An image that can be decoded at any size: WIC on Windows, a stand-in in tests.
pub trait Source {
    /// Size of the image as shown, in pixels (after EXIF orientation).
    fn size(&self) -> Size;
    /// The first frame, upright, at [`fit_within`]`(self.size(), max)`, transparency over `bg`.
    fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String>;

    /// Like [`decode`](Self::decode), but preserves premultiplied BGRA alpha (`Bitmap::alpha = true`)
    /// so transparent pixels reveal an underlying backdrop (e.g. checkerboard). Sources without
    /// alpha support fall back to opaque [`decode`](Self::decode).
    fn decode_alpha(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
        self.decode(max, bg)
    }

    /// Pages in the file: a multi-page TIFF's frames. 1 for everything else.
    fn pages(&self) -> usize {
        1
    }

    /// Size of page `index` in pixels.
    fn page_size(&mut self, _index: usize) -> Size {
        self.size()
    }

    /// The part `src` of page `index` scaled to `full` pixels, transparency over `bg`.
    fn render_page(&mut self, _index: usize, _full: Size, _src: Rect, _bg: Color) -> Result<Bitmap, String> {
        Err("This image has one page".to_string())
    }

    /// Like [`render_page`](Self::render_page), preserving premultiplied BGRA alpha
    /// (`Bitmap::alpha = true`) when supported.
    fn render_page_alpha(&mut self, index: usize, full: Size, src: Rect, bg: Color) -> Result<Bitmap, String> {
        self.render_page(index, full, src, bg)
    }

    /// Number of animation frames (> 1 ONLY for animated GIF/WebP, never for multi-page TIFFs).
    fn anim_frames(&self) -> usize {
        1
    }

    /// Short format tag shown on the animation control pill ("GIF" or "WebP").
    fn anim_label(&self) -> &'static str {
        "GIF"
    }

    /// Decodes animation frame `index` upright at [`fit_within`]`(self.size(), max)`, returning
    /// `(bitmap, delay_ms)`. When `alpha` is true, keeps premultiplied BGRA alpha; otherwise
    /// composites over `bg`.
    fn anim_frame(&mut self, _index: usize, max: Size, bg: Color, alpha: bool) -> Result<(Bitmap, u32), String> {
        let b = if alpha {
            self.decode_alpha(max, bg)?
        } else {
            self.decode(max, bg)?
        };
        Ok((b, 100))
    }

    /// On-demand EXIF metadata fields (`(label, value)` pairs) for the info popover.
    fn exif_fields(&mut self) -> Vec<(&'static str, String)> {
        Vec::new()
    }
}

/// The pages of a multi-page image, stacked and scrolled like a PDF's.
pub fn pages_document(mut src: Box<dyn Source>) -> Box<dyn Document> {
    let sizes: Vec<(f32, f32)> = (0..src.pages())
        .map(|i| {
            let s = src.page_size(i);
            (s.width as f32, s.height as f32)
        })
        .collect();
    let stack = PageStack::new(sizes);
    Box::new(PagedDocument::new(
        stack,
        ImagePages { src, cache: TileCache::new(PAGE_CACHE_BYTES), last_paper: theme::ui_colors().paper_bg },
    ))
}

pub struct ImagePages {
    src: Box<dyn Source>,
    cache: TileCache,
    last_paper: Color,
}

impl PageSource for ImagePages {
    const KIND: &'static str = "image-pages";
    const VIEW_KEY: &'static str = "tiff";
    const TEXT: bool = false;

    fn draw_page(&mut self, f: &mut Frame, placed: &PlacedPage, _scale: f64, window: Size, _m: &dyn Measure) {
        self.cache.set_budget(page_stack::tile_cache_budget(window));
        let paper = theme::ui_colors().paper_bg;
        let dark = theme::is_dark();
        if paper != self.last_paper {
            self.cache.clear();
            self.last_paper = paper;
        }
        f.fill(placed.rect, paper);
        let full = Size { width: placed.rect.w, height: placed.rect.h };
        let ImagePages { src, cache, .. } = self;
        page_stack::draw_tiled(f, cache, placed, window, |tile| {
            let render_bg = if dark { Color::WHITE } else { paper };
            let mut bmp = src.render_page(placed.index, full, tile, render_bg).ok()?;
            if dark {
                // Soften pure white (#FFFFFF -> paper_bg) so both transparent and opaque
                // scanned TIFF pages match PDF's soft dark-mode paper without glare or seams.
                let (pr, pg, pb) = (paper.r as u16, paper.g as u16, paper.b as u16);
                for px in bmp.bgrx.chunks_exact_mut(4) {
                    px[0] = ((px[0] as u16 * pb + 127) / 255) as u8;
                    px[1] = ((px[1] as u16 * pg + 127) / 255) as u8;
                    px[2] = ((px[2] as u16 * pr + 127) / 255) as u8;
                }
            }
            Some(bmp)
        });
    }

    fn end_frame(&mut self) {
        self.cache.end_frame();
    }
}

/// The image document: the picture fitted to the window and centred, never enlarged, on the
/// theme's surround.
pub fn document(src: Box<dyn Source>) -> Box<dyn Document> {
    Box::new(ImageDoc::new(src, surround_bg))
}

/// [`document`] for a picture shown on a page (an email's attachment): see-through parts are
/// blended onto the theme's paper instead of the surround.
pub fn document_on_paper(src: Box<dyn Source>) -> Box<dyn Document> {
    Box::new(ImageDoc::new(src, paper_bg))
}

fn surround_bg() -> Color {
    theme::surround().bg
}

fn paper_bg() -> Color {
    theme::palette().paper
}

/// Maximum RAM held by decoded animation frames inside one `ImageDoc` (16 MiB).
const ANIM_CACHE_BUDGET: usize = 16 * 1024 * 1024;

/// Maximum edge length when decoding a zoomed animated GIF/WebP frame.
const ANIM_MAX_EDGE: i32 = 2048;

/// Maximum frames prefilled in one forward pass on a paused backward-step cache miss.
const ANIM_BACKWARD_PREFILL: usize = 16;

type AnimCacheKey = (Size, Color, bool, u8);

struct ImageDoc {
    src: Box<dyn Source>,
    /// The picture fitted to the window (Fit, or Fill when it fits anyway).
    cache: Option<Arc<Bitmap>>,
    /// Fill: tiles of the picture at window width, decoded as they scroll into view.
    tiles: TileCache,
    /// Set when the source can't decode tiles (a photo decoded in a child process): Fill then
    /// shows the fitted picture.
    no_tiles: bool,
    /// Set once a decode fails, so it is not retried on every paint.
    error: Option<String>,
    /// The file, when it is one: a failed decode then shows its File card with the reason
    /// (a HEIC photo whose codec is missing) instead of the bare message.
    path: Option<std::path::PathBuf>,
    card: Option<Box<dyn Document>>,
    /// What the cached pixels were decoded on (see-through pixels are blended onto it): the
    /// theme changing makes them stale.
    bg: Color,
    /// What to decode on now: the surround, or a page's paper.
    backdrop: fn() -> Color,
    /// User-applied clockwise 90-degree rotation count (0..4).
    rotate_steps: u8,
    /// Draw transparent checkerboard backdrop behind the image.
    checker: bool,
    /// Total animation frames (`> 1` for animated GIF/WebP).
    anim_frames: usize,
    /// Current animation frame index (`0..anim_frames`).
    anim_index: usize,
    /// Whether animation playback is active (starts playing by default).
    anim_playing: bool,
    /// Timestamp when the current frame began displaying.
    anim_last: Option<Instant>,
    /// Delay (ms) of the current animation frame.
    anim_delay_ms: u32,
    /// Currently displayed animation frame `(index, key, bitmap, delay_ms)`, always kept
    /// regardless of [`ANIM_CACHE_BUDGET`] so oversized frames never re-decode on repaint.
    anim_current: Option<(usize, AnimCacheKey, Arc<Bitmap>, u32)>,
    /// Last frame index decoded from `self.src` (tracks decoder cursor to avoid O(N^2) rewinds).
    anim_last_decoded: Option<usize>,
    /// Bounded cache of decoded animation frames `(bitmap, delay_ms)` up to [`ANIM_CACHE_BUDGET`].
    anim_cache: Vec<Option<(Arc<Bitmap>, u32)>>,
    /// Total pixel bytes currently resident in `anim_cache`.
    anim_cache_bytes: usize,
    /// Parameters `(target_size, bg, checker, rotate_steps)` that `anim_cache` was built for.
    anim_cache_key: Option<AnimCacheKey>,
    /// Whether the pointer currently hovers over the animation control pill.
    anim_pill_hover: bool,
}

impl ImageDoc {
    fn new(src: Box<dyn Source>, backdrop: fn() -> Color) -> Self {
        let anim_frames = src.anim_frames().max(1);
        let anim_cache = if anim_frames > 1 { vec![None; anim_frames] } else { Vec::new() };
        ImageDoc {
            src,
            cache: None,
            tiles: TileCache::new(PAGE_CACHE_BYTES),
            no_tiles: false,
            error: None,
            path: None,
            card: None,
            bg: backdrop(),
            backdrop,
            rotate_steps: 0,
            checker: false,
            anim_frames,
            anim_index: 0,
            anim_playing: true,
            anim_last: None,
            anim_delay_ms: 100,
            anim_current: None,
            anim_last_decoded: None,
            anim_cache,
            anim_cache_bytes: 0,
            anim_cache_key: None,
            anim_pill_hover: false,
        }
    }

    fn clear_anim_cache(&mut self) {
        for slot in &mut self.anim_cache {
            *slot = None;
        }
        self.anim_cache_bytes = 0;
        self.anim_cache_key = None;
        self.anim_current = None;
    }

    /// Inserts `index` into `anim_cache`, evicting the frames furthest from `index` on the
    /// animation ring so both forward playback, looping and backward stepping retain nearby frames.
    fn store_anim_cache(&mut self, index: usize, bitmap: Arc<Bitmap>, delay_ms: u32) {
        if index >= self.anim_cache.len() {
            return;
        }
        let bytes = bitmap.bgrx.len();
        if bytes > ANIM_CACHE_BUDGET {
            return;
        }
        if let Some((old, _)) = self.anim_cache[index].take() {
            self.anim_cache_bytes = self.anim_cache_bytes.saturating_sub(old.bgrx.len());
        }
        let n = self.anim_frames.max(1);
        while self.anim_cache_bytes.saturating_add(bytes) > ANIM_CACHE_BUDGET {
            let evict = self
                .anim_cache
                .iter()
                .enumerate()
                .filter(|&(i, slot)| i != index && slot.is_some())
                .max_by_key(|&(i, _)| {
                    let d = i.abs_diff(index);
                    d.min(n.saturating_sub(d))
                })
                .map(|(i, _)| i);
            let Some(evict) = evict else {
                self.anim_cache_bytes = 0;
                break;
            };
            if let Some((old, _)) = self.anim_cache[evict].take() {
                self.anim_cache_bytes = self.anim_cache_bytes.saturating_sub(old.bgrx.len());
            }
        }
        self.anim_cache[index] = Some((bitmap, delay_ms));
        self.anim_cache_bytes = self.anim_cache_bytes.saturating_add(bytes);
    }

    fn decode_and_cache_anim_frame(
        &mut self,
        idx: usize,
        decode_max: Size,
        cache_key: AnimCacheKey,
        make_current: bool,
    ) -> Result<(Arc<Bitmap>, u32), String> {
        let (b, delay_ms) = self.src.anim_frame(idx, decode_max, self.bg, self.checker)?;
        self.anim_last_decoded = Some(idx);
        let b = if self.rotate_steps != 0 { rotate_bitmap_cw(&b, self.rotate_steps) } else { b };
        let arc_b = Arc::new(b);
        let delay = delay_ms.max(16);
        self.store_anim_cache(idx, arc_b.clone(), delay);
        if make_current {
            self.anim_delay_ms = delay;
            self.anim_current = Some((idx, cache_key, arc_b.clone(), delay));
            self.cache = Some(arc_b.clone());
        }
        Ok((arc_b, delay))
    }

    fn toggle_anim_play(&mut self) {
        self.anim_playing = !self.anim_playing;
        self.anim_last = if self.anim_playing { Some(Instant::now()) } else { None };
    }

    fn anim_pill_text(&self) -> String {
        if self.anim_playing {
            format!("{} {}/{} · 暂停", self.src.anim_label(), self.anim_index + 1, self.anim_frames)
        } else {
            format!("已暂停 · {}/{}", self.anim_index + 1, self.anim_frames)
        }
    }

    fn anim_pill_rect(&self, vp: &Viewport, m: &dyn Measure) -> Rect {
        if self.anim_frames <= 1 || self.error.is_some() || self.card.is_some() {
            return Rect::default();
        }
        let ui_vp = vp.zoomed(1.0);
        if vp.width < ui_vp.px(120) || vp.height < ui_vp.px(60) {
            return Rect::default();
        }
        let style = TextStyle::sized(ui_vp.px(11));
        let text = self.anim_pill_text();
        let text_w = m.text_width(&text, &style);
        let pad_x = ui_vp.px(10);
        let icon_w = ui_vp.px(10);
        let gap = ui_vp.px(6);
        let pill_h = ui_vp.px(26).max(m.line_height(&style) + ui_vp.px(6));
        let pill_w = (pad_x + icon_w + gap + text_w + pad_x).min((vp.width - ui_vp.px(24)).max(0));
        let margin = ui_vp.px(12);
        Rect::new(margin, vp.height - margin - pill_h, pill_w, pill_h)
    }

    fn draw_anim_pill(&self, f: &mut Frame, vp: &Viewport, m: &dyn Measure) {
        let rect = self.anim_pill_rect(vp, m);
        if rect.w <= 0 || rect.h <= 0 {
            return;
        }
        let ui_vp = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let fill = if self.anim_pill_hover { ui.surface_hover } else { ui.bar_bg };
        let border = if !self.anim_playing { ui.accent } else { ui.border_strong };
        let fg = if !self.anim_playing { ui.accent } else { ui.text };
        let stroke = ui_vp.px(1).max(1) as f32;
        ui_icons::rounded_box(f, rect, rect.h as f32 * 0.5, Some(fill), Some((border, stroke, Dash::Solid)));

        let pad_x = ui_vp.px(10);
        let icon_w = ui_vp.px(10);
        let gap = ui_vp.px(6);
        let icon_h = ui_vp.px(10).max(6);
        let ix = rect.x + pad_x;
        let iy = rect.y + (rect.h - icon_h) / 2;
        if self.anim_playing {
            let bar_w = (icon_w / 3).max(2);
            let r = (bar_w as f32 * 0.4).max(1.0);
            ui_icons::rounded_box(f, Rect::new(ix + 1, iy, bar_w, icon_h), r, Some(fg), None);
            ui_icons::rounded_box(f, Rect::new(ix + icon_w - bar_w - 1, iy, bar_w, icon_h), r, Some(fg), None);
        } else {
            let g = icon_h as f32;
            let tri = Vector {
                segs: vec![Seg::Move(1.0, 0.0), Seg::Line(g * 0.9, g * 0.5), Seg::Line(1.0, g), Seg::Close],
                fill: Some(Brush::Solid(fg)),
                pen: None,
            };
            f.items.push(Item::Shape { rect: Rect::new(ix, iy, icon_w, icon_h), shape: Arc::new(tri) });
        }

        let style = TextStyle { align: Align::Left, ..TextStyle::sized(ui_vp.px(11)) }.colored(fg);
        let lh = m.line_height(&style);
        let tx = ix + icon_w + gap;
        let tw = (rect.right() - pad_x - tx).max(0);
        f.text(Rect::new(tx, rect.y + (rect.h - lh) / 2, tw, lh), self.anim_pill_text(), style);
    }

    fn effective_native_size(&self) -> Size {
        let s = self.src.size();
        if self.rotate_steps % 2 == 1 {
            Size { width: s.height, height: s.width }
        } else {
            s
        }
    }
}

fn hit_rect(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

fn rotate_bitmap_cw(b: &Bitmap, steps: u8) -> Bitmap {
    let steps = steps % 4;
    if steps == 0 || b.width <= 0 || b.height <= 0 {
        return Bitmap { alpha: b.alpha, width: b.width, height: b.height, bgrx: b.bgrx.clone() };
    }
    let (w, h) = (b.width as usize, b.height as usize);
    let (nw, nh) = if steps % 2 == 1 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match steps {
                1 => (h - 1 - y, x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (y, w - 1 - x),
            };
            let src_i = (y * w + x) * 4;
            let dst_i = (ny * nw + nx) * 4;
            out[dst_i..dst_i + 4].copy_from_slice(&b.bgrx[src_i..src_i + 4]);
        }
    }
    Bitmap { alpha: b.alpha, width: nw as i32, height: nh as i32, bgrx: out }
}

fn intersect_rect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    Rect::new(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
}

/// Draws a transparent checkerboard strictly inside `area`, with its 16px grid anchored to
/// `(origin_x, origin_y)` so panning/scrolling never makes the squares swim.
fn draw_checkerboard(f: &mut Frame, area: Rect, origin_x: i32, origin_y: i32, dark: bool) {
    if area.w <= 0 || area.h <= 0 {
        return;
    }
    let cell = 16;
    let c1 = if dark { Color::hex(0x2A2A2A) } else { Color::hex(0xE4E7EC) };
    let c2 = if dark { Color::hex(0x1E1E1E) } else { Color::hex(0xFFFFFF) };
    f.fill(area, c2);
    let first_col = (area.x - origin_x).div_euclid(cell);
    let last_col = (area.right() - 1 - origin_x).div_euclid(cell);
    let first_row = (area.y - origin_y).div_euclid(cell);
    let last_row = (area.bottom() - 1 - origin_y).div_euclid(cell);
    for row in first_row..=last_row {
        let cy0 = (origin_y + row * cell).max(area.y);
        let cy1 = (origin_y + (row + 1) * cell).min(area.bottom());
        let ch = cy1 - cy0;
        if ch <= 0 {
            continue;
        }
        for col in first_col..=last_col {
            if (row + col).rem_euclid(2) != 0 {
                continue;
            }
            let cx0 = (origin_x + col * cell).max(area.x);
            let cx1 = (origin_x + (col + 1) * cell).min(area.right());
            let cw = cx1 - cx0;
            if cw > 0 {
                f.fill(Rect::new(cx0, cy0, cw, ch), c1);
            }
        }
    }
}

/// Maximum edge length when decoding a zoomed rotated image without tiling.
const ROTATED_MAX_EDGE: i32 = 4096;

/// Maximum edge length for clipboard bitmap copy (`Ctrl+C`), balancing sharpness and memory.
const COPY_MAX_EDGE: i32 = 2048;

impl Document for ImageDoc {
    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Nothing
    }

    fn kind(&self) -> &'static str {
        "image"
    }

    fn view_key(&self) -> Option<&'static str> {
        self.error.is_none().then_some("image")
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let window = Size { width: vp.width, height: vp.height };
        let colors = theme::surround();
        let bg = (self.backdrop)();
        if bg != self.bg {
            self.bg = bg;
            self.cache = None;
            self.tiles.clear();
            self.clear_anim_cache();
        }
        let mut f = Frame::new(self.bg, window, Steps::for_viewport(vp));
        if vp.width <= 0 || vp.height <= 0 {
            return f;
        }
        if self.error.is_none() && !self.no_tiles && self.rotate_steps == 0 && self.anim_frames <= 1 {
            let shown = shown_size(self.src.size(), vp, true);
            if shown.width > vp.width || shown.height > vp.height {
                if self.view_tiled(&mut f, vp, shown) {
                    return f;
                }
                self.no_tiles = true;
                f = Frame::new(self.bg, window, Steps::for_viewport(vp));
            }
        }
        self.tiles.clear();
        let eff_native = self.effective_native_size();
        let shown = shown_size(eff_native, vp, self.anim_frames > 1);

        if self.anim_frames > 1 {
            // When zoomed in or filling a tall animation, decode crisply up to `shown` capped at
            // `ANIM_MAX_EDGE` (2048px per edge) so Fill/Zoom aren't blurry or dead toggles.
            let desired_box = if shown.width > vp.width || shown.height > vp.height {
                Size {
                    width: shown.width.max(window.width).min(ANIM_MAX_EDGE),
                    height: shown.height.max(window.height).min(ANIM_MAX_EDGE),
                }
            } else {
                window
            };
            let target = fit_within(eff_native, desired_box);
            let cache_key = (target, self.bg, self.checker, self.rotate_steps);
            if self.anim_cache_key != Some(cache_key) {
                self.clear_anim_cache();
                self.anim_cache_key = Some(cache_key);
                self.cache = None;
            }
            if self.error.is_none() {
                let now = Instant::now();
                if self.anim_playing {
                    if let Some(last) = self.anim_last {
                        let elapsed = now.duration_since(last).as_millis() as u64;
                        let delay = self.anim_delay_ms.max(16) as u64;
                        let tol = if delay >= 20 { 2 } else { 0 };
                        if elapsed + tol >= delay {
                            self.anim_index = (self.anim_index + 1) % self.anim_frames;
                            self.anim_last = Some(now);
                        }
                    } else {
                        self.anim_last = Some(now);
                    }
                }
                let target_idx = self.anim_index;
                if let Some((cur_idx, cur_key, cur_bmp, cur_delay)) = &self.anim_current {
                    if *cur_idx == target_idx && *cur_key == cache_key {
                        self.anim_delay_ms = *cur_delay;
                        self.cache = Some(cur_bmp.clone());
                    } else {
                        self.cache = None;
                    }
                } else {
                    self.cache = None;
                }
                if self.cache.is_none() {
                    if let Some((cached_bmp, delay)) = self.anim_cache.get(target_idx).and_then(|s| s.clone()) {
                        self.anim_delay_ms = delay;
                        self.anim_current = Some((target_idx, cache_key, cached_bmp.clone(), delay));
                        self.cache = Some(cached_bmp);
                    } else {
                        let decode_max = if self.rotate_steps % 2 == 1 {
                            Size { width: desired_box.height, height: desired_box.width }
                        } else {
                            desired_box
                        };
                        // On a paused backward-step or wrap-around cache miss, populate a small
                        // preceding window in one forward pass so consecutive backward steps hit
                        // cache in O(1) instead of rewinding from frame 0 on every keypress (O(N^2)).
                        let frame_bytes = (target.width.max(1) as usize)
                            .saturating_mul(target.height.max(1) as usize)
                            .saturating_mul(4);
                        let max_fit = if frame_bytes > 0 { ANIM_CACHE_BUDGET / frame_bytes } else { 0 };
                        let window_len = max_fit.min(ANIM_BACKWARD_PREFILL);
                        let should_prefill = !self.anim_playing
                            && window_len >= 2
                            && target_idx > 0
                            && self.anim_last_decoded.is_some_and(|last| last > target_idx || target_idx > last + 1);
                        if should_prefill {
                            let mut start = target_idx.saturating_sub(window_len - 1);
                            if let Some(last) = self.anim_last_decoded {
                                if last < target_idx {
                                    start = start.max(last + 1);
                                }
                            }
                            for idx in start..=target_idx {
                                if idx < target_idx && self.anim_cache.get(idx).is_some_and(Option::is_some) {
                                    continue;
                                }
                                if let Err(e) =
                                    self.decode_and_cache_anim_frame(idx, decode_max, cache_key, idx == target_idx)
                                {
                                    self.error = Some(e);
                                    break;
                                }
                            }
                        } else if let Err(e) = self.decode_and_cache_anim_frame(target_idx, decode_max, cache_key, true) {
                            self.error = Some(e);
                        }
                    }
                }
            }
        } else {
            // When rotated and zoomed in, allow decoding up to `shown` (capped at 4096px/edge) so
            // rotated zoomed images remain sharp instead of stretching the unzoomed fit bitmap.
            let desired_box = if self.rotate_steps != 0 && (shown.width > vp.width || shown.height > vp.height) {
                Size {
                    width: shown.width.max(window.width).min(ROTATED_MAX_EDGE),
                    height: shown.height.max(window.height).min(ROTATED_MAX_EDGE),
                }
            } else {
                window
            };
            let target = fit_within(eff_native, desired_box);
            // Same size or smaller: paint scales the cached pixels. Bigger: decode again, sharp.
            let stale = match &self.cache {
                Some(b) => target.width > b.width || target.height > b.height,
                None => true,
            };
            if stale && self.error.is_none() {
                self.cache = None; // free the old pixels before decoding the new ones
                let decode_max = if self.rotate_steps % 2 == 1 {
                    Size { width: desired_box.height, height: desired_box.width }
                } else {
                    desired_box
                };
                let decoded = if self.checker {
                    self.src.decode_alpha(decode_max, self.bg)
                } else {
                    self.src.decode(decode_max, self.bg)
                };
                match decoded {
                    Ok(b) => {
                        let b = if self.rotate_steps != 0 { rotate_bitmap_cw(&b, self.rotate_steps) } else { b };
                        self.cache = Some(Arc::new(b));
                    }
                    Err(e) => self.error = Some(e),
                }
            }
        }
        if let (Some(e), Some(path), None) = (&self.error, &self.path, &self.card) {
            self.card = Some(super::file_card::open(path, Some(e)));
        }
        if let Some(card) = self.card.as_mut() {
            return card.view(vp, m);
        }
        if let Some(b) = &self.cache {
            let (extent, rect) = place(shown, vp);
            f.extent = extent;
            let win_rect = Rect::new(0, 0, vp.width, vp.height);
            if extent == window {
                if self.checker {
                    draw_checkerboard(&mut f, intersect_rect(rect, win_rect), rect.x, rect.y, theme::is_dark());
                }
                f.items.push(Item::Bitmap { rect, bitmap: b.clone() });
            } else if let Some((part, on_screen)) = visible_part(b, rect, window) {
                if self.checker {
                    draw_checkerboard(&mut f, intersect_rect(on_screen, win_rect), rect.x, rect.y, theme::is_dark());
                }
                // Zoomed in on a picture that can't decode tiles (a photo from the decoder
                // process, or a rotated image): the cached pixels enlarged, only the part in the window.
                f.items.push(Item::Bitmap { rect: on_screen, bitmap: Arc::new(part) });
            }
            if self.anim_frames > 1 {
                self.draw_anim_pill(&mut f, vp, m);
            }
        } else if let Some(e) = &self.error {
            let style = TextStyle::sized(vp.px(12)).colored(colors.soft);
            let pad = vp.px(16);
            f.text(Rect::new(pad, pad, (vp.width - 2 * pad).max(0), m.line_height(&style)), e.clone(), style);
        }
        f
    }

    fn repaint_after(&self) -> Option<u32> {
        if self.anim_frames <= 1 || !self.anim_playing || self.error.is_some() || self.card.is_some() {
            return None;
        }
        let delay = self.anim_delay_ms.max(16);
        let remaining = match self.anim_last {
            Some(last) => delay.saturating_sub(last.elapsed().as_millis().min(u32::MAX as u128) as u32),
            None => delay,
        };
        Some(remaining.clamp(16, 1000))
    }

    fn media_key(&mut self, key: super::media::PlayKey) -> bool {
        if self.anim_frames <= 1 || self.error.is_some() || self.card.is_some() {
            return false;
        }
        match key {
            super::media::PlayKey::Toggle => {
                self.toggle_anim_play();
                true
            }
            super::media::PlayKey::Back if !self.anim_playing => {
                self.anim_index = (self.anim_index + self.anim_frames - 1) % self.anim_frames;
                self.anim_last = None;
                true
            }
            super::media::PlayKey::Forward if !self.anim_playing => {
                self.anim_index = (self.anim_index + 1) % self.anim_frames;
                self.anim_last = None;
                true
            }
            _ => false,
        }
    }

    fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        hit_rect(self.anim_pill_rect(vp, m), x, y)
    }

    fn hover(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        let next = x >= 0 && y >= 0 && hit_rect(self.anim_pill_rect(vp, m), x, y);
        std::mem::replace(&mut self.anim_pill_hover, next) != next
    }

    fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        if hit_rect(self.anim_pill_rect(vp, m), x, y) {
            self.toggle_anim_play();
            Some(vp.clone())
        } else {
            None
        }
    }

    fn rotate_image_cw(&mut self) -> bool {
        self.rotate_steps = (self.rotate_steps + 1) % 4;
        self.cache = None;
        self.tiles.clear();
        self.clear_anim_cache();
        true
    }

    fn image_rotate_steps(&self) -> u8 {
        self.rotate_steps & 3
    }

    fn toggle_image_checker(&mut self) -> bool {
        self.checker = !self.checker;
        self.cache = None;
        self.tiles.clear();
        self.clear_anim_cache();
        true
    }

    fn image_checker(&self) -> bool {
        self.checker
    }

    fn meta_badge(&self) -> Option<String> {
        if self.error.is_some() || self.card.is_some() {
            return None;
        }
        let s = self.effective_native_size();
        if s.width <= 0 || s.height <= 0 {
            return None;
        }
        if self.anim_frames > 1 {
            Some(format!("{}×{} · {} 帧", s.width, s.height, self.anim_frames))
        } else {
            Some(format!("{}×{}", s.width, s.height))
        }
    }

    fn actual_size_zoom(&self, vp: &Viewport) -> Option<f32> {
        if self.error.is_some() || self.card.is_some() || vp.width <= 0 || vp.height <= 0 {
            return None;
        }
        let native = self.effective_native_size();
        if native.width <= 0 || native.height <= 0 {
            return None;
        }
        let window = Size { width: vp.width, height: vp.height };
        let uses_fill = vp.mode == ViewMode::Fill
            && (self.anim_frames > 1 || (!self.no_tiles && self.rotate_steps == 0));
        let base = if uses_fill { fill_width(native, vp.width) } else { fit_within(native, window) };
        let zx = native.width as f32 / base.width.max(1) as f32;
        let zy = native.height as f32 / base.height.max(1) as f32;
        Some(zx.max(zy).clamp(MIN_ZOOM, MAX_ZOOM))
    }

    fn exif_info(&mut self) -> Vec<(&'static str, String)> {
        if self.error.is_some() || self.card.is_some() {
            return Vec::new();
        }
        let mut info = Vec::new();
        let s = self.effective_native_size();
        if s.width > 0 && s.height > 0 {
            info.push(("像素尺寸", format!("{}×{}", s.width, s.height)));
        }
        if self.anim_frames > 1 {
            info.push(("动图帧数", format!("{} 帧 ({})", self.anim_frames, self.src.anim_label())));
        }
        info.extend(self.src.exif_fields());
        info
    }

    fn copy_image(&mut self) -> Option<Bitmap> {
        if self.error.is_some() || self.card.is_some() {
            return None;
        }
        let max = Size { width: COPY_MAX_EDGE, height: COPY_MAX_EDGE };
        if self.anim_frames > 1 {
            let decode_max = if self.rotate_steps % 2 == 1 {
                Size { width: max.height, height: max.width }
            } else {
                max
            };
            let res = self.src.anim_frame(self.anim_index, decode_max, Color::WHITE, false);
            if res.is_ok() {
                self.anim_last_decoded = Some(self.anim_index);
            }
            return match res {
                Ok((b, _)) => {
                    let b = if b.alpha { composite(b.width, b.height, b.bgrx, Color::WHITE) } else { b };
                    Some(if self.rotate_steps != 0 { rotate_bitmap_cw(&b, self.rotate_steps) } else { b })
                }
                Err(_) => self.cache.as_ref().map(|b| {
                    if b.alpha {
                        composite(b.width, b.height, b.bgrx.clone(), Color::WHITE)
                    } else {
                        Bitmap { alpha: false, width: b.width, height: b.height, bgrx: b.bgrx.clone() }
                    }
                }),
            };
        }
        let want = fit_within(self.effective_native_size(), max);
        if let Some(b) = &self.cache {
            if b.width >= want.width && b.height >= want.height && !self.checker && !b.alpha && self.bg == Color::WHITE {
                return Some(Bitmap { alpha: false, width: b.width, height: b.height, bgrx: b.bgrx.clone() });
            }
        }
        match self.src.decode(max, Color::WHITE) {
            Ok(b) => {
                let b = if b.alpha { composite(b.width, b.height, b.bgrx, Color::WHITE) } else { b };
                Some(if self.rotate_steps != 0 { rotate_bitmap_cw(&b, self.rotate_steps) } else { b })
            }
            Err(_) => self.cache.as_ref().map(|b| {
                if b.alpha {
                    composite(b.width, b.height, b.bgrx.clone(), Color::WHITE)
                } else {
                    Bitmap { alpha: false, width: b.width, height: b.height, bgrx: b.bgrx.clone() }
                }
            }),
        }
    }
}

impl ImageDoc {
    /// A picture bigger than the window at `full` size (Fill on a tall picture, or zoomed in):
    /// only its tiles on screen are decoded, at that size. False if the source can't decode tiles.
    fn view_tiled(&mut self, f: &mut Frame, vp: &Viewport, full: Size) -> bool {
        self.cache = None; // the fitted picture isn't shown: let its pixels go
        let (extent, rect) = place(full, vp);
        f.extent = extent;
        let placed = PlacedPage { index: 0, rect };
        let window = Size { width: vp.width, height: vp.height };
        self.tiles.set_budget(page_stack::tile_cache_budget(window));
        if self.checker {
            let vis = intersect_rect(rect, Rect::new(0, 0, vp.width, vp.height));
            draw_checkerboard(f, vis, rect.x, rect.y, theme::is_dark());
        }
        let ImageDoc { src, tiles, bg, checker, .. } = self;
        let bg = *bg;
        let checker = *checker;
        let mut failed = false;
        page_stack::draw_tiled(f, tiles, &placed, window, |tile| {
            let res = if checker {
                src.render_page_alpha(0, full, tile, bg)
            } else {
                src.render_page(0, full, tile, bg)
            };
            match res {
                Ok(b) => Some(b),
                Err(_) => {
                    failed = true;
                    None
                }
            }
        });
        self.tiles.end_frame();
        !failed
    }
}

/// Largest side a zoomed picture is drawn at, in pixels.
const MAX_SHOWN: f64 = 65536.0;

/// The size a picture of `native` size is shown at in `vp`: Fill or Fit (with `tiles`; without,
/// always the fitted picture), times the zoom.
fn shown_size(native: Size, vp: &Viewport, tiles: bool) -> Size {
    let window = Size { width: vp.width, height: vp.height };
    let base = if tiles && vp.mode == ViewMode::Fill { fill_width(native, vp.width) } else { fit_within(native, window) };
    let (w, h) = (base.width as f64, base.height as f64);
    let zoom = (vp.zoom as f64).min(MAX_SHOWN / w.max(h));
    Size { width: ((w * zoom).round() as i32).max(1), height: ((h * zoom).round() as i32).max(1) }
}

/// The content's extent and the picture's rect in the window for a picture shown at `shown`:
/// centred along a side that fits the window, scrolled along one that doesn't.
fn place(shown: Size, vp: &Viewport) -> (Size, Rect) {
    let extent = Size { width: shown.width.max(vp.width), height: shown.height.max(vp.height) };
    let at = |shown: i32, window: i32, scroll: i32| {
        if shown <= window {
            (window - shown) / 2
        } else {
            -scroll.clamp(0, shown - window)
        }
    };
    let rect = Rect::new(at(shown.width, vp.width, vp.scroll_x), at(shown.height, vp.height, vp.scroll_y), shown.width, shown.height);
    (extent, rect)
}

/// The pixels of `b` that land in `window` when `b` is drawn stretched to `rect`, and the rect
/// to draw them at. `None` if none do.
fn visible_part(b: &Bitmap, rect: Rect, window: Size) -> Option<(Bitmap, Rect)> {
    let (x0, x1) = (rect.x.max(0), rect.right().min(window.width));
    let (y0, y1) = (rect.y.max(0), rect.bottom().min(window.height));
    if x0 >= x1 || y0 >= y1 || b.width <= 0 || b.height <= 0 {
        return None;
    }
    // Window x to bitmap column, rounded out; and back.
    let to_src = |v: i32, origin: i32, shown: i32, size: i32, up: bool| {
        let n = (v - origin) as i64 * size as i64;
        let d = shown.max(1) as i64;
        (if up { (n + d - 1) / d } else { n / d }).clamp(0, size as i64) as i32
    };
    let to_dst = |c: i32, origin: i32, shown: i32, size: i32| origin + (c as i64 * shown as i64 / size as i64) as i32;
    let (sx0, sx1) = (to_src(x0, rect.x, rect.w, b.width, false), to_src(x1, rect.x, rect.w, b.width, true));
    let (sy0, sy1) = (to_src(y0, rect.y, rect.h, b.height, false), to_src(y1, rect.y, rect.h, b.height, true));
    if sx0 >= sx1 || sy0 >= sy1 {
        return None;
    }
    let (w, h) = (sx1 - sx0, sy1 - sy0);
    let mut bgrx = Vec::with_capacity((w * h * 4) as usize);
    for row in sy0..sy1 {
        let start = ((row * b.width + sx0) * 4) as usize;
        bgrx.extend_from_slice(&b.bgrx[start..start + (w * 4) as usize]);
    }
    let (dx0, dx1) = (to_dst(sx0, rect.x, rect.w, b.width), to_dst(sx1, rect.x, rect.w, b.width));
    let (dy0, dy1) = (to_dst(sy0, rect.y, rect.h, b.height), to_dst(sy1, rect.y, rect.h, b.height));
    Some((Bitmap { alpha: b.alpha, width: w, height: h, bgrx }, Rect::new(dx0, dy0, dx1 - dx0, dy1 - dy0)))
}

/// Fill: the size of a picture of `native` size at the window's `width`, never enlarged.
pub fn fill_width(native: Size, width: i32) -> Size {
    let (w, h) = (native.width.max(1) as f64, native.height.max(1) as f64);
    let scale = (width.max(1) as f64 / w).min(1.0);
    Size { width: ((w * scale).round() as i32).max(1), height: ((h * scale).round() as i32).max(1) }
}

/// A vector picture format Windows draws itself (through GDI+), not WIC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metafile {
    Emf,
    /// `placeable` when it starts with the Aldus header that gives its size.
    Wmf { placeable: bool },
}

/// Whether `bytes` are a WMF or EMF picture, by their header.
pub fn metafile_kind(bytes: &[u8]) -> Option<Metafile> {
    let u16_at = |i: usize| bytes.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    if bytes.get(0..4) == Some(&[1, 0, 0, 0]) && bytes.get(40..44) == Some(b" EMF") {
        return Some(Metafile::Emf);
    }
    if bytes.get(0..4) == Some(&[0xD7, 0xCD, 0xC6, 0x9A]) {
        return Some(Metafile::Wmf { placeable: true });
    }
    // A bare WMF header: type 1 or 2, 9 words long, version 1 or 3.
    let bare = matches!(u16_at(0), Some(1 | 2)) && u16_at(2) == Some(9) && matches!(u16_at(4), Some(0x0100 | 0x0300));
    bare.then_some(Metafile::Wmf { placeable: false })
}

/// A WMF or EMF picture's size in 96-dpi pixels, from its header. A bare WMF doesn't say,
/// so it is taken as 640 x 480.
pub fn metafile_size(bytes: &[u8]) -> Option<Size> {
    let u16_at = |i: usize| Some(u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?));
    let i16_at = |i: usize| u16_at(i).map(|v| v as i16 as i32);
    let i32_at = |i: usize| Some(i32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
    Some(match metafile_kind(bytes)? {
        Metafile::Emf => {
            // rclFrame, in hundredths of a millimetre.
            let (l, t, r, b) = (i32_at(24)?, i32_at(28)?, i32_at(32)?, i32_at(36)?);
            let px = |v: i64| ((v as f64 / 2540.0 * 96.0).round().abs() as i32).clamp(1, 1 << 20);
            Size { width: px(r as i64 - l as i64), height: px(b as i64 - t as i64) }
        }
        Metafile::Wmf { placeable: true } => {
            // Aldus header: bounding box in units of `inch` per inch.
            let (l, t, r, b, inch) = (i16_at(6)?, i16_at(8)?, i16_at(10)?, i16_at(12)?, u16_at(14)?.max(1) as f64);
            let px = |v: i32| ((v as f64 / inch * 96.0).round().abs() as i32).max(1);
            Size { width: px(r - l), height: px(b - t) }
        }
        Metafile::Wmf { placeable: false } => Size { width: 640, height: 480 },
    })
}

/// Longest side a drawing (SVG, WMF, EMF) is shown at before zooming, when it says it is
/// smaller: drawings are sharp at any size, so a 24-pixel icon fills the window.
pub const VECTOR_SIDE: i32 = 2048;

/// The size a drawing of `natural` size is offered at: scaled up, keeping its shape, until
/// its longer side is [`VECTOR_SIDE`]; never scaled down.
pub fn vector_size(natural: Size) -> Size {
    let (w, h) = (natural.width.max(1) as f64, natural.height.max(1) as f64);
    let scale = (VECTOR_SIDE as f64 / w.max(h)).max(1.0);
    Size { width: ((w * scale).round() as i32).max(1), height: ((h * scale).round() as i32).max(1) }
}

/// A WMF or EMF file, drawn by Windows (GDI+) at whatever size is shown. The file is mapped
/// for each drawing rather than kept in memory (up to `picture_decoding::METAFILE_BYTES`) for
/// the preview's life.
pub struct MetafileSource {
    path: std::path::PathBuf,
    size: Size,
    platform: &'static Platform,
}

impl MetafileSource {
    pub fn open(path: &Path, platform: &'static Platform) -> Result<Self, String> {
        super::picture_decoding::checked_len(path, super::picture_decoding::METAFILE_BYTES, "This drawing is too large to preview")?;
        let natural = super::with_file_bytes(path, metafile_size).map_err(|e| e.to_string())?;
        let natural = natural.ok_or("This is not a WMF or EMF drawing")?;
        Ok(MetafileSource { size: vector_size(natural), path: path.to_path_buf(), platform })
    }
}

impl Source for MetafileSource {
    fn size(&self) -> Size {
        self.size
    }

    fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
        let full = fit_within(self.size, max);
        self.render_page(0, full, Rect::new(0, 0, full.width, full.height), bg)
    }

    fn decode_alpha(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
        let full = fit_within(self.size, max);
        self.render_page_alpha(0, full, Rect::new(0, 0, full.width, full.height), bg)
    }

    fn render_page(&mut self, _index: usize, full: Size, src: Rect, bg: Color) -> Result<Bitmap, String> {
        let draw = |bytes: &[u8]| (self.platform.draw_metafile)(bytes, full, src);
        let b = super::with_file_bytes(&self.path, draw).map_err(|e| e.to_string())??;
        Ok(composite(b.width, b.height, b.bgrx, bg))
    }

    fn render_page_alpha(&mut self, _index: usize, full: Size, src: Rect, _bg: Color) -> Result<Bitmap, String> {
        let draw = |bytes: &[u8]| (self.platform.draw_metafile)(bytes, full, src);
        super::with_file_bytes(&self.path, draw).map_err(|e| e.to_string())?
    }
}

/// WMF or EMF `bytes` (a picture inside a document) drawn to fill `max`, keeping its shape:
/// sharp at any size, so it is enlarged as well as shrunk. See-through where it draws
/// nothing, so a slide's background shows under it. Drawn by `platform`.
pub fn draw_metafile(bytes: &[u8], max: Size, platform: &Platform) -> Result<Bitmap, String> {
    let natural = metafile_size(bytes).ok_or("This picture is a damaged WMF or EMF")?;
    let big = Size { width: natural.width.max(1) * 64, height: natural.height.max(1) * 64 };
    let full = within_drawing_budget(fit_within(big, max));
    let (w, h) = (full.width.max(1), full.height.max(1));
    (platform.draw_metafile)(bytes, Size { width: w, height: h }, Rect::new(0, 0, w, h))
}

/// Most pixels a drawing (WMF or EMF) is drawn into at once: 64 MP, 256 MB. A picture in a
/// document asks for its box's size, which a damaged or hostile file can make huge.
pub const MAX_DRAWING_PIXELS: u64 = 64 * 1024 * 1024;

/// Bytes of a `w` x `h` BGRA drawing, or None when either side isn't positive or it is over
/// [`MAX_DRAWING_PIXELS`]. Worked out in 64 bits, so no size can wrap.
pub fn drawing_bytes(w: i32, h: i32) -> Option<usize> {
    let (w, h) = (u64::try_from(w).ok().filter(|&w| w > 0)?, u64::try_from(h).ok().filter(|&h| h > 0)?);
    let px = w.checked_mul(h).filter(|&px| px <= MAX_DRAWING_PIXELS)?;
    usize::try_from(px * 4).ok()
}

/// `size` shrunk, keeping its shape, until it holds at most [`MAX_DRAWING_PIXELS`]: a box
/// bigger than that gets a smaller drawing, stretched to fit.
pub fn within_drawing_budget(size: Size) -> Size {
    let (w, h) = (size.width.max(1) as f64, size.height.max(1) as f64);
    let scale = (MAX_DRAWING_PIXELS as f64 / (w * h)).sqrt().min(1.0);
    let px = |v: f64| ((v * scale).floor() as i32).max(1);
    Size { width: px(w), height: px(h) }
}

/// The size to decode an image of `native` size to so it fits inside `max`: same aspect ratio,
/// never larger than the image itself, at least 1x1.
pub fn fit_within(native: Size, max: Size) -> Size {
    let (w, h) = (native.width.max(1) as f64, native.height.max(1) as f64);
    let scale = (max.width as f64 / w).min(max.height as f64 / h).min(1.0);
    let px = |v: f64| ((v * scale).round() as i32).max(1);
    Size { width: px(w), height: px(h) }
}

/// The size a stand-in picture of `stand_in` size (an embedded thumbnail) is enlarged to so it
/// fills the `shown` box the real picture would have filled, keeping its own aspect ratio:
/// a thumbnail shaped differently from its photo is never stretched, only fitted inside.
pub fn stand_in_size(stand_in: Size, shown: Size) -> Size {
    let (w, h) = (stand_in.width.max(1) as f64, stand_in.height.max(1) as f64);
    let scale = (shown.width.max(1) as f64 / w).min(shown.height.max(1) as f64 / h);
    let px = |v: f64| ((v * scale).round() as i32).max(1);
    Size { width: px(w), height: px(h) }
}

/// An opaque picture blown up to `to` (bilinear), for a small stand-in picture shown at the
/// size the real one would have been. Smaller or equal sizes are returned as they are.
pub fn enlarge(src: Bitmap, to: Size) -> Bitmap {
    let (sw, sh) = (src.width.max(1) as usize, src.height.max(1) as usize);
    let (dw, dh) = (to.width.max(1) as usize, to.height.max(1) as usize);
    if dw <= sw || dh <= sh || src.bgrx.len() < sw * sh * 4 {
        return src;
    }
    // Source position of an output pixel's centre, in 1/256ths, clamped to the edge pixels.
    let map = |d: usize, dn: usize, sn: usize| -> (usize, usize, u32) {
        let x = ((2 * d + 1) * sn * 256 / (2 * dn)).saturating_sub(128).min((sn - 1) * 256);
        (x / 256, (x / 256 + 1).min(sn - 1), (x % 256) as u32)
    };
    let cols: Vec<_> = (0..dw).map(|x| map(x, dw, sw)).collect();
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        let (y0, y1, fy) = map(y, dh, sh);
        let (r0, r1) = (&src.bgrx[y0 * sw * 4..][..sw * 4], &src.bgrx[y1 * sw * 4..][..sw * 4]);
        for &(x0, x1, fx) in &cols {
            for c in 0..4 {
                let top = r0[x0 * 4 + c] as u32 * (256 - fx) + r0[x1 * 4 + c] as u32 * fx;
                let bottom = r1[x0 * 4 + c] as u32 * (256 - fx) + r1[x1 * 4 + c] as u32 * fx;
                out.push(((top * (256 - fy) + bottom * fy + 32768) >> 16) as u8);
            }
        }
    }
    Bitmap { alpha: src.alpha, width: dw as i32, height: dh as i32, bgrx: out }
}

/// Premultiplied BGRA pixels laid over `bg`, as the opaque BGRx the window paints.
/// Reuses the buffer: no second copy of the pixels.
pub fn composite(width: i32, height: i32, mut pbgra: Vec<u8>, bg: Color) -> Bitmap {
    let bg = [bg.b, bg.g, bg.r];
    for px in pbgra.chunks_exact_mut(4) {
        let rest = 255 - px[3] as u32;
        if rest != 0 {
            for c in 0..3 {
                px[c] = (px[c] as u32 + (bg[c] as u32 * rest + 127) / 255).min(255) as u8;
            }
        }
        px[3] = 0;
    }
    Bitmap { alpha: false, width, height, bgrx: pbgra }
}

/// How stored pixels must be turned to display upright: the EXIF/TIFF Orientation tag (274).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Orientation(u16);

impl Default for Orientation {
    fn default() -> Self {
        Orientation::UPRIGHT
    }
}

impl Orientation {
    /// Stored the right way up (tag value 1).
    pub const UPRIGHT: Orientation = Orientation(1);

    /// From the tag's value, 1-8. Anything else (missing, corrupt) means "as stored".
    pub fn from_exif(v: u16) -> Self {
        Orientation(if (1..=8).contains(&v) { v } else { 1 })
    }

    /// True for 5-8: the image is shown a quarter turn from how it is stored.
    pub fn swaps_axes(&self) -> bool {
        self.0 >= 5
    }

    /// Size on screen of an image stored at `stored` size (also maps a display size back).
    pub fn displayed(&self, stored: Size) -> Size {
        if self.swaps_axes() {
            Size { width: stored.height, height: stored.width }
        } else {
            stored
        }
    }

    /// `stored` turned the right way up.
    pub fn apply(&self, stored: &Bitmap) -> Bitmap {
        let (w, h) = (stored.width, stored.height);
        let out = self.displayed(Size { width: w, height: h });
        if *self == Self::UPRIGHT {
            return Bitmap { alpha: stored.alpha, width: w, height: h, bgrx: stored.bgrx.clone() };
        }
        let mut bgrx = Vec::with_capacity(stored.bgrx.len());
        for dy in 0..out.height {
            for dx in 0..out.width {
                let (sx, sy) = self.stored_point(dx, dy, w, h);
                let i = ((sy * w + sx) * 4) as usize;
                bgrx.extend_from_slice(&stored.bgrx[i..i + 4]);
            }
        }
        Bitmap { alpha: stored.alpha, width: out.width, height: out.height, bgrx }
    }

    /// The stored pixel that lands on display pixel (`dx`, `dy`) of an image stored `w` x `h`.
    fn stored_point(&self, dx: i32, dy: i32, w: i32, h: i32) -> (i32, i32) {
        match self.0 {
            2 => (w - 1 - dx, dy),
            3 => (w - 1 - dx, h - 1 - dy),
            4 => (dx, h - 1 - dy),
            5 => (dy, dx),
            6 => (dy, h - 1 - dx),
            7 => (w - 1 - dy, h - 1 - dx),
            8 => (w - 1 - dy, dx),
            _ => (dx, dy),
        }
    }

    /// Where stored pixel (`sx`, `sy`) of an image stored `w` x `h` lands upright: the inverse
    /// of [`stored_point`](Self::stored_point).
    fn display_point(&self, sx: i32, sy: i32, w: i32, h: i32) -> (i32, i32) {
        match self.0 {
            2 => (w - 1 - sx, sy),
            3 => (w - 1 - sx, h - 1 - sy),
            4 => (sx, h - 1 - sy),
            5 => (sy, sx),
            6 => (h - 1 - sy, sx),
            7 => (h - 1 - sy, w - 1 - sx),
            8 => (sy, w - 1 - sx),
            _ => (sx, sy),
        }
    }

    /// Writes stored rows `y0..` (`rows`, 4 bytes a pixel, `w` wide) of an image stored `w` x
    /// `h` into `upright`, the whole image turned the right way up. A decoder can then hand
    /// over the stored image a band at a time, so it and its upright copy are never both held
    /// in full.
    pub fn place_rows(&self, rows: &[u8], y0: i32, w: i32, h: i32, upright: &mut [u8]) {
        let out_w = self.displayed(Size { width: w, height: h }).width;
        for (r, row) in rows.chunks_exact((w * 4) as usize).enumerate() {
            let sy = y0 + r as i32;
            for (sx, px) in row.chunks_exact(4).enumerate() {
                let (dx, dy) = self.display_point(sx as i32, sy, w, h);
                let i = ((dy * out_w + dx) * 4) as usize;
                upright[i..i + 4].copy_from_slice(px);
            }
        }
    }

    /// The part of the stored image that, turned upright with [`apply`](Self::apply), becomes
    /// `display` (a rect of the upright image, `full` its whole size). For decoding one tile.
    pub fn stored_rect(&self, display: Rect, full: Size) -> Rect {
        let stored = self.displayed(full);
        let a = self.stored_point(display.x, display.y, stored.width, stored.height);
        let b = self.stored_point(display.right() - 1, display.bottom() - 1, stored.width, stored.height);
        let (x0, x1) = (a.0.min(b.0), a.0.max(b.0));
        let (y0, y1) = (a.1.min(b.1), a.1.max(b.1));
        Rect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grey(w: i32, h: i32, f: impl Fn(i32, i32) -> u8 + Copy) -> Bitmap {
        let bgrx = (0..h).flat_map(|y| (0..w).flat_map(move |x| [f(x, y); 4])).collect::<Vec<_>>();
        Bitmap { alpha: false, width: w, height: h, bgrx }
    }

    #[test]
    fn enlarge_keeps_flat_colour_and_blends_edges() {
        let big = enlarge(grey(4, 3, |_, _| 77), Size { width: 40, height: 30 });
        assert_eq!((big.width, big.height), (40, 30));
        assert!(big.bgrx.iter().all(|&v| v == 77));
        // Black left half, white right half: the far edges keep their colour, the middle blends.
        let big = enlarge(grey(2, 1, |x, _| if x == 0 { 0 } else { 255 }), Size { width: 8, height: 4 });
        let row: Vec<u8> = big.bgrx.chunks(4).take(8).map(|p| p[0]).collect();
        assert_eq!((row[0], row[7]), (0, 255));
        assert!(row.windows(2).all(|w| w[0] <= w[1]), "{row:?}");
    }

    #[test]
    fn a_stand_in_fills_the_box_without_stretching() {
        let s = |width, height| Size { width, height };
        // Same shape as the photo: fills its box exactly.
        assert_eq!(stand_in_size(s(320, 240), s(1600, 1200)), s(1600, 1200));
        // A 4:3 thumbnail of a 16:9 photo: as wide as it can be, keeping 4:3.
        assert_eq!(stand_in_size(s(320, 240), s(1600, 900)), s(1200, 900));
        // An unturned landscape thumbnail of a portrait photo: fitted, not squeezed.
        assert_eq!(stand_in_size(s(320, 240), s(900, 1200)), s(900, 675));
    }

    #[test]
    fn enlarge_leaves_smaller_targets_alone() {
        let b = enlarge(grey(4, 3, |x, y| (x + y) as u8), Size { width: 2, height: 2 });
        assert_eq!((b.width, b.height), (4, 3));
    }

    struct AlphaStub {
        size: Size,
    }

    impl Source for AlphaStub {
        fn size(&self) -> Size {
            self.size
        }
        fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
            let s = fit_within(self.size, max);
            Ok(composite(s.width, s.height, vec![0; (s.width * s.height * 4) as usize], bg))
        }
        fn decode_alpha(&mut self, max: Size, _bg: Color) -> Result<Bitmap, String> {
            let s = fit_within(self.size, max);
            Ok(Bitmap { alpha: true, width: s.width, height: s.height, bgrx: vec![0; (s.width * s.height * 4) as usize] })
        }
    }

    #[test]
    fn checker_decodes_with_alpha_and_stays_strictly_inside_image_rect() {
        use super::super::FixedMeasure;
        let mut doc = ImageDoc::new(Box::new(AlphaStub { size: Size { width: 100, height: 80 } }), surround_bg);
        let vp = Viewport::new(600, 400);
        let f0 = doc.view(&vp, &FixedMeasure);
        assert!(f0.items.iter().all(|i| !matches!(i, Item::Fill { .. })), "no checker when off");

        assert!(doc.toggle_image_checker());
        let f1 = doc.view(&vp, &FixedMeasure);
        let img_rect = f1
            .items
            .iter()
            .find_map(|i| match i {
                Item::Bitmap { rect, bitmap } => {
                    assert!(bitmap.alpha, "checkerboard must preserve alpha");
                    Some(*rect)
                }
                _ => None,
            })
            .expect("bitmap");
        assert_eq!(img_rect, Rect::new(250, 160, 100, 80));
        let fills: Vec<Rect> = f1
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Fill { rect, .. } => Some(*rect),
                _ => None,
            })
            .collect();
        assert!(!fills.is_empty());
        assert!(
            fills.iter().all(|r| r.x >= img_rect.x && r.y >= img_rect.y && r.right() <= img_rect.right() && r.bottom() <= img_rect.bottom()),
            "checkerboard must stay strictly inside image rect {img_rect:?}: {fills:?}"
        );
    }

    #[test]
    fn copy_image_returns_upright_rotated_opaque_bitmap_and_rotated_zoom_stays_sharp() {
        use super::super::FixedMeasure;
        let mut doc = ImageDoc::new(Box::new(AlphaStub { size: Size { width: 3000, height: 1500 } }), surround_bg);
        assert!(doc.rotate_image_cw());
        let bmp = doc.copy_image().expect("copied bitmap");
        assert!(!bmp.alpha, "clipboard copy must be flattened opaque");
        // 3000x1500 rotated 90 deg CW -> 1500x3000, fitted within 2048x2048 -> 1024x2048.
        assert_eq!((bmp.width, bmp.height), (1024, 2048));

        // Zoomed rotated view should decode crisper than window size.
        let vp = Viewport::new(800, 600).zoomed(3.0);
        let _ = doc.view(&vp, &FixedMeasure);
        let cached = doc.cache.as_ref().expect("cached");
        assert!(cached.height > 600, "rotated zoomed image must decode above window height: {}x{}", cached.width, cached.height);
    }

    struct AnimStub {
        size: Size,
        frames: Vec<(u8, u32)>,
    }

    impl Source for AnimStub {
        fn size(&self) -> Size {
            self.size
        }
        fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
            self.anim_frame(0, max, bg, false).map(|(b, _)| b)
        }
        fn anim_frames(&self) -> usize {
            self.frames.len()
        }
        fn anim_frame(&mut self, index: usize, max: Size, _bg: Color, alpha: bool) -> Result<(Bitmap, u32), String> {
            let (tag, delay) = self.frames[index % self.frames.len()];
            let s = fit_within(self.size, max);
            let mut bgrx = Vec::with_capacity((s.width * s.height * 4) as usize);
            for _ in 0..(s.width * s.height) {
                bgrx.extend_from_slice(&[tag, 0, 0, if alpha { 255 } else { 0 }]);
            }
            Ok((Bitmap { alpha, width: s.width, height: s.height, bgrx }, delay))
        }
    }

    #[test]
    fn animated_image_plays_pauses_steps_and_pill_toggles() {
        use super::super::{media::PlayKey, FixedMeasure};
        let src = AnimStub { size: Size { width: 80, height: 60 }, frames: vec![(10, 80), (20, 120), (30, 100)] };
        let mut doc = ImageDoc::new(Box::new(src), surround_bg);
        let vp = Viewport::new(600, 400);

        let f0 = doc.view(&vp, &FixedMeasure);
        assert!(f0.texts().contains(&"GIF 1/3 · 暂停"), "{:?}", f0.texts());
        assert!(doc.repaint_after().is_some());

        // Pill is clickable and hoverable; clicking it pauses playback.
        let pill = doc.anim_pill_rect(&vp, &FixedMeasure);
        let (cx, cy) = (pill.x + pill.w / 2, pill.y + pill.h / 2);
        assert!(doc.clickable_at(&vp, &FixedMeasure, cx, cy));
        assert!(doc.hover(&vp, &FixedMeasure, cx, cy));
        assert!(!doc.hover(&vp, &FixedMeasure, cx, cy));
        assert!(doc.click(&vp, &FixedMeasure, cx, cy).is_some());
        assert_eq!(doc.repaint_after(), None);

        let f1 = doc.view(&vp, &FixedMeasure);
        assert!(f1.texts().contains(&"已暂停 · 1/3"), "{:?}", f1.texts());

        // While paused, Forward/Back step frames and copy_image captures the active frame.
        assert!(doc.media_key(PlayKey::Forward));
        let f2 = doc.view(&vp, &FixedMeasure);
        assert!(f2.texts().contains(&"已暂停 · 2/3"), "{:?}", f2.texts());
        let bmp = doc.copy_image().expect("active frame copy");
        assert_eq!(bmp.bgrx[0], 20);

        assert!(doc.media_key(PlayKey::Back));
        let f3 = doc.view(&vp, &FixedMeasure);
        assert!(f3.texts().contains(&"已暂停 · 1/3"), "{:?}", f3.texts());

        // Toggle resumes playback and repaint timer.
        assert!(doc.media_key(PlayKey::Toggle));
        assert!(doc.repaint_after().is_some());

        // Pill stays constant UI size and clickable even at 400% zoom.
        let pill_1x = doc.anim_pill_rect(&vp, &FixedMeasure);
        let vp_4x = vp.zoomed(4.0);
        let pill_4x = doc.anim_pill_rect(&vp_4x, &FixedMeasure);
        assert_eq!(pill_1x, pill_4x, "animation pill must not scale with document zoom");
        assert!(doc.clickable_at(&vp_4x, &FixedMeasure, pill_4x.x + 4, pill_4x.y + 4));
    }

    struct CountingAnimStub {
        size: Size,
        frames: usize,
        decodes: std::rc::Rc<std::cell::Cell<usize>>,
        rewinds: std::rc::Rc<std::cell::Cell<usize>>,
        cursor: Option<usize>,
        exif: Vec<(&'static str, String)>,
    }

    impl Source for CountingAnimStub {
        fn size(&self) -> Size {
            self.size
        }
        fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
            self.anim_frame(0, max, bg, false).map(|(b, _)| b)
        }
        fn anim_frames(&self) -> usize {
            self.frames
        }
        fn anim_frame(&mut self, index: usize, max: Size, _bg: Color, alpha: bool) -> Result<(Bitmap, u32), String> {
            let idx = index % self.frames;
            if self.cursor.is_some_and(|c| c > idx) {
                self.rewinds.set(self.rewinds.get() + 1);
            }
            self.cursor = Some(idx);
            self.decodes.set(self.decodes.get() + 1);
            let s = fit_within(self.size, max);
            Ok((Bitmap { alpha, width: s.width, height: s.height, bgrx: vec![idx as u8; (s.width * s.height * 4) as usize] }, 60))
        }
        fn exif_fields(&mut self) -> Vec<(&'static str, String)> {
            self.exif.clone()
        }
    }

    #[test]
    fn oversized_anim_frame_stays_cached_in_anim_current_and_backward_step_avoids_quadratic_rewinds() {
        use super::super::{media::PlayKey, FixedMeasure};
        // Oversized frame: 2049x2049x4 > 16 MiB ANIM_CACHE_BUDGET when decoded at 2048x2048?
        // Use 2048x2048? 2048*2048*4 = 16 MiB exact; use 2500x2000 window so target > 16 MiB.
        let decodes = std::rc::Rc::new(std::cell::Cell::new(0));
        let rewinds = std::rc::Rc::new(std::cell::Cell::new(0));
        let src = CountingAnimStub {
            size: Size { width: 2500, height: 2000 },
            frames: 3,
            decodes: decodes.clone(),
            rewinds: rewinds.clone(),
            cursor: None,
            exif: vec![("相机厂商", "Sony".into())],
        };
        let mut doc = ImageDoc::new(Box::new(src), surround_bg);
        let big_vp = Viewport::new(2500, 2000);
        let _ = doc.view(&big_vp, &FixedMeasure);
        assert_eq!(decodes.get(), 1);
        assert!(doc.media_key(PlayKey::Toggle)); // pause
        // Repeated repaints/hovers while paused must reuse `anim_current` without re-decoding.
        for _ in 0..5 {
            let _ = doc.view(&big_vp, &FixedMeasure);
        }
        assert_eq!(decodes.get(), 1, "oversized active frame must never re-decode while paused");

        // F1: meta_badge, actual_size_zoom, exif_info.
        assert_eq!(doc.meta_badge().as_deref(), Some("2500×2000 · 3 帧"));
        let fit_vp = Viewport { mode: ViewMode::Fit, ..Viewport::new(1000, 1000) };
        let z = doc.actual_size_zoom(&fit_vp).unwrap();
        assert!((z - 2.5).abs() < 0.02, "expected ~2.5x zoom for 1:1, got {z}");
        let info = doc.exif_info();
        assert_eq!(info[0], ("像素尺寸", "2500×2000".to_string()));
        assert_eq!(info[1], ("动图帧数", "3 帧 (GIF)".to_string()));
        assert_eq!(info[2], ("相机厂商", "Sony".to_string()));

        // Backward stepping across 20 uncached frames should rewind at most once per batch, not O(N^2).
        let dec2 = std::rc::Rc::new(std::cell::Cell::new(0));
        let rew2 = std::rc::Rc::new(std::cell::Cell::new(0));
        let src2 = CountingAnimStub {
            size: Size { width: 200, height: 200 },
            frames: 40,
            decodes: dec2.clone(),
            rewinds: rew2.clone(),
            cursor: None,
            exif: Vec::new(),
        };
        let mut doc2 = ImageDoc::new(Box::new(src2), surround_bg);
        let vp = Viewport::new(400, 400);
        let _ = doc2.view(&vp, &FixedMeasure);
        assert!(doc2.media_key(PlayKey::Toggle)); // pause at frame 0
        // Step backward wraps to frame 39, then step backward 10 more times.
        for _ in 0..11 {
            assert!(doc2.media_key(PlayKey::Back));
            let _ = doc2.view(&vp, &FixedMeasure);
        }
        assert_eq!(rew2.get(), 0, "tail wrap + backward steps should prefill in one pass with zero rewinds");
    }

    #[test]
    fn multipage_tiff_uses_soft_dark_paper_matching_pdf() {
        use super::super::FixedMeasure;
        struct WhitePage;
        impl Source for WhitePage {
            fn size(&self) -> Size {
                Size { width: 200, height: 200 }
            }
            fn pages(&self) -> usize {
                2
            }
            fn decode(&mut self, _max: Size, _bg: Color) -> Result<Bitmap, String> {
                unreachable!()
            }
            fn render_page(&mut self, _index: usize, _full: Size, src: Rect, _bg: Color) -> Result<Bitmap, String> {
                let mut bgrx = Vec::with_capacity((src.w * src.h * 4) as usize);
                for _ in 0..(src.w * src.h) {
                    bgrx.extend_from_slice(&[255, 255, 255, 0]);
                }
                Ok(Bitmap { alpha: false, width: src.w, height: src.h, bgrx })
            }
        }
        theme::set_scheme(theme::Scheme::DarkGraphite);
        let mut doc = pages_document(Box::new(WhitePage));
        let f = doc.view(&Viewport::new(400, 400), &FixedMeasure);
        let paper = theme::ui_colors().paper_bg;
        assert_eq!(paper, Color::hex(0xEDEDED));
        let bmp = f.items.iter().find_map(|i| match i {
            Item::Bitmap { bitmap, .. } => Some(bitmap),
            _ => None,
        }).expect("tiff tile");
        assert_eq!(&bmp.bgrx[0..3], &[paper.b, paper.g, paper.r], "dark TIFF tile must soften white to dark paper");
        theme::set_scheme(theme::Scheme::LightClassic);
    }
}
