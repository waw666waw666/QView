//! Spreadsheets (xlsx/xlsm/xlsb/xls/ods) via calamine: every visible sheet is a tab (hidden
//! ones are left out, as in Excel), only the active one is read, capped, showing the values last saved (no recalculation) in each cell's
//! number format where the reader exposes it (xlsx/xlsm), otherwise General. xlsx/xlsm also
//! keep the sheet's column widths and row heights, hidden rows and columns included.
//!
//! xlsx/xlsm/xlsb are streamed cell by cell and reading stops at the row cap. Only the first
//! [`FIRST_ROWS`] rows are read before the first paint; the rest, up to the cap, are read on
//! a background thread and taken over when they are ready (or waited for when the user
//! scrolls past the first rows before then). calamine reads
//! xls and ods whole (every sheet, uncapped) when they open, so those are refused beyond
//! [`MAX_WHOLE_READ`] to keep the Viewer inside its RAM budget.

mod cond;
mod numfmt;
mod xlsx_formats;

use std::{
    collections::HashMap,
    io::BufReader,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc,
    },
};

use calamine::{
    Cell, Data, DataRef, ExcelDateTime, ExcelDateTimeType, Reader, Xlsb, Xlsx,
};

use super::grid::{self, Axis, CellStyle, CondLook, GridCell, GridSource, Merge, Run, VAlign};
use super::later::{Answer, Later};
use super::show_all::{self, AllCost};
use super::{
    theme, ui_icons, Align, Bitmap, Color, Dash, Document, Format, Frame, Host, Item, Measure, OpenContext, Rect, SearchHit, Selectable, TextStyle, Viewport,
};
use numfmt::NumFmt;
use xlsx_formats::Xf;

pub const EXTENSIONS: &[&str] = &["xlsx", "xlsm", "xlsb", "xls", "ods"];

/// Excel shows built-in dates in the user's short date: see [`numfmt::set_date_locale`].
pub use numfmt::set_date_locale;

pub const FORMAT: Format = Format { name: "sheet", extensions: EXTENSIONS, folders: false, open };

/// Maximum `Ctrl+F` cell hits collected per sheet.
const MAX_SEARCH_HITS: usize = 1_000;

fn sheet_hl_bitmap(active: bool) -> Arc<Bitmap> {
    let bgrx = if active {
        // Vivid translucent amber (#FF9800 @ alpha 120), premultiplied BGRA.
        vec![0, 71, 120, 120]
    } else {
        // Soft translucent yellow (#FFE650 @ alpha 88), premultiplied BGRA.
        vec![28, 79, 88, 88]
    };
    Arc::new(Bitmap { alpha: true, width: 1, height: 1, bgrx })
}

fn luma(c: Color) -> f32 {
    (0.299 * c.r as f32 + 0.587 * c.g as f32 + 0.114 * c.b as f32) / 255.0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CellPreview {
    addr: String,
    text: String,
}

/// Compact top formula/preview bar shown in modern QView chrome when a user clicks a single
/// spreadsheet or CSV cell whose content is long or contains spaces/newlines.
#[derive(Default)]
pub(super) struct CellPreviewBar {
    active: Option<CellPreview>,
    /// Last drawn hit rects: whole bar, copy pill, close button.
    rects: Option<(Rect, Rect, Rect)>,
    /// Hovered button: `0` = none, `1` = copy pill, `2` = close `×`.
    hover: u8,
}

fn in_rect(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

fn ellipsize_preview(text: &str, max_w: i32, style: &TextStyle, m: &dyn Measure) -> String {
    let text = text.trim_end();
    if max_w <= 0 {
        return String::new();
    }
    if m.text_width(text, style) <= max_w {
        return text.to_string();
    }
    let ell = "\u{2026}";
    let ell_w = m.text_width(ell, style);
    if ell_w >= max_w {
        return ell.to_string();
    }
    let budget = max_w - ell_w;
    let bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len())).collect();
    let (mut lo, mut hi) = (0usize, bounds.len() - 1);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        if m.text_width(&text[..bounds[mid]], style) <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    format!("{}{ell}", text[..bounds[lo]].trim_end())
}

fn wrap_preview_lines(text: &str, max_w: i32, style: &TextStyle, m: &dyn Measure) -> Vec<String> {
    let max_w = max_w.max(24);
    let sample: &str = match text.char_indices().nth(600) {
        Some((idx, _)) => &text[..idx],
        None => text,
    };
    let sample_truncated = sample.len() < text.len();
    let mut lines: Vec<String> = Vec::new();
    let mut overflowed = sample_truncated;
    for raw in sample.split('\n') {
        let para = raw.trim_end_matches('\r');
        if para.is_empty() {
            continue;
        }
        for range in super::wrap::wrap(para, max_w, style, m) {
            let seg = para[range].trim();
            if seg.is_empty() {
                continue;
            }
            if lines.len() < 2 {
                lines.push(seg.to_string());
            } else {
                overflowed = true;
                break;
            }
        }
        if overflowed && lines.len() >= 2 {
            break;
        }
    }
    if lines.is_empty() {
        let one = sample.replace(['\r', '\n'], " ");
        let trimmed = one.trim();
        if !trimmed.is_empty() {
            lines.push(ellipsize_preview(trimmed, max_w, style, m));
        }
    } else if overflowed {
        if let Some(last) = lines.last_mut() {
            let ell_w = m.text_width("\u{2026}", style);
            if m.text_width(last, style) + ell_w <= max_w {
                last.push('\u{2026}');
            } else {
                *last = ellipsize_preview(last, max_w, style, m);
            }
        }
    } else if let Some(last) = lines.last_mut() {
        if m.text_width(last, style) > max_w {
            *last = ellipsize_preview(last, max_w, style, m);
        }
    }
    lines
}

impl CellPreviewBar {
    pub(super) fn should_show(text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed.contains([' ', '\t', '\n', '\r']) {
            return true;
        }
        let units: usize = trimmed.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
        units > 18
    }

    pub(super) fn clear(&mut self) {
        self.active = None;
        self.rects = None;
        self.hover = 0;
    }

    pub(super) fn set_cell(&mut self, row: usize, col: usize, text: Option<String>) {
        match text {
            Some(t) if Self::should_show(&t) => {
                self.active = Some(CellPreview {
                    addr: format!("{}{}", grid::col_name(col), row + 1),
                    text: t,
                });
            }
            _ => self.clear(),
        }
    }

    pub(super) fn sync_selection(&mut self, vp: &Viewport, rows: usize, cols: usize) {
        if let Some(sel) = vp.cells {
            if let Some((r0, c0, r1, c1)) = sel.range(rows, cols) {
                if r0 != r1 || c0 != c1 {
                    self.clear();
                }
            }
        }
    }

    fn hit_button(&self, x: i32, y: i32) -> u8 {
        let Some((_, copy, close)) = self.rects else {
            return 0;
        };
        if in_rect(copy, x, y) {
            1
        } else if in_rect(close, x, y) {
            2
        } else {
            0
        }
    }

    pub(super) fn clickable_at(&self, x: i32, y: i32) -> bool {
        self.hit_button(x, y) != 0
    }

    pub(super) fn over_bar(&self, x: i32, y: i32) -> bool {
        self.rects.is_some_and(|(bar, _, _)| in_rect(bar, x, y))
    }

    pub(super) fn hover(&mut self, x: i32, y: i32) -> bool {
        let next = if x < 0 || y < 0 { 0 } else { self.hit_button(x, y) };
        std::mem::replace(&mut self.hover, next) != next
    }

    pub(super) fn handle_bar_click(&mut self, x: i32, y: i32, platform: &'static super::platform::Platform) -> bool {
        let Some((bar, copy, close)) = self.rects else {
            return false;
        };
        if !in_rect(bar, x, y) {
            return false;
        }
        if in_rect(copy, x, y) {
            if let Some(p) = &self.active {
                (platform.copy_text)(&p.text);
                (platform.trigger_action)("toast:已复制单元格内容");
            }
            return true;
        }
        if in_rect(close, x, y) {
            self.clear();
            return true;
        }
        true
    }

    pub(super) fn draw(&mut self, f: &mut Frame, vp: &Viewport, m: &dyn Measure, paper_bg: Color) {
        if super::page_stack::legacy_chrome() || vp.text_only {
            self.rects = None;
            self.hover = 0;
            return;
        }
        let Some(preview) = &self.active else {
            self.rects = None;
            self.hover = 0;
            return;
        };
        if vp.width <= 0 || vp.height <= 0 {
            self.rects = None;
            return;
        }
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let pad_x = u.px(10);
        let gap = u.px(8);
        let stroke_w = u.px(1).max(1) as f32;

        let addr_st = TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(u.px(11)) }.colored(ui.accent);
        let addr_lh = m.line_height(&addr_st);
        let addr_w = (m.text_width(&preview.addr, &addr_st) + u.px(14)).max(u.px(34));
        let addr_h = (addr_lh + u.px(4)).max(u.px(20));

        let close_sz = u.px(22);
        let btn_st = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(11)) }.colored(ui.text);
        let btn_lh = m.line_height(&btn_st);
        let copy_w = m.text_width("复制", &btn_st) + u.px(16);
        let copy_h = (btn_lh + u.px(6)).max(u.px(22));

        let text_x = pad_x + addr_w + gap;
        let close_x = (vp.width - pad_x - close_sz).max(0);
        let copy_x = (close_x - u.px(6) - copy_w).max(0);
        let text_w = (copy_x - gap - text_x).max(0);

        let text_st = TextStyle::sized(u.px(12)).colored(ui.text);
        let text_lh = m.line_height(&text_st);
        let lines = if text_w > u.px(12) {
            wrap_preview_lines(&preview.text, text_w, &text_st, m)
        } else {
            Vec::new()
        };

        let bar_h = if lines.len() >= 2 {
            (2 * text_lh + u.px(12)).max(u.px(44))
        } else {
            u.px(30).max(addr_h + u.px(8))
        }
        .min(vp.height);

        let bw = u.px(1).max(1);
        f.fill(
            Rect::new(0, bar_h, vp.width, u.px(2).max(1)),
            crate::host_frame::mix(paper_bg, ui.paper_shadow, 0.55),
        );
        f.fill(Rect::new(0, 0, vp.width, bar_h), ui.bar_bg);
        f.fill(Rect::new(0, bar_h - bw, vp.width, bw), ui.border);

        let addr_rect = Rect::new(pad_x, (bar_h - addr_h) / 2, addr_w, addr_h);
        ui_icons::rounded_box(
            f,
            addr_rect,
            u.px(5) as f32,
            Some(ui.accent_soft),
            Some((crate::host_frame::mix(ui.border_strong, ui.accent, 0.35), stroke_w, Dash::Solid)),
        );
        f.text(
            Rect::new(addr_rect.x, addr_rect.y + (addr_rect.h - addr_lh) / 2, addr_rect.w, addr_lh),
            preview.addr.clone(),
            addr_st,
        );

        if !lines.is_empty() && text_w > u.px(12) {
            let line_gap = u.px(2);
            let total_h = lines.len() as i32 * text_lh + (lines.len().saturating_sub(1) as i32) * line_gap;
            let mut ty = ((bar_h - total_h) / 2).max(u.px(2));
            for line in lines {
                f.text(Rect::new(text_x, ty, text_w, text_lh), line, text_st);
                ty += text_lh + line_gap;
            }
        }

        let copy_rect = Rect::new(copy_x, (bar_h - copy_h) / 2, copy_w, copy_h);
        let copy_hot = self.hover == 1;
        ui_icons::rounded_box(
            f,
            copy_rect,
            u.px(6) as f32,
            Some(if copy_hot { ui.surface_hover } else { ui.surface }),
            Some((if copy_hot { ui.text_muted } else { ui.border_strong }, stroke_w, Dash::Solid)),
        );
        f.text(
            Rect::new(copy_rect.x, copy_rect.y + (copy_rect.h - btn_lh) / 2, copy_rect.w, btn_lh),
            "复制",
            btn_st,
        );

        let close_rect = Rect::new(close_x, (bar_h - close_sz) / 2, close_sz, close_sz);
        let close_hot = self.hover == 2;
        if close_hot {
            ui_icons::rounded_box(f, close_rect, u.px(5) as f32, Some(ui.surface_hover), None);
        }
        let icon_pad = u.px(4);
        let icon_rect = Rect::new(
            close_rect.x + icon_pad,
            close_rect.y + icon_pad,
            (close_rect.w - 2 * icon_pad).max(8),
            (close_rect.h - 2 * icon_pad).max(8),
        );
        ui_icons::draw(
            f,
            icon_rect,
            ui_icons::UiIcon::Close,
            if close_hot { ui.text } else { ui.text_muted },
            stroke_w,
        );

        self.rects = Some((Rect::new(0, 0, vp.width, bar_h), copy_rect, close_rect));
    }
}

#[derive(Clone, Copy)]
struct ColDrag {
    col: usize,
    start_content_x: i32,
    start_w: i32,
}

pub struct SheetDocument {
    path: PathBuf,
    max_rows: usize,
    max_cols: usize,
    sheets: Vec<String>,
    active: usize,
    cells: Cells,
    /// Starts the read of the rest of a sheet's rows (and wakes the window when it is in).
    bg: Host,
    /// Offers "Show all" when the row cap cuts a sheet short (not inside an email, and not
    /// once it has been chosen).
    offers_all: bool,
    /// Active `Ctrl+F` query (lowercased, trimmed).
    search_query: String,
    /// Matching `(row, col)` coordinates in row-major order.
    search_hits: Vec<(usize, usize)>,
    /// Active match index in `search_hits`.
    search_active: Option<usize>,
    /// Shared 1x1 translucent highlight bitmaps for inactive / active cell matches.
    hl_match: Arc<Bitmap>,
    hl_active: Arc<Bitmap>,
    /// Selected-cell full-content preview bar (modern chrome only).
    preview_bar: CellPreviewBar,
    /// Active column-divider drag anchored in content X coordinates.
    col_drag: Option<ColDrag>,
    /// Per-sheet-tab resized column axes (lazily populated only when a column is resized).
    col_overrides: HashMap<usize, Axis>,
}

/// Rows read before the first paint: a few screens, so a big sheet shows straight away.
pub const FIRST_ROWS: usize = 200;

/// Most rows shown after "Show all": as many as Excel itself allows.
pub const ALL_ROWS: usize = 1 << 20;

/// The row cap for a sheet opened with `ctx`: the setting's, or after "Show all" [`ALL_ROWS`].
pub fn row_cap(ctx: &OpenContext) -> usize {
    if ctx.show_all {
        ALL_ROWS.max(ctx.max_rows)
    } else {
        ctx.max_rows
    }
}

/// The capped, formatted cells of the active sheet, row-major from A1.
/// One cell's shown text and how it sits.
/// Packed to 32 bytes: a capped sheet holds up to hundreds of thousands of these.
struct CellText {
    text: String,
    /// Alignment and flags, see [`CellText::pack`].
    bits: u8,
    indent: u8,
    angle: i8,
    /// From the number format (`[Red]`).
    color: Option<Color>,
}

const _: () = assert!(std::mem::size_of::<CellText>() == 32);

const WRAP: u8 = 1 << 4;
const SHRINK: u8 = 1 << 5;
const NUMBER: u8 = 1 << 6;

impl CellText {
    fn pack(align: Align, valign: VAlign, flags: u8) -> u8 {
        let a = match align {
            Align::Left => 0,
            Align::Center => 1,
            Align::Right => 2,
        };
        let v = match valign {
            VAlign::Bottom => 0,
            VAlign::Center => 1,
            VAlign::Top => 2,
        };
        a | v << 2 | flags
    }
    fn align(&self) -> Align {
        match self.bits & 3 {
            1 => Align::Center,
            2 => Align::Right,
            _ => Align::Left,
        }
    }
    fn valign(&self) -> VAlign {
        match self.bits >> 2 & 3 {
            1 => VAlign::Center,
            2 => VAlign::Top,
            _ => VAlign::Bottom,
        }
    }
}

#[derive(Default)]
struct Cells {
    rows: Vec<Vec<Option<CellText>>>,
    cols: usize,
    merges: Vec<Merge>,
    /// Rows and columns frozen at the top and left.
    frozen: (usize, usize),
    /// Cells whose text mixes fonts, with its runs.
    rich: HashMap<(u32, u32), Box<[Run]>>,
    /// Colour-scale fills and data bars.
    cond: HashMap<(u32, u32), CondLook>,
    /// Each cell's style index by row then column, and each style's fill, font and borders;
    /// both empty when no style has any.
    cell_xf: Vec<Vec<u16>>,
    looks: Vec<Option<CellStyle>>,
    /// Column widths and row heights; `None` for the grid's defaults (formats that do not
    /// say, or a package that could not be read for them).
    layout: Option<(Axis, Axis)>,
    /// Lazily cloned column-width axis once the user interactively resizes a column.
    col_override: Option<Axis>,
    /// The same sheet read up to the cap, while a background thread is still reading it.
    /// Dropped (another sheet, another file), it stops that read.
    rest: Option<Later<Cells>>,
    /// [`plain`](Self::plain), worked out on the first paint.
    plain: std::cell::OnceCell<bool>,
    /// The rows the sheet says it has (its `dimension`), when it says.
    declared_rows: Option<usize>,
    /// [`row_bytes`](Self::row_bytes), worked out once.
    row_bytes: std::cell::OnceCell<u64>,
    /// True while a styled sheet is painted on dark harmonized paper, so cells with explicit
    /// light background fills preserve dark readable text.
    dark_sheet: bool,
}

impl Cells {
    /// True when nothing in the sheet has a colour of its own (fills, borders, coloured
    /// fonts, colour scales): it is plain content and goes dark with the theme. Black text
    /// counts as plain, since it is what Excel writes for "automatic".
    fn plain(&self) -> bool {
        *self.plain.get_or_init(|| self.work_out_plain())
    }

    fn work_out_plain(&self) -> bool {
        let plain_font = |c: Option<Color>| c.is_none_or(|c| c == Color::BLACK);
        self.cond.is_empty()
            && self.looks.iter().flatten().all(|l| {
                l.fill.is_none() && l.borders.iter().all(Option::is_none) && l.font.is_none_or(|f| plain_font(f.color))
            })
            && self.rich.values().flat_map(|runs| runs.iter()).all(|r| r.font.is_none_or(|f| plain_font(f.color)))
    }

    /// Memory the rows read take, on average per row: their cells, texts and styles.
    fn row_bytes(&self) -> u64 {
        *self.row_bytes.get_or_init(|| {
            let vec = std::mem::size_of::<Vec<u8>>();
            let cell = std::mem::size_of::<Option<CellText>>();
            let cells: usize = self.rows.iter().map(|r| vec + r.capacity() * cell + r.iter().flatten().map(|c| c.text.capacity()).sum::<usize>()).sum();
            let styles: usize = self.cell_xf.iter().map(|r| vec + r.capacity() * 2).sum();
            ((cells + styles) / self.rows.len().max(1)) as u64
        })
    }

    fn put(&mut self, row: usize, col: usize, cell: CellText) {
        if cell.text.is_empty() {
            return;
        }
        if self.rows.len() <= row {
            self.rows.resize_with(row + 1, Vec::new);
        }
        let r = &mut self.rows[row];
        if r.len() <= col {
            r.resize_with(col + 1, || None);
        }
        r[col] = Some(cell);
        self.cols = self.cols.max(col + 1);
    }
}

impl Cells {
    /// Swaps in the rows read in the background, if they are ready, or with `wait`, once they
    /// are. A failed read keeps what is here.
    fn take_rest(&mut self, wait: bool) {
        let Some(rest) = &self.rest else { return };
        let got = match rest.take() {
            Answer::Ready(cells) => Some(cells),
            Answer::Waiting if wait => rest.wait(),
            Answer::Waiting => return,
            Answer::None => None,
        };
        match got {
            Some(mut cells) => {
                cells.col_override = self.col_override.take();
                *self = cells;
            }
            None => self.rest = None,
        }
    }

    fn col_axis_mut(&mut self) -> &mut Axis {
        if self.col_override.is_none() {
            let base = match &self.layout {
                Some((cols, _)) => cols.clone(),
                None => grid::DEFAULT_COLS.clone(),
            };
            self.col_override = Some(base);
        }
        self.col_override.as_mut().expect("col_override initialized")
    }
}

impl GridSource for Cells {
    fn settle(&mut self) {
        // Copy everything up to the cap, not just the rows read before the first paint.
        self.take_rest(true);
    }
    fn rows(&self) -> usize {
        self.rows.len()
    }
    fn cols(&self) -> usize {
        self.cols
    }
    fn cell(&mut self, row: usize, col: usize) -> Option<GridCell<'_>> {
        let c = self.rows.get(row)?.get(col)?.as_ref()?;
        let mut color = c.color;
        if self.dark_sheet && color.is_none() {
            let fill = self
                .cond(row, col)
                .and_then(|k| k.fill)
                .or_else(|| self.style(row, col).and_then(|s| s.fill));
            if let Some(bg) = fill {
                let font_color = self.style(row, col).and_then(|s| s.font).and_then(|f| f.color);
                if font_color.is_none_or(|fc| fc == Color::BLACK) && luma(bg) > 0.55 {
                    color = Some(Color::hex(0x1B1D20));
                }
            }
        }
        Some(GridCell {
            text: &c.text,
            align: c.align(),
            valign: c.valign(),
            wrap: c.bits & WRAP != 0,
            color,
            indent: c.indent,
            angle: c.angle,
            shrink: c.bits & SHRINK != 0,
            number: c.bits & NUMBER != 0,
        })
    }
    fn col_axis(&self) -> &Axis {
        if let Some(cols) = &self.col_override {
            return cols;
        }
        match &self.layout {
            Some((cols, _)) => cols,
            None => &grid::DEFAULT_COLS,
        }
    }
    fn row_axis(&self) -> &Axis {
        match &self.layout {
            Some((_, rows)) => rows,
            None => &grid::DEFAULT_ROWS,
        }
    }
    fn merges(&self) -> &[Merge] {
        &self.merges
    }
    fn style(&self, row: usize, col: usize) -> Option<&CellStyle> {
        let i = *self.cell_xf.get(row)?.get(col)?;
        self.looks.get(i as usize)?.as_ref()
    }
    fn frozen(&self) -> (usize, usize) {
        self.frozen
    }
    fn cond(&self, row: usize, col: usize) -> Option<CondLook> {
        if self.cond.is_empty() {
            return None;
        }
        self.cond.get(&(row as u32, col as u32)).copied()
    }
    fn runs(&self, row: usize, col: usize) -> Option<&[Run]> {
        if self.rich.is_empty() {
            return None;
        }
        self.rich.get(&(row as u32, col as u32)).map(|r| &r[..])
    }
}

/// Sheet XML read past the first rows, before the first paint, looking for merged cells
/// (which Excel stores after all the rows). A sheet longer than this shows its merges once
/// the background read of the rest gets there.
const FIRST_MERGE_BUDGET: u64 = 2 << 20;

/// Largest xls or ods file read: calamine loads those whole, so a bigger one could take the
/// Viewer far past its RAM budget. Bigger ones get a File card.
pub const MAX_WHOLE_READ: u64 = 5 << 20;

/// Largest size the parts of a workbook that are read whole may unpack to: the shared strings,
/// styles and workbook parts of an xlsx or xlsb, and the content of an ods. A few MB on disk
/// can unpack to GBs; a workbook past this gets a File card. (Worksheets are read as a
/// stream, so they have no such limit.)
pub const MAX_UNPACKED: u64 = 64 << 20;

/// Refuses a zip-packed workbook with a part that is read whole and unpacks past
/// [`MAX_UNPACKED`]. Anything else, also a file that isn't a zip, is left for the reader.
fn check_unpacked(path: &Path) -> Result<(), String> {
    let Ok(file) = crate::documents::file_access::open(path) else { return Ok(()) };
    let Ok(mut zip) = zip::ZipArchive::new(BufReader::new(file)) else { return Ok(()) };
    let whole = |name: &str| {
        let name = name.to_ascii_lowercase();
        !name.contains("/worksheets/") && (name.ends_with(".xml") || name.ends_with(".bin") || name.ends_with(".rels"))
    };
    let read_whole: Vec<usize> =
        (0..zip.len()).filter(|&i| matches!(zip.name_for_index(i), Some(Ok(n)) if whole(&n))).collect();
    for i in read_whole {
        // The reader stops with an error at the size the directory gives, so a part can't
        // unpack to more than it says here.
        if zip.by_index_raw(i).is_ok_and(|part| part.size() > MAX_UNPACKED) {
            return Err("This workbook is too large to preview".to_string());
        }
    }
    Ok(())
}

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let max_rows = row_cap(ctx);
    let (sheets, cells) = load_first(path, None, max_rows, ctx.max_cols, ctx.host)?;
    Ok(Box::new(SheetDocument {
        path: path.to_path_buf(),
        max_rows,
        max_cols: ctx.max_cols,
        sheets,
        active: 0,
        cells,
        bg: ctx.host,
        offers_all: !ctx.show_all && ctx.embedded_rows.is_none(),
        search_query: String::new(),
        search_hits: Vec::new(),
        search_active: None,
        hl_match: sheet_hl_bitmap(false),
        hl_active: sheet_hl_bitmap(true),
        preview_bar: CellPreviewBar::default(),
        col_drag: None,
        col_overrides: HashMap::new(),
    }))
}

/// [`load`] for the first paint: up to [`FIRST_ROWS`] rows now and, if the sheet may go on
/// past them, the rest (up to `max_rows`) from a background thread, started through `bg`.
/// Sheet names, and the first rows with the rest of the rows still being read (if any) in
/// [`Cells::rest`].
type FirstLoad = (Vec<String>, Cells);

fn load_first(path: &Path, name: Option<&str>, max_rows: usize, max_cols: usize, bg: Host) -> Result<FirstLoad, String> {
    let go_on = AtomicBool::new(false);
    if max_rows <= FIRST_ROWS || matches!(kind(path), Kind::Whole) {
        return load(path, name, max_rows, max_cols, u64::MAX, &go_on);
    }
    let (sheets, mut cells) = load(path, name, FIRST_ROWS, max_cols, FIRST_MERGE_BUDGET, &go_on)?;
    if cells.rows.len() < FIRST_ROWS {
        return Ok((sheets, cells));
    }
    let name = name.map(str::to_string).or_else(|| sheets.first().cloned());
    let path = path.to_path_buf();
    // The document may go (another file, another tab): the read then stops at the next cell.
    let rest = bg.start("sheet rows", move |stop| load(&path, name.as_deref(), max_rows, max_cols, u64::MAX, stop).ok().map(|(_, c)| c));
    // No thread to be had: the first rows are all it shows.
    cells.rest = rest.ok();
    Ok((sheets, cells))
}

/// How calamine reads a workbook.
enum Kind {
    /// Cell by cell, with each cell's number format (xlsx, xlsm).
    Xlsx,
    /// Cell by cell (xlsb).
    Xlsb,
    /// The whole workbook at once (xls, ods).
    Whole,
}

fn kind(path: &Path) -> Kind {
    match super::extension(path).as_str() {
        "xlsx" | "xlsm" => Kind::Xlsx,
        "xlsb" => Kind::Xlsb,
        _ => Kind::Whole,
    }
}

/// Opens the workbook once and reads sheet `name` (the first sheet if `None`), keeping at
/// most `max_rows` by `max_cols` cells from A1. Returns every sheet's name too.
/// Up to `merge_budget` bytes of sheet XML past the cap are read looking for merged cells.
/// Cell reading gives up (an error) once `stop` is set.
fn load(
    path: &Path,
    name: Option<&str>,
    max_rows: usize,
    max_cols: usize,
    merge_budget: u64,
    stop: &AtomicBool,
) -> Result<(Vec<String>, Cells), String> {
    fn pick(sheets: &[String], name: Option<&str>) -> Result<String, String> {
        name.or(sheets.first().map(String::as_str)).map(str::to_string).ok_or_else(|| "Workbook has no sheets".to_string())
    }
    /// The sheets Excel shows as tabs: all but the hidden ones (all, if every one is hidden).
    fn visible(meta: &[calamine::Sheet]) -> Vec<String> {
        let shown: Vec<String> =
            meta.iter().filter(|s| s.visible == calamine::SheetVisible::Visible).map(|s| s.name.clone()).collect();
        if shown.is_empty() {
            meta.iter().map(|s| s.name.clone()).collect()
        } else {
            shown
        }
    }
    check_unpacked(path)?;
    match kind(path) {
        Kind::Xlsx => {
            let file = crate::documents::file_access::open(path).map_err(|e| e.to_string())?;
            let mut wb: Xlsx<_> = Xlsx::new(BufReader::new(file)).map_err(|e: calamine::XlsxError| e.to_string())?;
            let sheets = visible(wb.sheets_metadata());
            let name = pick(&sheets, name)?;
            let formats = xlsx_formats::read(path, &name, max_rows, max_cols, merge_budget);
            let mut reader = wb.worksheet_cells_reader(&name).map_err(|e| e.to_string())?;
            let declared = declared_rows(reader.dimensions());
            // Numbers in cells that colour scales and data bars cover, for working out their looks.
            let ranges: Vec<Merge> = formats.iter().flat_map(|f| f.cond.iter().flat_map(|c| c.ranges.iter().copied())).collect();
            let mut values: HashMap<(u32, u32), f64> = HashMap::new();
            let mut cells = stream(
                || next_unless(stop, || reader.next_cell().map_err(|e| e.to_string())),
                max_rows,
                max_cols,
                |r, c| formats.as_ref().and_then(|f| f.xf(r, c).map(|x| (x, f.date1904))),
                |r, c, v| {
                    if !ranges.is_empty() && ranges.iter().any(|m| m.contains(r as usize, c as usize)) {
                        let n = match v {
                            DataRef::Int(i) => Some(*i as f64),
                            DataRef::Float(x) => Some(*x),
                            DataRef::DateTime(d) => Some(d.as_f64()),
                            _ => None,
                        };
                        if let Some(n) = n.filter(|n| n.is_finite()) {
                            values.insert((r, c), n);
                        }
                    }
                },
            )?;
            cells.declared_rows = declared;
            if let Some(f) = formats {
                cells.layout = Some((f.cols, f.rows));
                cells.merges = f.merges.unwrap_or_default();
                cells.frozen = (f.frozen.0 as usize, f.frozen.1 as usize);
                cells.rich = f.rich;
                cells.cond = cond::looks(&f.cond, &values);
                if f.xfs.iter().any(|x| x.look.is_some()) {
                    cells.looks = f.xfs.iter().map(|x| x.look).collect();
                    cells.cell_xf = f.cell_xf;
                }
            }
            Ok((sheets, cells))
        }
        Kind::Xlsb => {
            let file = crate::documents::file_access::open(path).map_err(|e| e.to_string())?;
            let mut wb: Xlsb<_> = Xlsb::new(BufReader::new(file)).map_err(|e: calamine::XlsbError| e.to_string())?;
            let sheets = visible(wb.sheets_metadata());
            let name = pick(&sheets, name)?;
            let mut reader = wb.worksheet_cells_reader(&name).map_err(|e| e.to_string())?;
            let declared = declared_rows(reader.dimensions());
            let mut cells = stream(
                || next_unless(stop, || reader.next_cell().map_err(|e| e.to_string())),
                max_rows,
                max_cols,
                |_, _| None,
                |_, _, _| {},
            )?;
            cells.declared_rows = declared;
            Ok((sheets, cells))
        }
        Kind::Whole => {
            let size = crate::documents::file_access::metadata(path).map_err(|e| e.to_string())?.len();
            if size > MAX_WHOLE_READ {
                return Err("This workbook is too large to preview".to_string());
            }
            let mut wb = whole_workbook(path)?;
            let sheets = visible(wb.sheets_metadata());
            let name = pick(&sheets, name)?;
            let range = wb.worksheet_range(&name).map_err(|e| e.to_string())?;
            Ok((sheets, whole_cells(&range, max_rows, max_cols)))
        }
    }
}

/// The rows a sheet's `dimension` says it has, if it says (calamine gives A1:A1 when not).
fn declared_rows(d: calamine::Dimensions) -> Option<usize> {
    (d.end.0 > 0).then_some(d.end.0 as usize + 1)
}

/// The capped cells of a sheet read whole (xls, ods).
fn whole_cells(range: &calamine::Range<Data>, max_rows: usize, max_cols: usize) -> Cells {
    let mut cells = Cells { declared_rows: range.end().map(|(r, _)| r as usize + 1), ..Cells::default() };
    let (r0, c0) = range.start().unwrap_or((0, 0));
    for (r, c, v) in range.used_cells() {
        let (r, c) = (r0 as usize + r, c0 as usize + c);
        if r < max_rows && c < max_cols {
            cells.put(r, c, display(&data_ref(v), None));
        }
    }
    cells
}

/// Every visible sheet of an xls or ods workbook from one read of it, capped: calamine reads
/// those whole anyway, so a sheet past the first costs no second read.
fn load_whole_all(path: &Path, max_rows: usize, max_cols: usize) -> Result<Vec<(String, Cells)>, String> {
    let size = crate::documents::file_access::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_WHOLE_READ {
        return Err("This workbook is too large to preview".to_string());
    }
    check_unpacked(path)?;
    let mut wb = whole_workbook(path)?;
    let meta = wb.sheets_metadata().to_vec();
    let shown: Vec<String> =
        meta.iter().filter(|s| s.visible == calamine::SheetVisible::Visible).map(|s| s.name.clone()).collect();
    let names = if shown.is_empty() { meta.iter().map(|s| s.name.clone()).collect() } else { shown };
    if names.is_empty() {
        return Err("Workbook has no sheets".to_string());
    }
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        // A sheet that can't be read shows empty rather than losing the others.
        let cells = wb.worksheet_range(&name).map(|r| whole_cells(&r, max_rows, max_cols)).unwrap_or_default();
        out.push((name, cells));
    }
    Ok(out)
}

/// A workbook shown inside another document (an email's attachment), one document per
/// visible sheet, each opened once: an xlsx or xlsb sheet is read straight away when it is
/// asked for (never the first sheet first), and an xls or ods workbook is read once, every
/// sheet's capped cells kept from that read until their documents are taken.
pub struct Book {
    path: PathBuf,
    max_rows: usize,
    max_cols: usize,
    sheets: Vec<String>,
    /// xls/ods: the sheets read with the first, by index (the first is taken at open).
    read: Vec<Option<Cells>>,
    bg: Host,
}

/// Opens `path` as a [`Book`], with its first sheet's document.
pub fn open_book(path: &Path, ctx: &OpenContext) -> Result<(Book, Box<dyn Document>), String> {
    let mut book = Book {
        path: path.to_path_buf(),
        max_rows: ctx.max_rows,
        max_cols: ctx.max_cols,
        sheets: Vec::new(),
        read: Vec::new(),
        bg: ctx.host,
    };
    let first = match kind(path) {
        Kind::Whole => {
            let all = load_whole_all(path, ctx.max_rows, ctx.max_cols)?;
            let (sheets, mut read): (Vec<String>, Vec<Option<Cells>>) = all.into_iter().map(|(n, c)| (n, Some(c))).unzip();
            let cells = read[0].take().unwrap_or_default();
            book.sheets = sheets;
            book.read = read;
            cells
        }
        _ => {
            let (sheets, cells) = load_first(path, None, ctx.max_rows, ctx.max_cols, ctx.host)?;
            book.sheets = sheets;
            cells
        }
    };
    let doc = book.document(0, first);
    Ok((book, doc))
}

impl Book {
    /// The visible sheets' names, in tab order.
    pub fn names(&self) -> &[String] {
        &self.sheets
    }

    /// Sheet `index`'s document (once each: a second ask for the same sheet reads it again).
    pub fn sheet(&mut self, index: usize) -> Result<Box<dyn Document>, String> {
        let name = self.sheets.get(index).ok_or("This sheet couldn't be read")?.clone();
        let cells = match self.read.get_mut(index).and_then(Option::take) {
            Some(cells) => cells,
            None => load_first(&self.path, Some(&name), self.max_rows, self.max_cols, self.bg)?.1,
        };
        Ok(self.document(index, cells))
    }

    fn document(&self, active: usize, cells: Cells) -> Box<dyn Document> {
        Box::new(SheetDocument {
            path: self.path.clone(),
            max_rows: self.max_rows,
            max_cols: self.max_cols,
            sheets: self.sheets.clone(),
            active,
            cells,
            bg: self.bg,
            offers_all: false,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_active: None,
            hl_match: sheet_hl_bitmap(false),
            hl_active: sheet_hl_bitmap(true),
            preview_bar: CellPreviewBar::default(),
            col_drag: None,
            col_overrides: HashMap::new(),
        })
    }
}

/// Reads cells in row order from `next` until the row cap, formatting each with `format_of`.
/// The next cell from `next`, or an error once `stop` is set.
fn next_unless<T>(stop: &AtomicBool, next: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    if stop.load(Relaxed) {
        return Err("stopped".to_string());
    }
    next()
}

fn stream<'a, 'f>(
    mut next: impl FnMut() -> Result<Option<Cell<DataRef<'a>>>, String>,
    max_rows: usize,
    max_cols: usize,
    format_of: impl Fn(u32, u32) -> Option<(&'f Xf, bool)>,
    mut seen: impl FnMut(u32, u32, &DataRef),
) -> Result<Cells, String> {
    let mut cells = Cells::default();
    while let Some(cell) = next()? {
        let (r, c) = cell.get_position();
        if r as usize >= max_rows {
            break;
        }
        if (c as usize) < max_cols {
            seen(r, c, cell.get_value());
            cells.put(r as usize, c as usize, display(cell.get_value(), format_of(r, c)));
        }
    }
    Ok(cells)
}

fn data_ref(v: &Data) -> DataRef<'_> {
    match v {
        Data::Int(i) => DataRef::Int(*i),
        Data::Float(x) => DataRef::Float(*x),
        Data::String(s) => DataRef::SharedString(s),
        Data::Bool(b) => DataRef::Bool(*b),
        Data::DateTime(d) => DataRef::DateTime(*d),
        Data::DateTimeIso(s) => DataRef::DateTimeIso(s.clone()),
        Data::DurationIso(s) => DataRef::DurationIso(s.clone()),
        Data::Error(e) => DataRef::Error(e.clone()),
        Data::Empty => DataRef::Empty,
    }
}

/// What Excel shows for a saved value in a cell of style `xf`, and where in the cell.
fn display(v: &DataRef, xf: Option<(&Xf, bool)>) -> CellText {
    let fmt = xf.and_then(|(x, date1904)| Some((x.fmt.as_deref()?, date1904)));
    let (text, align, color) = shown(v, fmt);
    let number = matches!(v, DataRef::Int(_) | DataRef::Float(_) | DataRef::DateTime(_));
    let mut flags = if number { NUMBER } else { 0 };
    let (align, valign, indent, angle) = match xf {
        Some((x, _)) => {
            flags |= if x.wrap { WRAP } else { 0 } | if x.shrink { SHRINK } else { 0 };
            (x.halign.unwrap_or(align), x.valign, x.indent, x.angle)
        }
        None => (align, VAlign::Bottom, 0, 0),
    };
    CellText { text, bits: CellText::pack(align, valign, flags), indent, angle, color }
}

/// The text Excel shows for a saved value, where General alignment puts it (numbers right,
/// text left, booleans and errors centred) and the colour its number format gives it.
fn shown(v: &DataRef, fmt: Option<(&NumFmt, bool)>) -> (String, Align, Option<Color>) {
    let number = |x: f64| match fmt {
        Some((f, date1904)) => f.format_colored(x, date1904),
        None => (numfmt::general(x), None),
    };
    let plain = |(text, align): (String, Align)| (text, align, None);
    match v {
        DataRef::Int(i) => {
            let (t, c) = number(*i as f64);
            (t, Align::Right, c)
        }
        DataRef::Float(x) => {
            let (t, c) = number(*x);
            (t, Align::Right, c)
        }
        _ => plain(shown_other(v, fmt)),
    }
}

/// [`shown`] for anything but a plain number.
fn shown_other(v: &DataRef, fmt: Option<(&NumFmt, bool)>) -> (String, Align) {
    match v {
        DataRef::Empty => (String::new(), Align::Left),
        DataRef::String(s) => (s.clone(), Align::Left),
        DataRef::SharedString(s) => (s.to_string(), Align::Left),
        DataRef::Int(i) => (numfmt::general(*i as f64), Align::Right),
        DataRef::Float(x) => (numfmt::general(*x), Align::Right),
        DataRef::DateTime(dt) => {
            let text = match fmt {
                Some((f, date1904)) => f.format(dt.as_f64(), date1904),
                None => default_datetime(dt),
            };
            (text, Align::Right)
        }
        DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => (s.replace('T', " "), Align::Right),
        DataRef::Bool(b) => ((if *b { "TRUE" } else { "FALSE" }).to_string(), Align::Center),
        DataRef::Error(e) => (e.to_string(), Align::Center),
    }
}

/// A date or time from a reader that says only that a cell is one (xls, xlsb): Excel's usual
/// short date, time, or both; elapsed time for durations.
fn default_datetime(dt: &ExcelDateTime) -> String {
    let v = dt.as_f64();
    let date1904 = *dt == ExcelDateTime::new(v, ExcelDateTimeType::DateTime, true)
        || *dt == ExcelDateTime::new(v, ExcelDateTimeType::TimeDelta, true);
    let duration = *dt == ExcelDateTime::new(v, ExcelDateTimeType::TimeDelta, date1904);
    let code = if duration {
        "[h]:mm:ss".to_string()
    } else if v < 1.0 {
        "h:mm:ss".to_string()
    } else {
        numfmt::builtin_local(if v.fract() == 0.0 { 14 } else { 22 }).unwrap_or_default()
    };
    NumFmt::parse(&code).format(v, date1904)
}

impl SheetDocument {
    fn cell_text_at(&self, mut row: usize, mut col: usize) -> Option<String> {
        if let Some(mg) = self.cells.merges.iter().find(|m| m.contains(row, col)) {
            row = mg.row as usize;
            col = mg.col as usize;
        }
        self.cells
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .and_then(|o| o.as_ref())
            .map(|ct| ct.text.clone())
    }

    fn grid_viewport(vp: &Viewport) -> (Viewport, i32) {
        let sb_pad = if !super::page_stack::legacy_chrome() && !vp.text_only && vp.width > vp.px(80) {
            vp.px(10)
        } else {
            0
        };
        let grid_vp = if sb_pad > 0 { Viewport { width: vp.width - sb_pad, ..*vp } } else { *vp };
        (grid_vp, sb_pad)
    }

    fn apply_col_width(&mut self, col: usize, width: i32) {
        let width = width.clamp(grid::MIN_COL_W, grid::MAX_COL_W);
        self.cells.col_axis_mut().set_width(col, width);
    }

    fn handle_click(&mut self, vp: &Viewport, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        if self.preview_bar.handle_bar_click(x, y, self.bg.platform) {
            return Some(*vp);
        }
        if super::tabs::click_overflow(x, y) {
            return Some(*vp);
        }
        let (grid_vp, _) = Self::grid_viewport(vp);
        if !ctrl && !shift {
            if let Some(col) = grid::hit_col_divider(&self.cells, &grid_vp, x, y) {
                let cur_w = self.cells.col_axis().size(col);
                let frozen_cols = self.cells.frozen.1;
                let start_content_x = if col < frozen_cols { x } else { x.saturating_add(vp.scroll_x) };
                self.col_drag = Some(ColDrag { col, start_content_x, start_w: cur_w });
                return Some(*vp);
            }
        }
        if !super::page_stack::legacy_chrome() && !ctrl {
            if shift {
                self.preview_bar.clear();
            } else {
                match grid::hit(&self.cells, vp, x, y) {
                    (Some(r), Some(c)) => {
                        if r >= self.cells.rows.len() && self.cells.rest.is_some() {
                            self.cells.take_rest(true);
                        }
                        let (mut rr, mut cc) = (r, c);
                        if let Some(mg) = self.cells.merges.iter().find(|m| m.contains(rr, cc)) {
                            rr = mg.row as usize;
                            cc = mg.col as usize;
                        }
                        let text = self.cell_text_at(rr, cc);
                        self.preview_bar.set_cell(rr, cc, text);
                    }
                    _ => self.preview_bar.clear(),
                }
            }
        }
        None
    }

    fn rebuild_search_hits(&mut self) {
        self.search_hits.clear();
        if self.search_query.is_empty() {
            return;
        }
        let row_axis = self.cells.row_axis().clone();
        let col_axis = self.cells.col_axis().clone();
        for (r, row) in self.cells.rows.iter().enumerate() {
            if row_axis.is_hidden(r) {
                continue;
            }
            for (c, cell) in row.iter().enumerate() {
                if col_axis.is_hidden(c) {
                    continue;
                }
                if let Some(ct) = cell {
                    if ct.text.to_lowercase().contains(&self.search_query) {
                        self.search_hits.push((r, c));
                        if self.search_hits.len() >= MAX_SEARCH_HITS {
                            return;
                        }
                    }
                }
            }
        }
    }
}

impl Document for SheetDocument {
    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Cells(&mut self.cells)
    }

    fn kind(&self) -> &'static str {
        "sheet"
    }

    fn tabs(&self) -> Vec<String> {
        self.sheets.clone()
    }

    fn active_tab(&self) -> usize {
        self.active
    }

    fn capped(&self) -> bool {
        self.cells.rows.len() >= self.max_rows
    }

    fn show_all(&self) -> Option<AllCost> {
        // Offered once the rows up to the cap are all in, and only if they reach it.
        if !self.offers_all || self.cells.rest.is_some() || !self.capped() {
            return None;
        }
        let read = self.cells.rows.len();
        // A sheet that says it ends right at the cap has nothing more to show.
        let more = match self.cells.declared_rows {
            Some(n) if n <= read => return None,
            n => n.map(|n| (n - read) as u64),
        };
        Some(show_all::cost_of(more, self.cells.row_bytes(), ALL_ROWS.saturating_sub(read) as u64))
    }

    fn select_tab(&mut self, index: usize) -> bool {
        let Some(name) = self.sheets.get(index) else { return false };
        if index == self.active {
            return true;
        }
        match load_first(&self.path, Some(name), self.max_rows, self.max_cols, self.bg) {
            Ok((_, mut cells)) => {
                if let Some(ov) = self.cells.col_override.take() {
                    self.col_overrides.insert(self.active, ov);
                }
                cells.col_override = self.col_overrides.remove(&index);
                self.cells = cells;
                self.active = index;
                self.col_drag = None;
                self.search_active = None;
                self.preview_bar.clear();
                self.rebuild_search_hits();
                true
            }
            Err(_) => false,
        }
    }

    fn clickable_at(&mut self, _vp: &Viewport, _measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.preview_bar.clickable_at(x, y) || super::tabs::hit_overflow(x, y).is_some()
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
        let (grid_vp, _) = Self::grid_viewport(vp);
        grid::hit_col_divider(&self.cells, &grid_vp, x, y).is_some()
    }

    fn drag(&mut self, vp: &Viewport, x: i32, _y: i32) -> bool {
        let Some(drag) = self.col_drag else {
            return false;
        };
        let frozen_cols = self.cells.frozen.1;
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
        let (grid_vp, _) = Self::grid_viewport(vp);
        let Some(col) = grid::hit_col_divider(&self.cells, &grid_vp, x, y) else {
            return false;
        };
        self.col_drag = None;
        let width = grid::autofit_col_width(&mut self.cells, col, vp, measure);
        self.apply_col_width(col, width);
        true
    }

    fn search(&mut self, query: &str, vp: &Viewport, _measure: &dyn Measure) -> Vec<SearchHit> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            self.search_query.clear();
            self.search_hits.clear();
            self.search_active = None;
            return Vec::new();
        }
        if self.cells.rest.is_some() {
            self.cells.take_rest(true);
        }
        if needle != self.search_query {
            self.search_query = needle;
            self.rebuild_search_hits();
        }
        let base_vp = vp.scrolled(0, 0);
        let hdr_h = grid::row_height(vp);
        let top_pad = vp.px(60);
        let frozen_rows = self.cells.frozen.0;
        self.search_hits
            .iter()
            .map(|&(r, c)| {
                let y = if r < frozen_rows {
                    0
                } else {
                    let cell_r = grid::cell_rect(&self.cells, &base_vp, r, c);
                    (cell_r.y - hdr_h - top_pad).max(0)
                };
                SearchHit {
                    y,
                    page: None,
                    label: Some(format!("{}{}", grid::col_name(c), r + 1)),
                }
            })
            .collect()
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            self.search_query.clear();
            self.search_hits.clear();
            self.search_active = None;
        } else {
            if needle != self.search_query {
                self.search_query = needle;
                self.rebuild_search_hits();
            }
            self.search_active = active;
        }
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        if self.cells.rest.is_some() {
            // Rows this view reaches (with a screen to spare): past what is read, wait.
            let reach = grid::hit(&self.cells, vp, 0, vp.height * 2).0.unwrap_or(0);
            self.cells.take_rest(reach >= self.cells.rows.len());
        }
        let theme_pal = theme::palette();
        // Plain sheets follow the theme; styled sheets harmonize unstyled paper on tinted light
        // themes (LightPaper/LightCool) and in modern dark chrome while preserving explicit fills.
        let pal = if self.cells.plain() {
            theme_pal
        } else if !theme_pal.dark && theme_pal.paper != Color::WHITE {
            theme::Palette {
                paper: theme_pal.paper,
                header: theme_pal.header,
                grid: theme_pal.grid,
                text: theme_pal.text,
                accent: theme_pal.accent,
                ..theme::Palette::LIGHT
            }
        } else if theme_pal.dark && !super::page_stack::legacy_chrome() {
            theme_pal
        } else {
            theme::Palette::LIGHT
        };
        self.cells.dark_sheet = pal.dark && !self.cells.plain();
        // Reserve subtle right padding in modern chrome so the 6px vertical scrollbar never touches
        // right-aligned cell text.
        let (grid_vp, sb_pad) = Self::grid_viewport(vp);
        let mut f = grid::view(&mut self.cells, &grid_vp, m, &pal);
        if sb_pad > 0 {
            let inner_w = grid_vp.width;
            let hdr_h = grid::row_height(vp);
            f.fill(Rect::new(inner_w, 0, sb_pad, hdr_h), pal.header);
            f.fill(Rect::new(inner_w, hdr_h, sb_pad, (vp.height - hdr_h).max(0)), pal.paper);
            f.extent.width = f.extent.width.saturating_add(sb_pad);
        }
        if !vp.text_only && !self.search_hits.is_empty() {
            let hdr_h = grid::row_height(vp);
            let hdr_w = vp.px(44);
            let max_x = grid_vp.width;
            let max_y = vp.height;
            let border_c = theme::ui_colors().accent;
            let bw = vp.px(2).max(1);
            for (idx, &(r, c)) in self.search_hits.iter().enumerate() {
                let rect = grid::cell_rect(&self.cells, &grid_vp, r, c);
                let x0 = rect.x.max(hdr_w);
                let y0 = rect.y.max(hdr_h);
                let x1 = rect.right().min(max_x);
                let y1 = rect.bottom().min(max_y);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                let vis = Rect::new(x0, y0, x1 - x0, y1 - y0);
                let is_active = self.search_active == Some(idx);
                f.items.push(Item::Bitmap {
                    rect: vis,
                    bitmap: if is_active { self.hl_active.clone() } else { self.hl_match.clone() },
                });
                if is_active {
                    f.fill(Rect::new(vis.x, vis.y, vis.w, bw), border_c);
                    f.fill(Rect::new(vis.x, vis.bottom() - bw, vis.w, bw), border_c);
                    f.fill(Rect::new(vis.x, vis.y, bw, vis.h), border_c);
                    f.fill(Rect::new(vis.right() - bw, vis.y, bw, vis.h), border_c);
                }
            }
        }
        self.preview_bar.sync_selection(vp, self.cells.rows.len(), self.cells.cols);
        self.preview_bar.draw(&mut f, vp, m, pal.paper);
        f
    }
}

/// An xls or ods workbook, read whole into memory (calamine reads those whole anyway) through
/// `file_access`, so a Viewer that can't open files by name reads it too.
fn whole_workbook(path: &Path) -> Result<calamine::Sheets<std::io::Cursor<Vec<u8>>>, String> {
    let bytes = crate::documents::file_access::read(path).map_err(|e| e.to_string())?;
    calamine::open_workbook_auto_from_rs(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::FixedMeasure;

    fn text_cell(s: &str) -> CellText {
        CellText {
            text: s.to_string(),
            bits: CellText::pack(Align::Left, VAlign::Bottom, 0),
            indent: 0,
            angle: 0,
            color: None,
        }
    }

    #[test]
    fn column_drag_resize_and_double_click_autofit() {
        let mut cells = Cells::default();
        cells.put(0, 0, text_cell("id"));
        cells.put(0, 1, text_cell("notes"));
        cells.put(1, 0, text_cell("1"));
        cells.put(1, 1, text_cell("A moderately long spreadsheet note that needs extra room"));

        let mut doc = SheetDocument {
            path: PathBuf::new(),
            max_rows: 1000,
            max_cols: 100,
            sheets: vec!["Sheet1".to_string()],
            active: 0,
            cells,
            bg: Host::INLINE,
            offers_all: false,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_active: None,
            hl_match: sheet_hl_bitmap(false),
            hl_active: sheet_hl_bitmap(true),
            preview_bar: CellPreviewBar::default(),
            col_drag: None,
            col_overrides: HashMap::new(),
        };

        let vp = Viewport::new(800, 400);
        // Unmodified sheet allocates no override axis.
        assert!(doc.cells.col_override.is_none());
        assert_eq!(doc.cells.col_axis().size(0), 110);

        // Col 0 right border at 44 + 110 = 154.
        assert!(doc.resize_cursor_at(&vp, 154, 10));
        assert!(!doc.resize_cursor_at(&vp, 100, 10));
        assert!(!doc.resize_cursor_at(&vp, 154, 30));

        // Click on divider starts drag and consumes the click.
        assert!(!doc.is_dragging());
        assert!(doc.click(&vp, &FixedMeasure, 154, 10).is_some());
        assert!(doc.is_dragging());
        assert!(doc.resize_cursor_at(&vp, 100, 200));
        assert!(doc.drag(&vp, 214, 10));
        assert_eq!(doc.cells.col_axis().size(0), 170);

        // Clamp to MIN_COL_W and MAX_COL_W.
        assert!(doc.drag(&vp, -500, 10));
        assert_eq!(doc.cells.col_axis().size(0), grid::MIN_COL_W);
        assert!(doc.drag(&vp, 2000, 10));
        assert_eq!(doc.cells.col_axis().size(0), grid::MAX_COL_W);

        // Reset col 0 to 110 and release drag.
        assert!(doc.drag(&vp, 154, 10));
        assert_eq!(doc.cells.col_axis().size(0), 110);
        doc.release_drag();
        assert!(!doc.is_dragging());
        assert!(!doc.drag(&vp, 220, 10));

        // Scrolled drag stays anchored in content X when scroll_x clamps during shrink.
        let scrolled = vp.scrolled(50, 0);
        // Col 1 border at 44 + 110 + 110 - 50 = 214.
        assert!(doc.click(&scrolled, &FixedMeasure, 214, 10).is_some());
        assert!(doc.drag(&scrolled, 194, 10));
        assert_eq!(doc.cells.col_axis().size(1), 90);
        // Viewport scroll_x clamps down by 20 -> 30; same cursor at x=214 keeps width=90 instead of jumping back to 110.
        let clamped_vp = vp.scrolled(30, 0);
        assert!(doc.drag(&clamped_vp, 214, 10));
        assert_eq!(doc.cells.col_axis().size(1), 90);
        doc.release_drag();

        // Modern chrome sb_pad (10px right scrollbar gutter) rejects divider hit-tests inside the gutter.
        let prev_legacy = super::super::page_stack::legacy_chrome();
        super::super::page_stack::set_show_label(false);
        // Col 0 right border at 154; narrow viewport of 160 has grid_vp.width = 150 -> divider at 154 is hidden in gutter.
        let gutter_vp = Viewport::new(160, 400);
        assert!(!doc.resize_cursor_at(&gutter_vp, 154, 10));
        assert!(!doc.resize_cursor_at(&gutter_vp, 152, 10));
        super::super::page_stack::set_show_label(prev_legacy);

        // Double-click col 1 divider (44 + 110 + 90 = 244) auto-fits to the long note.
        assert!(!doc.double_click_special(&vp, &FixedMeasure, 200, 10));
        assert!(doc.double_click_special(&vp, &FixedMeasure, 244, 10));
        let fitted = doc.cells.col_axis().size(1);
        assert!(fitted > 250 && fitted <= 480, "unexpected autofit width {fitted}");
    }
}
