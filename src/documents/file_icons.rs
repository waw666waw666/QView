//! File and folder icons: uses native Windows system icons when installed by the OS layer
//! (`install_system_provider`), with minimal geometric vector fallback for tests and non-Windows.

use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

use super::{Bitmap, Brush, Color, Dash, Frame, Pen, Rect, Seg, Vector};

type SystemIconProvider = fn(&str, bool, i32) -> Option<Arc<Bitmap>>;

static SYSTEM_ICON_PROVIDER: OnceLock<SystemIconProvider> = OnceLock::new();

/// Registers the OS-native icon resolver once at startup from `win::platform::install()`.
pub fn install_system_provider(provider: SystemIconProvider) -> bool {
    SYSTEM_ICON_PROVIDER.set(provider).is_ok()
}

/// Normalizes a file or folder entry name into a bounded, IPC-safe Shell icon cache key:
/// `"__dir__"` for folders, lowercase ASCII extension (`1..=24` chars) for known extensions,
/// or `""` for extensionless / non-ASCII extensions (generic file icon).
pub fn icon_key(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "__dir__".to_string();
    }
    let path = Path::new(name);
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .or_else(|| {
            let fname = path.file_name()?.to_string_lossy();
            let rest = fname.strip_prefix('.')?;
            (!rest.is_empty() && !rest.contains('.')).then(|| rest.to_ascii_lowercase())
        })
        .unwrap_or_default();
    if ext.is_empty() || ext.len() > 24 || ext.starts_with("__") {
        return String::new();
    }
    if ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') {
        ext
    } else {
        String::new()
    }
}

/// Validates a Shell icon cache key sent over IPC between a sandboxed Viewer and the Helper.
pub fn is_valid_icon_key(key: &str) -> bool {
    key == "__dir__"
        || key.is_empty()
        || (key.len() <= 24
            && !key.starts_with("__")
            && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'))
}

/// Draws the native OS icon for `(name, is_dir)` at `rect`, falling back to vector icons
/// only when no system provider is installed or Windows fails to supply an icon.
pub fn draw_entry(frame: &mut Frame, rect: Rect, name: &str, is_dir: bool, dark: bool) {
    if rect.w > 0 && rect.h > 0 {
        let px = rect.w.min(rect.h).clamp(16, 128);
        if let Some(bmp) = SYSTEM_ICON_PROVIDER.get().and_then(|f| f(name, is_dir, px)) {
            frame.bitmap(rect, bmp);
            return;
        }
    }
    draw(frame, rect, FileIconKind::for_entry(name, is_dir), dark);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileIconKind {
    Folder,
    Markdown,
    Word,
    Pdf,
    Sheet,
    Json,
    Image,
    Archive,
    Media,
    Code,
    Text,
}

impl FileIconKind {
    pub fn for_entry(name: &str, is_dir: bool) -> Self {
        Self::for_path(Path::new(name), is_dir)
    }

    pub fn for_path(path: &Path, is_dir: bool) -> Self {
        if is_dir {
            return Self::Folder;
        }
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .or_else(|| {
                let name = path.file_name()?.to_string_lossy();
                let rest = name.strip_prefix('.')?;
                (!rest.is_empty() && !rest.contains('.')).then(|| rest.to_ascii_lowercase())
            })
            .unwrap_or_default();
        Self::for_ext(&ext)
    }

    pub fn for_ext(ext: &str) -> Self {
        match ext {
            "md" | "markdown" | "mdown" | "mkd" | "mkdn" => Self::Markdown,
            "docx" | "docm" | "doc" | "dotx" | "rtf" | "odt" => Self::Word,
            "pdf" => Self::Pdf,
            "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" | "csv" | "tsv" => Self::Sheet,
            "json" | "toml" | "yaml" | "yml" | "xml" | "ini" => Self::Json,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff" | "heic" | "avif" | "psd" => Self::Image,
            "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "iso" | "jar" | "apk" => Self::Archive,
            "mp3" | "wav" | "flac" | "m4a" | "ogg" | "mp4" | "mkv" | "mov" | "avi" | "webm" => Self::Media,
            "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "cpp" | "h" | "go" | "java" | "cs" | "sh" | "ps1" | "html" | "css" => Self::Code,
            _ => Self::Text,
        }
    }

    pub fn badge_color(self, dark: bool) -> Color {
        let base = match self {
            Self::Folder => Color::hex(0xE5AA3E),
            Self::Markdown => Color::hex(0x4F6D9A),
            Self::Word => Color::hex(0x2B579A),
            Self::Pdf => Color::hex(0xB8423E),
            Self::Sheet => Color::hex(0x2E7D57),
            Self::Json => Color::hex(0xB5762E),
            Self::Image => Color::hex(0x3A8679),
            Self::Archive => Color::hex(0x8B6B4A),
            Self::Media => Color::hex(0x6E5696),
            Self::Code => Color::hex(0x4A6B82),
            Self::Text => Color::hex(0x717984),
        };
        if !dark {
            return base;
        }
        // Slightly softened low-glare saturation for dark schemes.
        let soften = |c: u8| ((c as u16 * 88 + 128 * 12) / 100) as u8;
        Color { r: soften(base.r), g: soften(base.g), b: soften(base.b) }
    }
}

/// Helper: rounded rectangle path in coordinates scaled from a 20x20 viewbox.
pub fn rounded_rect_segs(x: f32, y: f32, w: f32, h: f32, r: f32) -> Vec<Seg> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = r * 0.552_284_8;
    let x1 = x + w;
    let y1 = y + h;
    vec![
        Seg::Move(x + r, y),
        Seg::Line(x1 - r, y),
        Seg::Cubic([x1 - r + k, y, x1, y + r - k, x1, y + r]),
        Seg::Line(x1, y1 - r),
        Seg::Cubic([x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1]),
        Seg::Line(x + r, y1),
        Seg::Cubic([x + r - k, y1, x, y1 - r + k, x, y1 - r]),
        Seg::Line(x, y + r),
        Seg::Cubic([x, y + r - k, x + r - k, y, x + r, y]),
        Seg::Close,
    ]
}

/// Pushes a crisp minimal geometric colored icon into `frame` at `rect`.
pub fn draw(frame: &mut Frame, rect: Rect, kind: FileIconKind, dark: bool) {
    let s = (rect.w.min(rect.h).max(8)) as f32 / 20.0;
    let p = |v: f32| v * s;
    let fill_col = kind.badge_color(dark);

    if kind == FileIconKind::Folder {
        // Two-tone warm folder silhouette.
        let back = Vector {
            segs: vec![
                Seg::Move(p(2.0), p(5.4)),
                Seg::Line(p(2.0), p(15.2)),
                Seg::Line(p(18.0), p(15.2)),
                Seg::Line(p(18.0), p(6.6)),
                Seg::Line(p(9.4), p(6.6)),
                Seg::Line(p(7.8), p(4.2)),
                Seg::Line(p(3.2), p(4.2)),
                Seg::Close,
            ],
            fill: Some(Brush::Solid(fill_col)),
            pen: None,
        };
        let front_col = if dark { Color::hex(0xD9AE54) } else { Color::hex(0xF0BF59) };
        let front = Vector {
            segs: rounded_rect_segs(p(2.0), p(7.2), p(16.0), p(9.2), p(2.0)),
            fill: Some(Brush::Solid(front_col)),
            pen: None,
        };
        frame.shape(rect, Arc::new(back));
        frame.shape(rect, Arc::new(front));
        return;
    }

    // Minimal rounded colored badge (16x16 inside 20x20 box, r=4.5).
    let badge = Vector {
        segs: rounded_rect_segs(p(2.0), p(2.0), p(16.0), p(16.0), p(4.5)),
        fill: Some(Brush::Solid(fill_col)),
        pen: None,
    };
    frame.shape(rect, Arc::new(badge));

    let stroke = Pen { color: Color::WHITE, width: (1.85 * s).max(1.2), dash: Dash::Solid };
    let glyph = match kind {
        FileIconKind::Markdown => Vector {
            segs: vec![
                Seg::Move(p(5.6), p(13.6)),
                Seg::Line(p(5.6), p(6.6)),
                Seg::Line(p(10.0), p(11.0)),
                Seg::Line(p(14.4), p(6.6)),
                Seg::Line(p(14.4), p(13.6)),
            ],
            fill: None,
            pen: Some(stroke),
        },
        FileIconKind::Word => Vector {
            segs: vec![
                Seg::Move(p(5.2), p(6.8)),
                Seg::Line(p(7.2), p(13.4)),
                Seg::Line(p(10.0), p(8.4)),
                Seg::Line(p(12.8), p(13.4)),
                Seg::Line(p(14.8), p(6.8)),
            ],
            fill: None,
            pen: Some(stroke),
        },
        FileIconKind::Pdf => Vector {
            segs: vec![
                Seg::Move(p(7.2), p(13.8)),
                Seg::Line(p(7.2), p(6.4)),
                Seg::Line(p(11.0), p(6.4)),
                Seg::Cubic([p(13.2), p(6.4), p(13.2), p(11.0), p(11.0), p(11.0)]),
                Seg::Line(p(7.2), p(11.0)),
            ],
            fill: None,
            pen: Some(stroke),
        },
        FileIconKind::Sheet => Vector {
            segs: vec![
                Seg::Move(p(6.8), p(6.8)),
                Seg::Line(p(13.2), p(13.2)),
                Seg::Move(p(13.2), p(6.8)),
                Seg::Line(p(6.8), p(13.2)),
            ],
            fill: None,
            pen: Some(stroke),
        },
        FileIconKind::Json => Vector {
            segs: vec![
                Seg::Move(p(8.4), p(6.2)),
                Seg::Line(p(6.8), p(6.2)),
                Seg::Line(p(6.8), p(9.2)),
                Seg::Line(p(5.6), p(10.0)),
                Seg::Line(p(6.8), p(10.8)),
                Seg::Line(p(6.8), p(13.8)),
                Seg::Line(p(8.4), p(13.8)),
                Seg::Move(p(11.6), p(6.2)),
                Seg::Line(p(13.2), p(6.2)),
                Seg::Line(p(13.2), p(9.2)),
                Seg::Line(p(14.4), p(10.0)),
                Seg::Line(p(13.2), p(10.8)),
                Seg::Line(p(13.2), p(13.8)),
                Seg::Line(p(11.6), p(13.8)),
            ],
            fill: None,
            pen: Some(Pen { width: (1.65 * s).max(1.1), ..stroke }),
        },
        FileIconKind::Image => Vector {
            segs: vec![
                Seg::Move(p(4.6), p(14.2)),
                Seg::Line(p(8.4), p(10.0)),
                Seg::Line(p(11.2), p(12.6)),
                Seg::Line(p(13.2), p(10.6)),
                Seg::Line(p(15.6), p(14.2)),
                Seg::Close,
            ],
            fill: Some(Brush::Solid(Color::WHITE)),
            pen: None,
        },
        FileIconKind::Archive => Vector {
            segs: {
                let mut v = rounded_rect_segs(p(8.6), p(4.8), p(2.8), p(2.0), p(0.5));
                v.extend(rounded_rect_segs(p(8.6), p(8.0), p(2.8), p(2.0), p(0.5)));
                v.extend(rounded_rect_segs(p(7.6), p(11.3), p(4.8), p(3.8), p(1.0)));
                v
            },
            fill: Some(Brush::Solid(Color::WHITE)),
            pen: None,
        },
        FileIconKind::Media => Vector {
            segs: vec![
                Seg::Move(p(7.6), p(6.4)),
                Seg::Line(p(14.2), p(10.0)),
                Seg::Line(p(7.6), p(13.6)),
                Seg::Close,
            ],
            fill: Some(Brush::Solid(Color::WHITE)),
            pen: None,
        },
        FileIconKind::Code => Vector {
            segs: vec![
                Seg::Move(p(8.2), p(7.0)),
                Seg::Line(p(5.4), p(10.0)),
                Seg::Line(p(8.2), p(13.0)),
                Seg::Move(p(11.8), p(7.0)),
                Seg::Line(p(14.6), p(10.0)),
                Seg::Line(p(11.8), p(13.0)),
            ],
            fill: None,
            pen: Some(stroke),
        },
        FileIconKind::Text | FileIconKind::Folder => Vector {
            segs: vec![
                Seg::Move(p(6.0), p(7.2)),
                Seg::Line(p(14.0), p(7.2)),
                Seg::Move(p(6.0), p(10.2)),
                Seg::Line(p(14.0), p(10.2)),
                Seg::Move(p(6.0), p(13.2)),
                Seg::Line(p(11.0), p(13.2)),
            ],
            fill: None,
            pen: Some(Pen { width: (1.65 * s).max(1.1), ..stroke }),
        },
    };
    frame.shape(rect, Arc::new(glyph));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_extension_only_names_match_known_icons() {
        assert_eq!(FileIconKind::for_entry(".zip", false), FileIconKind::Archive);
        assert_eq!(FileIconKind::for_entry(".7z", false), FileIconKind::Archive);
        assert_eq!(FileIconKind::for_entry(".RAR", false), FileIconKind::Archive);
        assert_eq!(FileIconKind::for_entry(".png", false), FileIconKind::Image);
        assert_eq!(FileIconKind::for_entry(".pdf", false), FileIconKind::Pdf);
        assert_eq!(FileIconKind::for_entry(".bashrc", false), FileIconKind::Text);
        assert_eq!(FileIconKind::for_entry(".", false), FileIconKind::Text);
        assert_eq!(FileIconKind::for_entry("..", false), FileIconKind::Text);
        assert_eq!(FileIconKind::for_path(Path::new(r"C:\tmp\.zip"), false), FileIconKind::Archive);
    }

    #[test]
    fn icon_key_and_validation_normalize_and_guard_inputs() {
        assert_eq!(icon_key("folder", true), "__dir__");
        assert_eq!(icon_key("anything.txt", true), "__dir__");
        assert_eq!(icon_key("Report.DOCX", false), "docx");
        assert_eq!(icon_key("notes.md", false), "md");
        assert_eq!(icon_key(".zip", false), "zip");
        assert_eq!(icon_key("README", false), "");
        assert_eq!(icon_key("weird.a b", false), "");
        assert_eq!(icon_key("bad.__dir__", false), "");
        assert_eq!(icon_key("file.中文", false), "");

        assert!(is_valid_icon_key("__dir__"));
        assert!(is_valid_icon_key(""));
        assert!(is_valid_icon_key("docx"));
        assert!(is_valid_icon_key("qview-ext"));
        assert!(is_valid_icon_key("c_1"));
        for bad in ["__other", "../etc", "a\\b", "a/b", "DOCX", "a.b", "a|b", "a:b", "abcdefghijklmnopqrstuvwxyz"] {
            assert!(!is_valid_icon_key(bad), "must reject {bad:?}");
        }
    }
}
