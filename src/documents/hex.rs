//! Virtualized O(1)-RAM 3-column Hex + ASCII binary viewer.
//!
//! Maps the file via [`super::map_file`] without copying multi-hundred-megabyte binaries into
//! heap memory, and renders only the 16-byte rows overlapping the current viewport. Supports
//! full text selection/copying, light/dark theme tokens, and dual `Ctrl+F` search (raw hex
//! byte patterns via `memchr::memmem` + case-insensitive ASCII/UTF-8 fallback) with synced
//! highlights across both the hex and ASCII columns.

use std::path::Path;

use crate::host_frame::mix;

use super::{
    file_access, theme, Align, Color, Document, Family, FileBytes, Frame, Measure, OpenContext, Rect, SearchHit, Selectable, Size, Steps, TextStyle, Viewport,
};

const BYTES_PER_ROW: usize = 16;
const FONT: i32 = 13;
const SEARCH_MAX_HITS: usize = 500;
const SEARCH_MAX_BYTES: usize = 32 * 1024 * 1024;
const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";
const COL_HEADERS: [&str; 16] = [
    "00", "01", "02", "03", "04", "05", "06", "07",
    "08", "09", "0A", "0B", "0C", "0D", "0E", "0F",
];

/// Opens `path` as a memory-mapped virtualized 3-column Hex + ASCII inspector.
pub fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let file = file_access::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.is_dir() {
        return Err("无法按 Hex 查看文件夹".to_string());
    }
    let len = meta.len();
    let map = if len == 0 {
        None
    } else {
        Some(super::map_file(file.file(), ctx).map_err(|e| e.to_string())?)
    };
    Ok(Box::new(HexDocument::from_bytes(map)))
}

pub struct HexDocument {
    map: Option<FileBytes>,
    search_query: String,
    search_active: Option<usize>,
    /// Sorted, non-overlapping `(byte_offset, byte_len)` matches for `search_query`.
    search_matches: Vec<(usize, usize)>,
}

impl HexDocument {
    pub(crate) fn from_bytes(map: Option<FileBytes>) -> Self {
        HexDocument {
            map,
            search_query: String::new(),
            search_active: None,
            search_matches: Vec::new(),
        }
    }

    fn bytes(&self) -> &[u8] {
        self.map.as_deref().unwrap_or(&[])
    }
}

struct Metrics {
    style: TextStyle,
    text_h: i32,
    lh: i32,
    text_y_off: i32,
    char_w: i32,
    offset_digits: usize,
    pad_x: i32,
    div1_x: i32,
    hex_x: i32,
    byte_text_w: i32,
    byte_gap: i32,
    mid_gap: i32,
    div2_x: i32,
    ascii_x: i32,
    content_w: i32,
    header_h: i32,
    banner_h: i32,
    sticky_h: i32,
    content_top: i32,
    pad_bot: i32,
    max_scroll_rows: usize,
    truncated: bool,
}

impl Metrics {
    fn compute(vp: &Viewport, m: &dyn Measure, pal: &theme::Palette, total_bytes: usize) -> Self {
        let style = TextStyle { family: Family::Mono, ..TextStyle::sized(vp.px(FONT)).colored(pal.text) };
        let text_h = m.line_height(&style).max(1);
        let lh = (text_h + vp.px(4)).max(text_h + 2).max(1);
        let text_y_off = (lh - text_h) / 2;
        let char_w = m.text_width("0", &style).max(1);

        let offset_digits = if (total_bytes as u64) > 0xFFFF_FFFF { 10 } else { 8 };
        let offset_sample = if offset_digits == 10 { "0000000000" } else { "00000000" };
        let offset_w = m.text_width(offset_sample, &style).max(offset_digits as i32 * char_w);

        let pad_x = vp.px(16);
        let col_gap = vp.px(14);
        let div1_x = pad_x + offset_w + col_gap;
        let hex_x = div1_x + 1 + col_gap;

        let byte_text_w = m.text_width("00", &style).max(2 * char_w);
        let byte_gap = char_w.max(vp.px(6));
        let mid_gap = char_w.max(vp.px(8));
        let hex_total_w = 16 * byte_text_w + 15 * byte_gap + mid_gap;

        let div2_x = hex_x + hex_total_w + col_gap;
        let ascii_x = div2_x + 1 + col_gap;
        let ascii_total_w = m.text_width("MMMMMMMMMMMMMMMM", &style).max(16 * char_w);
        let content_w = ascii_x + ascii_total_w + pad_x;

        let header_h = (lh + vp.px(8)).max(vp.px(28));
        let pad_bot = vp.px(12);
        let total_rows = total_bytes.div_ceil(BYTES_PER_ROW);
        let base_top = header_h + vp.px(4);
        let plain_max_rows = ((i32::MAX as i64 - base_top as i64 - pad_bot as i64) / lh as i64).max(1) as usize;
        let truncated = total_rows > plain_max_rows;
        let banner_h = if truncated { (lh + vp.px(6)).max(vp.px(24)) } else { 0 };
        let sticky_h = header_h + banner_h;
        let content_top = sticky_h + vp.px(4);
        let max_scroll_rows = ((i32::MAX as i64 - content_top as i64 - pad_bot as i64) / lh as i64).max(1) as usize;

        Metrics {
            style,
            text_h,
            lh,
            text_y_off,
            char_w,
            offset_digits,
            pad_x,
            div1_x,
            hex_x,
            byte_text_w,
            byte_gap,
            mid_gap,
            div2_x,
            ascii_x,
            content_w,
            header_h,
            banner_h,
            sticky_h,
            content_top,
            pad_bot,
            max_scroll_rows,
            truncated,
        }
    }

    fn hex_col_x(&self, col: usize) -> i32 {
        self.hex_x + col as i32 * (self.byte_text_w + self.byte_gap) + if col >= 8 { self.mid_gap } else { 0 }
    }
}

fn format_offset(offset: u64, digits: usize) -> String {
    format!("{offset:0width$X}", width = digits)
}

fn hex_pair_bytes(b: u8) -> [u8; 2] {
    [HEX_DIGITS[(b >> 4) as usize], HEX_DIGITS[(b & 0x0F) as usize]]
}

fn is_printable_ascii(b: u8) -> bool {
    (0x20..=0x7E).contains(&b)
}

/// Parses a hex byte pattern such as `"89 50 4E 47"`, `"89504e47"`, or `"0x4d5a"`.
/// Requires explicit `0x` prefix, whitespace-separated byte tokens (>= 2 bytes), or >= 6
/// contiguous hex chars (>= 3 bytes), so short words/years like `"2026"`, `"dead"`, `"cafe"`,
/// or `"1000"` search ASCII cleanly without being misread as raw hex.
fn parse_hex_pattern(query: &str) -> Option<Vec<u8>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut tokens = 0usize;
    let mut has_0x = false;
    for tok in trimmed.split_whitespace() {
        tokens += 1;
        let hex = if let Some(rest) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
            has_0x = true;
            rest
        } else {
            tok
        };
        if hex.is_empty() || !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        for pair in hex.as_bytes().chunks_exact(2) {
            let s = std::str::from_utf8(pair).ok()?;
            out.push(u8::from_str_radix(s, 16).ok()?);
        }
    }
    if has_0x {
        (!out.is_empty()).then_some(out)
    } else if tokens >= 2 {
        (out.len() >= 2).then_some(out)
    } else {
        (out.len() >= 3).then_some(out)
    }
}

/// Dual binary search: raw hex byte pattern first (when valid and >= 2 bytes), falling back to
/// case-insensitive ASCII or raw UTF-8 byte search up to [`SEARCH_MAX_BYTES`] / [`SEARCH_MAX_HITS`].
fn find_raw_matches(bytes: &[u8], query: &str) -> Vec<(usize, usize)> {
    if query.is_empty() || bytes.is_empty() {
        return Vec::new();
    }
    let haystack = &bytes[..bytes.len().min(SEARCH_MAX_BYTES)];

    if let Some(pat) = parse_hex_pattern(query) {
        let mut out = Vec::new();
        let mut next_min = 0usize;
        for pos in memchr::memmem::find_iter(haystack, &pat) {
            if pos < next_min {
                continue;
            }
            out.push((pos, pat.len()));
            next_min = pos + pat.len();
            if out.len() >= SEARCH_MAX_HITS {
                break;
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    let mut out = Vec::new();
    if query.is_ascii() {
        let needle: Vec<u8> = query.bytes().map(|b| b.to_ascii_lowercase()).collect();
        let qlen = needle.len();
        if qlen == 0 || haystack.len() < qlen {
            return out;
        }
        let first_lo = needle[0];
        let first_hi = first_lo.to_ascii_uppercase();
        let mut i = 0;
        while i + qlen <= haystack.len() && out.len() < SEARCH_MAX_HITS {
            let rel = if first_lo == first_hi {
                memchr::memchr(first_lo, &haystack[i..])
            } else {
                memchr::memchr2(first_lo, first_hi, &haystack[i..])
            };
            let Some(rel) = rel else { break };
            let pos = i + rel;
            if pos + qlen > haystack.len() {
                break;
            }
            if haystack[pos..pos + qlen].eq_ignore_ascii_case(&needle) {
                out.push((pos, qlen));
                i = pos + qlen;
            } else {
                i = pos + 1;
            }
        }
    } else {
        let pat = query.as_bytes();
        let mut next_min = 0usize;
        for pos in memchr::memmem::find_iter(haystack, pat) {
            if pos < next_min {
                continue;
            }
            out.push((pos, pat.len()));
            next_min = pos + pat.len();
            if out.len() >= SEARCH_MAX_HITS {
                break;
            }
        }
    }
    out
}

impl Document for HexDocument {
    fn kind(&self) -> &'static str {
        "hex"
    }

    fn encoding_label(&self) -> Option<&'static str> {
        Some("HEX")
    }

    fn selectable(&mut self) -> Selectable<'_> {
        if self.bytes().is_empty() {
            Selectable::Nothing
        } else {
            Selectable::Text
        }
    }

    fn search(&mut self, query: &str, vp: &Viewport, m: &dyn Measure) -> Vec<SearchHit> {
        self.search_matches.clear();
        if query.is_empty() {
            self.search_query.clear();
            self.search_active = None;
            return Vec::new();
        }
        self.search_query = query.to_string();
        let bytes = self.bytes();
        if bytes.is_empty() {
            return Vec::new();
        }
        let pal = theme::palette();
        let met = Metrics::compute(vp, m, &pal, bytes.len());
        let matches = find_raw_matches(bytes, query);
        let hits = matches
            .iter()
            .map(|&(offset, _)| {
                let row = offset / BYTES_PER_ROW;
                let y = (met.content_top as i64 + row as i64 * met.lh as i64).min(i32::MAX as i64) as i32;
                let label = format!("偏移 0x{}", format_offset(offset as u64, met.offset_digits));
                SearchHit { y, page: None, label: Some(label) }
            })
            .collect();
        self.search_matches = matches;
        hits
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        if query.is_empty() {
            self.search_query.clear();
            self.search_active = None;
            self.search_matches.clear();
            return;
        }
        if self.search_query != query {
            self.search_query = query.to_string();
            self.search_matches = find_raw_matches(self.bytes(), query);
        }
        self.search_active = active;
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let pal = theme::palette();
        let ui = theme::ui_colors();
        let bytes = self.bytes();

        if bytes.is_empty() {
            let mut f = Frame::new(pal.paper, Size { width: vp.width, height: vp.height }, Steps::for_viewport(vp));
            if !vp.text_only {
                let st = TextStyle { align: Align::Center, ..TextStyle::sized(vp.px(13)).colored(ui.text_muted) };
                let lh = m.line_height(&st).max(1);
                let y = (((vp.height - lh) * 44) / 100).max(0);
                f.text(Rect::new(0, y, vp.width, lh), "空文件（0 字节）", st);
            }
            return f;
        }

        let met = Metrics::compute(vp, m, &pal, bytes.len());
        let total_rows = bytes.len().div_ceil(BYTES_PER_ROW).min(met.max_scroll_rows);
        let extent_h = (met.content_top as i64 + total_rows as i64 * met.lh as i64 + met.pad_bot as i64)
            .min(i32::MAX as i64) as i32;
        let extent_w = met.content_w.max(vp.width);
        let steps = Steps {
            line_x: (met.char_w * 4).max(met.lh),
            line_y: met.lh,
            page_y: (vp.height - met.sticky_h - met.lh).max(met.lh),
            wheel_y: 3 * met.lh,
        };
        let mut f = Frame::new(pal.paper, Size { width: extent_w, height: extent_h }, steps);

        let scroll_x = vp.scroll_x.max(0);
        let vis_top_offset = vp.scroll_y as i64 + met.sticky_h as i64 - met.content_top as i64;
        let first_row = (vis_top_offset.max(0) as u64 / met.lh as u64).min(total_rows as u64) as usize;
        let vis_bot_offset = vp.scroll_y as i64 + vp.height as i64 - met.content_top as i64;
        let end_row = if vis_bot_offset <= 0 {
            0
        } else {
            (((vis_bot_offset - 1) / met.lh as i64 + 1) as u64).min(total_rows as u64) as usize
        };

        // Semantic token colors for the 3-column inspector.
        let offset_col = mix(ui.text_muted, ui.accent, 0.35);
        let null_col = mix(ui.text_muted, pal.paper, 0.25);
        let ctrl_col = ui.text_2;
        let high_col = if ui.dark { Color::hex(0x7EA8D4) } else { Color::hex(0x3B6694) };
        let zebra_col = mix(pal.paper, ui.surface, 0.28);
        let (hl_normal, hl_active) = if pal.dark {
            (Color::hex(0x5C4B16), Color::hex(0x8C6818))
        } else {
            (Color::hex(0xFFF0A6), Color::hex(0xFFBF47))
        };

        let offset_style = met.style.colored(offset_col);
        let ascii_print_style = met.style.colored(pal.text);
        let ascii_dim_style = met.style.colored(null_col);

        let vis_start = first_row.saturating_mul(BYTES_PER_ROW);
        let mut match_cursor = if !vp.text_only && !self.search_matches.is_empty() {
            self.search_matches.partition_point(|&(off, len)| off.saturating_add(len) <= vis_start)
        } else {
            self.search_matches.len()
        };

        for row in first_row..end_row {
            let row_start = row * BYTES_PER_ROW;
            let row_end = (row_start + BYTES_PER_ROW).min(bytes.len());
            let row_bytes = &bytes[row_start..row_end];
            let row_y = met.content_top + (row as i64 * met.lh as i64 - vp.scroll_y as i64) as i32;
            if vp.text_only && row_y < met.sticky_h {
                continue;
            }
            let text_y = row_y + met.text_y_off;

            // Subtle zebra striping on odd rows for easier horizontal scanning.
            if !vp.text_only && !row.is_multiple_of(2) {
                f.fill(Rect::new(0, row_y, vp.width, met.lh), zebra_col);
            }

            // Build ASCII preview string and byte-index map once for highlights + text runs.
            let mut ascii_row = String::with_capacity(BYTES_PER_ROW * 2);
            let mut ascii_byte_pos = [0usize; BYTES_PER_ROW + 1];
            for (col, &b) in row_bytes.iter().enumerate() {
                ascii_byte_pos[col] = ascii_row.len();
                ascii_row.push(if is_printable_ascii(b) { b as char } else { '\u{00B7}' });
            }
            ascii_byte_pos[row_bytes.len()] = ascii_row.len();

            // Paint synced amber search highlights behind matched hex bytes AND ASCII characters.
            if !vp.text_only && !self.search_matches.is_empty() {
                while match_cursor < self.search_matches.len() {
                    let (m_off, m_len) = self.search_matches[match_cursor];
                    if m_off.saturating_add(m_len) <= row_start {
                        match_cursor += 1;
                    } else {
                        break;
                    }
                }
                let mut k = match_cursor;
                while k < self.search_matches.len() {
                    let (m_off, m_len) = self.search_matches[k];
                    if m_off >= row_end {
                        break;
                    }
                    let c0 = m_off.saturating_sub(row_start);
                    let c1 = m_off.saturating_add(m_len).min(row_end) - row_start;
                    if c0 < c1 {
                        let hl_col = if self.search_active == Some(k) { hl_active } else { hl_normal };
                        let pad = vp.px(2).min(met.byte_gap / 2);
                        let draw_hex_span = |frame: &mut Frame, a: usize, b: usize| {
                            let x0 = met.hex_col_x(a) - scroll_x - pad;
                            let x1 = met.hex_col_x(b - 1) - scroll_x + met.byte_text_w + pad;
                            frame.fill(Rect::new(x0, row_y, (x1 - x0).max(2), met.lh), hl_col);
                        };
                        if c0 < 8 && c1 > 8 {
                            draw_hex_span(&mut f, c0, 8);
                            draw_hex_span(&mut f, 8, c1);
                        } else {
                            draw_hex_span(&mut f, c0, c1);
                        }
                        let ab0 = ascii_byte_pos[c0];
                        let ab1 = ascii_byte_pos[c1];
                        let ax0 = met.ascii_x - scroll_x + m.text_width(&ascii_row[..ab0], &met.style);
                        let aw = m.text_width(&ascii_row[ab0..ab1], &met.style).max(2);
                        f.fill(Rect::new(ax0, row_y, aw, met.lh), hl_col);
                    }
                    k += 1;
                }
            }

            // Column 1: hex offset.
            let offset_str = format_offset(row_start as u64, met.offset_digits);
            let ow = m.text_width(&offset_str, &offset_style);
            f.text(Rect::new(met.pad_x - scroll_x, text_y, ow + 2, met.text_h), offset_str, offset_style);

            // Column 2: 16 uppercase hex bytes grouped 8 + 8 with semantic color tinting.
            for (col, &b) in row_bytes.iter().enumerate() {
                let col_color = if b == 0x00 {
                    null_col
                } else if is_printable_ascii(b) {
                    pal.text
                } else if b >= 0x80 {
                    high_col
                } else {
                    ctrl_col
                };
                let pair = hex_pair_bytes(b);
                let s = std::str::from_utf8(&pair).unwrap_or("00");
                let bx = met.hex_col_x(col) - scroll_x;
                f.text(Rect::new(bx, text_y, met.byte_text_w + 2, met.text_h), s, met.style.colored(col_color));
            }

            // Column 3: 16-char ASCII preview grouped into contiguous same-style runs so copying
            // produces clean unbroken text with zero spurious inter-character spaces.
            let mut col = 0;
            while col < row_bytes.len() {
                let printable = is_printable_ascii(row_bytes[col]);
                let start_col = col;
                while col < row_bytes.len() && is_printable_ascii(row_bytes[col]) == printable {
                    col += 1;
                }
                let ab0 = ascii_byte_pos[start_col];
                let ab1 = ascii_byte_pos[col];
                let slice = &ascii_row[ab0..ab1];
                let run_style = if printable { ascii_print_style } else { ascii_dim_style };
                let ax = met.ascii_x - scroll_x + m.text_width(&ascii_row[..ab0], &met.style);
                let aw = m.text_width(slice, &run_style);
                f.text(Rect::new(ax, text_y, aw + 2, met.text_h), slice, run_style);
            }
        }

        if !vp.text_only {
            // Subtle 1px vertical dividers between Offset | Hex | ASCII columns.
            let div_h = (vp.height - met.sticky_h).max(0);
            f.fill(Rect::new(met.div1_x - scroll_x, met.sticky_h, 1, div_h), ui.border);
            f.fill(Rect::new(met.div2_x - scroll_x, met.sticky_h, 1, div_h), ui.border);

            // Sticky top header row (drawn last so scrolled rows clip cleanly underneath).
            f.fill(Rect::new(0, 0, vp.width, met.header_h), ui.bar_bg);
            f.fill(Rect::new(0, met.header_h - 1, vp.width, 1), ui.border);

            if met.truncated && met.banner_h > 0 {
                let shown_bytes = (met.max_scroll_rows as u64).saturating_mul(BYTES_PER_ROW as u64);
                let msg = format!(
                    "文件超出单视图滚动上限，仅展示前 {}（共 {}）",
                    super::file_card::size_text_short(shown_bytes),
                    super::file_card::size_text_short(bytes.len() as u64),
                );
                f.fill(Rect::new(0, met.header_h, vp.width, met.banner_h), pal.note_bg);
                f.fill(Rect::new(0, met.sticky_h - 1, vp.width, 1), ui.border);
                let note_style = TextStyle { family: Family::Sans, ..TextStyle::sized(vp.px(11)).colored(pal.note_text) };
                let note_h = m.line_height(&note_style).max(1);
                let note_y = met.header_h + ((met.banner_h - note_h) / 2).max(0);
                f.text(Rect::new(met.pad_x, note_y, (vp.width - 2 * met.pad_x).max(0), note_h), msg, note_style);
            }

            let hdr_sans = TextStyle {
                family: Family::Sans,
                bold: true,
                ..TextStyle::sized(vp.px(11)).colored(ui.text_muted)
            };
            let hdr_sans_h = m.line_height(&hdr_sans).max(1);
            let hdr_sans_y = ((met.header_h - hdr_sans_h) / 2).max(0);
            let hdr_label_w = m.text_width("偏移地址", &hdr_sans);
            f.text(Rect::new(met.pad_x - scroll_x, hdr_sans_y, hdr_label_w + 2, hdr_sans_h), "偏移地址", hdr_sans);

            let hdr_mono = TextStyle { bold: true, color: ui.text_muted, ..met.style };
            let hdr_mono_y = ((met.header_h - met.text_h) / 2).max(0);
            for (col, label) in COL_HEADERS.iter().enumerate() {
                let cx = met.hex_col_x(col) - scroll_x;
                f.text(Rect::new(cx, hdr_mono_y, met.byte_text_w + 2, met.text_h), *label, hdr_mono);
            }
            let ascii_hdr_w = m.text_width("ASCII", &hdr_mono);
            f.text(Rect::new(met.ascii_x - scroll_x, hdr_mono_y, ascii_hdr_w + 2, met.text_h), "ASCII", hdr_mono);
        }

        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{FixedMeasure, Item};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "qlite-hex-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn hex_doc_of(data: &[u8]) -> HexDocument {
        let map = if data.is_empty() {
            None
        } else {
            Some(FileBytes::Owned(data.to_vec().into_boxed_slice()))
        };
        HexDocument::from_bytes(map)
    }

    #[test]
    fn empty_file_shows_muted_empty_state() {
        let dir = TempDir::new("empty");
        let p = dir.join("zero.bin");
        std::fs::write(&p, b"").unwrap();

        let mut doc = open(&p, &OpenContext::default()).expect("open empty file");
        assert_eq!(doc.kind(), "hex");
        assert_eq!(doc.encoding_label(), Some("HEX"));
        assert!(matches!(doc.selectable(), Selectable::Nothing));

        let vp = Viewport::new(800, 500);
        let f = doc.view(&vp, &FixedMeasure);
        assert!(f.texts().contains(&"空文件（0 字节）"), "{:?}", f.texts());
        assert!(doc.search("00", &vp, &FixedMeasure).is_empty());
    }

    #[test]
    fn formats_offsets_hex_bytes_and_ascii_with_color_distinction() {
        let mut data = Vec::new();
        data.extend_from_slice(b"\x89PNG\r\n\x1A\n\x00\x00\x00\rIHDR");
        data.extend_from_slice(b"Hello World!\x00\xFF\xFE\x7F");
        let mut doc = hex_doc_of(&data);
        assert_eq!(doc.kind(), "hex");
        assert_eq!(doc.encoding_label(), Some("HEX"));
        assert!(matches!(doc.selectable(), Selectable::Text));

        let vp = Viewport::new(1000, 400);
        let f = doc.view(&vp, &FixedMeasure);
        let texts = f.texts();
        assert!(texts.contains(&"偏移地址"), "{texts:?}");
        assert!(texts.contains(&"ASCII"), "{texts:?}");
        assert!(texts.contains(&"00000000"), "{texts:?}");
        assert!(texts.contains(&"00000010"), "{texts:?}");
        assert!(texts.contains(&"89") && texts.contains(&"50") && texts.contains(&"4E") && texts.contains(&"47"));
        assert!(texts.contains(&"PNG"), "{texts:?}");
        assert!(texts.contains(&"IHDR"), "{texts:?}");
        assert!(texts.contains(&"Hello World!"), "{texts:?}");

        // Verify semantic color distinction between 00 (null), 50 (printable), and 89 (high byte) in row 0.
        let row0_y = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "00000000" => Some(rect.y),
                _ => None,
            })
            .expect("row 0 offset");
        let row_byte_color = |hex: &str| {
            f.items
                .iter()
                .find_map(|i| match i {
                    Item::Text { rect, text, style } if rect.y == row0_y && text == hex => Some(style.color),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing byte {hex}"))
        };
        let c_null = row_byte_color("00");
        let c_ascii = row_byte_color("50");
        let c_high = row_byte_color("89");
        assert_ne!(c_null, c_ascii);
        assert_ne!(c_high, c_ascii);
        assert_ne!(c_high, c_null);

        // text_only selection view omits sticky header while retaining hex rows.
        let tf = doc.view(&vp.text(), &FixedMeasure);
        assert!(!tf.texts().contains(&"偏移地址"));
        assert!(tf.texts().contains(&"00000000"));
        assert!(tf.texts().contains(&"89"));
    }

    #[test]
    fn virtualized_scrolling_renders_only_visible_rows() {
        // 160 KiB = 10,000 rows of 16 bytes.
        let data: Vec<u8> = (0u8..=255).cycle().take(10_000 * BYTES_PER_ROW).collect();
        let mut doc = hex_doc_of(&data);
        let vp = Viewport::new(900, 320);

        let top = doc.view(&vp, &FixedMeasure);
        assert!(top.texts().contains(&"00000000"));
        assert!(!top.texts().contains(&"00013880"));
        assert!(top.items.len() < 1_000, "only visible rows should be emitted: {}", top.items.len());

        // Scroll straight to row 5000 (offset 5000 * 16 = 0x00013880).
        let mid = doc.view(&vp.scrolled(0, top.steps.line_y * 5_000), &FixedMeasure);
        let t = mid.texts();
        assert!(t.contains(&"00013880"), "row 5000 offset missing: {:?}", &t[..t.len().min(30)]);
        assert!(!t.contains(&"00000000"), "row 0 should be culled");
        assert!(mid.items.len() < 1_000, "mid-file scroll must stay O(viewport): {}", mid.items.len());
    }

    #[test]
    fn dual_search_finds_hex_bytes_and_ascii_text_and_highlights_both_columns() {
        let mut data = vec![0u8; 0x80];
        data[0x40..0x48].copy_from_slice(b"\x89PNG\r\n\x1A\n");
        data[0x60..0x6B].copy_from_slice(b"hello world");
        data[0x70..0x74].copy_from_slice(b"cafe");
        let mut doc = hex_doc_of(&data);
        let vp = Viewport::new(1000, 600);

        // Hex byte pattern with spaces.
        let hex_hits = doc.search("89 50 4E 47", &vp, &FixedMeasure);
        assert_eq!(hex_hits.len(), 1);
        assert_eq!(hex_hits[0].label.as_deref(), Some("偏移 0x00000040"));

        // Compact lowercase hex pattern without spaces.
        let compact_hits = doc.search("89504e47", &vp, &FixedMeasure);
        assert_eq!(compact_hits, hex_hits);

        // Active search highlight paints amber fills behind BOTH hex bytes and ASCII chars.
        doc.set_search_highlight("89 50 4E 47", Some(0));
        let hf = doc.view(&vp, &FixedMeasure);
        let active_fills: Vec<Rect> = hf
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Fill { rect, color } if *color == Color::hex(0xFFBF47) => Some(*rect),
                _ => None,
            })
            .collect();
        assert_eq!(active_fills.len(), 2, "expected hex + ASCII highlight rects: {active_fills:?}");
        assert!(active_fills[1].x > active_fills[0].right(), "ASCII highlight sits right of hex highlight");

        // Case-insensitive ASCII search.
        let png_hits = doc.search("png", &vp, &FixedMeasure);
        assert_eq!(png_hits.len(), 1);
        assert_eq!(png_hits[0].label.as_deref(), Some("偏移 0x00000041"));

        let world_hits = doc.search("WORLD", &vp, &FixedMeasure);
        assert_eq!(world_hits.len(), 1);
        assert_eq!(world_hits[0].label.as_deref(), Some("偏移 0x00000066"));

        // Hex-looking word ("cafe") has no 0xCA 0xFE bytes, so falls back cleanly to ASCII match!
        let fallback_hits = doc.search("cafe", &vp, &FixedMeasure);
        assert_eq!(fallback_hits.len(), 1);
        assert_eq!(fallback_hits[0].label.as_deref(), Some("偏移 0x00000070"));
    }

    #[test]
    fn hex_pattern_parser_and_offset_formatting_handle_edge_cases() {
        assert_eq!(parse_hex_pattern("89 50 4E 47"), Some(vec![0x89, 0x50, 0x4E, 0x47]));
        assert_eq!(parse_hex_pattern("89 50"), Some(vec![0x89, 0x50]));
        assert_eq!(parse_hex_pattern("89504e47"), Some(vec![0x89, 0x50, 0x4E, 0x47]));
        assert_eq!(parse_hex_pattern("0x4d5a"), Some(vec![0x4D, 0x5A]));
        assert_eq!(parse_hex_pattern("0x4D 0X5A"), Some(vec![0x4D, 0x5A]));
        assert_eq!(parse_hex_pattern("0xFF"), Some(vec![0xFF]));
        // 4-char pure alphanumeric words/years stay ASCII instead of matching raw hex.
        assert_eq!(parse_hex_pattern("2026"), None);
        assert_eq!(parse_hex_pattern("dead"), None);
        assert_eq!(parse_hex_pattern("cafe"), None);
        assert_eq!(parse_hex_pattern("1000"), None);
        assert_eq!(parse_hex_pattern("4d5a"), None);
        assert_eq!(parse_hex_pattern("FF"), None);
        assert_eq!(parse_hex_pattern("89 5"), None);
        assert_eq!(parse_hex_pattern("PNG"), None);
        assert_eq!(parse_hex_pattern("   "), None);

        assert_eq!(format_offset(0x40, 8), "00000040");
        assert_eq!(format_offset(0x1_0000_0010, 10), "0100000010");
    }

    #[test]
    fn search_hit_includes_content_top_and_text_only_skips_sticky_header_rows() {
        let mut data = vec![b'.'; 16 * 40];
        data[0..4].copy_from_slice(b"2026");
        data[16 * 10..16 * 10 + 4].copy_from_slice(b"dead");
        let mut doc = hex_doc_of(&data);
        let vp = Viewport::new(900, 320);
        let pal = theme::palette();
        let met = Metrics::compute(&vp, &FixedMeasure, &pal, data.len());

        // "2026" and "dead" search ASCII and report y >= content_top (never hidden behind header).
        let hits = doc.search("2026", &vp, &FixedMeasure);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].y, met.content_top);
        let hits2 = doc.search("dead", &vp, &FixedMeasure);
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].y, met.content_top + 10 * met.lh);

        // When scrolled down, text_only omits rows covered by the sticky header.
        let scrolled = vp.scrolled(0, met.lh * 5 + met.lh / 2);
        let tf = doc.view(&scrolled.text(), &FixedMeasure);
        for item in &tf.items {
            if let Item::Text { rect, text, .. } = item {
                assert!(rect.y >= met.sticky_h, "text_only leaked under sticky header: {text:?} at y={} < {}", rect.y, met.sticky_h);
            }
        }
    }
}
