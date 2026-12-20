//! Native Windows 11 Shell & UWP file/folder icon resolver.
//!
//! Resolves real Windows system icons with full alpha transparency:
//! 1. For modern Windows 11 UWP/Store file associations (Notepad `.txt`/`.log`, Win11 Photos
//!    `.png`/`.jpg`/`.gif`, Media Player `.mp3`/`.mp4`, etc.), resolves `UserChoice` -> `ProgId`
//!    -> `DefaultIcon` / `ApplicationIcon` indirect `@{...}` MRT resource strings via
//!    `shlwapi.dll!SHLoadIndirectString` and decodes the native high-res PNG through WIC
//!    (`32bppPBGRA` + Fant downscaling).
//! 2. For folders and classic Win32 file associations (Office, PDF, ZIP, VS Code, etc.),
//!    extracts the native `HICON` via `SHGetImageList` (`SHIL_JUMBO` / `SHIL_EXTRALARGE` for
//!    large card icons, with legacy top-left stamp detection) and `SHGetFileInfoW`, converts
//!    to premultiplied 32-bit BGRA, and area-downscales cleanly to the exact target device
//!    pixel size so GDI `AlphaBlend` blits 1:1 without stretch blur or dark halos.
//! 3. When running inside a sandboxed AppContainer Viewer, queries the Helper's DecoderBroker
//!    over `SHELL_ICON_REQUEST` (anonymous `FILE_MAP_READ` shared memory section, zero disk
//!    writes) and caches results in process RAM.

use std::{
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use qlite::documents::{file_icons, Bitmap};
use windows::{
    core::{s, w, PCWSTR},
    Win32::{
        Foundation::{GENERIC_READ, HMODULE, HWND},
        Graphics::{
            Gdi::{
                DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
                BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
            },
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
                WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
                WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
            },
        },
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        System::{
            Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED},
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Registry::{
                RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CLASSES_ROOT,
                HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
            },
        },
        UI::{
            Controls::{IImageList, ILD_TRANSPARENT},
            Shell::{
                SHGetFileInfoW, SHGetImageList, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON,
                SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHIL_EXTRALARGE,
                SHIL_JUMBO,
            },
            WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO},
        },
    },
};

/// Upper bound on cached `(key, px)` entries in one process (~256 icons is < 1 MB RAM).
const MAX_CACHE: usize = 256;

static CACHE: Mutex<Option<HashMap<(String, i32), Option<Arc<Bitmap>>>>> = Mutex::new(None);

/// Entry point installed into `qlite::documents::file_icons` via `win::platform::install()`.
pub fn get_for_entry(name: &str, is_dir: bool, px: i32) -> Option<Arc<Bitmap>> {
    let px = px.clamp(16, 128);
    let key = file_icons::icon_key(name, is_dir);
    if let Some(hit) = cache_get(&key, px) {
        return hit;
    }
    // Both AppContainer and low-integrity sandboxed Viewers delegate to the medium-integrity
    // Helper broker so Windows Shell can load Click-to-Run Office icons (wordicon/xlicons/pptico)
    // and Store UWP MRT assets, while sharing one process-wide RAM cache across all Viewers.
    if super::container::active() || super::sandbox::active() {
        if let Some(broker) = super::decoder_broker::window() {
            let bmp = super::decoder_broker::request_shell_icon(broker, &key, px);
            cache_put(key, px, bmp.clone());
            return bmp;
        }
        if super::container::active() {
            return None;
        }
    }
    resolve_local(&key, px)
}

/// Resolves a native Windows icon directly in the current (unsandboxed / Helper) process,
/// with an in-memory LRU-bounded cache keyed by `(key, px)`.
pub fn resolve_local(key: &str, px: i32) -> Option<Arc<Bitmap>> {
    let px = px.clamp(16, 128);
    if !file_icons::is_valid_icon_key(key) {
        return None;
    }
    if let Some(hit) = cache_get(key, px) {
        return hit;
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let bmp = resolve_uncached(key, px);
    cache_put(key.to_string(), px, bmp.clone());
    bmp
}

fn cache_get(key: &str, px: i32) -> Option<Option<Arc<Bitmap>>> {
    let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .and_then(|map| map.get(&(key.to_string(), px)).cloned())
}

fn cache_put(key: String, px: i32, val: Option<Arc<Bitmap>>) {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= MAX_CACHE {
        map.clear();
    }
    map.insert((key, px), val);
}

fn resolve_uncached(key: &str, px: i32) -> Option<Arc<Bitmap>> {
    if key != "__dir__" && !key.is_empty() {
        if let Some(bmp) = resolve_uwp_indirect_icon(key, px) {
            return Some(bmp);
        }
    }
    resolve_shell_hicon(key, px)
}

// ---- Windows 11 UWP / Store MRT indirect icon resolution ----------------------------------

type ShLoadIndirectStringFn = unsafe extern "system" fn(
    psz_source: *const u16,
    psz_out_buf: *mut u16,
    cch_out_buf: u32,
    ppv_reserved: *mut *mut c_void,
) -> i32;

static SH_LOAD_INDIRECT: OnceLock<Option<ShLoadIndirectStringFn>> = OnceLock::new();

fn sh_load_indirect_string(src: &str) -> Option<String> {
    let func = (*SH_LOAD_INDIRECT.get_or_init(|| unsafe {
        let hmod: HMODULE = LoadLibraryW(w!("shlwapi.dll")).ok()?;
        let proc = GetProcAddress(hmod, s!("SHLoadIndirectString"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, ShLoadIndirectStringFn>(proc))
    }))?;
    let src_w: Vec<u16> = src.encode_utf16().chain(Some(0)).collect();
    let mut out = vec![0u16; 1024];
    let hr = unsafe { func(src_w.as_ptr(), out.as_mut_ptr(), out.len() as u32, std::ptr::null_mut()) };
    if hr < 0 {
        return None;
    }
    let len = out.iter().position(|&c| c == 0).unwrap_or(out.len());
    let s = String::from_utf16_lossy(&out[..len]).trim().trim_matches('"').to_string();
    (!s.is_empty()).then_some(s)
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn reg_read_string(root: HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    let sub_w: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
    let mut hkey = HKEY::default();
    let err = unsafe { RegOpenKeyExW(root, PCWSTR(sub_w.as_ptr()), 0, KEY_READ, &mut hkey) };
    if err.is_err() {
        return None;
    }
    let _guard = RegKeyGuard(hkey);

    let val_w: Option<Vec<u16>> = value_name.map(|n| n.encode_utf16().chain(Some(0)).collect());
    let val_ptr = val_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));

    let mut kind = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;
    let err = unsafe { RegQueryValueExW(hkey, val_ptr, None, Some(&mut kind), None, Some(&mut byte_len)) };
    if err.is_err() || byte_len < 2 || byte_len > 4096 {
        return None;
    }
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        return None;
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let mut read_len = (buf.len() * 2) as u32;
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            val_ptr,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut read_len),
        )
    };
    if err.is_err() {
        return None;
    }
    let units = (read_len as usize / 2).min(buf.len());
    let slice = &buf[..units];
    let trimmed = match slice.iter().position(|&c| c == 0) {
        Some(pos) => &slice[..pos],
        None => slice,
    };
    let text = String::from_utf16_lossy(trimmed).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn resolve_prog_id(ext: &str) -> Option<String> {
    let dot_ext = format!(".{ext}");
    // Windows 11 24H2+ UserChoiceLatest -> classic UserChoice -> HKCR\.ext default ProgId.
    let latest_path = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{dot_ext}\UserChoiceLatest\ProgId"
    );
    if let Some(prog) = reg_read_string(HKEY_CURRENT_USER, &latest_path, Some("ProgId")) {
        return Some(prog);
    }
    let uc_path = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{dot_ext}\UserChoice"
    );
    if let Some(prog) = reg_read_string(HKEY_CURRENT_USER, &uc_path, Some("ProgId")) {
        return Some(prog);
    }
    reg_read_string(HKEY_CLASSES_ROOT, &dot_ext, None)
}

fn resolve_uwp_indirect_icon(ext: &str, px: i32) -> Option<Arc<Bitmap>> {
    let mut prog = resolve_prog_id(ext)?;
    // Follow optional CurVer indirection once.
    if let Some(cur_ver) = reg_read_string(HKEY_CLASSES_ROOT, &format!(r"{prog}\CurVer"), None) {
        if !cur_ver.is_empty() {
            prog = cur_ver;
        }
    }

    // Check DefaultIcon first: if a non-UWP classic Win32 icon is registered, defer to
    // SHGetFileInfoW/SHGetImageList instead of overriding with ApplicationIcon.
    let icon_spec = if let Some(def_icon) = reg_read_string(HKEY_CLASSES_ROOT, &format!(r"{prog}\DefaultIcon"), None) {
        if !def_icon.starts_with("@{") {
            return None;
        }
        def_icon
    } else {
        let app_icon = reg_read_string(
            HKEY_CLASSES_ROOT,
            &format!(r"{prog}\Application"),
            Some("ApplicationIcon"),
        )?;
        if !app_icon.starts_with("@{") {
            return None;
        }
        app_icon
    };

    let resolved = sh_load_indirect_string(&icon_spec)?;
    let path = PathBuf::from(&resolved);
    if !path.is_file() {
        return None;
    }
    decode_wic_pbgra(&path, px)
}

fn decode_wic_pbgra(path: &Path, px: i32) -> Option<Arc<Bitmap>> {
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide_path.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut sw, mut sh) = (0u32, 0u32);
        frame.GetSize(&mut sw, &mut sh).ok()?;
        if sw == 0 || sh == 0 || sw > 2048 || sh > 2048 {
            return None;
        }

        let (tw, th) = fit_square(sw, sh, px as u32);
        let conv_in = factory.CreateFormatConverter().ok()?;
        conv_in
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;

        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&conv_in, tw, th, WICBitmapInterpolationModeFant)
            .ok()?;

        let conv_out = factory.CreateFormatConverter().ok()?;
        conv_out
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;

        let stride = tw.checked_mul(4)?;
        let mut scaled = vec![0u8; (stride as usize).checked_mul(th as usize)?];
        conv_out
            .CopyPixels(std::ptr::null(), stride, &mut scaled)
            .ok()?;
        clamp_premultiplied(&mut scaled);

        let bgrx = if tw == px as u32 && th == px as u32 {
            scaled
        } else {
            center_into_square(&scaled, tw as usize, th as usize, px as usize)
        };
        if !has_visible_pixels(&bgrx) {
            return None;
        }
        Some(Arc::new(Bitmap { alpha: true, width: px, height: px, bgrx }))
    }
}

fn fit_square(sw: u32, sh: u32, px: u32) -> (u32, u32) {
    if sw == sh {
        (px, px)
    } else if sw > sh {
        let h = ((sh as u64 * px as u64 + sw as u64 / 2) / sw as u64).clamp(1, px as u64) as u32;
        (px, h)
    } else {
        let w = ((sw as u64 * px as u64 + sh as u64 / 2) / sh as u64).clamp(1, px as u64) as u32;
        (w, px)
    }
}

fn center_into_square(src: &[u8], w: usize, h: usize, px: usize) -> Vec<u8> {
    let mut dst = vec![0u8; px * px * 4];
    let ox = (px.saturating_sub(w)) / 2;
    let oy = (px.saturating_sub(h)) / 2;
    let copy_w = w.min(px - ox);
    let copy_h = h.min(px - oy);
    for row in 0..copy_h {
        let s0 = row * w * 4;
        let d0 = ((oy + row) * px + ox) * 4;
        dst[d0..d0 + copy_w * 4].copy_from_slice(&src[s0..s0 + copy_w * 4]);
    }
    dst
}

// ---- Classic Shell HICON extraction (SHGetImageList + SHGetFileInfoW) ---------------------

struct IconGuard(HICON);

impl Drop for IconGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = ReleaseDC(HWND::default(), self.0);
            }
        }
    }
}

fn resolve_shell_hicon(key: &str, px: i32) -> Option<Arc<Bitmap>> {
    let (virtual_name, attrs) = if key == "__dir__" {
        ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY)
    } else if key.is_empty() {
        ("sample".to_string(), FILE_ATTRIBUTE_NORMAL)
    } else {
        (format!("sample.{key}"), FILE_ATTRIBUTE_NORMAL)
    };
    let name_w: Vec<u16> = virtual_name.encode_utf16().chain(Some(0)).collect();

    // For larger card icons (FileCard / PluginDoc), pull native 256px or 48px system image list
    // frames so 48px-96px previews stay razor sharp, guarding against tiny legacy icons stamped
    // in the top-left corner of SHIL_JUMBO/SHIL_EXTRALARGE canvases.
    if px > 32 {
        let mut shfi = SHFILEINFOW::default();
        let ok = unsafe {
            SHGetFileInfoW(
                PCWSTR(name_w.as_ptr()),
                attrs,
                Some(&mut shfi),
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
            )
        };
        if ok != 0 {
            let candidates: &[u32] = if px > 48 {
                &[SHIL_JUMBO, SHIL_EXTRALARGE]
            } else {
                &[SHIL_EXTRALARGE]
            };
            for &list_id in candidates {
                if let Some((sw, sh, raw)) = extract_image_list_icon(list_id, shfi.iIcon) {
                    if !is_tiny_top_left(&raw, sw, sh) {
                        let bgrx = resize_pbgra(&raw, sw, sh, px, px);
                        if has_visible_pixels(&bgrx) {
                            return Some(Arc::new(Bitmap { alpha: true, width: px, height: px, bgrx }));
                        }
                    }
                }
            }
        }
    }

    let size_flag = if px <= 16 { SHGFI_SMALLICON } else { SHGFI_LARGEICON };
    let mut shfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(name_w.as_ptr()),
            attrs,
            Some(&mut shfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | size_flag | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if ok == 0 || shfi.hIcon.is_invalid() {
        return None;
    }
    let (sw, sh, raw) = hicon_to_pbgra(shfi.hIcon)?;
    let bgrx = resize_pbgra(&raw, sw, sh, px, px);
    if !has_visible_pixels(&bgrx) {
        return None;
    }
    Some(Arc::new(Bitmap { alpha: true, width: px, height: px, bgrx }))
}

fn extract_image_list_icon(list_id: u32, sys_index: i32) -> Option<(i32, i32, Vec<u8>)> {
    let list: IImageList = unsafe { SHGetImageList(list_id as i32) }.ok()?;
    let hicon = unsafe { list.GetIcon(sys_index, ILD_TRANSPARENT.0) }.ok()?;
    if hicon.is_invalid() {
        return None;
    }
    hicon_to_pbgra(hicon)
}

fn hicon_to_pbgra(hicon: HICON) -> Option<(i32, i32, Vec<u8>)> {
    let _icon_guard = IconGuard(hicon);
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(hicon, &mut info) }.ok()?;
    let _color_guard = BitmapGuard(info.hbmColor);
    let _mask_guard = BitmapGuard(info.hbmMask);

    if info.hbmColor.is_invalid() {
        return None;
    }

    let mut bm = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(info.hbmColor.0),
            size_of::<BITMAP>() as i32,
            Some((&mut bm as *mut BITMAP).cast()),
        )
    };
    if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 || bm.bmWidth > 512 || bm.bmHeight > 512 {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight);
    let byte_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;

    let hdc = unsafe { GetDC(HWND::default()) };
    if hdc.is_invalid() {
        return None;
    }
    let _dc_guard = ScreenDcGuard(hdc);

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut pixels = vec![0u8; byte_len];
    let lines = unsafe {
        GetDIBits(
            hdc,
            info.hbmColor,
            0,
            h as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        return None;
    }

    let has_alpha = pixels.chunks_exact(4).any(|px| px[3] != 0);
    if has_alpha {
        premultiply_straight_bgra(&mut pixels);
    } else if !info.hbmMask.is_invalid() {
        let mut mask = vec![0u8; byte_len];
        let mut mask_bmi = bmi;
        let mlines = unsafe {
            GetDIBits(
                hdc,
                info.hbmMask,
                0,
                h as u32,
                Some(mask.as_mut_ptr().cast()),
                &mut mask_bmi,
                DIB_RGB_COLORS,
            )
        };
        if mlines != 0 {
            apply_mask_alpha(&mut pixels, &mask);
        } else {
            for px in pixels.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
    } else {
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    Some((w, h, pixels))
}

// ---- Premultiplied BGRA pixel utilities & area/bilinear resampling ------------------------

fn premultiply_straight_bgra(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
        }
    }
}

fn apply_mask_alpha(color: &mut [u8], mask: &[u8]) {
    for (c, m) in color.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
        if (m[0] | m[1] | m[2]) == 0 {
            c[3] = 255;
        } else {
            c[0] = 0;
            c[1] = 0;
            c[2] = 0;
            c[3] = 0;
        }
    }
}

fn clamp_premultiplied(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        let a = px[3];
        if px[0] > a {
            px[0] = a;
        }
        if px[1] > a {
            px[1] = a;
        }
        if px[2] > a {
            px[2] = a;
        }
    }
}

fn has_visible_pixels(buf: &[u8]) -> bool {
    buf.chunks_exact(4).any(|px| px[3] > 8)
}

/// Detects legacy 32px/48px icons stamped in the top-left corner of a 256px `SHIL_JUMBO`
/// (or 48px `SHIL_EXTRALARGE`) system image list canvas, as well as completely empty frames.
fn is_tiny_top_left(pbgra: &[u8], w: i32, h: i32) -> bool {
    let mut max_x = -1i32;
    let mut max_y = -1i32;
    let wu = w as usize;
    for y in 0..h {
        let row = y as usize * wu;
        for x in 0..w {
            if pbgra[(row + x as usize) * 4 + 3] > 8 {
                if x > max_x {
                    max_x = x;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }
    if max_x < 0 || max_y < 0 {
        return true;
    }
    w >= 48 && h >= 48 && max_x < (w * 2) / 3 && max_y < (h * 2) / 3
}

/// High-quality resampler operating strictly in premultiplied BGRA space (zero dark halo):
/// - Exact 2D area-box integration when downscaling (`dw <= sw && dh <= sh`).
/// - Bilinear interpolation when upscaling.
fn resize_pbgra(src: &[u8], sw: i32, sh: i32, dw: i32, dh: i32) -> Vec<u8> {
    if sw == dw && sh == dh {
        let mut out = src.to_vec();
        clamp_premultiplied(&mut out);
        return out;
    }
    let (sw_u, sh_u, dw_u, dh_u) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut dst = vec![0u8; dw_u * dh_u * 4];

    if dw <= sw && dh <= sh {
        let scale_x = sw as f32 / dw as f32;
        let scale_y = sh as f32 / dh as f32;
        for dy in 0..dh_u {
            let sy0 = dy as f32 * scale_y;
            let sy1 = (dy + 1) as f32 * scale_y;
            let iy0 = (sy0.floor() as usize).min(sh_u - 1);
            let iy1 = ((sy1.ceil() as usize).saturating_sub(1)).min(sh_u - 1);

            for dx in 0..dw_u {
                let sx0 = dx as f32 * scale_x;
                let sx1 = (dx + 1) as f32 * scale_x;
                let ix0 = (sx0.floor() as usize).min(sw_u - 1);
                let ix1 = ((sx1.ceil() as usize).saturating_sub(1)).min(sw_u - 1);

                let (mut sb, mut sg, mut sr, mut sa, mut wsum) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                for sy in iy0..=iy1 {
                    let wy = ((sy + 1) as f32).min(sy1) - (sy as f32).max(sy0);
                    if wy <= 0.0 {
                        continue;
                    }
                    let row_off = sy * sw_u;
                    for sx in ix0..=ix1 {
                        let wx = ((sx + 1) as f32).min(sx1) - (sx as f32).max(sx0);
                        if wx <= 0.0 {
                            continue;
                        }
                        let w = wx * wy;
                        let i = (row_off + sx) * 4;
                        sb += src[i] as f32 * w;
                        sg += src[i + 1] as f32 * w;
                        sr += src[i + 2] as f32 * w;
                        sa += src[i + 3] as f32 * w;
                        wsum += w;
                    }
                }
                if wsum > 0.0 {
                    let inv = 1.0 / wsum;
                    let a = (sa * inv).round().clamp(0.0, 255.0) as u8;
                    let di = (dy * dw_u + dx) * 4;
                    dst[di] = ((sb * inv).round().clamp(0.0, 255.0) as u8).min(a);
                    dst[di + 1] = ((sg * inv).round().clamp(0.0, 255.0) as u8).min(a);
                    dst[di + 2] = ((sr * inv).round().clamp(0.0, 255.0) as u8).min(a);
                    dst[di + 3] = a;
                }
            }
        }
        return dst;
    }

    // Bilinear path for upscaling or mixed dimensions.
    for dy in 0..dh_u {
        let fy = ((dy as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh_u - 1);
        let ty = fy - y0 as f32;
        for dx in 0..dw_u {
            let fx = ((dx as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw_u - 1);
            let tx = fx - x0 as f32;

            let i00 = (y0 * sw_u + x0) * 4;
            let i10 = (y0 * sw_u + x1) * 4;
            let i01 = (y1 * sw_u + x0) * 4;
            let i11 = (y1 * sw_u + x1) * 4;

            let w00 = (1.0 - tx) * (1.0 - ty);
            let w10 = tx * (1.0 - ty);
            let w01 = (1.0 - tx) * ty;
            let w11 = tx * ty;

            let a = (src[i00 + 3] as f32 * w00
                + src[i10 + 3] as f32 * w10
                + src[i01 + 3] as f32 * w01
                + src[i11 + 3] as f32 * w11)
                .round()
                .clamp(0.0, 255.0) as u8;
            let di = (dy * dw_u + dx) * 4;
            for c in 0..3 {
                let v = (src[i00 + c] as f32 * w00
                    + src[i10 + c] as f32 * w10
                    + src[i01 + c] as f32 * w01
                    + src[i11 + c] as f32 * w11)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst[di + c] = v.min(a);
            }
            dst[di + 3] = a;
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_and_area_downscale_preserve_invariants() {
        // 4x4 straight BGRA: left half opaque white, right half transparent red (must not bleed!).
        let mut src = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let i = (y * 4 + x) * 4;
                if x < 2 {
                    src[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                } else {
                    src[i..i + 4].copy_from_slice(&[0, 0, 255, 0]);
                }
            }
        }
        premultiply_straight_bgra(&mut src);
        // Transparent pixels must be zeroed after premultiplication.
        for y in 0..4 {
            for x in 2..4 {
                let i = (y * 4 + x) * 4;
                assert_eq!(&src[i..i + 4], &[0, 0, 0, 0]);
            }
        }

        let half = resize_pbgra(&src, 4, 4, 2, 2);
        assert_eq!(half.len(), 2 * 2 * 4);
        assert_eq!(&half[0..4], &[255, 255, 255, 255]);
        assert_eq!(&half[4..8], &[0, 0, 0, 0]);

        // Downscaling 4x4 -> 3x3 blends column 1..2 to ~50% premultiplied white (zero red leak).
        let third = resize_pbgra(&src, 4, 4, 3, 3);
        for px in third.chunks_exact(4) {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3], "premultiplied invariant broken: {px:?}");
            assert_eq!(px[0], px[1], "no color bleed expected: {px:?}");
            assert_eq!(px[1], px[2], "no color bleed expected: {px:?}");
        }
    }

    #[test]
    fn tiny_top_left_detector_catches_legacy_jumbo_stamps() {
        let mut jumbo = vec![0u8; 64 * 64 * 4];
        // Legacy 32x32 icon stamped in (0..32, 0..32) of 64x64 canvas.
        for y in 0..32 {
            for x in 0..32 {
                jumbo[(y * 64 + x) * 4 + 3] = 255;
            }
        }
        assert!(is_tiny_top_left(&jumbo, 64, 64));

        // Full 64x64 icon spanning to (56, 56) passes.
        jumbo[(56 * 64 + 56) * 4 + 3] = 255;
        assert!(!is_tiny_top_left(&jumbo, 64, 64));
    }

    #[test]
    fn resolve_local_returns_valid_windows_native_icons() {
        for (key, px) in [
            ("__dir__", 20),
            ("__dir__", 60),
            ("txt", 25),
            ("png", 25),
            ("docx", 25),
            ("pdf", 25),
            ("zip", 25),
            ("", 25),
        ] {
            let bmp = resolve_local(key, px).unwrap_or_else(|| panic!("expected native icon for key={key:?} px={px}"));
            assert!(bmp.alpha);
            assert_eq!(bmp.width, px);
            assert_eq!(bmp.height, px);
            assert_eq!(bmp.bgrx.len(), (px * px * 4) as usize);
            assert!(has_visible_pixels(&bmp.bgrx), "icon for key={key:?} px={px} was blank");
            for pixel in bmp.bgrx.chunks_exact(4) {
                assert!(
                    pixel[0] <= pixel[3] && pixel[1] <= pixel[3] && pixel[2] <= pixel[3],
                    "non-premultiplied pixel {pixel:?} in key={key:?}"
                );
            }
        }
    }
}
