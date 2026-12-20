//! GDI+, loaded the first time something needs it: smooth-edged vector shapes (slide shapes)
//! and WMF/EMF pictures. Most previews never draw either, so gdiplus.dll is not imported by
//! the exe; it is loaded with `LoadLibrary` on first use and stays loaded (about 0.6 MB).

use std::{ffi::c_void, sync::OnceLock};

use qlite::documents::{Bitmap, Brush, Color, Dash, Pen, Rect, Seg, Size, Vector};
use windows::{
    core::{s, w},
    Win32::{
        Foundation::HMODULE,
        Graphics::Gdi::*,
        System::{
            DataExchange::{SetWinMetaFileBits, METAFILEPICT},
            LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
    },
};

type Status = i32;
type G = *mut c_void;
const OK: Status = 0;

#[repr(C)]
struct StartupInput {
    version: u32,
    debug_callback: *mut c_void,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PointF {
    x: f32,
    y: f32,
}

/// The few GDI+ flat-API functions used, looked up once.
#[allow(non_snake_case)]
struct Api {
    CreateFromHDC: unsafe extern "system" fn(HDC, *mut G) -> Status,
    DeleteGraphics: unsafe extern "system" fn(G) -> Status,
    SetSmoothingMode: unsafe extern "system" fn(G, i32) -> Status,
    SetPixelOffsetMode: unsafe extern "system" fn(G, i32) -> Status,
    CreatePath: unsafe extern "system" fn(i32, *mut G) -> Status,
    ResetPath: unsafe extern "system" fn(G) -> Status,
    DeletePath: unsafe extern "system" fn(G) -> Status,
    StartPathFigure: unsafe extern "system" fn(G) -> Status,
    ClosePathFigure: unsafe extern "system" fn(G) -> Status,
    AddPathLine: unsafe extern "system" fn(G, f32, f32, f32, f32) -> Status,
    AddPathBezier: unsafe extern "system" fn(G, f32, f32, f32, f32, f32, f32, f32, f32) -> Status,
    FillPath: unsafe extern "system" fn(G, G, G) -> Status,
    DrawPath: unsafe extern "system" fn(G, G, G) -> Status,
    CreateSolidFill: unsafe extern "system" fn(u32, *mut G) -> Status,
    SetSolidFillColor: unsafe extern "system" fn(G, u32) -> Status,
    CreateLineBrush: unsafe extern "system" fn(*const PointF, *const PointF, u32, u32, i32, *mut G) -> Status,
    SetLinePresetBlend: unsafe extern "system" fn(G, *const u32, *const f32, i32) -> Status,
    DeleteBrush: unsafe extern "system" fn(G) -> Status,
    CreatePen1: unsafe extern "system" fn(u32, f32, i32, *mut G) -> Status,
    SetPenColor: unsafe extern "system" fn(G, u32) -> Status,
    SetPenWidth: unsafe extern "system" fn(G, f32) -> Status,
    SetPenDashStyle: unsafe extern "system" fn(G, i32) -> Status,
    DeletePen: unsafe extern "system" fn(G) -> Status,
    CreateMetafileFromEmf: unsafe extern "system" fn(HENHMETAFILE, i32, *mut G) -> Status,
    DrawImageRectI: unsafe extern "system" fn(G, G, i32, i32, i32, i32) -> Status,
    DisposeImage: unsafe extern "system" fn(G) -> Status,
    CreateBitmapFromScan0: unsafe extern "system" fn(i32, i32, i32, i32, *mut u8, *mut G) -> Status,
    GetImageGraphicsContext: unsafe extern "system" fn(G, *mut G) -> Status,
}

// The API holds only function pointers into a DLL that is never unloaded.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static API: OnceLock<Option<Api>> = OnceLock::new();

/// GDI+, started on first use. `None` if it can't be loaded (then shapes and metafiles are
/// skipped or shown as placeholders).
fn api() -> Option<&'static Api> {
    API.get_or_init(|| unsafe { load() }).as_ref()
}

unsafe fn load() -> Option<Api> {
    let dll: HMODULE = LoadLibraryW(w!("gdiplus.dll")).ok()?;
    macro_rules! f {
        ($name:literal) => {
            std::mem::transmute(GetProcAddress(dll, s!($name))?)
        };
    }
    let startup: unsafe extern "system" fn(*mut usize, *const StartupInput, *mut c_void) -> Status = f!("GdiplusStartup");
    let api = Api {
        CreateFromHDC: f!("GdipCreateFromHDC"),
        DeleteGraphics: f!("GdipDeleteGraphics"),
        SetSmoothingMode: f!("GdipSetSmoothingMode"),
        SetPixelOffsetMode: f!("GdipSetPixelOffsetMode"),
        CreatePath: f!("GdipCreatePath"),
        ResetPath: f!("GdipResetPath"),
        DeletePath: f!("GdipDeletePath"),
        StartPathFigure: f!("GdipStartPathFigure"),
        ClosePathFigure: f!("GdipClosePathFigure"),
        AddPathLine: f!("GdipAddPathLine"),
        AddPathBezier: f!("GdipAddPathBezier"),
        FillPath: f!("GdipFillPath"),
        DrawPath: f!("GdipDrawPath"),
        CreateSolidFill: f!("GdipCreateSolidFill"),
        SetSolidFillColor: f!("GdipSetSolidFillColor"),
        CreateLineBrush: f!("GdipCreateLineBrush"),
        SetLinePresetBlend: f!("GdipSetLinePresetBlend"),
        DeleteBrush: f!("GdipDeleteBrush"),
        CreatePen1: f!("GdipCreatePen1"),
        SetPenColor: f!("GdipSetPenColor"),
        SetPenWidth: f!("GdipSetPenWidth"),
        SetPenDashStyle: f!("GdipSetPenDashStyle"),
        DeletePen: f!("GdipDeletePen"),
        CreateMetafileFromEmf: f!("GdipCreateMetafileFromEmf"),
        DrawImageRectI: f!("GdipDrawImageRectI"),
        DisposeImage: f!("GdipDisposeImage"),
        CreateBitmapFromScan0: f!("GdipCreateBitmapFromScan0"),
        GetImageGraphicsContext: f!("GdipGetImageGraphicsContext"),
    };
    let mut token = 0usize;
    let input = StartupInput { version: 1, debug_callback: std::ptr::null_mut(), suppress_background_thread: 0, suppress_external_codecs: 0 };
    (startup(&mut token, &input, std::ptr::null_mut()) == OK).then_some(api)
}

fn argb(c: Color) -> u32 {
    0xFF00_0000 | (c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32
}

// GDI+ enum values.
const SMOOTHING_ANTIALIAS: i32 = 4;
const PIXEL_FORMAT_32BPP_PARGB: i32 = 0xE200B;
const PIXEL_OFFSET_HALF: i32 = 4;
const FILL_MODE_ALTERNATE: i32 = 0;
const WRAP_TILE_FLIP_XY: i32 = 3;
const UNIT_PIXEL: i32 = 2;

/// A GDI+ drawing surface over a DC, made when the first shape of a run is drawn and
/// released (which flushes it) before plain GDI draws on the DC again. Reuses a single
/// device-independent `GpPath`, `GpSolidFill`, and `GpPen` across the whole frame to avoid
/// per-shape GDI+ object allocation/deletion churn during 60fps UI paints.
pub struct Canvas {
    hdc: HDC,
    g: G,
    path: G,
    solid_brush: G,
    solid_argb: u32,
    pen: G,
    pen_argb: u32,
    pen_width: f32,
    pen_dash: i32,
}

impl Canvas {
    pub fn new(hdc: HDC) -> Self {
        Canvas {
            hdc,
            g: std::ptr::null_mut(),
            path: std::ptr::null_mut(),
            solid_brush: std::ptr::null_mut(),
            solid_argb: 0,
            pen: std::ptr::null_mut(),
            pen_argb: 0,
            pen_width: 0.0,
            pen_dash: -1,
        }
    }

    /// Draws `v` with its points relative to `r`'s top-left corner.
    pub unsafe fn shape(&mut self, r: Rect, v: &Vector) {
        let Some(a) = api() else { return };
        if self.g.is_null() {
            if (a.CreateFromHDC)(self.hdc, &mut self.g) != OK {
                self.g = std::ptr::null_mut();
                return;
            }
            (a.SetSmoothingMode)(self.g, SMOOTHING_ANTIALIAS);
            (a.SetPixelOffsetMode)(self.g, PIXEL_OFFSET_HALF);
        }
        if self.path.is_null() {
            if (a.CreatePath)(FILL_MODE_ALTERNATE, &mut self.path) != OK {
                self.path = std::ptr::null_mut();
                return;
            }
        } else if (a.ResetPath)(self.path) != OK {
            return;
        }
        let path = self.path;
        let (ox, oy) = (r.x as f32, r.y as f32);
        let mut cur = (0.0, 0.0);
        for s in &v.segs {
            match *s {
                Seg::Move(x, y) => {
                    (a.StartPathFigure)(path);
                    cur = (ox + x, oy + y);
                }
                Seg::Line(x, y) => {
                    let to = (ox + x, oy + y);
                    (a.AddPathLine)(path, cur.0, cur.1, to.0, to.1);
                    cur = to;
                }
                Seg::Cubic(c) => {
                    let to = (ox + c[4], oy + c[5]);
                    (a.AddPathBezier)(path, cur.0, cur.1, ox + c[0], oy + c[1], ox + c[2], oy + c[3], to.0, to.1);
                    cur = to;
                }
                Seg::Close => {
                    (a.ClosePathFigure)(path);
                }
            }
        }
        if let Some(b) = &v.fill {
            match b {
                Brush::Solid(c) => {
                    let col = argb(*c);
                    if self.solid_brush.is_null() {
                        if (a.CreateSolidFill)(col, &mut self.solid_brush) == OK {
                            self.solid_argb = col;
                        } else {
                            self.solid_brush = std::ptr::null_mut();
                        }
                    } else if self.solid_argb != col && (a.SetSolidFillColor)(self.solid_brush, col) == OK {
                        self.solid_argb = col;
                    }
                    if !self.solid_brush.is_null() {
                        (a.FillPath)(self.g, self.solid_brush, path);
                    }
                }
                Brush::Linear { .. } => {
                    let grad = brush(a, b, ox, oy);
                    if !grad.is_null() {
                        (a.FillPath)(self.g, grad, path);
                        (a.DeleteBrush)(grad);
                    }
                }
            }
        }
        if let Some(p) = &v.pen {
            self.draw_pen_path(a, path, p);
        }
    }

    unsafe fn draw_pen_path(&mut self, a: &Api, path: G, p: &Pen) {
        let col = argb(p.color);
        let dash = match p.dash {
            Dash::Solid => 0,
            Dash::Dash => 1,
            Dash::Dot => 2,
            Dash::DashDot => 3,
        };
        if self.pen.is_null() {
            if (a.CreatePen1)(col, p.width, UNIT_PIXEL, &mut self.pen) != OK {
                self.pen = std::ptr::null_mut();
                return;
            }
            self.pen_argb = col;
            self.pen_width = p.width;
            self.pen_dash = 0;
            if dash != 0 {
                let _ = (a.SetPenDashStyle)(self.pen, dash);
                self.pen_dash = dash;
            }
        } else {
            if self.pen_argb != col {
                let _ = (a.SetPenColor)(self.pen, col);
                self.pen_argb = col;
            }
            if (self.pen_width - p.width).abs() > f32::EPSILON {
                let _ = (a.SetPenWidth)(self.pen, p.width);
                self.pen_width = p.width;
            }
            if self.pen_dash != dash {
                let _ = (a.SetPenDashStyle)(self.pen, dash);
                self.pen_dash = dash;
            }
        }
        (a.DrawPath)(self.g, self.pen, path);
    }

    /// Releases GDI+'s hold on the DC so plain GDI can draw on it.
    pub unsafe fn release(&mut self) {
        if !self.g.is_null() {
            if let Some(a) = api() {
                (a.DeleteGraphics)(self.g);
            }
            self.g = std::ptr::null_mut();
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            self.release();
            if let Some(a) = api() {
                if !self.path.is_null() {
                    (a.DeletePath)(self.path);
                    self.path = std::ptr::null_mut();
                }
                if !self.solid_brush.is_null() {
                    (a.DeleteBrush)(self.solid_brush);
                    self.solid_brush = std::ptr::null_mut();
                }
                if !self.pen.is_null() {
                    (a.DeletePen)(self.pen);
                    self.pen = std::ptr::null_mut();
                }
            }
        }
    }
}

unsafe fn brush(a: &Api, b: &Brush, ox: f32, oy: f32) -> G {
    let mut out: G = std::ptr::null_mut();
    match b {
        Brush::Solid(c) => {
            (a.CreateSolidFill)(argb(*c), &mut out);
        }
        Brush::Linear { from, to, stops } => {
            let (p1, p2) = (PointF { x: ox + from.0, y: oy + from.1 }, PointF { x: ox + to.0, y: oy + to.1 });
            let (first, last) = (stops.first().map_or(Color::BLACK, |s| s.1), stops.last().map_or(Color::BLACK, |s| s.1));
            if (p1.x - p2.x).abs() + (p1.y - p2.y).abs() < 0.01 {
                (a.CreateSolidFill)(argb(first), &mut out);
                return out;
            }
            if (a.CreateLineBrush)(&p1, &p2, argb(first), argb(last), WRAP_TILE_FLIP_XY, &mut out) != OK {
                return std::ptr::null_mut();
            }
            // Preset blends must run from 0 to 1.
            let mut colors: Vec<u32> = Vec::with_capacity(stops.len() + 2);
            let mut pos: Vec<f32> = Vec::with_capacity(stops.len() + 2);
            if stops.first().is_some_and(|s| s.0 > 0.0) {
                colors.push(argb(first));
                pos.push(0.0);
            }
            for &(p, c) in stops {
                colors.push(argb(c));
                pos.push(p.clamp(0.0, 1.0));
            }
            if stops.last().is_some_and(|s| s.0 < 1.0) {
                colors.push(argb(last));
                pos.push(1.0);
            }
            if colors.len() >= 2 {
                (a.SetLinePresetBlend)(out, colors.as_ptr(), pos.as_ptr(), colors.len() as i32);
            }
        }
    }
    out
}

/// The part `src` of a WMF or EMF picture drawn at `full` size: premultiplied BGRA, starting
/// fully see-through, so a drawing shows what is under it (a slide's background picture)
/// where it draws nothing.
pub fn draw_metafile(bytes: &[u8], full: Size, src: Rect) -> Result<Bitmap, String> {
    let a = api().ok_or("GDI+ is not available")?;
    let (w, h) = (src.w.max(1), src.h.max(1));
    let len = qlite::documents::image::drawing_bytes(w, h).ok_or("This WMF or EMF picture is too large to draw")?;
    unsafe {
        let emf = enhanced(bytes).ok_or("This picture is a damaged WMF or EMF")?;
        let mut px = vec![0u8; len];
        let mut target: G = std::ptr::null_mut();
        let mut image: G = std::ptr::null_mut();
        // GDI+ takes the handle and deletes it with the image.
        if (a.CreateMetafileFromEmf)(emf, 1, &mut image) != OK {
            let _ = DeleteEnhMetaFile(emf);
            return Err("This WMF or EMF picture could not be read".into());
        }
        let mut ok = (a.CreateBitmapFromScan0)(w, h, w * 4, PIXEL_FORMAT_32BPP_PARGB, px.as_mut_ptr(), &mut target) == OK;
        if ok {
            let mut g: G = std::ptr::null_mut();
            ok = (a.GetImageGraphicsContext)(target, &mut g) == OK;
            if ok {
                (a.SetSmoothingMode)(g, SMOOTHING_ANTIALIAS);
                ok = (a.DrawImageRectI)(g, image, -src.x, -src.y, full.width.max(1), full.height.max(1)) == OK;
                (a.DeleteGraphics)(g);
            }
            (a.DisposeImage)(target);
        }
        (a.DisposeImage)(image);
        if !ok {
            return Err("This WMF or EMF picture could not be drawn".into());
        }
        Ok(Bitmap { alpha: true, width: w, height: h, bgrx: px })
    }
}

/// An enhanced metafile handle for WMF or EMF `bytes`.
unsafe fn enhanced(bytes: &[u8]) -> Option<HENHMETAFILE> {
    use qlite::documents::{emf_profiles, image::{metafile_kind, metafile_size, Metafile}};
    match metafile_kind(bytes)? {
        Metafile::Emf => {
            // Colour-profile records can name a file on another computer; Windows would sign in to open it.
            let emf = SetEnhMetaFileBits(&emf_profiles::without_profiles(bytes)?);
            (!emf.is_invalid()).then_some(emf)
        }
        Metafile::Wmf { placeable } => {
            let (body, pict) = if placeable {
                // The picture's extent in hundredths of a millimetre.
                let size = metafile_size(bytes)?;
                let himetric = |px: i32| (px as f64 / 96.0 * 2540.0).round() as i32;
                let pict = METAFILEPICT { mm: MM_ANISOTROPIC.0, xExt: himetric(size.width), yExt: himetric(size.height), hMF: HMETAFILE::default() };
                (bytes.get(22..)?, Some(pict))
            } else {
                (bytes, None)
            };
            let emf = SetWinMetaFileBits(body, None, pict.as_ref().map(|p| p as *const METAFILEPICT));
            (!emf.is_invalid()).then_some(emf)
        }
    }
}
