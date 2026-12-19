//! "Show all" for a preview that stops short of the end of its file (a sheet at its row cap,
//! a calendar at its first events, a long Word document at its first million characters).
//!
//! Previews stay fast and small by default. A document that stopped at a cap says so through
//! [`Document::show_all`](super::Document::show_all), with what reading the rest would cost,
//! and the Preview shows a button at the bottom: "Show all, may use about 300 MB". Past
//! [`ASK_OVER`] a click asks first. "Show all" opens the file again with
//! [`OpenContext::show_all`](super::OpenContext::show_all) set, for that preview only: the
//! next file opens capped as before.
//!
//! The button is drawn into the frame like the Pin button: no child window, nothing to load.

use crate::host_frame::mix;

use super::{theme, ui_icons, Align, Color, Dash, Document, Frame, Measure, Rect, Selectable, TextStyle, Viewport};

/// "Show all" asks first when it may use more than this.
pub const ASK_OVER: u64 = 200 << 20;

/// What "Show all" would cost in memory, on top of what the preview uses now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllCost {
    /// About this many bytes, worked out from what was read and how much more there is.
    About(u64),
    /// At most this many bytes: how much more there is isn't known up front, and "Show all"
    /// stops at a ceiling.
    UpTo(u64),
}

impl AllCost {
    pub fn bytes(self) -> u64 {
        match self {
            AllCost::About(b) | AllCost::UpTo(b) => b,
        }
    }

    /// True if a click asks before reading the rest.
    pub fn asks(self) -> bool {
        self.bytes() > ASK_OVER
    }

    /// "约 300 MB" or "最多 1.5 GB".
    pub fn amount(self) -> String {
        let how = match self {
            AllCost::About(_) => "约",
            AllCost::UpTo(_) => "最多",
        };
        format!("{how} {}", size_text(self.bytes()))
    }

    /// The button's label: "显示全部（预计约 300 MB）".
    pub fn label(self) -> String {
        format!("显示全部（预计{}）", self.amount())
    }

    /// The question asked before reading the rest.
    pub fn question(self) -> String {
        format!("完整加载可能占用{} 内存", self.amount())
    }
}

/// `bytes` as MB (rounded up, at least 1) or, from 1 GB, GB to one decimal.
pub fn size_text(bytes: u64) -> String {
    const MB: u64 = 1 << 20;
    if bytes < 1024 * MB {
        format!("{} MB", bytes.div_ceil(MB).max(1))
    } else {
        let tenths = (bytes * 10).div_ceil(1024 * MB);
        match tenths % 10 {
            0 => format!("{} GB", tenths / 10),
            t => format!("{}.{t} GB", tenths / 10),
        }
    }
}

/// `per_item` bytes for each of `items` more, as an [`AllCost::About`], or, when how many more
/// isn't known, `ceiling` items' worth as an [`AllCost::UpTo`]. Never more than `ceiling`
/// items: "Show all" stops there.
pub fn cost_of(items: Option<u64>, per_item: u64, ceiling: u64) -> AllCost {
    match items {
        Some(n) => AllCost::About(n.min(ceiling).saturating_mul(per_item)),
        None => AllCost::UpTo(ceiling.saturating_mul(per_item)),
    }
}

/// `doc` (a File card saying a file is too large to preview quickly), offering "Show all" at
/// `cost`.
pub fn offering(doc: Box<dyn Document>, cost: AllCost) -> Box<dyn Document> {
    Box::new(Offering { doc, cost })
}

struct Offering {
    doc: Box<dyn Document>,
    cost: AllCost,
}

impl Document for Offering {
    fn kind(&self) -> &'static str {
        self.doc.kind()
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        self.doc.view(vp, m)
    }

    fn selectable(&mut self) -> Selectable<'_> {
        self.doc.selectable()
    }

    fn show_all(&self) -> Option<AllCost> {
        Some(self.cost)
    }
}

// Metrics at 96 dpi (the bar does not zoom with the content).
const H: i32 = 28;
const INSET: i32 = 12;
const PAD: i32 = 14;
const GAP: i32 = 8;
const BAR_PAD_X: i32 = 10;
const BAR_PAD_Y: i32 = 6;
const FONT: i32 = 12;

/// What a click on the bar does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// The "Show all" button (ask first, or read the rest), or "继续加载" under the question.
    ShowAll,
    /// "取消" under the question.
    Cancel,
    /// The bar around them: nothing, but the click goes no further.
    Bar,
}

/// The bar as last drawn, for hit-testing. Empty when there is none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShowAllBar {
    bar: Rect,
    yes: Rect,
    no: Rect,
}

fn inside(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

impl ShowAllBar {
    /// What window point (`x`, `y`) is on, if anything.
    pub fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        if inside(self.yes, x, y) {
            Some(Hit::ShowAll)
        } else if inside(self.no, x, y) {
            Some(Hit::Cancel)
        } else if inside(self.bar, x, y) {
            Some(Hit::Bar)
        } else {
            None
        }
    }

    pub fn is_empty(&self) -> bool {
        self.bar.w == 0
    }

    /// Draws a centered rounded floating capsule bar at `bottom` (the top of a sheet's tab
    /// strip, or the window's bottom): the action button, or with `asking` the memory warning
    /// with "继续加载" and "取消". `hover` highlights the hovered pill.
    pub fn draw(f: &mut Frame, vp: &Viewport, bottom: i32, cost: AllCost, asking: bool, hover: Option<Hit>, m: &dyn Measure) -> ShowAllBar {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let (h, inset, pad, gap) = (u.px(H), u.px(INSET), u.px(PAD), u.px(GAP));
        let (bar_pad_x, bar_pad_y) = (u.px(BAR_PAD_X), u.px(BAR_PAD_Y));
        let stroke_w = u.px(1).max(1) as f32;

        let q_style = TextStyle::sized(u.px(FONT)).colored(ui.text_2);
        let yes_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(FONT)).colored(ui.accent_fg) };
        let no_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(FONT)).colored(ui.text) };
        let lh = m.line_height(&q_style);
        let btn_h = h.max(lh + u.px(8));

        let (question, yes_label, no_label) = if asking {
            (Some(cost.question()), "继续加载".to_string(), Some("取消"))
        } else {
            (None, cost.label(), None)
        };
        let q_w = question.as_deref().map_or(0, |q| m.text_width(q, &q_style) + gap + u.px(4));
        let yes_w = m.text_width(&yes_label, &yes_style) + 2 * pad;
        let no_w = no_label.map_or(0, |n| m.text_width(n, &no_style) + 2 * pad + gap);
        let w = q_w + yes_w + no_w + 2 * bar_pad_x;
        let bar_h = btn_h + 2 * bar_pad_y;
        let top = bottom - inset - bar_h;
        if w + 2 * inset > vp.width || top < inset {
            return ShowAllBar::default();
        }

        let bar = Rect::new((vp.width - w) / 2, top, w, bar_h);
        let bar_r = (bar_h as f32 * 0.5).min(u.px(20) as f32);
        let btn_r = (btn_h as f32 * 0.5).min(u.px(14) as f32);

        // Soft floating elevation shadow + rounded capsule body.
        ui_icons::rounded_box(
            f,
            Rect::new(bar.x, bar.y + u.px(2).max(1), bar.w, bar.h),
            bar_r,
            Some(ui.paper_shadow),
            None,
        );
        ui_icons::rounded_box(
            f,
            bar,
            bar_r,
            Some(ui.popover_bg),
            Some((ui.border_strong, stroke_w, Dash::Solid)),
        );

        let text_rect = |r: Rect| Rect::new(r.x, r.y + (r.h - lh) / 2, r.w, lh);
        let mut x = bar.x + bar_pad_x;
        let btn_y = bar.y + bar_pad_y;
        if let Some(q) = &question {
            let r = Rect::new(x + u.px(4), btn_y, (q_w - gap - u.px(4)).max(0), btn_h);
            f.text(text_rect(r), q.clone(), q_style);
            x += q_w;
        }

        let accent_hover = mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.14);
        let yes = Rect::new(x, btn_y, yes_w, btn_h);
        let yes_bg = if hover == Some(Hit::ShowAll) { accent_hover } else { ui.accent };
        ui_icons::rounded_box(f, yes, btn_r, Some(yes_bg), None);
        f.text(text_rect(yes), yes_label, yes_style);

        let mut no = Rect::default();
        if let Some(n) = no_label {
            no = Rect::new(yes.right() + gap, btn_y, no_w - gap, btn_h);
            let no_bg = if hover == Some(Hit::Cancel) { ui.surface_hover } else { ui.surface };
            ui_icons::rounded_box(f, no, btn_r, Some(no_bg), Some((ui.border_strong, stroke_w, Dash::Solid)));
            f.text(text_rect(no), n, no_style);
        }
        ShowAllBar { bar, yes, no }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_as_mb_or_gb() {
        assert_eq!(size_text(1), "1 MB");
        assert_eq!(size_text(300 << 20), "300 MB");
        assert_eq!(size_text((300 << 20) + 1), "301 MB");
        assert_eq!(size_text(1 << 30), "1 GB");
        assert_eq!(size_text(3 << 29), "1.5 GB");
    }

    #[test]
    fn labels_say_the_cost() {
        assert_eq!(AllCost::About(300 << 20).label(), "显示全部（预计约 300 MB）");
        assert_eq!(AllCost::UpTo(1 << 30).label(), "显示全部（预计最多 1 GB）");
        assert_eq!(AllCost::About(900 << 20).question(), "完整加载可能占用约 900 MB 内存");
    }

    #[test]
    fn asks_only_past_200_mb() {
        assert!(!AllCost::About(200 << 20).asks());
        assert!(AllCost::About((200 << 20) + 1).asks());
        assert!(AllCost::UpTo(1 << 30).asks());
    }

    #[test]
    fn cost_stops_at_the_ceiling() {
        assert_eq!(cost_of(Some(10), 100, 1000), AllCost::About(1000));
        assert_eq!(cost_of(Some(10_000), 100, 1000), AllCost::About(100_000));
        assert_eq!(cost_of(None, 100, 1000), AllCost::UpTo(100_000));
    }
}
