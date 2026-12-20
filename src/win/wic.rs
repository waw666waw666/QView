//! Windows Imaging Component: decoder -> scaler (to the target size) -> 32bpp PBGRA, then
//! composited over the background and turned upright. The scaler pulls rows from the decoder,
//! and JPEG decodes scaled down, so only target-sized pixels are ever held in full.

use std::{marker::PhantomData, os::windows::ffi::OsStrExt, path::Path};

use qlite::documents::{file_access, FileBytes};

use windows::{
    core::{w, BSTR, PCWSTR, PROPVARIANT},
    Win32::{
        Foundation::GENERIC_READ,
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatGif, GUID_ContainerFormatTiff, GUID_WICPixelFormat32bppPBGRA,
            IWICBitmapDecoder, IWICBitmapFrameDecode, IWICBitmapSource, IWICImagingFactory, IWICMetadataQueryReader,
            WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
            WICDecodeMetadataCacheOnDemand, WICRect,
        },
        System::{
            Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED},
            Variant::{VT_I8, VT_LPSTR, VT_LPWSTR, VT_R4, VT_R8, VT_UI2, VT_UI4, VT_UI8, VT_VECTOR},
        },
    },
};

use qlite::documents::{
    image::{composite, fit_within, Orientation, Source},
    picture_decoding::{self, InstallHint},
    Bitmap, Color, Rect, Size,
};

/// Maximum frames decoded from an animated GIF to bound memory and seek cost.
const MAX_GIF_FRAMES: usize = 600;

/// Largest logical GIF canvas composited in memory (16 MP = 64 MiB PBGRA).
const MAX_GIF_CANVAS_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
enum GifDisposal {
    None,
    RestoreBg(Rect),
    RestorePrev,
}

struct GifAnim {
    decoder: IWICBitmapDecoder,
    count: usize,
    logical: Size,
    /// Composited logical canvas (premultiplied BGRA, `logical.width * logical.height * 4`).
    canvas: Vec<u8>,
    /// Backup canvas saved before a disposal-3 ("restore previous") frame.
    prev_backup: Option<Vec<u8>>,
    /// Index of the frame currently composited onto `canvas`.
    current_frame: Option<usize>,
    /// Disposal action to apply after `current_frame` before drawing the next frame.
    pending_disposal: GifDisposal,
    /// Cached per-frame delay in milliseconds.
    delays: Vec<Option<u32>>,
}

impl GifAnim {
    fn new(decoder: IWICBitmapDecoder, count: usize, logical: Size) -> Self {
        let len = (logical.width.max(1) as usize) * (logical.height.max(1) as usize) * 4;
        GifAnim {
            decoder,
            count,
            logical,
            canvas: vec![0u8; len],
            prev_backup: None,
            current_frame: None,
            pending_disposal: GifDisposal::None,
            delays: vec![None; count],
        }
    }

    fn step_to(&mut self, factory: &IWICImagingFactory, target: usize) -> Result<u32, String> {
        let target = target % self.count;
        if self.current_frame == Some(target) {
            return Ok(self.delays[target].unwrap_or(100));
        }
        if self.current_frame.is_none() || self.current_frame.is_some_and(|c| c > target) {
            self.canvas.fill(0);
            self.prev_backup = None;
            self.pending_disposal = GifDisposal::None;
            self.current_frame = None;
        }
        let start = self.current_frame.map_or(0, |c| c + 1);
        let (cw, ch) = (self.logical.width, self.logical.height);
        for idx in start..=target {
            if self.current_frame.is_some() {
                match self.pending_disposal {
                    GifDisposal::None => {}
                    GifDisposal::RestoreBg(rect) => clear_canvas_rect(&mut self.canvas, cw, ch, rect),
                    GifDisposal::RestorePrev => {
                        if let Some(prev) = self.prev_backup.take() {
                            self.canvas = prev;
                        }
                    }
                }
            }

            let frame = unsafe { self.decoder.GetFrame(idx as u32) }.map_err(unreadable)?;
            let (mut fw, mut fh) = (0u32, 0u32);
            unsafe { frame.GetSize(&mut fw, &mut fh) }.map_err(unreadable)?;
            if (fw as u64).saturating_mul(fh as u64) > MAX_GIF_CANVAS_PIXELS
                || fw > i32::MAX as u32
                || fh > i32::MAX as u32
            {
                return Err(format!("GIF frame too large ({fw} x {fh})"));
            }
            let reader = unsafe { frame.GetMetadataQueryReader() }.ok();

            let delay_cs = reader.as_ref().and_then(|r| prop_u16(r, w!("/grctlext/Delay"))).unwrap_or(10);
            let raw_ms = delay_cs as u32 * 10;
            let delay_ms = if raw_ms < 20 { 100 } else { raw_ms };
            let disposal = reader.as_ref().and_then(|r| prop_u16(r, w!("/grctlext/Disposal"))).unwrap_or(0) as u8;
            let left = reader.as_ref().and_then(|r| prop_u16(r, w!("/imgdesc/Left"))).unwrap_or(0) as i32;
            let top = reader.as_ref().and_then(|r| prop_u16(r, w!("/imgdesc/Top"))).unwrap_or(0) as i32;
            let desc_w = reader
                .as_ref()
                .and_then(|r| prop_u16(r, w!("/imgdesc/Width")))
                .map(|v| v as u32)
                .filter(|&v| v > 0)
                .unwrap_or(fw);
            let desc_h = reader
                .as_ref()
                .and_then(|r| prop_u16(r, w!("/imgdesc/Height")))
                .map(|v| v as u32)
                .filter(|&v| v > 0)
                .unwrap_or(fh);
            let blit_w = fw.min(desc_w) as i32;
            let blit_h = fh.min(desc_h) as i32;

            if disposal == 3 {
                self.prev_backup = Some(self.canvas.clone());
            } else {
                self.prev_backup = None;
            }

            // Clip subframe CopyPixels to the logical canvas intersection so oversized or
            // out-of-bounds subframes never allocate beyond the logical canvas.
            let dst_x0 = left.clamp(0, cw);
            let dst_y0 = top.clamp(0, ch);
            let dst_x1 = left.saturating_add(blit_w).clamp(0, cw);
            let dst_y1 = top.saturating_add(blit_h).clamp(0, ch);
            let clip_w = dst_x1 - dst_x0;
            let clip_h = dst_y1 - dst_y0;
            if fw > 0 && fh > 0 && clip_w > 0 && clip_h > 0 {
                let copy_rect = WICRect { X: dst_x0 - left, Y: dst_y0 - top, Width: clip_w, Height: clip_h };
                let stride = (clip_w as u32).checked_mul(4).ok_or("GIF frame too wide")?;
                let byte_len = (stride as usize).checked_mul(clip_h as usize).ok_or("GIF frame too large")?;
                let mut buf = vec![0u8; byte_len];
                unsafe {
                    let conv = factory.CreateFormatConverter().map_err(unreadable)?;
                    conv.Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
                        .map_err(unreadable)?;
                    conv.CopyPixels(&copy_rect, stride, &mut buf).map_err(unreadable)?;
                }
                blend_pbgra_onto_canvas(&mut self.canvas, cw, ch, &buf, clip_w as usize, dst_x0, dst_y0, clip_w, clip_h);
            }

            self.pending_disposal = match disposal {
                2 => GifDisposal::RestoreBg(Rect::new(left, top, blit_w, blit_h)),
                3 => GifDisposal::RestorePrev,
                _ => GifDisposal::None,
            };
            self.current_frame = Some(idx);
            self.delays[idx] = Some(delay_ms);
        }
        Ok(self.delays[target].unwrap_or(100))
    }
}

fn prop_u16(reader: &IWICMetadataQueryReader, path: PCWSTR) -> Option<u16> {
    let mut v = PROPVARIANT::default();
    unsafe { reader.GetMetadataByName(path, &mut v) }.ok()?;
    u16::try_from(&v).ok().or_else(|| u32::try_from(&v).ok().and_then(|n| u16::try_from(n).ok()))
}

fn gif_logical_size(decoder: &IWICBitmapDecoder, fallback: Size) -> Size {
    let Ok(reader) = (unsafe { decoder.GetMetadataQueryReader() }) else {
        return Size { width: fallback.width.max(1), height: fallback.height.max(1) };
    };
    let w = prop_u16(&reader, w!("/logscrdesc/Width")).unwrap_or(0) as i32;
    let h = prop_u16(&reader, w!("/logscrdesc/Height")).unwrap_or(0) as i32;
    if w > 0 && h > 0 {
        Size { width: w, height: h }
    } else {
        Size { width: fallback.width.max(1), height: fallback.height.max(1) }
    }
}

fn clear_canvas_rect(canvas: &mut [u8], cw: i32, ch: i32, rect: Rect) {
    let x0 = rect.x.clamp(0, cw);
    let y0 = rect.y.clamp(0, ch);
    let x1 = rect.x.saturating_add(rect.w).clamp(0, cw);
    let y1 = rect.y.saturating_add(rect.h).clamp(0, ch);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let row_bytes = (x1 - x0) as usize * 4;
    for y in y0..y1 {
        let start = (y as usize * cw as usize + x0 as usize) * 4;
        canvas[start..start + row_bytes].fill(0);
    }
}

fn blend_pbgra_onto_canvas(
    canvas: &mut [u8],
    cw: i32,
    ch: i32,
    src: &[u8],
    src_stride_px: usize,
    left: i32,
    top: i32,
    blit_w: i32,
    blit_h: i32,
) {
    let dst_x0 = left.clamp(0, cw);
    let dst_y0 = top.clamp(0, ch);
    let dst_x1 = left.saturating_add(blit_w).clamp(0, cw);
    let dst_y1 = top.saturating_add(blit_h).clamp(0, ch);
    if dst_x0 >= dst_x1 || dst_y0 >= dst_y1 {
        return;
    }
    for dy in dst_y0..dst_y1 {
        let sy = (dy - top) as usize;
        let src_row = sy * src_stride_px;
        let dst_row = dy as usize * cw as usize;
        for dx in dst_x0..dst_x1 {
            let sx = (dx - left) as usize;
            let si = (src_row + sx) * 4;
            let di = (dst_row + dx as usize) * 4;
            let sa = src[si + 3];
            if sa == 255 {
                canvas[di..di + 4].copy_from_slice(&src[si..si + 4]);
            } else if sa > 0 {
                let inv = 255 - sa as u32;
                let oa = (sa as u32 + (canvas[di + 3] as u32 * inv + 127) / 255).min(255) as u8;
                for c in 0..3 {
                    let oc = (src[si + c] as u32 + (canvas[di + c] as u32 * inv + 127) / 255).min(oa as u32) as u8;
                    canvas[di + c] = oc;
                }
                canvas[di + 3] = oa;
            }
        }
    }
}

/// One opened image: its first frame, ready to decode at any size. `'a` = borrowed bytes.
/// A multi-page TIFF also keeps its decoder, to reach the other pages.
pub struct Image<'a> {
    factory: IWICImagingFactory,
    frame: IWICBitmapFrameDecode,
    stored: Size,
    orientation: Orientation,
    /// The decoder and page count of a TIFF with more than one page.
    pages: Option<(IWICBitmapDecoder, usize)>,
    /// Animated GIF decoder, frame count, logical screen size and composited canvas.
    gif_anim: Option<GifAnim>,
    /// The last page scaled for rendering (page, full size): reused for each of its tiles.
    scaled: Option<(usize, Size, IWICBitmapSource)>,
    /// Which photo codec to name when decoding fails ("HEIC").
    codec_hint: Option<&'static str>,
    /// What the decoder reads, when it isn't a file WIC opened by name (a Viewer in an
    /// AppContainer): kept until the decoder is gone (fields drop in order, this last).
    _source: Option<Held>,
    _bytes: PhantomData<&'a [u8]>,
}

/// A file handle or bytes a decoder reads from.
#[allow(dead_code)] // held only to keep it alive
enum Held {
    File(FileBytes),
    Bytes(Box<[u8]>),
}

fn factory() -> Result<IWICImagingFactory, String> {
    unsafe {
        // Already initialised on this thread is fine (S_FALSE / RPC_E_CHANGED_MODE).
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(|e| format!("WIC: {e}"))
    }
}

fn unreadable(e: windows::core::Error) -> String {
    // WINCODEC_ERR_COMPONENTNOTFOUND: no codec installed for this format (WebP/HEIC extensions).
    if e.code().0 as u32 == 0x8898_2F50 {
        "Windows has no codec for this image type".to_string()
    } else {
        format!("Cannot read this image: {}", e.message())
    }
}

/// Rows pulled from the scaler at a time when a turned photo is placed upright: 64 rows of a
/// 1920-pixel picture is 480 KB.
const BAND_ROWS: u32 = 64;

/// HEIC and HEIF photos need two free Microsoft Store extensions: HEIF Image Extensions for
/// the container and HEVC Video Extensions for the pictures in it.
const HEIC_HELP: &str =
    "Windows can't open HEIC photos yet: install HEIF Image Extensions and HEVC Video Extensions from the Microsoft Store to preview them";

/// Without Media Foundation (Windows N without the Media Feature Pack) those extensions
/// can't work at all, so say what's really missing.
const HEIC_NO_MF: &str =
    "Windows can't open HEIC photos here: they need Windows Media Foundation, which this edition of Windows doesn't have (install the Media Feature Pack)";

/// AVIF pictures need the same HEIF extension, and AV1 Video Extension for the pictures.
const AVIF_HELP: &str =
    "Windows can't open AVIF pictures yet: install HEIF Image Extensions and AV1 Video Extension from the Microsoft Store to preview them";

const AVIF_NO_MF: &str =
    "Windows can't open AVIF pictures here: they need Windows Media Foundation, which this edition of Windows doesn't have (install the Media Feature Pack)";

/// What to say when WIC can't open a picture starting with `header` (named `name`): which
/// Store extensions it needs, by what it is rather than what it's called.
fn codec_hint(header: &[u8], name: Option<&str>) -> Option<&'static str> {
    let mf = super::mfplat::available();
    Some(match picture_decoding::install_hint(header, name)? {
        InstallHint::Heic if mf => HEIC_HELP,
        InstallHint::Heic => HEIC_NO_MF,
        InstallHint::Avif if mf => AVIF_HELP,
        InstallHint::Avif => AVIF_NO_MF,
    })
}

fn file_hint(path: &Path) -> Option<&'static str> {
    let name = path.file_name().map(|n| n.to_string_lossy());
    codec_hint(&picture_decoding::file_header(path), name.as_deref())
}

impl Image<'static> {
    /// Picture file `path`, which WIC opens by name.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let hint = file_hint(path);
        let fail = |e: windows::core::Error| hint.map_or_else(|| unreadable(e.clone()), str::to_string);
        let factory = factory()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let decoder = unsafe { factory.CreateDecoderFromFilename(PCWSTR(wide.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand) }.map_err(fail)?;
        Self::from_decoder(factory, decoder, hint, None)
    }

    /// Picture file `path` from its `bytes` (mapped or copied by `documents::map_file`), for a
    /// Viewer that can't hand WIC the path. The image keeps them.
    pub fn from_file_bytes(path: &Path, bytes: FileBytes) -> Result<Self, String> {
        let name = path.file_name().map(|n| n.to_string_lossy());
        let hint = codec_hint(&bytes[..bytes.len().min(picture_decoding::HEADER_BYTES)], name.as_deref());
        let fail = |e: windows::core::Error| hint.map_or_else(|| unreadable(e.clone()), str::to_string);
        let factory = factory()?;
        let decoder = unsafe {
            let stream = factory.CreateStream().map_err(unreadable)?;
            // The bytes move into the image below; a map's pages and a copy's heap block,
            // which the stream reads, stay where they are.
            stream.InitializeFromMemory(std::slice::from_raw_parts(bytes.as_ptr(), bytes.len())).map_err(unreadable)?;
            factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
        }
        .map_err(fail)?;
        Self::from_decoder(factory, decoder, hint, Some(Held::File(bytes)))
    }

    fn from_decoder(factory: IWICImagingFactory, decoder: IWICBitmapDecoder, hint: Option<&'static str>, held: Option<Held>) -> Result<Self, String> {
        let fail = |e: windows::core::Error| hint.map_or_else(|| unreadable(e.clone()), str::to_string);
        let frame = unsafe { decoder.GetFrame(0) }.map_err(fail)?;
        let mut image = Self::from_frame(factory, frame).map_err(|e| hint.map_or(e, str::to_string))?;
        image.codec_hint = hint;
        image._source = held;
        let fmt = unsafe { decoder.GetContainerFormat() }.ok();
        if fmt == Some(GUID_ContainerFormatTiff) {
            let count = unsafe { decoder.GetFrameCount() }.unwrap_or(1) as usize;
            if count > 1 {
                image.pages = Some((decoder, count));
            }
        } else if fmt == Some(GUID_ContainerFormatGif) {
            let raw_count = unsafe { decoder.GetFrameCount() }.unwrap_or(1) as usize;
            if raw_count > 1 {
                let logical = gif_logical_size(&decoder, image.stored);
                let px = (logical.width.max(1) as u64).saturating_mul(logical.height.max(1) as u64);
                if px <= MAX_GIF_CANVAS_PIXELS {
                    let count = raw_count.min(MAX_GIF_FRAMES);
                    image.stored = logical;
                    image.orientation = Orientation::UPRIGHT;
                    image.gif_anim = Some(GifAnim::new(decoder, count, logical));
                }
            }
        }
        Ok(image)
    }
}

impl Image<'static> {
    /// The picture stored as `len` bytes from `offset` inside a file (a camera RAW's JPEG
    /// preview), read from the file as the decoder needs them. `orientation` (EXIF 1-8),
    /// when given, replaces the picture's own.
    pub fn from_file_part(path: &Path, offset: u64, len: u64, orientation: Option<u16>) -> Result<Self, String> {
        let factory = factory()?;
        if !file_access::by_name() {
            // No stream on a file by name: the picture's bytes, read through file access.
            return Self::from_owned(factory, read_part(path, offset, len).map_err(|e| e.to_string())?, orientation);
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let frame = unsafe {
            let file = factory.CreateStream().map_err(unreadable)?;
            file.InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_READ.0).map_err(unreadable)?;
            let part = factory.CreateStream().map_err(unreadable)?;
            part.InitializeFromIStreamRegion(&file, offset, len).map_err(unreadable)?;
            let decoder = factory
                .CreateDecoderFromStream(&part, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
                .map_err(unreadable)?;
            decoder.GetFrame(0).map_err(unreadable)?
        };
        let mut image = Self::from_frame(factory, frame)?;
        if let Some(o) = orientation {
            image.orientation = Orientation::from_exif(o);
        }
        Ok(image)
    }
}

/// `len` bytes from `offset` of file `path`.
fn read_part(path: &Path, offset: u64, len: u64) -> std::io::Result<Box<[u8]>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = file_access::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0u8; usize::try_from(len).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?];
    f.read_exact(&mut bytes)?;
    Ok(bytes.into_boxed_slice())
}

impl Image<'static> {
    /// A picture in `bytes`, which the image keeps.
    fn from_owned(factory: IWICImagingFactory, bytes: Box<[u8]>, orientation: Option<u16>) -> Result<Self, String> {
        let frame = unsafe {
            let stream = factory.CreateStream().map_err(unreadable)?;
            // The box moves into the image below; its heap block, which the stream reads, stays put.
            stream.InitializeFromMemory(std::slice::from_raw_parts(bytes.as_ptr(), bytes.len())).map_err(unreadable)?;
            let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).map_err(unreadable)?;
            decoder.GetFrame(0).map_err(unreadable)?
        };
        let mut image = Self::from_frame(factory, frame)?;
        if let Some(o) = orientation {
            image.orientation = Orientation::from_exif(o);
        }
        image._source = Some(Held::Bytes(bytes));
        Ok(image)
    }
}

impl<'a> Image<'a> {
    pub fn from_bytes(bytes: &'a [u8]) -> Result<Self, String> {
        let hint = codec_hint(&bytes[..bytes.len().min(picture_decoding::HEADER_BYTES)], None);
        let fail = |e: windows::core::Error| hint.map_or_else(|| unreadable(e.clone()), str::to_string);
        let factory = factory()?;
        let frame = unsafe {
            let stream = factory.CreateStream().map_err(unreadable)?;
            stream.InitializeFromMemory(bytes).map_err(unreadable)?;
            let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).map_err(fail)?;
            decoder.GetFrame(0).map_err(fail)?
        };
        let mut image = Self::from_frame(factory, frame).map_err(|e| hint.map_or(e, str::to_string))?;
        image.codec_hint = hint;
        Ok(image)
    }

    fn from_frame(factory: IWICImagingFactory, frame: IWICBitmapFrameDecode) -> Result<Self, String> {
        let (mut w, mut h) = (0u32, 0u32);
        unsafe { frame.GetSize(&mut w, &mut h) }.map_err(unreadable)?;
        let orientation = Orientation::from_exif(exif_orientation(&frame).unwrap_or(1));
        let stored = Size { width: w as i32, height: h as i32 };
        Ok(Image {
            factory,
            frame,
            stored,
            orientation,
            pages: None,
            gif_anim: None,
            scaled: None,
            codec_hint: None,
            _source: None,
            _bytes: PhantomData,
        })
    }
}

/// The Orientation tag, wherever this container keeps it. `None` = no tag (or no metadata).
fn exif_orientation(frame: &IWICBitmapFrameDecode) -> Option<u16> {
    let reader = unsafe { frame.GetMetadataQueryReader() }.ok()?;
    [w!("System.Photo.Orientation"), w!("/app1/ifd/{ushort=274}"), w!("/ifd/{ushort=274}")].into_iter().find_map(|q| {
        let mut v = PROPVARIANT::default();
        unsafe { reader.GetMetadataByName(q, &mut v) }.ok()?;
        u16::try_from(&v).ok()
    })
}

/// A frame's size in pixels, stretched so its pixels come out square: faxes are often stored
/// at 204 x 98 dpi, which would otherwise show squashed to half height.
fn square_pixels(frame: &IWICBitmapFrameDecode) -> Size {
    let (mut w, mut h) = (0u32, 0u32);
    let (mut dx, mut dy) = (0f64, 0f64);
    unsafe {
        let _ = frame.GetSize(&mut w, &mut h);
        let _ = frame.GetResolution(&mut dx, &mut dy);
    }
    let h = if dx > 0.0 && dy > 0.0 && (dx - dy).abs() > 1.0 { (h as f64 * dx / dy).round() as u32 } else { h };
    Size { width: w.max(1) as i32, height: h.max(1) as i32 }
}

impl Image<'_> {
    fn page(&self, index: usize) -> Result<IWICBitmapFrameDecode, String> {
        match &self.pages {
            Some((decoder, n)) if index < *n => unsafe { decoder.GetFrame(index as u32) }.map_err(unreadable),
            _ if index == 0 => Ok(self.frame.clone()),
            _ => Err("No such page".to_string()),
        }
    }

    /// Decodes a single tile as premultiplied 32bpp BGRA (`Bitmap::alpha = true`) without flattening.
    fn render_page_pbgra(&mut self, index: usize, full: Size, src: Rect) -> Result<Bitmap, String> {
        // A single photo (Fill) is turned upright like `decode`; TIFF pages are shown as stored.
        let orientation = if self.pages.is_none() { self.orientation } else { Orientation::UPRIGHT };
        let (full, src) = (orientation.displayed(full), orientation.stored_rect(src, full));
        let fresh = matches!(&self.scaled, Some((i, s, _)) if *i == index && *s == full);
        if !fresh {
            self.scaled = None; // let go of the previous page's decoder state first
            let frame = self.page(index)?;
            let source: IWICBitmapSource = unsafe {
                let scaler = self.factory.CreateBitmapScaler().map_err(unreadable)?;
                scaler
                    .Initialize(&frame, full.width.max(1) as u32, full.height.max(1) as u32, WICBitmapInterpolationModeFant)
                    .map_err(unreadable)?;
                let conv = self.factory.CreateFormatConverter().map_err(unreadable)?;
                conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
                    .map_err(unreadable)?;
                windows::core::Interface::cast(&conv).map_err(unreadable)?
            };
            self.scaled = Some((index, full, source));
        }
        let (_, _, source) = self.scaled.as_ref().expect("set above");
        let stride = src.w as u32 * 4;
        let mut pixels = vec![0u8; (stride * src.h as u32) as usize];
        let rect = WICRect { X: src.x, Y: src.y, Width: src.w, Height: src.h };
        unsafe { source.CopyPixels(&rect, stride, &mut pixels) }.map_err(unreadable)?;
        let pbgra = Bitmap { alpha: true, width: src.w, height: src.h, bgrx: pixels };
        Ok(if orientation == Orientation::UPRIGHT { pbgra } else { orientation.apply(&pbgra) })
    }

    /// Decodes the first frame upright as premultiplied 32bpp BGRA (`Bitmap::alpha = true`).
    fn decode_pbgra(&mut self, max: Size) -> Result<Bitmap, String> {
        // Scale in stored orientation, then turn the (small) result upright.
        let target = self.orientation.displayed(fit_within(self.size(), max));
        let (w, h) = (target.width as u32, target.height as u32);
        let stride = w * 4;
        // Upright, the scaled picture lands straight in the result. Turned, it is pulled a
        // band of rows at a time and each band placed upright, so the stored copy is never
        // held whole next to the upright one (a phone photo is usually turned).
        let mut pixels = vec![0u8; (stride * h) as usize];
        let hint = self.codec_hint;
        let failed = |e: windows::core::Error| hint.map_or_else(|| unreadable(e), str::to_string);
        unsafe {
            let scaler = self.factory.CreateBitmapScaler().map_err(unreadable)?;
            scaler.Initialize(&self.frame, w, h, WICBitmapInterpolationModeFant).map_err(unreadable)?;
            let conv = self.factory.CreateFormatConverter().map_err(unreadable)?;
            conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
                .map_err(unreadable)?;
            if self.orientation == Orientation::UPRIGHT {
                conv.CopyPixels(std::ptr::null(), stride, &mut pixels).map_err(failed)?;
            } else {
                let mut band = vec![0u8; (stride * BAND_ROWS.min(h)) as usize];
                let mut y = 0;
                while y < h {
                    let rows = BAND_ROWS.min(h - y);
                    let part = &mut band[..(stride * rows) as usize];
                    let rect = WICRect { X: 0, Y: y as i32, Width: w as i32, Height: rows as i32 };
                    conv.CopyPixels(&rect, stride, part).map_err(failed)?;
                    self.orientation.place_rows(part, y as i32, w as i32, h as i32, &mut pixels);
                    y += rows;
                }
            }
        }
        let upright = self.orientation.displayed(target);
        Ok(Bitmap { alpha: true, width: upright.width, height: upright.height, bgrx: pixels })
    }

    fn render_gif_frame(&mut self, index: usize, max: Size, bg: Color, alpha: bool) -> Result<(Bitmap, u32), String> {
        let anim = self.gif_anim.as_mut().ok_or("Not an animated GIF")?;
        let delay = anim.step_to(&self.factory, index)?;
        let logical = anim.logical;
        let target = fit_within(logical, max);
        let pbgra = if target == logical {
            anim.canvas.clone()
        } else {
            let cw = logical.width as u32;
            let ch = logical.height as u32;
            let tw = target.width as u32;
            let th = target.height as u32;
            let mut out = vec![0u8; (tw as usize) * (th as usize) * 4];
            unsafe {
                let src_bmp = self
                    .factory
                    .CreateBitmapFromMemory(cw, ch, &GUID_WICPixelFormat32bppPBGRA, cw * 4, &anim.canvas)
                    .map_err(unreadable)?;
                let scaler = self.factory.CreateBitmapScaler().map_err(unreadable)?;
                scaler.Initialize(&src_bmp, tw, th, WICBitmapInterpolationModeFant).map_err(unreadable)?;
                let conv = self.factory.CreateFormatConverter().map_err(unreadable)?;
                conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
                    .map_err(unreadable)?;
                conv.CopyPixels(std::ptr::null(), tw * 4, &mut out).map_err(unreadable)?;
            }
            // Premultiplied BGRA invariant for GDI AlphaBlend after Fant resampling.
            for px in out.chunks_exact_mut(4) {
                let a = px[3];
                px[0] = px[0].min(a);
                px[1] = px[1].min(a);
                px[2] = px[2].min(a);
            }
            out
        };
        let bmp = if alpha {
            Bitmap { alpha: true, width: target.width, height: target.height, bgrx: pbgra }
        } else {
            composite(target.width, target.height, pbgra, bg)
        };
        Ok((bmp, delay))
    }
}

impl Source for Image<'_> {
    fn size(&self) -> Size {
        self.orientation.displayed(self.stored)
    }

    fn pages(&self) -> usize {
        self.pages.as_ref().map_or(1, |(_, n)| *n)
    }

    fn page_size(&mut self, index: usize) -> Size {
        self.page(index).map(|f| square_pixels(&f)).unwrap_or(Size { width: 1, height: 1 })
    }

    fn render_page(&mut self, index: usize, full: Size, src: Rect, bg: Color) -> Result<Bitmap, String> {
        let b = self.render_page_pbgra(index, full, src)?;
        Ok(composite(b.width, b.height, b.bgrx, bg))
    }

    fn render_page_alpha(&mut self, index: usize, full: Size, src: Rect, _bg: Color) -> Result<Bitmap, String> {
        self.render_page_pbgra(index, full, src)
    }

    fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
        if self.gif_anim.is_some() {
            return self.render_gif_frame(0, max, bg, false).map(|(b, _)| b);
        }
        let b = self.decode_pbgra(max)?;
        Ok(composite(b.width, b.height, b.bgrx, bg))
    }

    fn decode_alpha(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
        if self.gif_anim.is_some() {
            return self.render_gif_frame(0, max, bg, true).map(|(b, _)| b);
        }
        self.decode_pbgra(max)
    }

    fn anim_frames(&self) -> usize {
        self.gif_anim.as_ref().map_or(1, |g| g.count)
    }

    fn anim_label(&self) -> &'static str {
        "GIF"
    }

    fn anim_frame(&mut self, index: usize, max: Size, bg: Color, alpha: bool) -> Result<(Bitmap, u32), String> {
        if self.gif_anim.is_some() {
            self.render_gif_frame(index, max, bg, alpha)
        } else {
            let b = if alpha { self.decode_alpha(max, bg)? } else { self.decode(max, bg)? };
            Ok((b, 100))
        }
    }

    fn exif_fields(&mut self) -> Vec<(&'static str, String)> {
        let Ok(reader) = (unsafe { self.frame.GetMetadataQueryReader() }) else {
            return Vec::new();
        };
        let mut fields = Vec::with_capacity(7);
        if let Some(make) = exif_prop(&reader, w!("/app1/ifd/{ushort=271}"), w!("/ifd/{ushort=271}")).and_then(|v| prop_string(&v)) {
            fields.push(("相机厂商", make));
        }
        if let Some(model) = exif_prop(&reader, w!("/app1/ifd/{ushort=272}"), w!("/ifd/{ushort=272}")).and_then(|v| prop_string(&v)) {
            fields.push(("相机型号", model));
        }
        if let Some(dt) =
            exif_prop(&reader, w!("/app1/ifd/exif/{ushort=36867}"), w!("/ifd/exif/{ushort=36867}")).and_then(|v| prop_string(&v))
        {
            fields.push(("拍摄时间", format_exif_datetime(&dt)));
        }
        if let Some(mm) =
            exif_prop(&reader, w!("/app1/ifd/exif/{ushort=37386}"), w!("/ifd/exif/{ushort=37386}")).and_then(|v| prop_f64(&v))
        {
            if let Some(s) = format_focal_length(mm) {
                fields.push(("焦距", s));
            }
        }
        if let Some(fnum) =
            exif_prop(&reader, w!("/app1/ifd/exif/{ushort=33437}"), w!("/ifd/exif/{ushort=33437}")).and_then(|v| prop_f64(&v))
        {
            if let Some(s) = format_aperture(fnum) {
                fields.push(("光圈", s));
            }
        }
        if let Some(secs) =
            exif_prop(&reader, w!("/app1/ifd/exif/{ushort=33434}"), w!("/ifd/exif/{ushort=33434}")).and_then(|v| prop_f64(&v))
        {
            if let Some(s) = format_shutter(secs) {
                fields.push(("快门", s));
            }
        }
        if let Some(iso) =
            exif_prop(&reader, w!("/app1/ifd/exif/{ushort=34855}"), w!("/ifd/exif/{ushort=34855}")).and_then(|v| prop_u32(&v))
        {
            if iso > 0 {
                fields.push(("ISO", format!("ISO {iso}")));
            }
        }
        fields
    }
}

fn exif_prop(reader: &IWICMetadataQueryReader, primary: PCWSTR, fallback: PCWSTR) -> Option<PROPVARIANT> {
    for path in [primary, fallback] {
        let mut v = PROPVARIANT::default();
        if unsafe { reader.GetMetadataByName(path, &mut v) }.is_ok() && !v.is_empty() {
            return Some(v);
        }
    }
    None
}

fn prop_string(v: &PROPVARIANT) -> Option<String> {
    unsafe {
        let raw = v.as_raw();
        let vt = raw.Anonymous.Anonymous.vt;
        if vt == VT_LPSTR.0 {
            let ptr = raw.Anonymous.Anonymous.Anonymous.pszVal;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 4096 && *ptr.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len));
            let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if vt == VT_LPWSTR.0 {
            let ptr = raw.Anonymous.Anonymous.Anonymous.pwszVal;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 4096 && *ptr.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
    }
    let s = BSTR::try_from(v).ok()?.to_string();
    let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Decodes an unsigned EXIF RATIONAL from a WIC `PROPVARIANT` as `(numerator, denominator)`.
/// WIC stores EXIF RATIONAL in `VT_UI8` (low 32 bits = numerator, high 32 bits = denominator)
/// and SRATIONAL in `VT_I8`.
fn prop_rational(v: &PROPVARIANT) -> Option<(u32, u32)> {
    unsafe {
        let raw = v.as_raw();
        let vt = raw.Anonymous.Anonymous.vt;
        if vt == VT_UI8.0 {
            let bits = raw.Anonymous.Anonymous.Anonymous.uhVal;
            let num = (bits & 0xFFFF_FFFF) as u32;
            let den = (bits >> 32) as u32;
            return (den > 0).then_some((num, den));
        }
        if vt == VT_I8.0 {
            let bits = raw.Anonymous.Anonymous.Anonymous.hVal as u64;
            let num = (bits & 0xFFFF_FFFF) as u32 as i32;
            let den = (bits >> 32) as u32 as i32;
            if num >= 0 && den > 0 {
                return Some((num as u32, den as u32));
            }
            if num < 0 && den < 0 {
                return Some((num.unsigned_abs(), den.unsigned_abs()));
            }
            return None;
        }
        if vt == VT_UI2.0 {
            return Some((raw.Anonymous.Anonymous.Anonymous.uiVal as u32, 1));
        }
        if vt == VT_UI4.0 {
            return Some((raw.Anonymous.Anonymous.Anonymous.ulVal, 1));
        }
    }
    None
}

fn prop_f64(v: &PROPVARIANT) -> Option<f64> {
    if let Some((num, den)) = prop_rational(v) {
        return (den > 0).then_some(num as f64 / den as f64);
    }
    unsafe {
        let raw = v.as_raw();
        let vt = raw.Anonymous.Anonymous.vt;
        if vt == VT_R4.0 {
            let f = raw.Anonymous.Anonymous.Anonymous.fltVal as f64;
            return f.is_finite().then_some(f);
        }
        if vt == VT_R8.0 {
            let f = raw.Anonymous.Anonymous.Anonymous.dblVal;
            return f.is_finite().then_some(f);
        }
    }
    None
}

fn prop_u32(v: &PROPVARIANT) -> Option<u32> {
    unsafe {
        let raw = v.as_raw();
        let vt = raw.Anonymous.Anonymous.vt;
        if vt == VT_UI2.0 {
            return Some(raw.Anonymous.Anonymous.Anonymous.uiVal as u32);
        }
        if vt == VT_UI4.0 {
            return Some(raw.Anonymous.Anonymous.Anonymous.ulVal);
        }
        if vt == (VT_VECTOR.0 | VT_UI2.0) {
            let vec = raw.Anonymous.Anonymous.Anonymous.caui;
            if vec.cElems > 0 && !vec.pElems.is_null() {
                return Some(*vec.pElems as u32);
            }
        }
        if vt == (VT_VECTOR.0 | VT_UI4.0) {
            let vec = raw.Anonymous.Anonymous.Anonymous.caul;
            if vec.cElems > 0 && !vec.pElems.is_null() {
                return Some(*vec.pElems);
            }
        }
    }
    u32::try_from(v).ok().or_else(|| u16::try_from(v).ok().map(u32::from))
}

fn format_exif_datetime(raw: &str) -> String {
    let b = raw.as_bytes();
    if b.len() >= 10
        && b[4] == b':'
        && b[7] == b':'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        return format!("{}-{}-{}", &raw[0..4], &raw[5..7], &raw[8..]);
    }
    raw.to_string()
}

fn format_focal_length(mm: f64) -> Option<String> {
    if !mm.is_finite() || mm <= 0.0 {
        return None;
    }
    if (mm - mm.round()).abs() < 0.05 {
        Some(format!("{} mm", mm.round() as u32))
    } else {
        Some(format!("{mm:.1} mm"))
    }
}

fn format_aperture(fnum: f64) -> Option<String> {
    if !fnum.is_finite() || fnum <= 0.0 {
        return None;
    }
    if (fnum - fnum.round()).abs() < 0.05 {
        Some(format!("f/{}", fnum.round() as u32))
    } else {
        Some(format!("f/{fnum:.1}"))
    }
}

fn format_shutter(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    if secs >= 1.0 {
        if (secs - secs.round()).abs() < 0.05 {
            Some(format!("{} s", secs.round() as u32))
        } else {
            Some(format!("{secs:.1} s"))
        }
    } else if secs >= 0.3 {
        Some(format!("{secs:.1} s"))
    } else {
        let inv = (1.0 / secs).round().max(1.0) as u64;
        Some(format!("1/{inv} s"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exif_propvariant_decoders_and_formatters() {
        // VT_UI8 EXIF RATIONAL: low32 = numerator, high32 = denominator.
        let focal_pv = PROPVARIANT::from(((10u64) << 32) | 500u64);
        assert_eq!(prop_rational(&focal_pv), Some((500, 10)));
        assert_eq!(format_focal_length(prop_f64(&focal_pv).unwrap()).as_deref(), Some("50 mm"));

        let fnum_pv = PROPVARIANT::from(((10u64) << 32) | 18u64);
        assert_eq!(format_aperture(prop_f64(&fnum_pv).unwrap()).as_deref(), Some("f/1.8"));

        let fast_shutter = PROPVARIANT::from(((250u64) << 32) | 1u64);
        assert_eq!(format_shutter(prop_f64(&fast_shutter).unwrap()).as_deref(), Some("1/250 s"));

        let slow_shutter = PROPVARIANT::from(((2u64) << 32) | 1u64);
        assert_eq!(format_shutter(prop_f64(&slow_shutter).unwrap()).as_deref(), Some("0.5 s"));

        // Zero denominator rational must return None cleanly.
        let bad_rat = PROPVARIANT::from(100u64);
        assert_eq!(prop_rational(&bad_rat), None);
        assert_eq!(prop_f64(&bad_rat), None);

        // ISO via VT_UI2 and VT_UI4.
        assert_eq!(prop_u32(&PROPVARIANT::from(400u16)), Some(400));
        assert_eq!(prop_u32(&PROPVARIANT::from(6400u32)), Some(6400));

        // Strings and EXIF date normalization.
        assert_eq!(prop_string(&PROPVARIANT::from("  SONY  ")).as_deref(), Some("SONY"));
        assert_eq!(format_exif_datetime("2025:08:19 14:32:10"), "2025-08-19 14:32:10");
        assert_eq!(format_exif_datetime("2025-08-19"), "2025-08-19");
    }
}
