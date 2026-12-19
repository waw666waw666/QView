//! The tab strip along the bottom of the window, for documents with [`tabs`](Document::tabs)
//! (a workbook's sheets). The window calls [`view_with_tabs`] instead of
//! [`Document::view`] and hit-tests clicks with the returned [`TabStrip`].

use std::cell::Cell;

use super::{theme, ui_icons, Align, Dash, Document, Frame, Measure, Rect, TextStyle, Viewport};

thread_local! {
    static HOVER_TAB: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Sets the hovered tab index for the current paint (`None` when not hovering any tab).
pub fn set_hover_tab(tab: Option<usize>) {
    HOVER_TAB.with(|c| c.set(tab));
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
}

impl TabStrip {
    /// The tab under window point (`x`, `y`), if any.
    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        self.tabs.iter().position(|r| x >= r.x && x < r.right() && y >= r.y && y < r.bottom())
    }

    /// True if window row `y` is on the strip (or below it), outside the content.
    pub fn below(&self, y: i32) -> bool {
        self.tabs.first().is_some_and(|r| y >= r.y)
    }

    /// Where tab `index` was drawn; `None` if the document has no such tab or it is off-screen.
    pub fn tab_rect(&self, index: usize) -> Option<Rect> {
        self.tabs.get(index).copied().filter(|r| r.w > 0)
    }
}

/// The document's frame for `vp` with its tab strip along the bottom. The content is laid
/// out in the space above the strip, and the extent grows by the strip's height so the last
/// row can scroll into view. Documents without tabs get exactly [`Document::view`].
pub fn view_with_tabs(doc: &mut dyn Document, vp: &Viewport, measure: &dyn Measure) -> (Frame, TabStrip) {
    let names = doc.tabs();
    if names.is_empty() {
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
    let mut x = unzoomed.px(8);
    let mut tabs = Vec::with_capacity(names.len());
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
        // Tabs past the right edge are not drawn and cannot be clicked.
        if x >= vp.width {
            tabs.push(Rect::new(x, top, 0, strip_h));
            continue;
        }
        let hit_rect = Rect::new(x, top, w, strip_h);
        let pill = Rect::new(x, top + pad_y, w, (strip_h - 2 * pad_y).max(1));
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
        x += w + gap_x;
    }
    (frame, TabStrip { tabs })
}
