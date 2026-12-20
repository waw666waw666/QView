//! WebP pictures, decoded here in Rust rather than by Windows Imaging Component.
//!
//! WIC reads WebP only through the WebP Image Extension from the Microsoft Store, which a
//! shared host may not have and which a sandboxed Viewer was seen failing to start
//! ("component initialization has failed"). Decoding it ourselves needs neither, and keeps
//! a file made to attack that codec away from it.
//!
//! The picture is decoded whole (WebP has no way to decode a part or a smaller size) and
//! then shrunk to the window: the full-size pixels live only while that happens, unless the
//! picture is zoomed past the window, when they are kept for the tiles.

use std::{
    io::{BufRead, BufReader, Cursor, Seek},
    path::{Path, PathBuf},
};

use image_webp::WebPDecoder;

use super::{
    image::{composite, fit_within, Source},
    Bitmap, Color, Rect, Size,
};

/// Largest picture decoded: 64 megapixels is 256 MB of pixels, a quarter of the Viewer's
/// memory cap. WebP allows 16383 x 16383 (1 GB), which would end the Viewer instead.
const MAX_PIXELS: u64 = 64 * 1024 * 1024;

/// Largest animated WebP canvas decoded (16 MP, matching GIF's animation safety cap while
/// keeping static WebP at [`MAX_PIXELS`]).
const MAX_ANIM_PIXELS: u64 = 16_000_000;

/// Maximum animated WebP frames exposed for playback, matching GIF's cap.
const MAX_ANIM_FRAMES: usize = 600;

/// Whether a picture starting with `header` (12 bytes are enough) is a WebP.
pub fn is_webp(header: &[u8]) -> bool {
    header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP"
}

/// Decodes a WebP picture held in memory (an email's or document's) to fit inside `max`,
/// transparency over `bg`.
pub fn decode_bytes(bytes: &[u8], max: Size, bg: Color) -> Result<Bitmap, String> {
    let full = Pixels::decode(Cursor::new(bytes))?;
    Ok(full.shrunk(fit_within(full.size(), max), bg))
}

struct WebpAnim {
    decoder: WebPDecoder<BufReader<crate::documents::file_access::Opened>>,
    frames: usize,
    current_frame: Option<usize>,
    current_delay: u32,
    /// Persistent scratch buffer reused by `WebPDecoder::read_frame` (zero per-frame allocation).
    raw_buf: Vec<u8>,
    /// Persistent premultiplied BGRA buffer of the decoded frame (zero per-frame allocation).
    pbgra_buf: Vec<u8>,
    width: usize,
    height: usize,
}

/// A WebP file, opened for decoding at any size.
pub struct Webp {
    path: PathBuf,
    size: Size,
    /// The full-size picture, kept once it is shown larger than the window.
    full: Option<Pixels>,
    /// Present for animated WebP files (`is_animated() && num_frames() > 1`).
    anim: Option<WebpAnim>,
}

impl Webp {
    /// Reads the file's header only.
    pub fn open(path: &Path) -> Result<Self, String> {
        let decoder = WebPDecoder::new(BufReader::new(crate::documents::file_access::open(path).map_err(|e| e.to_string())?)).map_err(unreadable)?;
        let (w, h) = decoder.dimensions();
        let size = Size { width: w as i32, height: h as i32 };
        let anim = if decoder.is_animated() && decoder.num_frames() > 1 && (w as u64).saturating_mul(h as u64) <= MAX_ANIM_PIXELS {
            let frames = (decoder.num_frames() as usize).min(MAX_ANIM_FRAMES);
            Some(WebpAnim {
                decoder,
                frames,
                current_frame: None,
                current_delay: 100,
                raw_buf: Vec::new(),
                pbgra_buf: Vec::new(),
                width: 0,
                height: 0,
            })
        } else {
            None
        };
        Ok(Webp { path: path.to_path_buf(), size, full: None, anim })
    }

    fn decode_full(&self) -> Result<Pixels, String> {
        Pixels::decode(BufReader::new(crate::documents::file_access::open(&self.path).map_err(|e| e.to_string())?))
    }
}

impl Source for Webp {
    fn size(&self) -> Size {
        self.size
    }

    fn anim_frames(&self) -> usize {
        self.anim.as_ref().map_or(1, |a| a.frames)
    }

    fn anim_label(&self) -> &'static str {
        "WebP"
    }

    fn anim_frame(&mut self, index: usize, max: Size, bg: Color, alpha: bool) -> Result<(Bitmap, u32), String> {
        let Some(anim) = self.anim.as_mut() else {
            let b = if alpha { self.decode_alpha(max, bg)? } else { self.decode(max, bg)? };
            return Ok((b, 100));
        };
        let target_idx = index % anim.frames;
        if anim.current_frame != Some(target_idx) || anim.pbgra_buf.is_empty() {
            if anim.current_frame.is_none() || anim.current_frame.is_some_and(|c| c > target_idx) {
                anim.decoder.reset_animation();
                anim.current_frame = None;
            }
            let start = anim.current_frame.map_or(0, |c| c + 1);
            let (w, h) = anim.decoder.dimensions();
            if (w as u64).saturating_mul(h as u64) > MAX_ANIM_PIXELS {
                return Err(format!("This WebP picture is too large to preview ({w} x {h})"));
            }
            let has_alpha = anim.decoder.has_alpha();
            let used = anim.decoder.output_buffer_size().ok_or("This WebP picture is too large to preview")?;
            if (used as u64) > MAX_ANIM_PIXELS.saturating_mul(4) {
                return Err(format!("This WebP picture is too large to preview ({w} x {h})"));
            }
            if anim.raw_buf.len() != used {
                anim.raw_buf.resize(used, 0);
            }
            for f in start..=target_idx {
                let delay_ms = match anim.decoder.read_frame(&mut anim.raw_buf) {
                    Ok(d) => d,
                    Err(image_webp::DecodingError::NoMoreFrames) => {
                        anim.decoder.reset_animation();
                        anim.decoder.read_frame(&mut anim.raw_buf).map_err(unreadable)?
                    }
                    Err(e) => return Err(unreadable(e)),
                };
                if f == target_idx {
                    let delay = if delay_ms < 11 { 100 } else { delay_ms };
                    fill_pbgra_from_raw(&mut anim.pbgra_buf, w as usize, h as usize, has_alpha, &anim.raw_buf);
                    anim.width = w as usize;
                    anim.height = h as usize;
                    anim.current_delay = delay;
                    anim.current_frame = Some(target_idx);
                }
            }
        }
        let target = fit_within(self.size, max);
        let pbgra = if target == self.size {
            anim.pbgra_buf.clone()
        } else {
            let all = Rect::new(0, 0, target.width, target.height);
            resample_pbgra(&anim.pbgra_buf, anim.width, anim.height, target, all)
        };
        let bmp = if alpha {
            Bitmap { alpha: true, width: target.width, height: target.height, bgrx: pbgra }
        } else {
            composite(target.width, target.height, pbgra, bg)
        };
        Ok((bmp, anim.current_delay))
    }

    fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
        let target = fit_within(self.size, max);
        match &self.full {
            Some(full) => Ok(full.shrunk(target, bg)),
            None => Ok(self.decode_full()?.shrunk(target, bg)),
        }
    }

    fn decode_alpha(&mut self, max: Size, _bg: Color) -> Result<Bitmap, String> {
        let target = fit_within(self.size, max);
        let all = Rect::new(0, 0, target.width, target.height);
        let bgrx = match &self.full {
            Some(full) => full.resample(target, all),
            None => self.decode_full()?.resample(target, all),
        };
        Ok(Bitmap { alpha: true, width: target.width, height: target.height, bgrx })
    }

    fn render_page(&mut self, index: usize, full: Size, src: Rect, bg: Color) -> Result<Bitmap, String> {
        if index != 0 {
            return Err("This image has one page".to_string());
        }
        if self.full.is_none() {
            self.full = Some(self.decode_full()?);
        }
        let pixels = self.full.as_ref().expect("set above");
        Ok(composite(src.w, src.h, pixels.resample(full, src), bg))
    }

    fn render_page_alpha(&mut self, index: usize, full: Size, src: Rect, _bg: Color) -> Result<Bitmap, String> {
        if index != 0 {
            return Err("This image has one page".to_string());
        }
        if self.full.is_none() {
            self.full = Some(self.decode_full()?);
        }
        let pixels = self.full.as_ref().expect("set above");
        Ok(Bitmap { alpha: true, width: src.w, height: src.h, bgrx: pixels.resample(full, src) })
    }
}

fn unreadable(e: image_webp::DecodingError) -> String {
    format!("Cannot read this WebP picture: {e}")
}

/// A decoded picture: premultiplied BGRA, top-down rows.
struct Pixels {
    width: usize,
    height: usize,
    pbgra: Vec<u8>,
}

impl Pixels {
    fn decode<R: BufRead + Seek>(r: R) -> Result<Self, String> {
        let mut decoder = WebPDecoder::new(r).map_err(unreadable)?;
        let (w, h) = decoder.dimensions();
        if w as u64 * h as u64 > MAX_PIXELS {
            return Err(format!("This WebP picture is too large to preview ({w} x {h})"));
        }
        let (width, height) = (w as usize, h as usize);
        let alpha = decoder.has_alpha();
        let used = decoder.output_buffer_size().ok_or("This WebP picture is too large to preview")?;
        // One buffer for both steps: RGB(A) decoded into its start, then spread to BGRA.
        let mut pbgra = vec![0u8; width * height * 4];
        decoder.read_image(&mut pbgra[..used]).map_err(unreadable)?;
        if alpha {
            for px in pbgra.chunks_exact_mut(4) {
                let a = px[3] as u32;
                let (r, g, b) = (px[0] as u32, px[1] as u32, px[2] as u32);
                px[0] = ((b * a + 127) / 255) as u8;
                px[1] = ((g * a + 127) / 255) as u8;
                px[2] = ((r * a + 127) / 255) as u8;
            }
        } else {
            // Back to front, so no pixel is overwritten before it is read.
            for i in (0..width * height).rev() {
                let (r, g, b) = (pbgra[i * 3], pbgra[i * 3 + 1], pbgra[i * 3 + 2]);
                pbgra[i * 4..i * 4 + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        Ok(Pixels { width, height, pbgra })
    }

    fn size(&self) -> Size {
        Size { width: self.width as i32, height: self.height as i32 }
    }

    /// The whole picture at `target` size, transparency over `bg`.
    fn shrunk(&self, target: Size, bg: Color) -> Bitmap {
        let all = Rect::new(0, 0, target.width, target.height);
        composite(target.width, target.height, self.resample(target, all), bg)
    }

    /// The part `rect` of this picture drawn at `full` size, premultiplied BGRA. Shrinking
    /// averages the source pixels each output pixel covers; enlarging blends the nearest two
    /// in each direction.
    fn resample(&self, full: Size, rect: Rect) -> Vec<u8> {
        resample_pbgra(&self.pbgra, self.width, self.height, full, rect)
    }
}

/// Converts decoded RGB or RGBA bytes into premultiplied BGRA inside `pbgra_buf`, reusing its
/// existing allocation whenever the frame dimensions stay unchanged.
fn fill_pbgra_from_raw(pbgra_buf: &mut Vec<u8>, width: usize, height: usize, alpha: bool, raw: &[u8]) {
    let needed = width * height * 4;
    if pbgra_buf.len() != needed {
        pbgra_buf.resize(needed, 0);
    }
    if alpha {
        for (dst, src) in pbgra_buf.chunks_exact_mut(4).zip(raw.chunks_exact(4)) {
            let a = src[3] as u32;
            let (r, g, b) = (src[0] as u32, src[1] as u32, src[2] as u32);
            dst[0] = ((b * a + 127) / 255) as u8;
            dst[1] = ((g * a + 127) / 255) as u8;
            dst[2] = ((r * a + 127) / 255) as u8;
            dst[3] = src[3];
        }
    } else {
        for (dst, src) in pbgra_buf.chunks_exact_mut(4).zip(raw.chunks_exact(3)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
    }
}

/// Resamples `rect` of a `width` x `height` premultiplied BGRA buffer drawn at `full` size.
fn resample_pbgra(pbgra: &[u8], width: usize, height: usize, full: Size, rect: Rect) -> Vec<u8> {
    let (out_w, out_h) = (rect.w.max(0) as usize, rect.h.max(0) as usize);
    let mut out = vec![0u8; out_w * out_h * 4];
    if out_w == 0 || out_h == 0 || width == 0 || height == 0 {
        return out;
    }
    let xs = weights(rect.x, out_w, full.width, width);
    let ys = weights(rect.y, out_h, full.height, height);
    // The source columns the output needs.
    let x_lo = xs.iter().map(|w| w.0).min().unwrap_or(0);
    let x_hi = xs.iter().map(|w| w.0 + w.1.len()).max().unwrap_or(0);
    let mut row = vec![0f32; (x_hi - x_lo) * 4];
    for (oy, (y0, wy)) in ys.iter().enumerate() {
        // The source rows under this output row, blended into one.
        row.fill(0.0);
        for (k, &w) in wy.iter().enumerate() {
            let line = &pbgra[(y0 + k) * width * 4..][x_lo * 4..x_hi * 4];
            for (acc, &v) in row.iter_mut().zip(line) {
                *acc += v as f32 * w;
            }
        }
        let dst = &mut out[oy * out_w * 4..(oy + 1) * out_w * 4];
        for (px, (x0, wx)) in dst.chunks_exact_mut(4).zip(&xs) {
            let mut sum = [0f32; 4];
            for (k, &w) in wx.iter().enumerate() {
                let at = (x0 - x_lo + k) * 4;
                for c in 0..4 {
                    sum[c] += row[at + c] * w;
                }
            }
            for c in 0..4 {
                px[c] = sum[c].round().clamp(0.0, 255.0) as u8;
            }
            // Premultiplied BGRA invariant for GDI AlphaBlend: channels must never exceed alpha.
            let a = px[3];
            for c in 0..3 {
                px[c] = px[c].min(a);
            }
        }
    }
    out
}

/// For output pixels `start..start + n` of a line `full` long, drawn from a source line
/// `len` long: the first source pixel each reads and the weights of it and those after it.
fn weights(start: i32, n: usize, full: i32, len: usize) -> Vec<(usize, Vec<f32>)> {
    let full = full.max(1) as f64;
    let step = len as f64 / full; // source pixels per output pixel
    (0..n)
        .map(|i| {
            let d = (start as f64 + i as f64).clamp(0.0, full - 1.0);
            if step > 1.0 {
                let (a, b) = (d * step, ((d + 1.0) * step).min(len as f64));
                let first = (a.floor() as usize).min(len - 1);
                let last = (b.ceil() as usize).clamp(first + 1, len);
                let w = (first..last)
                    .map(|s| ((s as f64 + 1.0).min(b) - (s as f64).max(a)).max(0.0) / (b - a))
                    .map(|w| w as f32)
                    .collect();
                (first, w)
            } else {
                let c = ((d + 0.5) * step - 0.5).clamp(0.0, (len - 1) as f64);
                let first = (c.floor() as usize).min(len - 1);
                let t = (c - first as f64) as f32;
                if first + 1 < len && t > 0.0 {
                    (first, vec![1.0 - t, t])
                } else {
                    (first, vec![1.0])
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: usize, height: usize, bgra: [u8; 4]) -> Pixels {
        Pixels { width, height, pbgra: bgra.repeat(width * height) }
    }

    #[test]
    fn webp_is_known_by_its_header() {
        assert!(is_webp(b"RIFF\x10\0\0\0WEBPVP8 "));
        assert!(!is_webp(b"RIFF\x10\0\0\0WAVEfmt "));
        assert!(!is_webp(b"RIFF"));
    }

    #[test]
    fn weights_sum_to_one() {
        for (n, full, len) in [(7, 7, 20), (20, 20, 7), (1, 1, 5000), (300, 300, 299), (13, 13, 13)] {
            for (first, w) in weights(0, n, full, len) {
                let sum: f32 = w.iter().sum();
                assert!((sum - 1.0).abs() < 1e-4, "n={n} len={len} sum={sum}");
                assert!(first + w.len() <= len);
            }
        }
    }

    #[test]
    fn shrinking_averages_what_each_pixel_covers() {
        // Left half black, right half white, shrunk 4 to 2 wide: one black, one white.
        let mut p = solid(4, 2, [0, 0, 0, 255]);
        for y in 0..2 {
            for x in 2..4 {
                p.pbgra[(y * 4 + x) * 4..][..3].copy_from_slice(&[255, 255, 255]);
            }
        }
        let out = p.resample(Size { width: 2, height: 1 }, Rect::new(0, 0, 2, 1));
        assert_eq!(out, vec![0, 0, 0, 255, 255, 255, 255, 255]);
        // Shrunk to one pixel: mid grey.
        let out = p.resample(Size { width: 1, height: 1 }, Rect::new(0, 0, 1, 1));
        assert_eq!(&out[..4], &[128, 128, 128, 255]);
    }

    #[test]
    fn a_part_of_an_enlarged_picture_is_that_part() {
        let p = solid(10, 10, [10, 20, 30, 255]);
        let out = p.resample(Size { width: 40, height: 40 }, Rect::new(30, 30, 5, 5));
        assert_eq!(out.len(), 5 * 5 * 4);
        assert!(out.chunks_exact(4).all(|px| px == [10, 20, 30, 255]));
    }

    #[test]
    fn see_through_pixels_are_laid_over_the_background() {
        let p = solid(2, 2, [0, 0, 0, 0]);
        let b = p.shrunk(Size { width: 2, height: 2 }, Color::WHITE);
        assert!(b.bgrx.chunks_exact(4).all(|px| px[..3] == [255, 255, 255]));
    }

    /// A lossless WebP of `rgba` pixels, made by the crate's own encoder.
    fn encoded(width: u32, height: u32, rgba: &[u8], alpha: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let kind = if alpha { image_webp::ColorType::Rgba8 } else { image_webp::ColorType::Rgb8 };
        image_webp::WebPEncoder::new(&mut out).encode(rgba, width, height, kind).unwrap();
        out
    }

    #[test]
    fn decodes_a_real_webp() {
        // Red, green / blue, white: shown at its own size, as BGRx.
        let rgb = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let file = encoded(2, 2, &rgb, false);
        assert!(is_webp(&file));
        let b = decode_bytes(&file, Size { width: 100, height: 100 }, Color::WHITE).unwrap();
        assert_eq!((b.width, b.height), (2, 2));
        let px: Vec<[u8; 3]> = b.bgrx.chunks_exact(4).map(|p| [p[0], p[1], p[2]]).collect();
        assert_eq!(px, vec![[0, 0, 255], [0, 255, 0], [255, 0, 0], [255, 255, 255]]);
    }

    #[test]
    fn decodes_a_see_through_webp_over_the_background() {
        // Half see-through red over white is pink; fully see-through is the background.
        let rgba = [255, 0, 0, 128, 0, 0, 0, 0];
        let file = encoded(2, 1, &rgba, true);
        let b = decode_bytes(&file, Size { width: 10, height: 10 }, Color::WHITE).unwrap();
        assert_eq!(&b.bgrx[..3], &[127, 127, 255]);
        assert_eq!(&b.bgrx[4..7], &[255, 255, 255]);
    }

    #[test]
    fn rejects_what_is_not_webp() {
        assert!(decode_bytes(b"RIFF\x04\0\0\0WEBPjunkjunkjunk", Size { width: 10, height: 10 }, Color::WHITE).is_err());
        assert!(decode_bytes(b"", Size { width: 10, height: 10 }, Color::WHITE).is_err());
    }

    #[test]
    fn decode_alpha_keeps_premultiplied_transparency() {
        let rgba = [255, 0, 0, 128, 0, 0, 0, 0];
        let file = encoded(2, 1, &rgba, true);
        let dir = std::env::temp_dir().join(format!("qlite-webp-alpha-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("alpha.webp");
        std::fs::write(&path, &file).unwrap();
        let mut w = Webp::open(&path).unwrap();
        let b = w.decode_alpha(Size { width: 10, height: 10 }, Color::WHITE).unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        assert!(b.alpha);
        assert_eq!((b.width, b.height), (2, 1));
        assert_eq!(&b.bgrx[0..4], &[0, 0, 128, 128]);
        assert_eq!(&b.bgrx[4..8], &[0, 0, 0, 0]);
    }

    /// Wraps two encoded lossless WebP frames into an animated WebP container.
    fn encoded_animated(width: u32, height: u32, frames: &[(&[u8], u32)]) -> Vec<u8> {
        let mut body = Vec::new();
        // VP8X chunk: flags = alpha (0x10) | animation (0x02).
        body.extend_from_slice(b"VP8X");
        body.extend_from_slice(&10u32.to_le_bytes());
        body.push(0x12);
        body.extend_from_slice(&[0, 0, 0]);
        let w1 = width - 1;
        let h1 = height - 1;
        body.extend_from_slice(&[w1 as u8, (w1 >> 8) as u8, (w1 >> 16) as u8]);
        body.extend_from_slice(&[h1 as u8, (h1 >> 8) as u8, (h1 >> 16) as u8]);
        // ANIM chunk: bgra=[0,0,0,0], loop_count=0 (forever).
        body.extend_from_slice(b"ANIM");
        body.extend_from_slice(&6u32.to_le_bytes());
        body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        for &(rgba, delay_ms) in frames {
            let single = encoded(width, height, rgba, true);
            // Single-frame lossless WebP starts with 12-byte RIFF/WEBP header followed by VP8L chunk.
            let vp8l_chunk = &single[12..];
            let mut anmf = Vec::with_capacity(16 + vp8l_chunk.len());
            anmf.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // x=0, y=0
            anmf.extend_from_slice(&[w1 as u8, (w1 >> 8) as u8, (w1 >> 16) as u8]);
            anmf.extend_from_slice(&[h1 as u8, (h1 >> 8) as u8, (h1 >> 16) as u8]);
            anmf.extend_from_slice(&[delay_ms as u8, (delay_ms >> 8) as u8, (delay_ms >> 16) as u8]);
            anmf.push(0x03); // no alpha blend + dispose to background
            anmf.extend_from_slice(vp8l_chunk);
            if anmf.len() % 2 == 1 {
                anmf.push(0);
            }
            body.extend_from_slice(b"ANMF");
            body.extend_from_slice(&(anmf.len() as u32).to_le_bytes());
            body.extend_from_slice(&anmf);
        }
        let mut out = Vec::with_capacity(12 + body.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn decodes_animated_webp_frames_and_delays() {
        // 8x8 with varied pixels so VP8L payload > 16 bytes -> ANMF chunk size >= 32 bytes.
        let mut frame0 = Vec::with_capacity(64 * 4);
        let mut frame1 = Vec::with_capacity(64 * 4);
        for i in 0..64u8 {
            if i == 0 {
                frame0.extend_from_slice(&[255, 0, 0, 255]);
                frame1.extend_from_slice(&[0, 255, 0, 128]);
            } else {
                frame0.extend_from_slice(&[255 - i, i.wrapping_mul(3), i.wrapping_mul(7), 255]);
                frame1.extend_from_slice(&[i.wrapping_mul(5), 255 - i, i.wrapping_mul(11), 128]);
            }
        }
        let file = encoded_animated(8, 8, &[(&frame0, 80), (&frame1, 120)]);
        let dir = std::env::temp_dir().join(format!("qlite-webp-anim-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("anim.webp");
        std::fs::write(&path, &file).unwrap();

        {
            let mut w = Webp::open(&path).unwrap();
            assert_eq!(w.anim_frames(), 2);
            assert_eq!(w.anim_label(), "WebP");

            let (f0, d0) = w.anim_frame(0, Size { width: 100, height: 100 }, Color::WHITE, false).unwrap();
            assert_eq!(d0, 80);
            assert_eq!((f0.width, f0.height), (8, 8));
            assert_eq!(&f0.bgrx[0..3], &[0, 0, 255]);
            let (raw_ptr0, pbgra_ptr0) = {
                let anim = w.anim.as_ref().unwrap();
                (anim.raw_buf.as_ptr(), anim.pbgra_buf.as_ptr())
            };

            let (f1, d1) = w.anim_frame(1, Size { width: 100, height: 100 }, Color::WHITE, true).unwrap();
            assert_eq!(d1, 120);
            assert!(f1.alpha);
            assert_eq!(&f1.bgrx[0..4], &[0, 128, 0, 128]);
            {
                let anim = w.anim.as_ref().unwrap();
                assert_eq!(anim.raw_buf.as_ptr(), raw_ptr0, "raw_buf must be reused without reallocating");
                assert_eq!(anim.pbgra_buf.as_ptr(), pbgra_ptr0, "pbgra_buf must be reused without reallocating");
            }

            // Rewind to frame 0 and downscale cleanly.
            let (f0_again, d0_again) = w.anim_frame(0, Size { width: 4, height: 4 }, Color::WHITE, false).unwrap();
            assert_eq!(d0_again, 80);
            assert_eq!((f0_again.width, f0_again.height), (4, 4));
        }

        assert_eq!(MAX_ANIM_PIXELS, 16_000_000);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
