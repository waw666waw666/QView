//! Native Windows 11 offline OCR engine backed by `Windows.Media.Ocr`.
//!
//! Reads image bytes into an in-memory WinRT stream (capped at 32 MiB) to avoid file locking
//! and WinRT storage-broker path issues, decodes via `BitmapDecoder` into `Bgra8`
//! `Premultiplied` `SoftwareBitmap` clamped to `OcrEngine::MaxImageDimension()`, runs
//! `OcrEngine::RecognizeAsync` on an MTA thread, and joins words cleanly without inserting
//! bogus spaces between CJK characters.

use std::{
    ffi::c_void,
    io::Read,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
};

use windows::{
    core::{IInspectable_Vtbl, IUnknown, Interface, HRESULT, HSTRING},
    Globalization::Language,
    Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapRotation,
        BitmapTransform, ColorManagementMode, ExifOrientationMode, SoftwareBitmap,
    },
    Media::Ocr::{OcrEngine, OcrLine, OcrResult, OcrWord},
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream},
    Win32::{
        Foundation::{HANDLE, RPC_E_CHANGED_MODE},
        Storage::FileSystem::{
            GetFileType, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
        },
        System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
    },
};

/// Upper bound for image bytes loaded into memory for OCR (32 MiB).
const MAX_OCR_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// Hard pre-decode pixel bounds to block decompression bombs.
const MAX_OCR_PIXEL_DIM: u32 = 16_384;
const MAX_OCR_PIXEL_AREA: u64 = 100_000_000;
/// Upper bound on WinRT IVectorView item counts before allocating vectors.
const MAX_OCR_VECTOR_ITEMS: u32 = 65_536;

fn dimensions_allowed(w: u32, h: u32) -> bool {
    w > 0
        && h > 0
        && w <= MAX_OCR_PIXEL_DIM
        && h <= MAX_OCR_PIXEL_DIM
        && (w as u64).saturating_mul(h as u64) <= MAX_OCR_PIXEL_AREA
}

/// Runs offline Windows OCR on the image file at `path` with no extra rotation.
#[allow(dead_code)]
pub fn recognize_path(path: &Path) -> Result<String, String> {
    recognize_path_rotated(path, 0)
}

/// Runs offline Windows OCR on the image file at `path`, applying `rotate_steps & 3`
/// clockwise 90-degree rotations in WIC before recognition.
///
/// - Opens `path` once with `FILE_FLAG_OPEN_REPARSE_POINT`, verifying disk file type and
///   non-reparse attributes, and caps the read via `Read::take` to eliminate file-size TOCTOU.
/// - Returns `Ok(String::new())` when decoding and OCR succeed but no text is detected.
/// - Returns a concise Chinese error message when the file is unreadable, oversized,
///   unsupported, or no Windows OCR language pack is installed.
pub fn recognize_path_rotated(path: &Path, rotate_steps: u8) -> Result<String, String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(|e| format!("无法读取图片文件: {e}"))?;
    if unsafe { GetFileType(HANDLE(file.as_raw_handle())) } != FILE_TYPE_DISK {
        return Err("图片路径不是普通磁盘文件".to_string());
    }
    let meta = file.metadata().map_err(|e| format!("无法读取图片信息: {e}"))?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 || !meta.is_file() {
        return Err("图片文件为非普通文件或重解析点，无法识别".to_string());
    }
    if meta.len() == 0 {
        return Err("图片文件为空".to_string());
    }
    if meta.len() > MAX_OCR_IMAGE_BYTES {
        return Err("图片体积超过 32 MB，暂不支持文字识别".to_string());
    }

    let mut bytes = Vec::with_capacity(meta.len().min(MAX_OCR_IMAGE_BYTES) as usize);
    file.take(MAX_OCR_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取图片失败: {e}"))?;
    if bytes.is_empty() {
        return Err("图片文件为空".to_string());
    }
    if bytes.len() as u64 > MAX_OCR_IMAGE_BYTES {
        return Err("图片体积超过 32 MB，暂不支持文字识别".to_string());
    }

    let rot = rotate_steps & 3;
    run_in_mta(move || recognize_bytes_mta(&bytes, rot))
}

struct CoUninitGuard;

impl Drop for CoUninitGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// Ensures `f` executes on a COM Multithreaded Apartment (MTA) thread so WinRT
/// `IAsyncOperation::get()` never deadlocks when called from a UI STA thread.
fn run_in_mta<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr == RPC_E_CHANGED_MODE {
        let handle = std::thread::Builder::new()
            .name("qview-ocr".to_string())
            .spawn(move || {
                let worker_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let _guard = worker_hr.is_ok().then_some(CoUninitGuard);
                if worker_hr.is_err() && worker_hr != RPC_E_CHANGED_MODE {
                    return Err(format!("初始化 Windows COM 失败 (0x{:08X})", worker_hr.0 as u32));
                }
                f()
            })
            .map_err(|e| format!("启动文字识别线程失败: {e}"))?;
        return handle.join().map_err(|_| "文字识别线程异常中断".to_string())?;
    }
    if hr.is_err() {
        return Err(format!("初始化 Windows COM 失败 (0x{:08X})", hr.0 as u32));
    }
    let _guard = CoUninitGuard;
    f()
}

fn recognize_bytes_mta(bytes: &[u8], rotate_steps: u8) -> Result<String, String> {
    let engine = create_ocr_engine()?;

    let stream = InMemoryRandomAccessStream::new().map_err(|e| format!("创建内存流失败: {}", e.message()))?;
    {
        let out_stream = stream
            .GetOutputStreamAt(0)
            .map_err(|e| format!("打开内存输出流失败: {}", e.message()))?;
        let writer = DataWriter::CreateDataWriter(&out_stream)
            .map_err(|e| format!("创建数据写入器失败: {}", e.message()))?;
        writer
            .WriteBytes(bytes)
            .map_err(|e| format!("写入图片数据失败: {}", e.message()))?;
        let _ = writer
            .StoreAsync()
            .map_err(|e| format!("提交图片数据失败: {}", e.message()))?
            .get()
            .map_err(|e| format!("提交图片数据失败: {}", e.message()))?;
        let _ = writer
            .FlushAsync()
            .map_err(|e| format!("刷新图片数据失败: {}", e.message()))?
            .get()
            .map_err(|e| format!("刷新图片数据失败: {}", e.message()))?;
        // Detach before dropping `DataWriter` so it does not close the underlying stream.
        let _ = writer.DetachStream();
    }
    stream
        .Seek(0)
        .map_err(|e| format!("重置图片流位置失败: {}", e.message()))?;

    let decoder = BitmapDecoder::CreateAsync(&stream)
        .map_err(|e| format!("无法解码该图片格式: {}", e.message()))?
        .get()
        .map_err(|e| format!("无法解码该图片格式: {}", e.message()))?;

    // `BitmapTransform` applies Scaling -> Flip -> Rotation -> Bounds, so
    // `SetScaledWidth/Height` stay in pre-rotation pixel space and `SetRotation` rotates them.
    let raw_w = decoder
        .PixelWidth()
        .map_err(|e| format!("读取图片尺寸失败: {}", e.message()))?;
    let raw_h = decoder
        .PixelHeight()
        .map_err(|e| format!("读取图片尺寸失败: {}", e.message()))?;
    if raw_w == 0 || raw_h == 0 {
        return Err("图片尺寸无效".to_string());
    }
    if !dimensions_allowed(raw_w, raw_h) {
        return Err("图片尺寸过大，无法执行文字识别".to_string());
    }

    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).max(256);
    let transform = BitmapTransform::new().map_err(|e| format!("创建图像变换失败: {}", e.message()))?;
    if raw_w > max_dim || raw_h > max_dim {
        let (sw, sh) = scale_to_max_dim(raw_w, raw_h, max_dim);
        transform
            .SetScaledWidth(sw)
            .map_err(|e| format!("设置缩放宽度失败: {}", e.message()))?;
        transform
            .SetScaledHeight(sh)
            .map_err(|e| format!("设置缩放高度失败: {}", e.message()))?;
        transform
            .SetInterpolationMode(BitmapInterpolationMode::Fant)
            .map_err(|e| format!("设置缩放插值失败: {}", e.message()))?;
    }
    let rotation = match rotate_steps & 3 {
        1 => Some(BitmapRotation::Clockwise90Degrees),
        2 => Some(BitmapRotation::Clockwise180Degrees),
        3 => Some(BitmapRotation::Clockwise270Degrees),
        _ => None,
    };
    if let Some(rot) = rotation {
        transform
            .SetRotation(rot)
            .map_err(|e| format!("设置图像旋转失败: {}", e.message()))?;
    }

    let mut sb = decoder
        .GetSoftwareBitmapTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )
        .map_err(|e| format!("转换图像位图失败: {}", e.message()))?
        .get()
        .map_err(|e| format!("转换图像位图失败: {}", e.message()))?;

    let fmt = sb
        .BitmapPixelFormat()
        .map_err(|e| format!("检查像素格式失败: {}", e.message()))?;
    let alpha = sb
        .BitmapAlphaMode()
        .map_err(|e| format!("检查透明通道失败: {}", e.message()))?;
    if fmt != BitmapPixelFormat::Bgra8 || alpha != BitmapAlphaMode::Premultiplied {
        sb = SoftwareBitmap::ConvertWithAlpha(&sb, BitmapPixelFormat::Bgra8, BitmapAlphaMode::Premultiplied)
            .map_err(|e| format!("转换 BGRA8 位图失败: {}", e.message()))?;
    }

    let result = engine
        .RecognizeAsync(&sb)
        .map_err(|e| format!("文字识别启动失败: {}", e.message()))?
        .get()
        .map_err(|e| format!("文字识别失败: {}", e.message()))?;

    let formatted = format_ocr_result(&result)?;
    Ok(formatted)
}

fn create_ocr_engine() -> Result<OcrEngine, String> {
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }

    // Enumerate installed OCR languages and prefer zh-Hans-CN / zh / en-US.
    if let Ok(mut langs) = available_recognizer_languages() {
        langs.sort_by_key(|lang| {
            let tag = lang.LanguageTag().map(|s| s.to_string()).unwrap_or_default();
            language_priority(&tag)
        });
        for lang in langs {
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                return Ok(engine);
            }
        }
    }

    // Direct language-tag fallback in case enumeration was unavailable.
    for tag in ["zh-Hans-CN", "zh-Hans", "zh-Hant-TW", "en-US"] {
        let htag = HSTRING::from(tag);
        if let Ok(lang) = Language::CreateLanguage(&htag) {
            if OcrEngine::IsLanguageSupported(&lang).unwrap_or(false) {
                if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                    return Ok(engine);
                }
            }
        }
    }

    Err("未检测到可用的 Windows OCR 语言包，请在“设置 -> 时间和语言 -> 语言和区域”中安装中文或英文 OCR 功能".to_string())
}

fn language_priority(tag: &str) -> u8 {
    let lower = tag.to_ascii_lowercase();
    if lower == "zh-hans-cn" || lower == "zh-cn" {
        0
    } else if lower.starts_with("zh-hans") {
        1
    } else if lower.starts_with("zh") {
        2
    } else if lower == "en-us" {
        3
    } else if lower.starts_with("en") {
        4
    } else {
        5
    }
}

fn scale_to_max_dim(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    let longest = w.max(h).max(1) as f64;
    let scale = (max_dim as f64) / longest;
    let nw = ((w as f64 * scale).round() as u32).clamp(1, max_dim);
    let nh = ((h as f64 * scale).round() as u32).clamp(1, max_dim);
    (nw, nh)
}

fn format_ocr_result(result: &OcrResult) -> Result<String, String> {
    if let Ok(lines) = ocr_result_lines(result) {
        let mut out_lines = Vec::with_capacity(lines.len());
        for line in lines {
            let line_text = if let Ok(words) = ocr_line_words(&line) {
                let word_strings: Vec<String> = words
                    .into_iter()
                    .filter_map(|w| w.Text().ok().map(|h| h.to_string()))
                    .collect();
                join_ocr_words(&word_strings)
            } else {
                line.Text().map(|h| h.to_string()).unwrap_or_default()
            };
            let trimmed = line_text.trim();
            if !trimmed.is_empty() {
                out_lines.push(trimmed.to_string());
            }
        }
        return Ok(out_lines.join("\n"));
    }

    let fallback = result
        .Text()
        .map_err(|e| format!("读取识别文本失败: {}", e.message()))?
        .to_string();
    Ok(fallback.trim().to_string())
}

// ---------------------------------------------------------------------------------------------
// Minimal ABI-verified WinRT IVectorView helpers (works even when Cargo.toml does not enable
// `windows/Foundation_Collections`).

#[repr(C)]
struct RawVectorViewVtbl {
    base: IInspectable_Vtbl,
    get_at: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
    size: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
}

#[repr(C)]
struct RawOcrEngineStaticsVtbl {
    base: IInspectable_Vtbl,
    _max_image_dimension: usize,
    available_recognizer_languages: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct RawOcrResultVtbl {
    base: IInspectable_Vtbl,
    lines: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct RawOcrLineVtbl {
    base: IInspectable_Vtbl,
    words: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

unsafe fn read_vector_view<T: Interface>(raw_view: *mut c_void) -> windows::core::Result<Vec<T>> {
    if raw_view.is_null() {
        return Ok(Vec::new());
    }
    // Own the IVectorView COM pointer so Release() is always called on scope exit.
    let view_owner = IUnknown::from_raw(raw_view);
    let vtbl = &*(*(view_owner.as_raw() as *const *const RawVectorViewVtbl));
    let mut count = 0u32;
    (vtbl.size)(view_owner.as_raw(), &mut count).ok()?;
    let capped = count.min(MAX_OCR_VECTOR_ITEMS);
    let mut items = Vec::with_capacity(capped as usize);
    for idx in 0..capped {
        let mut raw_item: *mut c_void = std::ptr::null_mut();
        (vtbl.get_at)(view_owner.as_raw(), idx, &mut raw_item).ok()?;
        if !raw_item.is_null() {
            items.push(T::from_raw(raw_item));
        }
    }
    Ok(items)
}

fn available_recognizer_languages() -> windows::core::Result<Vec<Language>> {
    OcrEngine::IOcrEngineStatics(|statics| unsafe {
        let vtbl = &*(*(statics.as_raw() as *const *const RawOcrEngineStaticsVtbl));
        let mut raw_view: *mut c_void = std::ptr::null_mut();
        (vtbl.available_recognizer_languages)(statics.as_raw(), &mut raw_view).ok()?;
        read_vector_view::<Language>(raw_view)
    })
}

fn ocr_result_lines(result: &OcrResult) -> windows::core::Result<Vec<OcrLine>> {
    unsafe {
        let vtbl = &*(*(result.as_raw() as *const *const RawOcrResultVtbl));
        let mut raw_view: *mut c_void = std::ptr::null_mut();
        (vtbl.lines)(result.as_raw(), &mut raw_view).ok()?;
        read_vector_view::<OcrLine>(raw_view)
    }
}

fn ocr_line_words(line: &OcrLine) -> windows::core::Result<Vec<OcrWord>> {
    unsafe {
        let vtbl = &*(*(line.as_raw() as *const *const RawOcrLineVtbl));
        let mut raw_view: *mut c_void = std::ptr::null_mut();
        (vtbl.words)(line.as_raw(), &mut raw_view).ok()?;
        read_vector_view::<OcrWord>(raw_view)
    }
}

// ---------------------------------------------------------------------------------------------
// Smart CJK / Latin OCR word joining

fn is_cjk_or_fullwidth(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x2E80..=0x2FDF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3100..=0x312F
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x323AF
    )
}

fn is_no_space_before(c: char) -> bool {
    matches!(
        c,
        ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '%' | '、' | '，' | '。' | '；' | '：' | '！' | '？'
            | '）' | '】' | '」' | '』' | '》' | '”' | '’'
    )
}

fn is_no_space_after(c: char) -> bool {
    matches!(c, '(' | '[' | '{' | '（' | '【' | '「' | '『' | '《' | '“' | '‘')
}

/// Joins OCR words from a single line without injecting bogus spaces between consecutive CJK
/// characters while preserving spaces between ASCII/Latin words.
pub fn join_ocr_words(words: &[String]) -> String {
    let mut out = String::new();
    let mut prev_last: Option<char> = None;

    for raw in words {
        let word = raw.trim();
        if word.is_empty() {
            continue;
        }
        let Some(first_ch) = word.chars().next() else {
            continue;
        };
        if let Some(prev_ch) = prev_last {
            let omit_space = is_cjk_or_fullwidth(prev_ch)
                || is_cjk_or_fullwidth(first_ch)
                || is_no_space_before(first_ch)
                || is_no_space_after(prev_ch);
            if !omit_space {
                out.push(' ');
            }
        }
        out.push_str(word);
        prev_last = word.chars().last();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn join_pure_chinese_without_spaces() {
        assert_eq!(join_ocr_words(&ws(&["你", "好", "世", "界"])), "你好世界");
        assert_eq!(join_ocr_words(&ws(&["中", "文", "，", "测", "试", "。"])), "中文，测试。");
    }

    #[test]
    fn join_pure_latin_preserves_spaces() {
        assert_eq!(join_ocr_words(&ws(&["Hello", "Windows", "OCR"])), "Hello Windows OCR");
        assert_eq!(join_ocr_words(&ws(&["Hello", ",", "world", "!"])), "Hello, world!");
        assert_eq!(join_ocr_words(&ws(&["foo", "(", "bar", ")", "."])), "foo (bar).");
    }

    #[test]
    fn join_mixed_cjk_and_latin() {
        assert_eq!(
            join_ocr_words(&ws(&["使", "用", "Windows", "11", "OCR", "识", "别"])),
            "使用Windows 11 OCR识别"
        );
        assert_eq!(
            join_ocr_words(&ws(&["错", "误", "码", ":", "404", "Not", "Found"])),
            "错误码: 404 Not Found"
        );
    }

    #[test]
    fn join_skips_empty_words_and_handles_empty_input() {
        assert_eq!(join_ocr_words(&[]), "");
        assert_eq!(join_ocr_words(&ws(&["", "  ", "Rust", "  ", "2026"])), "Rust 2026");
    }

    #[test]
    fn scale_to_max_dim_preserves_aspect_and_clamps() {
        assert_eq!(scale_to_max_dim(5200, 2600, 2600), (2600, 1300));
        assert_eq!(scale_to_max_dim(1000, 5000, 2500), (500, 2500));
        assert_eq!(scale_to_max_dim(1, 10000, 2600), (1, 2600));
    }

    #[test]
    fn dimensions_allowed_blocks_decompression_bombs() {
        assert!(dimensions_allowed(1920, 1080));
        assert!(dimensions_allowed(10_000, 10_000));
        assert!(dimensions_allowed(16_384, 6_000));
        assert!(!dimensions_allowed(0, 100));
        assert!(!dimensions_allowed(100, 0));
        assert!(!dimensions_allowed(16_385, 100));
        assert!(!dimensions_allowed(100, 16_385));
        assert!(!dimensions_allowed(10_001, 10_000));
        assert!(!dimensions_allowed(16_384, 16_384));
    }
}
