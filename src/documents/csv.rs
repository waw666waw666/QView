//! CSV/TSV as a grid: memory-mapped, records found only as far as the user has scrolled,
//! and only the visible rows parsed into cells, drawn with the shared [`grid`].
//!
//! The delimiter comes from the extension (`.tsv` = tab, otherwise comma). Fields follow
//! RFC 4180: a quoted field may hold the delimiter, `""` for a quote, and line breaks, which
//! are shown as spaces since a grid row is one line high. Text is UTF-8 (a BOM is skipped);
//! a field that is not valid UTF-8 is read as Windows-1252.
//!
//! Like the text document, the shared [`row_index`](super::row_index) (one checkpoint per
//! [`MARK_EVERY`] records) is built only as far as needed, so opening a 1 GB file costs the
//! same as a 1 KB one. Until the end has been seen, the row count is an estimate from the
//! bytes scanned so far.

use std::path::Path;

use crate::documents::FileBytes;

use super::grid::{self, Axis, CondLook, GridCell, GridSource};
use super::platform::Platform;
use super::row_index::{ByteMark, RowIndex, Scan};
use super::sheet::CellPreviewBar;
use super::{theme, Align, Color, Document, Format, Frame, Measure, OpenContext, SearchHit, Selectable, Viewport};

pub const EXTENSIONS: &[&str] = &["csv", "tsv"];

pub const FORMAT: Format = Format { name: "csv", extensions: EXTENSIONS, folders: false, open };

/// Records between index checkpoints.
const MARK_EVERY: usize = 128;
/// Most rows a grid shows, so its pixel extent stays inside `i32` at any sensible zoom.
const MAX_ROWS: usize = 5_000_000;
/// Longest cell text kept, in bytes; the rest of a huge field is skipped, not decoded.
const MAX_CELL: usize = 1024;
/// Parsed rows kept around; the visible window is far smaller.
const MAX_CACHED: usize = 512;

/// Maximum rows scanned during `Ctrl+F` search so multi-GB CSVs stay responsive.
const SEARCH_MAX_ROWS: usize = 50_000;
/// Maximum byte span scanned during `Ctrl+F` search (32 MiB).
const SEARCH_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Maximum hits returned by `Ctrl+F` search.
const SEARCH_MAX_HITS: usize = 500;

#[derive(Clone, Copy)]
struct ColDrag {
    col: usize,
    start_content_x: i32,
    start_w: i32,
}

pub struct CsvDocument {
    map: Option<FileBytes>,
    start: usize,
    delim: u8,
    max_cols: usize,
    /// Where records start, as far as the file has been scanned.
    index: RowIndex<Records>,
    cache: Cache,
    search_query: String,
    search_query_lower: String,
    search_active: Option<usize>,
    search_hits: Vec<(usize, usize)>,
    platform: &'static Platform,
    preview_bar: CellPreviewBar,
    /// Lazily cloned column-width axis once the user resizes a column.
    col_axis: Option<Axis>,
    /// Active column-divider drag anchored in content X coordinates.
    col_drag: Option<ColDrag>,
}

/// Splits CSV into records, one row each (a quoted field may hold line breaks).
struct Records;

impl Scan for Records {
    type Mark = ByteMark;
    const EVERY: usize = MARK_EVERY;

    #[inline]
    fn item(&self, bytes: &[u8], at: usize) -> (usize, u64) {
        (record_end(bytes, at), 1)
    }
}

/// A run of consecutive parsed rows, `first..first + rows.len()`, and where the next one starts.
#[derive(Default)]
struct Cache {
    first: usize,
    rows: Vec<Vec<(String, Align)>>,
    next_byte: usize,
    cols: usize,
}

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let file = crate::documents::file_access::open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    // An empty file cannot be mapped on Windows.
    let map = if len == 0 {
        None
    } else {
        // SAFETY: the map is read-only; a file truncated underneath us is the same risk any
        // memory-mapped reader takes, and reads are bounds-checked against the length at open.
        Some(crate::documents::map_file(file.file(), ctx).map_err(|e| e.to_string())?)
    };
    let bytes = map.as_deref().unwrap_or(&[]);
    let start = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    let delim = if super::extension(path) == "tsv" { b'\t' } else { b',' };
    let max_rows = ctx.embedded_rows.map_or(MAX_ROWS, |n| n.min(MAX_ROWS));
    let index = RowIndex::new(Records, start, bytes.len(), max_rows as u64);
    let mut doc = CsvDocument {
        map,
        start,
        delim,
        max_cols: ctx.max_cols.max(1),
        index,
        cache: Cache::default(),
        search_query: String::new(),
        search_query_lower: String::new(),
        search_active: None,
        search_hits: Vec::new(),
        platform: ctx.host.platform,
        preview_bar: CellPreviewBar::default(),
        col_axis: None,
        col_drag: None,
    };
    // The first record gives the grid its columns before the first paint; wider rows
    // found while scrolling widen it.
    doc.load(0);
    // Inside another document the cap is small: scan to it now, so the height and whether
    // the rows were cut off are exact before the first view.
    if ctx.embedded_rows.is_some() {
        doc.scan_to(max_rows);
    }
    Ok(Box::new(doc))
}

/// The byte just after the record starting at `at`: past its line break, or the end.
fn record_end(bytes: &[u8], mut at: usize) -> usize {
    let mut quoted = false;
    while at < bytes.len() {
        if quoted {
            match memchr::memchr(b'"', &bytes[at..]) {
                Some(i) => {
                    at += i + 1;
                    if bytes.get(at) == Some(&b'"') {
                        at += 1;
                    } else {
                        quoted = false;
                    }
                }
                None => return bytes.len(),
            }
        } else {
            match memchr::memchr2(b'"', b'\n', &bytes[at..]) {
                Some(i) if bytes[at + i] == b'\n' => return at + i + 1,
                Some(i) => {
                    at += i + 1;
                    quoted = true;
                }
                None => return bytes.len(),
            }
        }
    }
    bytes.len()
}

/// Splits the record `bytes[at..end]` into at most `max_cols` display cells.
fn parse_record(bytes: &[u8], at: usize, end: usize, delim: u8, max_cols: usize) -> Vec<(String, Align)> {
    let mut rec = &bytes[at..end];
    if let Some(r) = rec.strip_suffix(b"\n") {
        rec = r.strip_suffix(b"\r").unwrap_or(r);
    }
    let mut cells = Vec::new();
    let mut field = Vec::new();
    let mut i = 0;
    loop {
        // One field: quoted or bare, up to the delimiter or the end of the record.
        field.clear();
        let mut quoted = false;
        if rec.get(i) == Some(&b'"') {
            quoted = true;
            i += 1;
        }
        while i < rec.len() {
            let b = rec[i];
            if quoted {
                if b == b'"' {
                    if rec.get(i + 1) == Some(&b'"') {
                        i += 1;
                    } else {
                        quoted = false;
                        i += 1;
                        continue;
                    }
                }
            } else if b == delim {
                break;
            }
            if field.len() < MAX_CELL {
                field.push(b);
            }
            i += 1;
        }
        cells.push(display(&field));
        if i >= rec.len() || cells.len() >= max_cols {
            break;
        }
        i += 1; // the delimiter
    }
    while cells.last().is_some_and(|(t, _)| t.is_empty()) {
        cells.pop();
    }
    cells
}

/// A field's display text, line breaks shown as spaces, and numbers on the right as in Excel.
fn display(field: &[u8]) -> (String, Align) {
    let text = match std::str::from_utf8(field) {
        Ok(s) => s.to_string(),
        // A cut at MAX_CELL may split a UTF-8 character; keep the valid part.
        Err(e) if e.error_len().is_none() && field.len() == MAX_CELL => {
            String::from_utf8_lossy(&field[..e.valid_up_to()]).into_owned()
        }
        Err(_) => (super::locale::get().ansi_decode)(field),
    };
    let text = text.replace("\r\n", " ").replace(['\n', '\r'], " ");
    let trimmed = text.trim();
    let align = if !trimmed.is_empty() && trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
        Align::Right
    } else {
        Align::Left
    };
    (text, align)
}

fn col_label(mut col: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (col % 26) as u8);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

impl CsvDocument {
    fn bytes(&self) -> &[u8] {
        self.map.as_deref().unwrap_or(&[])
    }

    /// Scans records until record `target` has been seen or the file ends.
    fn scan_to(&mut self, target: usize) {
        let CsvDocument { map, index, .. } = self;
        index.scan_to(map.as_deref().unwrap_or(&[]), target as u64);
    }

    /// Byte offset of record `row`, if the file has one.
    fn locate(&mut self, row: usize) -> Option<usize> {
        let CsvDocument { map, index, .. } = self;
        index.locate(map.as_deref().unwrap_or(&[]), row as u64).map(|(at, _)| at)
    }

    /// Parses `row` into the cache, continuing the cached run when it is the next row.
    fn load(&mut self, row: usize) -> bool {
        let c = &self.cache;
        if row >= c.first && row < c.first + c.rows.len() {
            return true;
        }
        let at = if row == c.first + c.rows.len() && !c.rows.is_empty() && (row as u64) < self.index.known_rows() {
            c.next_byte
        } else {
            match self.locate(row) {
                Some(at) => {
                    self.cache.first = row;
                    self.cache.rows.clear();
                    at
                }
                None => return false,
            }
        };
        if self.cache.rows.len() >= MAX_CACHED {
            self.cache.first = row;
            self.cache.rows.clear();
        }
        let bytes = self.map.as_deref().unwrap_or(&[]);
        let end = record_end(bytes, at);
        let cells = parse_record(bytes, at, end, self.delim, self.max_cols);
        self.cache.cols = self.cache.cols.max(cells.len());
        self.cache.rows.push(cells);
        self.cache.next_byte = end;
        true
    }

    /// Row count: exact once the end has been seen, otherwise an estimate (see
    /// [`RowIndex::rows_estimate`]).
    fn row_count(&self) -> usize {
        self.index.rows_estimate(self.bytes().len()) as usize
    }

    fn apply_col_width(&mut self, col: usize, width: i32) {
        let width = width.clamp(grid::MIN_COL_W, grid::MAX_COL_W);
        let axis = self.col_axis.get_or_insert_with(|| grid::DEFAULT_COLS.clone());
        axis.set_width(col, width);
    }

    fn handle_click(&mut self, vp: &Viewport, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        if self.preview_bar.handle_bar_click(x, y, self.platform) {
            return Some(*vp);
        }
        if !ctrl && !shift {
            if let Some(col) = grid::hit_col_divider(self, vp, x, y) {
                let cur_w = self.col_axis().size(col);
                let (_, frozen_cols) = self.frozen();
                let start_content_x = if col < frozen_cols { x } else { x.saturating_add(vp.scroll_x) };
                self.col_drag = Some(ColDrag { col, start_content_x, start_w: cur_w });
                return Some(*vp);
            }
        }
        if !super::page_stack::legacy_chrome() && !ctrl {
            if shift {
                self.preview_bar.clear();
            } else {
                let hit = grid::hit(self, vp, x, y);
                match hit {
                    (Some(r), Some(c)) if r < self.rows() && c < self.cols() => {
                        let text = if self.load(r) {
                            self.cache.rows[r - self.cache.first].get(c).map(|(t, _)| t.clone())
                        } else {
                            None
                        };
                        self.preview_bar.set_cell(r, c, text);
                    }
                    _ => self.preview_bar.clear(),
                }
            }
        }
        None
    }
}

impl GridSource for CsvDocument {
    fn rows(&self) -> usize {
        self.row_count()
    }
    fn cols(&self) -> usize {
        self.cache.cols
    }
    fn col_axis(&self) -> &Axis {
        self.col_axis.as_ref().unwrap_or(&grid::DEFAULT_COLS)
    }
    fn cell(&mut self, row: usize, col: usize) -> Option<GridCell<'_>> {
        if !self.load(row) {
            return None;
        }
        let (text, align) = self.cache.rows[row - self.cache.first].get(col)?;
        Some(GridCell { align: *align, ..GridCell::left(text) })
    }
    fn cond(&self, row: usize, col: usize) -> Option<CondLook> {
        if self.search_query_lower.is_empty() {
            return None;
        }
        let c = &self.cache;
        if row < c.first || row >= c.first + c.rows.len() {
            return None;
        }
        let (text, _) = c.rows[row - c.first].get(col)?;
        if super::text::find_matches_ci(text, &self.search_query_lower).is_empty() {
            return None;
        }
        let active = self.search_active.and_then(|i| self.search_hits.get(i).copied()) == Some((row, col));
        let fill = match (theme::is_dark(), active) {
            (false, true) => Color::hex(0xFFBF47),
            (false, false) => Color::hex(0xFFF0A6),
            (true, true) => Color::hex(0x8C6818),
            (true, false) => Color::hex(0x5C4B16),
        };
        Some(CondLook { fill: Some(fill), bar: None })
    }
}

impl Document for CsvDocument {
    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Cells(self)
    }

    fn kind(&self) -> &'static str {
        "csv"
    }

    fn capped(&self) -> bool {
        self.index.capped(self.map.as_deref().map_or(0, <[u8]>::len))
    }

    fn clickable_at(&mut self, _vp: &Viewport, _measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.preview_bar.clickable_at(x, y)
    }

    fn hover(&mut self, _vp: &Viewport, _measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.preview_bar.hover(x, y)
    }

    fn click(&mut self, vp: &Viewport, _measure: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        self.handle_click(vp, x, y, false, false)
    }

    fn click_with(&mut self, vp: &Viewport, _measure: &dyn Measure, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        self.handle_click(vp, x, y, ctrl, shift)
    }

    fn resize_cursor_at(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        if self.col_drag.is_some() {
            return true;
        }
        if self.preview_bar.over_bar(x, y) {
            return false;
        }
        grid::hit_col_divider(self, vp, x, y).is_some()
    }

    fn drag(&mut self, vp: &Viewport, x: i32, _y: i32) -> bool {
        let Some(drag) = self.col_drag else {
            return false;
        };
        let (_, frozen_cols) = self.frozen();
        let cur_content_x = if drag.col < frozen_cols { x } else { x.saturating_add(vp.scroll_x) };
        let delta = cur_content_x.saturating_sub(drag.start_content_x);
        let delta_logical = (delta as f32 / vp.factor().max(0.01)).round() as i32;
        let next_w = (drag.start_w + delta_logical).clamp(grid::MIN_COL_W, grid::MAX_COL_W);
        self.apply_col_width(drag.col, next_w);
        true
    }

    fn release_drag(&mut self) {
        self.col_drag = None;
    }

    fn is_dragging(&self) -> bool {
        self.col_drag.is_some()
    }

    fn double_click_special(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        if self.preview_bar.over_bar(x, y) {
            return false;
        }
        let Some(col) = grid::hit_col_divider(self, vp, x, y) else {
            return false;
        };
        self.col_drag = None;
        let width = grid::autofit_col_width(self, col, vp, measure);
        self.apply_col_width(col, width);
        true
    }

    fn search(&mut self, query: &str, vp: &Viewport, _m: &dyn Measure) -> Vec<SearchHit> {
        self.search_hits.clear();
        if query.is_empty() {
            self.search_query.clear();
            self.search_query_lower.clear();
            self.search_active = None;
            return Vec::new();
        }
        self.search_query = query.to_string();
        self.search_query_lower = query.to_lowercase();
        let q_lower = self.search_query_lower.clone();
        let bytes = self.map.as_deref().unwrap_or(&[]);
        let limit = bytes.len().min(self.start.saturating_add(SEARCH_MAX_BYTES));
        let row_unit = grid::DEFAULT_ROWS.default_size() as f64;
        let factor = vp.factor() as f64;
        let mut at = self.start;
        let mut row = 0usize;
        let mut last_hit_row = 0usize;
        let mut hits = Vec::new();
        let mut found = Vec::new();

        while at < limit && row < SEARCH_MAX_ROWS && hits.len() < SEARCH_MAX_HITS {
            let end = record_end(bytes, at);
            let cells = parse_record(bytes, at, end, self.delim, self.max_cols);
            for (col, (text, _)) in cells.iter().enumerate() {
                if !super::text::find_matches_ci(text, &q_lower).is_empty() {
                    let y = ((row as f64 * row_unit * factor).round() as i64).clamp(0, i32::MAX as i64) as i32;
                    found.push((row, col));
                    hits.push(SearchHit { y, page: None, label: Some(format!("{}{}", col_label(col), row + 1)) });
                    last_hit_row = row;
                    if hits.len() >= SEARCH_MAX_HITS {
                        break;
                    }
                }
            }
            if end <= at {
                break;
            }
            at = end;
            row += 1;
        }
        self.search_hits = found;
        if !hits.is_empty() {
            self.scan_to(last_hit_row);
        }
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
            let q_lower = self.search_query_lower.clone();
            let bytes = self.map.as_deref().unwrap_or(&[]);
            let limit = bytes.len().min(self.start.saturating_add(SEARCH_MAX_BYTES));
            let mut at = self.start;
            let mut row = 0usize;
            let mut found = Vec::new();
            while at < limit && row < SEARCH_MAX_ROWS && found.len() < need {
                let end = record_end(bytes, at);
                let cells = parse_record(bytes, at, end, self.delim, self.max_cols);
                for (col, (text, _)) in cells.iter().enumerate() {
                    if !super::text::find_matches_ci(text, &q_lower).is_empty() {
                        found.push((row, col));
                        if found.len() >= need {
                            break;
                        }
                    }
                }
                if end <= at {
                    break;
                }
                at = end;
                row += 1;
            }
            self.search_hits = found;
        }
    }

    /// Lays out the grid, then again if the visible rows changed what it knew (a wider row,
    /// or the end of the file), so the frame never shows stale columns or rows.
    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        // Find every record that could be on screen first, so the row count the grid lays
        // out with already covers the window.
        let row_h = grid::row_height(vp);
        self.scan_to(((vp.scroll_y.max(0) + vp.height) / row_h) as usize);
        let mut known = (self.rows(), self.cols());
        let pal = theme::palette();
        let mut frame = grid::view(self, vp, m, &pal);
        for _ in 0..2 {
            let now = (self.rows(), self.cols());
            if now == known {
                break;
            }
            known = now;
            frame = grid::view(self, vp, m, &pal);
        }
        let (rows, cols) = (self.rows(), self.cols());
        self.preview_bar.sync_selection(vp, rows, cols);
        self.preview_bar.draw(&mut frame, vp, m, pal.paper);
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{page_stack, platform::PORTABLE, FixedMeasure, Host, Item};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    static COPIED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static ACTIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn rec_copy(s: &str) {
        COPIED.lock().unwrap().push(s.to_string());
    }

    fn rec_action(s: &str) {
        ACTIONS.lock().unwrap().push(s.to_string());
    }

    static TEST_PLATFORM: Platform = Platform { copy_text: rec_copy, trigger_action: rec_action, ..PORTABLE };

    #[test]
    fn cell_preview_bar_shows_for_long_cells_copies_and_closes() {
        struct Guards(std::path::PathBuf);
        impl Drop for Guards {
            fn drop(&mut self) {
                page_stack::set_show_label(true);
                let _ = std::fs::remove_file(&self.0);
            }
        }

        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "qlite-csv-preview-bar-{}-{}.csv",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let long_text = "A very long cell description that overflows standard column width";
        let body = format!("id,note\n1,short\n2,\"{long_text}\"\n");
        std::fs::write(&path, body.as_bytes()).unwrap();
        let _guards = Guards(path.clone());

        page_stack::set_show_label(false);
        let host = Host { platform: &TEST_PLATFORM, ..Host::INLINE };
        let ctx = OpenContext { host, ..OpenContext::default() };
        let mut doc = open(&path, &ctx).unwrap();
        let vp = Viewport::new(800, 400);
        let _ = doc.view(&vp, &FixedMeasure);

        // Clicking short cell B2 does not open the preview bar.
        assert!(doc.click(&vp, &FixedMeasure, 180, 50).is_none());
        let f_short = doc.view(&vp, &FixedMeasure);
        assert!(!f_short.texts().contains(&"复制"), "{:?}", f_short.texts());

        // Clicking long cell B3 opens the top preview bar with address badge, full text, and copy pill.
        assert!(doc.click(&vp, &FixedMeasure, 180, 70).is_none());
        let f_long = doc.view(&vp, &FixedMeasure);
        let t = f_long.texts();
        assert!(t.contains(&"B3"), "{t:?}");
        assert!(t.contains(&"复制"), "{t:?}");
        assert!(t.iter().any(|s| s.contains("A very long cell description")), "{t:?}");

        // Clicking "复制" copies the full text and queues toast.
        COPIED.lock().unwrap().clear();
        ACTIONS.lock().unwrap().clear();
        let copy_pt = f_long
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "复制" => Some((rect.x + rect.w / 2, rect.y + rect.h / 2)),
                _ => None,
            })
            .expect("copy pill");
        assert!(doc.clickable_at(&vp, &FixedMeasure, copy_pt.0, copy_pt.1));
        assert!(doc.hover(&vp, &FixedMeasure, copy_pt.0, copy_pt.1));
        assert!(doc.click(&vp, &FixedMeasure, copy_pt.0, copy_pt.1).is_some());
        assert_eq!(COPIED.lock().unwrap().last().map(String::as_str), Some(long_text));
        assert_eq!(ACTIONS.lock().unwrap().last().map(String::as_str), Some("toast:已复制单元格内容"));

        // Clicking close button dismisses the bar.
        assert!(doc.clickable_at(&vp, &FixedMeasure, 779, 15));
        assert!(doc.click(&vp, &FixedMeasure, 779, 15).is_some());
        let f_closed = doc.view(&vp, &FixedMeasure);
        assert!(!f_closed.texts().contains(&"复制"), "{:?}", f_closed.texts());
        assert!(!f_closed.texts().contains(&"B3"), "{:?}", f_closed.texts());
    }

    #[test]
    fn column_drag_resize_and_double_click_autofit() {
        struct Clean(std::path::PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "qlite-csv-col-resize-{}-{}.csv",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let body = "id,description\n1,A noticeably wider CSV column value for autofit testing\n2,ok\n";
        std::fs::write(&path, body.as_bytes()).unwrap();
        let _clean = Clean(path.clone());

        let mut doc = open(&path, &OpenContext::default()).unwrap();
        let vp = Viewport::new(800, 400);
        let f0 = doc.view(&vp, &FixedMeasure);
        // 44 gutter + 2 * 110 default columns = 264.
        assert_eq!(f0.extent.width, 264);

        // Col 0 right border at x = 154 inside the 20px header strip.
        assert!(doc.resize_cursor_at(&vp, 154, 10));
        assert!(!doc.resize_cursor_at(&vp, 100, 10));
        assert!(!doc.resize_cursor_at(&vp, 154, 25));

        // Drag col 0 wider by +50px.
        assert!(!doc.is_dragging());
        assert!(doc.click(&vp, &FixedMeasure, 154, 10).is_some());
        assert!(doc.is_dragging());
        assert!(doc.drag(&vp, 204, 10));
        doc.release_drag();
        assert!(!doc.is_dragging());
        assert!(!doc.drag(&vp, 250, 10));
        let f1 = doc.view(&vp, &FixedMeasure);
        assert_eq!(f1.extent.width, f0.extent.width + 50);

        // Scrolled drag tracks content X cleanly across scroll_x changes.
        let scrolled = vp.scrolled(30, 0);
        // Col 0 right border at 44 + 160 - 30 = 174.
        assert!(doc.click(&scrolled, &FixedMeasure, 174, 10).is_some());
        assert!(doc.drag(&scrolled, 154, 10));
        // If scroll_x clamps by -20 to 10, holding x=174 keeps the shrunk width (140).
        assert!(doc.drag(&vp.scrolled(10, 0), 174, 10));
        doc.release_drag();
        assert_eq!(doc.view(&vp, &FixedMeasure).extent.width, f0.extent.width + 30);

        // Col 1 right border is now at 44 + 140 + 110 = 294; double-click auto-fits it.
        assert!(doc.double_click_special(&vp, &FixedMeasure, 294, 10));
        let f2 = doc.view(&vp, &FixedMeasure);
        assert!(f2.extent.width > f1.extent.width + 130, "expected col 1 autofit: {} -> {}", f1.extent.width, f2.extent.width);
    }
}
