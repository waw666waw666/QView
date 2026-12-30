//! A flowing document: paragraphs and tables wrapped to the window width and scrolled
//! vertically. Word, RTF, ODT, Markdown, contact and calendar cards parse into these blocks
//! and become a [`FlowDocument`]; email bodies (HTML, plain text and RTF) do too, inside the
//! email's own stack. This module lays them out and draws them, decoding pictures when they
//! first scroll into view.
//!
//! Its parts: [`style`] (how runs look), [`labels`] (list numbers and bullets), [`budget`]
//! (the character cap every parser works within) and [`FlowDocument`].
//!
//! The flow is laid out again only when the width or zoom changes. Pictures are named by a
//! key the format understands (a package part, an email's content id) and fetched through
//! a loader the caller passes to [`FlowView::view`].

pub mod budget;
mod document;
pub mod labels;
pub mod style;

pub use budget::{Budget, Flowed};
pub use document::{FlowDocument, NoPictures, PictureSource};
pub(crate) use document::{normalize_newlines, serialize_text};

pub use style::{family_for, hex_color, placeholder, RunStyle, DEFAULT_COLOR, DEFAULT_PT};

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::file_icons::rounded_rect_segs;
use super::outline::OutlineItem;
use super::pictures::{Picture, Pictures};
use super::rich::{self, Atom};
use super::theme::{self, Palette, Scheme, UiColors};
use super::ui_icons;
use super::{
    Align, Brush, Color, Dash, EditBlockKind, EditTarget, Family, Frame, Host, Item, Measure, Pen,
    Rect, SearchHit, Seg, Size, SourceSpan, Steps, TextStyle, Vector, Viewport, Wrapped,
};

/// Table cell padding at 96 dpi.
const CELL_PAD: i32 = 5;

/// Active theme UI colour tokens matching `pal`'s light/dark polarity.
pub(crate) fn ui_for(pal: &Palette) -> UiColors {
    let ui = theme::ui_colors();
    if ui.dark == pal.dark {
        ui
    } else {
        UiColors::for_scheme(
            if pal.dark { Scheme::DarkGraphite } else { Scheme::LightClassic },
            theme::accent(),
        )
    }
}

/// Rounded rectangle path with smooth cubic Bezier arcs on the top-left and top-right
/// corners and square bottom corners (for code block header strips).
fn top_rounded_rect_segs(x: f32, y: f32, w: f32, h: f32, r: f32) -> Vec<Seg> {
    let r = r.min(w * 0.5).min(h).max(0.0);
    let k = r * 0.552_284_8;
    let x1 = x + w;
    let y1 = y + h;
    vec![
        Seg::Move(x + r, y),
        Seg::Line(x1 - r, y),
        Seg::Cubic([x1 - r + k, y, x1, y + r - k, x1, y + r]),
        Seg::Line(x1, y1),
        Seg::Line(x, y1),
        Seg::Line(x, y + r),
        Seg::Cubic([x, y + r - k, x + r - k, y, x + r, y]),
        Seg::Close,
    ]
}

// ---------------------------------------------------------------------------------------------
// The parsed document.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagramKind {
    Math,
    Mermaid,
}

pub struct DiagramBlock {
    pub kind: DiagramKind,
    pub title: String,
    pub raw: String,
    pub show_source: bool,
    pub source_span: Option<SourceSpan>,
}

pub enum Block {
    Para(Para),
    Table(Table),
    /// A horizontal line across the column (HTML `<hr>`).
    Rule,
    /// Fenced code block card with header language tag, syntax-colored lines, and copy pill.
    CodeBox {
        lang: String,
        raw: String,
        lines: Vec<Vec<(String, Color)>>,
        bg: Color,
        border: Color,
        header_bg: Color,
        muted: Color,
        source_span: Option<SourceSpan>,
    },
    /// Clickable collapsible AI `<think>` / `<UpdateVariable>` container card.
    ThinkBox {
        summary: String,
        body: Vec<Block>,
        expanded: bool,
        source_span: Option<SourceSpan>,
    },
    /// Native vector LaTeX display formula or Mermaid diagram card.
    Diagram(DiagramBlock),
}

#[derive(Default)]
pub struct Para {
    pub inlines: Vec<Inline>,
    pub align: Align,
    /// Left indent, hanging indent, space before and after, all in twips.
    pub indent: i32,
    pub hanging: i32,
    pub before: i32,
    pub after: i32,
    /// List label ("•", "2.", "a)") and its style.
    pub label: Option<(String, RunStyle)>,
    /// Style of the paragraph mark: sets an empty paragraph's height.
    pub mark: RunStyle,
    /// Heading metadata `(level, plain_title)` recorded into the outline when laid out.
    pub heading: Option<(u8, String)>,
    /// Crisp 3px left accent bar color (e.g. Markdown blockquotes).
    pub quote_bar: Option<Color>,
    /// Subtle tinted background fill behind the paragraph (e.g. Markdown blockquotes).
    pub bg: Option<Color>,
    /// Bottom hairline rule color (e.g. under Markdown H1).
    pub rule_below: Option<Color>,
    /// External HTTP(S) URLs attached to specific `inlines` indices (sorted ascending by index).
    pub links: Vec<(usize, String)>,
    /// Source byte span in the original Markdown buffer for in-place block editing.
    pub source_span: Option<SourceSpan>,
    /// Byte span `(start, end, checked)` of a Markdown task-list marker (`[ ]` / `[x]`).
    pub task_span: Option<(usize, usize, bool)>,
}

pub enum Inline {
    Text(String, RunStyle),
    Break,
    /// A picture, drawn `w` x `h` (96-dpi px). `key` is `None` if the link is broken.
    Picture { key: Option<String>, w: i32, h: i32 },
    /// Something not rendered: a labelled box.
    Placeholder { label: &'static str, w: i32, h: i32 },
}

#[derive(Default)]
pub struct Table {
    /// Grid column widths in twips (may be empty: equal shares).
    pub grid: Vec<i32>,
    pub rows: Vec<Vec<Cell>>,
    /// Draw cell borders (docx always; HTML when the table asks for them).
    pub borders: bool,
    /// Academic three-line style (Markdown): bold top/bottom rules, header divider,
    /// thin row dividers, and generous 8px x 10px cell padding.
    pub three_line: bool,
}

pub struct Cell {
    pub span: usize,
    pub shade: Option<Color>,
    pub blocks: Vec<Block>,
}

// ---------------------------------------------------------------------------------------------
// Layout: the flow in content coordinates, redone when the width or zoom changes. It is built
// a block at a time: the first view lays out what it shows, and later views carry on, so a
// long document opens as fast as a short one.

struct PlacedEdit {
    rect: Rect,
    span: SourceSpan,
    font_px: i32,
    mono: bool,
    bold: bool,
    items_start: usize,
    items_end: usize,
}

struct Layout {
    width: i32,
    factor: f32,
    items: Vec<Placed>,
    /// Monotonically non-decreasing prefix max of `items[i].rect().bottom()` for O(log N) culling.
    prefix_max_bottom: Vec<i32>,
    /// `(item_start, min_y)` per laid-out top-level block, kept monotonically non-decreasing in `min_y`.
    block_spans: Vec<(usize, i32)>,
    outline: Vec<OutlineItem>,
    hits: Vec<HitTarget>,
    edits: Vec<PlacedEdit>,
    /// The first block not laid out yet, the y it starts from and the space after the block
    /// above it.
    next: usize,
    y: i32,
    prev_after: i32,
    next_code_id: usize,
    next_think_id: usize,
    next_diagram_id: usize,
}

/// How long a view spends laying out blocks it doesn't show, while the rest is still to do.
const LAYOUT_SLICE: Duration = Duration::from_millis(12);
/// How long a CodeBox copy pill stays in the `"已复制"` state before auto-resetting to `"复制"`.
const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1500);
/// Maximum matches returned by in-document `Ctrl+F` search.
const SEARCH_MAX_HITS: usize = 500;

enum HitTarget {
    CopyCode { rect: Rect, raw: String, id: usize },
    ToggleThink { rect: Rect, id: usize },
    ToggleDiagram { rect: Rect, id: usize },
    CopyDiagram { rect: Rect, raw: String, kind: DiagramKind, id: usize },
    OpenUrl { rect: Rect, url: String },
    ToggleTask { rect: Rect, start: usize, end: usize, checked: bool },
}

impl HitTarget {
    fn rect(&self) -> Rect {
        match self {
            HitTarget::CopyCode { rect, .. }
            | HitTarget::ToggleThink { rect, .. }
            | HitTarget::ToggleDiagram { rect, .. }
            | HitTarget::CopyDiagram { rect, .. }
            | HitTarget::OpenUrl { rect, .. }
            | HitTarget::ToggleTask { rect, .. } => *rect,
        }
    }
}

enum Placed {
    Item(Item),
    /// Non-content UI chrome text (language tag, expand/collapse hint): drawn normally,
    /// omitted when `vp.text_only` is true so copying selects only document content.
    UiText { rect: Rect, text: String, style: TextStyle },
    /// Clickable copy pill on a [`Block::CodeBox`] header.
    CopyButton { rect: Rect, id: usize, style: TextStyle },
    /// Clickable source/chart toggle pill on a Mermaid [`Block::Diagram`] header.
    DiagramToggleButton { rect: Rect, id: usize, show_source: bool, style: TextStyle },
    /// Clickable copy pill on a [`Block::Diagram`] card (Mermaid or LaTeX).
    DiagramCopyButton { rect: Rect, id: usize, kind: DiagramKind, style: TextStyle },
    /// Invisible raw-source carrier for `Ctrl+F` search inside [`Block::Diagram`].
    DiagramRaw { rect: Rect, raw: String, item_start: usize },
    /// Hoverable header strip of a [`Block::ThinkBox`] card.
    ThinkHeader { rect: Rect, id: usize, expanded: bool },
    Picture { rect: Rect, key: String },
    Placeholder { rect: Rect, label: &'static str },
}

impl Placed {
    fn rect(&self) -> Rect {
        match self {
            Placed::Item(
                Item::Fill { rect, .. } | Item::Text { rect, .. } | Item::Bitmap { rect, .. } | Item::Shape { rect, .. },
            ) => *rect,
            Placed::UiText { rect, .. }
            | Placed::CopyButton { rect, .. }
            | Placed::DiagramToggleButton { rect, .. }
            | Placed::DiagramCopyButton { rect, .. }
            | Placed::DiagramRaw { rect, .. }
            | Placed::ThinkHeader { rect, .. }
            | Placed::Picture { rect, .. }
            | Placed::Placeholder { rect, .. } => *rect,
        }
    }
}

struct Flow<'a> {
    factor: f32,
    line_spacing_pct: u16,
    editable: bool,
    pal: &'a Palette,
    m: &'a dyn Measure,
    out: Vec<Placed>,
    outline: Vec<OutlineItem>,
    hits: Vec<HitTarget>,
    edits: Vec<PlacedEdit>,
    next_code_id: usize,
    next_think_id: usize,
    next_diagram_id: usize,
}

impl Flow<'_> {
    /// Twips (1/1440 inch) to device pixels.
    fn tw(&self, twips: i32) -> i32 {
        (twips as f32 / 15.0 * self.factor).round() as i32
    }

    fn px(&self, v: i32) -> i32 {
        (v as f32 * self.factor).round() as i32
    }

    /// Lays out `blocks` in a column at `x`, `width` wide, from `y`. Returns the y below them.
    fn blocks(&mut self, blocks: &[Block], x: i32, mut y: i32, width: i32) -> i32 {
        let mut prev_after = 0;
        for b in blocks {
            (y, prev_after) = self.block(b, x, y, width, prev_after);
        }
        y
    }

    /// Lays out one block below `y`, where the block above left `prev_after` of space after it.
    /// Returns the y below it and its own space after.
    fn block(&mut self, b: &Block, x: i32, mut y: i32, width: i32, prev_after: i32) -> (i32, i32) {
        match b {
            Block::Para(p) => {
                // Like Word, the larger of the space after and the space before applies.
                let before = self.tw(p.before);
                y += before.max(prev_after) - prev_after;
                y = self.para(p, x, y, width);
                let after = self.tw(p.after);
                (y + after, after)
            }
            Block::Table(t) => (self.table(t, x, y, width) + self.px(6), 0),
            Block::Rule => {
                let gap = self.px(6);
                self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, y + gap, width, self.px(1).max(1)), color: self.pal.rule }));
                (y + 2 * gap + 1, 0)
            }
            Block::CodeBox { lang, raw, lines, bg, border, header_bg, muted, source_span } => {
                (self.code_box(lang, raw, lines, *bg, *border, *header_bg, *muted, source_span.as_ref(), x, y, width), 0)
            }
            Block::ThinkBox { summary, body, expanded, source_span } => {
                (self.think_box(summary, body, *expanded, source_span.as_ref(), x, y, width), 0)
            }
            Block::Diagram(d) => (self.diagram_box(d, x, y, width), 0),
        }
    }

    fn para(&mut self, p: &Para, x: i32, y: i32, width: i32) -> i32 {
        if let Some((level, title)) = &p.heading {
            self.outline.push(OutlineItem { level: *level, title: title.clone(), target_y: y, page: None });
        }

        let quoted = p.quote_bar.is_some() || p.bg.is_some();
        let bar_w = if p.quote_bar.is_some() { self.px(3).max(2) } else { 0 };
        let pad_x = if quoted { self.px(12).max(4) } else { 0 };
        let pad_y = if quoted { self.px(6).max(2) } else { 0 };
        let inner_left = x + bar_w + pad_x;
        let inner_w = (width - bar_w - 2 * pad_x).max(1);
        let indent = self.tw(p.indent).min(inner_w - 1).max(0);
        let col_x = inner_left + indent;
        let col_w = (inner_w - indent).max(1);
        let text_y = y + pad_y;
        let mark = self.out.len();

        // Inline objects never overflow the column: scale them down keeping aspect.
        let fit = |w: i32, h: i32| {
            let (w, h) = (self.px(w).max(1), self.px(h).max(1));
            if w > col_w {
                (col_w, ((h as i64 * col_w as i64) / w as i64).max(1) as i32)
            } else {
                (w, h)
            }
        };
        let atoms: Vec<Atom> = p
            .inlines
            .iter()
            .enumerate()
            .map(|(i, inl)| match inl {
                Inline::Text(t, s) => Atom::Text(t.clone(), s.text_style_in(self.factor, self.pal.text)),
                Inline::Break => Atom::Break,
                Inline::Picture { w, h, .. } | Inline::Placeholder { w, h, .. } => {
                    let (w, h) = fit(*w, *h);
                    Atom::Box { w, h, id: i }
                }
            })
            .collect();
        let empty = p.mark.text_style_in(self.factor, self.pal.text);
        let lines = rich::layout(&atoms, col_w, &empty, self.m);
        let spacing = if p.heading.is_some() { self.line_spacing_pct.min(135) } else { self.line_spacing_pct };

        if let (Some((label, style)), Some(first)) = (&p.label, lines.first()) {
            let style = style.text_style_in(self.factor, self.pal.text);
            let lh = self.m.line_height(&style);
            let lead = (rich::line_advance(first, spacing) - first.height) / 2;
            let lx = (col_x - self.tw(p.hanging)).max(inner_left);
            if label == "\u{2611}" || label == "\u{2610}" {
                let checked = label == "\u{2611}";
                let ui = ui_for(self.pal);
                let side = (lh * 72 / 100).max(self.px(13)).min(lh).max(8);
                let box_y = text_y + lead + ((first.height - side) / 2).max(0);
                let box_rect = Rect::new(lx, box_y, side, side);
                let stroke = (1.35 * self.factor).max(1.2);
                let inset = stroke * 0.5;
                let s = side as f32;
                let radius = (s * 0.22).max(2.0);
                if checked {
                    self.out.push(Placed::Item(Item::Shape {
                        rect: box_rect,
                        shape: Arc::new(Vector {
                            segs: rounded_rect_segs(inset, inset, (s - stroke).max(1.0), (s - stroke).max(1.0), radius),
                            fill: Some(Brush::Solid(ui.accent)),
                            pen: Some(Pen { color: ui.accent, width: stroke, dash: Dash::Solid }),
                        }),
                    }));
                    let check_pen = Pen { color: ui.accent_fg, width: (1.7 * self.factor).max(1.4), dash: Dash::Solid };
                    self.out.push(Placed::Item(Item::Shape {
                        rect: box_rect,
                        shape: Arc::new(Vector {
                            segs: vec![
                                Seg::Move(s * 0.23, s * 0.52),
                                Seg::Line(s * 0.42, s * 0.72),
                                Seg::Line(s * 0.78, s * 0.30),
                            ],
                            fill: None,
                            pen: Some(check_pen),
                        }),
                    }));
                } else {
                    self.out.push(Placed::Item(Item::Shape {
                        rect: box_rect,
                        shape: Arc::new(Vector {
                            segs: rounded_rect_segs(inset, inset, (s - stroke).max(1.0), (s - stroke).max(1.0), radius),
                            fill: Some(Brush::Solid(self.pal.paper)),
                            pen: Some(Pen { color: ui.text_muted, width: stroke, dash: Dash::Solid }),
                        }),
                    }));
                }
                // Hidden text preserves copy/selection without drawing unbalanced system glyphs.
                let hidden_style = TextStyle { hidden: true, ..style };
                self.out.push(Placed::Item(Item::Text { rect: box_rect, text: label.clone(), style: hidden_style }));
                if self.editable {
                    if let Some((start, end, task_checked)) = p.task_span {
                        let pad = self.px(3).max(2);
                        let hit_rect = Rect::new(
                            box_rect.x - pad,
                            box_rect.y - pad,
                            box_rect.w + 2 * pad,
                            box_rect.h + 2 * pad,
                        );
                        self.hits.push(HitTarget::ToggleTask {
                            rect: hit_rect,
                            start,
                            end,
                            checked: task_checked,
                        });
                    }
                }
            } else {
                let lw = self.m.text_width(label, &style);
                let rect = Rect::new(lx, text_y + lead + (first.height - lh).max(0), lw, lh);
                self.out.push(Placed::Item(Item::Text { rect, text: label.clone(), style }));
            }
        }

        let mut items = Vec::new();
        let mut boxes = Vec::new();
        let mut link_hits = Vec::new();
        let factor = self.factor;
        let links_ref = &p.links;
        let text_end = rich::emit_with(
            &lines,
            col_x,
            text_y,
            col_w,
            p.align,
            spacing,
            &mut items,
            |rect, atom_idx, out| {
                if let Some(Inline::Text(_, s)) = p.inlines.get(atom_idx) {
                    if let Some(bg) = s.bg {
                        let px = (2.0 * factor).round().max(1.0) as i32;
                        let py = (1.0 * factor).round().max(1.0) as i32;
                        let bx = (rect.x - px).max(0);
                        let by = (rect.y - py).max(0);
                        out.push(Item::Fill {
                            rect: Rect::new(bx, by, rect.right() + px - bx, rect.bottom() + py - by),
                            color: bg,
                        });
                    }
                }
                if !links_ref.is_empty() {
                    if let Ok(pos) = links_ref.binary_search_by_key(&atom_idx, |(i, _)| *i) {
                        link_hits.push(HitTarget::OpenUrl { rect, url: links_ref[pos].1.clone() });
                    }
                }
            },
            |rect, id| boxes.push((rect, id)),
        );
        self.hits.extend(link_hits);
        let mut edit_items_start = self.out.len();
        self.out.extend(items.into_iter().map(Placed::Item));
        let mut edit_items_end = self.out.len();
        for (rect, id) in boxes {
            self.out.push(match &p.inlines[id] {
                Inline::Picture { key: Some(key), .. } => Placed::Picture { rect, key: key.clone() },
                Inline::Picture { key: None, .. } => Placed::Placeholder { rect, label: "Picture" },
                Inline::Placeholder { label, .. } => Placed::Placeholder { rect, label },
                _ => continue,
            });
        }

        let mut end = text_end + pad_y;
        if quoted {
            let content: Vec<Placed> = self.out.drain(mark..).collect();
            let total_h = (end - y).max(1);
            let mut prefix_count = 0usize;
            if let Some(bg) = p.bg {
                self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, y, width, total_h), color: bg }));
                prefix_count += 1;
            }
            if let Some(bar) = p.quote_bar {
                self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, y, bar_w, total_h), color: bar }));
                prefix_count += 1;
            }
            self.out.extend(content);
            edit_items_start += prefix_count;
            edit_items_end += prefix_count;
        }

        if let Some(span) = &p.source_span {
            let edit_rect = if quoted {
                Rect::new(x, y, width, (end - y).max(1))
            } else {
                Rect::new(col_x, y, col_w, (end - y).max(1))
            };
            self.edits.push(PlacedEdit {
                rect: edit_rect,
                span: span.clone(),
                font_px: empty.size,
                mono: empty.family == Family::Mono,
                bold: empty.bold || p.heading.is_some(),
                items_start: edit_items_start,
                items_end: edit_items_end,
            });
        }

        if let Some(rule_col) = p.rule_below {
            let gap = self.px(6);
            let rh = self.px(1).max(1);
            self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, end + gap, width, rh), color: rule_col }));
            end = end + gap + rh + self.px(4);
        }
        end
    }

    #[allow(clippy::too_many_arguments)]
    fn code_box(
        &mut self,
        lang: &str,
        raw: &str,
        lines: &[Vec<(String, Color)>],
        bg: Color,
        border: Color,
        header_bg: Color,
        muted: Color,
        source_span: Option<&SourceSpan>,
        x: i32,
        y: i32,
        width: i32,
    ) -> i32 {
        let id = self.next_code_id;
        self.next_code_id += 1;
        let ui = ui_for(self.pal);
        let bw = self.px(1).max(1);
        let header_h = self.px(32).max(20);
        let pad_x = self.px(12).max(4);
        let pad_y = self.px(10).max(4);

        let btn_style = TextStyle { size: self.px(11).max(8), family: Family::Sans, color: ui.text_2, align: Align::Center, ..TextStyle::default() };
        let btn_tw = self.m.text_width("已复制", &btn_style).max(self.m.text_width("复制", &btn_style));
        let btn_w = btn_tw + self.px(18);
        let btn_h = self.px(22).max(self.m.line_height(&btn_style) + self.px(4)).min((header_h - 4).max(1));
        let btn_x = (x + width - pad_x - btn_w).max(x + bw + 2);
        let btn_y = y + bw + ((header_h - btn_h) / 2).max(0);
        let btn_rect = Rect::new(btn_x, btn_y, btn_w, btn_h);
        self.hits.push(HitTarget::CopyCode { rect: btn_rect, raw: raw.to_string(), id });

        let lang_text = if lang.is_empty() { "代码" } else { lang };
        let lang_style = TextStyle { size: self.px(11).max(8), family: Family::Sans, bold: true, color: muted, ..TextStyle::default() };
        let lang_lh = self.m.line_height(&lang_style);
        let lang_max_w = (btn_x - (x + pad_x) - self.px(8)).max(1);
        let lang_w = self.m.text_width(lang_text, &lang_style).min(lang_max_w);
        let lang_rect = Rect::new(x + pad_x, y + bw + ((header_h - lang_lh) / 2).max(0), lang_w, lang_lh);

        let body_top = y + bw + header_h + bw;
        let code_x = x + pad_x;
        let code_w = (width - 2 * pad_x).max(1);
        let base_size = ((10.0 * 96.0 / 72.0 * self.factor).round() as i32).max(1);
        let base_style = TextStyle { size: base_size, family: Family::Mono, color: self.pal.text, ..TextStyle::default() };
        let raw_lh = self.m.line_height(&base_style).max(1);
        let char_w = self.m.text_width("M", &base_style).max(1);
        let line_step = ((raw_lh as f32 * 1.3).round() as i32).max(raw_lh);
        let lead = (line_step - raw_lh) / 2;

        let mut code_items = Vec::new();
        let mut cy = body_top + pad_y;
        if lines.is_empty() {
            cy += line_step;
        } else {
            for line in lines {
                if line.is_empty() {
                    cy += line_step;
                    continue;
                }
                let mut cx = code_x;
                let mut wrapped_line = false;
                for (seg_text, seg_color) in line {
                    if seg_text.is_empty() {
                        continue;
                    }
                    let mut rest = seg_text.as_str();
                    while !rest.is_empty() {
                        let style = TextStyle {
                            color: *seg_color,
                            wrapped: if wrapped_line { Wrapped::Join } else { Wrapped::No },
                            ..base_style
                        };
                        let avail = (code_x + code_w - cx).max(1);
                        let est_bytes = ((avail / char_w).max(1) as usize).saturating_mul(4);
                        if rest.len() <= est_bytes {
                            let full_w = self.m.text_width(rest, &style);
                            if full_w <= avail {
                                code_items.push(Placed::Item(Item::Text {
                                    rect: Rect::new(cx, cy + lead, full_w, raw_lh),
                                    text: rest.to_string(),
                                    style,
                                }));
                                cx += full_w;
                                break;
                            }
                        }
                        // Fit as many characters as possible in O(log N) over char boundaries.
                        let mut cut = fit_prefix_bytes(rest, avail, &style, char_w, self.m);
                        if cut == 0 {
                            if cx > code_x {
                                cx = code_x;
                                cy += line_step;
                                wrapped_line = true;
                                continue;
                            }
                            cut = rest.chars().next().map_or(rest.len(), char::len_utf8);
                        }
                        let chunk = &rest[..cut];
                        let w = self.m.text_width(chunk, &style);
                        code_items.push(Placed::Item(Item::Text {
                            rect: Rect::new(cx, cy + lead, w, raw_lh),
                            text: chunk.to_string(),
                            style,
                        }));
                        rest = &rest[cut..];
                        if !rest.is_empty() {
                            cx = code_x;
                            cy += line_step;
                            wrapped_line = true;
                        } else {
                            cx += w;
                        }
                    }
                }
                cy += line_step;
            }
        }

        let total_h = (cy + pad_y + bw - y).max(header_h + 2 * bw);
        let stroke = (1.0 * self.factor).max(1.0);
        let inset = stroke * 0.5;
        let radius = 8.0 * self.factor;
        let card_rect = Rect::new(x, y, width, total_h);
        let cw = (width as f32 - stroke).max(1.0);
        let ch = (total_h as f32 - stroke).max(1.0);
        // Smooth rounded card body fill.
        self.out.push(Placed::Item(Item::Shape {
            rect: card_rect,
            shape: Arc::new(Vector {
                segs: rounded_rect_segs(inset, inset, cw, ch, radius),
                fill: Some(Brush::Solid(bg)),
                pen: None,
            }),
        }));
        // Top-rounded language header strip.
        let header_strip_h = (bw + header_h).min(total_h);
        let hh = (header_strip_h as f32 - inset).max(1.0);
        self.out.push(Placed::Item(Item::Shape {
            rect: Rect::new(x, y, width, header_strip_h),
            shape: Arc::new(Vector {
                segs: top_rounded_rect_segs(inset, inset, cw, hh, radius),
                fill: Some(Brush::Solid(header_bg)),
                pen: None,
            }),
        }));
        // Subtle hairline divider between header and code body.
        let div_y = y + bw + header_h;
        if div_y < y + total_h - bw {
            let div_cy = stroke * 0.5;
            self.out.push(Placed::Item(Item::Shape {
                rect: Rect::new(x, div_y, width, bw),
                shape: Arc::new(Vector {
                    segs: vec![Seg::Move(inset, div_cy), Seg::Line(inset + cw, div_cy)],
                    fill: None,
                    pen: Some(Pen { color: ui.border, width: stroke, dash: Dash::Solid }),
                }),
            }));
        }
        // Crisp anti-aliased outer rounded border wrapping both header and body.
        self.out.push(Placed::Item(Item::Shape {
            rect: card_rect,
            shape: Arc::new(Vector {
                segs: rounded_rect_segs(inset, inset, cw, ch, radius),
                fill: None,
                pen: Some(Pen { color: border, width: stroke, dash: Dash::Solid }),
            }),
        }));
        // Header language label and copy capsule pill.
        self.out.push(Placed::UiText { rect: lang_rect, text: lang_text.to_string(), style: lang_style });
        self.out.push(Placed::CopyButton { rect: btn_rect, id, style: btn_style });
        let code_items_start = self.out.len();
        self.out.extend(code_items);
        let code_items_end = self.out.len();
        if let Some(span) = source_span {
            let edit_rect = Rect::new(x, body_top, width, (y + total_h - body_top).max(1));
            self.edits.push(PlacedEdit {
                rect: edit_rect,
                span: span.clone(),
                font_px: base_size,
                mono: true,
                bold: false,
                items_start: code_items_start,
                items_end: code_items_end,
            });
        }
        y + total_h + self.px(12)
    }

    fn think_box(
        &mut self,
        summary: &str,
        body: &[Block],
        expanded: bool,
        source_span: Option<&SourceSpan>,
        x: i32,
        y: i32,
        width: i32,
    ) -> i32 {
        let id = self.next_think_id;
        self.next_think_id += 1;
        let ui = ui_for(self.pal);
        let bw = self.px(1).max(1);
        let bar_w = self.px(3).max(2);
        let bar_inset_x = self.px(8).max(4);
        let bar_inset_y = self.px(7).max(3);
        let header_h = self.px(34).max(22);
        let pad_x = self.px(12).max(4);
        let content_x = x + bar_inset_x + bar_w + self.px(10).max(4);
        let header_rect = Rect::new(x, y, width, header_h);
        self.hits.push(HitTarget::ToggleThink { rect: header_rect, id });

        let arrow = if expanded { "\u{25BE}" } else { "\u{25B8}" };
        let title = format!("{arrow} {summary}");
        let hint = if expanded { "收起" } else { "展开" };
        let title_col = if expanded { ui.text_2 } else { ui.text_muted };
        let title_style = TextStyle { size: self.px(12).max(9), family: Family::Sans, bold: true, color: title_col, ..TextStyle::default() };
        let hint_style = TextStyle { size: self.px(11).max(8), family: Family::Sans, color: ui.text_muted, align: Align::Right, ..TextStyle::default() };
        let hint_lh = self.m.line_height(&hint_style);
        let hint_w = self.m.text_width(hint, &hint_style) + self.px(4);
        let hint_rect = Rect::new((x + width - pad_x - hint_w).max(content_x), y + ((header_h - hint_lh) / 2).max(0), hint_w, hint_lh);

        let title_lh = self.m.line_height(&title_style);
        let title_w = (hint_rect.x - content_x - self.px(8)).max(1);
        let title_rect = Rect::new(content_x, y + ((header_h - title_lh) / 2).max(0), title_w, title_lh);

        let mark = self.out.len();
        let body_edit_mark = self.edits.len();
        let total_h = if expanded {
            let body_pad_y = self.px(8).max(4);
            let inner_w = (x + width - pad_x - content_x).max(1);
            let body_start = y + header_h + bw + body_pad_y;
            let body_end = self.blocks(body, content_x, body_start, inner_w);
            (body_end + body_pad_y + bw - y).max(header_h + bw)
        } else {
            header_h
        };
        let body_items: Vec<Placed> = self.out.drain(mark..).collect();

        // Rounded card container with subtle themed surface fill and crisp border.
        let stroke = (1.0 * self.factor).max(1.0);
        let inset = stroke * 0.5;
        let radius = 8.0 * self.factor;
        let card_rect = Rect::new(x, y, width, total_h);
        let cw = (width as f32 - stroke).max(1.0);
        let ch = (total_h as f32 - stroke).max(1.0);
        self.out.push(Placed::Item(Item::Shape {
            rect: card_rect,
            shape: Arc::new(Vector {
                segs: rounded_rect_segs(inset, inset, cw, ch, radius),
                fill: Some(Brush::Solid(ui.quote_bg)),
                pen: Some(Pen { color: ui.border_strong, width: stroke, dash: Dash::Solid }),
            }),
        }));
        self.out.push(Placed::ThinkHeader { rect: header_rect, id, expanded });
        // Left rounded accent pill bar.
        let bar_col = if expanded { ui.accent } else { ui.text_muted };
        let bar_h = (total_h - 2 * bar_inset_y).max(bar_w);
        let bar_y = y + ((total_h - bar_h) / 2).max(0);
        let bar_rect = Rect::new(x + bar_inset_x, bar_y, bar_w, bar_h);
        self.out.push(Placed::Item(Item::Shape {
            rect: bar_rect,
            shape: Arc::new(Vector {
                segs: rounded_rect_segs(0.0, 0.0, bar_w as f32, bar_h as f32, bar_w as f32 * 0.5),
                fill: Some(Brush::Solid(bar_col)),
                pen: None,
            }),
        }));
        if expanded {
            let div_w = (x + width - pad_x - content_x).max(1);
            let div_cy = stroke * 0.5;
            self.out.push(Placed::Item(Item::Shape {
                rect: Rect::new(content_x, y + header_h, div_w, bw),
                shape: Arc::new(Vector {
                    segs: vec![Seg::Move(0.0, div_cy), Seg::Line(div_w as f32, div_cy)],
                    fill: None,
                    pen: Some(Pen { color: ui.border, width: stroke, dash: Dash::Solid }),
                }),
            }));
        }
        self.out.push(Placed::Item(Item::Text { rect: title_rect, text: title, style: title_style }));
        self.out.push(Placed::UiText { rect: hint_rect, text: hint.to_string(), style: hint_style });
        let body_base = self.out.len();
        if expanded {
            let delta = body_base - mark;
            for e in &mut self.edits[body_edit_mark..] {
                e.items_start += delta;
                e.items_end += delta;
            }
            self.out.extend(body_items);
        }
        let body_end = self.out.len();
        if let Some(span) = source_span {
            let body_font_px = ((11.0 * 96.0 / 72.0 * self.factor).round() as i32).max(1);
            self.edits.push(PlacedEdit {
                rect: card_rect,
                span: span.clone(),
                font_px: body_font_px,
                mono: false,
                bold: false,
                items_start: body_base,
                items_end: body_end,
            });
        }
        y + total_h + self.px(10)
    }

    fn emit_wrapped_mono_raw(&self, raw: &str, x: i32, start_y: i32, max_w: i32, out: &mut Vec<Placed>) -> i32 {
        let base_size = ((10.0 * 96.0 / 72.0 * self.factor).round() as i32).max(1);
        let base_style = TextStyle { size: base_size, family: Family::Mono, color: self.pal.text, ..TextStyle::default() };
        let raw_lh = self.m.line_height(&base_style).max(1);
        let char_w = self.m.text_width("M", &base_style).max(1);
        let line_step = ((raw_lh as f32 * 1.3).round() as i32).max(raw_lh);
        let lead = (line_step - raw_lh) / 2;
        let mut cy = start_y;
        let mut any = false;
        for raw_line in raw.split('\n') {
            any = true;
            let line_owned = raw_line.trim_end_matches('\r').replace('\t', "    ");
            if line_owned.is_empty() {
                cy += line_step;
                continue;
            }
            let mut rest = line_owned.as_str();
            let mut wrapped_line = false;
            while !rest.is_empty() {
                let style = TextStyle {
                    wrapped: if wrapped_line { Wrapped::Join } else { Wrapped::No },
                    ..base_style
                };
                let full_w = self.m.text_width(rest, &style);
                if full_w <= max_w {
                    out.push(Placed::Item(Item::Text {
                        rect: Rect::new(x, cy + lead, full_w, raw_lh),
                        text: rest.to_string(),
                        style,
                    }));
                    break;
                }
                let mut cut = fit_prefix_bytes(rest, max_w, &style, char_w, self.m);
                if cut == 0 {
                    cut = rest.chars().next().map_or(rest.len(), char::len_utf8);
                }
                let chunk = &rest[..cut];
                let w = self.m.text_width(chunk, &style);
                out.push(Placed::Item(Item::Text {
                    rect: Rect::new(x, cy + lead, w, raw_lh),
                    text: chunk.to_string(),
                    style,
                }));
                rest = &rest[cut..];
                if !rest.is_empty() {
                    cy += line_step;
                    wrapped_line = true;
                }
            }
            cy += line_step;
        }
        if !any {
            cy += line_step;
        }
        cy
    }

    fn diagram_box(&mut self, block: &DiagramBlock, x: i32, y: i32, width: i32) -> i32 {
        let id = self.next_diagram_id;
        self.next_diagram_id += 1;
        let diag_item_start = self.out.len();
        let ui = ui_for(self.pal);
        let bw = self.px(1).max(1);
        let stroke = (1.0 * self.factor).max(1.0);
        let inset = stroke * 0.5;
        let radius = 8.0 * self.factor;

        match block.kind {
            DiagramKind::Mermaid => {
                let header_h = self.px(32).max(20);
                let pad_x = self.px(12).max(4);
                let pad_y = self.px(12).max(4);
                let btn_style = TextStyle {
                    size: self.px(11).max(8),
                    family: Family::Sans,
                    color: ui.text_2,
                    align: Align::Center,
                    ..TextStyle::default()
                };
                let btn_h = self.px(22).max(self.m.line_height(&btn_style) + self.px(4)).min((header_h - 4).max(1));
                let btn_y = y + bw + ((header_h - btn_h) / 2).max(0);

                let btn_gap = self.px(6).max(2);
                let copy_tw = self.m.text_width("已复制", &btn_style).max(self.m.text_width("复制", &btn_style));
                let raw_copy_w = copy_tw + self.px(16);
                let tog_tw = self.m.text_width("源码", &btn_style).max(self.m.text_width("图表", &btn_style));
                let raw_tog_w = tog_tw + self.px(16);

                let inner_left = x + bw + 2;
                let inner_right = x + width - bw - 2;
                let inner_avail = (inner_right - inner_left).max(2);
                let (tog_w, copy_w) = if raw_tog_w + btn_gap + raw_copy_w > inner_avail {
                    let avail_btns = (inner_avail - btn_gap).max(2);
                    let tw = (avail_btns * raw_tog_w / (raw_tog_w + raw_copy_w).max(1)).max(1);
                    let cw = (avail_btns - tw).max(1);
                    (tw, cw)
                } else {
                    (raw_tog_w, raw_copy_w)
                };

                let copy_x = (x + width - pad_x - copy_w)
                    .min((inner_right - copy_w).max(inner_left))
                    .max(inner_left + tog_w + btn_gap);
                let tog_x = (copy_x - btn_gap - tog_w).max(inner_left);
                let copy_x = copy_x.max(tog_x + tog_w + btn_gap);
                let copy_rect = Rect::new(copy_x, btn_y, copy_w, btn_h);
                let tog_rect = Rect::new(tog_x, btn_y, tog_w, btn_h);

                self.hits.push(HitTarget::ToggleDiagram { rect: tog_rect, id });
                self.hits.push(HitTarget::CopyDiagram {
                    rect: copy_rect,
                    raw: block.raw.clone(),
                    kind: DiagramKind::Mermaid,
                    id,
                });

                let title_text = if block.title.is_empty() { "Mermaid 图表" } else { block.title.as_str() };
                let title_style = TextStyle {
                    size: self.px(11).max(8),
                    family: Family::Sans,
                    bold: true,
                    color: ui.text_muted,
                    ..TextStyle::default()
                };
                let title_lh = self.m.line_height(&title_style);
                let title_avail = tog_x - (x + pad_x) - self.px(8);
                let show_title = width >= tog_w + copy_w + 3 * pad_x && title_avail >= self.px(44);
                let title_w = self.m.text_width(title_text, &title_style).min(title_avail.max(1));
                let title_rect = Rect::new(x + pad_x, y + bw + ((header_h - title_lh) / 2).max(0), title_w, title_lh);

                let body_top = y + bw + header_h + bw;
                let inner_x = x + pad_x;
                let inner_y = body_top + pad_y;
                let inner_w = (width - 2 * pad_x).max(40);
                let mut body_items = Vec::new();
                let body_end_y = if block.show_source {
                    self.emit_wrapped_mono_raw(&block.raw, inner_x, inner_y, inner_w, &mut body_items)
                } else if let Some((dh, items)) = super::mermaid_render::render(
                    &block.raw,
                    inner_w,
                    self.factor,
                    &ui,
                    self.pal,
                    self.m,
                )
                .filter(|(h, it)| *h > 0 && !it.is_empty())
                {
                    for item in items {
                        body_items.push(Placed::Item(offset_item(item, inner_x, inner_y)));
                    }
                    inner_y + dh
                } else {
                    let note_style = TextStyle {
                        size: self.px(11).max(8),
                        family: Family::Sans,
                        italic: true,
                        color: ui.text_muted,
                        ..TextStyle::default()
                    };
                    let note_lh = self.m.line_height(&note_style);
                    body_items.push(Placed::UiText {
                        rect: Rect::new(inner_x, inner_y, inner_w, note_lh),
                        text: "暂不支持该 Mermaid 类型，已显示源码".to_string(),
                        style: note_style,
                    });
                    self.emit_wrapped_mono_raw(&block.raw, inner_x, inner_y + note_lh + self.px(6), inner_w, &mut body_items)
                };

                let total_h = (body_end_y + pad_y + bw - y).max(header_h + 2 * bw);
                let card_rect = Rect::new(x, y, width, total_h);
                let cw = (width as f32 - stroke).max(1.0);
                let ch = (total_h as f32 - stroke).max(1.0);
                self.out.push(Placed::Item(Item::Shape {
                    rect: card_rect,
                    shape: Arc::new(Vector {
                        segs: rounded_rect_segs(inset, inset, cw, ch, radius),
                        fill: Some(Brush::Solid(ui.code_bg)),
                        pen: None,
                    }),
                }));
                let header_strip_h = (bw + header_h).min(total_h);
                let hh = (header_strip_h as f32 - inset).max(1.0);
                self.out.push(Placed::Item(Item::Shape {
                    rect: Rect::new(x, y, width, header_strip_h),
                    shape: Arc::new(Vector {
                        segs: top_rounded_rect_segs(inset, inset, cw, hh, radius),
                        fill: Some(Brush::Solid(ui.surface)),
                        pen: None,
                    }),
                }));
                let div_y = y + bw + header_h;
                if div_y < y + total_h - bw {
                    let div_cy = stroke * 0.5;
                    self.out.push(Placed::Item(Item::Shape {
                        rect: Rect::new(x, div_y, width, bw),
                        shape: Arc::new(Vector {
                            segs: vec![Seg::Move(inset, div_cy), Seg::Line(inset + cw, div_cy)],
                            fill: None,
                            pen: Some(Pen { color: ui.border, width: stroke, dash: Dash::Solid }),
                        }),
                    }));
                }
                self.out.push(Placed::Item(Item::Shape {
                    rect: card_rect,
                    shape: Arc::new(Vector {
                        segs: rounded_rect_segs(inset, inset, cw, ch, radius),
                        fill: None,
                        pen: Some(Pen { color: ui.border_strong, width: stroke, dash: Dash::Solid }),
                    }),
                }));
                if show_title {
                    self.out.push(Placed::UiText { rect: title_rect, text: title_text.to_string(), style: title_style });
                }
                self.out.push(Placed::DiagramToggleButton {
                    rect: tog_rect,
                    id,
                    show_source: block.show_source,
                    style: btn_style,
                });
                self.out.push(Placed::DiagramCopyButton {
                    rect: copy_rect,
                    id,
                    kind: DiagramKind::Mermaid,
                    style: btn_style,
                });
                let body_items_start = self.out.len();
                self.out.extend(body_items);
                let body_items_end = self.out.len();
                if let Some(span) = &block.source_span {
                    let mono_px = ((10.0 * 96.0 / 72.0 * self.factor).round() as i32).max(1);
                    let edit_rect = Rect::new(x, body_top, width, (y + total_h - body_top).max(1));
                    self.edits.push(PlacedEdit {
                        rect: edit_rect,
                        span: span.clone(),
                        font_px: mono_px,
                        mono: true,
                        bold: false,
                        items_start: body_items_start,
                        items_end: body_items_end,
                    });
                }
                self.out.push(Placed::DiagramRaw {
                    rect: card_rect,
                    raw: block.raw.clone(),
                    item_start: diag_item_start,
                });
                y + total_h + self.px(12)
            }
            DiagramKind::Math => {
                let pad_x = self.px(18).max(8);
                let pad_y = self.px(16).max(8);
                let pill_style = TextStyle {
                    size: self.px(10).max(8),
                    family: Family::Sans,
                    color: ui.text_muted,
                    align: Align::Center,
                    ..TextStyle::default()
                };
                let pill_tw = self.m.text_width("LaTeX", &pill_style).max(self.m.text_width("已复制", &pill_style));
                let pill_w = pill_tw + self.px(12);
                let pill_h = self.px(18).max(self.m.line_height(&pill_style) + self.px(2));
                let pill_x = (x + width - self.px(8) - pill_w).max(x + 2);
                let pill_y = y + self.px(6);
                let pill_rect = Rect::new(pill_x, pill_y, pill_w, pill_h);
                self.hits.push(HitTarget::CopyDiagram {
                    rect: pill_rect,
                    raw: block.raw.clone(),
                    kind: DiagramKind::Math,
                    id,
                });

                let inner_x = x + pad_x;
                let inner_w = (width - 2 * pad_x).max(40);
                let (math_h, math_items) =
                    super::math_render::render_display(&block.raw, inner_w, self.factor, &ui, self.pal, self.m);

                let max_item_right = math_items
                    .iter()
                    .map(|it| match it {
                        Item::Fill { rect, .. }
                        | Item::Text { rect, .. }
                        | Item::Bitmap { rect, .. }
                        | Item::Shape { rect, .. } => inner_x + rect.right(),
                    })
                    .max()
                    .unwrap_or(inner_x);
                let inner_y = if max_item_right >= pill_rect.x - self.px(6) {
                    pill_rect.bottom() + self.px(6)
                } else {
                    y + pad_y
                };

                let mut body_items = Vec::new();
                let body_end_y = if math_h > 0 && !math_items.is_empty() {
                    for item in math_items {
                        body_items.push(Placed::Item(offset_item(item, inner_x, inner_y)));
                    }
                    inner_y + math_h
                } else {
                    self.emit_wrapped_mono_raw(&block.raw, inner_x, inner_y, inner_w, &mut body_items)
                };

                let total_h = (body_end_y + pad_y - y).max(pill_h + self.px(14));
                let card_rect = Rect::new(x, y, width, total_h);
                let cw = (width as f32 - stroke).max(1.0);
                let ch = (total_h as f32 - stroke).max(1.0);
                self.out.push(Placed::Item(Item::Shape {
                    rect: card_rect,
                    shape: Arc::new(Vector {
                        segs: rounded_rect_segs(inset, inset, cw, ch, radius),
                        fill: Some(Brush::Solid(ui.quote_bg)),
                        pen: Some(Pen { color: ui.border, width: stroke, dash: Dash::Solid }),
                    }),
                }));
                let body_items_start = self.out.len();
                self.out.extend(body_items);
                let body_items_end = self.out.len();
                if let Some(span) = &block.source_span {
                    let mono_px = ((10.0 * 96.0 / 72.0 * self.factor).round() as i32).max(1);
                    self.edits.push(PlacedEdit {
                        rect: card_rect,
                        span: span.clone(),
                        font_px: mono_px,
                        mono: true,
                        bold: false,
                        items_start: body_items_start,
                        items_end: body_items_end,
                    });
                }
                self.out.push(Placed::DiagramCopyButton {
                    rect: pill_rect,
                    id,
                    kind: DiagramKind::Math,
                    style: pill_style,
                });
                self.out.push(Placed::DiagramRaw {
                    rect: card_rect,
                    raw: block.raw.clone(),
                    item_start: diag_item_start,
                });
                y + total_h + self.px(12)
            }
        }
    }

    fn table(&mut self, t: &Table, x: i32, y: i32, width: i32) -> i32 {
        let ncols = t.rows.iter().map(|r| r.iter().map(|c| c.span).sum::<usize>()).max().unwrap_or(0);
        if ncols == 0 {
            return y;
        }
        // Column widths: the grid's, scaled down to fit; equal shares if it has none.
        let mut cols: Vec<i32> = (0..ncols).map(|i| t.grid.get(i).copied().unwrap_or(0).max(0)).collect();
        let total: i32 = cols.iter().sum();
        if total == 0 || cols.contains(&0) {
            let base = width / ncols as i32;
            let rem = width - base * ncols as i32;
            cols = (0..ncols).map(|i| base + i32::from((i as i32) < rem)).collect();
        } else {
            let px_total = self.tw(total).max(1);
            let target = px_total.min(width);
            let mut acc = 0;
            let mut prev = 0;
            for w in cols.iter_mut() {
                acc += *w as i64;
                let edge = (acc * target as i64 / total as i64) as i32;
                *w = edge - prev;
                prev = edge;
            }
        }
        let table_w: i32 = cols.iter().sum();

        if t.three_line {
            let pad_x = self.px(10).max(2);
            let pad_y = self.px(8).max(2);
            let bold_rule = self.px(2).max(2);
            let thin_rule = self.px(1).max(1);
            let strong_rule = if self.pal.dark { self.pal.freeze } else { self.pal.soft };
            let mut row_y = y;
            // Academic top bold rule.
            self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, row_y, table_w, bold_rule), color: strong_rule }));
            row_y += bold_rule;
            let nrows = t.rows.len();
            for (row_idx, row) in t.rows.iter().enumerate() {
                let mut cells = Vec::new();
                let mut cx = x;
                let mut col = 0;
                let mut row_h = 2 * pad_y + self.px(14);
                let mark = self.out.len();
                let row_edit_mark = self.edits.len();
                for cell in row {
                    let w: i32 = cols[col.min(ncols)..(col + cell.span).min(ncols)].iter().sum();
                    let cell_edit_start = self.edits.len();
                    let bottom = self.blocks(&cell.blocks, cx + pad_x, row_y + pad_y, (w - 2 * pad_x).max(1));
                    let cell_edit_end = self.edits.len();
                    row_h = row_h.max(bottom - row_y + pad_y);
                    cells.push((cx, w, cell.shade, cell_edit_start, cell_edit_end));
                    cx += w;
                    col += cell.span;
                }
                let content: Vec<Placed> = self.out.drain(mark..).collect();
                let mut shade_count = 0usize;
                for (cx, w, shade, edit_s, edit_e) in &cells {
                    if let Some(color) = shade {
                        self.out.push(Placed::Item(Item::Fill { rect: Rect::new(*cx, row_y, *w, row_h), color: *color }));
                        shade_count += 1;
                    }
                    for e in &mut self.edits[*edit_s..*edit_e] {
                        if matches!(e.span.kind, EditBlockKind::TableCell) {
                            e.rect = Rect::new(*cx, row_y, *w, row_h);
                        }
                    }
                }
                if shade_count > 0 {
                    for e in &mut self.edits[row_edit_mark..] {
                        e.items_start += shade_count;
                        e.items_end += shade_count;
                    }
                }
                self.out.extend(content);
                row_y += row_h;
                if row_idx == 0 && nrows > 1 {
                    self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, row_y, table_w, thin_rule), color: self.pal.border }));
                    row_y += thin_rule;
                } else if row_idx + 1 < nrows {
                    self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, row_y, table_w, thin_rule), color: self.pal.rule }));
                    row_y += thin_rule;
                }
            }
            // Academic bottom bold rule.
            self.out.push(Placed::Item(Item::Fill { rect: Rect::new(x, row_y, table_w, bold_rule), color: strong_rule }));
            return row_y + bold_rule + self.px(4);
        }

        let pad = if t.borders { self.px(CELL_PAD).max(1) } else { self.px(2) };
        let mut row_y = y;
        for row in &t.rows {
            let mut cells = Vec::new();
            let mut cx = x;
            let mut col = 0;
            let mut row_h = if t.borders { 2 * pad + self.px(12) } else { 0 };
            let mark = self.out.len();
            let row_edit_mark = self.edits.len();
            for cell in row {
                let w: i32 = cols[col.min(ncols)..(col + cell.span).min(ncols)].iter().sum();
                let cell_edit_start = self.edits.len();
                let bottom = self.blocks(&cell.blocks, cx + pad, row_y + pad, (w - 2 * pad).max(1));
                let cell_edit_end = self.edits.len();
                row_h = row_h.max(bottom - row_y + pad);
                cells.push((cx, w, cell.shade, cell_edit_start, cell_edit_end));
                cx += w;
                col += cell.span;
            }
            let content: Vec<Placed> = self.out.drain(mark..).collect();
            let mut shade_count = 0usize;
            for (cx, w, shade, edit_s, edit_e) in &cells {
                if let Some(color) = shade {
                    self.out.push(Placed::Item(Item::Fill { rect: Rect::new(*cx, row_y, *w, row_h), color: *color }));
                    shade_count += 1;
                }
                for e in &mut self.edits[*edit_s..*edit_e] {
                    if matches!(e.span.kind, EditBlockKind::TableCell) {
                        e.rect = Rect::new(*cx, row_y, *w, row_h);
                    }
                }
            }
            if shade_count > 0 {
                for e in &mut self.edits[row_edit_mark..] {
                    e.items_start += shade_count;
                    e.items_end += shade_count;
                }
            }
            self.out.extend(content);
            if t.borders {
                for (cx, w, _, _, _) in &cells {
                    let b = |rect| Placed::Item(Item::Fill { rect, color: self.pal.border });
                    self.out.push(b(Rect::new(*cx, row_y, *w + 1, 1)));
                    self.out.push(b(Rect::new(*cx, row_y + row_h, *w + 1, 1)));
                    self.out.push(b(Rect::new(*cx, row_y, 1, row_h + 1)));
                    self.out.push(b(Rect::new(cx + w, row_y, 1, row_h + 1)));
                }
            }
            row_y += row_h;
        }
        row_y + if t.borders { 1 } else { 0 }
    }
}

/// Largest UTF-8 prefix of `s` whose measured width is `<= avail`, found via exponential
/// probing + O(log N) binary search over char boundaries.
fn fit_prefix_bytes(s: &str, avail: i32, style: &TextStyle, char_w: i32, m: &dyn Measure) -> usize {
    if s.is_empty() || avail <= 0 {
        return 0;
    }
    let est = ((avail / char_w.max(1)).max(1) as usize).saturating_mul(2).saturating_add(16);
    let mut ends: Vec<usize> = Vec::with_capacity(est.min(s.len()) + 1);
    let mut lo = 0usize;
    let mut hi = 0usize;
    let mut found_hi = false;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        ends.push(next);
        let n = ends.len();
        if n == est || (n > est && n.is_power_of_two()) {
            if m.text_width(&s[..next], style) > avail {
                hi = n;
                found_hi = true;
                break;
            } else {
                lo = n;
            }
        }
    }
    if ends.is_empty() {
        return 0;
    }
    if !found_hi {
        hi = ends.len();
        if m.text_width(&s[..ends[hi - 1]], style) <= avail {
            return ends[hi - 1];
        }
    }
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if m.text_width(&s[..ends[mid - 1]], style) <= avail {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if lo == 0 { 0 } else { ends[lo - 1] }
}

fn collect_headings(b: &Block, est_y: i32, out: &mut Vec<OutlineItem>) {
    match b {
        Block::Para(p) => {
            if let Some((level, title)) = &p.heading {
                out.push(OutlineItem { level: *level, title: title.clone(), target_y: est_y, page: None });
            }
        }
        Block::ThinkBox { body, expanded: true, .. } => {
            for child in body {
                collect_headings(child, est_y, out);
            }
        }
        _ => {}
    }
}

fn offset_item(item: Item, dx: i32, dy: i32) -> Item {
    let shift = |r: Rect| Rect::new(r.x + dx, r.y + dy, r.w, r.h);
    match item {
        Item::Fill { rect, color } => Item::Fill { rect: shift(rect), color },
        Item::Text { rect, text, style } => Item::Text { rect: shift(rect), text, style },
        Item::Bitmap { rect, bitmap } => Item::Bitmap { rect: shift(rect), bitmap },
        Item::Shape { rect, shape } => Item::Shape { rect: shift(rect), shape },
    }
}

fn toggle_diagram_by_id(blocks: &mut [Block], target: usize, cur: &mut usize) -> bool {
    for b in blocks {
        match b {
            Block::Diagram(d) => {
                let id = *cur;
                *cur += 1;
                if id == target {
                    d.show_source = !d.show_source;
                    return true;
                }
            }
            Block::ThinkBox { body, expanded: true, .. } => {
                if toggle_diagram_by_id(body, target, cur) {
                    return true;
                }
            }
            Block::Table(t) => {
                for row in &mut t.rows {
                    for cell in row {
                        if toggle_diagram_by_id(&mut cell.blocks, target, cur) {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn toggle_think_by_id(blocks: &mut [Block], target: usize, cur: &mut usize) -> bool {
    for b in blocks {
        match b {
            Block::ThinkBox { body, expanded, .. } => {
                let id = *cur;
                *cur += 1;
                if id == target {
                    *expanded = !*expanded;
                    return true;
                }
                if *expanded && toggle_think_by_id(body, target, cur) {
                    return true;
                }
            }
            Block::Table(t) => {
                for row in &mut t.rows {
                    for cell in row {
                        if toggle_think_by_id(&mut cell.blocks, target, cur) {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn set_think_expanded_all(blocks: &mut [Block], expanded: bool) {
    for b in blocks {
        match b {
            Block::ThinkBox { body, expanded: exp, .. } => {
                *exp = expanded;
                set_think_expanded_all(body, expanded);
            }
            Block::Table(t) => {
                for row in &mut t.rows {
                    for cell in row {
                        set_think_expanded_all(&mut cell.blocks, expanded);
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_think_states(blocks: &[Block], out: &mut Vec<bool>) {
    for b in blocks {
        match b {
            Block::ThinkBox { body, expanded, .. } => {
                out.push(*expanded);
                collect_think_states(body, out);
            }
            Block::Table(t) => {
                for row in &t.rows {
                    for cell in row {
                        collect_think_states(&cell.blocks, out);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn restore_think_states(blocks: &mut [Block], states: &[bool], fallback: bool) {
    let mut idx = 0usize;
    let use_saved = count_think_boxes(blocks) == states.len();
    apply_think_states(blocks, states, use_saved, fallback, &mut idx);
}

fn count_think_boxes(blocks: &[Block]) -> usize {
    let mut n = 0;
    for b in blocks {
        match b {
            Block::ThinkBox { body, .. } => {
                n += 1 + count_think_boxes(body);
            }
            Block::Table(t) => {
                for row in &t.rows {
                    for cell in row {
                        n += count_think_boxes(&cell.blocks);
                    }
                }
            }
            _ => {}
        }
    }
    n
}

fn apply_think_states(blocks: &mut [Block], states: &[bool], use_saved: bool, fallback: bool, idx: &mut usize) {
    for b in blocks {
        match b {
            Block::ThinkBox { body, expanded, .. } => {
                *expanded = if use_saved { states[*idx] } else { fallback };
                *idx += 1;
                apply_think_states(body, states, use_saved, fallback, idx);
            }
            Block::Table(t) => {
                for row in &mut t.rows {
                    for cell in row {
                        apply_think_states(&mut cell.blocks, states, use_saved, fallback, idx);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Finds the UTF-8 byte boundary in `text` whose rendered X position is closest to `local_x`,
/// using O(log N) binary search over `Measure::text_width`.
pub(crate) fn caret_byte_in_text(text: &str, style: &TextStyle, local_x: i32, m: &dyn Measure) -> usize {
    if text.is_empty() || local_x <= 0 {
        return 0;
    }
    let full_w = m.text_width(text, style);
    if local_x >= full_w {
        return text.len();
    }
    let mut bounds: Vec<usize> = Vec::with_capacity(text.chars().count() + 1);
    bounds.push(0);
    for (i, ch) in text.char_indices() {
        bounds.push(i + ch.len_utf8());
    }
    let mut lo = 0usize;
    let mut hi = bounds.len() - 1;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let w = m.text_width(&text[..bounds[mid]], style);
        if w <= local_x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let w_lo = m.text_width(&text[..bounds[lo]], style);
    let w_hi = m.text_width(&text[..bounds[hi]], style);
    if local_x - w_lo <= w_hi - local_x {
        bounds[lo]
    } else {
        bounds[hi]
    }
}

fn compute_caret_utf16(
    items: &[Placed],
    hit: &PlacedEdit,
    cx: i32,
    cy: i32,
    inner: &str,
    m: &dyn Measure,
) -> usize {
    if inner.is_empty() {
        return 0;
    }
    let slice = items.get(hit.items_start..hit.items_end).unwrap_or(&[]);
    let mut texts: Vec<(Rect, &str, TextStyle)> = Vec::new();
    for p in slice {
        if let Placed::Item(Item::Text { rect, text, style }) = p {
            if !style.hidden && !text.is_empty() {
                texts.push((*rect, text.as_str(), *style));
            }
        }
    }
    if texts.is_empty() {
        let inner_chars = inner.chars().count();
        let rel_x = (cx - hit.rect.x).clamp(0, hit.rect.w.max(1));
        let char_idx = (rel_x as usize).saturating_mul(inner_chars) / hit.rect.w.max(1) as usize;
        let byte_idx = inner
            .char_indices()
            .nth(char_idx)
            .map_or(inner.len(), |(i, _)| i);
        return inner[..byte_idx].encode_utf16().count();
    }

    let mut best_i = 0usize;
    let mut best_dist = (i32::MAX, i32::MAX);
    for (i, (r, _, _)) in texts.iter().enumerate() {
        let dy = if cy < r.y {
            r.y - cy
        } else if cy >= r.bottom() {
            cy - r.bottom() + 1
        } else {
            0
        };
        let dx = if cx < r.x {
            r.x - cx
        } else if cx >= r.right() {
            cx - r.right() + 1
        } else {
            0
        };
        let dist = (dy, dx);
        if dist < best_dist {
            best_dist = dist;
            best_i = i;
        }
    }

    let (best_rect, best_text, best_style) = texts[best_i];
    let base_x = match best_style.align {
        Align::Left => best_rect.x,
        Align::Center => best_rect.x + (best_rect.w - m.text_width(best_text, &best_style)) / 2,
        Align::Right => best_rect.right() - m.text_width(best_text, &best_style),
    };
    let col_byte = caret_byte_in_text(best_text, &best_style, cx - base_x, m);

    let mut rendered_before = 0usize;
    let mut rendered_total = 0usize;
    for (i, (_, t, _)) in texts.iter().enumerate() {
        let chars = t.chars().count();
        if i < best_i {
            rendered_before += chars;
        } else if i == best_i {
            rendered_before += t[..col_byte].chars().count();
        }
        rendered_total += chars;
    }

    let inner_chars = inner.chars().count();
    let approx_char = if rendered_total > 0 {
        rendered_before.saturating_mul(inner_chars) / rendered_total
    } else {
        0
    };
    let approx_byte = inner
        .char_indices()
        .nth(approx_char)
        .map_or(inner.len(), |(i, _)| i);

    let mut target_byte: Option<usize> = None;
    if !best_text.is_empty() {
        let mut best_match_dist = usize::MAX;
        let mut search_from = 0usize;
        while let Some(rel) = inner[search_from..].find(best_text) {
            let pos = search_from + rel;
            let candidate = (pos + col_byte).min(inner.len());
            if inner.is_char_boundary(candidate) {
                let d = candidate.abs_diff(approx_byte);
                if d < best_match_dist {
                    best_match_dist = d;
                    target_byte = Some(candidate);
                }
            }
            let step = inner[pos..].chars().next().map_or(1, char::len_utf8);
            search_from = pos + step;
        }
    }

    if target_byte.is_none() {
        let trimmed = best_text.trim();
        if !trimmed.is_empty() && trimmed.len() < best_text.len() {
            let lead_ws = best_text.len() - best_text.trim_start().len();
            let local_col = col_byte.saturating_sub(lead_ws).min(trimmed.len());
            let mut best_match_dist = usize::MAX;
            let mut search_from = 0usize;
            while let Some(rel) = inner[search_from..].find(trimmed) {
                let pos = search_from + rel;
                let candidate = (pos + local_col).min(inner.len());
                if inner.is_char_boundary(candidate) {
                    let d = candidate.abs_diff(approx_byte);
                    if d < best_match_dist {
                        best_match_dist = d;
                        target_byte = Some(candidate);
                    }
                }
                let step = inner[pos..].chars().next().map_or(1, char::len_utf8);
                search_from = pos + step;
            }
        }
    }

    let final_byte = target_byte.unwrap_or(approx_byte).min(inner.len());
    inner[..final_byte].encode_utf16().count()
}

// ---------------------------------------------------------------------------------------------
// The view.

/// Blocks laid out and drawn in `pal`'s colours (its paper under them, and under pictures
/// with see-through parts), with margins around the flow.
pub struct FlowView {
    blocks: Vec<Block>,
    pal: Palette,
    /// Margins at 96 dpi, zoom 1.
    margin_x: i32,
    margin_y: i32,
    /// Optional max reading column width at 96 dpi (centered horizontally in wide viewports).
    max_content_width: Option<i32>,
    /// Line spacing percentage (100 = default metrics, 175 = comfortable Markdown/CJK reading).
    line_spacing_pct: u16,
    /// True when backed by an editable Markdown buffer (enables interactive task checkboxes).
    editable: bool,
    /// Queued one-click task checkbox toggle `(start, end, new_checked)` consumed by `FlowDocument`.
    pending_task_toggle: Option<(usize, usize, bool)>,
    host: Host,
    pictures: Pictures,
    layout: Option<Layout>,
    /// Viewed before: later views spend a time slice on the layout still to do.
    viewed: bool,
    /// CodeBox id whose copy pill was clicked, with click timestamp for 1.5s auto-reset.
    copied_code: Option<(usize, Instant)>,
    /// Diagram id whose copy pill was clicked, with click timestamp for 1.5s auto-reset.
    copied_diagram: Option<(usize, Instant)>,
    /// Index into `Layout::hits` currently hovered by the mouse pointer.
    hover_hit: Option<usize>,
    /// Active `Ctrl+F` search query and hit state.
    search_query: String,
    search_query_lower: String,
    search_active: Option<usize>,
    /// Cached `(item_index, byte_start, byte_end)` in current `Layout::items`.
    search_hits: Vec<(usize, usize, usize)>,
    /// True when `search_hits` was cleared after layout invalidation while a query is still active.
    search_hits_dirty: bool,
}

impl FlowView {
    /// `bg` wakes the window as pictures finish decoding.
    pub fn new(blocks: Vec<Block>, pal: Palette, margin_x: i32, margin_y: i32, bg: Host) -> Self {
        FlowView {
            blocks,
            pal,
            margin_x,
            margin_y,
            max_content_width: None,
            line_spacing_pct: 100,
            editable: false,
            pending_task_toggle: None,
            host: bg,
            pictures: Pictures::new(bg),
            layout: None,
            viewed: false,
            copied_code: None,
            copied_diagram: None,
            hover_hit: None,
            search_query: String::new(),
            search_query_lower: String::new(),
            search_active: None,
            search_hits: Vec::new(),
            search_hits_dirty: false,
        }
    }

    pub(crate) fn set_editable(&mut self, editable: bool) {
        if self.editable != editable {
            self.editable = editable;
            self.layout = None;
            self.viewed = false;
            self.hover_hit = None;
            self.invalidate_search_hits();
        }
    }

    pub(crate) fn take_task_toggle(&mut self) -> Option<(usize, usize, bool)> {
        self.pending_task_toggle.take()
    }

    fn invalidate_search_hits(&mut self) {
        self.search_hits.clear();
        self.search_hits_dirty = !self.search_query_lower.is_empty();
    }

    fn active_copied_code(&self) -> Option<usize> {
        self.copied_code
            .filter(|(_, at)| at.elapsed() < COPY_FEEDBACK_DURATION)
            .map(|(id, _)| id)
    }

    fn active_copied_diagram(&self) -> Option<usize> {
        self.copied_diagram
            .filter(|(_, at)| at.elapsed() < COPY_FEEDBACK_DURATION)
            .map(|(id, _)| id)
    }

    /// Requests a lightweight repaint timer while a copy pill shows `"已复制"`.
    pub fn repaint_after(&self) -> Option<u32> {
        (self.active_copied_code().is_some() || self.active_copied_diagram().is_some()).then_some(300)
    }

    /// Configures centered reading column width and line spacing percentage.
    pub fn with_reading_layout(mut self, max_content_width: Option<i32>, line_spacing_pct: u16) -> Self {
        self.max_content_width = max_content_width;
        self.line_spacing_pct = line_spacing_pct.max(100);
        self
    }

    pub fn set_max_content_width(&mut self, max_content_width: Option<i32>) {
        if self.max_content_width != max_content_width {
            self.max_content_width = max_content_width;
            self.layout = None;
            self.viewed = false;
            self.hover_hit = None;
            self.invalidate_search_hits();
        }
    }

    pub fn set_line_spacing_pct(&mut self, line_spacing_pct: u16) {
        let pct = line_spacing_pct.max(100);
        if self.line_spacing_pct != pct {
            self.line_spacing_pct = pct;
            self.layout = None;
            self.viewed = false;
            self.hover_hit = None;
            self.invalidate_search_hits();
        }
    }

    /// The palette it is drawn in.
    pub fn palette(&self) -> Palette {
        self.pal
    }

    /// Draws in `pal` from now on, with new `blocks` if given (parsed again in its colours).
    /// The layout and decoded pictures go: both hold the old colours.
    pub fn restyle(&mut self, pal: Palette, blocks: Option<Vec<Block>>) {
        self.pal = pal;
        if let Some(b) = blocks {
            self.blocks = b;
        }
        self.layout = None;
        self.viewed = false;
        self.copied_code = None;
        self.copied_diagram = None;
        self.hover_hit = None;
        self.pending_task_toggle = None;
        self.invalidate_search_hits();
        self.pictures.clear();
    }

    pub(crate) fn think_states(&self) -> Vec<bool> {
        let mut out = Vec::new();
        collect_think_states(&self.blocks, &mut out);
        out
    }

    pub(crate) fn set_all_think_expanded(&mut self, expanded: bool) {
        set_think_expanded_all(&mut self.blocks, expanded);
        self.layout = None;
        self.viewed = false;
        self.copied_code = None;
        self.copied_diagram = None;
        self.hover_hit = None;
        self.invalidate_search_hits();
    }

    /// Document outline items (laid-out heading positions, falling back to scanning any
    /// blocks not yet laid out).
    pub fn outline(&self) -> Vec<OutlineItem> {
        let mut out = Vec::new();
        match &self.layout {
            Some(l) if l.next >= self.blocks.len() => {
                out.extend(l.outline.iter().cloned());
            }
            Some(l) => {
                out.extend(l.outline.iter().cloned());
                let total_blocks = self.blocks.len();
                let done = l.next.max(1);
                let est_total = (l.y as i64 * total_blocks as i64 / done as i64).min(i32::MAX as i64 / 2) as i32;
                let rem_blocks = total_blocks.saturating_sub(l.next).max(1);
                let rem_h = (est_total - l.y).max(0);
                for (offset, b) in self.blocks[l.next..].iter().enumerate() {
                    let est_y = l.y + (offset as i64 * rem_h as i64 / rem_blocks as i64) as i32;
                    collect_headings(b, est_y, &mut out);
                }
            }
            None => {
                for (idx, b) in self.blocks.iter().enumerate() {
                    collect_headings(b, (idx as i32).saturating_mul(32), &mut out);
                }
            }
        }
        out
    }

    fn hit_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<usize> {
        let cx = x.saturating_add(vp.scroll_x);
        let cy = y.saturating_add(vp.scroll_y);
        self.layout(vp, m, cy.saturating_add(vp.height), None);
        let l = self.layout.as_ref()?;
        l.hits.iter().position(|h| {
            let r = h.rect();
            cx >= r.x && cx < r.right() && cy >= r.y && cy < r.bottom()
        })
    }

    pub fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.hit_at(vp, m, x, y).is_some()
    }

    pub fn hover(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        let next = if x < 0 || y < 0 { None } else { self.hit_at(vp, m, x, y) };
        std::mem::replace(&mut self.hover_hit, next) != next
    }

    pub fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        let idx = self.hit_at(vp, m, x, y)?;
        enum Action {
            Copy(String, usize),
            ToggleThink(usize),
            ToggleDiagram(usize),
            CopyDiagram(String, DiagramKind, usize),
            OpenUrl(String),
            ToggleTask(usize, usize, bool),
        }
        let action = match &self.layout.as_ref()?.hits[idx] {
            HitTarget::CopyCode { raw, id, .. } => Action::Copy(raw.clone(), *id),
            HitTarget::ToggleThink { id, .. } => Action::ToggleThink(*id),
            HitTarget::ToggleDiagram { id, .. } => Action::ToggleDiagram(*id),
            HitTarget::CopyDiagram { raw, kind, id, .. } => Action::CopyDiagram(raw.clone(), *kind, *id),
            HitTarget::OpenUrl { url, .. } => Action::OpenUrl(url.clone()),
            HitTarget::ToggleTask { start, end, checked, .. } => Action::ToggleTask(*start, *end, *checked),
        };
        match action {
            Action::Copy(raw, id) => {
                (self.host.platform.copy_text)(&raw);
                (self.host.platform.trigger_action)("toast:已复制代码块");
                self.copied_code = Some((id, Instant::now()));
                Some(*vp)
            }
            Action::ToggleThink(id) => {
                if toggle_think_by_id(&mut self.blocks, id, &mut 0) {
                    self.layout = None;
                    self.viewed = false;
                    self.copied_code = None;
                    self.copied_diagram = None;
                    self.hover_hit = None;
                    self.invalidate_search_hits();
                }
                Some(*vp)
            }
            Action::ToggleDiagram(id) => {
                if toggle_diagram_by_id(&mut self.blocks, id, &mut 0) {
                    self.layout = None;
                    self.viewed = false;
                    self.hover_hit = None;
                    self.invalidate_search_hits();
                }
                Some(*vp)
            }
            Action::CopyDiagram(raw, kind, id) => {
                (self.host.platform.copy_text)(&raw);
                let toast = match kind {
                    DiagramKind::Mermaid => "toast:已复制 Mermaid 源码",
                    DiagramKind::Math => "toast:已复制 LaTeX 公式",
                };
                (self.host.platform.trigger_action)(toast);
                self.copied_diagram = Some((id, Instant::now()));
                Some(*vp)
            }
            Action::OpenUrl(url) => {
                (self.host.platform.open_url)(&url);
                Some(*vp)
            }
            Action::ToggleTask(start, end, checked) => {
                self.pending_task_toggle = Some((start, end, !checked));
                Some(*vp)
            }
        }
    }

    /// Resolves the editable block and clicked caret offset at viewport point `(x, y)`.
    pub fn edit_hit_at(
        &mut self,
        vp: &Viewport,
        m: &dyn Measure,
        x: i32,
        y: i32,
        raw_src: &str,
    ) -> Option<EditTarget> {
        let cx = x.saturating_add(vp.scroll_x);
        let cy = y.saturating_add(vp.scroll_y);
        self.layout(vp, m, cy.saturating_add(vp.height.max(400)), None);
        let l = self.layout.as_ref()?;
        let on_control = l.hits.iter().any(|h| {
            matches!(
                h,
                HitTarget::CopyCode { .. }
                    | HitTarget::ToggleDiagram { .. }
                    | HitTarget::CopyDiagram { .. }
                    | HitTarget::ToggleTask { .. }
            ) && {
                let r = h.rect();
                cx >= r.x && cx < r.right() && cy >= r.y && cy < r.bottom()
            }
        });
        if on_control {
            return None;
        }
        let mut best: Option<&PlacedEdit> = None;
        for e in &l.edits {
            let r = e.rect;
            if cx >= r.x && cx < r.right() && cy >= r.y && cy < r.bottom() {
                match best {
                    None => best = Some(e),
                    Some(prev) => {
                        let e_cell = matches!(e.span.kind, EditBlockKind::TableCell);
                        let prev_cell = matches!(prev.span.kind, EditBlockKind::TableCell);
                        let e_area = (r.w.max(0) as i64) * (r.h.max(0) as i64);
                        let prev_area = (prev.rect.w.max(0) as i64) * (prev.rect.h.max(0) as i64);
                        if (e_cell && !prev_cell) || (e_cell == prev_cell && e_area <= prev_area) {
                            best = Some(e);
                        }
                    }
                }
            }
        }
        let hit = best?;
        if hit.span.inner_start > hit.span.inner_end
            || hit.span.inner_end > raw_src.len()
            || !raw_src.is_char_boundary(hit.span.inner_start)
            || !raw_src.is_char_boundary(hit.span.inner_end)
        {
            return None;
        }
        let inner = normalize_newlines(&raw_src[hit.span.inner_start..hit.span.inner_end]);
        let caret_utf16 = compute_caret_utf16(&l.items, hit, cx, cy, &inner, m);
        let rect = Rect::new(
            hit.rect.x - vp.scroll_x,
            hit.rect.y - vp.scroll_y,
            hit.rect.w,
            hit.rect.h,
        );
        Some(EditTarget {
            rect,
            span: hit.span.clone(),
            text: inner,
            caret_utf16,
            font_px: hit.font_px,
            mono: hit.mono,
            bold: hit.bold,
            whole_doc: false,
        })
    }

    /// Resolves the first visible editable block in `vp`, falling back to the first block in the doc.
    pub fn edit_first_target(
        &mut self,
        vp: &Viewport,
        m: &dyn Measure,
        raw_src: &str,
    ) -> Option<EditTarget> {
        let target_y = vp.scroll_y.saturating_add(vp.height.max(400));
        self.layout(vp, m, target_y, None);
        if self.layout.as_ref().is_some_and(|l| l.edits.is_empty() && l.next < self.blocks.len()) {
            self.layout(vp, m, i32::MAX, None);
        }
        let l = self.layout.as_ref()?;
        let top = vp.scroll_y;
        let bottom = vp.scroll_y.saturating_add(vp.height);
        let hit = l
            .edits
            .iter()
            .find(|e| e.rect.bottom() > top && e.rect.y < bottom)
            .or_else(|| l.edits.first())?;
        if hit.span.inner_start > hit.span.inner_end
            || hit.span.inner_end > raw_src.len()
            || !raw_src.is_char_boundary(hit.span.inner_start)
            || !raw_src.is_char_boundary(hit.span.inner_end)
        {
            return None;
        }
        let inner = normalize_newlines(&raw_src[hit.span.inner_start..hit.span.inner_end]);
        let rect = Rect::new(
            hit.rect.x - vp.scroll_x,
            hit.rect.y - vp.scroll_y,
            hit.rect.w,
            hit.rect.h,
        );
        Some(EditTarget {
            rect,
            span: hit.span.clone(),
            text: inner,
            caret_utf16: 0,
            font_px: hit.font_px,
            mono: hit.mono,
            bold: hit.bold,
            whole_doc: false,
        })
    }

    /// Ensures `self.layout` exists for `(vp.width, vp.factor())`.
    fn ensure_layout(&mut self, vp: &Viewport) {
        let factor = vp.factor();
        let fresh = matches!(&self.layout, Some(l) if l.width == vp.width && l.factor == factor);
        if !fresh {
            self.pictures.clear();
            self.hover_hit = None;
            self.invalidate_search_hits();
            self.layout = Some(Layout {
                width: vp.width,
                factor,
                items: Vec::new(),
                prefix_max_bottom: Vec::new(),
                block_spans: Vec::new(),
                outline: Vec::new(),
                hits: Vec::new(),
                edits: Vec::new(),
                next: 0,
                y: vp.px(self.margin_y),
                prev_after: 0,
                next_code_id: 0,
                next_think_id: 0,
                next_diagram_id: 0,
            });
        }
    }

    /// Advances layout by blocks while `should_continue(layout_y, laid_out_this_call)` holds.
    fn layout_step(
        &mut self,
        vp: &Viewport,
        m: &dyn Measure,
        mut should_continue: impl FnMut(i32, usize) -> bool,
    ) {
        self.ensure_layout(vp);
        let l = self.layout.as_mut().expect("set above");
        if l.next >= self.blocks.len() {
            return;
        }
        let factor = vp.factor();
        let mx = vp.px(self.margin_x);
        let avail = (vp.width - 2 * mx).max(1);
        let (col_x, width) = match self.max_content_width {
            Some(max_w) => {
                let target = vp.px(max_w).min(avail);
                (((vp.width - target) / 2).max(mx), target)
            }
            None => (mx, avail),
        };
        let mut flow = Flow {
            factor,
            line_spacing_pct: self.line_spacing_pct,
            editable: self.editable,
            pal: &self.pal,
            m,
            out: std::mem::take(&mut l.items),
            outline: std::mem::take(&mut l.outline),
            hits: std::mem::take(&mut l.hits),
            edits: std::mem::take(&mut l.edits),
            next_code_id: l.next_code_id,
            next_think_id: l.next_think_id,
            next_diagram_id: l.next_diagram_id,
        };
        let mut laid = 0usize;
        while let Some(b) = self.blocks.get(l.next) {
            if !should_continue(l.y, laid) {
                break;
            }
            let start_idx = flow.out.len();
            (l.y, l.prev_after) = flow.block(b, col_x, l.y, width, l.prev_after);
            let mut block_min_y = i32::MAX;
            let mut max_b = l.prefix_max_bottom.last().copied().unwrap_or(i32::MIN);
            for p in &flow.out[start_idx..] {
                let r = p.rect();
                max_b = max_b.max(r.bottom());
                l.prefix_max_bottom.push(max_b);
                block_min_y = block_min_y.min(r.y);
            }
            if start_idx < flow.out.len() {
                for prev in l.block_spans.iter_mut().rev() {
                    if prev.1 > block_min_y {
                        prev.1 = block_min_y;
                    } else {
                        break;
                    }
                }
                l.block_spans.push((start_idx, block_min_y));
            }
            l.next += 1;
            laid += 1;
        }
        l.items = flow.out;
        l.outline = flow.outline;
        l.hits = flow.hits;
        l.edits = flow.edits;
        l.next_code_id = flow.next_code_id;
        l.next_think_id = flow.next_think_id;
        l.next_diagram_id = flow.next_diagram_id;
    }

    /// The layout at `vp`'s width and zoom, carried on until it reaches `until_y` (or the end),
    /// then for up to `slice` more.
    fn layout(&mut self, vp: &Viewport, m: &dyn Measure, until_y: i32, slice: Option<Duration>) -> &Layout {
        let started = Instant::now();
        self.layout_step(vp, m, |y, _| y < until_y || slice.is_some_and(|s| started.elapsed() < s));
        self.layout.as_ref().expect("set above")
    }

    /// Scans blocks (advancing layout incrementally up to [`SEARCH_MAX_HITS`]) to populate
    /// `self.search_hits` for the current `self.search_query_lower`.
    fn collect_search_hits(&mut self, vp: &Viewport, m: &dyn Measure) -> Vec<SearchHit> {
        self.search_hits.clear();
        self.search_hits_dirty = false;
        if self.search_query_lower.is_empty() {
            return Vec::new();
        }
        let q_lower = self.search_query_lower.clone();
        self.ensure_layout(vp);

        let mut hits = Vec::new();
        let mut found = Vec::new();
        let mut scanned_items = 0usize;
        loop {
            let (total_items, more_blocks) = {
                let l = self.layout.as_ref().expect("ensured");
                for (item_idx, p) in l.items.iter().enumerate().skip(scanned_items) {
                    match p {
                        Placed::Item(Item::Text { rect, text, style }) => {
                            if style.hidden {
                                continue;
                            }
                            for mr in super::text::find_matches_ci(text, &q_lower) {
                                found.push((item_idx, mr.start, mr.end));
                                hits.push(SearchHit { y: rect.y.max(0), page: None, label: None });
                                if hits.len() >= SEARCH_MAX_HITS {
                                    break;
                                }
                            }
                            if hits.len() >= SEARCH_MAX_HITS {
                                break;
                            }
                        }
                        Placed::DiagramRaw { rect, raw, item_start } => {
                            let already_matched = found.last().is_some_and(|&(idx, _, _)| idx >= *item_start);
                            if !already_matched && !super::text::find_matches_ci(raw, &q_lower).is_empty() {
                                found.push((item_idx, 0, 0));
                                hits.push(SearchHit { y: rect.y.max(0), page: None, label: None });
                                if hits.len() >= SEARCH_MAX_HITS {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                (l.items.len(), l.next < self.blocks.len())
            };
            scanned_items = total_items;
            if hits.len() >= SEARCH_MAX_HITS || !more_blocks {
                break;
            }
            self.layout_step(vp, m, |_, laid| laid < 64);
        }
        self.search_hits = found;
        self.search_hits_dirty = false;
        hits
    }

    /// In-document text search (`Ctrl+F`): lays out incrementally until all blocks are covered
    /// or [`SEARCH_MAX_HITS`] matches are found.
    pub fn search(&mut self, query: &str, vp: &Viewport, m: &dyn Measure) -> Vec<SearchHit> {
        self.search_hits.clear();
        if query.is_empty() {
            self.search_query.clear();
            self.search_query_lower.clear();
            self.search_active = None;
            self.search_hits_dirty = false;
            return Vec::new();
        }
        self.search_query = query.to_string();
        self.search_query_lower = query.to_lowercase();
        self.collect_search_hits(vp, m)
    }

    /// Updates active `Ctrl+F` search highlight state (empty query clears).
    pub fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        if query.is_empty() {
            self.search_query.clear();
            self.search_query_lower.clear();
            self.search_active = None;
            self.search_hits.clear();
            self.search_hits_dirty = false;
            return;
        }
        if self.search_query != query {
            self.search_query = query.to_string();
            self.search_query_lower = query.to_lowercase();
            self.search_hits.clear();
            self.search_hits_dirty = true;
        }
        self.search_active = active;
    }

    /// Height of the laid-out flow, or a guess from the blocks done so far.
    fn extent(&self, vp: &Viewport) -> i32 {
        let l = self.layout.as_ref().expect("laid out first");
        let bottom = if l.next >= self.blocks.len() || l.next == 0 {
            l.y
        } else {
            (l.y as i64 * self.blocks.len() as i64 / l.next as i64).min(i32::MAX as i64 / 2) as i32
        };
        bottom + vp.px(self.margin_y)
    }

    /// True while part of the flow is still to be laid out: views carry on with it.
    pub fn busy(&self) -> bool {
        self.layout.as_ref().is_some_and(|l| l.next < self.blocks.len())
    }

    /// Height of the whole flow at `vp`'s width and zoom (lays all of it out).
    pub fn height(&mut self, vp: &Viewport, m: &dyn Measure) -> i32 {
        self.layout(vp, m, i32::MAX, None);
        self.extent(vp)
    }

    /// Height so far, laying out only down to `until_y`: a guess from the blocks done until
    /// [`busy`](Self::busy) is false. For a flow inside another document (an email body) whose
    /// sections below depend on it; its views lay out the rest a time slice at a time.
    pub fn height_so_far(&mut self, vp: &Viewport, m: &dyn Measure, until_y: i32) -> i32 {
        self.layout(vp, m, until_y, None);
        self.extent(vp)
    }

    /// What is visible in `vp`. `load` returns the encoded bytes of a picture by key.
    pub fn view(&mut self, vp: &Viewport, m: &dyn Measure, load: &mut dyn FnMut(&str) -> Option<Vec<u8>>) -> Frame {
        // Lay out what is shown and a screen more; a view near the guessed end (the End key)
        // lays out everything so it lands on the real end.
        let ahead = vp.scroll_y.saturating_add(vp.height.saturating_mul(2));
        let started = std::mem::replace(&mut self.viewed, true);
        self.layout(vp, m, ahead, started.then_some(LAYOUT_SLICE));
        if self.busy() && vp.scroll_y.saturating_add(vp.height) >= self.extent(vp) - vp.height {
            self.layout(vp, m, i32::MAX, None);
        }
        let search_on = !vp.text_only && !self.search_query_lower.is_empty();
        if search_on && self.search_hits_dirty {
            let _ = self.collect_search_hits(vp, m);
        }
        let height = self.extent(vp);
        let mut f = Frame::new(self.pal.paper, Size { width: vp.width, height }, Steps::for_viewport(vp));
        let label_style = RunStyle { size_pt: Some(9.0), ..RunStyle::default() }.text_style_in(vp.factor(), self.pal.text);
        let (top, bottom) = (vp.scroll_y, vp.scroll_y.saturating_add(vp.height));
        let shift = |r: Rect| Rect::new(r.x - vp.scroll_x, r.y - vp.scroll_y, r.w, r.h);
        let active_copied = self.active_copied_code();
        if self.copied_code.is_some() && active_copied.is_none() {
            self.copied_code = None;
        }
        let active_copied_diag = self.active_copied_diagram();
        if self.copied_diagram.is_some() && active_copied_diag.is_none() {
            self.copied_diagram = None;
        }
        let active_hit = self.search_active.and_then(|i| self.search_hits.get(i).copied());
        let (hl_normal, hl_active) = if self.pal.dark {
            (Color::hex(0x5C4B16), Color::hex(0x8C6818))
        } else {
            (Color::hex(0xFFF0A6), Color::hex(0xFFBF47))
        };
        let FlowView { pictures, layout, pal, hover_hit, search_query_lower, search_hits, .. } = self;
        let l = layout.as_ref().expect("laid out above");
        let hovered_hit = hover_hit.and_then(|idx| l.hits.get(idx));
        let hovered_code = match hovered_hit {
            Some(HitTarget::CopyCode { id, .. }) => Some(*id),
            _ => None,
        };
        let hovered_think = match hovered_hit {
            Some(HitTarget::ToggleThink { id, .. }) => Some(*id),
            _ => None,
        };
        let hovered_diag_toggle = match hovered_hit {
            Some(HitTarget::ToggleDiagram { id, .. }) => Some(*id),
            _ => None,
        };
        let hovered_diag_copy = match hovered_hit {
            Some(HitTarget::CopyDiagram { id, .. }) => Some(*id),
            _ => None,
        };
        // O(log N) viewport culling via monotonic prefix-max-bottom and block-level min-Y spans.
        let first = l.prefix_max_bottom.partition_point(|&b| b <= top);
        let end_block = l.block_spans.partition_point(|&(_, min_y)| min_y < bottom);
        let last = l.block_spans.get(end_block).map_or(l.items.len(), |&(idx, _)| idx);
        let visible_start = first.min(last);
        for (rel_idx, p) in l.items[visible_start..last].iter().enumerate() {
            let item_idx = visible_start + rel_idx;
            let r = p.rect();
            if r.bottom() <= top || r.y >= bottom {
                continue;
            }
            if vp.text_only {
                if let Placed::Item(Item::Text { rect, text, style }) = p {
                    f.items.push(Item::Text { rect: shift(*rect), text: text.clone(), style: *style });
                }
                continue;
            }
            match p {
                Placed::Item(item) => {
                    if search_on {
                        if let Item::Text { rect, text, style } = item {
                            if !style.hidden {
                                let matches = super::text::find_matches_ci(text, search_query_lower);
                                if !matches.is_empty() {
                                    let sr = shift(*rect);
                                    let base_x = match style.align {
                                        Align::Left => sr.x,
                                        Align::Center => sr.x + (sr.w - m.text_width(text, style)) / 2,
                                        Align::Right => sr.right() - m.text_width(text, style),
                                    };
                                    for mr in matches {
                                        let hx = base_x + m.text_width(&text[..mr.start], style);
                                        let hw = m.text_width(&text[mr.start..mr.end], style).max(2);
                                        let color = if active_hit == Some((item_idx, mr.start, mr.end)) {
                                            hl_active
                                        } else {
                                            hl_normal
                                        };
                                        f.fill(Rect::new(hx, sr.y, hw, sr.h), color);
                                    }
                                }
                            }
                        }
                    }
                    f.items.push(match item.clone() {
                        Item::Fill { rect, color } => Item::Fill { rect: shift(rect), color },
                        Item::Text { rect, text, style } => Item::Text { rect: shift(rect), text, style },
                        Item::Bitmap { rect, bitmap } => Item::Bitmap { rect: shift(rect), bitmap },
                        Item::Shape { rect, shape } => Item::Shape { rect: shift(rect), shape },
                    });
                }
                Placed::UiText { rect, text, style } => {
                    f.items.push(Item::Text { rect: shift(*rect), text: text.clone(), style: *style });
                }
                Placed::CopyButton { rect, id, style } => {
                    let r = shift(*rect);
                    let ui = ui_for(pal);
                    let copied = active_copied == Some(*id);
                    let hovered = hovered_code == Some(*id);
                    let stroke = (1.0 * vp.factor()).max(1.0);
                    let radius = r.h as f32 * 0.5;
                    let (pill_bg, pill_border, text_color) = if copied {
                        (ui.accent_soft, ui.accent, ui.accent)
                    } else if hovered {
                        (ui.surface_hover, ui.border_strong, ui.text)
                    } else {
                        (ui.popover_bg, ui.border_strong, ui.text_2)
                    };
                    ui_icons::rounded_box(&mut f, r, radius, Some(pill_bg), Some((pill_border, stroke, Dash::Solid)));
                    let label = if copied { "已复制" } else { "复制" };
                    let text_style = TextStyle { color: text_color, ..*style };
                    let lh = m.line_height(&text_style);
                    let ty = r.y + ((r.h - lh) / 2).max(0);
                    f.text(Rect::new(r.x, ty, r.w, lh.min(r.h)), label, text_style);
                }
                Placed::DiagramToggleButton { rect, id, show_source, style } => {
                    let r = shift(*rect);
                    let ui = ui_for(pal);
                    let hovered = hovered_diag_toggle == Some(*id);
                    let stroke = (1.0 * vp.factor()).max(1.0);
                    let radius = r.h as f32 * 0.5;
                    let (pill_bg, pill_border, text_color) = if *show_source {
                        (ui.accent_soft, ui.accent, ui.accent)
                    } else if hovered {
                        (ui.surface_hover, ui.border_strong, ui.text)
                    } else {
                        (ui.popover_bg, ui.border_strong, ui.text_2)
                    };
                    ui_icons::rounded_box(&mut f, r, radius, Some(pill_bg), Some((pill_border, stroke, Dash::Solid)));
                    let label = if *show_source { "图表" } else { "源码" };
                    let text_style = TextStyle { color: text_color, ..*style };
                    let lh = m.line_height(&text_style);
                    let ty = r.y + ((r.h - lh) / 2).max(0);
                    f.text(Rect::new(r.x, ty, r.w, lh.min(r.h)), label, text_style);
                }
                Placed::DiagramCopyButton { rect, id, kind, style } => {
                    let r = shift(*rect);
                    let ui = ui_for(pal);
                    let copied = active_copied_diag == Some(*id);
                    let hovered = hovered_diag_copy == Some(*id);
                    let stroke = (1.0 * vp.factor()).max(1.0);
                    let radius = r.h as f32 * 0.5;
                    let (pill_bg, pill_border, text_color) = if copied {
                        (ui.accent_soft, ui.accent, ui.accent)
                    } else if hovered {
                        (ui.surface_hover, ui.border_strong, ui.text)
                    } else if *kind == DiagramKind::Math {
                        (ui.surface, ui.border, ui.text_muted)
                    } else {
                        (ui.popover_bg, ui.border_strong, ui.text_2)
                    };
                    ui_icons::rounded_box(&mut f, r, radius, Some(pill_bg), Some((pill_border, stroke, Dash::Solid)));
                    let label = if copied {
                        "已复制"
                    } else if *kind == DiagramKind::Math && !hovered {
                        "LaTeX"
                    } else {
                        "复制"
                    };
                    let text_style = TextStyle { color: text_color, ..*style };
                    let lh = m.line_height(&text_style);
                    let ty = r.y + ((r.h - lh) / 2).max(0);
                    f.text(Rect::new(r.x, ty, r.w, lh.min(r.h)), label, text_style);
                }
                Placed::DiagramRaw { rect, .. } => {
                    if search_on {
                        if active_hit == Some((item_idx, 0, 0)) {
                            let r = shift(*rect);
                            let stroke = (2.0 * vp.factor()).max(1.5);
                            ui_icons::rounded_box(&mut f, r, 8.0 * vp.factor(), None, Some((hl_active, stroke, Dash::Solid)));
                        } else if search_hits.binary_search_by_key(&item_idx, |&(i, _, _)| i).is_ok() {
                            let r = shift(*rect);
                            let stroke = (1.5 * vp.factor()).max(1.2);
                            ui_icons::rounded_box(&mut f, r, 8.0 * vp.factor(), None, Some((hl_normal, stroke, Dash::Solid)));
                        }
                    }
                }
                Placed::ThinkHeader { rect, id, expanded } => {
                    if hovered_think == Some(*id) {
                        let r = shift(*rect);
                        let ui = ui_for(pal);
                        let stroke = (1.0 * vp.factor()).max(1.0);
                        let inset = stroke * 0.5;
                        let radius = 8.0 * vp.factor();
                        let hw = (r.w as f32 - stroke).max(1.0);
                        let hh = (r.h as f32 - stroke).max(1.0);
                        let segs = if *expanded {
                            top_rounded_rect_segs(inset, inset, hw, hh, radius)
                        } else {
                            rounded_rect_segs(inset, inset, hw, hh, radius)
                        };
                        f.items.push(Item::Shape {
                            rect: r,
                            shape: Arc::new(Vector {
                                segs,
                                fill: Some(Brush::Solid(ui.surface_hover)),
                                pen: Some(Pen { color: ui.border_strong, width: stroke, dash: Dash::Solid }),
                            }),
                        });
                    }
                }
                Placed::Picture { rect, key } => {
                    let size = Size { width: rect.w, height: rect.h };
                    match pictures.get(key, size, pal.paper, || load(key)) {
                        Picture::Ready(bitmap) => f.items.push(Item::Bitmap { rect: shift(*rect), bitmap }),
                        Picture::Loading => f.fill(shift(*rect), pal.loading),
                        Picture::Failed => placeholder(&mut f, shift(*rect), "Picture", label_style, pal),
                    }
                }
                Placed::Placeholder { rect, label } => placeholder(&mut f, shift(*rect), label, label_style, pal),
            }
        }
        if !vp.text_only {
            pictures.end_view();
        }
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{platform::{Platform, PORTABLE}, FixedMeasure};
    use std::sync::Mutex;

    static COPIED: Mutex<Option<String>> = Mutex::new(None);
    static ACTION: Mutex<Option<String>> = Mutex::new(None);

    fn fake_copy(s: &str) {
        *COPIED.lock().unwrap() = Some(s.to_string());
    }

    fn fake_action(a: &str) {
        *ACTION.lock().unwrap() = Some(a.to_string());
    }

    static TEST_PLATFORM: Platform = Platform { copy_text: fake_copy, trigger_action: fake_action, ..PORTABLE };
    const TEST_HOST: Host = Host { platform: &TEST_PLATFORM, ..Host::INLINE };

    #[test]
    fn centered_reading_width_and_line_spacing() {
        let blocks = vec![Block::Para(Para {
            inlines: vec![Inline::Text("这是一段用于验证居中阅读栏和行距排版的中文测试文本，确保宽屏下水平居中。".into(), RunStyle::default())],
            ..Para::default()
        })];
        let mut narrow_view = FlowView::new(
            vec![Block::Para(Para {
                inlines: vec![Inline::Text("line1".into(), RunStyle::default()), Inline::Break, Inline::Text("line2".into(), RunStyle::default())],
                ..Para::default()
            })],
            Palette::LIGHT,
            28,
            20,
            Host::INLINE,
        )
        .with_reading_layout(Some(720), 100);
        let mut spaced_view = FlowView::new(
            vec![Block::Para(Para {
                inlines: vec![Inline::Text("line1".into(), RunStyle::default()), Inline::Break, Inline::Text("line2".into(), RunStyle::default())],
                ..Para::default()
            })],
            Palette::LIGHT,
            28,
            20,
            Host::INLINE,
        )
        .with_reading_layout(Some(720), 175);

        let vp = Viewport::new(1200, 600);
        let f_norm = narrow_view.view(&vp, &FixedMeasure, &mut |_| None);
        let f_wide = spaced_view.view(&vp, &FixedMeasure, &mut |_| None);
        // Column centered: (1200 - 720) / 2 = 240.
        let x0 = f_wide
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "line1" => Some(rect.x),
                _ => None,
            })
            .unwrap();
        assert_eq!(x0, 240);

        let y_gap = |f: &Frame| {
            let ys: Vec<i32> = f
                .items
                .iter()
                .filter_map(|i| match i {
                    Item::Text { rect, .. } => Some(rect.y),
                    _ => None,
                })
                .collect();
            ys[1] - ys[0]
        };
        assert!(y_gap(&f_wide) > y_gap(&f_norm), "175% line spacing must breathe more than 100%");

        let mut cjk = FlowView::new(blocks, Palette::LIGHT, 28, 20, Host::INLINE).with_reading_layout(Some(720), 175);
        let f_narrow = cjk.view(&Viewport::new(500, 600), &FixedMeasure, &mut |_| None);
        let nx = f_narrow
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, .. } => Some(rect.x),
                _ => None,
            })
            .unwrap();
        assert_eq!(nx, 28, "narrow viewport falls back to margin_x");
    }

    #[test]
    fn code_box_copy_button_copies_raw_and_updates_label() {
        *COPIED.lock().unwrap() = None;
        let blocks = vec![Block::CodeBox {
            lang: "rust".into(),
            raw: "fn main() {}\n".into(),
            lines: vec![vec![("fn".into(), Color::hex(0x0000FF)), (" main() {}".into(), Palette::LIGHT.text)]],
            bg: Palette::LIGHT.code_bg,
            border: Palette::LIGHT.rule,
            header_bg: Palette::LIGHT.header,
            muted: Palette::LIGHT.muted,
            source_span: None,
        }];
        let mut view = FlowView::new(blocks, Palette::LIGHT, 28, 20, TEST_HOST);
        let vp = Viewport::new(800, 600);
        let f = view.view(&vp, &FixedMeasure, &mut |_| None);
        let copy_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "复制" => Some(*rect),
                _ => None,
            })
            .expect("copy pill");
        let (cx, cy) = (copy_rect.x + copy_rect.w / 2, copy_rect.y + copy_rect.h / 2);
        assert!(view.clickable_at(&vp, &FixedMeasure, cx, cy));
        assert!(view.click(&vp, &FixedMeasure, cx, cy).is_some());
        assert_eq!(COPIED.lock().unwrap().as_deref(), Some("fn main() {}\n"));
        assert_eq!(ACTION.lock().unwrap().as_deref(), Some("toast:已复制代码块"));
        assert_eq!(view.repaint_after(), Some(300));

        let f2 = view.view(&vp, &FixedMeasure, &mut |_| None);
        assert!(f2.texts().contains(&"已复制"));

        // text_only omits UI chrome labels.
        let f_text = view.view(&vp.text(), &FixedMeasure, &mut |_| None);
        assert!(!f_text.texts().contains(&"已复制") && !f_text.texts().contains(&"rust"));
        assert!(f_text.texts().concat().contains("fn main() {}"));
    }

    #[test]
    fn code_box_and_think_box_render_smooth_rounded_vector_cards() {
        let blocks = vec![
            Block::CodeBox {
                lang: "rust".into(),
                raw: "let a = 1;".into(),
                lines: vec![vec![("let a = 1;".into(), Palette::LIGHT.text)]],
                bg: Palette::LIGHT.code_bg,
                border: Palette::LIGHT.rule,
                header_bg: Palette::LIGHT.header,
                muted: Palette::LIGHT.muted,
                source_span: None,
            },
            Block::ThinkBox {
                summary: "思考过程（6 字）".into(),
                body: vec![Block::Para(Para {
                    inlines: vec![Inline::Text("内部推理正文".into(), RunStyle::default())],
                    ..Para::default()
                })],
                expanded: true,
                source_span: None,
            },
        ];
        let mut view = FlowView::new(blocks, Palette::LIGHT, 28, 20, TEST_HOST);
        let f = view.view(&Viewport::new(800, 600), &FixedMeasure, &mut |_| None);
        let rounded_shapes = f
            .items
            .iter()
            .filter(|i| matches!(i, Item::Shape { shape, .. } if shape.segs.iter().any(|s| matches!(s, Seg::Cubic(_)))))
            .count();
        // CodeBox (body fill + top-rounded header + outer stroke + copy pill) + ThinkBox (card + left accent pill) >= 6.
        assert!(rounded_shapes >= 6, "expected rounded cubic vector shapes, found {rounded_shapes}");
        assert!(
            !f.items.iter().any(|i| matches!(i, Item::Fill { .. })),
            "CodeBox and ThinkBox chrome should use smooth vector shapes instead of sharp Item::Fill blocks"
        );
    }

    #[test]
    fn hover_highlights_code_copy_pill_and_think_header() {
        let blocks = vec![
            Block::CodeBox {
                lang: "rust".into(),
                raw: "let a = 1;".into(),
                lines: vec![vec![("let a = 1;".into(), Palette::LIGHT.text)]],
                bg: Palette::LIGHT.code_bg,
                border: Palette::LIGHT.rule,
                header_bg: Palette::LIGHT.header,
                muted: Palette::LIGHT.muted,
                source_span: None,
            },
            Block::ThinkBox {
                summary: "思考过程".into(),
                body: vec![Block::Para(Para {
                    inlines: vec![Inline::Text("推理正文".into(), RunStyle::default())],
                    ..Para::default()
                })],
                expanded: false,
                source_span: None,
            },
        ];
        let mut view = FlowView::new(blocks, Palette::LIGHT, 28, 20, TEST_HOST);
        let vp = Viewport::new(800, 600);
        let f = view.view(&vp, &FixedMeasure, &mut |_| None);
        let ui = ui_for(&Palette::LIGHT);

        let copy_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "复制" => Some(*rect),
                _ => None,
            })
            .expect("copy pill");
        let (cx, cy) = (copy_rect.x + copy_rect.w / 2, copy_rect.y + copy_rect.h / 2);
        assert!(view.hover(&vp, &FixedMeasure, cx, cy));
        assert!(!view.hover(&vp, &FixedMeasure, cx, cy));
        let fh = view.view(&vp, &FixedMeasure, &mut |_| None);
        assert!(fh.items.iter().any(|i| matches!(
            i,
            Item::Shape { shape, .. }
                if shape.fill == Some(Brush::Solid(ui.surface_hover))
                    && shape.pen.is_some_and(|p| p.color == ui.border_strong)
        )));

        let think_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text.contains("思考过程") => Some(*rect),
                _ => None,
            })
            .expect("think title");
        let (tx, ty) = (think_rect.x + 10, think_rect.y + think_rect.h / 2);
        assert!(view.hover(&vp, &FixedMeasure, tx, ty));
        let ft = view.view(&vp, &FixedMeasure, &mut |_| None);
        assert!(ft.items.iter().any(|i| matches!(
            i,
            Item::Shape { rect, shape }
                if rect.w > 200
                    && shape.fill == Some(Brush::Solid(ui.surface_hover))
                    && shape.pen.is_some_and(|p| p.color == ui.border_strong)
        )));

        assert!(view.hover(&vp, &FixedMeasure, -1, -1));
        assert!(!view.hover(&vp, &FixedMeasure, -1, -1));
    }

    #[test]
    fn binary_search_prefix_wrap_and_viewport_culling_match_exact_results() {
        let style = TextStyle { family: Family::Mono, ..TextStyle::sized(10) };
        let cw = FixedMeasure.text_width("M", &style).max(1);
        let long = "abcdefghij".repeat(500);
        let cut = fit_prefix_bytes(&long, 120, &style, cw, &FixedMeasure);
        assert!(FixedMeasure.text_width(&long[..cut], &style) <= 120);
        if cut < long.len() {
            let next = cut + long[cut..].chars().next().unwrap().len_utf8();
            assert!(FixedMeasure.text_width(&long[..next], &style) > 120);
        }

        let blocks: Vec<Block> = (0..400)
            .map(|i| {
                Block::Para(Para {
                    inlines: vec![Inline::Text(format!("段落编号 {i}"), RunStyle::default())],
                    ..Para::default()
                })
            })
            .collect();
        let mut view = FlowView::new(blocks, Palette::LIGHT, 28, 20, Host::INLINE);
        let vp = Viewport::new(800, 300);
        let hits = view.search("段落编号 350", &vp, &FixedMeasure);
        assert_eq!(hits.len(), 1);
        let scrolled = view.view(&vp.scrolled(0, hits[0].y), &FixedMeasure, &mut |_| None);
        assert!(scrolled.texts().iter().any(|t| t.contains("段落编号 350")));
        assert!(!scrolled.texts().iter().any(|t| t.contains("段落编号 0")));
    }

    #[test]
    fn diagram_blocks_toggle_source_copy_with_toast_and_support_search() {
        static DIAG_COPIED: Mutex<Option<String>> = Mutex::new(None);
        static DIAG_ACTION: Mutex<Option<String>> = Mutex::new(None);
        fn diag_copy(s: &str) {
            *DIAG_COPIED.lock().unwrap() = Some(s.to_string());
        }
        fn diag_action(a: &str) {
            *DIAG_ACTION.lock().unwrap() = Some(a.to_string());
        }
        static DIAG_PLATFORM: Platform = Platform { copy_text: diag_copy, trigger_action: diag_action, ..PORTABLE };
        const DIAG_HOST: Host = Host { platform: &DIAG_PLATFORM, ..Host::INLINE };

        let blocks = vec![
            Block::Diagram(DiagramBlock {
                kind: DiagramKind::Mermaid,
                title: "Mermaid 流程图".into(),
                raw: "flowchart LR\n  A[请求] --> B[响应]".into(),
                show_source: false,
                source_span: None,
            }),
            Block::Diagram(DiagramBlock {
                kind: DiagramKind::Math,
                title: "LaTeX 公式".into(),
                raw: r"\frac{a + b}{2}".into(),
                show_source: false,
                source_span: None,
            }),
        ];
        let mut view = FlowView::new(blocks, Palette::LIGHT, 28, 20, DIAG_HOST);
        let vp = Viewport::new(800, 900);
        let f = view.view(&vp, &FixedMeasure, &mut |_| None);
        let texts = f.texts();
        assert!(texts.contains(&"Mermaid 流程图"), "{texts:?}");
        assert!(texts.contains(&"源码"), "{texts:?}");
        assert!(texts.contains(&"复制"), "{texts:?}");
        assert!(texts.contains(&"请求") && texts.contains(&"响应"), "{texts:?}");
        assert!(texts.contains(&"LaTeX"), "{texts:?}");

        // Toggle Mermaid source/chart mode.
        let toggle_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "源码" => Some(*rect),
                _ => None,
            })
            .expect("source toggle pill");
        let (tx, ty) = (toggle_rect.x + toggle_rect.w / 2, toggle_rect.y + toggle_rect.h / 2);
        assert!(view.clickable_at(&vp, &FixedMeasure, tx, ty));
        assert!(view.click(&vp, &FixedMeasure, tx, ty).is_some());
        let f_src = view.view(&vp, &FixedMeasure, &mut |_| None);
        assert!(f_src.texts().contains(&"图表"), "{:?}", f_src.texts());
        assert!(f_src.texts().join(" ").contains("flowchart LR"));

        // Click Mermaid copy pill.
        let copy_rect = f_src
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "复制" => Some(*rect),
                _ => None,
            })
            .expect("mermaid copy pill");
        assert!(view.click(&vp, &FixedMeasure, copy_rect.x + copy_rect.w / 2, copy_rect.y + copy_rect.h / 2).is_some());
        assert_eq!(DIAG_COPIED.lock().unwrap().as_deref(), Some("flowchart LR\n  A[请求] --> B[响应]"));
        assert_eq!(DIAG_ACTION.lock().unwrap().as_deref(), Some("toast:已复制 Mermaid 源码"));
        assert_eq!(view.repaint_after(), Some(300));

        // Click LaTeX copy pill.
        let latex_rect = f_src
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "LaTeX" => Some(*rect),
                _ => None,
            })
            .expect("latex pill");
        assert!(view.click(&vp, &FixedMeasure, latex_rect.x + latex_rect.w / 2, latex_rect.y + latex_rect.h / 2).is_some());
        assert_eq!(DIAG_COPIED.lock().unwrap().as_deref(), Some(r"\frac{a + b}{2}"));
        assert_eq!(DIAG_ACTION.lock().unwrap().as_deref(), Some("toast:已复制 LaTeX 公式"));

        // Ctrl+F finds both visible labels and raw LaTeX commands.
        assert!(!view.search("flowchart", &vp, &FixedMeasure).is_empty());
        assert!(!view.search(r"\frac", &vp, &FixedMeasure).is_empty());

        // Inactive DiagramRaw match still paints hl_normal border, and survives viewport resize.
        view.set_search_highlight(r"\frac", Some(99));
        let narrow_vp = Viewport::new(620, 900);
        let hf = view.view(&narrow_vp, &FixedMeasure, &mut |_| None);
        assert!(
            hf.items.iter().any(|i| matches!(
                i,
                Item::Shape { shape, .. } if shape.pen.is_some_and(|p| p.color == Color::hex(0xFFF0A6))
            )),
            "inactive DiagramRaw match must paint normal highlight after layout invalidation"
        );
    }

    #[test]
    fn narrow_mermaid_header_hides_title_and_keeps_pills_non_overlapping() {
        let blocks = vec![Block::Diagram(DiagramBlock {
            kind: DiagramKind::Mermaid,
            title: "Mermaid 流程图".into(),
            raw: "flowchart TD\n  A --> B".into(),
            show_source: false,
            source_span: None,
        })];
        let mut view = FlowView::new(blocks, Palette::LIGHT, 12, 12, TEST_HOST);
        let vp = Viewport::new(150, 600);
        let f = view.view(&vp, &FixedMeasure, &mut |_| None);
        assert!(!f.texts().contains(&"Mermaid 流程图"), "narrow card should hide title: {:?}", f.texts());
        let tog = f.items.iter().find_map(|i| match i {
            Item::Text { rect, text, .. } if text == "源码" => Some(*rect),
            _ => None,
        }).expect("toggle pill");
        let copy = f.items.iter().find_map(|i| match i {
            Item::Text { rect, text, .. } if text == "复制" => Some(*rect),
            _ => None,
        }).expect("copy pill");
        assert!(tog.right() <= copy.x, "pills must not overlap on narrow cards: {tog:?} vs {copy:?}");
    }
}
