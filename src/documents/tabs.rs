//! The tab strip along the bottom of the window, for documents with [`tabs`](Document::tabs)
//! (a workbook's sheets). The window calls [`view_with_tabs`] instead of
//! [`Document::view`] and hit-tests clicks with the returned [`TabStrip`].

use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

use super::{theme, ui_icons, Align, Color, Dash, Document, Frame, Measure, Pen, Rect, Seg, TextStyle, Vector, Viewport};

#[derive(Default)]
struct TabScrollState {
    /// Horizontal scroll offset in device pixels for overflowing tab strips.
    tab_scroll: i32,
    /// Last active tab index observed; switching tabs auto-scrolls the active tab into view.
    last_active: Option<usize>,
    /// Tab names of the last rendered workbook; switching workbooks resets `tab_scroll`.
    last_names: Vec<String>,
    /// Last laid-out `<` and `>` overflow buttons (present only when tabs overflow).
    prev_btn: Option<Rect>,
    next_btn: Option<Rect>,
    /// Step in pixels per `<` / `>` click.
    scroll_step: i32,
    /// Maximum valid scroll offset in pixels.
    max_scroll: i32,
}

thread_local! {
    static HOVER_TAB: Cell<Option<usize>> = const { Cell::new(None) };
    static TAB_SCROLL: RefCell<TabScrollState> = RefCell::new(TabScrollState::default());
}

/// Sets the hovered tab index for the current paint (`None` when not hovering any tab).
pub fn set_hover_tab(tab: Option<usize>) {
    HOVER_TAB.with(|c| c.set(tab));
}

fn contains(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

/// Returns the scroll delta if `(x, y)` sits over an enabled `<` or `>` overflow button.
pub(crate) fn hit_overflow(x: i32, y: i32) -> Option<i32> {
    TAB_SCROLL.with(|s| {
        let st = s.borrow();
        if st.max_scroll <= 0 {
            return None;
        }
        if st.prev_btn.is_some_and(|r| contains(r, x, y)) && st.tab_scroll > 0 {
            Some(-st.scroll_step)
        } else if st.next_btn.is_some_and(|r| contains(r, x, y)) && st.tab_scroll < st.max_scroll {
            Some(st.scroll_step)
        } else {
            None
        }
    })
}

/// Applies a horizontal scroll delta to the active tab strip; returns true if the offset changed.
pub(crate) fn scroll_tabs(delta: i32) -> bool {
    TAB_SCROLL.with(|s| {
        let mut st = s.borrow_mut();
        if st.max_scroll <= 0 || delta == 0 {
            return false;
        }
        let next = (st.tab_scroll + delta).clamp(0, st.max_scroll);
        if next != st.tab_scroll {
            st.tab_scroll = next;
            true
        } else {
            false
        }
    })
}

/// Handles a click at `(x, y)` on the `<` or `>` overflow buttons; returns true if scrolled.
pub(crate) fn click_overflow(x: i32, y: i32) -> bool {
    hit_overflow(x, y).is_some_and(scroll_tabs)
}

// Metrics at 96 dpi, zoom 1 (the strip does not zoom with the content).
const STRIP_H: i32 = 34;
const PAD_X: i32 = 12;
const PAD_Y: i32 = 4;
const GAP_X: i32 = 4;
const FONT: i32 = 12;

/// Where the tabs were drawn, for hit-testing clicks. Empty for documents without tabs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TabStrip {
    tabs: Vec<Rect>,
    strip_top: Option<i32>,
    prev_btn: Option<Rect>,
    next_btn: Option<Rect>,
    scroll_step: i32,
    max_scroll: i32,
}

impl TabStrip {
    /// The tab under window point (`x`, `y`), if any.
    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        self.tabs.iter().position(|r| contains(*r, x, y))
    }

    /// True if window row `y` is on the strip (or below it), outside the content.
    pub fn below(&self, y: i32) -> bool {
        self.strip_top.is_some_and(|top| y >= top)
    }

    /// Where tab `index` was drawn; `None` if the document has no such tab or it is off-screen.
    pub fn tab_rect(&self, index: usize) -> Option<Rect> {
        self.tabs.get(index).copied().filter(|r| r.w > 0)
    }

    /// Overflow `<` (scroll left) button rect, if the strip overflows the viewport width.
    pub fn prev_button(&self) -> Option<Rect> {
        self.prev_btn
    }

    /// Overflow `>` (scroll right) button rect, if the strip overflows the viewport width.
    pub fn next_button(&self) -> Option<Rect> {
        self.next_btn
    }

    /// Returns scroll delta if `(x, y)` hits `<` or `>` overflow buttons.
    pub fn hit_scroll(&self, x: i32, y: i32) -> Option<i32> {
        if self.max_scroll <= 0 {
            return None;
        }
        if self.prev_btn.is_some_and(|r| contains(r, x, y)) {
            Some(-self.scroll_step)
        } else if self.next_btn.is_some_and(|r| contains(r, x, y)) {
            Some(self.scroll_step)
        } else {
            None
        }
    }

    /// Scrolls the tab strip if `(x, y)` clicks an enabled `<` or `>` overflow button.
    pub fn scroll_on_click(&self, x: i32, y: i32) -> bool {
        self.hit_scroll(x, y).is_some_and(scroll_tabs)
    }

    /// Scrolls an overflowing tab strip when the mouse wheel moves over it.
    pub fn scroll_wheel(&self, y: i32, notches: i32) -> bool {
        if !self.below(y) || self.max_scroll <= 0 || notches == 0 {
            return false;
        }
        let step = (self.scroll_step / 2).max(48);
        scroll_tabs(-notches * step)
    }
}

fn draw_chevron(frame: &mut Frame, rect: Rect, left: bool, color: Color, stroke: f32) {
    let w = rect.w as f32;
    let h = rect.h as f32;
    let cx = w * 0.5;
    let cy = h * 0.5;
    let d = (w.min(h) * 0.20).max(3.0);
    let segs = if left {
        vec![
            Seg::Move(cx + d * 0.55, cy - d),
            Seg::Line(cx - d * 0.55, cy),
            Seg::Line(cx + d * 0.55, cy + d),
        ]
    } else {
        vec![
            Seg::Move(cx - d * 0.55, cy - d),
            Seg::Line(cx + d * 0.55, cy),
            Seg::Line(cx - d * 0.55, cy + d),
        ]
    };
    frame.shape(
        rect,
        Arc::new(Vector {
            segs,
            fill: None,
            pen: Some(Pen { color, width: stroke.max(1.3), dash: Dash::Solid }),
        }),
    );
}

/// The document's frame for `vp` with its tab strip along the bottom. The content is laid
/// out in the space above the strip, and the extent grows by the strip's height so the last
/// row can scroll into view. Documents without tabs get exactly [`Document::view`].
pub fn view_with_tabs(doc: &mut dyn Document, vp: &Viewport, measure: &dyn Measure) -> (Frame, TabStrip) {
    let names = doc.tabs();
    if names.is_empty() {
        TAB_SCROLL.with(|s| {
            let mut st = s.borrow_mut();
            st.prev_btn = None;
            st.next_btn = None;
            st.max_scroll = 0;
        });
        return (doc.view(vp, measure), TabStrip::default());
    }
    let unzoomed = Viewport { zoom: 1.0, ..*vp };
    let strip_h = unzoomed.px(STRIP_H).min(vp.height);
    let above = Viewport { height: vp.height - strip_h, ..*vp };
    let mut frame = doc.view(&above, measure);
    frame.extent.height += strip_h;

    // The strip is the window's own: follows the active QView scheme even on authored workbooks.
    let ui = theme::ui_colors();
    let top = vp.height - strip_h;
    let left_margin = unzoomed.px(8);
    let pad_x = unzoomed.px(PAD_X);
    let pad_y = unzoomed.px(PAD_Y).min((strip_h - 1).max(0) / 2);
    let gap_x = unzoomed.px(GAP_X);
    let radius = unzoomed.px(6) as f32;
    let stroke_w = unzoomed.px(1).max(1) as f32;
    let base_style = TextStyle::sized(unzoomed.px(FONT)).colored(ui.text_2);
    let text_h = measure.line_height(&base_style);

    frame.fill(Rect::new(0, top, vp.width, strip_h), ui.bar_bg);
    frame.fill(Rect::new(0, top, vp.width, unzoomed.px(1).max(1)), ui.border);

    let active = doc.active_tab();
    let hovered = HOVER_TAB.with(Cell::get);

    // Measure every tab's natural position and width first to detect overflow.
    let mut layout: Vec<(i32, i32, TextStyle)> = Vec::with_capacity(names.len());
    let mut cur_x = left_margin;
    for (i, name) in names.iter().enumerate() {
        let is_active = i == active;
        let is_hover = !is_active && hovered == Some(i);
        let text_style = TextStyle {
            bold: is_active,
            align: Align::Center,
            color: if is_active || is_hover { ui.text } else { ui.text_2 },
            ..base_style
        };
        let w = measure.text_width(name, &text_style) + 2 * pad_x;
        layout.push((cur_x, w, text_style));
        cur_x += w + gap_x;
    }
    let total_w = if names.is_empty() { 0 } else { cur_x - gap_x + left_margin };
    let overflowing = total_w > vp.width && vp.width > unzoomed.px(80);

    let pill_h = (strip_h - 2 * pad_y).max(1);
    let (avail_right, prev_btn, next_btn, max_scroll, scroll_step) = if overflowing {
        let btn_w = pill_h.max(unzoomed.px(24));
        let btn_gap = unzoomed.px(4);
        let right_pad = unzoomed.px(6);
        let next_x = (vp.width - right_pad - btn_w).max(0);
        let prev_x = (next_x - btn_gap - btn_w).max(0);
        let avail = (prev_x - unzoomed.px(6)).max(left_margin);
        let max_s = (total_w - avail).max(0);
        let step = ((avail - left_margin) / 2).max(unzoomed.px(120));
        (
            avail,
            Some(Rect::new(prev_x, top + pad_y, btn_w, pill_h)),
            Some(Rect::new(next_x, top + pad_y, btn_w, pill_h)),
            max_s,
            step,
        )
    } else {
        (vp.width, None, None, 0, 0)
    };

    let tab_scroll = TAB_SCROLL.with(|s| {
        let mut st = s.borrow_mut();
        if st.last_names != names {
            st.tab_scroll = 0;
            st.last_names = names.clone();
            st.last_active = None;
        }
        st.prev_btn = prev_btn;
        st.next_btn = next_btn;
        st.scroll_step = scroll_step;
        st.max_scroll = max_scroll;
        if !overflowing {
            st.tab_scroll = 0;
            st.last_active = Some(active);
            return 0;
        }
        st.tab_scroll = st.tab_scroll.clamp(0, max_scroll);
        if st.last_active != Some(active) {
            if let Some(&(ax, aw, _)) = layout.get(active) {
                if ax - st.tab_scroll < left_margin {
                    st.tab_scroll = (ax - left_margin).max(0);
                } else if ax + aw - st.tab_scroll > avail_right {
                    st.tab_scroll = (ax + aw - avail_right).clamp(0, max_scroll);
                }
            }
            st.last_active = Some(active);
        }
        st.tab_scroll
    });

    let mut tabs = Vec::with_capacity(names.len());
    let min_vis = unzoomed.px(14);
    for (i, (name, &(ux, w, text_style))) in names.iter().zip(&layout).enumerate() {
        let is_active = i == active;
        let is_hover = !is_active && hovered == Some(i);
        let tx = ux - tab_scroll;
        let vis_x = tx.max(0);
        let vis_right = (tx + w).min(avail_right);
        let vis_w = vis_right - vis_x;
        if tx >= avail_right || vis_w < min_vis {
            tabs.push(Rect::new(tx, top, 0, strip_h));
            continue;
        }
        let hit_rect = Rect::new(vis_x, top, vis_w, strip_h);
        let pill = Rect::new(vis_x, top + pad_y, vis_w, pill_h);
        if is_active {
            ui_icons::rounded_box(
                &mut frame,
                pill,
                radius,
                Some(ui.win_bg),
                Some((ui.border_strong, stroke_w, Dash::Solid)),
            );
            let bar_h = unzoomed.px(2).max(2);
            let inset = unzoomed.px(8).min(pill.w / 4);
            let bar_w = (pill.w - 2 * inset).max(unzoomed.px(6).min(pill.w));
            let accent_rect = Rect::new(pill.x + (pill.w - bar_w) / 2, pill.bottom() - bar_h, bar_w, bar_h);
            ui_icons::rounded_box(&mut frame, accent_rect, bar_h as f32 * 0.5, Some(ui.accent), None);
        } else if is_hover {
            ui_icons::rounded_box(&mut frame, pill, radius, Some(ui.surface_hover), None);
        }
        frame.text(Rect::new(pill.x, pill.y + (pill.h - text_h) / 2, pill.w, text_h), name.clone(), text_style);
        tabs.push(hit_rect);
    }

    if let (Some(pb), Some(nb)) = (prev_btn, next_btn) {
        // Mask the right control cluster cleanly so scrolled tabs tuck behind it.
        let mask_x = (avail_right - unzoomed.px(1)).max(0);
        frame.fill(Rect::new(mask_x, top + unzoomed.px(1).max(1), (vp.width - mask_x).max(0), (strip_h - unzoomed.px(1).max(1)).max(0)), ui.bar_bg);
        frame.fill(Rect::new(mask_x, top + pad_y + unzoomed.px(3), unzoomed.px(1).max(1), (pill_h - unzoomed.px(6)).max(1)), ui.border);

        let can_left = tab_scroll > 0;
        let can_right = tab_scroll < max_scroll;
        let btn_r = unzoomed.px(6) as f32;
        for (rect, left, enabled) in [(pb, true, can_left), (nb, false, can_right)] {
            let fill = if enabled { Some(ui.surface) } else { Some(ui.bar_bg) };
            let border = Some((if enabled { ui.border_strong } else { ui.border }, stroke_w, Dash::Solid));
            ui_icons::rounded_box(&mut frame, rect, btn_r, fill, border);
            let fg = if enabled { ui.text } else { ui.text_muted };
            draw_chevron(&mut frame, rect, left, fg, stroke_w);
        }
    }

    (
        frame,
        TabStrip {
            tabs,
            strip_top: Some(top),
            prev_btn,
            next_btn,
            scroll_step,
            max_scroll,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{FixedMeasure, Size, Steps};

    struct ManyTabs {
        names: Vec<String>,
        active: usize,
    }

    impl Document for ManyTabs {
        fn kind(&self) -> &'static str {
            "many-tabs"
        }
        fn view(&mut self, vp: &Viewport, _m: &dyn Measure) -> Frame {
            Frame::new(Color::WHITE, Size { width: vp.width, height: vp.height }, Steps::for_viewport(vp))
        }
        fn tabs(&self) -> Vec<String> {
            self.names.clone()
        }
        fn active_tab(&self) -> usize {
            self.active
        }
        fn select_tab(&mut self, index: usize) -> bool {
            if index < self.names.len() {
                self.active = index;
                true
            } else {
                false
            }
        }
    }

    #[test]
    fn overflowing_tabs_show_scroll_buttons_and_auto_scroll_active_tab_into_view() {
        let mut doc = ManyTabs {
            names: (1..=18).map(|i| format!("Sheet_{i:02}")).collect(),
            active: 0,
        };
        let vp = Viewport::new(360, 240);
        let (_, strip0) = view_with_tabs(&mut doc, &vp, &FixedMeasure);
        let pb = strip0.prev_button().expect("prev button");
        let nb = strip0.next_button().expect("next button");
        assert!(strip0.tab_rect(0).is_some());
        assert!(strip0.tab_rect(17).is_none(), "last tab starts offscreen");
        assert!(!strip0.scroll_on_click(pb.x + 2, pb.y + 2), "at offset 0, < cannot scroll further left");
        assert!(strip0.scroll_on_click(nb.x + 2, nb.y + 2), "> scrolls tabs right");

        // Selecting the last tab auto-scrolls it cleanly into view.
        assert!(doc.select_tab(17));
        let (_, strip1) = view_with_tabs(&mut doc, &vp, &FixedMeasure);
        let last_r = strip1.tab_rect(17).expect("active last tab scrolled into view");
        assert!(last_r.right() <= pb.x, "active tab must not overlap < button: {last_r:?} vs {pb:?}");
        assert!(strip1.below(last_r.y), "below() works even when tab 0 is scrolled offscreen");
    }
}
