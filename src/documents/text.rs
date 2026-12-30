//! Plain text and code: memory-mapped, lines found as the user scrolls, only visible lines
//! decoded and drawn.
//!
//! The file is never read as a whole. The shared [`row_index`](super::row_index) keeps a
//! checkpoint every [`MARK_EVERY`] lines, built only as far as the user has scrolled, so
//! memory stays small and opening costs the same for a 2 KB note and a 2 GB log.

use std::path::{Path, PathBuf};

use crate::documents::FileBytes;

use super::{
    flow::{caret_byte_in_text, normalize_newlines, serialize_text},
    outline::OutlineItem,
    row_index::{RowIndex, RowMark, Scan},
    syntax::{self, code::{DiffLine, Flavor}, State, Syntax},
    theme, wrap::wrap_with, Align, Color, Document, EditBlockKind, EditTarget, Family, Format, Frame, Measure, OpenContext, Rect, SearchHit, Size, SourceSpan, Steps, TextStyle, Viewport, Wrapped,
};

/// Plain text, logs, config and source code. The settings defaults offer this list; csv/tsv
/// belong to the grid format, and Markdown and SVG to their own (which fall back to this view).
pub const EXTENSIONS: &[&str] = &[
    "txt", "log", "rst", "ini", "cfg", "conf", "config", "properties", "env", "json", "jsonl",
    "xml", "xsd", "xsl", "yaml", "yml", "toml", "html", "htm", "css", "scss", "js", "mjs", "ts", "tsx", "jsx",
    "rs", "c", "h", "cpp", "hpp", "cc", "cs", "java", "kt", "go", "py", "rb", "php", "pl", "lua", "sql", "sh",
    "bash", "ps1", "psm1", "psd1", "bat", "cmd", "vbs", "reg", "inf", "gitignore", "editorconfig", "diff",
    "patch", "srt", "nfo",
    // More source code, coloured by `syntax::code`.
    "cxx", "hxx", "hh", "ino", "cjs", "cts", "pyw", "pyi", "zsh", "less", "kts", "scala", "groovy", "gradle",
    "swift", "dart", "pm", "vba", "bas", "xhtml", "vue", "svelte", "gitconfig",
    // JSON and XML kinds beyond the above, coloured by `syntax`.
    "jsonc", "geojson", "webmanifest", "ndjson", "xslt", "xaml", "csproj", "vbproj", "fsproj", "vcxproj",
    "props", "targets", "resx", "plist", "nuspec", "manifest",
];

pub const FORMAT: Format = Format { name: "text", extensions: EXTENSIONS, folders: false, open };

const FONT: i32 = 13;
const MARGIN: i32 = 8;

/// Lines between index checkpoints: memory is `16 bytes * lines / MARK_EVERY`, and finding
/// a row walks at most this many lines from its checkpoint.
const MARK_EVERY: usize = 256;

/// No cap on rows: the view keeps the pixel height inside `i32` itself.
const MAX_ROWS: u64 = u64::MAX;

/// Maximum hits returned by in-document `Ctrl+F` search so huge files stay responsive.
const SEARCH_MAX_HITS: usize = 500;
/// Maximum byte stretch scanned during `Ctrl+F` search (32 MiB) so multi-GB logs don't stall.
const SEARCH_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Structured outline scan bounds for JSON / YAML / TOML / INI files.
const OUTLINE_MAX_BYTES: usize = 512 * 1024;
const OUTLINE_MAX_ITEMS: usize = 120;
const OUTLINE_MAX_TITLE_CHARS: usize = 80;
/// Maximum file size eligible for lightweight whole-document plain text / config editing.
const EDIT_MAX_BYTES: usize = 512 * 1024;
/// Maximum document-level undo/redo snapshots for text editing.
const EDIT_UNDO_CAP: usize = 50;

struct TextEditState {
    raw: String,
    saved_raw: String,
    has_bom: bool,
    use_crlf: bool,
    undo: Vec<String>,
    redo: Vec<String>,
}

impl TextEditState {
    fn from_bytes(raw_bytes: &[u8]) -> Option<Self> {
        let (has_bom, body) = match raw_bytes.strip_prefix(b"\xEF\xBB\xBF") {
            Some(rest) => (true, rest),
            None => (false, raw_bytes),
        };
        if body.contains(&0) {
            return None;
        }
        let text = std::str::from_utf8(body).ok()?;
        let use_crlf = text.contains("\r\n");
        let raw = normalize_newlines(text);
        let saved_raw = raw.clone();
        Some(TextEditState {
            raw,
            saved_raw,
            has_bom,
            use_crlf,
            undo: Vec::new(),
            redo: Vec::new(),
        })
    }

    fn serialize(&self) -> Vec<u8> {
        serialize_text(&self.raw, self.has_bom, self.use_crlf)
    }
}

struct OutlineEntry {
    level: u8,
    title: String,
    byte_off: usize,
    line_idx: usize,
}

pub struct TextDocument {
    map: Option<FileBytes>,
    /// How lines are coloured (JSON, XML, source code).
    syntax: Syntax,
    /// True for `.log` files (enables the line-number gutter in modern chrome).
    is_log: bool,
    /// How far the file has been split into rows, at one wrap width.
    index: RowIndex<Lines>,
    /// Text cut short (decompressed out of a .gz up to a cap): what "Show all" would cost.
    offer: Option<super::show_all::AllCost>,
    /// True when this document is a small valid UTF-8 non-binary file eligible for editing.
    can_edit: bool,
    /// Lazily initialized in-memory edit buffer with undo/redo.
    edit: Option<TextEditState>,
    /// Soft line wrapping (`Alt+Z` toggles).
    wrap_enabled: bool,
    /// Widest rendered line width (px) when `wrap_enabled == false`, for horizontal scrolling.
    max_line_w: i32,
    /// Font pixel height for which `max_line_w` was measured.
    max_line_font: i32,
    /// Cached `(byte_offset, 1-based line_no)` so scrolling code files doesn't rescan from 0.
    line_no_cache: (usize, usize),
    /// Structured outline entries (JSON top-level keys, YAML top-level keys, TOML/INI sections).
    outline_entries: Vec<OutlineEntry>,
    /// Exact content-space Y offsets for `outline_entries` at `outline_layout_key`.
    outline_ys: Vec<i32>,
    /// `(lh, margin, wrap)` for which `outline_ys` was computed.
    outline_layout_key: Option<(i32, i32, Wrap)>,
    /// Active `Ctrl+F` query and hit index.
    search_query: String,
    search_query_lower: String,
    search_active: Option<usize>,
    /// Cached match coordinates `(line_byte_start, decoded_start, decoded_end)` from `search()`.
    search_hits: Vec<(usize, usize, usize)>,
}

/// True for East Asian Wide / Fullwidth characters (CJK ideographs, Kana, Hangul,
/// fullwidth punctuation/forms, emoji) that occupy ~2 monospace columns.
fn is_wide_char(c: char) -> bool {
    let u = c as u32;
    if u < 0x1100 {
        return false;
    }
    matches!(
        u,
        0x1100..=0x115F
        | 0x2329..=0x232A
        | 0x2E80..=0x303E
        | 0x3040..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0xA4CF
        | 0xA960..=0xA97C
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19
        | 0xFE30..=0xFE6F
        | 0xFF01..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF
        | 0x20000..=0x2FFFD
        | 0x30000..=0x3FFFD
    )
}

/// Finds all non-overlapping case-insensitive UTF-8 byte ranges of `query_lower` in `haystack`.
/// Works cleanly for both ASCII and Unicode/CJK queries.
pub(crate) fn find_matches_ci(haystack: &str, query_lower: &str) -> Vec<std::ops::Range<usize>> {
    if query_lower.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    if query_lower.is_ascii() {
        let hb = haystack.as_bytes();
        let qb = query_lower.as_bytes();
        let qlen = qb.len();
        if hb.len() < qlen {
            return Vec::new();
        }
        let first_lo = qb[0];
        let first_hi = first_lo.to_ascii_uppercase();
        let mut out = Vec::new();
        let mut i = 0;
        while i + qlen <= hb.len() {
            let b = hb[i];
            if (b == first_lo || b == first_hi)
                && hb[i..i + qlen].eq_ignore_ascii_case(qb)
                && haystack.is_char_boundary(i)
                && haystack.is_char_boundary(i + qlen)
            {
                out.push(i..i + qlen);
                i += qlen;
            } else {
                i += 1;
            }
        }
        return out;
    }
    if haystack.is_ascii() {
        return Vec::new();
    }
    let mut lowered = String::with_capacity(haystack.len());
    let mut byte_map: Vec<usize> = Vec::with_capacity(haystack.len() + 1);
    for (orig_idx, ch) in haystack.char_indices() {
        for lc in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            let s = lc.encode_utf8(&mut buf);
            lowered.push_str(s);
            for _ in 0..s.len() {
                byte_map.push(orig_idx);
            }
        }
    }
    byte_map.push(haystack.len());
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lowered[pos..].find(query_lower) {
        let ls = pos + rel;
        let le = ls + query_lower.len();
        let orig_s = byte_map[ls];
        let orig_e = byte_map[le];
        if orig_s < orig_e && haystack.is_char_boundary(orig_s) && haystack.is_char_boundary(orig_e) {
            out.push(orig_s..orig_e);
        }
        pos = le;
    }
    out
}

/// Splits text into lines, and lines into rows at one wrap width.
#[derive(Clone, Copy)]
struct Lines {
    encoding: Encoding,
    /// Where the text starts (after any BOM), for UTF-16 alignment.
    start: usize,
    wrap: Wrap,
}

impl Lines {
    fn line_at(&self, bytes: &[u8], at: usize) -> (usize, usize) {
        self.encoding.line_at(bytes, self.start, at)
    }

    /// Rows a line wraps into. Most lines are short enough to skip decoding: a line without
    /// tabs can't exceed its byte length times the maximum per-byte visual advance.
    #[inline]
    fn rows_of(&self, line: &[u8]) -> u64 {
        let w = self.wrap;
        if !w.enabled {
            return 1;
        }
        let max_per_byte = ((w.wide_advance + 1) / 2).max(w.advance) as i64;
        if (line.len() as i64) * max_per_byte <= w.width as i64 && memchr::memchr(b'\t', line).is_none() {
            return 1;
        }
        w.rows(&self.encoding.decode(line)).len() as u64
    }
}

impl Scan for Lines {
    type Mark = RowMark;
    const EVERY: usize = MARK_EVERY;

    #[inline]
    fn item(&self, bytes: &[u8], at: usize) -> (usize, u64) {
        let (end, next) = self.line_at(bytes, at);
        (next, self.rows_of(&bytes[at..end]))
    }
}

/// Text is drawn monospaced, accounting for East Asian Wide (2-column) characters.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Wrap {
    width: i32,
    advance: i32,
    wide_advance: i32,
    enabled: bool,
}

impl Wrap {
    fn width_of(&self, s: &str) -> i32 {
        let mut w = 0i32;
        for c in s.chars() {
            w = w.saturating_add(if is_wide_char(c) { self.wide_advance } else { self.advance });
        }
        w
    }

    /// Splits a decoded line into rows.
    fn rows(&self, line: &str) -> Vec<std::ops::Range<usize>> {
        if !self.enabled {
            return vec![0..line.len()];
        }
        wrap_with(line, self.width, |s| self.width_of(s))
    }
}

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let doc = open_text(path, ctx)?;
    // A .ts file is TypeScript or an MPEG transport stream: only the bytes can say.
    if super::extension(path) == "ts" && doc.map.as_deref().is_some_and(super::media::is_transport_stream) {
        drop(doc);
        return super::hand_off(&super::media::VIDEO, path, ctx);
    }
    Ok(Box::new(doc))
}

/// Opens `path` as text, coloured and (if minified and small enough) reformatted by its
/// extension's [`Syntax`].
pub fn open_text(path: &Path, ctx: &OpenContext) -> Result<TextDocument, String> {
    let file = crate::documents::file_access::open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    // Mapping an empty file fails on some platforms; an empty file has nothing to map.
    let map = if len == 0 { None } else { Some(crate::documents::map_file(file.file(), ctx).map_err(|e| e.to_string())?) };
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    Ok(from_bytes_for_path(map, &ext, path))
}

/// Text already in memory (decompressed out of a .gz), coloured by the extension `ext`.
pub fn from_bytes(map: Option<FileBytes>, ext: &str) -> TextDocument {
    let synth = if ext.is_empty() {
        PathBuf::from("file")
    } else if ext.eq_ignore_ascii_case(".env") {
        PathBuf::from(".env")
    } else {
        PathBuf::from(format!("file.{}", ext.trim_start_matches('.')))
    };
    from_bytes_for_path(map, ext, &synth)
}

fn from_bytes_for_path(mut map: Option<FileBytes>, ext: &str, path: &Path) -> TextDocument {
    let syntax = Syntax::for_extension(ext);
    let (mut encoding, mut start) = Encoding::detect(map.as_deref().unwrap_or(&[]));
    // HTML is coloured like XML but never reformatted: its void tags aren't closed.
    let html = syntax::HTML_EXTENSIONS.contains(&ext);
    let mut prettified = false;
    if let Some(pretty) = map.as_deref().filter(|_| !html).and_then(|m| pretty(syntax, encoding, &m[start..])) {
        map = Some(pretty);
        (encoding, start) = (Encoding::Utf8, 0);
        prettified = true;
    }
    let lines = Lines { encoding, start, wrap: Wrap { width: 0, advance: 1, wide_advance: 2, enabled: true } };
    let bytes_ref = map.as_deref().unwrap_or(&[]);
    let len = bytes_ref.len();
    let can_edit = !prettified
        && crate::handover::is_allowed_edit_ext(path)
        && encoding == Encoding::Utf8
        && len <= EDIT_MAX_BYTES
        && {
            let body = bytes_ref.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes_ref);
            !body.contains(&0) && std::str::from_utf8(body).is_ok()
        };
    let outline_entries = extract_outline(bytes_ref, lines, syntax);
    TextDocument {
        map,
        syntax,
        is_log: ext.eq_ignore_ascii_case("log"),
        index: RowIndex::new(lines, start, len, MAX_ROWS),
        offer: None,
        can_edit,
        edit: None,
        wrap_enabled: true,
        max_line_w: 0,
        max_line_font: 0,
        line_no_cache: (start, 1),
        outline_entries,
        outline_ys: Vec::new(),
        outline_layout_key: None,
        search_query: String::new(),
        search_query_lower: String::new(),
        search_active: None,
        search_hits: Vec::new(),
    }
}

impl TextDocument {
    /// The text is cut short, and "Show all" would cost `cost`.
    pub fn offering(mut self, cost: super::show_all::AllCost) -> Self {
        self.offer = Some(cost);
        self.can_edit = false;
        self.edit = None;
        self
    }
}

/// A minified JSON or XML file, small enough, reformatted into memory of its own.
fn pretty(syntax: Syntax, encoding: Encoding, text: &[u8]) -> Option<FileBytes> {
    if encoding != Encoding::Utf8 || text.len() > syntax::PRETTY_MAX || !syntax::looks_minified(text) {
        return None;
    }
    // Count first, then write straight into memory of that size: no growing buffer, no copy.
    let mut count = syntax::Count::default();
    let fits = match syntax {
        Syntax::Json => syntax::json_into(text, &mut count),
        Syntax::Xml => syntax::xml_into(text, &mut count),
        _ => false,
    };
    if !fits || count.0 == 0 {
        return None;
    }
    let mut out = vec![0u8; count.0];
    let mut fill = syntax::Fill { buf: &mut out[..], at: 0 };
    match syntax {
        Syntax::Json => syntax::json_into(text, &mut fill),
        _ => syntax::xml_into(text, &mut fill),
    };
    Some(FileBytes::Owned(out.into_boxed_slice()))
}

/// How the file's bytes become characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    /// The system's ANSI codepage (Windows-1252 off Windows).
    Ansi,
}

/// How much of the file is checked for valid UTF-8 before choosing it. Checking a whole
/// multi-GB log would defeat lazy loading; invalid bytes further in decode as U+FFFD.
const UTF8_PROBE: usize = 1 << 20;

/// A line longer than this many bytes is split into pieces this long, each wrapped on its
/// own, so a huge line without breaks (minified JSON, a binary blob) is never decoded whole.
const MAX_LINE: usize = 64 * 1024;

/// Spaces per tab stop.
const TAB: usize = 4;

impl Encoding {
    /// The encoding of `bytes` and where the text starts: the BOM, else UTF-8 if the start
    /// of the file is valid UTF-8, else the ANSI codepage.
    fn detect(bytes: &[u8]) -> (Encoding, usize) {
        match bytes {
            [0xEF, 0xBB, 0xBF, ..] => (Encoding::Utf8, 3),
            [0xFF, 0xFE, ..] => (Encoding::Utf16Le, 2),
            [0xFE, 0xFF, ..] => (Encoding::Utf16Be, 2),
            _ => {
                let probe = &bytes[..bytes.len().min(UTF8_PROBE)];
                match std::str::from_utf8(probe) {
                    Ok(_) => (Encoding::Utf8, 0),
                    // Cut mid-character by the probe's end: still UTF-8.
                    Err(e) if e.error_len().is_none() && probe.len() < bytes.len() => (Encoding::Utf8, 0),
                    Err(_) => (Encoding::Ansi, 0),
                }
            }
        }
    }

    /// Bytes per code unit.
    fn unit(self) -> usize {
        match self {
            Encoding::Utf16Le | Encoding::Utf16Be => 2,
            _ => 1,
        }
    }

    /// The line starting at `at` (`start` is where the text starts, for UTF-16 alignment):
    /// (end of its text without the line break, start of the next line).
    fn line_at(self, bytes: &[u8], start: usize, at: usize) -> (usize, usize) {
        let len = bytes.len();
        let limit = (at + MAX_LINE).min(len);
        let mut from = at;
        while let Some(i) = memchr::memchr(b'\n', &bytes[from..limit]) {
            let p = from + i;
            // The newline's code unit, if this 0x0A byte is one.
            let unit = match self {
                Encoding::Utf8 | Encoding::Ansi => Some(p),
                Encoding::Utf16Le => ((p - start).is_multiple_of(2) && bytes.get(p + 1) == Some(&0)).then_some(p),
                Encoding::Utf16Be => ((p - start) % 2 == 1 && bytes[p - 1] == 0).then(|| p - 1),
            };
            if let Some(nl) = unit {
                let u = self.unit();
                let cr = nl >= at + u && self.decode_unit(&bytes[nl - u..nl]) == Some(b'\r');
                return (if cr { nl - u } else { nl }, nl + u);
            }
            from = p + 1;
        }
        if limit == len {
            return (len, len);
        }
        let cut = self.piece_end(bytes, at, limit);
        (cut, cut)
    }

    /// Where to cut a line that runs past `limit` without a break: at `limit`, moved back so
    /// no character is split.
    fn piece_end(self, bytes: &[u8], at: usize, limit: usize) -> usize {
        let mut cut = limit;
        match self {
            Encoding::Utf8 => {
                while cut > at + 1 && (bytes[cut] & 0xC0) == 0x80 {
                    cut -= 1;
                }
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                cut -= (cut - at) % 2;
                // Never end on a high surrogate: its pair is in the next piece.
                if cut >= at + 4 {
                    let hi = if self == Encoding::Utf16Le { bytes[cut - 1] } else { bytes[cut - 2] };
                    if (0xD8..0xDC).contains(&hi) {
                        cut -= 2;
                    }
                }
            }
            Encoding::Ansi => {}
        }
        cut
    }

    /// The ASCII byte a single code unit stands for, if it is ASCII.
    fn decode_unit(self, unit: &[u8]) -> Option<u8> {
        let v = match self {
            Encoding::Utf16Le => u16::from_le_bytes([unit[0], unit[1]]),
            Encoding::Utf16Be => u16::from_be_bytes([unit[0], unit[1]]),
            _ => unit[0] as u16,
        };
        (v < 0x80).then_some(v as u8)
    }

    /// One line's text, tabs expanded to spaces.
    fn decode(self, line: &[u8]) -> String {
        let text = match self {
            Encoding::Utf8 => String::from_utf8_lossy(line).into_owned(),
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let units = line.chunks_exact(2).map(|c| match self {
                    Encoding::Utf16Le => u16::from_le_bytes([c[0], c[1]]),
                    _ => u16::from_be_bytes([c[0], c[1]]),
                });
                char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
            }
            Encoding::Ansi => (super::locale::get().ansi_decode)(line),
        };
        expand_tabs(text)
    }
}

fn expand_tabs(text: String) -> String {
    if !text.contains('\t') {
        return text;
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut col = 0;
    for c in text.chars() {
        if c == '\t' {
            let n = TAB - col % TAB;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += if is_wide_char(c) { 2 } else { 1 };
        }
    }
    out
}

struct Metrics {
    style: TextStyle,
    lh: i32,
    margin: i32,
    gutter_w: i32,
    gutter_pad: i32,
    text_x: i32,
    text_w: i32,
    wrap: Wrap,
}

impl TextDocument {
    fn bytes(&self) -> &[u8] {
        self.map.as_deref().unwrap_or(&[])
    }

    fn lines(&self) -> Lines {
        *self.index.scan()
    }

    fn flavor(&self) -> Option<Flavor> {
        match self.syntax {
            Syntax::Code(i) => syntax::code::LANGS.get(i as usize).map(|l| l.flavor),
            _ => None,
        }
    }

    /// Source code files always show a muted line-number gutter on the left; in modern QView
    /// desktop chrome (`!page_stack::legacy_chrome()`), JSON, XML and `.log` files also show it
    /// while preserving legacy headless test expectations on raw `Frame::texts()`.
    fn shows_gutter(&self) -> bool {
        match self.syntax {
            Syntax::Code(_) => true,
            Syntax::Json | Syntax::JsonLines | Syntax::Xml => !super::page_stack::legacy_chrome(),
            Syntax::Plain => self.is_log && !super::page_stack::legacy_chrome(),
        }
    }

    /// Computes exact content-space Y offsets for every structured outline entry under `(lh, margin, wrap)`.
    fn refresh_outline_ys(&mut self, lh: i32, margin: i32, wrap: Wrap) {
        if self.outline_entries.is_empty() {
            return;
        }
        let key = (lh, margin, wrap);
        if self.outline_layout_key == Some(key) {
            return;
        }
        let lines = self.lines();
        let bytes = self.map.as_deref().unwrap_or(&[]);
        let mut ys = Vec::with_capacity(self.outline_entries.len());
        let mut at = lines.start;
        let mut row = 0u64;
        let mut entry_idx = 0usize;
        while entry_idx < self.outline_entries.len() && at < bytes.len() {
            while entry_idx < self.outline_entries.len() && self.outline_entries[entry_idx].byte_off <= at {
                let y = (margin as i64 + row as i64 * lh as i64).min(i32::MAX as i64) as i32;
                ys.push(y);
                entry_idx += 1;
            }
            if entry_idx >= self.outline_entries.len() {
                break;
            }
            let (end, next) = lines.line_at(bytes, at);
            row += lines.rows_of(&bytes[at..end]);
            if next <= at {
                break;
            }
            at = next;
        }
        while ys.len() < self.outline_entries.len() {
            let y = (margin as i64 + row as i64 * lh as i64).min(i32::MAX as i64) as i32;
            ys.push(y);
        }
        self.outline_ys = ys;
        self.outline_layout_key = Some(key);
    }

    fn layout_metrics(&self, vp: &Viewport, m: &dyn Measure, pal: &theme::Palette) -> Metrics {
        let style = TextStyle { family: Family::Mono, ..TextStyle::sized(vp.px(FONT)).colored(pal.text) };
        let lh = m.line_height(&style).max(1);
        let margin = vp.px(MARGIN);
        let advance = m.text_width("M", &style).max(1);
        let wide_advance = m.text_width("中", &style).max(advance * 2);
        let gutter_pad = vp.px(8).max(4);
        let gutter_w = if self.shows_gutter() {
            let est_lines = (self.bytes().len() / 24).max(1);
            let digits = est_lines.max(999).to_string().len().clamp(4, 7) as i32;
            let w = digits * advance + 2 * gutter_pad;
            if vp.width > w + 4 * margin { w } else { 0 }
        } else {
            0
        };
        let text_x = if gutter_w > 0 { gutter_w + margin } else { margin };
        let text_w = (vp.width - text_x - margin).max(1);
        let wrap = Wrap { width: text_w, advance, wide_advance, enabled: self.wrap_enabled };
        Metrics { style, lh, margin, gutter_w, gutter_pad, text_x, text_w, wrap }
    }

    fn sync_wrap(&mut self, wrap: Wrap) {
        let lines = self.lines();
        if lines.wrap != wrap {
            self.index = RowIndex::new(Lines { wrap, ..lines }, lines.start, self.bytes().len(), MAX_ROWS);
        }
    }

    /// The 1-based logical line number at byte offset `at`, and whether `at` starts a fresh line
    /// (rather than a `MAX_LINE` continuation chunk).
    fn line_number_at(&mut self, at: usize) -> (usize, bool) {
        let lines = self.lines();
        let bytes = self.map.as_deref().unwrap_or(&[]);
        let start = lines.start;
        if at <= start {
            self.line_no_cache = (start, 1);
            return (1, true);
        }
        let unit = lines.encoding.unit();
        let is_line_start = at >= start + unit && lines.encoding.decode_unit(&bytes[at - unit..at]) == Some(b'\n');

        let count_nl = |slice: &[u8], base_off: usize| -> usize {
            match lines.encoding {
                Encoding::Utf8 | Encoding::Ansi => memchr::memchr_iter(b'\n', slice).count(),
                Encoding::Utf16Le => memchr::memchr_iter(b'\n', slice)
                    .filter(|&i| (base_off + i - start).is_multiple_of(2) && bytes.get(base_off + i + 1) == Some(&0))
                    .count(),
                Encoding::Utf16Be => memchr::memchr_iter(b'\n', slice)
                    .filter(|&i| (base_off + i - start) % 2 == 1 && base_off + i > start && bytes[base_off + i - 1] == 0)
                    .count(),
            }
        };

        let (cached_at, cached_no) = self.line_no_cache;
        let line_no = if at >= cached_at && at - cached_at <= 8 * 1024 * 1024 {
            cached_no + count_nl(&bytes[cached_at..at], cached_at)
        } else if cached_at > at && cached_at - at <= 8 * 1024 * 1024 {
            cached_no.saturating_sub(count_nl(&bytes[at..cached_at], at)).max(1)
        } else if at - start <= 32 * 1024 * 1024 {
            1 + count_nl(&bytes[start..at], start)
        } else {
            1 + (at - start) / 40
        };
        self.line_no_cache = (at, line_no);
        (line_no, is_line_start)
    }

    /// The line holding row `target`, and how many of its rows are above `target`.
    /// `None` past the end of the text.
    fn locate(&mut self, target: u64) -> Option<(usize, u64)> {
        let TextDocument { map, index, .. } = self;
        index.locate(map.as_deref().unwrap_or(&[]), target)
    }

    /// The XML/code lexer's state at byte `at`, found by lexing the stretch just before it.
    fn state_before(&self, at: usize) -> State {
        let lines = self.lines();
        let unit = lines.encoding.unit();
        let mut from = at.saturating_sub(syntax::LOOKBEHIND).max(lines.start);
        from -= (from - lines.start) % unit;
        let mut state = State::Text;
        if from < at {
            syntax::spans(self.syntax, &lines.encoding.decode(&self.bytes()[from..at]), &mut state);
        }
        state
    }

    fn ensure_edit(&mut self) -> Option<&mut TextEditState> {
        if !self.supports_edit() {
            return None;
        }
        // Release any active OS file mapping eagerly so atomic ReplaceFileW never fails with a lock.
        if matches!(self.map, Some(FileBytes::Mapped(_))) {
            let owned = self.bytes().to_vec().into_boxed_slice();
            self.map = Some(FileBytes::Owned(owned));
        }
        if self.edit.is_none() {
            self.edit = TextEditState::from_bytes(self.bytes());
        }
        self.edit.as_mut()
    }

    fn rebuild_after_edit(&mut self) {
        let Some(edit) = &self.edit else {
            return;
        };
        let serialized = edit.serialize();
        let start = if edit.has_bom { 3 } else { 0 };
        let len = serialized.len();
        let prev_wrap = self.lines().wrap;
        self.map = if len == 0 {
            None
        } else {
            Some(FileBytes::Owned(serialized.into_boxed_slice()))
        };
        let lines = Lines { encoding: Encoding::Utf8, start, wrap: prev_wrap };
        self.index = RowIndex::new(lines, start, len, MAX_ROWS);
        self.max_line_w = 0;
        self.max_line_font = 0;
        self.line_no_cache = (start, 1);
        let bytes_ref = self.map.as_deref().unwrap_or(&[]);
        self.outline_entries = extract_outline(bytes_ref, lines, self.syntax);
        self.outline_ys.clear();
        self.outline_layout_key = None;
        self.search_hits.clear();
    }

    /// Maps window click `(x, y)` in `vp` to the nearest 0-based UTF-16 caret offset in the
    /// normalized `\n` edit buffer.
    fn caret_utf16_at(&mut self, vp: &Viewport, m: &dyn Measure, met: &Metrics, x: i32, y: i32) -> usize {
        let content_y = y.saturating_add(vp.scroll_y);
        let target_row = (content_y - met.margin).max(0) as u64 / met.lh.max(1) as u64;
        let Some((at, skip)) = self.locate(target_row) else {
            let bytes = self.bytes();
            let start = self.lines().start.min(bytes.len());
            return utf16_len_normalized(&bytes[start..]);
        };
        let lines = self.lines();
        let bytes = self.map.as_deref().unwrap_or(&[]);
        let at = at.min(bytes.len());
        let start = lines.start.min(at);
        let mut utf16 = utf16_len_normalized(&bytes[start..at]);
        let (end, _) = lines.line_at(bytes, at);
        let raw_line = std::str::from_utf8(&bytes[at..end]).unwrap_or("");
        let decoded = expand_tabs(raw_line.to_string());
        let pieces = met.wrap.rows(&decoded);
        let piece = pieces.get(skip as usize).or_else(|| pieces.last()).cloned().unwrap_or(0..0);
        let slice = &decoded[piece.clone()];
        let scroll_x = if self.wrap_enabled { 0 } else { vp.scroll_x.max(0) };
        let local_x = x - (met.text_x - scroll_x);
        let col_in_slice = caret_byte_in_text(slice, &met.style, local_x, m);
        let target_decoded_byte = piece.start + col_in_slice;

        // Walk raw_line matching expanded-tab byte positions back to raw UTF-16 code units.
        let mut dec_bytes = 0usize;
        let mut col = 0usize;
        for c in raw_line.chars() {
            if dec_bytes >= target_decoded_byte {
                break;
            }
            if c == '\t' {
                let n = TAB - col % TAB;
                dec_bytes += n;
                col += n;
            } else {
                dec_bytes += c.len_utf8();
                col += if is_wide_char(c) { 2 } else { 1 };
            }
            utf16 += c.len_utf16();
        }
        utf16
    }

    fn make_edit_target(
        &mut self,
        vp: &Viewport,
        m: &dyn Measure,
        click: Option<(i32, i32)>,
    ) -> Option<EditTarget> {
        if !self.supports_edit() {
            return None;
        }
        let pal = theme::palette();
        let met = self.layout_metrics(vp, m, &pal);
        self.sync_wrap(met.wrap);
        let caret_utf16 = match click {
            Some((x, y)) => self.caret_utf16_at(vp, m, &met, x, y),
            None => self.caret_utf16_at(vp, m, &met, met.text_x, met.margin),
        };
        let edit = self.ensure_edit()?;
        let len = edit.raw.len();
        let text = edit.raw.clone();
        let max_utf16 = text.encode_utf16().count();
        Some(EditTarget {
            rect: Rect::new(0, 0, vp.width.max(1), vp.height.max(1)),
            span: SourceSpan {
                outer_start: 0,
                outer_end: len,
                inner_start: 0,
                inner_end: len,
                kind: EditBlockKind::WholeText,
            },
            text,
            caret_utf16: caret_utf16.min(max_utf16),
            font_px: met.style.size,
            mono: true,
            bold: false,
            whole_doc: true,
        })
    }
}

fn utf16_len_normalized(utf8_bytes: &[u8]) -> usize {
    let Ok(s) = std::str::from_utf8(utf8_bytes) else {
        return 0;
    };
    let mut n = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        n += c.len_utf16();
    }
    n
}

impl Document for TextDocument {
    fn kind(&self) -> &'static str {
        "text"
    }

    fn show_all(&self) -> Option<super::show_all::AllCost> {
        self.offer
    }

    fn supports_edit(&self) -> bool {
        self.can_edit && self.offer.is_none()
    }

    fn edit_dirty(&self) -> bool {
        self.edit.as_ref().is_some_and(|e| e.raw != e.saved_raw)
    }

    fn edit_hit_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<EditTarget> {
        self.make_edit_target(vp, m, Some((x, y)))
    }

    fn edit_first_target(&mut self, vp: &Viewport, m: &dyn Measure) -> Option<EditTarget> {
        self.make_edit_target(vp, m, None)
    }

    fn apply_edit_span(&mut self, span: &SourceSpan, new_inner: &str) -> bool {
        if !self.supports_edit() {
            return false;
        }
        let next = {
            let Some(edit) = self.ensure_edit() else {
                return false;
            };
            let norm = normalize_newlines(new_inner);
            if span.kind == EditBlockKind::WholeText {
                norm
            } else if span.inner_start <= span.inner_end
                && span.inner_end <= edit.raw.len()
                && edit.raw.is_char_boundary(span.inner_start)
                && edit.raw.is_char_boundary(span.inner_end)
            {
                let mut out = String::with_capacity(
                    edit.raw.len() - (span.inner_end - span.inner_start) + norm.len(),
                );
                out.push_str(&edit.raw[..span.inner_start]);
                out.push_str(&norm);
                out.push_str(&edit.raw[span.inner_end..]);
                out
            } else {
                return false;
            }
        };
        let changed = {
            let Some(edit) = self.edit.as_mut() else {
                return false;
            };
            if next == edit.raw {
                return false;
            }
            let old = std::mem::replace(&mut edit.raw, next);
            edit.undo.push(old);
            if edit.undo.len() > EDIT_UNDO_CAP {
                edit.undo.remove(0);
            }
            edit.redo.clear();
            true
        };
        if changed {
            self.rebuild_after_edit();
        }
        changed
    }

    fn edit_undo(&mut self) -> bool {
        let changed = {
            let Some(edit) = self.edit.as_mut() else {
                return false;
            };
            let Some(prev) = edit.undo.pop() else {
                return false;
            };
            let cur = std::mem::replace(&mut edit.raw, prev);
            edit.redo.push(cur);
            if edit.redo.len() > EDIT_UNDO_CAP {
                edit.redo.remove(0);
            }
            true
        };
        if changed {
            self.rebuild_after_edit();
        }
        changed
    }

    fn edit_redo(&mut self) -> bool {
        let changed = {
            let Some(edit) = self.edit.as_mut() else {
                return false;
            };
            let Some(next) = edit.redo.pop() else {
                return false;
            };
            let cur = std::mem::replace(&mut edit.raw, next);
            edit.undo.push(cur);
            if edit.undo.len() > EDIT_UNDO_CAP {
                edit.undo.remove(0);
            }
            true
        };
        if changed {
            self.rebuild_after_edit();
        }
        changed
    }

    fn edit_save_bytes(&self) -> Option<Vec<u8>> {
        if !self.supports_edit() {
            return None;
        }
        if let Some(edit) = &self.edit {
            Some(edit.serialize())
        } else {
            Some(self.bytes().to_vec())
        }
    }

    fn mark_edit_saved(&mut self) {
        if let Some(edit) = self.edit.as_mut() {
            edit.saved_raw = edit.raw.clone();
        }
    }

    fn discard_edits(&mut self) -> bool {
        let changed = match self.edit.as_mut() {
            Some(edit) if edit.raw != edit.saved_raw => {
                edit.raw = edit.saved_raw.clone();
                edit.undo.clear();
                edit.redo.clear();
                true
            }
            _ => false,
        };
        if changed {
            self.rebuild_after_edit();
        }
        changed
    }

    fn toggle_wrap(&mut self) -> Option<bool> {
        self.wrap_enabled = !self.wrap_enabled;
        self.max_line_w = 0;
        Some(self.wrap_enabled)
    }

    fn encoding_label(&self) -> Option<&'static str> {
        Some(match self.lines().encoding {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Ansi => "GBK / ANSI",
        })
    }

    fn outline(&self) -> Vec<OutlineItem> {
        const FALLBACK_LH: i32 = 17;
        self.outline_entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let target_y = self
                    .outline_ys
                    .get(i)
                    .copied()
                    .unwrap_or_else(|| (MARGIN as i64 + e.line_idx as i64 * FALLBACK_LH as i64).min(i32::MAX as i64) as i32);
                OutlineItem { level: e.level, title: e.title.clone(), target_y, page: None }
            })
            .collect()
    }

    fn search(&mut self, query: &str, vp: &Viewport, m: &dyn Measure) -> Vec<SearchHit> {
        self.search_hits.clear();
        if query.is_empty() {
            self.search_query.clear();
            self.search_query_lower.clear();
            self.search_active = None;
            return Vec::new();
        }
        self.search_query = query.to_string();
        self.search_query_lower = query.to_lowercase();
        let pal = theme::palette();
        let met = self.layout_metrics(vp, m, &pal);
        self.sync_wrap(met.wrap);

        let lines = self.lines();
        let bytes = self.map.as_deref().unwrap_or(&[]);
        let limit = bytes.len().min(lines.start.saturating_add(SEARCH_MAX_BYTES));
        let q_lower = self.search_query_lower.clone();
        let q_ascii = q_lower.is_ascii();
        let q_exact_utf8 = !q_ascii && q_lower == self.search_query;
        let mut hits = Vec::new();
        let mut found_hits = Vec::new();
        let mut row = 0u64;
        let mut line_no = 1usize;
        let mut at = lines.start;

        while at < limit && hits.len() < SEARCH_MAX_HITS {
            let (end, next) = lines.line_at(bytes, at);
            let raw = &bytes[at..end];
            let maybe = match lines.encoding {
                Encoding::Utf8 if q_ascii => {
                    raw.len() >= q_lower.len()
                        && raw.windows(q_lower.len()).any(|w| w.eq_ignore_ascii_case(q_lower.as_bytes()))
                }
                Encoding::Utf8 if q_exact_utf8 => memchr::memmem::find(raw, q_lower.as_bytes()).is_some(),
                Encoding::Utf8 => !raw.is_ascii(),
                _ => true,
            };
            if maybe {
                let decoded = lines.encoding.decode(raw);
                let matches = find_matches_ci(&decoded, &q_lower);
                let pieces = met.wrap.rows(&decoded);
                if !matches.is_empty() {
                    for mr in matches {
                        if hits.len() >= SEARCH_MAX_HITS {
                            break;
                        }
                        let piece_idx = pieces
                            .iter()
                            .position(|p| mr.start < p.end)
                            .unwrap_or(0);
                        let hit_row = row + piece_idx as u64;
                        let y = (met.margin as i64 + hit_row as i64 * met.lh as i64).min(i32::MAX as i64) as i32;
                        found_hits.push((at, mr.start, mr.end));
                        hits.push(SearchHit { y, page: None, label: Some(format!("第 {line_no} 行")) });
                    }
                }
                row += pieces.len() as u64;
            } else {
                row += lines.rows_of(raw);
            }
            if next > end {
                line_no += 1;
            }
            if next <= at {
                break;
            }
            at = next;
        }
        self.search_hits = found_hits;
        hits
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        if query.is_empty() {
            self.search_query.clear();
            self.search_query_lower.clear();
            self.search_active = None;
            self.search_hits.clear();
            return;
        }
        let changed = self.search_query != query;
        if changed {
            self.search_query = query.to_string();
            self.search_query_lower = query.to_lowercase();
            self.search_hits.clear();
        }
        self.search_active = active;
        if active.is_some() && (changed || self.search_hits.is_empty()) {
            let need = active.unwrap().saturating_add(1).min(SEARCH_MAX_HITS);
            let lines = self.lines();
            let bytes = self.map.as_deref().unwrap_or(&[]);
            let limit = bytes.len().min(lines.start.saturating_add(SEARCH_MAX_BYTES));
            let q_lower = self.search_query_lower.clone();
            let q_ascii = q_lower.is_ascii();
            let q_exact_utf8 = !q_ascii && q_lower == self.search_query;
            let mut found = Vec::new();
            let mut at = lines.start;
            while at < limit && found.len() < need {
                let (end, next) = lines.line_at(bytes, at);
                let raw = &bytes[at..end];
                let maybe = match lines.encoding {
                    Encoding::Utf8 if q_ascii => {
                        raw.len() >= q_lower.len()
                            && raw.windows(q_lower.len()).any(|w| w.eq_ignore_ascii_case(q_lower.as_bytes()))
                    }
                    Encoding::Utf8 if q_exact_utf8 => memchr::memmem::find(raw, q_lower.as_bytes()).is_some(),
                    Encoding::Utf8 => !raw.is_ascii(),
                    _ => true,
                };
                if maybe {
                    let decoded = lines.encoding.decode(raw);
                    for mr in find_matches_ci(&decoded, &q_lower) {
                        found.push((at, mr.start, mr.end));
                        if found.len() >= need {
                            break;
                        }
                    }
                }
                if next <= at {
                    break;
                }
                at = next;
            }
            self.search_hits = found;
        }
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let pal = theme::palette();
        let ui = theme::ui_colors();
        let met = self.layout_metrics(vp, m, &pal);
        let style = met.style;
        let lh = met.lh;
        let margin = met.margin;
        let wrap = met.wrap;
        self.sync_wrap(wrap);
        self.refresh_outline_ys(lh, margin, wrap);
        if self.max_line_font != style.size {
            self.max_line_w = 0;
            self.max_line_font = style.size;
        }
        let lines = self.lines();

        // Rows overlapping the window, counted from the top of the text.
        let top = (vp.scroll_y - margin).max(0) as u64 / lh as u64;
        let last = vp.scroll_y.saturating_add(vp.height - margin).max(0) as u64 / lh as u64;

        let scroll_x = if self.wrap_enabled { 0 } else { vp.scroll_x.max(0) };
        let is_diff = !vp.text_only && self.flavor() == Some(Flavor::Diff);
        let mut items = Vec::new();
        let mut gutter_rows: Vec<(i32, usize)> = Vec::new();
        let mut diff_fills: Vec<(i32, Color)> = Vec::new();
        let mut search_fills: Vec<(Rect, bool)> = Vec::new();
        let active_hit = self.search_active.and_then(|i| self.search_hits.get(i).copied());
        let search_on = !vp.text_only && !self.search_query_lower.is_empty();

        if let Some((mut at, mut skip)) = self.locate(top) {
            let mut state = if self.syntax.carries_state() { self.state_before(at) } else { State::Text };
            let (mut cur_line_no, mut cur_is_start) = if (met.gutter_w > 0 || is_diff) && !vp.text_only {
                self.line_number_at(at)
            } else {
                (1, true)
            };
            let mut row = top;
            let len = self.bytes().len();
            while row <= last && at < len {
                let (end, next) = lines.line_at(self.bytes(), at);
                let line = lines.encoding.decode(&self.bytes()[at..end]);
                let spans = syntax::spans(self.syntax, &line, &mut state);
                let diff_bg = if is_diff && cur_is_start {
                    syntax::code::diff_line_kind(&line).map(|k| match (k, pal.dark) {
                        (DiffLine::Added, false) => Color::hex(0xE8F8EC),
                        (DiffLine::Added, true) => Color::hex(0x1A3322),
                        (DiffLine::Removed, false) => Color::hex(0xFDECEC),
                        (DiffLine::Removed, true) => Color::hex(0x381E20),
                        (DiffLine::Hunk, false) => Color::hex(0xEBF4FF),
                        (DiffLine::Hunk, true) => Color::hex(0x1C2B3E),
                    })
                } else {
                    None
                };
                let line_matches = if search_on {
                    find_matches_ci(&line, &self.search_query_lower)
                } else {
                    Vec::new()
                };
                for (i, piece) in wrap.rows(&line).into_iter().enumerate().skip(skip as usize) {
                    if row > last {
                        break;
                    }
                    let y = margin + (row as i64 * lh as i64 - vp.scroll_y as i64) as i32;
                    let text_slice = &line[piece.clone()];
                    let draw_w = if self.wrap_enabled {
                        met.text_w
                    } else {
                        let lw = m.text_width(text_slice, &style);
                        self.max_line_w = self.max_line_w.max(lw);
                        lw.max(met.text_w) + wrap.advance
                    };
                    let rect = Rect::new(met.text_x - scroll_x, y, draw_w, lh);
                    if i == 0 && cur_is_start && met.gutter_w > 0 && !vp.text_only {
                        gutter_rows.push((y, cur_line_no));
                    }
                    if let Some(bg) = diff_bg {
                        diff_fills.push((y, bg));
                    }
                    if !line_matches.is_empty() {
                        for mr in &line_matches {
                            if mr.end <= piece.start || mr.start >= piece.end {
                                continue;
                            }
                            let s = mr.start.max(piece.start) - piece.start;
                            let e = mr.end.min(piece.end) - piece.start;
                            let hx = rect.x + m.text_width(&text_slice[..s], &style);
                            let hw = m.text_width(&text_slice[s..e], &style).max(2);
                            let is_active = active_hit == Some((at, mr.start, mr.end));
                            search_fills.push((Rect::new(hx, y, hw, lh), is_active));
                        }
                    }
                    let segments = segments(&spans, piece.clone(), style.color);
                    // Rows after a line's first are the rest of it, wrapped to fit.
                    items.push((rect, text_slice.to_string(), segments, piece.start, i > 0));
                    row += 1;
                }
                skip = 0;
                if next > end {
                    cur_line_no += 1;
                    cur_is_start = true;
                } else {
                    cur_is_start = false;
                }
                at = next;
            }
        }

        let rows = self.index.rows_estimate(self.bytes().len());
        let height = (rows as i64 * lh as i64 + 2 * margin as i64).min(i32::MAX as i64) as i32;
        let extent_w = if self.wrap_enabled {
            vp.width
        } else {
            (met.text_x + self.max_line_w + margin).max(vp.width)
        };
        let steps = Steps { line_x: (wrap.advance * 4).max(lh), line_y: lh, page_y: (vp.height - lh).max(lh), wheel_y: 3 * lh };
        let mut f = Frame::new(pal.paper, Size { width: extent_w, height }, steps);

        // Full-width subtle diff row tints sit behind search highlights and text.
        if !diff_fills.is_empty() {
            let fill_x = met.gutter_w;
            let fill_w = (vp.width - fill_x).max(0);
            if fill_w > 0 {
                for (y, bg) in diff_fills {
                    f.fill(Rect::new(fill_x, y, fill_w, lh), bg);
                }
            }
        }

        // Search highlight fills sit cleanly behind the text.
        if !search_fills.is_empty() {
            let (hl_normal, hl_active) = if pal.dark {
                (Color::hex(0x5C4B16), Color::hex(0x8C6818))
            } else {
                (Color::hex(0xFFF0A6), Color::hex(0xFFBF47))
            };
            for (r, active) in search_fills {
                f.fill(r, if active { hl_active } else { hl_normal });
            }
        }

        // Syntax colours have their own dark set (VS Code's Dark+).
        let dark = pal.dark;
        for (rect, text, segments, base, wrapped) in items {
            let style = if wrapped { TextStyle { wrapped: Wrapped::Join, ..style } } else { style };
            if segments.is_empty() {
                f.text(rect, text, style);
                continue;
            }
            // Measure each token's real pixel width so CJK characters inside strings/comments
            // never collide with or clip the following syntax token.
            let mut cx = rect.x;
            for (range, color) in segments {
                let color = if dark && color != style.color { syntax::dark(self.syntax, color) } else { color };
                let (from, to) = (range.start - base, range.end - base);
                let s = &text[from..to];
                let seg_style = style.colored(color);
                let sw = m.text_width(s, &seg_style);
                f.text(Rect::new(cx, rect.y, sw + 2, rect.h), s, seg_style);
                cx += sw;
            }
        }

        // Pinned line-number gutter for source code files (omitted in `text_only` selection views).
        if met.gutter_w > 0 && !vp.text_only {
            f.fill(Rect::new(0, 0, met.gutter_w, vp.height), ui.toc_bg);
            f.fill(Rect::new(met.gutter_w - 1, 0, 1, vp.height), ui.border);
            let num_style = TextStyle { align: Align::Right, color: ui.text_muted, ..style };
            let num_w = (met.gutter_w - met.gutter_pad).max(1);
            for (y, line_no) in gutter_rows {
                f.text(Rect::new(0, y, num_w, lh), line_no.to_string(), num_style);
            }
        }
        f
    }
}

/// `piece` of a line split into runs of one colour, from the line's coloured `spans`; empty
/// if nothing in it is coloured. Ranges are into the line; uncoloured runs are `plain`.
fn segments(spans: &[(std::ops::Range<usize>, Color)], piece: std::ops::Range<usize>, plain: Color) -> Vec<(std::ops::Range<usize>, Color)> {
    let mut out: Vec<(std::ops::Range<usize>, Color)> = Vec::new();
    let mut push = |r: std::ops::Range<usize>, c: Color| {
        if r.is_empty() {
            return;
        }
        match out.last_mut() {
            Some((last, lc)) if *lc == c && last.end == r.start => last.end = r.end,
            _ => out.push((r, c)),
        }
    };
    let mut at = piece.start;
    let mut any = false;
    for (r, c) in spans {
        if r.end <= piece.start || r.start >= piece.end {
            continue;
        }
        any = true;
        let (s, e) = (r.start.max(piece.start), r.end.min(piece.end));
        push(at..s, plain);
        push(s..e, *c);
        at = e;
    }
    if !any {
        return Vec::new();
    }
    push(at..piece.end, plain);
    out
}

fn clamp_outline_title(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= OUTLINE_MAX_TITLE_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(OUTLINE_MAX_TITLE_CHARS - 1).collect();
    out.push('…');
    out
}

/// Extracts bounded structured outline entries (first 512 KiB / 120 entries) for JSON
/// (top-level `"key":`), YAML (top-level `key:`), and TOML/INI (`[section]`).
fn extract_outline(bytes: &[u8], lines: Lines, syntax: Syntax) -> Vec<OutlineEntry> {
    if bytes.is_empty() {
        return Vec::new();
    }
    match syntax {
        Syntax::Json => extract_json_outline(bytes, lines),
        Syntax::Code(i) => match syntax::code::LANGS.get(i as usize).map(|l| l.flavor) {
            Some(Flavor::Yaml) => extract_yaml_outline(bytes, lines),
            Some(Flavor::Ini) => extract_ini_outline(bytes, lines),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn extract_json_outline(bytes: &[u8], lines: Lines) -> Vec<OutlineEntry> {
    let limit = bytes.len().min(lines.start.saturating_add(OUTLINE_MAX_BYTES));
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    let mut bracket_depth = 0i32;
    let mut in_block_comment = false;
    let mut at = lines.start;
    let mut line_idx = 0usize;

    while at < limit && out.len() < OUTLINE_MAX_ITEMS {
        let (end, next) = lines.line_at(bytes, at);
        let line = lines.encoding.decode(&bytes[at..end]);
        let b = line.as_bytes();
        let mut i = 0usize;
        while i < b.len() && out.len() < OUTLINE_MAX_ITEMS {
            if in_block_comment {
                if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            match b[i] {
                b'/' if b.get(i + 1) == Some(&b'/') => break,
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    in_block_comment = true;
                    i += 2;
                }
                b'"' => {
                    let top_level = brace_depth == 1 && bracket_depth == 0;
                    let s_start = i + 1;
                    i += 1;
                    while i < b.len() {
                        if b[i] == b'\\' && i + 1 < b.len() {
                            i += 2;
                        } else if b[i] == b'"' {
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    let s_end = i.min(b.len());
                    if i < b.len() && b[i] == b'"' {
                        i += 1;
                    }
                    if top_level && s_end > s_start {
                        let mut k = i;
                        while k < b.len() && b[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if b.get(k) == Some(&b':') {
                            let title = clamp_outline_title(&line[s_start..s_end]);
                            if !title.is_empty() {
                                out.push(OutlineEntry { level: 1, title, byte_off: at, line_idx });
                            }
                        }
                    }
                }
                b'{' => {
                    brace_depth += 1;
                    i += 1;
                }
                b'}' => {
                    brace_depth = (brace_depth - 1).max(0);
                    i += 1;
                }
                b'[' => {
                    bracket_depth += 1;
                    i += 1;
                }
                b']' => {
                    bracket_depth = (bracket_depth - 1).max(0);
                    i += 1;
                }
                _ => i += 1,
            }
        }
        if next > end {
            line_idx += 1;
        }
        if next <= at {
            break;
        }
        at = next;
    }
    out
}

fn extract_yaml_outline(bytes: &[u8], lines: Lines) -> Vec<OutlineEntry> {
    let limit = bytes.len().min(lines.start.saturating_add(OUTLINE_MAX_BYTES));
    let mut out = Vec::new();
    let mut at = lines.start;
    let mut line_idx = 0usize;

    while at < limit && out.len() < OUTLINE_MAX_ITEMS {
        let (end, next) = lines.line_at(bytes, at);
        let line = lines.encoding.decode(&bytes[at..end]);
        let b = line.as_bytes();
        // Top-level YAML keys start at column 0 and are not comments, markers, or list items.
        if let Some(&first) = b.first() {
            if !first.is_ascii_whitespace()
                && !matches!(first, b'#' | b'-' | b'&' | b'*' | b'!' | b'%' | b'?')
                && !line.starts_with("...")
            {
                let key = if first == b'"' || first == b'\'' {
                    let mut i = 1usize;
                    while i < b.len() {
                        if first == b'"' && b[i] == b'\\' && i + 1 < b.len() {
                            i += 2;
                        } else if b[i] == first {
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    if i < b.len() && b[i] == first {
                        let mut k = i + 1;
                        while k < b.len() && matches!(b[k], b' ' | b'\t') {
                            k += 1;
                        }
                        if b.get(k) == Some(&b':')
                            && b.get(k + 1).is_none_or(|&c| c.is_ascii_whitespace())
                        {
                            Some(&line[1..i])
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    let mut found = None;
                    for (pos, &ch) in b.iter().enumerate() {
                        if ch == b'#' && pos > 0 && b[pos - 1].is_ascii_whitespace() {
                            break;
                        }
                        if ch == b':' && b.get(pos + 1).is_none_or(|&c| c.is_ascii_whitespace()) {
                            found = Some(&line[..pos]);
                            break;
                        }
                    }
                    found
                };
                if let Some(k) = key {
                    let title = clamp_outline_title(k);
                    if !title.is_empty() {
                        out.push(OutlineEntry { level: 1, title, byte_off: at, line_idx });
                    }
                }
            }
        }
        if next > end {
            line_idx += 1;
        }
        if next <= at {
            break;
        }
        at = next;
    }
    out
}

fn parse_ini_section_header(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let b = trimmed.as_bytes();
    let double = trimmed.starts_with("[[");
    let start = if double { 2 } else { 1 };
    let mut i = start;
    let mut quote = 0u8;
    let mut dots = 0u8;
    let mut has_unquoted_comma = false;
    let mut close_pos = None;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if quote == b'"' && c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'.' {
            dots = dots.saturating_add(1);
        } else if c == b',' {
            has_unquoted_comma = true;
        } else if c == b']' {
            if double {
                if b.get(i + 1) == Some(&b']') {
                    close_pos = Some((i, i + 2));
                    break;
                }
            } else {
                close_pos = Some((i, i + 1));
                break;
            }
        }
        i += 1;
    }
    let (inner_end, after_close) = close_pos?;
    if has_unquoted_comma {
        return None;
    }
    let tail = trimmed[after_close..].trim();
    if !tail.is_empty() && !tail.starts_with('#') && !tail.starts_with(';') {
        return None;
    }
    let title = clamp_outline_title(&trimmed[start..inner_end]);
    if title.is_empty() {
        return None;
    }
    let level = (1u8.saturating_add(dots)).min(3);
    Some((level, title))
}

fn extract_ini_outline(bytes: &[u8], lines: Lines) -> Vec<OutlineEntry> {
    let limit = bytes.len().min(lines.start.saturating_add(OUTLINE_MAX_BYTES));
    let mut out = Vec::new();
    let mut at = lines.start;
    let mut line_idx = 0usize;

    while at < limit && out.len() < OUTLINE_MAX_ITEMS {
        let (end, next) = lines.line_at(bytes, at);
        let line = lines.encoding.decode(&bytes[at..end]);
        if let Some((level, title)) = parse_ini_section_header(&line) {
            out.push(OutlineEntry { level, title, byte_off: at, line_idx });
        }
        if next > end {
            line_idx += 1;
        }
        if next <= at {
            break;
        }
        at = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{FixedMeasure, Item};

    struct CjkMeasure;

    impl Measure for CjkMeasure {
        fn text_width(&self, text: &str, style: &TextStyle) -> i32 {
            let narrow = (style.size as f32 * 0.6).ceil() as i32;
            let wide = narrow * 2;
            text.chars().map(|c| if is_wide_char(c) { wide } else { narrow }).sum()
        }
        fn line_height(&self, style: &TextStyle) -> i32 {
            FixedMeasure.line_height(style)
        }
    }

    fn doc_of(text: &str, ext: &str) -> TextDocument {
        from_bytes(Some(FileBytes::Owned(text.as_bytes().to_vec().into_boxed_slice())), ext)
    }

    #[test]
    fn cjk_lines_wrap_using_wide_width_and_syntax_tokens_never_overlap() {
        let mut plain = doc_of(&"中文排版测试".repeat(12), "txt");
        let f = plain.view(&Viewport::new(200, 400), &CjkMeasure);
        assert!(f.texts().len() > 2, "CJK line must wrap cleanly: {:?}", f.texts());
        for item in &f.items {
            if let Item::Text { rect, text, style } = item {
                assert!(CjkMeasure.text_width(text.trim_end(), style) <= rect.w, "row overflowed: {text:?}");
            }
        }

        let mut json = doc_of("{\"名称\": \"中文测试内容\", \"ok\": true}\n", "json");
        let jf = json.view(&Viewport::new(800, 200), &CjkMeasure);
        let segs: Vec<(i32, i32, &str)> = jf
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Text { rect, text, style } => Some((rect.x, rect.x + CjkMeasure.text_width(text, style), text.as_str())),
                _ => None,
            })
            .collect();
        for w in segs.windows(2) {
            assert!(w[1].0 >= w[0].1, "syntax tokens overlapped: {segs:?}");
        }
    }

    #[test]
    fn code_files_show_gutter_and_omit_it_in_text_only_views() {
        let mut rs = doc_of("fn main() {\n    let x = 1;\n}\n", "rs");
        let vp = Viewport::new(600, 300);
        let f = rs.view(&vp, &FixedMeasure);
        assert!(f.texts().contains(&"1") && f.texts().contains(&"2") && f.texts().contains(&"3"), "{:?}", f.texts());
        let tf = rs.view(&vp.text(), &FixedMeasure);
        assert!(!tf.texts().contains(&"2"), "text_only view must not copy line numbers: {:?}", tf.texts());
    }

    #[test]
    fn toggle_wrap_encoding_label_and_search_work() {
        let mut doc = doc_of(&format!("hello world\n{}\n第二行测试\n", "a".repeat(200)), "txt");
        assert_eq!(doc.encoding_label(), Some("UTF-8"));
        let vp = Viewport::new(300, 400);
        let wrapped = doc.view(&vp, &FixedMeasure);
        assert_eq!(wrapped.extent.width, 300);
        assert_eq!(doc.toggle_wrap(), Some(false));
        let unwrapped = doc.view(&vp, &FixedMeasure);
        assert!(unwrapped.extent.width > 300, "unwrapped text expands horizontal extent: {:?}", unwrapped.extent);

        let hits = doc.search("测试", &vp, &FixedMeasure);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].label.as_deref(), Some("第 3 行"));
        doc.set_search_highlight("测试", Some(0));
        let hf = doc.view(&vp, &FixedMeasure);
        assert!(hf.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == Color::hex(0xFFBF47))));
    }

    #[test]
    fn diff_files_paint_subtle_row_shading_in_light_and_dark_modes() {
        let diff = "\
--- a/foo.rs
+++ b/foo.rs
@@ -1,3 +1,3 @@
 fn main() {
-    old();
+    new();
 }
";
        let prev_dark = theme::is_dark();
        let vp = Viewport::new(600, 400);

        theme::set_dark(false);
        let mut doc = doc_of(diff, "diff");
        let lf = doc.view(&vp, &FixedMeasure);
        let light_fills: Vec<Color> = lf
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Fill { color, rect } if rect.w > 100 => Some(*color),
                _ => None,
            })
            .collect();
        assert!(light_fills.contains(&Color::hex(0xE8F8EC)), "added green tint missing: {light_fills:?}");
        assert!(light_fills.contains(&Color::hex(0xFDECEC)), "removed red tint missing: {light_fills:?}");
        assert!(light_fills.contains(&Color::hex(0xEBF4FF)), "hunk blue tint missing: {light_fills:?}");
        // +++ / --- file headers must not get added/removed shading (only 1 added, 1 removed, 1 hunk).
        assert_eq!(light_fills.len(), 3, "only hunk/removed/added rows get shading: {light_fills:?}");

        theme::set_dark(true);
        let df = doc.view(&vp, &FixedMeasure);
        let dark_fills: Vec<Color> = df
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Fill { color, rect } if rect.w > 100 => Some(*color),
                _ => None,
            })
            .collect();
        assert!(dark_fills.contains(&Color::hex(0x1A3322)), "dark added tint: {dark_fills:?}");
        assert!(dark_fills.contains(&Color::hex(0x381E20)), "dark removed tint: {dark_fills:?}");
        assert!(dark_fills.contains(&Color::hex(0x1C2B3E)), "dark hunk tint: {dark_fills:?}");
        theme::set_dark(prev_dark);
    }

    #[test]
    fn modern_chrome_enables_line_gutter_for_json_xml_and_log() {
        let prev_legacy = super::super::page_stack::legacy_chrome();
        let vp = Viewport::new(600, 300);

        super::super::page_stack::set_show_label(false);
        for (ext, body) in [
            ("json", "{\n  \"a\": 1\n}\n"),
            ("xml", "<root>\n  <x/>\n</root>\n"),
            ("log", "INFO start\nWARN retry\n"),
        ] {
            let mut doc = doc_of(body, ext);
            let f = doc.view(&vp, &FixedMeasure);
            assert!(f.texts().contains(&"1") && f.texts().contains(&"2"), "{ext} gutter missing: {:?}", f.texts());
            let tf = doc.view(&vp.text(), &FixedMeasure);
            assert!(!tf.texts().contains(&"2"), "{ext} text_only leaked gutter: {:?}", tf.texts());
        }

        // Legacy chrome keeps JSON/XML/log gutter off for legacy test compatibility.
        super::super::page_stack::set_show_label(true);
        let mut log_doc = doc_of("INFO start\nWARN retry\n", "log");
        assert!(!log_doc.view(&vp, &FixedMeasure).texts().contains(&"1"));

        super::super::page_stack::set_show_label(prev_legacy);
    }

    #[test]
    fn structured_outline_extracts_json_yaml_and_toml_ini_with_exact_y() {
        let vp = Viewport::new(800, 500);

        let mut json = doc_of("{\n  \"name\": \"qview\",\n  \"nested\": {\n    \"inner\": 1\n  },\n  \"version\": \"1.0\"\n}\n", "json");
        let _ = json.view(&vp, &FixedMeasure);
        let jo: Vec<(u8, String)> = json.outline().into_iter().map(|o| (o.level, o.title)).collect();
        assert_eq!(jo, vec![(1, "name".into()), (1, "nested".into()), (1, "version".into())]);
        let j_items = json.outline();
        assert!(j_items[1].target_y > j_items[0].target_y && j_items[2].target_y > j_items[1].target_y);

        let mut yaml = doc_of("# header\n---\nname: qview\nservices:\n  web:\n    port: 80\n\"quoted:key\": true\n", "yaml");
        let _ = yaml.view(&vp, &FixedMeasure);
        let yo: Vec<(u8, String)> = yaml.outline().into_iter().map(|o| (o.level, o.title)).collect();
        assert_eq!(yo, vec![(1, "name".into()), (1, "services".into()), (1, "quoted:key".into())]);

        let mut toml = doc_of("[package]\nname = \"qview\"\n[[bin]]\nname = \"qview\"\n[target.'cfg(windows)'.dependencies]\nwin = \"1\"\n", "toml");
        let _ = toml.view(&vp, &FixedMeasure);
        let to: Vec<(u8, String)> = toml.outline().into_iter().map(|o| (o.level, o.title)).collect();
        assert_eq!(
            to,
            vec![
                (1, "package".into()),
                (1, "bin".into()),
                (3, "target.'cfg(windows)'.dependencies".into()),
            ]
        );

        // Cap at OUTLINE_MAX_ITEMS (120).
        let mut big = String::new();
        for i in 0..200 {
            big.push_str(&format!("[sec_{i}]\nk = {i}\n"));
        }
        let ini = doc_of(&big, "ini");
        assert_eq!(ini.outline().len(), OUTLINE_MAX_ITEMS);
    }

    #[test]
    fn small_utf8_text_edit_roundtrip_bom_crlf_and_undo_redo() {
        let raw = b"\xEF\xBB\xBF[app]\r\nname = \"old\"\r\nport = 8080\r\n";
        let mut doc = from_bytes(Some(FileBytes::Owned(raw.to_vec().into_boxed_slice())), "toml");
        assert!(doc.supports_edit());
        assert!(!doc.edit_dirty());

        let vp = Viewport::new(700, 400);
        let f = doc.view(&vp, &FixedMeasure);
        let line2_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text.contains("name") => Some(*rect),
                _ => None,
            })
            .expect("line 2");
        let hit = doc.edit_hit_at(&vp, &FixedMeasure, line2_rect.x + 2, line2_rect.y + 2).expect("edit hit");
        assert!(hit.whole_doc);
        assert!(hit.mono);
        assert_eq!(hit.span.kind, EditBlockKind::WholeText);
        assert_eq!(hit.text, "[app]\nname = \"old\"\nport = 8080\n");
        assert!(hit.caret_utf16 >= 6, "clicked line 2 should place caret past `[app]\\n`: {}", hit.caret_utf16);

        let updated = "[app]\nname = \"new\"\n[server]\nport = 9090\n";
        assert!(doc.apply_edit_span(&hit.span, updated));
        assert!(doc.edit_dirty());
        assert_eq!(
            doc.edit_save_bytes().unwrap(),
            b"\xEF\xBB\xBF[app]\r\nname = \"new\"\r\n[server]\r\nport = 9090\r\n"
        );
        // View & structured outline immediately reflect updated buffer.
        let f2 = doc.view(&vp, &FixedMeasure);
        assert!(f2.texts().join(" ").contains("9090"));
        let titles: Vec<String> = doc.outline().into_iter().map(|o| o.title).collect();
        assert_eq!(titles, vec!["app".to_string(), "server".to_string()]);

        // Undo / redo / mark_edit_saved / discard_edits.
        assert!(doc.edit_undo());
        assert!(!doc.edit_dirty());
        assert_eq!(doc.edit_save_bytes().unwrap(), raw);
        assert!(doc.edit_redo());
        assert!(doc.edit_dirty());
        doc.mark_edit_saved();
        assert!(!doc.edit_dirty());

        let t2 = doc.edit_first_target(&vp, &FixedMeasure).unwrap();
        assert!(doc.apply_edit_span(&t2.span, "[temp]\n"));
        assert!(doc.edit_dirty());
        assert!(doc.discard_edits());
        assert!(!doc.edit_dirty());
        assert_eq!(
            doc.edit_save_bytes().unwrap(),
            b"\xEF\xBB\xBF[app]\r\nname = \"new\"\r\n[server]\r\nport = 9090\r\n"
        );

        // Oversized, binary (NUL), non-UTF8, or capped (`offering`) files do not enable editing.
        let big = vec![b'a'; EDIT_MAX_BYTES + 1];
        assert!(!from_bytes(Some(FileBytes::Owned(big.into_boxed_slice())), "txt").supports_edit());
        assert!(!from_bytes(Some(FileBytes::Owned(b"abc\0def".to_vec().into_boxed_slice())), "txt").supports_edit());
        assert!(!from_bytes(Some(FileBytes::Owned(b"caf\xE9".to_vec().into_boxed_slice())), "txt").supports_edit());
        let offered = doc_of("small", "txt").offering(super::super::show_all::cost_of(Some(10), 1, 100));
        assert!(!offered.supports_edit());
    }

    #[test]
    fn minified_prettified_json_disallowed_scripts_and_eager_mmap_release() {
        // Minified JSON (> 200 bytes on a single line) gets auto-prettified -> editing MUST be disabled.
        let minified = format!(
            "{{\"key\":\"{}\",\"items\":[1,2,3,4,5,6,7,8,9,10],\"ok\":true}}",
            "v".repeat(220)
        );
        assert!(syntax::looks_minified(minified.as_bytes()));
        let pretty_json = doc_of(&minified, "json");
        assert!(!pretty_json.supports_edit(), "auto-prettified JSON must not allow editing");

        // Normally formatted JSON remains editable.
        let formatted_json = doc_of("{\n  \"key\": \"value\",\n  \"ok\": true\n}\n", "json");
        assert!(formatted_json.supports_edit());

        // Disallowed executable script extensions like `.ps1` must not allow editing.
        assert!(!doc_of("Write-Host 'hi'\n", "ps1").supports_edit());

        // Opening an editable file on disk via Mmap and entering edit mode eagerly materializes Owned bytes.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "qview-text-mmap-release-{}-{}.txt",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&path, b"hello world\n").unwrap();
        struct Clean(PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _clean = Clean(path.clone());

        let mut mapped_doc = open_text(&path, &OpenContext::default()).unwrap();
        assert!(mapped_doc.supports_edit());
        assert!(matches!(mapped_doc.map, Some(FileBytes::Mapped(_))));
        let target = mapped_doc.edit_first_target(&Viewport::new(600, 300), &FixedMeasure);
        assert!(target.is_some());
        assert!(
            matches!(mapped_doc.map, Some(FileBytes::Owned(_))),
            "ensure_edit must release FileBytes::Mapped before disk save"
        );
    }
}
