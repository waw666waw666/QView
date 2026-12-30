//! A Preview's state between window messages: the document on show, where the window is
//! looking, and what the last frame said about steps, extent and tabs. Platform-free.
//!
//! The Win32 window (`src/win/viewer.rs`) decodes its messages into the calls below, repaints
//! when they ask it to, and draws the [`Frame`] that [`Preview::paint`] returns. File I/O,
//! timing, debug records and the bench report stay in the window.

use crate::documents::select::{Kind, Selection, TextLayer};
use crate::documents::pin_button::PinButton;
use crate::documents::show_all::{self, ShowAllBar};
use crate::documents::toggle::ViewToggle;
use crate::documents::{
    outline::OutlineItem, set_hover_tab, view_with_tabs, Bitmap, Document, EditTarget, Frame,
    Measure, Nav, Rect, SearchHit, Size, SourceSpan, Steps, TabStrip, ViewMode, Viewport,
};

/// Which of the buttons drawn over the content the mouse is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Over {
    Nothing,
    Toggle,
    Pin,
    ShowAll(show_all::Hit),
}

/// What the window shows the mouse as over a point of the Preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Arrow,
    /// Pointing hand: a clickable row, tab, link, copy pill or collapsible header.
    Link,
    /// I-beam: a press here selects text.
    Text,
    /// Open hand: a drag from here moves the content.
    Hand,
    /// Closed hand: the content is being moved.
    Grab,
    /// Horizontal column resize divider (spreadsheets / CSV).
    ResizeEW,
}

/// A drag that moves the content with the mouse (see [`Preview::pan_press`]).
#[derive(Clone, Copy, Debug)]
struct Pan {
    /// Where the button went down, and the scroll position then.
    from: (i32, i32),
    scroll: (i32, i32),
    /// Past the drag threshold: the content follows the mouse from here on.
    moving: bool,
}

/// How far the mouse moves before a press becomes a pan, until the window says
/// (Windows' drag threshold).
const DRAG_SLOP: i32 = 4;

/// Which paint of the Preview this was (first, first after a swap, or any other), for
/// debug mode and the bench report. Shared with the debug log's paint events.
pub use crate::debug::PaintKind;

pub struct Preview {
    doc: Box<dyn Document>,
    /// Scroll position, zoom and scale; width/height are set by each paint.
    vp: Viewport,
    /// From the last frame, for navigation between paints.
    steps: Steps,
    extent: Size,
    /// From the last frame, for clicks on the sheet tabs.
    tabs: TabStrip,
    painted: bool,
    swapped: bool,
    /// The Preview selection (text or cells), see [`select`](crate::documents::select).
    selection: Selection,
    /// True once a non-empty text selection has been made (avoids reporting a bare click as a selection).
    text_selected: bool,
    /// The Fill / Fit toggle as last drawn (empty for documents without one).
    toggle: ViewToggle,
    /// The Pin button as last drawn (empty when there is none).
    pin_button: PinButton,
    /// Whether this window is pinned, or `None` for no Pin button (tests, bench runs).
    pin: Option<bool>,
    /// The "Show all" bar as last drawn (empty when the document shows everything).
    show_all: ShowAllBar,
    /// "Show all" was clicked on something costly: the bar asks before reading the rest.
    asking_all: bool,
    /// "Show all" was chosen: the window opens the file again with every part (see
    /// [`take_show_all`](Preview::take_show_all)).
    wants_all: bool,
    /// Which button the mouse is over, lit while it is.
    hover: Over,
    /// Which bottom sheet tab the mouse is hovering over.
    hover_tab: Option<usize>,
    /// The last press was on the toggle or the Pin button: a drag from there selects nothing.
    pressed_toggle: bool,
    /// A Fill/Fit choice the user made that the window has not saved yet.
    view_change: Option<(&'static str, ViewMode)>,
    /// The drag under way moves the content instead of selecting.
    pan: Option<Pan>,
    /// Pixels the mouse moves before a press becomes a pan.
    drag_slop: i32,
    /// Where the lines of text are in the window, for the viewport they were found in: a press
    /// on one selects, elsewhere on a page it pans. Found when first needed after a scroll.
    text_lines: Option<(Viewport, Vec<Rect>)>,
    /// Legacy black corner overlays (Pin / Fill-Fit). Modern QView chrome disables them.
    legacy_overlays: bool,
    /// Deferred vertical scroll target restored on the first real `paint()` (once viewport
    /// size and lazy document extent are known).
    pending_scroll_y: Option<i32>,
    /// Cached line-wrap state for the active text/code document (`true` by default).
    wrap_enabled: bool,
}

impl Preview {
    /// A Preview of `doc` at the top, zoom 1, before the window exists (size 0, scale 1).
    pub fn new(doc: Box<dyn Document>) -> Self {
        let vp = Viewport::new(0, 0);
        Preview {
            doc,
            vp,
            steps: Steps::for_viewport(&vp),
            extent: Size::default(),
            tabs: TabStrip::default(),
            painted: false,
            swapped: false,
            selection: Selection::None,
            text_selected: false,
            toggle: ViewToggle::default(),
            pin_button: PinButton::default(),
            pin: None,
            show_all: ShowAllBar::default(),
            asking_all: false,
            wants_all: false,
            hover: Over::Nothing,
            hover_tab: None,
            pressed_toggle: false,
            view_change: None,
            pan: None,
            drag_slop: DRAG_SLOP,
            text_lines: None,
            legacy_overlays: true,
            pending_scroll_y: None,
            wrap_enabled: true,
        }
    }

    /// Enable or disable legacy corner Fill/Fit and Pin overlays (QView custom chrome draws them in the topbar).
    pub fn set_legacy_overlays(&mut self, show: bool) {
        self.legacy_overlays = show;
    }

    pub fn extent(&self) -> Size {
        self.extent
    }

    pub fn steps(&self) -> Steps {
        self.steps
    }

    /// Schedules restoring vertical scroll position `y` on the next `paint()`, once viewport
    /// dimensions and lazy document layout extent are known.
    pub fn set_pending_scroll_y(&mut self, y: i32) {
        self.pending_scroll_y = (y > 0).then_some(y);
    }

    /// Jump vertical scroll directly to `y` (used by outline clicks and the 6px scrollbar).
    pub fn scroll_to_y(&mut self, y: i32) {
        self.pending_scroll_y = None;
        self.vp = self.vp.scrolled(self.vp.scroll_x, y).clamped(self.extent);
    }

    /// Jump horizontal scroll directly to `x` (used by the 6px horizontal scrollbar).
    pub fn scroll_to_x(&mut self, x: i32) {
        self.vp = self.vp.scrolled(x, self.vp.scroll_y).clamped(self.extent);
    }

    /// Smooth vertical pixel scroll (for high-resolution wheel and precision touchpad gestures).
    /// Returns true if the viewport scroll position changed.
    pub fn scroll_pixels_y(&mut self, dy: i32) -> bool {
        self.pending_scroll_y = None;
        if dy == 0 {
            return false;
        }
        let next = self.vp.scrolled(self.vp.scroll_x, self.vp.scroll_y.saturating_add(dy)).clamped(self.extent);
        std::mem::replace(&mut self.vp, next) != next
    }

    /// Smooth horizontal pixel scroll (for tilt wheel, Shift+wheel, and precision touchpad swipes).
    /// Returns true if the viewport scroll position changed.
    pub fn scroll_pixels_x(&mut self, dx: i32) -> bool {
        if dx == 0 || self.extent.width <= self.vp.width {
            return false;
        }
        let next = self.vp.scrolled(self.vp.scroll_x.saturating_add(dx), self.vp.scroll_y).clamped(self.extent);
        std::mem::replace(&mut self.vp, next) != next
    }

    /// Pops one level of drilled-in folder/archive subview, restoring its saved scroll position.
    pub fn go_back(&mut self) -> bool {
        let Some(back) = self.doc.go_back() else { return false };
        self.vp = back;
        self.pending_scroll_y = None;
        self.wrap_enabled = true;
        self.selection = Selection::None;
        self.text_selected = false;
        self.text_lines = None;
        true
    }

    /// Jumps back to breadcrumb `depth` (`0` = root listing, `1` = first nested subview, etc.).
    pub fn go_back_to(&mut self, depth: usize) -> bool {
        let Some(back) = self.doc.go_back_to(depth) else { return false };
        self.vp = back;
        self.pending_scroll_y = None;
        self.wrap_enabled = true;
        self.selection = Selection::None;
        self.text_selected = false;
        self.text_lines = None;
        true
    }

    /// True if the active document exposes a bottom tab strip (e.g. Excel workbook sheets).
    pub fn has_tabs(&self) -> bool {
        !self.doc.tabs().is_empty()
    }

    /// Number of bottom tabs in the active document.
    pub fn tab_count(&self) -> usize {
        self.doc.tabs().len()
    }

    /// True if document-local `y` sits on or below the bottom sheet tab strip.
    pub fn is_over_tabs(&self, y: i32) -> bool {
        self.tabs.below(y)
    }

    /// Routes mouse-wheel notches over an overflowing bottom sheet tab strip.
    pub fn scroll_tab_wheel(&self, y: i32, notches: i32) -> bool {
        self.tabs.scroll_wheel(y, notches)
    }

    /// Cycles to the next (`forward = true`) or previous sheet tab, wrapping around.
    /// Returns the newly active tab's name when the sheet switched.
    pub fn cycle_tab(&mut self, forward: bool) -> Option<String> {
        let tabs = self.doc.tabs();
        if tabs.len() < 2 {
            return None;
        }
        let cur = self.doc.active_tab();
        let next = if forward {
            (cur + 1) % tabs.len()
        } else {
            (cur + tabs.len() - 1) % tabs.len()
        };
        if next != cur && self.doc.select_tab(next) {
            self.vp = self.vp.scrolled(0, 0);
            self.pending_scroll_y = None;
            self.selection.clear();
            self.text_selected = false;
            self.text_lines = None;
            tabs.get(next).cloned()
        } else {
            None
        }
    }

    /// True when the user has a live text or cell selection ready to copy.
    pub fn has_selection(&self) -> bool {
        self.selection != Selection::None && (self.selection.cells().is_some() || self.text_selected)
    }

    /// True when the active selection is a grid cell range (Excel, CSV, SQLite).
    pub fn is_cell_selection(&self) -> bool {
        self.selection.cells().is_some()
    }

    /// Returns the currently displayed image pixels (BGRA) for clipboard bitmap copy (`Ctrl+C`).
    pub fn copy_image(&mut self) -> Option<Bitmap> {
        self.doc.copy_image()
    }

    /// Renders a high-resolution bitmap of the current page (e.g. PDF 2x) for "Copy page as image".
    pub fn copy_page_image(&mut self) -> Option<Bitmap> {
        self.doc.copy_page_image(&self.vp)
    }

    /// True if the active document supports in-place editing (Markdown or small plain text/config).
    pub fn supports_edit(&self) -> bool {
        self.doc.supports_edit()
    }

    /// True if the active document has unsaved in-memory edits.
    pub fn edit_dirty(&self) -> bool {
        self.doc.edit_dirty()
    }

    /// Resolves an editable block & caret index at document-viewport point `(x, y)`.
    pub fn edit_hit_at(&mut self, x: i32, y: i32, measure: &dyn Measure) -> Option<EditTarget> {
        if self.over_button(x, y) || self.tabs.below(y) {
            return None;
        }
        self.doc.edit_hit_at(&self.vp, measure, x, y)
    }

    /// Resolves the first visible editable block in the current viewport.
    pub fn edit_first_target(&mut self, measure: &dyn Measure) -> Option<EditTarget> {
        self.doc.edit_first_target(&self.vp, measure)
    }

    /// Applies edited text for `span`, recording an undo entry and re-parsing immediately.
    pub fn apply_edit_span(&mut self, span: &SourceSpan, new_inner: &str) -> bool {
        let changed = self.doc.apply_edit_span(span, new_inner);
        if changed {
            self.selection.clear();
            self.text_selected = false;
            self.text_lines = None;
        }
        changed
    }

    /// Document-level undo (`Ctrl+Z`).
    pub fn edit_undo(&mut self) -> bool {
        let changed = self.doc.edit_undo();
        if changed {
            self.selection.clear();
            self.text_selected = false;
            self.text_lines = None;
        }
        changed
    }

    /// Document-level redo (`Ctrl+Y`).
    pub fn edit_redo(&mut self) -> bool {
        let changed = self.doc.edit_redo();
        if changed {
            self.selection.clear();
            self.text_selected = false;
            self.text_lines = None;
        }
        changed
    }

    /// Serialized document bytes preserving original BOM & CRLF/LF for atomic disk save.
    pub fn edit_save_bytes(&self) -> Option<Vec<u8>> {
        self.doc.edit_save_bytes()
    }

    /// Marks the active document clean after Helper confirms atomic disk save.
    pub fn mark_edit_saved(&mut self) {
        self.doc.mark_edit_saved();
    }

    /// Discards unsaved in-memory edits and restores the last saved content.
    pub fn discard_edits(&mut self) -> bool {
        let changed = self.doc.discard_edits();
        if changed {
            self.selection.clear();
            self.text_selected = false;
            self.text_lines = None;
        }
        changed
    }

    /// Formats the currently selected spreadsheet/CSV cells as a Markdown table (`| A | B |...`).
    pub fn copy_markdown(&mut self) -> Option<String> {
        let sel = self.selection.cells()?;
        match self.doc.selectable() {
            crate::documents::Selectable::Cells(src) => crate::documents::grid::copy_markdown(src, &sel),
            _ => None,
        }
    }

    /// Toggles line wrapping (e.g. `Alt+Z` in text/code documents). Returns new wrap state if supported.
    pub fn toggle_wrap(&mut self) -> Option<bool> {
        let state = self.doc.toggle_wrap()?;
        self.wrap_enabled = state;
        self.selection.clear();
        self.text_selected = false;
        self.text_lines = None;
        self.vp = self.vp.scrolled(0, self.vp.scroll_y);
        Some(state)
    }

    /// Cached line-wrap state for the active text/code document (`true` by default).
    pub fn wrap_enabled(&self) -> bool {
        self.wrap_enabled
    }

    /// Resets tracked line-wrap state to default `true` after drilling into a fresh subview document.
    pub fn reset_wrap_state(&mut self) {
        self.wrap_enabled = true;
    }

    /// Encoding label for text/code documents (e.g. `"UTF-8"`, `"GBK / ANSI"`).
    pub fn encoding_label(&self) -> Option<&'static str> {
        self.doc.encoding_label()
    }

    /// Dual-mode HTML state: `Some(true)` = rendered web view, `Some(false)` = source code.
    pub fn html_rendered_mode(&self) -> Option<bool> {
        self.doc.html_rendered_mode()
    }

    /// Toggles an HTML document between rendered web view and syntax-highlighted source.
    pub fn toggle_html_mode(&mut self) -> bool {
        if !self.doc.toggle_html_mode() {
            return false;
        }
        self.pending_scroll_y = None;
        self.wrap_enabled = true;
        self.selection.clear();
        self.text_selected = false;
        self.text_lines = None;
        self.vp = self.vp.scrolled(0, 0);
        true
    }

    /// True if the active document is an audio or video media player.
    pub fn is_media(&self) -> bool {
        self.doc.is_media()
    }

    /// Short document-specific badge appended to topbar meta (e.g. `"3840×2160"`, `"44.1 kHz · 320 kbps"`).
    pub fn meta_badge(&self) -> Option<String> {
        self.doc.meta_badge()
    }

    /// Returns the viewport zoom multiplier that renders an image at true `1:1` native pixels.
    pub fn actual_size_zoom(&self) -> Option<f32> {
        self.doc.actual_size_zoom(&self.vp)
    }

    /// On-demand EXIF / image metadata pairs for the `I` info popover.
    pub fn exif_info(&mut self) -> Vec<(&'static str, String)> {
        self.doc.exif_info()
    }

    /// Toggles listing search-only row filtering (`"仅看匹配"`). Returns new state if supported.
    pub fn toggle_search_filter(&mut self) -> Option<bool> {
        self.doc.toggle_search_filter()
    }

    /// True while listing search-only row filtering is active.
    pub fn search_filter_active(&self) -> bool {
        self.doc.search_filter_active()
    }

    /// True if a click at document-local (`x`, `y`) hits an interactive control (overlay button,
    /// sheet tab, GIF/media control, link, or listing row).
    pub fn clickable_at(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        self.over_button(x, y)
            || self.tabs.hit(x, y).is_some()
            || self.tabs.hit_scroll(x, y).is_some()
            || self.doc.clickable_at(&self.vp, measure, x, y)
    }

    /// True if the active FileCard offers switching into the virtualized Hex viewer.
    pub fn force_hex_available(&self) -> bool {
        self.doc.force_hex_available()
    }

    /// True if the active document is currently the virtualized Hex binary viewer.
    pub fn is_hex(&self) -> bool {
        self.doc.kind() == "hex"
    }

    /// Runs an in-document search (`Ctrl+F`) at the current viewport.
    pub fn search(&mut self, query: &str, measure: &dyn Measure) -> Vec<SearchHit> {
        self.doc.search(query, &self.vp, measure)
    }

    /// Updates active search query and focused match highlight inside the document.
    pub fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        self.doc.set_search_highlight(query, active);
    }

    /// Document outline items (Markdown/DOCX headings or PDF bookmarks).
    pub fn outline(&self) -> Vec<OutlineItem> {
        self.doc.outline()
    }

    /// Computes the active outline entry for the current viewport from an already-fetched slice,
    /// avoiding redundant `Document::outline()` clones on every paint frame.
    pub fn active_outline_in(&self, items: &[OutlineItem]) -> Option<usize> {
        if items.is_empty() {
            return None;
        }
        if let Some(cur_page) = self.doc.page_at(&self.vp) {
            if items.iter().any(|it| it.page.is_some()) {
                let mut active = 0;
                for (i, it) in items.iter().enumerate() {
                    if it.page.is_some_and(|p| p <= cur_page) {
                        active = i;
                    }
                }
                return Some(active);
            }
        }
        let y = self.vp.scroll_y + 48;
        let mut active = 0;
        for (i, it) in items.iter().enumerate() {
            if it.target_y <= y {
                active = i;
            }
        }
        Some(active)
    }

    /// O(1) total page count for paged documents, if supported.
    pub fn page_count(&self) -> Option<usize> {
        self.doc.page_count()
    }

    /// Current vertical scroll ratio `[0.0, 1.0]` for preserving position across DOCX mode hot-swaps.
    pub fn scroll_ratio(&self) -> f64 {
        let max_y = (self.extent.height - self.vp.height).max(0);
        if max_y <= 0 {
            0.0
        } else {
            (self.vp.scroll_y as f64 / max_y as f64).clamp(0.0, 1.0)
        }
    }

    /// Windows' drag threshold in pixels: a press becomes a pan once the mouse moves further.
    pub fn set_drag_slop(&mut self, px: i32) {
        self.drag_slop = px.max(0);
    }

    pub fn document(&self) -> &dyn Document {
        self.doc.as_ref()
    }

    /// For the `--bench-scroll` script, which drives the document directly.
    pub fn document_mut(&mut self) -> &mut dyn Document {
        self.doc.as_mut()
    }

    pub fn viewport(&self) -> Viewport {
        self.vp
    }

    /// Shows another file, at the top and at its default fit (zoom 1). The window repaints.
    pub fn swap(&mut self, doc: Box<dyn Document>) {
        self.doc = doc;
        self.selection.clear();
        self.text_selected = false;
        self.pan = None;
        self.text_lines = None;
        self.asking_all = false;
        self.wants_all = false;
        self.pending_scroll_y = None;
        self.wrap_enabled = true;
        self.swapped = true;
        self.vp = self.vp.scrolled(0, 0).zoomed(1.0);
    }

    /// The same file again, changed on disk (a pinned window reloading). Keeps the scroll
    /// position and zoom; the next paint clamps them if the file got shorter. The window
    /// repaints.
    pub fn reload(&mut self, doc: Box<dyn Document>) {
        self.doc = doc;
        self.selection.clear();
        self.text_selected = false;
        self.pan = None;
        self.text_lines = None;
        self.asking_all = false;
        self.wants_all = false;
        self.pending_scroll_y = None;
        self.wrap_enabled = true;
    }

    /// True once, after "Show all" was chosen: the window opens the file again with every
    /// part (see [`ShownFile::show_all`](crate::shown::ShownFile::show_all)).
    pub fn take_show_all(&mut self) -> bool {
        std::mem::take(&mut self.wants_all)
    }

    /// A press on the "Show all" bar: the button reads the rest, or first asks when it may
    /// use more than [`show_all::ASK_OVER`]; "Cancel" puts the button back.
    fn press_show_all(&mut self, hit: show_all::Hit) {
        let Some(cost) = self.doc.show_all() else { return };
        match hit {
            show_all::Hit::ShowAll if self.asking_all || !cost.asks() => {
                self.asking_all = false;
                self.wants_all = true;
            }
            show_all::Hit::ShowAll => self.asking_all = true,
            show_all::Hit::Cancel => self.asking_all = false,
            show_all::Hit::Bar => {}
        }
    }

    /// Fill or Fit, from the settings, for the document just opened or swapped in. Not a
    /// choice to save. The window repaints.
    pub fn set_mode(&mut self, mode: ViewMode) {
        self.vp.mode = mode;
    }

    /// F, or a click on the toggle's other half: switches between Fill and Fit. True when the
    /// document has the toggle (the window repaints and saves [`take_view_change`](Self::take_view_change)).
    pub fn toggle_view(&mut self) -> bool {
        self.set_view(self.vp.mode.other())
    }

    /// Switches to `mode` at zoom 1, keeping the page at the top of the window in view.
    /// True when the view changed.
    fn set_view(&mut self, mode: ViewMode) -> bool {
        let Some(key) = self.doc.view_key() else { return false };
        if mode == self.vp.mode {
            return false;
        }
        let page = self.doc.page_at(&self.vp);
        self.vp = self.vp.zoomed(1.0);
        self.vp.mode = mode;
        let top = page.and_then(|p| self.doc.page_scroll(&self.vp, p)).unwrap_or(0);
        self.vp = self.vp.scrolled(0, top);
        self.pending_scroll_y = None;
        self.selection = Selection::None;
        self.text_selected = false;
        self.view_change = Some((key, mode));
        true
    }

    /// The Fill/Fit choice made since the last call, for the window to save (view key, mode).
    pub fn take_view_change(&mut self) -> Option<(&'static str, ViewMode)> {
        self.view_change.take()
    }

    /// True if window point (`x`, `y`) is on the Fill / Fit toggle (the window shows an arrow).
    pub fn over_toggle(&self, x: i32, y: i32) -> bool {
        self.toggle.hit(x, y).is_some()
    }

    /// Shows the Pin button, saying whether the window is pinned, or hides it (`None`).
    /// The window repaints.
    pub fn set_pinned(&mut self, pinned: Option<bool>) {
        self.pin = pinned;
    }

    /// True if window point (`x`, `y`) is on the Pin button: a press there pins or unpins the
    /// window (the window does that, see [`press`](Self::press)).
    pub fn over_pin(&self, x: i32, y: i32) -> bool {
        self.pin.is_some() && self.pin_button.hit(x, y)
    }

    /// True if window point (`x`, `y`) is on a button drawn over the content.
    fn over_button(&self, x: i32, y: i32) -> bool {
        self.over_toggle(x, y) || self.over_pin(x, y) || self.show_all.hit(x, y).is_some()
    }

    /// The mouse moved to (`x`, `y`) with no button down (or left the window: pass -1, -1).
    /// True when the toggle or the Pin button lights up or dims (the window repaints).
    pub fn hover(&mut self, x: i32, y: i32) -> bool {
        let over = if self.over_toggle(x, y) {
            Over::Toggle
        } else if self.over_pin(x, y) {
            Over::Pin
        } else if let Some(hit) = self.show_all.hit(x, y) {
            Over::ShowAll(hit)
        } else {
            Over::Nothing
        };
        std::mem::replace(&mut self.hover, over) != over
    }

    /// The mouse moved to (`x`, `y`) with no button down (or left the window: pass -1, -1).
    /// Updates overlay buttons, sheet tabs and interactive document rows/controls.
    pub fn hover_doc(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        let mut changed = self.hover(x, y);
        let tab = if x >= 0 && y >= 0 { self.tabs.hit(x, y) } else { None };
        if std::mem::replace(&mut self.hover_tab, tab) != tab {
            changed = true;
        }
        let doc_xy = if x >= 0 && y >= 0 && !self.over_button(x, y) && !self.tabs.below(y) {
            (x, y)
        } else {
            (-1, -1)
        };
        if self.doc.hover(&self.vp, measure, doc_xy.0, doc_xy.1) {
            changed = true;
        }
        changed
    }

    /// Updates pressed visual state on interactive document rows/buttons (`(-1, -1)` clears).
    pub fn press_visual(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        self.doc.press_visual(&self.vp, measure, x, y)
    }

    /// True if a plain left click at (`x`, `y`) should activate on mouse-up rather than mouse-down.
    pub fn click_on_release_at(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        if self.over_button(x, y) || self.tabs.hit(x, y).is_some() || self.tabs.below(y) {
            return false;
        }
        self.doc.click_on_release_at(&self.vp, measure, x, y)
    }

    /// Keyboard navigation inside interactive list documents (`-1` up, `+1` down, `0` open).
    pub fn list_key(&mut self, cmd: i32, measure: &dyn Measure) -> bool {
        let Some(next) = self.doc.list_key(&self.vp, measure, cmd) else { return false };
        self.pending_scroll_y = None;
        self.vp = next.clamped(self.extent);
        self.selection = Selection::None;
        self.text_selected = false;
        self.text_lines = None;
        true
    }

    /// The monitor's DPI scale changed (or is first known). The window repaints.
    pub fn set_scale(&mut self, scale: f32) {
        self.vp = self.vp.scaled(scale);
    }

    /// One key press or wheel notch, by the last frame's steps. In Fit, Page Up and Page Down
    /// go to the previous and next page instead. The window repaints.
    pub fn navigate(&mut self, nav: Nav) {
        self.pending_scroll_y = None;
        if self.vp.mode == ViewMode::Fit && matches!(nav, Nav::PageUp | Nav::PageDown) {
            if let Some(page) = self.doc.page_at(&self.vp) {
                let at = |p: usize| self.doc.page_scroll(&self.vp, p);
                let top = if nav == Nav::PageDown {
                    at(page + 1).unwrap_or(i32::MAX)
                } else {
                    match at(page) {
                        // Partway down a page (zoomed in): back to its top first.
                        Some(t) if self.vp.scroll_y > t + 1 => t,
                        _ => page.checked_sub(1).and_then(at).unwrap_or(0),
                    }
                };
                self.vp = self.vp.scrolled(self.vp.scroll_x, top).clamped(self.extent);
                return;
            }
        }
        self.vp = self.vp.navigate(nav, &self.steps, self.extent);
    }

    /// Ctrl+wheel: zoom around client point (`x`, `y`); the next paint clamps the scroll.
    /// The window repaints.
    pub fn zoom_wheel(&mut self, notches: i32, x: i32, y: i32) {
        self.vp = self.vp.zoom_wheel(notches, x, y);
    }

    /// Keyboard zoom (`Ctrl+=` / `Ctrl+-`): zooms around the center of the viewport.
    pub fn zoom_step(&mut self, notches: i32) {
        let (cx, cy) = (self.vp.width / 2, self.vp.height / 2);
        self.vp = self.vp.zoom_wheel(notches, cx, cy);
    }

    /// Keyboard zoom reset (`Ctrl+0`) or zoom pill click: restores 100% zoom around viewport center.
    /// Returns true if zoom changed.
    pub fn zoom_reset(&mut self) -> bool {
        self.set_zoom(1.0)
    }

    /// Sets viewport zoom to `zoom` (clamped to [`crate::documents::MIN_ZOOM`]..=[`crate::documents::MAX_ZOOM`])
    /// while keeping the viewport center anchored. Returns true if zoom changed.
    pub fn set_zoom(&mut self, zoom: f32) -> bool {
        let target = zoom.clamp(crate::documents::MIN_ZOOM, crate::documents::MAX_ZOOM);
        if (self.vp.zoom - target).abs() <= 0.001 {
            return false;
        }
        let (cx, cy) = (self.vp.width / 2, self.vp.height / 2);
        self.vp = self.vp.zoom_at(target, cx, cy);
        true
    }

    /// A click at client point (`x`, `y`). On a sheet tab other than the active one, switches
    /// to that sheet, scrolled to its top-left corner; off the tab strip, the document decides
    /// (an email's attachment name scrolls to that attachment). True when the window repaints.
    pub fn click(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        self.click_with(x, y, false, false, measure)
    }

    /// [`click`](Self::click) with Ctrl and/or Shift held.
    fn click_with(&mut self, x: i32, y: i32, ctrl: bool, shift: bool, measure: &dyn Measure) -> bool {
        if self.tabs.scroll_on_click(x, y) {
            return true;
        }
        match self.tabs.hit(x, y) {
            Some(i) if i != self.doc.active_tab() && self.doc.select_tab(i) => {
                self.vp = self.vp.scrolled(0, 0);
                self.pending_scroll_y = None;
                self.selection.clear();
                self.text_selected = false;
                true
            }
            Some(_) => false,
            None => match self.doc.click_with(&self.vp, measure, x, y, ctrl, shift) {
                Some(vp) => {
                    self.pending_scroll_y = None;
                    self.vp = vp;
                    true
                }
                None => false,
            },
        }
    }

    /// A mouse press at client point (`x`, `y`): a sheet tab or a link as in [`click`](Self::click),
    /// the start of a pan where [`pans_from`](Self::pans_from) (off the text of a page or picture
    /// bigger than the window), otherwise the start of a cell or text selection (`extend`: Shift
    /// held, so the selection grows to here). True when the window repaints.
    ///
    /// A press on the Pin button changes nothing here: the window checks
    /// [`over_pin`](Self::over_pin) first and pins or unpins itself.
    pub fn press(&mut self, x: i32, y: i32, extend: bool, measure: &dyn Measure) -> bool {
        self.pressed_toggle = false;
        if self.over_pin(x, y) {
            self.pressed_toggle = true;
            return false;
        }
        if let Some(mode) = self.toggle.hit(x, y) {
            self.pressed_toggle = true;
            self.set_view(mode);
            return true;
        }
        if let Some(hit) = self.show_all.hit(x, y) {
            self.pressed_toggle = true;
            self.press_show_all(hit);
            return true;
        }
        if self.tabs.hit(x, y).is_some() || self.tabs.below(y) {
            return self.click(x, y, measure);
        }
        if self.click_with(x, y, false, extend, measure) {
            self.selection.clear();
            self.text_selected = false;
            return true;
        }
        if !extend && self.pans_from(x, y, measure) {
            self.pan_press(x, y);
            let had = self.selection != Selection::None;
            self.selection.clear();
            self.text_selected = false;
            return had;
        }
        let changed = self.selection.press(self.doc.as_mut(), &self.vp, x, y, extend, measure);
        if !extend {
            self.text_selected = false;
        } else if changed && self.selection.cells().is_none() && self.selection != Selection::None {
            self.text_selected = true;
        }
        changed
    }

    /// A middle-button press at client point (`x`, `y`), or a left press where
    /// [`pans_from`](Self::pans_from): the drag that follows moves the content with the mouse,
    /// once it is past the drag threshold. Ends with [`release`](Self::release).
    pub fn pan_press(&mut self, x: i32, y: i32) {
        self.pressed_toggle = false;
        self.pan = Some(Pan { from: (x, y), scroll: (self.vp.scroll_x, self.vp.scroll_y), moving: false });
    }

    /// Ctrl+press at (`x`, `y`): the drag that follows moves the content, over text and cells
    /// too. On the Fill / Fit toggle it is a plain press instead. True when the window repaints.
    pub fn ctrl_press(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        if self.over_button(x, y) {
            return self.press(x, y, false, measure);
        }
        // A row of an archive's listing: Ctrl+click picks it.
        if self.doc.clickable_at(&self.vp, measure, x, y) {
            return self.click_with(x, y, true, false, measure);
        }
        self.pan_press(x, y);
        false
    }

    /// The button went up (or the window lost the mouse): ends a pan or document-internal drag.
    pub fn release(&mut self) {
        self.pan = None;
        self.doc.release_drag();
    }

    /// True while a press is moving the content, not selecting (the window does not scroll at
    /// the edges then).
    pub fn panning(&self) -> bool {
        self.pan.is_some()
    }

    /// True while the active document owns an in-progress pointer drag (e.g. grid column divider resize).
    pub fn dragging_internal(&self) -> bool {
        self.doc.is_dragging()
    }

    /// True if a left press at (`x`, `y`) would move the content: on a page or picture (the
    /// documents with Fill / Fit) bigger than the window, and not on a line of text.
    pub fn pans_from(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        self.doc.view_key().is_some()
            && self.can_pan()
            && !self.over_button(x, y)
            && !self.on_text(x, y, measure)
    }

    /// The content is bigger than the window, one way or the other.
    fn can_pan(&self) -> bool {
        self.extent.width > self.vp.width || self.extent.height > self.vp.height
    }

    /// True if window point (`x`, `y`) is on a line of selectable text.
    fn on_text(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        if self.doc.selectable().kind() != Kind::Text {
            return false;
        }
        let vp = Viewport { cells: None, ..self.vp };
        if self.text_lines.as_ref().is_none_or(|(at, _)| *at != vp) {
            let tvp = vp.text();
            let frame = self.doc.view(&tvp, measure);
            let lines = TextLayer::new(&frame, &tvp, measure).line_boxes();
            self.text_lines = Some((vp, lines));
        }
        let pad = self.vp.px(4);
        let lines = self.text_lines.as_ref().map(|(_, l)| l.as_slice()).unwrap_or_default();
        lines.iter().any(|r| r.x - pad <= x && x < r.right() + pad && r.y <= y && y < r.bottom())
    }

    /// What the mouse looks like at window point (`x`, `y`), `ctrl` held or not.
    pub fn pointer(&mut self, x: i32, y: i32, ctrl: bool, measure: &dyn Measure) -> Pointer {
        if self.pan.is_some() {
            Pointer::Grab
        } else if self.doc.is_dragging() {
            Pointer::ResizeEW
        } else if self.over_button(x, y) {
            Pointer::Arrow
        } else if !self.tabs.below(y) && self.doc.resize_cursor_at(&self.vp, x, y) {
            Pointer::ResizeEW
        } else if self.tabs.hit(x, y).is_some() || self.tabs.hit_scroll(x, y).is_some() || self.doc.clickable_at(&self.vp, measure, x, y) {
            Pointer::Link
        } else if ctrl && self.can_pan() {
            Pointer::Hand
        } else if self.pans_from(x, y, measure) {
            Pointer::Hand
        } else if self.selects() == Kind::Text {
            Pointer::Text
        } else {
            Pointer::Arrow
        }
    }

    /// The mouse at (`x`, `y`) during a pan: the content follows it. True when it moved.
    fn pan_to(&mut self, x: i32, y: i32) -> bool {
        let Some(pan) = self.pan.as_mut() else { return false };
        let (dx, dy) = (x - pan.from.0, y - pan.from.1);
        if !pan.moving && dx.abs() <= self.drag_slop && dy.abs() <= self.drag_slop {
            return false;
        }
        pan.moving = true;
        self.pending_scroll_y = None;
        let (sx, sy) = (pan.scroll.0.saturating_sub(dx), pan.scroll.1.saturating_sub(dy));
        let next = self.vp.scrolled(sx, sy).clamped(self.extent);
        std::mem::replace(&mut self.vp, next) != next
    }

    /// The mouse moved to client point (`x`, `y`) with the button down, maybe outside the
    /// window: during a pan the content follows it; otherwise the selection does, kept inside
    /// the window and above the tab strip. True when the window repaints.
    pub fn drag(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        if self.pan.is_some() {
            return self.pan_to(x, y);
        }
        if self.pressed_toggle {
            return false;
        }
        // A drag the document took (a media preview's volume slider).
        if self.doc.drag(&self.vp, x, y) {
            return true;
        }
        let bottom = match self.tabs.tab_rect(0).or_else(|| self.tabs.tab_rect(self.doc.active_tab())) {
            Some(r) => r.y.min(self.vp.height),
            None => self.vp.height,
        };
        let changed = self.selection.drag(self.doc.as_mut(), &self.vp, x, y, bottom, measure);
        if changed && self.selection.cells().is_none() && self.selection != Selection::None {
            self.text_selected = true;
        }
        changed
    }

    /// A volume the user set on the document since the last call (see
    /// [`Document::take_volume`]), for the window to save.
    pub fn take_volume(&mut self) -> Option<u8> {
        self.doc.take_volume()
    }

    /// A double-click at client point (`x`, `y`): selects the word there. True when the window
    /// repaints.
    pub fn double_click(&mut self, x: i32, y: i32, measure: &dyn Measure) -> bool {
        // The second click of a quick double-click on the toggle.
        if let Some(mode) = self.toggle.hit(x, y) {
            return self.set_view(mode);
        }
        // The second click of a quick double-click on Pin or Show all does nothing more.
        if self.over_pin(x, y) || self.show_all.hit(x, y).is_some() {
            return false;
        }
        if !self.tabs.below(y) && self.doc.double_click_special(&self.vp, measure, x, y) {
            self.selection.clear();
            self.text_selected = false;
            return true;
        }
        let changed = self.selection.double_click(self.doc.as_mut(), &self.vp, x, y, measure);
        if changed {
            self.text_selected = true;
        }
        changed
    }

    /// Ctrl+A. True when the window repaints.
    pub fn select_all(&mut self) -> bool {
        let changed = self.selection.select_all(self.doc.as_mut(), &self.vp);
        if self.selection.cells().is_none() && self.selection != Selection::None {
            self.text_selected = true;
        }
        changed
    }

    /// Ctrl+C: the selected cells or text, or `None` if nothing is selected.
    pub fn copy(&mut self, measure: &dyn Measure) -> Option<String> {
        self.selection.copy(self.doc.as_mut(), &self.vp, measure)
    }

    /// What the document lets the user select: the window shows an I-beam over text, and a
    /// drag past its edge scrolls text or cells.
    pub fn selects(&mut self) -> Kind {
        self.doc.selectable().kind()
    }

    /// Scrolls by `dy` pixels, kept inside the content: a drag past the window's edge.
    /// The window repaints.
    pub fn scroll_by(&mut self, dy: i32) {
        if self.pressed_toggle {
            return;
        }
        self.pending_scroll_y = None;
        self.vp = self.vp.scrolled(self.vp.scroll_x, self.vp.scroll_y.saturating_add(dy)).clamped(self.extent);
    }

    /// The frame to draw in a `width` x `height` client area. Keeps the scroll position inside
    /// the content (e.g. after a resize): when the first answer says it is out of range, the
    /// document is asked again at the clamped position, so it is viewed once or twice.
    pub fn paint(&mut self, width: i32, height: i32, measure: &dyn Measure) -> (Frame, PaintKind) {
        self.vp.width = width;
        self.vp.height = height;
        if width > 1 && height > 1 {
            if let Some(want_y) = self.pending_scroll_y.take() {
                // Apply restored reading position before the first `doc.view()` so lazy-layout
                // documents (FlowDocument, TextDocument) lay out down to `want_y + height`,
                // then clamp and re-view once if the file shrank since last visit.
                self.vp = self.vp.scrolled(self.vp.scroll_x, want_y);
            }
        }
        crate::documents::page_stack::set_show_label(self.legacy_overlays);
        crate::documents::listing::set_show_back_button(self.legacy_overlays);
        set_hover_tab(self.hover_tab);
        let cells = self.selection.cells();
        let (mut frame, mut tabs) = view_with_tabs(self.doc.as_mut(), &Viewport { cells, ..self.vp }, measure);
        let clamped = self.vp.clamped(frame.extent);
        if clamped != self.vp {
            self.vp = clamped;
            (frame, tabs) = view_with_tabs(self.doc.as_mut(), &Viewport { cells, ..self.vp }, measure);
        }
        self.tabs = tabs;
        frame.marks = self.selection.marks(self.doc.as_mut(), &self.vp, measure);
        if self.selection == Selection::None {
            self.text_selected = false;
        } else if !frame.marks.is_empty() {
            self.text_selected = true;
        }
        self.steps = frame.steps;
        self.extent = frame.extent;
        if self.legacy_overlays {
            self.toggle = match self.doc.view_key() {
                Some(_) => ViewToggle::place(&self.vp),
                None => ViewToggle::default(),
            };
            self.toggle.draw(&mut frame, &self.vp, self.vp.mode, self.hover == Over::Toggle);
            self.pin_button = match self.pin {
                Some(_) => PinButton::place(&self.vp, self.toggle.left()),
                None => PinButton::default(),
            };
        } else {
            self.toggle = ViewToggle::default();
            self.pin_button = PinButton::default();
        }
        self.show_all = match self.doc.show_all() {
            Some(cost) => {
                // Above a workbook's sheet tabs.
                let bottom = self.tabs.tab_rect(0).map_or(self.vp.height, |r| r.y.min(self.vp.height));
                let hover = match self.hover {
                    Over::ShowAll(hit) => Some(hit),
                    _ => None,
                };
                ShowAllBar::draw(&mut frame, &self.vp, bottom, cost, self.asking_all, hover, measure)
            }
            None => ShowAllBar::default(),
        };
        if self.legacy_overlays {
            // Drawn last, so its hint lies over the toggle too.
            self.pin_button.draw(&mut frame, &self.vp, self.pin == Some(true), self.hover == Over::Pin, measure);
        }
        let kind = if !self.painted {
            PaintKind::First
        } else if self.swapped {
            PaintKind::AfterSwap
        } else {
            PaintKind::Repeat
        };
        self.painted = true;
        self.swapped = false;
        (frame, kind)
    }
}
