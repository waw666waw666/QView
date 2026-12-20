//! Paints a document [`Frame`] with GDI, and measures text for the document layer.

use std::{cell::{Cell, RefCell}, collections::HashMap, time::Instant};

use qlite::documents::{Align, Color, Family, Frame, Item, Measure, Rect, TextStyle};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{COLORREF, RECT, SIZE},
        Graphics::Gdi::*,
    },
};

/// Maximum cached GDI fonts before LRU eviction prevents handle leaks across zoom/font previews.
const MAX_FONT_CACHE: usize = 128;
/// Maximum cached solid GDI brushes kept across paints.
const MAX_BRUSH_CACHE: usize = 64;
/// Minimum pixel area below which `AlphaScratch` stays allocated to avoid tiny-icon churn.
const ALPHA_SCRATCH_SMALL_AREA: u64 = 256 * 256;
/// Stack UTF-16 buffer capacity for short text draws (`text.len() <= 64` always produces <= 64 code units).
const UTF16_STACK_CAP: usize = 128;
const UTF16_STACK_MAX_BYTES: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FontKey {
    size: i32,
    family: Family,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    angle: i16,
}

/// Reusable 32-bit top-down premultiplied-alpha DIB scratch surface for `paint_see_through`
/// and `paint_marks`, avoiding per-draw `CreateCompatibleDC`/`CreateDIBSection` churn.
struct AlphaScratch {
    mdc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl AlphaScratch {
    fn new() -> Self {
        AlphaScratch {
            mdc: HDC::default(),
            bmp: HBITMAP::default(),
            old: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
        }
    }

    fn release_bitmap(&mut self) {
        unsafe {
            if !self.mdc.is_invalid() && !self.old.is_invalid() {
                SelectObject(self.mdc, self.old);
                self.old = HGDIOBJ::default();
            }
            if !self.bmp.is_invalid() {
                let _ = DeleteObject(self.bmp);
                self.bmp = HBITMAP::default();
            }
        }
        self.bits = std::ptr::null_mut();
        self.width = 0;
        self.height = 0;
    }

    fn release(&mut self) {
        self.release_bitmap();
        unsafe {
            if !self.mdc.is_invalid() {
                let _ = DeleteDC(self.mdc);
                self.mdc = HDC::default();
            }
        }
    }

    unsafe fn ensure(&mut self, hdc: HDC, w: i32, h: i32, allow_shrink: bool) -> bool {
        if w <= 0 || h <= 0 {
            return false;
        }
        let Some(need_area) = (w as u64).checked_mul(h as u64) else { return false };
        if need_area.checked_mul(4).is_none() {
            return false;
        }
        if !self.mdc.is_invalid()
            && !self.bmp.is_invalid()
            && !self.bits.is_null()
            && self.width >= w
            && self.height >= h
        {
            let cur_area = self.width as u64 * self.height as u64;
            let oversized = allow_shrink && cur_area > need_area.saturating_mul(4).max(ALPHA_SCRATCH_SMALL_AREA);
            if !oversized {
                return true;
            }
        }
        self.release_bitmap();
        if self.mdc.is_invalid() {
            self.mdc = CreateCompatibleDC(hdc);
            if self.mdc.is_invalid() {
                return false;
            }
        }
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(hdc, &bitmap_info(w, h), DIB_RGB_COLORS, &mut bits, None, 0) else {
            return false;
        };
        if bmp.is_invalid() || bits.is_null() {
            if !bmp.is_invalid() {
                let _ = DeleteObject(bmp);
            }
            return false;
        }
        self.old = SelectObject(self.mdc, bmp);
        self.bmp = bmp;
        self.bits = bits as *mut u8;
        self.width = w;
        self.height = h;
        true
    }
}

impl Drop for AlphaScratch {
    fn drop(&mut self) {
        self.release();
    }
}

/// Fonts, solid brushes and alpha scratch DIB cached on demand for the life of the Viewer,
/// plus a memory DC for measuring.
pub struct Gdi {
    fonts: RefCell<HashMap<FontKey, (HFONT, u64)>>,
    font_clock: Cell<u64>,
    brushes: RefCell<HashMap<Color, HBRUSH>>,
    alpha_scratch: RefCell<AlphaScratch>,
    mdc: HDC,
    /// Fonts created so far (debug mode reports how many each paint added).
    pub fonts_created: Cell<u32>,
}

/// Where one paint's time went, for debug mode.
#[derive(Clone, Copy, Debug, Default)]
pub struct PaintStats {
    pub fill_ms: f64,
    pub text_ms: f64,
    pub bitmap_ms: f64,
    pub texts: u32,
    pub fonts_created: u32,
}

impl Gdi {
    pub fn new() -> Self {
        Gdi {
            fonts: RefCell::new(HashMap::new()),
            font_clock: Cell::new(0),
            brushes: RefCell::new(HashMap::new()),
            alpha_scratch: RefCell::new(AlphaScratch::new()),
            mdc: unsafe { CreateCompatibleDC(None) },
            fonts_created: Cell::new(0),
        }
    }

    fn font(&self, s: &TextStyle) -> HFONT {
        let key = FontKey {
            size: s.size,
            family: s.family,
            bold: s.bold,
            italic: s.italic,
            underline: s.underline,
            strike: s.strike,
            angle: s.angle,
        };
        let tick = self.font_clock.get().wrapping_add(1);
        self.font_clock.set(tick);
        let mut cache = self.fonts.borrow_mut();
        if let Some((font, used)) = cache.get_mut(&key) {
            *used = tick;
            return *font;
        }
        // Evict the least-recently-used font when hitting the handle cap so the currently
        // selected DC font (which has the newest tick) is never deleted while selected.
        if cache.len() >= MAX_FONT_CACHE {
            if let Some(evict_key) = cache.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| *k) {
                if let Some((old_font, _)) = cache.remove(&evict_key) {
                    unsafe {
                        let _ = DeleteObject(old_font);
                    }
                }
            }
        }
        let font = unsafe {
            self.fonts_created.set(self.fonts_created.get() + 1);
            let loaded: Vec<u16>;
            let face = match s.family {
                Family::Sans => w!("Microsoft YaHei UI"),
                Family::Serif => w!("Cambria"),
                Family::Mono => w!("Consolas"),
                // A font file's own face, loaded for this process while its preview is open.
                Family::Loaded(id) => match qlite::documents::font::face_name(id) {
                    Some(name) => {
                        loaded = name.encode_utf16().chain([0]).collect();
                        PCWSTR(loaded.as_ptr())
                    }
                    None => w!("Microsoft YaHei UI"),
                },
            };
            CreateFontW(
                -s.size.max(1),
                0,
                s.angle as i32 * 10,
                s.angle as i32 * 10,
                if s.bold { FW_BOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
                s.italic as u32,
                s.underline as u32,
                s.strike as u32,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                0,
                face,
            )
        };
        cache.insert(key, (font, tick));
        font
    }

    /// Returns a cached solid GDI brush for `c` (capped at [`MAX_BRUSH_CACHE`]). Safe to clear
    /// on overflow because `FillRect` never leaves a brush selected in any DC after returning.
    fn brush(&self, c: Color) -> HBRUSH {
        let mut cache = self.brushes.borrow_mut();
        if let Some(&b) = cache.get(&c) {
            return b;
        }
        if cache.len() >= MAX_BRUSH_CACHE {
            unsafe {
                for b in cache.values() {
                    let _ = DeleteObject(*b);
                }
            }
            cache.clear();
        }
        let b = unsafe { CreateSolidBrush(colorref(c)) };
        if !b.is_invalid() {
            cache.insert(c, b);
        }
        b
    }

    fn extent(&self, hdc: HDC, text: &[u16], s: &TextStyle) -> SIZE {
        let mut sz = SIZE::default();
        unsafe {
            let old = SelectObject(hdc, self.font(s));
            let _ = GetTextExtentPoint32W(hdc, text, &mut sz);
            SelectObject(hdc, old);
        }
        sz
    }
}

impl Drop for Gdi {
    fn drop(&mut self) {
        unsafe {
            for (f, _) in self.fonts.borrow().values() {
                let _ = DeleteObject(*f);
            }
            for b in self.brushes.borrow().values() {
                let _ = DeleteObject(*b);
            }
            self.alpha_scratch.borrow_mut().release();
            let _ = DeleteDC(self.mdc);
        }
    }
}

impl Measure for Gdi {
    fn text_width(&self, text: &str, style: &TextStyle) -> i32 {
        if text.len() <= UTF16_STACK_MAX_BYTES {
            let mut buf = [0u16; UTF16_STACK_CAP];
            let mut n = 0;
            for u in text.encode_utf16() {
                buf[n] = u;
                n += 1;
            }
            self.extent(self.mdc, &buf[..n], style).cx
        } else {
            let t: Vec<u16> = text.encode_utf16().collect();
            self.extent(self.mdc, &t, style).cx
        }
    }
    fn line_height(&self, style: &TextStyle) -> i32 {
        let mut tm = TEXTMETRICW::default();
        unsafe {
            let old = SelectObject(self.mdc, self.font(style));
            let _ = GetTextMetricsW(self.mdc, &mut tm);
            SelectObject(self.mdc, old);
        }
        tm.tmHeight + tm.tmExternalLeading
    }
}

fn colorref(c: Color) -> COLORREF {
    COLORREF(c.r as u32 | (c.g as u32) << 8 | (c.b as u32) << 16)
}

fn rect(r: Rect) -> RECT {
    RECT { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() }
}

/// Paints `frame` onto `hdc` through an off-screen bitmap the size of `client`, copied to the
/// window in one step, so the screen never shows a half-drawn frame (the background filled
/// but page tiles or the selection not drawn yet) while a drag repaints quickly. The bitmap
/// lives only for this paint. If it can't be made, paints straight onto `hdc`.
pub unsafe fn paint_buffered(hdc: HDC, gdi: &Gdi, frame: &Frame, client: RECT) -> PaintStats {
    let (w, h) = (client.right - client.left, client.bottom - client.top);
    if w <= 0 || h <= 0 {
        return paint_frame(hdc, gdi, frame, client);
    }
    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    if mem.is_invalid() || bmp.is_invalid() {
        if !bmp.is_invalid() {
            let _ = DeleteObject(bmp);
        }
        if !mem.is_invalid() {
            let _ = DeleteDC(mem);
        }
        return paint_frame(hdc, gdi, frame, client);
    }
    let old = SelectObject(mem, bmp);
    let st = paint_frame(mem, gdi, frame, client);
    let _ = BitBlt(hdc, client.left, client.top, w, h, mem, client.left, client.top, SRCCOPY);
    SelectObject(mem, old);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mem);
    st
}

/// Cropped 32-bit top-down BGRA pixel snapshot of a client sub-rectangle (e.g. `doc_rect`),
/// allocated only while a 60fps transition is running and dropped immediately on completion.
pub struct RectSnapshot {
    pub width: i32,
    pub height: i32,
    pub bgrx: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionKind {
    /// 钻入文件夹/压缩包内部：旧画面轻微向左淡出，新画面从右侧平滑滑入淡入
    Forward,
    /// 返回上级列表：旧画面向右滑出淡出，上级列表从左侧平滑滑回
    Back,
    /// 切换相邻文件：轻柔快速交叉淡入 + 轻微上浮/右滑
    Swap,
}

pub struct TransitionBlend<'a> {
    pub old: &'a RectSnapshot,
    pub kind: TransitionKind,
    /// 已缓动进度 `0.0..=1.0`
    pub eased: f32,
    /// 窗口 DPI 缩放系数
    pub scale: f32,
}

/// Reusable 32-bit top-down BGRA off-screen DIB surface used for flicker-free compositing
/// and 60fps document transitions. Call [`Canvas::release`] when hiding/lingering so idle
/// viewers retain zero backbuffer RAM.
pub struct Canvas {
    mdc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
    /// Reusable scratch buffer for 60fps transition blending (zero per-frame heap allocations;
    /// shrunk to 0 immediately when transitions end or [`Canvas::release`] runs).
    blend_scratch: Vec<u8>,
}

impl Canvas {
    pub fn new() -> Self {
        Canvas {
            mdc: HDC::default(),
            bmp: HBITMAP::default(),
            old: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
            blend_scratch: Vec::new(),
        }
    }

    /// Frees any temporary transition scratch memory immediately when idle.
    pub fn clear_scratch(&mut self) {
        if !self.blend_scratch.is_empty() || self.blend_scratch.capacity() > 0 {
            self.blend_scratch.clear();
            self.blend_scratch.shrink_to_fit();
        }
    }

    /// Releases the off-screen DIB, memory DC and scratch buffer immediately (zero retained RAM when idle).
    pub fn release(&mut self) {
        unsafe {
            if !self.mdc.is_invalid() {
                if !self.old.is_invalid() {
                    SelectObject(self.mdc, self.old);
                    self.old = HGDIOBJ::default();
                }
                if !self.bmp.is_invalid() {
                    let _ = DeleteObject(self.bmp);
                    self.bmp = HBITMAP::default();
                }
                let _ = DeleteDC(self.mdc);
                self.mdc = HDC::default();
            } else if !self.bmp.is_invalid() {
                let _ = DeleteObject(self.bmp);
                self.bmp = HBITMAP::default();
            }
        }
        self.bits = std::ptr::null_mut();
        self.width = 0;
        self.height = 0;
        self.clear_scratch();
    }

    unsafe fn ensure(&mut self, hdc: HDC, w: i32, h: i32) -> bool {
        if w <= 0 || h <= 0 {
            return false;
        }
        if (w as u64).checked_mul(h as u64).and_then(|px| px.checked_mul(4)).is_none() {
            return false;
        }
        if !self.mdc.is_invalid()
            && !self.bmp.is_invalid()
            && !self.bits.is_null()
            && self.width == w
            && self.height == h
        {
            return true;
        }
        self.release();
        let mdc = CreateCompatibleDC(hdc);
        if mdc.is_invalid() {
            return false;
        }
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(hdc, &bitmap_info(w, h), DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mdc);
            return false;
        };
        if bmp.is_invalid() || bits.is_null() {
            if !bmp.is_invalid() {
                let _ = DeleteObject(bmp);
            }
            let _ = DeleteDC(mdc);
            return false;
        }
        let old = SelectObject(mdc, bmp);
        self.mdc = mdc;
        self.bmp = bmp;
        self.old = old;
        self.bits = bits as *mut u8;
        self.width = w;
        self.height = h;
        true
    }

    /// Safely clips `r` to the current DIB bounds and copies its 32-bit top-down BGRA pixels.
    pub fn snapshot_rect(&self, r: Rect) -> Option<RectSnapshot> {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 {
            return None;
        }
        let x0 = r.x.clamp(0, self.width);
        let y0 = r.y.clamp(0, self.height);
        let x1 = r.x.saturating_add(r.w).clamp(0, self.width);
        let y1 = r.y.saturating_add(r.h).clamp(0, self.height);
        let w = x1 - x0;
        let h = y1 - y0;
        if w <= 0 || h <= 0 {
            return None;
        }
        let row_bytes = (w as usize).checked_mul(4)?;
        let total = row_bytes.checked_mul(h as usize)?;
        let stride = (self.width as usize).checked_mul(4)?;
        let mut bgrx = vec![0u8; total];
        unsafe {
            let _ = GdiFlush();
            for row in 0..h as usize {
                let src_off = (y0 as usize + row) * stride + x0 as usize * 4;
                let dst_off = row * row_bytes;
                std::ptr::copy_nonoverlapping(self.bits.add(src_off), bgrx.as_mut_ptr().add(dst_off), row_bytes);
            }
        }
        Some(RectSnapshot { width: w, height: h, bgrx })
    }

    /// Blends `tr.old` with the freshly painted document region inside `doc_rect` using
    /// fixed-point 8-bit alpha interpolation and smooth horizontal slide offsets.
    /// Runs strictly inside `doc_rect` before chrome is painted so topbar/TOC stay rock-solid.
    pub fn blend_transition(&mut self, doc_rect: Rect, bg: Color, tr: TransitionBlend<'_>) {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 {
            return;
        }
        if doc_rect.w <= 0 || doc_rect.h <= 0 {
            return;
        }
        if tr.old.width != doc_rect.w || tr.old.height != doc_rect.h {
            return;
        }
        if doc_rect.x < 0
            || doc_rect.y < 0
            || doc_rect.x.saturating_add(doc_rect.w) > self.width
            || doc_rect.y.saturating_add(doc_rect.h) > self.height
        {
            return;
        }
        let w = doc_rect.w as usize;
        let h = doc_rect.h as usize;
        let Some(row_bytes) = w.checked_mul(4) else { return };
        let Some(total) = row_bytes.checked_mul(h) else { return };
        if tr.old.bgrx.len() < total {
            return;
        }
        let stride = self.width as usize * 4;
        if self.blend_scratch.len() < total {
            self.blend_scratch.resize(total, 0);
        }
        let bits = self.bits;
        unsafe {
            let _ = GdiFlush();
            for row in 0..h {
                let src_off = (doc_rect.y as usize + row) * stride + doc_rect.x as usize * 4;
                let dst_off = row * row_bytes;
                std::ptr::copy_nonoverlapping(bits.add(src_off), self.blend_scratch.as_mut_ptr().add(dst_off), row_bytes);
            }
        }

        let eased = tr.eased.clamp(0.0, 1.0);
        let scale = tr.scale.max(0.5);
        let (old_dx, new_dx) = match tr.kind {
            TransitionKind::Forward => (
                -(20.0 * scale * eased).round() as i32,
                (28.0 * scale * (1.0 - eased)).round() as i32,
            ),
            TransitionKind::Back => (
                (24.0 * scale * eased).round() as i32,
                -(20.0 * scale * (1.0 - eased)).round() as i32,
            ),
            TransitionKind::Swap => (
                -(8.0 * scale * eased).round() as i32,
                (10.0 * scale * (1.0 - eased)).round() as i32,
            ),
        };

        let alpha = (eased * 256.0).round() as u32;
        let inv = 256 - alpha;
        let (bg_b, bg_g, bg_r) = (bg.b as u32, bg.g as u32, bg.r as u32);
        let dw = doc_rect.w;
        let old_all = &tr.old.bgrx[..total];
        let new_all = &self.blend_scratch[..total];

        unsafe {
            for row in 0..h {
                let row_off = row * row_bytes;
                let old_row = &old_all[row_off..row_off + row_bytes];
                let new_row = &new_all[row_off..row_off + row_bytes];
                let dst_ptr = bits.add((doc_rect.y as usize + row) * stride + doc_rect.x as usize * 4);
                let dst_row = std::slice::from_raw_parts_mut(dst_ptr, row_bytes);

                for x in 0..dw {
                    let sx_old = x - old_dx;
                    let (ob, og, or) = if (sx_old as u32) < (dw as u32) {
                        let i = sx_old as usize * 4;
                        (old_row[i] as u32, old_row[i + 1] as u32, old_row[i + 2] as u32)
                    } else {
                        (bg_b, bg_g, bg_r)
                    };
                    let sx_new = x - new_dx;
                    let (nb, ng, nr) = if (sx_new as u32) < (dw as u32) {
                        let i = sx_new as usize * 4;
                        (new_row[i] as u32, new_row[i + 1] as u32, new_row[i + 2] as u32)
                    } else {
                        (bg_b, bg_g, bg_r)
                    };
                    let di = x as usize * 4;
                    dst_row[di] = ((ob * inv + nb * alpha) >> 8) as u8;
                    dst_row[di + 1] = ((og * inv + ng * alpha) >> 8) as u8;
                    dst_row[di + 2] = ((or * inv + nr * alpha) >> 8) as u8;
                    dst_row[di + 3] = 0xFF;
                }
            }
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        self.release();
    }
}

/// Paints `doc_frame` clipped into `doc_rect` (with optional 60fps transition blend inside
/// `doc_rect`) and `chrome_frame` across full `client` into a reusable 32-bit top-down DIB
/// canvas, blitting the final composite to `hdc` in one tear-free step.
pub unsafe fn paint_composite(
    hdc: HDC,
    canvas: &mut Canvas,
    gdi: &Gdi,
    bg: Color,
    doc_frame: &Frame,
    doc_rect: Rect,
    chrome_frame: &Frame,
    client: RECT,
    transition: Option<TransitionBlend<'_>>,
) -> PaintStats {
    let (w, h) = (client.right - client.left, client.bottom - client.top);
    if w <= 0 || h <= 0 {
        return PaintStats::default();
    }
    if !canvas.ensure(hdc, w, h) {
        return paint_composite_into(hdc, gdi, bg, doc_frame, doc_rect, chrome_frame, client);
    }
    let local_client = RECT { left: 0, top: 0, right: w, bottom: h };
    let local_doc = Rect::new(doc_rect.x - client.left, doc_rect.y - client.top, doc_rect.w, doc_rect.h);
    let target = canvas.mdc;

    FillRect(target, &local_client, gdi.brush(bg));

    let mut total = PaintStats::default();
    if local_doc.w > 0 && local_doc.h > 0 {
        let saved = SaveDC(target);
        let clip = rect(local_doc);
        IntersectClipRect(target, clip.left, clip.top, clip.right, clip.bottom);
        // Offset coordinates explicitly instead of SetViewportOrgEx so both GDI and GDI+
        // shapes share the exact same clip and origin on memory DCs.
        let st_doc = paint_items(target, gdi, doc_frame, clip, (local_doc.x, local_doc.y), true);
        let _ = RestoreDC(target, saved);
        total.fill_ms += st_doc.fill_ms;
        total.text_ms += st_doc.text_ms;
        total.bitmap_ms += st_doc.bitmap_ms;
        total.texts += st_doc.texts;
        total.fonts_created += st_doc.fonts_created;

        if let Some(tr) = transition {
            canvas.blend_transition(local_doc, doc_frame.background, tr);
        } else {
            canvas.clear_scratch();
        }
    } else if transition.is_none() {
        canvas.clear_scratch();
    }

    let st_chrome = paint_items(target, gdi, chrome_frame, local_client, (-client.left, -client.top), false);
    total.fill_ms += st_chrome.fill_ms;
    total.text_ms += st_chrome.text_ms;
    total.bitmap_ms += st_chrome.bitmap_ms;
    total.texts += st_chrome.texts;
    total.fonts_created += st_chrome.fonts_created;

    let _ = BitBlt(hdc, client.left, client.top, w, h, target, 0, 0, SRCCOPY);
    total
}

/// Paints `frame` onto `hdc` through a persistent off-screen [`Canvas`], avoiding per-frame
/// full-window bitmap allocation/destruction during 60fps UI animations (e.g. Settings FLIP drag).
pub unsafe fn paint_on_canvas(hdc: HDC, canvas: &mut Canvas, gdi: &Gdi, frame: &Frame, client: RECT) -> PaintStats {
    let (w, h) = (client.right - client.left, client.bottom - client.top);
    if w <= 0 || h <= 0 {
        return paint_frame(hdc, gdi, frame, client);
    }
    if !canvas.ensure(hdc, w, h) {
        return paint_frame(hdc, gdi, frame, client);
    }
    let local_client = RECT { left: 0, top: 0, right: w, bottom: h };
    let st = paint_items(canvas.mdc, gdi, frame, local_client, (-client.left, -client.top), true);
    let _ = BitBlt(hdc, client.left, client.top, w, h, canvas.mdc, 0, 0, SRCCOPY);
    st
}

unsafe fn paint_composite_into(
    target: HDC,
    gdi: &Gdi,
    bg: Color,
    doc_frame: &Frame,
    doc_rect: Rect,
    chrome_frame: &Frame,
    client: RECT,
) -> PaintStats {
    FillRect(target, &client, gdi.brush(bg));

    let mut total = PaintStats::default();
    if doc_rect.w > 0 && doc_rect.h > 0 {
        let saved = SaveDC(target);
        let clip = rect(doc_rect);
        IntersectClipRect(target, clip.left, clip.top, clip.right, clip.bottom);
        // Offset coordinates explicitly instead of SetViewportOrgEx so both GDI and GDI+
        // shapes share the exact same clip and origin on memory DCs.
        let st_doc = paint_items(target, gdi, doc_frame, clip, (doc_rect.x, doc_rect.y), true);
        let _ = RestoreDC(target, saved);
        total.fill_ms += st_doc.fill_ms;
        total.text_ms += st_doc.text_ms;
        total.bitmap_ms += st_doc.bitmap_ms;
        total.texts += st_doc.texts;
        total.fonts_created += st_doc.fonts_created;
    }

    let st_chrome = paint_items(target, gdi, chrome_frame, client, (0, 0), false);
    total.fill_ms += st_chrome.fill_ms;
    total.text_ms += st_chrome.text_ms;
    total.bitmap_ms += st_chrome.bitmap_ms;
    total.texts += st_chrome.texts;
    total.fonts_created += st_chrome.fonts_created;
    total
}

/// Paints `frame` onto `hdc`, whose client area is `client`.
pub unsafe fn paint_frame(hdc: HDC, gdi: &Gdi, frame: &Frame, client: RECT) -> PaintStats {
    paint_items(hdc, gdi, frame, client, (0, 0), true)
}

unsafe fn paint_items(
    hdc: HDC,
    gdi: &Gdi,
    frame: &Frame,
    clip_rect: RECT,
    offset: (i32, i32),
    fill_bg: bool,
) -> PaintStats {
    let timing = super::debug::on();
    let fonts_before = gdi.fonts_created.get();
    let mut st = PaintStats::default();
    let (ox, oy) = offset;
    let shift = |r: Rect| Rect::new(r.x + ox, r.y + oy, r.w, r.h);
    if fill_bg {
        FillRect(hdc, &clip_rect, gdi.brush(frame.background));
    }
    SetBkMode(hdc, TRANSPARENT);
    let old_font = SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT));
    let mut active_font: Option<HFONT> = None;
    let mut utf16_stack = [0u16; UTF16_STACK_CAP];
    let mut utf16_heap: Vec<u16> = Vec::new();
    // Shapes are drawn with GDI+, which holds the DC until released before GDI draws again.
    let mut canvas = super::gdiplus::Canvas::new(hdc);
    for item in &frame.items {
        let t = timing.then(Instant::now);
        if !matches!(item, Item::Shape { .. }) {
            canvas.release();
        }
        match item {
            Item::Shape { rect: r, shape } => {
                canvas.shape(shift(*r), shape);
                // GDI+ temporarily owns the DC during shapes; force font re-select on next text item.
                active_font = None;
                // Counted with fills: both are flat drawing, and the debug log keeps its fields.
                if let Some(t) = t {
                    st.fill_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
            }
            Item::Fill { rect: r, color } => {
                FillRect(hdc, &rect(shift(*r)), gdi.brush(*color));
                if let Some(t) = t {
                    st.fill_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
            }
            Item::Text { style, .. } if style.hidden => {}
            Item::Text { rect: r, text, style } => {
                let r = shift(*r);
                st.texts += 1;
                let units: &[u16] = if text.len() <= UTF16_STACK_MAX_BYTES {
                    let mut n = 0;
                    for u in text.encode_utf16() {
                        utf16_stack[n] = u;
                        n += 1;
                    }
                    &utf16_stack[..n]
                } else {
                    utf16_heap.clear();
                    utf16_heap.extend(text.encode_utf16());
                    &utf16_heap
                };
                let font = gdi.font(style);
                if active_font != Some(font) {
                    SelectObject(hdc, font);
                    active_font = Some(font);
                }
                SetTextColor(hdc, colorref(style.color));
                let (x, y) = if style.angle > 0 {
                    // Rising from the bottom-left corner.
                    let up = (style.size as f32 * (style.angle as f32).to_radians().cos()) as i32;
                    (r.x, r.bottom() - up - 2)
                } else if style.angle < 0 {
                    (r.x + style.size / 2, r.y)
                } else {
                    let x = match style.align {
                        Align::Left => r.x,
                        Align::Center => {
                            let mut sz = SIZE::default();
                            let _ = GetTextExtentPoint32W(hdc, units, &mut sz);
                            r.x + (r.w - sz.cx) / 2
                        }
                        Align::Right => {
                            let mut sz = SIZE::default();
                            let _ = GetTextExtentPoint32W(hdc, units, &mut sz);
                            r.right() - sz.cx
                        }
                    };
                    (x, r.y)
                };
                let clip = rect(r);
                let _ = ExtTextOutW(hdc, x, y, ETO_CLIPPED, Some(&clip), PCWSTR(units.as_ptr()), units.len() as u32, None);
                if let Some(t) = t {
                    st.text_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
            }
            Item::Bitmap { rect: r, bitmap } if bitmap.alpha => {
                paint_see_through(hdc, gdi, shift(*r), bitmap);
                if let Some(t) = t {
                    st.bitmap_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
            }
            Item::Bitmap { bitmap, .. } if !whole(bitmap) => {}
            Item::Bitmap { rect: r, bitmap } => {
                let r = shift(*r);
                let bmi = bitmap_info(bitmap.width, bitmap.height);
                if r.w == bitmap.width && r.h == bitmap.height {
                    SetDIBitsToDevice(
                        hdc,
                        r.x,
                        r.y,
                        r.w as u32,
                        r.h as u32,
                        0,
                        0,
                        0,
                        r.h as u32,
                        bitmap.bgrx.as_ptr().cast(),
                        &bmi,
                        DIB_RGB_COLORS,
                    );
                } else {
                    SetStretchBltMode(hdc, HALFTONE);
                    StretchDIBits(
                        hdc,
                        r.x,
                        r.y,
                        r.w,
                        r.h,
                        0,
                        0,
                        bitmap.width,
                        bitmap.height,
                        Some(bitmap.bgrx.as_ptr().cast()),
                        &bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }
                if let Some(t) = t {
                    st.bitmap_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
            }
        }
    }
    canvas.release();
    SelectObject(hdc, old_font);
    if !frame.marks.is_empty() {
        paint_marks(hdc, gdi, &frame.marks, offset);
    }
    st.fonts_created = gdi.fonts_created.get() - fonts_before;
    st
}

/// Selected text: the system highlight colour laid over the rects, see-through so text and
/// page images under it still show.
unsafe fn paint_marks(hdc: HDC, gdi: &Gdi, marks: &[Rect], offset: (i32, i32)) {
    let (ox, oy) = offset;
    let c = GetSysColor(COLOR_HIGHLIGHT);
    // One premultiplied BGRA pixel, stretched over each rect.
    const ALPHA: u32 = 0x60;
    let (r, g, b) = (c & 0xFF, (c >> 8) & 0xFF, (c >> 16) & 0xFF);
    let px: u32 = (ALPHA << 24) | ((r * ALPHA / 255) << 16) | ((g * ALPHA / 255) << 8) | (b * ALPHA / 255);
    let mut scratch = gdi.alpha_scratch.borrow_mut();
    if !scratch.ensure(hdc, 1, 1, false) {
        return;
    }
    let _ = GdiFlush();
    *(scratch.bits as *mut u32) = px;
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
    for m in marks {
        if m.w > 0 && m.h > 0 {
            let _ = AlphaBlend(hdc, m.x + ox, m.y + oy, m.w, m.h, scratch.mdc, 0, 0, 1, 1, blend);
        }
    }
}

/// Whether `bitmap` holds all the pixels its size says (positive sides, worked out without
/// wrapping): Windows reads that many from it, so a short one is never handed over.
fn whole(bitmap: &qlite::documents::Bitmap) -> bool {
    bitmap.width > 0 && bitmap.height > 0 && (bitmap.width as u64 * bitmap.height as u64 * 4) <= bitmap.bgrx.len() as u64
}

/// A picture with premultiplied alpha, blended over what is already drawn.
unsafe fn paint_see_through(hdc: HDC, gdi: &Gdi, r: Rect, bitmap: &qlite::documents::Bitmap) {
    if r.w <= 0 || r.h <= 0 || !whole(bitmap) {
        return;
    }
    let mut scratch = gdi.alpha_scratch.borrow_mut();
    if !scratch.ensure(hdc, bitmap.width, bitmap.height, true) {
        return;
    }
    let _ = GdiFlush();
    let row_bytes = bitmap.width as usize * 4;
    if scratch.width == bitmap.width {
        std::ptr::copy_nonoverlapping(bitmap.bgrx.as_ptr(), scratch.bits, row_bytes * bitmap.height as usize);
    } else {
        let dst_stride = scratch.width as usize * 4;
        for row in 0..bitmap.height as usize {
            std::ptr::copy_nonoverlapping(
                bitmap.bgrx.as_ptr().add(row * row_bytes),
                scratch.bits.add(row * dst_stride),
                row_bytes,
            );
        }
    }
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
    let _ = AlphaBlend(hdc, r.x, r.y, r.w, r.h, scratch.mdc, 0, 0, bitmap.width, bitmap.height, blend);
}

fn bitmap_info(w: i32, h: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}
