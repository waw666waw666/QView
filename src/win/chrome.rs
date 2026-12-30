//! QView modern Win32 UI chrome: 44px custom borderless-caption topbar, configurable
//! toolbar placements (`TopLeft`, `TopRight`, `LeftRail`, `BottomCenter`), resizable
//! left/right outline sidebar, 6px transparent-track rounded scrollbar, corner settings
//! trigger, `···` overflow menu, 220ms themed tooltip, top-center toast pill, and 2px
//! DOCX conversion progress bar.
//!
//! Pure display-list builder (`Frame`) painted through `paint::paint_composite` with zero
//! retained backbuffers and zero WebView2/Direct2D dependencies.

use std::sync::Arc;

use qlite::{
    documents::{
        file_icons::{self, FileIconKind},
        outline::OutlineItem,
        theme::{self, UiColors},
        ui_icons::{self, UiIcon},
        Align, Bitmap, Color, Dash, Family, Frame, Item, Measure, Pen, Rect, Seg, Size, Steps, TextStyle, Vector,
        ViewMode,
    },
    host_frame::mix,
    settings::{SettingsPos, TocSide, ToolbarPos, UiSettings, TOC_WIDTH_MAX, TOC_WIDTH_MIN},
};

/// Mouse cursor requested by the chrome layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    Default,
    Pointer,
    ResizeEW,
}

/// Interactive region tracked for hover highlighting and tooltips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitZone {
    SysBtn(usize),
    Brick(String),
    BackBtn,
    PrevSibling,
    NextSibling,
    Breadcrumb(usize),
    MoreBtn,
    SettingsBtn,
    MoreItem(usize),
    ContextItem(usize),
    TocItem(usize),
    TocResizer,
    Scrollbar,
    HScrollbar,
    PagePill,
    ZoomPill,
    SearchInput,
    SearchFilter,
    SearchPrev,
    SearchNext,
    SearchClose,
    ExifClose,
    HelpClose,
    EditToggle,
    SaveBtn,
    DoneEditBtn,
    OcrBtn,
    OcrCopyAll,
    OcrClose,
    PromptPrimary,
    PromptSecondary,
    PromptCancel,
}

/// Action returned by `ChromeState` mouse interactions for `viewer.rs` to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChromeAction {
    Minimize,
    ToggleMaximize,
    Close,
    GoBack,
    GoBackTo(usize),
    PrevSibling,
    NextSibling,
    Brick(String),
    OpenSettings,
    JumpOutline(usize),
    ResizeToc(i32),
    ScrollToY(i32),
    ScrollToX(i32),
    ToggleMoreMenu,
    ResetZoom,
    TogglePageJump,
    FocusSearch,
    ToggleSearchFilter,
    SearchPrev,
    SearchNext,
    CloseSearch,
    ToggleExifInfo,
    ToggleHelpOverlay,
    CopySelection,
    CopyMarkdownTable,
    CopyImage,
    CopyPdfPageImage,
    CopyFilePath,
    OpenSearch,
    ToggleWrap,
    ToggleHtmlMode,
    ToggleHexMode,
    ToggleEdit,
    SaveDoc,
    DoneEdit,
    RunOcr,
    CopyOcrText,
    PromptPrimary,
    PromptSecondary,
    PromptCancel,
    None,
}

/// Read-only snapshot of document and window state passed into [`ChromeState::build`].
pub struct ChromeContext<'a> {
    pub client_w: i32,
    pub client_h: i32,
    pub scale: f32,
    pub ui_cfg: &'a UiSettings,
    pub title: &'a str,
    pub meta: &'a str,
    pub file_icon: FileIconKind,
    pub doc_kind: &'a str,
    pub subview_trail: Vec<String>,
    pub view_key: Option<&'static str>,
    pub view_mode: ViewMode,
    pub pinned: bool,
    pub maximized: bool,
    pub extent: Size,
    pub scroll_x: i32,
    pub scroll_y: i32,
    pub zoom: f32,
    pub actual_size_zoom: Option<f32>,
    pub has_tabs: bool,
    pub has_selection: bool,
    pub in_archive_subview: bool,
    pub outline: &'a [OutlineItem],
    pub active_outline: Option<usize>,
    pub page_info: Option<(usize, usize)>,
    pub page_jump_input: Option<&'a str>,
    pub search_open: bool,
    pub search_focused: bool,
    pub search_select_all: bool,
    pub search_query: &'a str,
    pub ime_comp: &'a str,
    pub search_match: Option<(usize, usize)>,
    pub can_filter_search: bool,
    pub search_filter_active: bool,
    pub docx_exact_mode: Option<bool>,
    pub docx_upgrading: bool,
    pub html_rendered_mode: Option<bool>,
    pub is_hex: bool,
    pub can_toggle_hex: bool,
    pub md_filter_ai: Option<bool>,
    pub image_checker: bool,
    pub default_app: Option<&'a str>,
    pub now_ticks: u32,
    pub supports_edit: bool,
    pub edit_mode: bool,
    pub edit_dirty: bool,
    pub can_ocr: bool,
    pub ocr_running: bool,
    pub is_grid_selection: bool,
    pub inline_edit_frame: Option<Rect>,
}

struct PromptState {
    title: String,
    subtitle: String,
    primary: &'static str,
    secondary: &'static str,
    cancel: &'static str,
}

#[derive(Clone)]
struct BrickSpec {
    id: String,
    icon: UiIcon,
    label: String,
    tip_title: String,
    tip_key: String,
    active: bool,
}

/// Persistent interactive state and cached hit rectangles for the QView window chrome.
pub struct ChromeState {
    hover_hit: Option<HitZone>,
    pressed_hit: Option<HitZone>,
    more_open: bool,
    toc_width: i32,
    toc_scroll: i32,
    toc_max_scroll: i32,
    toc_resizing: bool,
    toc_resize_start_x: i32,
    toc_resize_start_w: i32,
    toc_side: TocSide,
    scroll_dragging: bool,
    scroll_drag_offset: i32,
    hscroll_dragging: bool,
    hscroll_drag_offset: i32,
    hover_top: bool,
    hover_bottom: bool,
    img_auto_hide: bool,
    ocr_running_cached: bool,
    scale: f32,
    client_w: i32,
    client_h: i32,
    tooltip: Option<(String, String, Rect)>,
    tooltip_ready: bool,
    toast: Option<String>,
    flash_until_ticks: u32,
    context_menu_pos: Option<(i32, i32)>,
    // Cached hit rectangles refreshed on every `build(...)` pass.
    doc_rect: Rect,
    topbar_rect: Rect,
    rail_rect: Option<Rect>,
    dock_rect: Option<Rect>,
    bottom_dock_rect: Option<Rect>,
    toc_rect: Rect,
    toc_resizer_rect: Rect,
    scrollbar_track: Rect,
    scrollbar_thumb: Rect,
    hscrollbar_track: Rect,
    hscrollbar_thumb: Rect,
    page_pill_rect: Rect,
    zoom_pill_rect: Rect,
    search_rect: Option<Rect>,
    search_input_rect: Rect,
    search_filter_rect: Rect,
    search_prev_rect: Rect,
    search_next_rect: Rect,
    search_close_rect: Rect,
    search_ime_anchor: Option<(i32, i32)>,
    exif_open: bool,
    exif_rows: Vec<(String, String)>,
    exif_card_rect: Option<Rect>,
    exif_close_rect: Rect,
    help_open: bool,
    help_scroll: i32,
    help_max_scroll: i32,
    help_card_rect: Option<Rect>,
    help_close_rect: Rect,
    ocr_open: bool,
    ocr_text: String,
    ocr_scroll: i32,
    ocr_max_scroll: i32,
    ocr_wrap_cache: Option<(String, i32, i32, Vec<String>)>,
    ocr_wrap_capped: bool,
    ocr_card_rect: Option<Rect>,
    ocr_copy_rect: Rect,
    ocr_close_rect: Rect,
    prompt: Option<PromptState>,
    prompt_card_rect: Option<Rect>,
    prompt_btn_rects: [Rect; 3],
    buttons: Vec<(Rect, HitZone, String, String)>,
    breadcrumb_hits: Vec<(Rect, usize)>,
    more_items: Vec<(Rect, ChromeAction)>,
    context_menu_items: Vec<(Rect, ChromeAction, bool)>,
    toc_items: Vec<(Rect, usize, Option<String>)>,
    sys_btns: [(Rect, ChromeAction); 3],
    settings_rect: Option<Rect>,
    more_popup_rect: Option<Rect>,
    context_menu_rect: Option<Rect>,
}

impl ChromeState {
    pub fn new(toc_width: i32) -> Self {
        ChromeState {
            hover_hit: None,
            pressed_hit: None,
            more_open: false,
            toc_width: toc_width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX),
            toc_scroll: 0,
            toc_max_scroll: 0,
            toc_resizing: false,
            toc_resize_start_x: 0,
            toc_resize_start_w: toc_width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX),
            toc_side: TocSide::Left,
            scroll_dragging: false,
            scroll_drag_offset: 0,
            hscroll_dragging: false,
            hscroll_drag_offset: 0,
            hover_top: false,
            hover_bottom: false,
            img_auto_hide: false,
            ocr_running_cached: false,
            scale: 1.0,
            client_w: 0,
            client_h: 0,
            tooltip: None,
            tooltip_ready: false,
            toast: None,
            flash_until_ticks: 0,
            context_menu_pos: None,
            doc_rect: Rect::default(),
            topbar_rect: Rect::default(),
            rail_rect: None,
            dock_rect: None,
            bottom_dock_rect: None,
            toc_rect: Rect::default(),
            toc_resizer_rect: Rect::default(),
            scrollbar_track: Rect::default(),
            scrollbar_thumb: Rect::default(),
            hscrollbar_track: Rect::default(),
            hscrollbar_thumb: Rect::default(),
            page_pill_rect: Rect::default(),
            zoom_pill_rect: Rect::default(),
            search_rect: None,
            search_input_rect: Rect::default(),
            search_filter_rect: Rect::default(),
            search_prev_rect: Rect::default(),
            search_next_rect: Rect::default(),
            search_close_rect: Rect::default(),
            search_ime_anchor: None,
            exif_open: false,
            exif_rows: Vec::new(),
            exif_card_rect: None,
            exif_close_rect: Rect::default(),
            help_open: false,
            help_scroll: 0,
            help_max_scroll: 0,
            help_card_rect: None,
            help_close_rect: Rect::default(),
            ocr_open: false,
            ocr_text: String::new(),
            ocr_scroll: 0,
            ocr_max_scroll: 0,
            ocr_wrap_cache: None,
            ocr_wrap_capped: false,
            ocr_card_rect: None,
            ocr_copy_rect: Rect::default(),
            ocr_close_rect: Rect::default(),
            prompt: None,
            prompt_card_rect: None,
            prompt_btn_rects: [Rect::default(); 3],
            buttons: Vec::new(),
            breadcrumb_hits: Vec::new(),
            more_items: Vec::new(),
            context_menu_items: Vec::new(),
            toc_items: Vec::new(),
            sys_btns: [
                (Rect::default(), ChromeAction::Minimize),
                (Rect::default(), ChromeAction::ToggleMaximize),
                (Rect::default(), ChromeAction::Close),
            ],
            settings_rect: None,
            more_popup_rect: None,
            context_menu_rect: None,
        }
    }

    pub fn set_toc_width(&mut self, width: i32) {
        self.toc_width = width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX);
    }

    pub fn doc_rect(&self) -> Rect {
        self.doc_rect
    }

    pub fn is_more_open(&self) -> bool {
        self.more_open
    }

    pub fn close_more_menu(&mut self) -> bool {
        if self.more_open {
            self.more_open = false;
            true
        } else {
            false
        }
    }

    pub fn open_context_menu(&mut self, x: i32, y: i32) {
        self.more_open = false;
        self.close_ocr();
        self.tooltip = None;
        self.tooltip_ready = false;
        self.pressed_hit = None;
        self.context_menu_pos = Some((x, y));
    }

    pub fn is_context_menu_open(&self) -> bool {
        self.context_menu_pos.is_some()
    }

    pub fn close_context_menu(&mut self) -> bool {
        if self.context_menu_pos.take().is_some() {
            self.context_menu_rect = None;
            self.context_menu_items.clear();
            true
        } else {
            false
        }
    }

    pub fn is_over_search(&self, x: i32, y: i32) -> bool {
        self.search_rect.is_some_and(|r| contains(r, x, y))
    }

    pub fn search_ime_anchor(&self) -> Option<(i32, i32)> {
        self.search_ime_anchor
    }

    pub fn is_exif_open(&self) -> bool {
        self.exif_open
    }

    pub fn open_exif(&mut self, rows: Vec<(&'static str, String)>) {
        self.more_open = false;
        self.context_menu_pos = None;
        self.context_menu_rect = None;
        self.context_menu_items.clear();
        self.close_help();
        self.close_ocr();
        self.tooltip = None;
        self.tooltip_ready = false;
        self.pressed_hit = None;
        self.exif_rows = rows.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        self.exif_open = true;
    }

    pub fn close_exif(&mut self) -> bool {
        if self.exif_open {
            self.exif_open = false;
            self.exif_card_rect = None;
            self.exif_close_rect = Rect::default();
            true
        } else {
            false
        }
    }

    pub fn is_help_open(&self) -> bool {
        self.help_open
    }

    pub fn toggle_help(&mut self) -> bool {
        if self.help_open {
            self.close_help();
            false
        } else {
            self.more_open = false;
            self.context_menu_pos = None;
            self.context_menu_rect = None;
            self.context_menu_items.clear();
            self.close_exif();
            self.close_ocr();
            self.tooltip = None;
            self.tooltip_ready = false;
            self.pressed_hit = None;
            self.help_scroll = 0;
            self.help_max_scroll = 0;
            self.help_open = true;
            true
        }
    }

    pub fn close_help(&mut self) -> bool {
        if self.help_open {
            self.help_open = false;
            self.help_scroll = 0;
            self.help_max_scroll = 0;
            self.help_card_rect = None;
            self.help_close_rect = Rect::default();
            true
        } else {
            false
        }
    }

    pub fn is_ocr_open(&self) -> bool {
        self.ocr_open
    }

    pub fn ocr_text(&self) -> &str {
        &self.ocr_text
    }

    pub fn open_ocr(&mut self, text: String) {
        self.more_open = false;
        self.context_menu_pos = None;
        self.context_menu_rect = None;
        self.context_menu_items.clear();
        self.close_exif();
        self.close_help();
        self.tooltip = None;
        self.tooltip_ready = false;
        self.pressed_hit = None;
        self.ocr_text = text;
        self.ocr_scroll = 0;
        self.ocr_max_scroll = 0;
        self.ocr_wrap_cache = None;
        self.ocr_wrap_capped = false;
        self.ocr_open = true;
    }

    pub fn close_ocr(&mut self) -> bool {
        if self.ocr_open {
            self.ocr_open = false;
            self.ocr_scroll = 0;
            self.ocr_max_scroll = 0;
            self.ocr_wrap_cache = None;
            self.ocr_wrap_capped = false;
            self.ocr_card_rect = None;
            self.ocr_copy_rect = Rect::default();
            self.ocr_close_rect = Rect::default();
            true
        } else {
            false
        }
    }

    pub fn is_prompt_open(&self) -> bool {
        self.prompt.is_some()
    }

    pub fn open_prompt(
        &mut self,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        primary: &'static str,
        secondary: &'static str,
        cancel: &'static str,
    ) {
        self.more_open = false;
        self.context_menu_pos = None;
        self.close_exif();
        self.close_help();
        self.close_ocr();
        self.tooltip = None;
        self.tooltip_ready = false;
        self.pressed_hit = None;
        self.prompt = Some(PromptState {
            title: title.into(),
            subtitle: subtitle.into(),
            primary,
            secondary,
            cancel,
        });
    }

    pub fn close_prompt(&mut self) -> bool {
        if self.prompt.take().is_some() {
            self.prompt_card_rect = None;
            self.prompt_btn_rects = [Rect::default(); 3];
            true
        } else {
            false
        }
    }

    /// Dismisses transient popups (overflow menu, context menu, tooltips, hover/press) on DPI change.
    pub fn dismiss_popups(&mut self) {
        self.more_open = false;
        self.more_popup_rect = None;
        self.more_items.clear();
        self.context_menu_pos = None;
        self.context_menu_rect = None;
        self.context_menu_items.clear();
        self.tooltip = None;
        self.tooltip_ready = false;
        self.hover_hit = None;
        self.pressed_hit = None;
    }

    pub fn is_over_page_pill(&self, x: i32, y: i32) -> bool {
        contains(self.page_pill_rect, x, y)
    }

    pub fn is_over_toc(&self, x: i32, y: i32) -> bool {
        contains(self.toc_rect, x, y)
    }

    pub fn scroll_toc_pixels(&mut self, dy: i32) -> bool {
        if self.toc_max_scroll > 0 && dy != 0 {
            let next = (self.toc_scroll + dy).clamp(0, self.toc_max_scroll);
            if next != self.toc_scroll {
                self.toc_scroll = next;
                return true;
            }
        }
        false
    }

    pub fn scroll_help_pixels(&mut self, dy: i32) -> bool {
        if self.help_open && self.help_max_scroll > 0 && dy != 0 {
            let next = (self.help_scroll + dy).clamp(0, self.help_max_scroll);
            if next != self.help_scroll {
                self.help_scroll = next;
                return true;
            }
        }
        false
    }

    pub fn scroll_ocr_pixels(&mut self, dy: i32) -> bool {
        if self.ocr_open && self.ocr_max_scroll > 0 && dy != 0 {
            let next = (self.ocr_scroll + dy).clamp(0, self.ocr_max_scroll);
            if next != self.ocr_scroll {
                self.ocr_scroll = next;
                return true;
            }
        }
        false
    }

    pub fn is_chrome_dragging(&self) -> bool {
        self.toc_resizing || self.scroll_dragging || self.hscroll_dragging
    }

    pub fn has_pressed(&self) -> bool {
        self.pressed_hit.is_some()
    }

    pub fn has_pending_tooltip(&self) -> bool {
        self.tooltip.is_some()
            && !self.tooltip_ready
            && !self.more_open
            && self.context_menu_pos.is_none()
            && !self.exif_open
            && !self.ocr_open
            && !self.help_open
            && self.prompt.is_none()
    }

    pub fn show_tooltip(&mut self) -> bool {
        if self.tooltip.is_some()
            && !self.more_open
            && self.context_menu_pos.is_none()
            && !self.exif_open
            && !self.ocr_open
            && !self.help_open
            && self.prompt.is_none()
            && !self.is_chrome_dragging()
        {
            if !self.tooltip_ready {
                self.tooltip_ready = true;
                return true;
            }
        }
        false
    }

    pub fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some(msg.into());
    }

    pub fn clear_toast(&mut self) -> bool {
        self.toast.take().is_some()
    }

    pub fn trigger_flash(&mut self, now_ticks: u32) {
        self.flash_until_ticks = now_ticks.wrapping_add(550);
    }

    pub fn clear_flash(&mut self) -> bool {
        if self.flash_until_ticks != 0 {
            self.flash_until_ticks = 0;
            true
        } else {
            false
        }
    }

    /// Clears all transient UI overlays and per-document scroll state (toast, overflow menu,
    /// context menu, hover, pending/visible tooltip, outline scroll, flash highlight) on file switch/reload/back.
    pub fn reset_transient(&mut self) {
        self.toast = None;
        self.more_open = false;
        self.context_menu_pos = None;
        self.context_menu_rect = None;
        self.context_menu_items.clear();
        self.exif_open = false;
        self.exif_rows.clear();
        self.exif_card_rect = None;
        self.exif_close_rect = Rect::default();
        self.help_open = false;
        self.help_scroll = 0;
        self.help_max_scroll = 0;
        self.help_card_rect = None;
        self.help_close_rect = Rect::default();
        self.ocr_open = false;
        self.ocr_running_cached = false;
        self.ocr_text.clear();
        self.ocr_scroll = 0;
        self.ocr_max_scroll = 0;
        self.ocr_wrap_cache = None;
        self.ocr_wrap_capped = false;
        self.ocr_card_rect = None;
        self.ocr_copy_rect = Rect::default();
        self.ocr_close_rect = Rect::default();
        self.prompt = None;
        self.prompt_card_rect = None;
        self.prompt_btn_rects = [Rect::default(); 3];
        self.search_filter_rect = Rect::default();
        self.search_ime_anchor = None;
        self.hover_hit = None;
        self.pressed_hit = None;
        self.tooltip = None;
        self.tooltip_ready = false;
        self.toc_scroll = 0;
        self.toc_max_scroll = 0;
        self.scroll_dragging = false;
        self.hscroll_dragging = false;
        self.flash_until_ticks = 0;
    }

    /// Updates `hover_top` during `WM_NCHITTEST` so hovering near the top reveals an
    /// auto-hidden image topbar even before `WM_MOUSEMOVE` arrives.
    pub fn note_hover_top(&mut self, client_y: i32) -> bool {
        if !self.img_auto_hide {
            return false;
        }
        let near = client_y >= 0 && client_y < scale_px(54, self.scale);
        let next = near || self.more_open || self.ocr_open || self.exif_open || self.ocr_running_cached;
        if next != self.hover_top {
            self.hover_top = next;
            return true;
        }
        false
    }

    /// Computes the document viewport rectangle before `Preview::paint` runs.
    pub fn compute_doc_rect(
        &mut self,
        client_w: i32,
        client_h: i32,
        scale: f32,
        ui_cfg: &UiSettings,
        has_outline: bool,
        is_image: bool,
    ) -> Rect {
        let px = |v: i32| scale_px(v, scale);
        self.scale = scale.max(0.5);
        self.client_w = client_w.max(0);
        self.client_h = client_h.max(0);
        self.toc_side = ui_cfg.toc_side;
        self.img_auto_hide = is_image && ui_cfg.img_auto_hide_bar;

        let topbar_h = px(44);
        let top_inset = if self.img_auto_hide { 0 } else { topbar_h.min(client_h.max(0)) };
        let rail_inset = if !self.img_auto_hide && ui_cfg.toolbar_pos == ToolbarPos::LeftRail {
            px(48).min(client_w.max(0))
        } else {
            0
        };

        let toc_shown = has_outline && ui_cfg.toc_visible;
        let drawer_bp = if ui_cfg.toolbar_pos == ToolbarPos::LeftRail { px(786) } else { px(740) };
        let toc_is_overlay = client_w < drawer_bp;
        let toc_w_px = px(self.toc_width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX))
            .min((client_w - rail_inset - px(80)).max(0));

        let mut x = rail_inset;
        let y = top_inset;
        let mut w = (client_w - rail_inset).max(0);
        let h = (client_h - top_inset).max(0);

        if toc_shown && !toc_is_overlay && toc_w_px > 0 {
            match ui_cfg.toc_side {
                TocSide::Left => {
                    x += toc_w_px;
                    w = (w - toc_w_px).max(0);
                }
                TocSide::Right => {
                    w = (w - toc_w_px).max(0);
                }
            }
        }

        let r = Rect::new(x, y, w, h);
        self.doc_rect = r;
        r
    }

    /// Builds the chrome overlay [`Frame`] and updates all cached hit-test rectangles.
    pub fn build(&mut self, ctx: &ChromeContext<'_>, m: &dyn Measure) -> Frame {
        let ui = theme::ui_colors();
        let scale = ctx.scale.max(0.5);
        let px = |v: i32| scale_px(v, scale);
        let has_outline = ctx.outline.len() >= 2;
        let is_image = ctx.view_key == Some("image");

        let doc_rect = self.compute_doc_rect(ctx.client_w, ctx.client_h, scale, ctx.ui_cfg, has_outline, is_image);

        // Clear cached interactive rects before rebuilding.
        self.buttons.clear();
        self.breadcrumb_hits.clear();
        self.more_items.clear();
        self.context_menu_items.clear();
        self.toc_items.clear();
        self.topbar_rect = Rect::default();
        self.rail_rect = None;
        self.dock_rect = None;
        self.bottom_dock_rect = None;
        self.ocr_running_cached = ctx.ocr_running;
        self.toc_rect = Rect::default();
        self.toc_resizer_rect = Rect::default();
        self.scrollbar_track = Rect::default();
        self.scrollbar_thumb = Rect::default();
        self.hscrollbar_track = Rect::default();
        self.hscrollbar_thumb = Rect::default();
        self.page_pill_rect = Rect::default();
        self.zoom_pill_rect = Rect::default();
        self.search_rect = None;
        self.search_input_rect = Rect::default();
        self.search_filter_rect = Rect::default();
        self.search_prev_rect = Rect::default();
        self.search_next_rect = Rect::default();
        self.search_close_rect = Rect::default();
        self.search_ime_anchor = None;
        self.exif_card_rect = None;
        self.exif_close_rect = Rect::default();
        self.help_card_rect = None;
        self.help_close_rect = Rect::default();
        self.ocr_card_rect = None;
        self.ocr_copy_rect = Rect::default();
        self.ocr_close_rect = Rect::default();
        self.prompt_card_rect = None;
        self.prompt_btn_rects = [Rect::default(); 3];
        self.settings_rect = None;
        self.more_popup_rect = None;
        self.context_menu_rect = None;
        self.sys_btns = [
            (Rect::default(), ChromeAction::Minimize),
            (Rect::default(), ChromeAction::ToggleMaximize),
            (Rect::default(), ChromeAction::Close),
        ];

        let mut frame = Frame::new(
            ui.win_bg,
            Size { width: ctx.client_w, height: ctx.client_h },
            Steps { line_x: 1, line_y: 1, page_y: 1, wheel_y: 1 },
        );
        if ctx.client_w <= 0 || ctx.client_h <= 0 {
            return frame;
        }

        let topbar_h = px(44);
        let bar_visible =
            !self.img_auto_hide || self.hover_top || self.more_open || self.ocr_open || ctx.ocr_running || self.exif_open;
        let dock_visible = !self.img_auto_hide
            || self.hover_top
            || self.hover_bottom
            || self.more_open
            || self.ocr_open
            || ctx.ocr_running
            || self.exif_open;
        let outer_bricks = collect_bricks(&ctx.ui_cfg.toolbar_outer, ctx, &ui);
        let overflow_bricks = collect_bricks(&ctx.ui_cfg.toolbar_overflow, ctx, &ui);
        let mut dynamic_overflow: Vec<BrickSpec> = Vec::new();
        let show_labels = ctx.ui_cfg.show_labels && ctx.ui_cfg.toolbar_pos != ToolbarPos::LeftRail;

        // 1. Subtle 2px DOCX conversion progress bar or outline jump flash at top of doc_rect.
        if ctx.docx_upgrading && doc_rect.w > 0 && doc_rect.h > 0 {
            let bar_h = px(2).max(2);
            frame.fill(Rect::new(doc_rect.x, doc_rect.y, doc_rect.w, bar_h), ui.accent_soft);
            let seg_w = (doc_rect.w / 3).max(px(64)).min(doc_rect.w);
            let span = doc_rect.w + seg_w;
            let phase = ((ctx.now_ticks / 12) as i32) % span.max(1);
            let seg_x0 = (doc_rect.x + phase - seg_w).max(doc_rect.x);
            let seg_x1 = (doc_rect.x + phase).min(doc_rect.right());
            if seg_x1 > seg_x0 {
                frame.fill(Rect::new(seg_x0, doc_rect.y, seg_x1 - seg_x0, bar_h), ui.accent);
            }
        } else if self.flash_until_ticks != 0 {
            let remaining = self.flash_until_ticks.wrapping_sub(ctx.now_ticks) as i32;
            if remaining > 0 && doc_rect.w > 0 && doc_rect.h > 0 {
                let flash_h = px(3).max(2);
                frame.fill(Rect::new(doc_rect.x, doc_rect.y, doc_rect.w, flash_h), ui.accent);
            } else {
                self.flash_until_ticks = 0;
            }
        }

        // 2. 6px transparent-track rounded vertical & horizontal scrollbars along doc_rect edges.
        let tab_strip_h = if ctx.has_tabs { px(34).min(doc_rect.h) } else { 0 };
        let content_h = (doc_rect.h - tab_strip_h).max(0);
        let has_vscroll = ctx.extent.height > doc_rect.h && content_h > px(28) && doc_rect.w > px(20);
        let has_hscroll = ctx.extent.width > doc_rect.w && doc_rect.w > px(40) && content_h > px(28);

        if has_vscroll {
            let pad_v = px(4);
            let bottom_inset = if has_hscroll { px(14) } else { pad_v };
            let track_h = (content_h - pad_v - bottom_inset).max(1);
            let track_y = doc_rect.y + pad_v;
            let hit_w = px(12);
            self.scrollbar_track = Rect::new(doc_rect.right() - hit_w, track_y, hit_w, track_h);

            let max_scroll = (ctx.extent.height - doc_rect.h).max(1);
            let thumb_h = ((doc_rect.h as f64 / ctx.extent.height as f64) * track_h as f64)
                .round()
                .clamp(px(28) as f64, track_h as f64) as i32;
            let travel = (track_h - thumb_h).max(0);
            let ratio = (ctx.scroll_y as f64 / max_scroll as f64).clamp(0.0, 1.0);
            let thumb_y = track_y + (ratio * travel as f64).round() as i32;

            let active = self.scroll_dragging || self.hover_hit == Some(HitZone::Scrollbar);
            let bar_w = if active { px(7) } else { px(6) }.max(4);
            let thumb_x = doc_rect.right() - bar_w - px(3);
            let thumb_rect = Rect::new(thumb_x, thumb_y, bar_w, thumb_h);
            self.scrollbar_thumb = thumb_rect;

            let thumb_col = if active { ui.scroll_thumb_hover } else { ui.scroll_thumb };
            ui_icons::rounded_box(&mut frame, thumb_rect, bar_w as f32 * 0.5, Some(thumb_col), None);
        }

        if has_hscroll {
            let pad_h = px(4);
            let right_inset = if has_vscroll { px(14) } else { pad_h };
            let track_w = (doc_rect.w - pad_h - right_inset).max(1);
            let track_x = doc_rect.x + pad_h;
            let hit_h = px(12);
            let track_bottom = (doc_rect.bottom() - tab_strip_h).max(doc_rect.y + hit_h);
            self.hscrollbar_track = Rect::new(track_x, track_bottom - hit_h, track_w, hit_h);

            let max_scroll_x = (ctx.extent.width - doc_rect.w).max(1);
            let thumb_w = ((doc_rect.w as f64 / ctx.extent.width as f64) * track_w as f64)
                .round()
                .clamp(px(28) as f64, track_w as f64) as i32;
            let travel = (track_w - thumb_w).max(0);
            let ratio = (ctx.scroll_x as f64 / max_scroll_x as f64).clamp(0.0, 1.0);
            let thumb_x = track_x + (ratio * travel as f64).round() as i32;

            let active = self.hscroll_dragging || self.hover_hit == Some(HitZone::HScrollbar);
            let bar_h = if active { px(7) } else { px(6) }.max(4);
            let thumb_y = track_bottom - bar_h - px(3);
            let thumb_rect = Rect::new(thumb_x, thumb_y, thumb_w, bar_h);
            self.hscrollbar_thumb = thumb_rect;

            let thumb_col = if active { ui.scroll_thumb_hover } else { ui.scroll_thumb };
            ui_icons::rounded_box(&mut frame, thumb_rect, bar_h as f32 * 0.5, Some(thumb_col), None);
        }

        // 3. Subtle bottom-right clickable page pill (`第 X / Y 页` / inline page-jump) and zoom badge pill (`125%`).
        let hscroll_clear = if has_hscroll { px(12) } else { 0 };
        let bottom_base = doc_rect.bottom() - tab_strip_h - hscroll_clear;

        // Pre-compute BottomCenter dock bounds so corner settings & bottom pills avoid collisions cleanly.
        let bottom_dock_layout = if ctx.ui_cfg.toolbar_pos == ToolbarPos::BottomCenter
            && dock_visible
            && doc_rect.w > px(100)
            && content_h > px(70)
        {
            let btn_h = px(34);
            let gap = px(3);
            let pad_x = px(8);
            let sep_w = px(9);
            let left_corner = if ctx.ui_cfg.settings_pos == SettingsPos::BottomLeft { px(56) } else { px(12) };
            let right_corner = if ctx.ui_cfg.settings_pos == SettingsPos::BottomRight { px(56) } else { px(12) };
            let span_left = (doc_rect.x + px(12)).max(left_corner);
            let span_right = (doc_rect.right() - right_corner).min(ctx.client_w - right_corner);
            let max_dock_w = (span_right - span_left).max(px(48));

            let widths: Vec<i32> = outer_bricks.iter().map(|b| self.brick_width(b, show_labels, m)).collect();
            let max_bricks_w = (max_dock_w - pad_x * 2 - sep_w - btn_h).max(0);
            let mut fit_count = 0usize;
            let mut used_w = 0i32;
            for &bw in &widths {
                let step = if fit_count == 0 { bw } else { gap + bw };
                if used_w + step > max_bricks_w {
                    break;
                }
                used_w += step;
                fit_count += 1;
            }
            let dock_w = if fit_count > 0 {
                (pad_x * 2 + used_w + sep_w + btn_h).min(max_dock_w)
            } else {
                (pad_x * 2 + btn_h).min(max_dock_w)
            };
            let dock_h = px(44);
            let centered_x = span_left + ((span_right - span_left - dock_w) / 2).max(0);
            let dock_x = centered_x.clamp(px(8), (ctx.client_w - dock_w - px(8)).max(px(8)));
            let dock_y = (bottom_base - dock_h - px(14)).max(doc_rect.y + px(8));
            let dock = Rect::new(dock_x, dock_y, dock_w, dock_h);
            self.bottom_dock_rect = Some(dock);
            Some((dock, widths, fit_count, used_w))
        } else {
            None
        };

        let mut pill_bottom_y = if ctx.ui_cfg.settings_pos == SettingsPos::BottomRight {
            bottom_base - px(52)
        } else {
            bottom_base - px(14)
        };
        let pill_right_edge = doc_rect.right() - px(16);

        let page_pill_spec = ctx.page_info.and_then(|(cur, total)| {
            if total > 0 && doc_rect.w > px(120) && content_h > px(80) {
                let jumping = ctx.page_jump_input.is_some();
                let text = match ctx.page_jump_input {
                    Some(buf) => format!("跳至: {buf}_ / {total}"),
                    None => format!("第 {cur} / {total} 页"),
                };
                let hovered = self.hover_hit == Some(HitZone::PagePill);
                let pressed = self.pressed_hit == Some(HitZone::PagePill);
                let fg = if jumping || hovered || pressed { ui.text } else { ui.text_2 };
                let st = TextStyle::sized(px(11)).colored(fg);
                let tw = m.text_width(&text, &st);
                let lh = m.line_height(&st);
                let pill_w = tw + px(18);
                let pill_h = (lh + px(8)).max(px(24));
                Some((text, jumping, hovered, pressed, st, lh, pill_w, pill_h))
            } else {
                None
            }
        });

        let zoom_pill_spec = if (ctx.zoom - 1.0).abs() > 0.01 && doc_rect.w > px(120) && content_h > px(80) {
            let text = match ctx.actual_size_zoom {
                Some(z1) if z1 > 0.01 => {
                    if (ctx.zoom - z1).abs() < 0.05 {
                        "100% (1:1)".to_string()
                    } else {
                        format!("{}%", ((ctx.zoom / z1) * 100.0).round().max(1.0) as i32)
                    }
                }
                _ => format!("{}%", (ctx.zoom * 100.0).round() as i32),
            };
            let hovered = self.hover_hit == Some(HitZone::ZoomPill);
            let pressed = self.pressed_hit == Some(HitZone::ZoomPill);
            let fg = if hovered || pressed { ui.text } else { ui.text_2 };
            let st = TextStyle::sized(px(11)).colored(fg);
            let tw = m.text_width(&text, &st);
            let lh = m.line_height(&st);
            let pill_w = tw + px(16);
            let pill_h = (lh + px(8)).max(px(24));
            Some((text, hovered, pressed, st, lh, pill_w, pill_h))
        } else {
            None
        };

        if let Some(dock) = self.bottom_dock_rect {
            let mut pills_left = pill_right_edge;
            let mut has_any_pill = false;
            if let Some((_, _, _, _, _, _, pw, _)) = &page_pill_spec {
                let px0 = pill_right_edge - *pw;
                if px0 >= doc_rect.x + px(8) {
                    pills_left = px0;
                    has_any_pill = true;
                }
            }
            if let Some((_, _, _, _, _, zw, _)) = &zoom_pill_spec {
                let zr = if has_any_pill { pills_left - px(8) } else { pill_right_edge };
                let zx0 = zr - *zw;
                if zx0 >= doc_rect.x + px(8) {
                    pills_left = zx0;
                    has_any_pill = true;
                }
            }
            if has_any_pill && pills_left < dock.right() + px(8) && pill_right_edge > dock.x - px(8) {
                pill_bottom_y = pill_bottom_y.min(dock.y - px(8));
            }
        }

        let mut next_pill_right = pill_right_edge;
        if let Some((text, jumping, hovered, pressed, st, lh, pill_w, pill_h)) = page_pill_spec {
            let pill = Rect::new(next_pill_right - pill_w, pill_bottom_y - pill_h, pill_w, pill_h);
            if pill.x >= doc_rect.x + px(8) && pill.y >= doc_rect.y + px(8) {
                let fill = if pressed {
                    ui.surface_press
                } else if hovered && !jumping {
                    ui.surface_hover
                } else {
                    ui.popover_bg
                };
                let border = if jumping {
                    mix(ui.accent, ui.border_strong, 0.45)
                } else {
                    ui.border_strong
                };
                ui_icons::rounded_box(
                    &mut frame,
                    pill,
                    (pill_h as f32 * 0.5).min(px(12) as f32),
                    Some(fill),
                    Some((border, 1.0, Dash::Solid)),
                );
                let ty = pill.y + (pill.h - lh) / 2;
                frame.text(Rect::new(pill.x, ty, pill.w, lh), text, TextStyle { align: Align::Center, ..st });
                self.page_pill_rect = pill;
                next_pill_right = pill.x - px(8);
            }
        }

        if let Some((text, hovered, pressed, st, lh, pill_w, pill_h)) = zoom_pill_spec {
            let pill = Rect::new(next_pill_right - pill_w, pill_bottom_y - pill_h, pill_w, pill_h);
            if pill.x >= doc_rect.x + px(8) && pill.y >= doc_rect.y + px(8) {
                let fill = if pressed {
                    ui.surface_press
                } else if hovered {
                    ui.surface_hover
                } else {
                    ui.popover_bg
                };
                ui_icons::rounded_box(
                    &mut frame,
                    pill,
                    (pill_h as f32 * 0.5).min(px(12) as f32),
                    Some(fill),
                    Some((ui.border_strong, 1.0, Dash::Solid)),
                );
                let ty = pill.y + (pill.h - lh) / 2;
                frame.text(Rect::new(pill.x, ty, pill.w, lh), text, TextStyle { align: Align::Center, ..st });
                self.zoom_pill_rect = pill;
            }
        }

        // 3b. Floating Ctrl+F Search Capsule at top-right of doc_rect.
        if ctx.search_open {
            self.draw_search_capsule(&mut frame, doc_rect, ctx, &ui, m);
        }

        // 4. LeftRail vertical bar (drawn before TOC so narrow-window overlay TOC layers cleanly above it).
        let top_y_below_bar = if self.img_auto_hide {
            if bar_visible { topbar_h } else { 0 }
        } else {
            topbar_h
        };
        let rail_w = px(48);
        let rail_offset = if !self.img_auto_hide && ctx.ui_cfg.toolbar_pos == ToolbarPos::LeftRail {
            rail_w
        } else {
            0
        };
        let mut more_anchor = Rect::default();
        if ctx.ui_cfg.toolbar_pos == ToolbarPos::LeftRail && bar_visible {
            let rail_h = (ctx.client_h - top_y_below_bar).max(0);
            let rail = Rect::new(0, top_y_below_bar, rail_w, rail_h);
            self.rail_rect = Some(rail);
            frame.fill(rail, ui.bar_bg);
            frame.fill(Rect::new(rail.right() - 1, rail.y, 1, rail.h), ui.border);

            let btn_s = px(34);
            let bx = rail.x + (rail.w - btn_s) / 2;
            let mut by = rail.y + px(8);
            let bot_reserve = if ctx.ui_cfg.settings_pos == SettingsPos::BottomLeft {
                px(48)
            } else {
                px(8)
            };
            let more_h = px(8) + btn_s;
            let max_y = rail.bottom() - bot_reserve - more_h;
            let mut rail_overflow_start = outer_bricks.len();
            for (idx, b) in outer_bricks.iter().enumerate() {
                if by + btn_s + px(4) > max_y {
                    rail_overflow_start = idx;
                    break;
                }
                let r = Rect::new(bx, by, btn_s, btn_s);
                self.draw_toolbar_button(&mut frame, r, b, false, &ui, m);
                by += btn_s + px(4);
            }
            dynamic_overflow.extend(outer_bricks[rail_overflow_start..].iter().cloned());
            // Thin horizontal separator + `···` overflow button (always strictly above SettingsBtn).
            let more_top = if rail_overflow_start > 0 { by + px(8) } else { by };
            if more_top + btn_s <= rail.bottom() - bot_reserve {
                if rail_overflow_start > 0 {
                    frame.fill(Rect::new(rail.x + px(12), by + px(2), rail.w - px(24), 1), ui.border_strong);
                }
                let mr = Rect::new(bx, more_top, btn_s, btn_s);
                more_anchor = mr;
                self.draw_more_button(&mut frame, mr, &ui);
            }
        }

        // 5. Resizable Left/Right Outline Sidebar.
        if has_outline && ctx.ui_cfg.toc_visible {
            let drawer_bp = if ctx.ui_cfg.toolbar_pos == ToolbarPos::LeftRail { px(786) } else { px(740) };
            let is_overlay = ctx.client_w < drawer_bp;
            let toc_w = px(self.toc_width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX))
                .min((ctx.client_w - rail_offset - px(60)).max(0));
            let toc_h = (ctx.client_h - top_y_below_bar).max(0);
            if toc_w > px(40) && toc_h > px(40) {
                let toc_x = match ctx.ui_cfg.toc_side {
                    TocSide::Left => rail_offset,
                    TocSide::Right => (ctx.client_w - toc_w).max(rail_offset),
                };
                let toc_rect = Rect::new(toc_x, top_y_below_bar, toc_w, toc_h);
                self.toc_rect = toc_rect;
                self.draw_toc(&mut frame, toc_rect, is_overlay, ctx, &ui, m);
            }
        }

        // 6. Floating BottomCenter dock (when `ToolbarPos::BottomCenter`).
        if let Some((dock, widths, fit_count, used_w)) = bottom_dock_layout {
            let btn_h = px(34);
            let gap = px(3);
            let pad_x = px(8);
            let sep_w = px(9);
            self.dock_rect = Some(dock);

            // Soft shadow + popover capsule.
            let shadow = Rect::new(dock.x + 1, dock.y + px(2), dock.w, dock.h);
            ui_icons::rounded_box(&mut frame, shadow, px(12) as f32, Some(ui.paper_shadow), None);
            ui_icons::rounded_box(
                &mut frame,
                dock,
                px(12) as f32,
                Some(ui.popover_bg),
                Some((ui.border_strong, 1.0, Dash::Solid)),
            );

            let mut bx = dock.x + pad_x;
            let by = dock.y + (dock.h - btn_h) / 2;
            for (b, bw) in outer_bricks.iter().zip(widths.iter()).take(fit_count) {
                let r = Rect::new(bx, by, *bw, btn_h);
                self.draw_toolbar_button(&mut frame, r, b, show_labels, &ui, m);
                bx += *bw + gap;
            }
            dynamic_overflow.extend(outer_bricks[fit_count..].iter().cloned());
            if fit_count > 0 {
                let last_right = dock.x + pad_x + used_w;
                let sep_x = last_right + px(4);
                frame.fill(Rect::new(sep_x, dock.y + px(13), 1, px(18)), ui.border_strong);
                let mr = Rect::new(last_right + sep_w, by, btn_h, btn_h);
                more_anchor = mr;
                self.draw_more_button(&mut frame, mr, &ui);
            } else {
                let mr = Rect::new(dock.x + (dock.w - btn_h) / 2, by, btn_h, btn_h);
                more_anchor = mr;
                self.draw_more_button(&mut frame, mr, &ui);
            }
        }

        // 7. 44px Custom Topbar (always visible unless `img_auto_hide_bar` hides it).
        if bar_visible {
            let tb = Rect::new(0, 0, ctx.client_w, topbar_h);
            self.topbar_rect = tb;
            frame.fill(tb, ui.bar_bg);
            frame.fill(Rect::new(0, topbar_h - 1, ctx.client_w, 1), ui.border);

            // Rightmost 3 Win11 system buttons (44*scale wide each).
            let sys_w = px(44);
            let sys_h = (topbar_h - 1).max(1);
            let close_r = Rect::new(ctx.client_w - sys_w, 0, sys_w, sys_h);
            let max_r = Rect::new(close_r.x - sys_w, 0, sys_w, sys_h);
            let min_r = Rect::new(max_r.x - sys_w, 0, sys_w, sys_h);
            self.sys_btns = [
                (min_r, ChromeAction::Minimize),
                (max_r, ChromeAction::ToggleMaximize),
                (close_r, ChromeAction::Close),
            ];
            self.draw_sys_buttons(&mut frame, ctx.maximized, &ui);

            let mut right_cursor = min_r.x - px(4);

            // TopRight settings gear button (default): 32x32 rounded icon button vertically
            // centered in the 44px topbar, ~10px left of `-` with a 1px x 16px subtle divider.
            if ctx.ui_cfg.settings_pos == SettingsPos::TopRight {
                let sbtn = px(32);
                let gap_to_sys = px(10);
                let sr = Rect::new(min_r.x - gap_to_sys - sbtn, (topbar_h - sbtn) / 2, sbtn, sbtn);
                let sep_h = px(16);
                let sep_x = sr.right() + gap_to_sys / 2;
                frame.fill(Rect::new(sep_x, (topbar_h - sep_h) / 2, 1, sep_h), ui.border);
                self.draw_settings_button(&mut frame, sr, false, &ui);
                right_cursor = sr.x - px(8);
            }

            // Contextual right-side action cluster (Edit / Save + Done for editable docs, or OCR for images)
            // placed neatly to the left of the Settings gear without crowding the left tool group.
            let mut right_cluster_drawn = false;
            let show_edit = ctx.supports_edit
                && (ctx.client_w >= px(420) || ((ctx.edit_mode || ctx.edit_dirty) && ctx.client_w >= px(360)));
            if show_edit {
                right_cursor = self.draw_topbar_edit_cluster(&mut frame, right_cursor, topbar_h, ctx, &ui, m);
                right_cluster_drawn = true;
            } else if ctx.can_ocr && ctx.client_w >= px(420) {
                right_cursor = self.draw_topbar_ocr_button(&mut frame, right_cursor, topbar_h, ctx, &ui, m);
                right_cluster_drawn = true;
            }

            let btn_h = px(34);
            let btn_y = (topbar_h - btn_h) / 2;
            let gap = px(3);
            let in_subview = !ctx.subview_trail.is_empty();
            let show_sibling_nav = !in_subview && ctx.client_w >= px(520);

            // Always anchor the subview "← 返回" pill at the far left of the 44px topbar (x = 8px)
            // so Back navigation stays in one predictable OS-native corner across all toolbar docks.
            let mut left_cursor = px(8);
            if in_subview {
                let compact_back = ctx.ui_cfg.toolbar_pos == ToolbarPos::TopLeft && ctx.client_w < px(480);
                if let Some(back_right) =
                    self.draw_topbar_back_button(&mut frame, left_cursor, right_cursor - px(48), topbar_h, compact_back, &ui, m)
                {
                    left_cursor = back_right + px(8);
                    if ctx.ui_cfg.toolbar_pos == ToolbarPos::TopLeft {
                        frame.fill(Rect::new(left_cursor, (topbar_h - px(16)) / 2, 1, px(16)), ui.border_strong);
                        left_cursor += px(8);
                    }
                }
            }

            match ctx.ui_cfg.toolbar_pos {
                ToolbarPos::TopLeft => {
                    let mut x = left_cursor;
                    let title_reserve = if in_subview {
                        px(190)
                    } else if show_sibling_nav {
                        px(200)
                    } else {
                        px(140)
                    };
                    let max_tb_x = right_cursor - title_reserve;
                    let mut tl_overflow_start = outer_bricks.len();
                    for (idx, b) in outer_bricks.iter().enumerate() {
                        let bw = self.brick_width(b, show_labels, m);
                        if x + bw + px(42) > max_tb_x {
                            tl_overflow_start = idx;
                            break;
                        }
                        let r = Rect::new(x, btn_y, bw, btn_h);
                        self.draw_toolbar_button(&mut frame, r, b, show_labels, &ui, m);
                        x += bw + gap;
                    }
                    dynamic_overflow.extend(outer_bricks[tl_overflow_start..].iter().cloned());
                    // Unified tool cluster: `···` sits directly after the outer buttons, followed by
                    // one crisp divider before the sibling nav + file icon/title zone.
                    let mr = Rect::new(x, btn_y, btn_h, btn_h);
                    more_anchor = mr;
                    self.draw_more_button(&mut frame, mr, &ui);
                    x = mr.right() + px(8);
                    frame.fill(Rect::new(x, (topbar_h - px(16)) / 2, 1, px(16)), ui.border_strong);
                    if show_sibling_nav && right_cursor - (x + px(8)) >= px(156) {
                        let nav_right = self.draw_topbar_sibling_nav(&mut frame, x + px(8), topbar_h, &ui);
                        x = nav_right + px(8);
                    } else {
                        x += px(10);
                    }

                    self.draw_topbar_title(&mut frame, x, right_cursor - px(4), topbar_h, ctx, &ui, m);
                }
                ToolbarPos::TopRight => {
                    let mut title_left = if in_subview { left_cursor + px(2) } else { px(12) };
                    if show_sibling_nav && right_cursor - px(10) >= px(220) {
                        let nav_right = self.draw_topbar_sibling_nav(&mut frame, px(10), topbar_h, &ui);
                        let sep_x = nav_right + px(7);
                        frame.fill(Rect::new(sep_x, (topbar_h - px(16)) / 2, 1, px(16)), ui.border_strong);
                        title_left = sep_x + px(9);
                    }
                    // Unified right-aligned tool cluster before `right_cursor` (with a subtle divider
                    // separating `···` from the contextual Edit/OCR cluster when present).
                    let cluster_right = if right_cluster_drawn {
                        let sep_x = right_cursor;
                        frame.fill(Rect::new(sep_x, (topbar_h - px(16)) / 2, 1, px(16)), ui.border);
                        sep_x - px(7)
                    } else {
                        right_cursor
                    };
                    let mr = Rect::new(cluster_right - btn_h, btn_y, btn_h, btn_h);
                    more_anchor = mr;
                    self.draw_more_button(&mut frame, mr, &ui);
                    let mut rx = mr.x - gap;
                    let min_title_room = title_left + if in_subview { px(180) } else { px(170) };
                    let mut drawn_from_right = 0usize;
                    for b in outer_bricks.iter().rev() {
                        let bw = self.brick_width(b, show_labels, m);
                        if rx - bw < min_title_room {
                            break;
                        }
                        let r = Rect::new(rx - bw, btn_y, bw, btn_h);
                        self.draw_toolbar_button(&mut frame, r, b, show_labels, &ui, m);
                        rx = r.x - gap;
                        drawn_from_right += 1;
                    }
                    dynamic_overflow.extend(
                        outer_bricks[..outer_bricks.len() - drawn_from_right]
                            .iter()
                            .cloned(),
                    );
                    let title_right = (rx - px(8)).min(mr.x - px(8));
                    self.draw_topbar_title(&mut frame, title_left, title_right, topbar_h, ctx, &ui, m);
                }
                ToolbarPos::LeftRail | ToolbarPos::BottomCenter => {
                    let mut title_left = if in_subview { left_cursor + px(2) } else { px(12) };
                    if show_sibling_nav && right_cursor - px(10) >= px(180) {
                        let nav_right = self.draw_topbar_sibling_nav(&mut frame, px(10), topbar_h, &ui);
                        let sep_x = nav_right + px(7);
                        frame.fill(Rect::new(sep_x, (topbar_h - px(16)) / 2, 1, px(16)), ui.border_strong);
                        title_left = sep_x + px(9);
                    }
                    self.draw_topbar_title(&mut frame, title_left, right_cursor - px(4), topbar_h, ctx, &ui, m);
                }
            }
        }

        // 8. Corner Settings gear button (`BottomLeft` or `BottomRight`).
        match ctx.ui_cfg.settings_pos {
            SettingsPos::BottomLeft => {
                let sbtn = if self.rail_rect.is_some() { px(34) } else { px(32) };
                let (sx, sy, floating) = if let Some(rail) = self.rail_rect {
                    (rail.x + (rail.w - sbtn) / 2, ctx.client_h - sbtn - px(8), false)
                } else if self.toc_rect.w > 0 && ctx.ui_cfg.toc_side == TocSide::Left {
                    (self.toc_rect.x + px(10), ctx.client_h - sbtn - px(10), true)
                } else {
                    (doc_rect.x + px(12), bottom_base - sbtn - px(12), true)
                };
                if sx >= 0 && sy >= topbar_h {
                    self.draw_settings_button(&mut frame, Rect::new(sx, sy, sbtn, sbtn), floating, &ui);
                }
            }
            SettingsPos::BottomRight => {
                let sbtn = px(32);
                let sx = doc_rect.right() - sbtn - px(16);
                let sy = bottom_base - sbtn - px(12);
                if sx >= doc_rect.x && sy >= doc_rect.y {
                    self.draw_settings_button(&mut frame, Rect::new(sx, sy, sbtn, sbtn), true, &ui);
                }
            }
            SettingsPos::TopRight => {}
        }

        // 8b. Subtle themed rounded highlight frame around an active inline RichEdit block.
        if let Some(er) = ctx.inline_edit_frame {
            let outer = Rect::new(er.x - px(1), er.y - px(1), er.w + px(2), er.h + px(2));
            ui_icons::rounded_box(
                &mut frame,
                outer,
                px(7) as f32,
                None,
                Some((ui.accent, (1.5 * self.scale).max(1.25), Dash::Solid)),
            );
        }

        // 9. `···` Overflow Popup Menu (drawn above everything except context menu/tooltip/toast).
        if self.more_open && more_anchor.w > 0 {
            let mut all_overflow = dynamic_overflow;
            for b in overflow_bricks {
                if !all_overflow.iter().any(|x| x.id == b.id) {
                    all_overflow.push(b);
                }
            }
            self.draw_more_popup(&mut frame, more_anchor, &all_overflow, is_image, ctx, &ui, m);
        }

        // 9b. Themed Right-Click Context Menu.
        if let Some(pos) = self.context_menu_pos {
            self.draw_context_menu(&mut frame, pos, is_image, ctx, &ui, m);
        }

        // 9c. On-demand Image & EXIF Info Popover Card.
        if self.exif_open {
            self.draw_exif_card(&mut frame, doc_rect, top_y_below_bar, &ui, m);
        }

        // 9d. On-demand Offline OCR Result Popover Card.
        if self.ocr_open {
            self.draw_ocr_card(&mut frame, doc_rect, top_y_below_bar, &ui, m);
        }

        // 10. Top-center Toast pill.
        if let Some(msg) = &self.toast {
            self.draw_toast(&mut frame, msg, doc_rect, top_y_below_bar, &ui, m);
        }

        // 11. 220ms Custom Themed Tooltip (clamped strictly inside window bounds).
        if self.tooltip_ready
            && !self.more_open
            && self.context_menu_pos.is_none()
            && !self.exif_open
            && !self.ocr_open
            && !self.help_open
            && self.prompt.is_none()
            && !self.is_chrome_dragging()
        {
            if let Some((title, key, anchor)) = &self.tooltip {
                self.draw_tooltip(&mut frame, title, key, *anchor, &ui, m);
            }
        }

        // 11b. Centered Shortcut Cheat-Sheet Modal Overlay (? / F1).
        if self.help_open {
            self.draw_help_overlay(&mut frame, ctx, &ui, m);
        }

        // 11c. Highest-priority Unsaved Changes / Save Conflict Modal Overlay.
        if self.prompt.is_some() {
            self.draw_prompt_modal(&mut frame, ctx, &ui, m);
        }

        // 12. Subtle 1px outer frame edge when not maximized so light windows pop cleanly.
        if !ctx.maximized {
            frame.fill(Rect::new(0, 0, ctx.client_w, 1), ui.border_strong);
            frame.fill(Rect::new(0, ctx.client_h - 1, ctx.client_w, 1), ui.border_strong);
            frame.fill(Rect::new(0, 0, 1, ctx.client_h), ui.border_strong);
            frame.fill(Rect::new(ctx.client_w - 1, 0, 1, ctx.client_h), ui.border_strong);
        }

        frame
    }

    /// True ONLY on empty topbar space (not over buttons, breadcrumbs, sys buttons, settings gear, or open popup),
    /// enabling native Win11 titlebar dragging, Aero Snap, and double-click maximize.
    pub fn is_caption_drag(&self, x: i32, y: i32) -> bool {
        if self.more_open
            || self.context_menu_pos.is_some()
            || self.exif_open
            || self.ocr_open
            || self.help_open
            || self.prompt.is_some()
            || !contains(self.topbar_rect, x, y)
        {
            return false;
        }
        if self.sys_btns.iter().any(|(r, _)| contains(*r, x, y)) {
            return false;
        }
        if self.buttons.iter().any(|(r, _, _, _)| contains(*r, x, y)) {
            return false;
        }
        if self.breadcrumb_hits.iter().any(|(r, _)| contains(*r, x, y)) {
            return false;
        }
        if self.settings_rect.is_some_and(|r| contains(r, x, y)) {
            return false;
        }
        true
    }

    /// True if client point `(x, y)` lies over any chrome surface or interactive widget
    /// (preventing clicks from passing through to the underlying document).
    pub fn hit_chrome(&self, x: i32, y: i32) -> bool {
        if self.more_open
            || self.context_menu_pos.is_some()
            || self.exif_open
            || self.ocr_open
            || self.help_open
            || self.prompt.is_some()
        {
            return true;
        }
        if self.search_rect.is_some_and(|r| contains(r, x, y)) {
            return true;
        }
        if contains(self.page_pill_rect, x, y) || contains(self.zoom_pill_rect, x, y) {
            return true;
        }
        if contains(self.toc_resizer_rect, x, y) {
            return true;
        }
        if self.settings_rect.is_some_and(|r| contains(r, x, y)) {
            return true;
        }
        if self.dock_rect.is_some_and(|r| contains(r, x, y)) {
            return true;
        }
        if self.rail_rect.is_some_and(|r| contains(r, x, y)) {
            return true;
        }
        if contains(self.topbar_rect, x, y) {
            return true;
        }
        if contains(self.toc_rect, x, y) {
            return true;
        }
        if self.scrollbar_thumb.h > 0 && contains(self.scrollbar_track, x, y) {
            return true;
        }
        if self.hscrollbar_thumb.w > 0 && contains(self.hscrollbar_track, x, y) {
            return true;
        }
        false
    }

    /// Returns the cursor override for chrome regions, or `None` when the pointer is over
    /// the document viewport so `Preview::pointer` decides.
    pub fn cursor_at(&self, x: i32, y: i32) -> Option<CursorKind> {
        if self.prompt.is_some() {
            if self.prompt_btn_rects.iter().any(|r| contains(*r, x, y)) {
                return Some(CursorKind::Pointer);
            }
            return Some(CursorKind::Default);
        }
        if self.help_open {
            if contains(self.help_close_rect, x, y) {
                return Some(CursorKind::Pointer);
            }
            return Some(CursorKind::Default);
        }
        if self.ocr_open {
            if contains(self.ocr_copy_rect, x, y) || contains(self.ocr_close_rect, x, y) {
                return Some(CursorKind::Pointer);
            }
            return Some(CursorKind::Default);
        }
        if self.toc_resizing || contains(self.toc_resizer_rect, x, y) {
            return Some(CursorKind::ResizeEW);
        }
        if self.scroll_dragging || self.hscroll_dragging {
            return Some(CursorKind::Pointer);
        }
        if self.context_menu_pos.is_some() {
            if self.context_menu_items.iter().any(|(r, _, enabled)| *enabled && contains(*r, x, y)) {
                return Some(CursorKind::Pointer);
            }
            return Some(CursorKind::Default);
        }
        if self.more_open {
            if self.more_items.iter().any(|(r, _)| contains(*r, x, y)) {
                return Some(CursorKind::Pointer);
            }
            return Some(CursorKind::Default);
        }
        if self.exif_open {
            if contains(self.exif_close_rect, x, y) {
                return Some(CursorKind::Pointer);
            }
            return Some(CursorKind::Default);
        }
        if self.search_rect.is_some_and(|r| contains(r, x, y)) {
            if contains(self.search_close_rect, x, y)
                || contains(self.search_prev_rect, x, y)
                || contains(self.search_next_rect, x, y)
                || contains(self.search_filter_rect, x, y)
                || contains(self.search_input_rect, x, y)
            {
                return Some(CursorKind::Pointer);
            }
            return Some(CursorKind::Default);
        }
        if self.sys_btns.iter().any(|(r, _)| contains(*r, x, y))
            || self.buttons.iter().any(|(r, _, _, _)| contains(*r, x, y))
            || self.breadcrumb_hits.iter().any(|(r, _)| contains(*r, x, y))
            || self.toc_items.iter().any(|(r, _, _)| contains(*r, x, y))
            || contains(self.page_pill_rect, x, y)
            || contains(self.zoom_pill_rect, x, y)
            || (self.scrollbar_thumb.h > 0 && contains(self.scrollbar_track, x, y))
            || (self.hscrollbar_thumb.w > 0 && contains(self.hscrollbar_track, x, y))
        {
            return Some(CursorKind::Pointer);
        }
        if self.hit_chrome(x, y) {
            return Some(CursorKind::Default);
        }
        None
    }

    /// Processes pointer hover movement. Returns `(needs_repaint, start_tooltip_timer, cursor)`.
    pub fn on_mouse_move(&mut self, x: i32, y: i32) -> (bool, bool, CursorKind) {
        let mut repaint = false;
        let mut start_tip = false;

        if self.img_auto_hide {
            let keep_bar = self.more_open || self.ocr_open || self.exif_open || self.ocr_running_cached;
            let near_top = y >= 0 && y < scale_px(54, self.scale);
            let next_top = near_top || keep_bar;
            if next_top != self.hover_top {
                self.hover_top = next_top;
                repaint = true;
            }
            let near_bot = y >= (self.client_h - scale_px(76, self.scale)) && y <= self.client_h;
            let next_bot = near_bot || keep_bar;
            if next_bot != self.hover_bottom {
                self.hover_bottom = next_bot;
                repaint = true;
            }
        }

        let (new_hit, new_tip, cursor) = self.hit_test_hover(x, y);
        if self.pressed_hit.is_some() && new_hit != self.pressed_hit {
            self.pressed_hit = None;
            repaint = true;
        }
        if new_hit != self.hover_hit {
            self.hover_hit = new_hit;
            self.tooltip_ready = false;
            self.tooltip = new_tip;
            start_tip = self.tooltip.is_some()
                && !self.more_open
                && self.context_menu_pos.is_none()
                && !self.exif_open
                && !self.ocr_open
                && !self.help_open
                && self.prompt.is_none();
            repaint = true;
        }

        (repaint, start_tip, cursor)
    }

    /// Clears hover highlights and tooltip state when the pointer leaves the window.
    pub fn on_mouse_leave(&mut self) -> bool {
        let mut repaint = false;
        if self.hover_hit.take().is_some() {
            repaint = true;
        }
        if self.pressed_hit.take().is_some() {
            repaint = true;
        }
        if self.tooltip.take().is_some() || self.tooltip_ready {
            self.tooltip_ready = false;
            repaint = true;
        }
        if self.img_auto_hide && !self.more_open && !self.ocr_open && !self.exif_open && !self.ocr_running_cached {
            if self.hover_top || self.hover_bottom {
                self.hover_top = false;
                self.hover_bottom = false;
                repaint = true;
            }
        }
        repaint
    }

    /// Handles left mouse press on chrome widgets. Strictly locked against dragging toolbar
    /// buttons; only the 6px TOC resizer edge and 6px vertical/horizontal scrollbars initiate drags.
    pub fn on_mouse_down(&mut self, x: i32, y: i32, extent: Size, _cur_scroll_y: i32) -> ChromeAction {
        self.tooltip_ready = false;
        self.tooltip = None;
        self.pressed_hit = None;

        // 0. Highest priority: unsaved changes / save conflict confirmation modal.
        // Never dismisses silently on outside clicks to protect unsaved edits.
        if self.prompt.is_some() {
            if contains(self.prompt_btn_rects[0], x, y) {
                self.pressed_hit = Some(HitZone::PromptPrimary);
                return ChromeAction::PromptPrimary;
            }
            if contains(self.prompt_btn_rects[1], x, y) {
                self.pressed_hit = Some(HitZone::PromptSecondary);
                return ChromeAction::PromptSecondary;
            }
            if contains(self.prompt_btn_rects[2], x, y) {
                self.pressed_hit = Some(HitZone::PromptCancel);
                return ChromeAction::PromptCancel;
            }
            return ChromeAction::None;
        }

        // 0b. Shortcut cheat-sheet modal takes top priority while open.
        if self.help_open {
            if contains(self.help_close_rect, x, y) {
                self.close_help();
                return ChromeAction::None;
            }
            if self.help_card_rect.is_some_and(|r| contains(r, x, y)) {
                return ChromeAction::None;
            }
            self.close_help();
            return ChromeAction::None;
        }

        // 0c. OCR result popover card.
        if self.ocr_open {
            if contains(self.ocr_copy_rect, x, y) {
                self.pressed_hit = Some(HitZone::OcrCopyAll);
                return ChromeAction::CopyOcrText;
            }
            if contains(self.ocr_close_rect, x, y) {
                self.close_ocr();
                return ChromeAction::None;
            }
            if self.ocr_card_rect.is_some_and(|r| contains(r, x, y)) {
                return ChromeAction::None;
            }
            self.close_ocr();
            return ChromeAction::None;
        }

        // 1. Right-click context menu takes absolute priority while open.
        if self.context_menu_pos.is_some() {
            for (r, act, enabled) in &self.context_menu_items {
                if contains(*r, x, y) {
                    if !*enabled {
                        return ChromeAction::None;
                    }
                    let chosen = act.clone();
                    self.context_menu_pos = None;
                    return chosen;
                }
            }
            if self.context_menu_rect.is_some_and(|r| contains(r, x, y)) {
                return ChromeAction::None;
            }
            self.context_menu_pos = None;
            return ChromeAction::None;
        }

        // 2. Overflow popup takes priority while open.
        if self.more_open {
            for (r, act) in &self.more_items {
                if contains(*r, x, y) {
                    let chosen = act.clone();
                    self.more_open = false;
                    return chosen;
                }
            }
            if self.more_popup_rect.is_some_and(|r| contains(r, x, y)) {
                return ChromeAction::None;
            }
            self.more_open = false;
            return ChromeAction::None;
        }

        // 2b. EXIF / Image Info popover card dismisses on × or outside click.
        if self.exif_open {
            if contains(self.exif_close_rect, x, y) {
                self.close_exif();
                return ChromeAction::None;
            }
            if self.exif_card_rect.is_some_and(|r| contains(r, x, y)) {
                return ChromeAction::None;
            }
            self.close_exif();
            return ChromeAction::None;
        }

        // 3. Floating Ctrl+F search capsule.
        if self.search_rect.is_some_and(|r| contains(r, x, y)) {
            if contains(self.search_close_rect, x, y) {
                self.pressed_hit = Some(HitZone::SearchClose);
                return ChromeAction::CloseSearch;
            }
            if contains(self.search_prev_rect, x, y) {
                self.pressed_hit = Some(HitZone::SearchPrev);
                return ChromeAction::SearchPrev;
            }
            if contains(self.search_next_rect, x, y) {
                self.pressed_hit = Some(HitZone::SearchNext);
                return ChromeAction::SearchNext;
            }
            if contains(self.search_filter_rect, x, y) {
                self.pressed_hit = Some(HitZone::SearchFilter);
                return ChromeAction::ToggleSearchFilter;
            }
            return ChromeAction::FocusSearch;
        }

        // 4. 6px TOC resizer edge.
        if contains(self.toc_resizer_rect, x, y) {
            self.toc_resizing = true;
            self.toc_resize_start_x = x;
            self.toc_resize_start_w = self.toc_width;
            return ChromeAction::None;
        }

        // 5. Win11 system buttons.
        for (i, (r, act)) in self.sys_btns.iter().enumerate() {
            if contains(*r, x, y) {
                self.pressed_hit = Some(HitZone::SysBtn(i));
                return act.clone();
            }
        }

        // 6. Subview Back button, toolbar bricks, `···` overflow button, and Settings gear.
        for (r, zone, _, _) in &self.buttons {
            if contains(*r, x, y) {
                self.pressed_hit = Some(zone.clone());
                return match zone {
                    HitZone::BackBtn => ChromeAction::GoBack,
                    HitZone::PrevSibling => ChromeAction::PrevSibling,
                    HitZone::NextSibling => ChromeAction::NextSibling,
                    HitZone::Brick(id) => ChromeAction::Brick(id.clone()),
                    HitZone::MoreBtn => {
                        self.more_open = !self.more_open;
                        ChromeAction::ToggleMoreMenu
                    }
                    HitZone::SettingsBtn => ChromeAction::OpenSettings,
                    HitZone::EditToggle => ChromeAction::ToggleEdit,
                    HitZone::SaveBtn => ChromeAction::SaveDoc,
                    HitZone::DoneEditBtn => ChromeAction::DoneEdit,
                    HitZone::OcrBtn => ChromeAction::RunOcr,
                    _ => ChromeAction::None,
                };
            }
        }

        // 7. Clickable topbar breadcrumbs.
        for (r, depth) in &self.breadcrumb_hits {
            if contains(*r, x, y) {
                self.pressed_hit = Some(HitZone::Breadcrumb(*depth));
                return ChromeAction::GoBackTo(*depth);
            }
        }

        // 8. Bottom-right page pill (inline jump) and zoom badge pill (reset 100%).
        if contains(self.page_pill_rect, x, y) {
            self.pressed_hit = Some(HitZone::PagePill);
            return ChromeAction::TogglePageJump;
        }
        if contains(self.zoom_pill_rect, x, y) {
            self.pressed_hit = Some(HitZone::ZoomPill);
            return ChromeAction::ResetZoom;
        }

        // 9. 6px vertical scrollbar.
        if self.scrollbar_thumb.h > 0 && contains(self.scrollbar_track, x, y) {
            self.scroll_dragging = true;
            if contains(self.scrollbar_thumb, x, y) {
                self.scroll_drag_offset = y - self.scrollbar_thumb.y;
                return ChromeAction::None;
            }
            self.scroll_drag_offset = self.scrollbar_thumb.h / 2;
            if let Some(target_y) = self.scrollbar_y_for(y, extent.height) {
                return ChromeAction::ScrollToY(target_y);
            }
            return ChromeAction::None;
        }

        // 10. 6px horizontal scrollbar.
        if self.hscrollbar_thumb.w > 0 && contains(self.hscrollbar_track, x, y) {
            self.hscroll_dragging = true;
            if contains(self.hscrollbar_thumb, x, y) {
                self.hscroll_drag_offset = x - self.hscrollbar_thumb.x;
                return ChromeAction::None;
            }
            self.hscroll_drag_offset = self.hscrollbar_thumb.w / 2;
            if let Some(target_x) = self.hscrollbar_x_for(x, extent.width) {
                return ChromeAction::ScrollToX(target_x);
            }
            return ChromeAction::None;
        }

        // 11. Outline items.
        for (r, idx, _) in &self.toc_items {
            if contains(*r, x, y) {
                self.pressed_hit = Some(HitZone::TocItem(*idx));
                return ChromeAction::JumpOutline(*idx);
            }
        }

        ChromeAction::None
    }

    /// Handles mouse dragging ONLY for TOC width resizer and 6px vertical/horizontal scrollbars.
    pub fn on_mouse_drag(&mut self, x: i32, y: i32, extent: Size) -> Option<ChromeAction> {
        if self.toc_resizing {
            let dx = match self.toc_side {
                TocSide::Left => x - self.toc_resize_start_x,
                TocSide::Right => self.toc_resize_start_x - x,
            };
            let delta_logical = (dx as f32 / self.scale.max(0.5)).round() as i32;
            let next_w = (self.toc_resize_start_w + delta_logical).clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX);
            if next_w != self.toc_width {
                self.toc_width = next_w;
                return Some(ChromeAction::ResizeToc(next_w));
            }
            return None;
        }
        if self.scroll_dragging {
            return self.scrollbar_y_for(y, extent.height).map(ChromeAction::ScrollToY);
        }
        if self.hscroll_dragging {
            return self.hscrollbar_x_for(x, extent.width).map(ChromeAction::ScrollToX);
        }
        None
    }

    /// Ends an active TOC resize or scrollbar drag. Returns final logical `toc_width` if a
    /// TOC resize just finished so the Viewer can persist `Change::TocWidth`.
    pub fn on_mouse_up(&mut self) -> Option<i32> {
        self.pressed_hit = None;
        self.scroll_dragging = false;
        self.hscroll_dragging = false;
        if self.toc_resizing {
            self.toc_resizing = false;
            return Some(self.toc_width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX));
        }
        None
    }

    // -----------------------------------------------------------------------------------------
    // Internal layout and drawing helpers.

    fn scrollbar_y_for(&self, mouse_y: i32, extent_h: i32) -> Option<i32> {
        let max_scroll = (extent_h - self.doc_rect.h).max(0);
        if max_scroll <= 0 {
            return Some(0);
        }
        let travel = (self.scrollbar_track.h - self.scrollbar_thumb.h).max(1);
        let top = (mouse_y - self.scroll_drag_offset - self.scrollbar_track.y).clamp(0, travel);
        Some(((top as f64 / travel as f64) * max_scroll as f64).round() as i32)
    }

    fn hscrollbar_x_for(&self, mouse_x: i32, extent_w: i32) -> Option<i32> {
        let max_scroll = (extent_w - self.doc_rect.w).max(0);
        if max_scroll <= 0 {
            return Some(0);
        }
        let travel = (self.hscrollbar_track.w - self.hscrollbar_thumb.w).max(1);
        let left = (mouse_x - self.hscroll_drag_offset - self.hscrollbar_track.x).clamp(0, travel);
        Some(((left as f64 / travel as f64) * max_scroll as f64).round() as i32)
    }

    fn hit_test_hover(&self, x: i32, y: i32) -> (Option<HitZone>, Option<(String, String, Rect)>, CursorKind) {
        if self.prompt.is_some() {
            if contains(self.prompt_btn_rects[0], x, y) {
                return (Some(HitZone::PromptPrimary), None, CursorKind::Pointer);
            }
            if contains(self.prompt_btn_rects[1], x, y) {
                return (Some(HitZone::PromptSecondary), None, CursorKind::Pointer);
            }
            if contains(self.prompt_btn_rects[2], x, y) {
                return (Some(HitZone::PromptCancel), None, CursorKind::Pointer);
            }
            return (None, None, CursorKind::Default);
        }
        if self.help_open {
            if contains(self.help_close_rect, x, y) {
                return (Some(HitZone::HelpClose), None, CursorKind::Pointer);
            }
            return (None, None, CursorKind::Default);
        }
        if self.ocr_open {
            if contains(self.ocr_copy_rect, x, y) {
                return (Some(HitZone::OcrCopyAll), None, CursorKind::Pointer);
            }
            if contains(self.ocr_close_rect, x, y) {
                return (Some(HitZone::OcrClose), None, CursorKind::Pointer);
            }
            return (None, None, CursorKind::Default);
        }
        if self.context_menu_pos.is_some() {
            for (i, (r, _, enabled)) in self.context_menu_items.iter().enumerate() {
                if contains(*r, x, y) {
                    if *enabled {
                        return (Some(HitZone::ContextItem(i)), None, CursorKind::Pointer);
                    }
                    return (None, None, CursorKind::Default);
                }
            }
            return (None, None, CursorKind::Default);
        }
        if self.more_open {
            for (i, (r, _)) in self.more_items.iter().enumerate() {
                if contains(*r, x, y) {
                    return (Some(HitZone::MoreItem(i)), None, CursorKind::Pointer);
                }
            }
            return (None, None, CursorKind::Default);
        }
        if self.exif_open {
            if contains(self.exif_close_rect, x, y) {
                return (Some(HitZone::ExifClose), None, CursorKind::Pointer);
            }
            return (None, None, CursorKind::Default);
        }
        if contains(self.toc_resizer_rect, x, y) {
            return (Some(HitZone::TocResizer), None, CursorKind::ResizeEW);
        }
        if self.search_rect.is_some_and(|r| contains(r, x, y)) {
            if contains(self.search_close_rect, x, y) {
                return (
                    Some(HitZone::SearchClose),
                    Some(("关闭查找".into(), "Esc".into(), self.search_close_rect)),
                    CursorKind::Pointer,
                );
            }
            if contains(self.search_prev_rect, x, y) {
                return (
                    Some(HitZone::SearchPrev),
                    Some(("上一个匹配".into(), "Shift+Enter".into(), self.search_prev_rect)),
                    CursorKind::Pointer,
                );
            }
            if contains(self.search_next_rect, x, y) {
                return (
                    Some(HitZone::SearchNext),
                    Some(("下一个匹配".into(), "Enter".into(), self.search_next_rect)),
                    CursorKind::Pointer,
                );
            }
            if contains(self.search_filter_rect, x, y) {
                return (
                    Some(HitZone::SearchFilter),
                    Some(("仅显示匹配项".into(), String::new(), self.search_filter_rect)),
                    CursorKind::Pointer,
                );
            }
            if contains(self.search_input_rect, x, y) {
                return (Some(HitZone::SearchInput), None, CursorKind::Pointer);
            }
            return (None, None, CursorKind::Default);
        }
        for (i, (r, _)) in self.sys_btns.iter().enumerate() {
            if contains(*r, x, y) {
                return (Some(HitZone::SysBtn(i)), None, CursorKind::Pointer);
            }
        }
        for (r, zone, tip_title, tip_key) in &self.buttons {
            if contains(*r, x, y) {
                let tip = (!tip_title.is_empty()).then(|| (tip_title.clone(), tip_key.clone(), *r));
                return (Some(zone.clone()), tip, CursorKind::Pointer);
            }
        }
        for (r, depth) in &self.breadcrumb_hits {
            if contains(*r, x, y) {
                return (
                    Some(HitZone::Breadcrumb(*depth)),
                    Some(("点击返回此层级".into(), String::new(), *r)),
                    CursorKind::Pointer,
                );
            }
        }
        if contains(self.page_pill_rect, x, y) {
            return (
                Some(HitZone::PagePill),
                Some(("点击跳转页码".into(), String::new(), self.page_pill_rect)),
                CursorKind::Pointer,
            );
        }
        if contains(self.zoom_pill_rect, x, y) {
            return (
                Some(HitZone::ZoomPill),
                Some(("重置缩放为 100%".into(), "Ctrl+0".into(), self.zoom_pill_rect)),
                CursorKind::Pointer,
            );
        }
        if self.scrollbar_thumb.h > 0 && contains(self.scrollbar_track, x, y) {
            return (Some(HitZone::Scrollbar), None, CursorKind::Pointer);
        }
        if self.hscrollbar_thumb.w > 0 && contains(self.hscrollbar_track, x, y) {
            return (Some(HitZone::HScrollbar), None, CursorKind::Pointer);
        }
        for (r, idx, full_title) in &self.toc_items {
            if contains(*r, x, y) {
                let tip = full_title.as_ref().map(|t| (t.clone(), String::new(), *r));
                return (Some(HitZone::TocItem(*idx)), tip, CursorKind::Pointer);
            }
        }
        (None, None, CursorKind::Default)
    }

    fn brick_width(&self, b: &BrickSpec, show_labels: bool, m: &dyn Measure) -> i32 {
        let px = |v: i32| scale_px(v, self.scale);
        let base = px(34);
        if !show_labels {
            return base;
        }
        let st = TextStyle::sized(px(12));
        let tw = m.text_width(&b.label, &st);
        (px(10) + px(16) + px(5) + tw + px(10)).max(base)
    }

    fn draw_toolbar_button(
        &mut self,
        frame: &mut Frame,
        rect: Rect,
        b: &BrickSpec,
        show_labels: bool,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);
        let zone = HitZone::Brick(b.id.clone());
        let pressed = self.pressed_hit.as_ref() == Some(&zone);
        let hovered = self.hover_hit.as_ref() == Some(&zone);

        let fill = if pressed {
            Some(ui.surface_press)
        } else if b.active {
            Some(if hovered { ui.surface_hover } else { ui.accent_soft })
        } else if hovered {
            Some(ui.surface_hover)
        } else {
            None
        };
        let border = b.active.then(|| (mix(ui.accent, ui.border, 0.72), 1.0, Dash::Solid));
        if fill.is_some() || border.is_some() {
            ui_icons::rounded_box(frame, rect, px(6) as f32, fill, border);
        }

        let fg = if b.active {
            ui.accent
        } else if pressed || hovered {
            ui.text
        } else {
            ui.text_2
        };

        let icon_s = px(16);
        let stroke = (1.45 * self.scale).max(1.2);
        if show_labels {
            let ir = Rect::new(rect.x + px(9), rect.y + (rect.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, b.icon, fg, stroke);
            let st = TextStyle { bold: b.active, ..TextStyle::sized(px(12)).colored(fg) };
            let lh = m.line_height(&st);
            let tx = ir.right() + px(5);
            let ty = rect.y + (rect.h - lh) / 2;
            frame.text(Rect::new(tx, ty, (rect.right() - tx - px(6)).max(0), lh), b.label.clone(), st);
        } else {
            let ir = Rect::new(rect.x + (rect.w - icon_s) / 2, rect.y + (rect.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, b.icon, fg, stroke);
        }

        self.buttons.push((rect, zone, b.tip_title.clone(), b.tip_key.clone()));
    }

    fn draw_more_button(&mut self, frame: &mut Frame, rect: Rect, ui: &UiColors) {
        let px = |v: i32| scale_px(v, self.scale);
        let pressed = self.pressed_hit == Some(HitZone::MoreBtn);
        let hovered = self.hover_hit == Some(HitZone::MoreBtn);
        let fill = if pressed {
            Some(ui.surface_press)
        } else if self.more_open {
            Some(ui.accent_soft)
        } else if hovered {
            Some(ui.surface_hover)
        } else {
            None
        };
        if fill.is_some() {
            ui_icons::rounded_box(frame, rect, px(6) as f32, fill, None);
        }
        let fg = if self.more_open {
            ui.accent
        } else if pressed || hovered {
            ui.text
        } else {
            ui.text_2
        };
        let icon_s = px(16);
        let ir = Rect::new(rect.x + (rect.w - icon_s) / 2, rect.y + (rect.h - icon_s) / 2, icon_s, icon_s);
        ui_icons::draw(frame, ir, UiIcon::More, fg, (1.45 * self.scale).max(1.2));
        self.buttons.push((rect, HitZone::MoreBtn, "更多操作".into(), String::new()));
    }

    fn draw_settings_button(&mut self, frame: &mut Frame, rect: Rect, floating: bool, ui: &UiColors) {
        let px = |v: i32| scale_px(v, self.scale);
        let pressed = self.pressed_hit == Some(HitZone::SettingsBtn);
        let hovered = self.hover_hit == Some(HitZone::SettingsBtn);
        if floating {
            let shadow = Rect::new(rect.x, rect.y + px(1), rect.w, rect.h);
            ui_icons::rounded_box(frame, shadow, px(8) as f32, Some(ui.paper_shadow), None);
            let fill = if pressed {
                ui.surface_press
            } else if hovered {
                ui.surface_hover
            } else {
                ui.popover_bg
            };
            ui_icons::rounded_box(frame, rect, px(8) as f32, Some(fill), Some((ui.border_strong, 1.0, Dash::Solid)));
        } else if pressed {
            ui_icons::rounded_box(frame, rect, px(7) as f32, Some(ui.surface_press), None);
        } else if hovered {
            ui_icons::rounded_box(frame, rect, px(7) as f32, Some(ui.surface_hover), None);
        }
        let fg = if pressed || hovered { ui.text } else { ui.text_2 };
        let icon_s = px(16);
        let ir = Rect::new(rect.x + (rect.w - icon_s) / 2, rect.y + (rect.h - icon_s) / 2, icon_s, icon_s);
        ui_icons::draw(frame, ir, UiIcon::Gear, fg, (1.4 * self.scale).max(1.2));
        self.settings_rect = Some(rect);
        self.buttons.push((rect, HitZone::SettingsBtn, "自定义布局与设置".into(), "Ctrl+,".into()));
    }

    fn draw_sys_buttons(&self, frame: &mut Frame, maximized: bool, ui: &UiColors) {
        let px = |v: i32| scale_px(v, self.scale);
        let icon_s = px(12);
        let stroke = (1.25 * self.scale).max(1.1);
        for (i, (r, _)) in self.sys_btns.iter().enumerate() {
            let pressed = self.pressed_hit == Some(HitZone::SysBtn(i));
            let hovered = self.hover_hit == Some(HitZone::SysBtn(i));
            let fg = if i == 2 && (pressed || hovered) {
                let bg = if pressed { Color::hex(0xB22417) } else { Color::hex(0xC42B1C) };
                frame.fill(*r, bg);
                Color::WHITE
            } else {
                if pressed {
                    frame.fill(*r, ui.surface_press);
                } else if hovered {
                    frame.fill(*r, ui.surface_hover);
                }
                if pressed || hovered { ui.text } else { ui.text_2 }
            };
            let ir = Rect::new(r.x + (r.w - icon_s) / 2, r.y + (r.h - icon_s) / 2, icon_s, icon_s);
            match i {
                0 => ui_icons::draw(frame, ir, UiIcon::Minimize, fg, stroke),
                1 if maximized => draw_restore_icon(frame, ir, fg, stroke),
                1 => ui_icons::draw(frame, ir, UiIcon::Maximize, fg, stroke),
                _ => ui_icons::draw(frame, ir, UiIcon::Close, fg, stroke),
            }
        }
    }

    /// Draws the native 44px topbar "← 返回" capsule button at `left_x`, returning its right edge.
    fn draw_topbar_back_button(
        &mut self,
        frame: &mut Frame,
        left_x: i32,
        right_limit: i32,
        topbar_h: i32,
        force_compact: bool,
        ui: &UiColors,
        m: &dyn Measure,
    ) -> Option<i32> {
        let px = |v: i32| scale_px(v, self.scale);
        let avail = right_limit - left_x;
        if avail < px(30) {
            return None;
        }
        let btn_h = px(30);
        let btn_y = (topbar_h - btn_h) / 2;
        let icon_s = px(14);
        let label = "返回";
        let label_st = TextStyle::sized(px(12)).colored(ui.text);
        let label_w = m.text_width(label, &label_st);
        let full_w = px(8) + icon_s + px(4) + label_w + px(10);
        let (btn_w, show_label) = if !force_compact && avail >= full_w {
            (full_w, true)
        } else {
            (btn_h.min(avail), false)
        };
        let btn_r = Rect::new(left_x, btn_y, btn_w, btn_h);
        let pressed = self.pressed_hit == Some(HitZone::BackBtn);
        let hovered = self.hover_hit == Some(HitZone::BackBtn);
        let fill = if pressed {
            ui.surface_press
        } else if hovered {
            ui.surface_hover
        } else {
            ui.surface
        };
        ui_icons::rounded_box(
            frame,
            btn_r,
            px(7) as f32,
            Some(fill),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        let stroke = (1.45 * self.scale).max(1.2);
        if show_label {
            let ir = Rect::new(btn_r.x + px(8), btn_r.y + (btn_r.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, UiIcon::Back, ui.text, stroke);
            let lh = m.line_height(&label_st);
            let tx = ir.right() + px(4);
            let ty = btn_r.y + (btn_r.h - lh) / 2;
            frame.text(Rect::new(tx, ty, (btn_r.right() - tx - px(4)).max(0), lh), label, label_st);
        } else {
            let ir = Rect::new(btn_r.x + (btn_r.w - icon_s) / 2, btn_r.y + (btn_r.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, UiIcon::Back, ui.text, stroke);
        }

        self.buttons.push((btn_r, HitZone::BackBtn, "返回上一级".into(), "Backspace".into()));
        Some(btn_r.right())
    }

    /// Draws subtle compact `<` and `>` sibling-file switcher pills (24×24px) in the topbar,
    /// returning the right edge of the `>` button.
    fn draw_topbar_sibling_nav(
        &mut self,
        frame: &mut Frame,
        left_x: i32,
        topbar_h: i32,
        ui: &UiColors,
    ) -> i32 {
        let px = |v: i32| scale_px(v, self.scale);
        let btn_s = px(24);
        let btn_y = (topbar_h - btn_s) / 2;
        let gap = px(2);
        let icon_s = px(12);
        let stroke = (1.4 * self.scale).max(1.2);
        let prev_r = Rect::new(left_x, btn_y, btn_s, btn_s);
        let next_r = Rect::new(prev_r.right() + gap, btn_y, btn_s, btn_s);

        for (rect, zone, is_left, tip_title, tip_key) in [
            (prev_r, HitZone::PrevSibling, true, "上一个文件", "Alt+←"),
            (next_r, HitZone::NextSibling, false, "下一个文件", "Alt+→"),
        ] {
            let pressed = self.pressed_hit.as_ref() == Some(&zone);
            let hovered = self.hover_hit.as_ref() == Some(&zone);
            if pressed {
                ui_icons::rounded_box(frame, rect, px(6) as f32, Some(ui.surface_press), None);
            } else if hovered {
                ui_icons::rounded_box(frame, rect, px(6) as f32, Some(ui.surface_hover), None);
            }
            let fg = if pressed || hovered { ui.text } else { ui.text_muted };
            let ir = Rect::new(
                rect.x + (rect.w - icon_s) / 2,
                rect.y + (rect.h - icon_s) / 2,
                icon_s,
                icon_s,
            );
            draw_chevron_h(frame, ir, is_left, fg, stroke);
            self.buttons.push((rect, zone, tip_title.into(), tip_key.into()));
        }

        next_r.right()
    }

    fn draw_topbar_title(
        &mut self,
        frame: &mut Frame,
        left_x: i32,
        right_x: i32,
        topbar_h: i32,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);
        let cur_x = left_x;
        let in_subview = !ctx.subview_trail.is_empty();

        let avail = right_x - cur_x;
        if avail < px(32) {
            return;
        }
        let (icon_name, icon_dir) = match ctx.subview_trail.last() {
            Some(last) => (last.as_str(), ctx.doc_kind == "folder"),
            None => (
                ctx.title,
                ctx.doc_kind == "folder" || ctx.file_icon == FileIconKind::Folder,
            ),
        };
        let icon_s = px(20);
        let icon_r = Rect::new(cur_x, (topbar_h - icon_s) / 2, icon_s, icon_s);
        file_icons::draw_entry(frame, icon_r, icon_name, icon_dir, ui.dark);

        let mut text_x = icon_r.right() + px(8);
        if ctx.edit_dirty && right_x - text_x > px(40) {
            let dot = px(6).max(5);
            let dr = Rect::new(text_x, (topbar_h - dot) / 2, dot, dot);
            ui_icons::rounded_box(frame, dr, dot as f32 * 0.5, Some(ui.accent), None);
            text_x = dr.right() + px(6);
        }
        let text_avail = (right_x - text_x).max(0);
        if text_avail <= 0 {
            return;
        }

        let title_style = TextStyle { bold: true, ..TextStyle::sized(px(13)).colored(ui.text) };
        let meta_style = TextStyle::sized(px(11)).colored(ui.text_muted);

        let meta_gap = px(10);
        let meta_w = if ctx.meta.is_empty() { 0 } else { m.text_width(ctx.meta, &meta_style) };

        if !in_subview {
            let full_title_w = m.text_width(ctx.title, &title_style);

            let show_meta = !ctx.meta.is_empty() && text_avail > px(150);
            let title_max_w = if show_meta {
                if full_title_w + meta_gap + meta_w <= text_avail {
                    full_title_w
                } else {
                    let reserve = (meta_w + meta_gap).min(text_avail / 2);
                    (text_avail - reserve).max(px(64))
                }
            } else {
                text_avail
            };

            let shown_title = truncate_text(ctx.title, title_max_w, &title_style, m);
            let shown_title_w = m.text_width(&shown_title, &title_style).min(title_max_w);
            let title_lh = m.line_height(&title_style);
            let title_y = (topbar_h - title_lh) / 2;
            frame.text(Rect::new(text_x, title_y, shown_title_w + px(2), title_lh), shown_title, title_style);

            if show_meta {
                let mx = text_x + shown_title_w + meta_gap;
                let meta_avail = (right_x - mx).max(0);
                if meta_avail > px(36) {
                    let shown_meta = truncate_text(ctx.meta, meta_avail, &meta_style, m);
                    let meta_lh = m.line_height(&meta_style);
                    let meta_y = (topbar_h - meta_lh) / 2;
                    frame.text(Rect::new(mx, meta_y, meta_avail, meta_lh), shown_meta, meta_style);
                }
            }
            return;
        }

        // Breadcrumb title: clickable muted `outer / intermediate / ` prefix + bold current leaf filename.
        let mut prefix_items: Vec<(&str, Option<usize>)> = Vec::new();
        if !ctx.title.is_empty() {
            prefix_items.push((ctx.title, Some(0)));
        }
        let trail_len = ctx.subview_trail.len();
        for (i, seg) in ctx.subview_trail.iter().take(trail_len.saturating_sub(1)).enumerate() {
            let depth = i + 1;
            let parts: Vec<&str> = seg.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
            if parts.len() <= 1 {
                if let Some(&part) = parts.first() {
                    prefix_items.push((part, Some(depth)));
                }
            } else {
                for &part in &parts[..parts.len() - 1] {
                    prefix_items.push((part, None));
                }
                if let Some(&last_part) = parts.last() {
                    prefix_items.push((last_part, Some(depth)));
                }
            }
        }
        let last_parts: Vec<&str> = ctx
            .subview_trail
            .last()
            .map(|s| s.split(['/', '\\']).filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();
        let Some(&leaf) = last_parts.last() else {
            return;
        };
        if last_parts.len() > 1 {
            for &part in &last_parts[..last_parts.len() - 1] {
                prefix_items.push((part, None));
            }
        }

        let prefix_style = TextStyle::sized(px(13)).colored(ui.text_muted);
        let sep = " / ";
        let sep_w = m.text_width(sep, &prefix_style);
        let ell_prefix = "… / ";
        let ell_prefix_w = m.text_width(ell_prefix, &prefix_style);
        let leaf_w = m.text_width(leaf, &title_style);
        let seg_widths: Vec<i32> = prefix_items.iter().map(|(s, _)| m.text_width(s, &prefix_style)).collect();
        let full_prefix_w: i32 = seg_widths.iter().map(|&w| w + sep_w).sum();
        let full_crumb_w = full_prefix_w + leaf_w;

        let show_meta = !ctx.meta.is_empty()
            && text_avail > px(160)
            && (full_crumb_w + meta_gap + meta_w <= text_avail
                || ell_prefix_w + leaf_w + meta_gap + meta_w.min(text_avail / 3) <= text_avail);

        let crumb_budget = if show_meta {
            if full_crumb_w + meta_gap + meta_w <= text_avail {
                full_crumb_w
            } else {
                let reserve = (meta_w + meta_gap).min(text_avail / 2);
                (text_avail - reserve).max(ell_prefix_w + leaf_w).min(text_avail)
            }
        } else {
            text_avail
        };

        // Pick the longest suffix of `prefix_items` that fits cleanly alongside `leaf`.
        let mut draw_ellipsis = false;
        let mut start_idx = prefix_items.len();
        if !prefix_items.is_empty() && leaf_w < crumb_budget {
            if full_prefix_w + leaf_w <= crumb_budget {
                start_idx = 0;
            } else {
                let mut found = false;
                for skip in 1..prefix_items.len() {
                    let tail_w: i32 = seg_widths[skip..].iter().map(|&w| w + sep_w).sum();
                    if ell_prefix_w + tail_w + leaf_w <= crumb_budget {
                        draw_ellipsis = true;
                        start_idx = skip;
                        found = true;
                        break;
                    }
                }
                if !found && ell_prefix_w + leaf_w <= crumb_budget {
                    draw_ellipsis = true;
                    start_idx = prefix_items.len();
                }
            }
        }

        let mut draw_x = text_x;
        let plh = m.line_height(&prefix_style);
        let py = (topbar_h - plh) / 2;
        if draw_ellipsis {
            frame.text(Rect::new(draw_x, py, ell_prefix_w + px(2), plh), ell_prefix, prefix_style);
            draw_x += ell_prefix_w;
        }
        let pill_h = px(24);
        let pill_y = (topbar_h - pill_h) / 2;
        for i in start_idx..prefix_items.len() {
            let (label, maybe_depth) = prefix_items[i];
            let sw = seg_widths[i];
            let seg_style = if let Some(depth) = maybe_depth {
                let pad_x = px(3);
                let pill_x = (draw_x - pad_x).max(text_x - px(2));
                let pill_r = Rect::new(pill_x, pill_y, sw + (draw_x - pill_x) + pad_x, pill_h);
                let pressed = self.pressed_hit == Some(HitZone::Breadcrumb(depth));
                let hovered = self.hover_hit == Some(HitZone::Breadcrumb(depth));
                if pressed {
                    ui_icons::rounded_box(frame, pill_r, px(5) as f32, Some(ui.surface_press), None);
                } else if hovered {
                    ui_icons::rounded_box(frame, pill_r, px(5) as f32, Some(ui.surface_hover), None);
                }
                self.breadcrumb_hits.push((pill_r, depth));
                if pressed || hovered {
                    TextStyle::sized(px(13)).colored(ui.text)
                } else {
                    prefix_style
                }
            } else {
                prefix_style
            };
            frame.text(Rect::new(draw_x, py, sw + px(2), plh), label, seg_style);
            draw_x += sw;
            frame.text(Rect::new(draw_x, py, sep_w + px(2), plh), sep, prefix_style);
            draw_x += sep_w;
        }

        let leaf_avail = (text_x + crumb_budget - draw_x).max(0);
        let shown_leaf = truncate_text(leaf, leaf_avail, &title_style, m);
        let shown_leaf_w = m.text_width(&shown_leaf, &title_style).min(leaf_avail);
        let title_lh = m.line_height(&title_style);
        let title_y = (topbar_h - title_lh) / 2;
        frame.text(Rect::new(draw_x, title_y, shown_leaf_w + px(2), title_lh), shown_leaf, title_style);
        draw_x += shown_leaf_w;

        if show_meta {
            let mx = draw_x + meta_gap;
            let meta_avail = (right_x - mx).max(0);
            if meta_avail > px(36) {
                let shown_meta = truncate_text(ctx.meta, meta_avail, &meta_style, m);
                let meta_lh = m.line_height(&meta_style);
                let meta_y = (topbar_h - meta_lh) / 2;
                frame.text(Rect::new(mx, meta_y, meta_avail, meta_lh), shown_meta, meta_style);
            }
        }
    }

    fn draw_toc(
        &mut self,
        frame: &mut Frame,
        toc_rect: Rect,
        is_overlay: bool,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);

        // Elevated drawer edge shadow when narrow window overlays TOC over document.
        if is_overlay {
            let sh_w = px(4).max(3);
            let sh_x = match ctx.ui_cfg.toc_side {
                TocSide::Left => toc_rect.right(),
                TocSide::Right => toc_rect.x - sh_w,
            };
            frame.fill(Rect::new(sh_x, toc_rect.y, sh_w, toc_rect.h), ui.paper_shadow);
        }

        frame.fill(toc_rect, ui.toc_bg);

        // Inner edge divider and 6px drag resizer hitbox.
        let (border_x, resizer_x) = match ctx.ui_cfg.toc_side {
            TocSide::Left => (toc_rect.right() - 1, toc_rect.right() - px(3)),
            TocSide::Right => (toc_rect.x, toc_rect.x - px(3)),
        };
        let resizer_active = self.toc_resizing || self.hover_hit == Some(HitZone::TocResizer);
        if resizer_active {
            frame.fill(Rect::new(border_x, toc_rect.y, px(2).max(2), toc_rect.h), ui.accent);
        } else {
            frame.fill(Rect::new(border_x, toc_rect.y, 1, toc_rect.h), ui.border);
        }
        self.toc_resizer_rect = Rect::new(resizer_x, toc_rect.y, px(6).max(6), toc_rect.h);

        // 34px header row.
        let hdr_h = px(34);
        frame.fill(Rect::new(toc_rect.x, toc_rect.y + hdr_h - 1, toc_rect.w, 1), ui.border);
        let hdr_title = match ctx.doc_kind {
            "markdown" => "Markdown 大纲",
            "pdf" => "PDF 书签",
            "pptx" => "幻灯片目录",
            "html" => "网页大纲",
            _ => "文档目录",
        };
        let hdr_style = TextStyle { bold: true, ..TextStyle::sized(px(12)).colored(ui.text_2) };
        let hdr_lh = m.line_height(&hdr_style);
        let hdr_y = toc_rect.y + (hdr_h - hdr_lh) / 2;
        frame.text(Rect::new(toc_rect.x + px(12), hdr_y, (toc_rect.w - px(80)).max(px(40)), hdr_lh), hdr_title, hdr_style);

        let key_style = TextStyle { align: Align::Right, ..TextStyle::sized(px(10)).colored(ui.text_muted) };
        let key_lh = m.line_height(&key_style);
        let key_y = toc_rect.y + (hdr_h - key_lh) / 2;
        if toc_rect.w >= px(165) {
            frame.text(Rect::new(toc_rect.x + px(8), key_y, toc_rect.w - px(18), key_lh), "Ctrl+Shift+L", key_style);
        }

        // Scrollable outline body.
        let body_top = toc_rect.y + hdr_h;
        let bottom_pad = if ctx.ui_cfg.settings_pos == SettingsPos::BottomLeft
            && ctx.ui_cfg.toc_side == TocSide::Left
            && self.rail_rect.is_none()
        {
            px(48)
        } else {
            px(8)
        };
        let body_bottom = (toc_rect.bottom() - bottom_pad).max(body_top);
        let body_h = (body_bottom - body_top).max(0);

        let row_h = px(28);
        let row_gap = px(2);
        let step = row_h + row_gap;
        let top_pad = px(6);
        let content_h = top_pad + ctx.outline.len() as i32 * step + px(6);
        self.toc_max_scroll = (content_h - body_h).max(0);
        self.toc_scroll = self.toc_scroll.clamp(0, self.toc_max_scroll);

        for (idx, item) in ctx.outline.iter().enumerate() {
            let y = body_top + top_pad + idx as i32 * step - self.toc_scroll;
            if y + row_h <= body_top {
                continue;
            }
            if y >= body_bottom {
                break;
            }
            // Clip pill vertically to the scroll viewport so rows never bleed into the header.
            let vis_top = y.max(body_top);
            let vis_bot = (y + row_h).min(body_bottom);
            if vis_bot - vis_top < px(10) {
                continue;
            }
            let pill = Rect::new(toc_rect.x + px(6), y, (toc_rect.w - px(12)).max(0), row_h);
            let hit_rect = Rect::new(pill.x, vis_top, pill.w, vis_bot - vis_top);

            let is_active = ctx.active_outline == Some(idx);
            let is_pressed = self.pressed_hit == Some(HitZone::TocItem(idx));
            let is_hovered = self.hover_hit == Some(HitZone::TocItem(idx));
            if is_pressed {
                ui_icons::rounded_box(frame, hit_rect, px(5) as f32, Some(ui.surface_press), None);
                if is_active {
                    let stripe_h = (hit_rect.h - px(10)).max(px(6));
                    let stripe = Rect::new(hit_rect.x + px(3), hit_rect.y + (hit_rect.h - stripe_h) / 2, px(3).max(2), stripe_h);
                    ui_icons::rounded_box(frame, stripe, 1.5, Some(ui.accent), None);
                }
            } else if is_active {
                ui_icons::rounded_box(frame, hit_rect, px(5) as f32, Some(ui.accent_soft), None);
                let stripe_h = (hit_rect.h - px(10)).max(px(6));
                let stripe = Rect::new(hit_rect.x + px(3), hit_rect.y + (hit_rect.h - stripe_h) / 2, px(3).max(2), stripe_h);
                ui_icons::rounded_box(frame, stripe, 1.5, Some(ui.accent), None);
            } else if is_hovered {
                ui_icons::rounded_box(frame, hit_rect, px(5) as f32, Some(ui.surface_hover), None);
            }

            let indent = (item.level.saturating_sub(1).min(3) as i32) * px(12);
            let sb_pad_r = if self.toc_max_scroll > 0 { px(12) } else { px(8) };
            let tx = pill.x + px(12) + indent;
            let tw = (pill.right() - tx - sb_pad_r).max(0);
            let mut full_tip: Option<String> = None;
            if tw > px(12) {
                let col = if is_active {
                    ui.accent
                } else if is_hovered || item.level <= 1 {
                    ui.text
                } else {
                    ui.text_2
                };
                let st = TextStyle { bold: is_active, ..TextStyle::sized(px(12)).colored(col) };
                let lh = m.line_height(&st);
                let ty = y + (row_h - lh) / 2;
                let text_top = ty.max(body_top);
                let text_h = (ty + lh).min(body_bottom) - text_top;
                if text_h > 0 {
                    let label = truncate_text(&item.title, tw, &st, m);
                    if label != item.title {
                        full_tip = Some(item.title.clone());
                    }
                    frame.text(Rect::new(tx, text_top, tw, text_h), label, st);
                }
            }

            self.toc_items.push((hit_rect, idx, full_tip));
        }

        // Subtle 4px rounded vertical scrollbar on right edge of TOC when content overflows.
        if self.toc_max_scroll > 0 && body_h > px(24) && content_h > 0 {
            let sb_pad = px(4);
            let track_h = (body_h - sb_pad * 2).max(1);
            let track_y = body_top + sb_pad;
            let thumb_h = ((body_h as f64 / content_h as f64) * track_h as f64)
                .round()
                .clamp(px(20) as f64, track_h as f64) as i32;
            let travel = (track_h - thumb_h).max(0);
            let ratio = (self.toc_scroll as f64 / self.toc_max_scroll as f64).clamp(0.0, 1.0);
            let thumb_y = track_y + (ratio * travel as f64).round() as i32;
            let bar_w = px(4).max(3);
            let thumb_x = toc_rect.right() - bar_w - px(2);
            ui_icons::rounded_box(
                frame,
                Rect::new(thumb_x, thumb_y, bar_w, thumb_h),
                bar_w as f32 * 0.5,
                Some(ui.scroll_thumb),
                None,
            );
        }
    }

    fn draw_search_capsule(
        &mut self,
        frame: &mut Frame,
        doc_rect: Rect,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);
        if doc_rect.w < px(160) || doc_rect.h < px(52) {
            return;
        }
        let target_w = if ctx.can_filter_search { px(396) } else { px(316) };
        let min_w = if ctx.can_filter_search { px(196) } else { px(156) };
        let cap_w = target_w.min((doc_rect.w - px(28)).max(min_w));
        let cap_h = px(36);
        let cap_x = (doc_rect.right() - px(18) - cap_w).max(doc_rect.x + px(8));
        let cap_y = doc_rect.y + px(10);
        let cap = Rect::new(cap_x, cap_y, cap_w, cap_h);
        self.search_rect = Some(cap);

        // Soft shadow + themed rounded capsule (subtle accent border when focused, zero native focus ring).
        let shadow = Rect::new(cap.x + 1, cap.y + px(2), cap.w, cap.h);
        ui_icons::rounded_box(frame, shadow, px(9) as f32, Some(ui.paper_shadow), None);
        let border_col = if ctx.search_focused {
            mix(ui.accent, ui.border_strong, 0.45)
        } else {
            ui.border_strong
        };
        ui_icons::rounded_box(
            frame,
            cap,
            px(9) as f32,
            Some(ui.popover_bg),
            Some((border_col, 1.0, Dash::Solid)),
        );

        let btn_s = px(24);
        let btn_y = cap.y + (cap.h - btn_s) / 2;
        let btn_gap = px(2);
        let close_r = Rect::new(cap.right() - px(6) - btn_s, btn_y, btn_s, btn_s);
        let next_r = Rect::new(close_r.x - btn_gap - btn_s, btn_y, btn_s, btn_s);
        let prev_r = Rect::new(next_r.x - btn_gap - btn_s, btn_y, btn_s, btn_s);
        self.search_prev_rect = prev_r;
        self.search_next_rect = next_r;
        self.search_close_rect = close_r;

        // Subtle separator between right controls and navigation buttons.
        let sep_x = prev_r.x - px(5);
        let sep_h = px(16);
        frame.fill(Rect::new(sep_x, cap.y + (cap.h - sep_h) / 2, 1, sep_h), ui.border);

        // Optional compact "仅看匹配" filter toggle pill for folder/archive listings (F2).
        let mut right_edge = sep_x - px(4);
        if ctx.can_filter_search && cap.w >= px(240) {
            let flabel = "仅看匹配";
            let pressed = self.pressed_hit == Some(HitZone::SearchFilter);
            let hovered = self.hover_hit == Some(HitZone::SearchFilter);
            let fg = if ctx.search_filter_active {
                ui.accent_fg
            } else if pressed || hovered {
                ui.text
            } else {
                ui.text_2
            };
            let fst = TextStyle {
                align: Align::Center,
                bold: ctx.search_filter_active,
                ..TextStyle::sized(px(11)).colored(fg)
            };
            let flh = m.line_height(&fst);
            let pill_w = m.text_width(flabel, &fst) + px(14);
            let pill_h = (flh + px(6)).max(px(22)).min(cap.h - px(10));
            let pill_x = sep_x - px(6) - pill_w;
            if pill_x >= cap.x + px(96) {
                let pill_y = cap.y + (cap.h - pill_h) / 2;
                let pill_r = Rect::new(pill_x, pill_y, pill_w, pill_h);
                let (fill, border) = if ctx.search_filter_active {
                    let f = if pressed {
                        mix(ui.accent, ui.text, 0.2)
                    } else if hovered {
                        mix(ui.accent, ui.win_bg, 0.12)
                    } else {
                        ui.accent
                    };
                    (f, None)
                } else {
                    let f = if pressed {
                        ui.surface_press
                    } else if hovered {
                        ui.surface_hover
                    } else {
                        ui.surface
                    };
                    (f, Some((ui.border_strong, 1.0, Dash::Solid)))
                };
                ui_icons::rounded_box(
                    frame,
                    pill_r,
                    (pill_h as f32 * 0.5).min(px(11) as f32),
                    Some(fill),
                    border,
                );
                frame.text(Rect::new(pill_r.x, pill_r.y + (pill_r.h - flh) / 2, pill_r.w, flh), flabel, fst);
                self.search_filter_rect = pill_r;
                right_edge = pill_r.x - px(4);
            }
        }

        // Match count badge when query is non-empty.
        let mut badge_left = right_edge;
        if !ctx.search_query.is_empty() {
            let (badge_text, badge_col) = match ctx.search_match {
                Some((cur, total)) if total > 0 => (format!("{cur} / {total}"), ui.text_2),
                _ => ("无结果".to_string(), mix(ui.danger_hover, ui.text_muted, 0.35)),
            };
            let bst = TextStyle { align: Align::Right, ..TextStyle::sized(px(11)).colored(badge_col) };
            let bw = m.text_width(&badge_text, &bst) + px(4);
            let blh = m.line_height(&bst);
            let badge_right = right_edge - px(3);
            badge_left = (badge_right - bw).max(cap.x + px(80));
            let avail_bw = (badge_right - badge_left).max(0);
            if avail_bw > px(16) {
                frame.text(
                    Rect::new(badge_left, cap.y + (cap.h - blh) / 2, avail_bw, blh),
                    badge_text,
                    bst,
                );
            }
        }

        // Magnifier icon + query text input (with live IME composition underline).
        let icon_s = px(14);
        let icon_r = Rect::new(cap.x + px(10), cap.y + (cap.h - icon_s) / 2, icon_s, icon_s);
        let stroke = (1.35 * self.scale).max(1.15);
        let icon_col = if ctx.search_focused { ui.accent } else { ui.text_muted };
        draw_magnifier_icon(frame, icon_r, icon_col, stroke);

        let input_x = icon_r.right() + px(7);
        let input_right = (badge_left - px(4)).max(input_x + px(12));
        self.search_input_rect = Rect::new(
            cap.x + px(5),
            cap.y + px(4),
            (input_right - (cap.x + px(5))).max(px(20)),
            cap.h - px(8),
        );

        let input_w = (input_right - input_x - px(2)).max(0);
        let caret_w = px(2).max(1);
        let caret_h = (cap.h - px(16)).max(px(12));
        let caret_y = cap.y + (cap.h - caret_h) / 2;

        if ctx.search_query.is_empty() && ctx.ime_comp.is_empty() {
            let ph_st = TextStyle::sized(px(12)).colored(ui.text_muted);
            let ph_lh = m.line_height(&ph_st);
            let shown_ph = truncate_text("搜索内容...", input_w, &ph_st, m);
            frame.text(Rect::new(input_x, cap.y + (cap.h - ph_lh) / 2, input_w, ph_lh), shown_ph, ph_st);
            if ctx.search_focused {
                frame.fill(Rect::new(input_x, caret_y, caret_w, caret_h), ui.accent);
            }
            self.search_ime_anchor = Some((
                input_x.clamp(cap.x + px(8), cap.right() - px(8)),
                cap.bottom() + px(4),
            ));
        } else {
            let txt_st = TextStyle::sized(px(12)).colored(ui.text);
            let txt_lh = m.line_height(&txt_st);
            let ty = cap.y + (cap.h - txt_lh) / 2;
            let full;
            let combined = if ctx.ime_comp.is_empty() {
                ctx.search_query
            } else {
                full = format!("{}{}", ctx.search_query, ctx.ime_comp);
                full.as_str()
            };
            let shown = tail_text(combined, (input_w - caret_w - px(2)).max(0), &txt_st, m);
            let (committed, comp) = if ctx.ime_comp.is_empty() {
                (shown.as_str(), "")
            } else if shown.len() >= ctx.ime_comp.len() {
                let split = shown.len() - ctx.ime_comp.len();
                if shown.is_char_boundary(split) {
                    (&shown[..split], &shown[split..])
                } else {
                    ("", shown.as_str())
                }
            } else {
                ("", shown.as_str())
            };

            let cw = if committed.is_empty() {
                0
            } else {
                m.text_width(committed, &txt_st).min(input_w)
            };
            if ctx.search_focused && ctx.search_select_all && comp.is_empty() {
                let sel_r = Rect::new(
                    input_x - px(2),
                    cap.y + px(7),
                    (cw + px(4)).min(input_w + px(4)),
                    (cap.h - px(14)).max(px(14)),
                );
                ui_icons::rounded_box(frame, sel_r, px(3) as f32, Some(ui.accent_soft), None);
            }
            if !committed.is_empty() {
                frame.text(Rect::new(input_x, ty, input_w, txt_lh), committed, txt_st);
            }

            let mut comp_w = 0;
            if !comp.is_empty() {
                let comp_x = input_x + cw;
                let comp_avail = (input_right - comp_x - px(2)).max(0);
                if comp_avail > 0 {
                    comp_w = m.text_width(comp, &txt_st).min(comp_avail);
                    frame.text(Rect::new(comp_x, ty, comp_avail, txt_lh), comp, txt_st);
                    let ul_h = ((1.4 * self.scale).round() as i32).max(1);
                    let ul_y = (ty + txt_lh).min(cap.bottom() - px(4));
                    frame.fill(Rect::new(comp_x, ul_y, comp_w.max(px(4)), ul_h), ui.accent);
                }
            }

            if ctx.search_focused && (!ctx.search_select_all || !comp.is_empty()) {
                let cx = (input_x + cw + comp_w + px(1)).min(input_right - caret_w);
                frame.fill(Rect::new(cx, caret_y, caret_w, caret_h), ui.accent);
            }
            let anchor_x = (input_x + cw).clamp(cap.x + px(8), cap.right() - px(8));
            self.search_ime_anchor = Some((anchor_x, cap.bottom() + px(4)));
        }

        // Prev ↑, Next ↓, Close × buttons.
        let has_hits = ctx.search_match.is_some_and(|(_, total)| total > 0);
        let btn_icon_s = px(12);
        for (rect, zone, kind) in [
            (prev_r, HitZone::SearchPrev, 0u8),
            (next_r, HitZone::SearchNext, 1u8),
            (close_r, HitZone::SearchClose, 2u8),
        ] {
            let pressed = self.pressed_hit.as_ref() == Some(&zone);
            let hovered = self.hover_hit.as_ref() == Some(&zone);
            if pressed {
                ui_icons::rounded_box(frame, rect, px(5) as f32, Some(ui.surface_press), None);
            } else if hovered {
                ui_icons::rounded_box(frame, rect, px(5) as f32, Some(ui.surface_hover), None);
            }
            let fg = if kind < 2 && !has_hits {
                ui.text_muted
            } else if pressed || hovered {
                ui.text
            } else {
                ui.text_2
            };
            let ir = Rect::new(
                rect.x + (rect.w - btn_icon_s) / 2,
                rect.y + (rect.h - btn_icon_s) / 2,
                btn_icon_s,
                btn_icon_s,
            );
            match kind {
                0 => draw_chevron_v(frame, ir, true, fg, stroke),
                1 => draw_chevron_v(frame, ir, false, fg, stroke),
                _ => ui_icons::draw(frame, ir, UiIcon::Close, fg, stroke),
            }
        }
    }

    fn draw_context_menu(
        &mut self,
        frame: &mut Frame,
        pos: (i32, i32),
        is_image: bool,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);

        enum CtxIcon {
            Ui(UiIcon),
            Search,
            Info,
        }
        enum CtxRow {
            Item {
                icon: CtxIcon,
                title: &'static str,
                key: &'static str,
                active: bool,
                enabled: bool,
                action: ChromeAction,
            },
            Sep,
        }

        let mut rows: Vec<CtxRow> = Vec::new();
        if ctx.has_selection {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Copy),
                title: "复制选中内容",
                key: "Ctrl+C",
                active: false,
                enabled: true,
                action: ChromeAction::CopySelection,
            });
            if ctx.is_grid_selection {
                rows.push(CtxRow::Item {
                    icon: CtxIcon::Ui(UiIcon::Copy),
                    title: "复制为 Markdown 表格",
                    key: "",
                    active: false,
                    enabled: true,
                    action: ChromeAction::CopyMarkdownTable,
                });
            }
        } else if is_image {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Copy),
                title: "复制图片",
                key: "Ctrl+C",
                active: false,
                enabled: true,
                action: ChromeAction::CopyImage,
            });
            if ctx.can_ocr {
                rows.push(CtxRow::Item {
                    icon: CtxIcon::Ui(UiIcon::Ocr),
                    title: if ctx.ocr_running { "正在识别文字..." } else { "识别图中文字 (OCR)" },
                    key: "O",
                    active: self.ocr_open || ctx.ocr_running,
                    enabled: !ctx.ocr_running,
                    action: ChromeAction::RunOcr,
                });
            }
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Rotate),
                title: "向右旋转 90°",
                key: "R",
                active: false,
                enabled: true,
                action: ChromeAction::Brick("img_rotate".into()),
            });
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Fit),
                title: "透明棋盘格",
                key: "B",
                active: ctx.image_checker,
                enabled: true,
                action: ChromeAction::Brick("img_checker".into()),
            });
            rows.push(CtxRow::Item {
                icon: CtxIcon::Info,
                title: "查看图片信息",
                key: "I",
                active: self.exif_open,
                enabled: true,
                action: ChromeAction::ToggleExifInfo,
            });
        } else if ctx.doc_kind == "video" {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Copy),
                title: "复制当前视频帧",
                key: "Ctrl+C",
                active: false,
                enabled: true,
                action: ChromeAction::CopyImage,
            });
        }
        if ctx.supports_edit {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Edit),
                title: if ctx.edit_mode { "退出编辑模式" } else { "编辑此文档" },
                key: "Ctrl+E",
                active: ctx.edit_mode,
                enabled: true,
                action: ChromeAction::ToggleEdit,
            });
            if ctx.edit_dirty {
                rows.push(CtxRow::Item {
                    icon: CtxIcon::Ui(UiIcon::Save),
                    title: "保存更改",
                    key: "Ctrl+S",
                    active: false,
                    enabled: true,
                    action: ChromeAction::SaveDoc,
                });
            }
        }
        if ctx.doc_kind == "pdf" || ctx.docx_exact_mode == Some(true) {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Copy),
                title: "复制当前页为图片",
                key: "Ctrl+Shift+C",
                active: false,
                enabled: true,
                action: ChromeAction::CopyPdfPageImage,
            });
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::Rotate),
                title: "向右旋转 90°",
                key: "R",
                active: false,
                enabled: true,
                action: ChromeAction::Brick("img_rotate".into()),
            });
        }
        rows.push(CtxRow::Item {
            icon: CtxIcon::Ui(UiIcon::Copy),
            title: "复制文件路径",
            key: "",
            active: false,
            enabled: true,
            action: ChromeAction::CopyFilePath,
        });
        rows.push(CtxRow::Item {
            icon: CtxIcon::Ui(UiIcon::OpenDoc),
            title: "用默认应用打开",
            key: "Enter",
            active: false,
            enabled: !ctx.in_archive_subview,
            action: ChromeAction::Brick("open".into()),
        });
        rows.push(CtxRow::Item {
            icon: CtxIcon::Ui(UiIcon::Folder),
            title: "在资源管理器中定位",
            key: "Ctrl+L",
            active: false,
            enabled: !ctx.in_archive_subview,
            action: ChromeAction::Brick("folder".into()),
        });
        rows.push(CtxRow::Sep);
        rows.push(CtxRow::Item {
            icon: CtxIcon::Search,
            title: "查找内容",
            key: "Ctrl+F",
            active: false,
            enabled: true,
            action: ChromeAction::OpenSearch,
        });
        if ctx.html_rendered_mode.is_some() {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::DocMode),
                title: "切换网页视图 / HTML 源码",
                key: "M",
                active: ctx.html_rendered_mode == Some(true),
                enabled: true,
                action: ChromeAction::ToggleHtmlMode,
            });
        }
        if ctx.doc_kind == "text" || ctx.html_rendered_mode == Some(false) {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::DocMode),
                title: "切换自动换行",
                key: "Alt+Z",
                active: false,
                enabled: true,
                action: ChromeAction::ToggleWrap,
            });
        }
        if ctx.can_toggle_hex {
            rows.push(CtxRow::Item {
                icon: CtxIcon::Ui(UiIcon::DocMode),
                title: if ctx.is_hex { "返回常规预览" } else { "以十六进制 (Hex) 查看" },
                key: "Ctrl+Shift+H",
                active: ctx.is_hex,
                enabled: true,
                action: ChromeAction::ToggleHexMode,
            });
        }
        rows.push(CtxRow::Item {
            icon: CtxIcon::Ui(UiIcon::Layout),
            title: "自定义布局与设置...",
            key: "Ctrl+,",
            active: false,
            enabled: true,
            action: ChromeAction::OpenSettings,
        });

        let row_h = px(32);
        let sep_h = px(9);
        let pad_v = px(6);
        let popup_w = px(264).min((ctx.client_w - px(16)).max(px(160)));
        let popup_h: i32 = pad_v * 2
            + rows
                .iter()
                .map(|r| match r {
                    CtxRow::Item { .. } => row_h,
                    CtxRow::Sep => sep_h,
                })
                .sum::<i32>();

        let raw_x = if pos.0 + popup_w + px(8) > ctx.client_w {
            pos.0 - popup_w
        } else {
            pos.0
        };
        let raw_y = if pos.1 + popup_h + px(8) > ctx.client_h {
            pos.1 - popup_h
        } else {
            pos.1
        };
        let popup_x = raw_x.clamp(px(8), (ctx.client_w - popup_w - px(8)).max(px(8)));
        let popup_y = raw_y.clamp(px(8), (ctx.client_h - popup_h - px(8)).max(px(8)));
        let popup = Rect::new(popup_x, popup_y, popup_w, popup_h);
        self.context_menu_rect = Some(popup);

        // Soft shadow + rounded menu container matching `more_popup`.
        let shadow = Rect::new(popup.x + 1, popup.y + px(2), popup.w, popup.h);
        ui_icons::rounded_box(frame, shadow, px(8) as f32, Some(ui.paper_shadow), None);
        ui_icons::rounded_box(
            frame,
            popup,
            px(8) as f32,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        let mut y = popup.y + pad_v;
        let icon_s = px(15);
        let stroke = (1.35 * self.scale).max(1.15);
        let mut item_idx = 0usize;
        for row in rows {
            match row {
                CtxRow::Sep => {
                    frame.fill(Rect::new(popup.x + px(10), y + sep_h / 2, popup.w - px(20), 1), ui.border);
                    y += sep_h;
                }
                CtxRow::Item { icon, title, key, active, enabled, action } => {
                    let r = Rect::new(popup.x + px(5), y, popup.w - px(10), row_h);
                    let hovered = enabled && self.hover_hit == Some(HitZone::ContextItem(item_idx));
                    if hovered {
                        ui_icons::rounded_box(frame, r, px(5) as f32, Some(ui.surface_hover), None);
                    } else if active && enabled {
                        ui_icons::rounded_box(frame, r, px(5) as f32, Some(ui.accent_soft), None);
                    }

                    let fg = if !enabled {
                        ui.text_muted
                    } else if active {
                        ui.accent
                    } else {
                        ui.text
                    };
                    let icon_col = if !enabled {
                        ui.text_muted
                    } else if active {
                        ui.accent
                    } else {
                        ui.text_2
                    };
                    let ir = Rect::new(r.x + px(9), r.y + (r.h - icon_s) / 2, icon_s, icon_s);
                    match icon {
                        CtxIcon::Ui(ic) => ui_icons::draw(frame, ir, ic, icon_col, stroke),
                        CtxIcon::Search => draw_magnifier_icon(frame, ir, icon_col, stroke),
                        CtxIcon::Info => draw_info_icon(frame, ir, icon_col, stroke),
                    }

                    let key_style = TextStyle { align: Align::Right, ..TextStyle::sized(px(11)).colored(ui.text_muted) };
                    let key_w = if key.is_empty() { 0 } else { m.text_width(key, &key_style) + px(10) };

                    let title_style = TextStyle { bold: active && enabled, ..TextStyle::sized(px(12)).colored(fg) };
                    let lh = m.line_height(&title_style);
                    let tx = ir.right() + px(9);
                    let tw = (r.right() - tx - key_w - px(8)).max(px(20));
                    let shown = truncate_text(title, tw, &title_style, m);
                    frame.text(Rect::new(tx, r.y + (r.h - lh) / 2, tw, lh), shown, title_style);

                    if !key.is_empty() {
                        let klh = m.line_height(&key_style);
                        frame.text(
                            Rect::new(r.right() - key_w - px(8), r.y + (r.h - klh) / 2, key_w, klh),
                            key,
                            key_style,
                        );
                    }

                    self.context_menu_items.push((r, action, enabled));
                    item_idx += 1;
                    y += row_h;
                }
            }
        }
    }

    fn draw_more_popup(
        &mut self,
        frame: &mut Frame,
        anchor: Rect,
        overflow_bricks: &[BrickSpec],
        is_image: bool,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);

        enum MenuIcon {
            Ui(UiIcon),
            Help,
        }
        enum MenuRow {
            Item { icon: MenuIcon, title: String, key: String, active: bool, action: ChromeAction },
            Sep,
        }

        let mut rows: Vec<MenuRow> = Vec::new();
        for b in overflow_bricks {
            rows.push(MenuRow::Item {
                icon: MenuIcon::Ui(b.icon),
                title: b.tip_title.clone(),
                key: b.tip_key.clone(),
                active: b.active,
                action: ChromeAction::Brick(b.id.clone()),
            });
        }
        if is_image {
            if !rows.is_empty() {
                rows.push(MenuRow::Sep);
            }
            if ctx.can_ocr {
                rows.push(MenuRow::Item {
                    icon: MenuIcon::Ui(UiIcon::Ocr),
                    title: "识别图中文字 (OCR)".into(),
                    key: "O".into(),
                    active: self.ocr_open || ctx.ocr_running,
                    action: ChromeAction::RunOcr,
                });
            }
            rows.push(MenuRow::Item {
                icon: MenuIcon::Ui(UiIcon::Rotate),
                title: "向右旋转 90°".into(),
                key: "R".into(),
                active: false,
                action: ChromeAction::Brick("img_rotate".into()),
            });
            rows.push(MenuRow::Item {
                icon: MenuIcon::Ui(UiIcon::Fit),
                title: "透明棋盘格".into(),
                key: "B".into(),
                active: ctx.image_checker,
                action: ChromeAction::Brick("img_checker".into()),
            });
        } else if ctx.doc_kind == "pdf" || ctx.docx_exact_mode == Some(true) {
            if !rows.is_empty() {
                rows.push(MenuRow::Sep);
            }
            rows.push(MenuRow::Item {
                icon: MenuIcon::Ui(UiIcon::Copy),
                title: "复制当前页为图片".into(),
                key: "Ctrl+Shift+C".into(),
                active: false,
                action: ChromeAction::CopyPdfPageImage,
            });
            rows.push(MenuRow::Item {
                icon: MenuIcon::Ui(UiIcon::Rotate),
                title: "向右旋转 90°".into(),
                key: "R".into(),
                active: false,
                action: ChromeAction::Brick("img_rotate".into()),
            });
        }
        if ctx.supports_edit {
            if !rows.is_empty() {
                rows.push(MenuRow::Sep);
            }
            if ctx.edit_mode || ctx.edit_dirty {
                rows.push(MenuRow::Item {
                    icon: MenuIcon::Ui(UiIcon::Save),
                    title: "保存修改".into(),
                    key: "Ctrl+S".into(),
                    active: ctx.edit_dirty,
                    action: ChromeAction::SaveDoc,
                });
                rows.push(MenuRow::Item {
                    icon: MenuIcon::Ui(UiIcon::Check),
                    title: "完成编辑".into(),
                    key: "Esc".into(),
                    active: false,
                    action: ChromeAction::DoneEdit,
                });
            } else {
                rows.push(MenuRow::Item {
                    icon: MenuIcon::Ui(UiIcon::Edit),
                    title: "编辑模式".into(),
                    key: "Ctrl+E".into(),
                    active: false,
                    action: ChromeAction::ToggleEdit,
                });
            }
        }
        if !rows.is_empty() {
            rows.push(MenuRow::Sep);
        }
        rows.push(MenuRow::Item {
            icon: MenuIcon::Ui(UiIcon::Layout),
            title: "进入自定义布局...".into(),
            key: "Ctrl+,".into(),
            active: false,
            action: ChromeAction::OpenSettings,
        });
        rows.push(MenuRow::Item {
            icon: MenuIcon::Help,
            title: "快捷键速查".into(),
            key: "? / F1".into(),
            active: self.help_open,
            action: ChromeAction::ToggleHelpOverlay,
        });

        let row_h = px(32);
        let sep_h = px(9);
        let pad_v = px(6);
        let popup_w = px(228).min((ctx.client_w - px(16)).max(px(150)));
        let popup_h: i32 = pad_v * 2
            + rows
                .iter()
                .map(|r| match r {
                    MenuRow::Item { .. } => row_h,
                    MenuRow::Sep => sep_h,
                })
                .sum::<i32>();

        let (raw_x, raw_y) = match ctx.ui_cfg.toolbar_pos {
            ToolbarPos::BottomCenter => (anchor.right() - popup_w, anchor.y - popup_h - px(6)),
            ToolbarPos::LeftRail => (anchor.right() + px(8), anchor.y),
            ToolbarPos::TopRight => (anchor.right() - popup_w, anchor.bottom() + px(4)),
            ToolbarPos::TopLeft => (anchor.x, anchor.bottom() + px(4)),
        };
        let popup_x = raw_x.clamp(px(8), (ctx.client_w - popup_w - px(8)).max(px(8)));
        let popup_y = raw_y.clamp(px(8), (ctx.client_h - popup_h - px(8)).max(px(8)));
        let popup = Rect::new(popup_x, popup_y, popup_w, popup_h);
        self.more_popup_rect = Some(popup);

        // Soft shadow + rounded menu container.
        let shadow = Rect::new(popup.x + 1, popup.y + px(2), popup.w, popup.h);
        ui_icons::rounded_box(frame, shadow, px(8) as f32, Some(ui.paper_shadow), None);
        ui_icons::rounded_box(
            frame,
            popup,
            px(8) as f32,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        let mut y = popup.y + pad_v;
        let icon_s = px(15);
        let stroke = (1.35 * self.scale).max(1.15);
        let mut item_idx = 0usize;
        for row in rows {
            match row {
                MenuRow::Sep => {
                    frame.fill(Rect::new(popup.x + px(10), y + sep_h / 2, popup.w - px(20), 1), ui.border);
                    y += sep_h;
                }
                MenuRow::Item { icon, title, key, active, action } => {
                    let r = Rect::new(popup.x + px(5), y, popup.w - px(10), row_h);
                    let hovered = self.hover_hit == Some(HitZone::MoreItem(item_idx));
                    if hovered {
                        ui_icons::rounded_box(frame, r, px(5) as f32, Some(ui.surface_hover), None);
                    } else if active {
                        ui_icons::rounded_box(frame, r, px(5) as f32, Some(ui.accent_soft), None);
                    }

                    let fg = if active { ui.accent } else { ui.text };
                    let icon_col = if active { ui.accent } else { ui.text_2 };
                    let ir = Rect::new(r.x + px(9), r.y + (r.h - icon_s) / 2, icon_s, icon_s);
                    match icon {
                        MenuIcon::Ui(ic) => ui_icons::draw(frame, ir, ic, icon_col, stroke),
                        MenuIcon::Help => draw_help_icon(frame, ir, icon_col, stroke),
                    }

                    let key_style = TextStyle { align: Align::Right, ..TextStyle::sized(px(11)).colored(ui.text_muted) };
                    let key_w = if key.is_empty() { 0 } else { m.text_width(&key, &key_style) + px(10) };

                    let title_style = TextStyle { bold: active, ..TextStyle::sized(px(12)).colored(fg) };
                    let lh = m.line_height(&title_style);
                    let tx = ir.right() + px(9);
                    let tw = (r.right() - tx - key_w - px(8)).max(px(20));
                    let shown = truncate_text(&title, tw, &title_style, m);
                    frame.text(Rect::new(tx, r.y + (r.h - lh) / 2, tw, lh), shown, title_style);

                    if !key.is_empty() {
                        let klh = m.line_height(&key_style);
                        frame.text(
                            Rect::new(r.right() - key_w - px(8), r.y + (r.h - klh) / 2, key_w, klh),
                            key,
                            key_style,
                        );
                    }

                    self.more_items.push((r, action));
                    item_idx += 1;
                    y += row_h;
                }
            }
        }
    }

    fn draw_exif_card(
        &mut self,
        frame: &mut Frame,
        doc_rect: Rect,
        top_y: i32,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);
        let card_w = px(328).min((self.client_w - px(24)).max(px(210)));
        let hdr_h = px(38);
        let row_h = px(26);
        let pad_v = px(8);
        let base_y = match self.search_rect {
            Some(sr) => sr.bottom() + px(8),
            None => top_y.max(doc_rect.y) + px(12),
        };
        let avail_h = (self.client_h - base_y - px(16)).max(hdr_h + row_h + pad_v * 2);
        let row_count = self.exif_rows.len().max(1);
        let max_rows = ((avail_h - hdr_h - pad_v * 2) / row_h).max(1) as usize;
        let shown_rows = row_count.min(max_rows);
        let card_h = hdr_h + pad_v * 2 + shown_rows as i32 * row_h;

        let raw_x = if doc_rect.w > px(160) {
            doc_rect.right() - card_w - px(16)
        } else {
            (self.client_w - card_w) / 2
        };
        let card_x = raw_x.clamp(px(8), (self.client_w - card_w - px(8)).max(px(8)));
        let card_y = base_y.clamp(px(8), (self.client_h - card_h - px(8)).max(px(8)));
        let card = Rect::new(card_x, card_y, card_w, card_h);
        self.exif_card_rect = Some(card);

        // Soft drop shadow + rounded themed popover card.
        let shadow = Rect::new(card.x + 1, card.y + px(3), card.w, card.h);
        ui_icons::rounded_box(frame, shadow, px(10) as f32, Some(ui.paper_shadow), None);
        ui_icons::rounded_box(
            frame,
            card,
            px(10) as f32,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        // Header: icon + title + × close button.
        let icon_s = px(15);
        let stroke = (1.35 * self.scale).max(1.15);
        let icon_r = Rect::new(card.x + px(13), card.y + (hdr_h - icon_s) / 2, icon_s, icon_s);
        draw_info_icon(frame, icon_r, ui.text_2, stroke);

        let close_s = px(24);
        let close_r = Rect::new(card.right() - px(8) - close_s, card.y + (hdr_h - close_s) / 2, close_s, close_s);
        self.exif_close_rect = close_r;
        let close_hovered = self.hover_hit == Some(HitZone::ExifClose);
        let close_pressed = self.pressed_hit == Some(HitZone::ExifClose);
        if close_pressed {
            ui_icons::rounded_box(frame, close_r, px(6) as f32, Some(ui.surface_press), None);
        } else if close_hovered {
            ui_icons::rounded_box(frame, close_r, px(6) as f32, Some(ui.surface_hover), None);
        }
        let close_icon_s = px(11);
        let close_ir = Rect::new(
            close_r.x + (close_r.w - close_icon_s) / 2,
            close_r.y + (close_r.h - close_icon_s) / 2,
            close_icon_s,
            close_icon_s,
        );
        ui_icons::draw(
            frame,
            close_ir,
            UiIcon::Close,
            if close_hovered || close_pressed { ui.text } else { ui.text_2 },
            stroke,
        );

        let title_st = TextStyle { bold: true, ..TextStyle::sized(px(13)).colored(ui.text) };
        let title_lh = m.line_height(&title_st);
        let tx = icon_r.right() + px(8);
        let tw = (close_r.x - tx - px(8)).max(px(40));
        let shown_title = truncate_text("图片与 EXIF 信息", tw, &title_st, m);
        frame.text(Rect::new(tx, card.y + (hdr_h - title_lh) / 2, tw, title_lh), shown_title, title_st);

        frame.fill(Rect::new(card.x + 1, card.y + hdr_h - 1, card.w - 2, 1), ui.border);

        // Key-value metadata rows.
        let mut y = card.y + hdr_h + pad_v;
        if self.exif_rows.is_empty() {
            let empty_st = TextStyle::sized(px(12)).colored(ui.text_muted);
            let lh = m.line_height(&empty_st);
            frame.text(
                Rect::new(card.x + px(14), y + (row_h - lh) / 2, (card.w - px(28)).max(0), lh),
                "未检测到可用图片元数据",
                empty_st,
            );
            return;
        }

        let label_st = TextStyle::sized(px(11)).colored(ui.text_muted);
        let val_st = TextStyle::sized(px(12)).colored(ui.text);
        let label_lh = m.line_height(&label_st);
        let val_lh = m.line_height(&val_st);
        let label_w = px(82).min((card.w - px(36)) / 3);
        let val_x = card.x + px(14) + label_w + px(8);
        let val_w = (card.right() - px(14) - val_x).max(px(40));

        for (label, value) in self.exif_rows.iter().take(shown_rows) {
            let shown_l = truncate_text(label, label_w, &label_st, m);
            let shown_v = truncate_text(value, val_w, &val_st, m);
            frame.text(Rect::new(card.x + px(14), y + (row_h - label_lh) / 2, label_w, label_lh), shown_l, label_st);
            frame.text(Rect::new(val_x, y + (row_h - val_lh) / 2, val_w, val_lh), shown_v, val_st);
            y += row_h;
        }
    }

    fn draw_help_overlay(
        &mut self,
        frame: &mut Frame,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);

        // Translucent scrim behind the centered modal card.
        let scrim_alpha: u8 = if ui.dark { 140 } else { 72 };
        let scrim = Arc::new(Bitmap {
            alpha: true,
            width: 1,
            height: 1,
            bgrx: vec![0, 0, 0, scrim_alpha],
        });
        frame.items.push(Item::Bitmap {
            rect: Rect::new(0, 0, ctx.client_w, ctx.client_h),
            bitmap: scrim,
        });

        // Two balanced shortcut columns (computed before card_h so single-column & short windows size accurately).
        const LEFT_GROUPS: &[(&str, &[(&str, &str)])] = &[
            (
                "通用与导航",
                &[
                    ("Space", "开关预览 / 暂停媒体"),
                    ("Ctrl+Alt+Space", "全局预览剪贴板"),
                    ("Esc", "关闭浮层或窗口"),
                    ("Alt+←/→", "切换上 / 下一个文件"),
                    ("P", "置顶独立窗口"),
                    ("T", "切换深浅主题"),
                    ("Ctrl+,", "自定义布局与设置"),
                ],
            ),
            (
                "编辑与查找",
                &[
                    ("双击 / Ctrl+E", "就地编辑 Markdown / 文本"),
                    ("Ctrl+S", "原子保存修改"),
                    ("Ctrl+F", "文内搜索（支持中文）"),
                    ("Ctrl+=/-/0", "缩放 / 复位"),
                    ("Ctrl+Shift+L", "展开 / 收起大纲"),
                ],
            ),
        ];
        const RIGHT_GROUPS: &[(&str, &[(&str, &str)])] = &[
            (
                "格式专属",
                &[
                    ("O", "图片离线 OCR 取字"),
                    ("Ctrl+Shift+C", "PDF 复制当前页为图片"),
                    ("M", "Office 精确页 / HTML / 静音"),
                    ("R / B / 1", "旋转 / 棋盘格 / 1:1 像素"),
                    ("I", "图片与 EXIF 信息"),
                    ("S / [ / ]", "音视频倍速调节"),
                    ("Ctrl+Shift+H", "十六进制 (Hex) 视图"),
                    ("Alt+Z", "切换自动换行"),
                ],
            ),
            (
                "文件与列表",
                &[
                    ("Enter", "打开选中项 / 默认应用"),
                    ("Backspace", "返回上一级目录"),
                    ("Ctrl+L", "在资源管理器中定位"),
                    ("F5 / ? / F1", "重新加载 / 快捷键速查"),
                ],
            ),
        ];

        let two_col = ctx.client_w >= px(520);
        let hdr_h = px(44);
        let sec_h = px(22);
        let row_h = px(25);
        let group_gap = px(10);
        let body_pad_top = px(12);
        let body_pad_bot = px(14);
        let groups_h = |groups: &[(&str, &[(&str, &str)])]| -> i32 {
            let mut h = 0i32;
            for (i, (_, items)) in groups.iter().enumerate() {
                if i > 0 {
                    h += group_gap;
                }
                h += sec_h + items.len() as i32 * row_h;
            }
            h
        };
        let left_h = groups_h(LEFT_GROUPS);
        let right_h = groups_h(RIGHT_GROUPS);
        let content_h = if two_col {
            left_h.max(right_h)
        } else {
            left_h + group_gap + right_h
        };
        let ideal_h = hdr_h + body_pad_top + content_h + body_pad_bot;
        let card_w = (if two_col { px(560) } else { px(340) }).min((ctx.client_w - px(28)).max(px(220)));
        let card_h = ideal_h.min((ctx.client_h - px(28)).max(px(180)));
        let card_x = ((ctx.client_w - card_w) / 2).max(px(8));
        let card_y = ((ctx.client_h - card_h) / 2).max(px(8));
        let card = Rect::new(card_x, card_y, card_w, card_h);
        self.help_card_rect = Some(card);

        // Soft drop shadow + rounded modal surface.
        let shadow = Rect::new(card.x + px(1), card.y + px(4), card.w, card.h);
        ui_icons::rounded_box(frame, shadow, px(12) as f32, Some(ui.paper_shadow), None);
        ui_icons::rounded_box(
            frame,
            card,
            px(12) as f32,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        // Header bar.
        let stroke = (1.35 * self.scale).max(1.15);
        let icon_s = px(16);
        let icon_r = Rect::new(card.x + px(16), card.y + (hdr_h - icon_s) / 2, icon_s, icon_s);
        draw_help_icon(frame, icon_r, ui.accent, stroke);

        let close_s = px(26);
        let close_r = Rect::new(card.right() - px(10) - close_s, card.y + (hdr_h - close_s) / 2, close_s, close_s);
        self.help_close_rect = close_r;
        let close_hovered = self.hover_hit == Some(HitZone::HelpClose);
        let close_pressed = self.pressed_hit == Some(HitZone::HelpClose);
        if close_pressed {
            ui_icons::rounded_box(frame, close_r, px(6) as f32, Some(ui.surface_press), None);
        } else if close_hovered {
            ui_icons::rounded_box(frame, close_r, px(6) as f32, Some(ui.surface_hover), None);
        }
        let close_icon_s = px(11);
        let close_ir = Rect::new(
            close_r.x + (close_r.w - close_icon_s) / 2,
            close_r.y + (close_r.h - close_icon_s) / 2,
            close_icon_s,
            close_icon_s,
        );
        ui_icons::draw(
            frame,
            close_ir,
            UiIcon::Close,
            if close_hovered || close_pressed { ui.text } else { ui.text_2 },
            stroke,
        );

        let title_st = TextStyle { bold: true, ..TextStyle::sized(px(14)).colored(ui.text) };
        let title_lh = m.line_height(&title_st);
        let tx = icon_r.right() + px(8);
        let title_max_w = (close_r.x - tx - px(8)).max(px(20));
        let shown_title = truncate_text("快捷键速查", title_max_w, &title_st, m);
        let title_w = m.text_width(&shown_title, &title_st).min(title_max_w);
        frame.text(Rect::new(tx, card.y + (hdr_h - title_lh) / 2, title_w + px(4), title_lh), shown_title, title_st);

        let hint_x = tx + title_w + px(12);
        let hint_avail = close_r.x - hint_x - px(8);
        if hint_avail > px(90) {
            let hint_st = TextStyle::sized(px(11)).colored(ui.text_muted);
            let hint_lh = m.line_height(&hint_st);
            let shown_hint = truncate_text("按 Esc / ? / F1 或点击空白处关闭", hint_avail, &hint_st, m);
            frame.text(Rect::new(hint_x, card.y + (hdr_h - hint_lh) / 2, hint_avail, hint_lh), shown_hint, hint_st);
        }

        frame.fill(Rect::new(card.x + 1, card.y + hdr_h - 1, card.w - 2, 1), ui.border);

        let sec_st = TextStyle { bold: true, ..TextStyle::sized(px(11)).colored(ui.text_2) };
        let sec_lh = m.line_height(&sec_st);
        let key_st = TextStyle {
            family: Family::Mono,
            align: Align::Center,
            ..TextStyle::sized(px(10)).colored(ui.text)
        };
        let key_lh = m.line_height(&key_st);
        let desc_st = TextStyle::sized(px(11)).colored(ui.text_2);
        let desc_lh = m.line_height(&desc_st);
        let body_top = card.y + hdr_h + body_pad_top;
        let body_bot = (card.bottom() - body_pad_bot).max(body_top);
        let body_h = (body_bot - body_top).max(0);
        self.help_max_scroll = (content_h - body_h).max(0);
        self.help_scroll = self.help_scroll.clamp(0, self.help_max_scroll);
        let scroll_y = self.help_scroll;

        let draw_column = |frame: &mut Frame,
                           col_x: i32,
                           col_w: i32,
                           mut y: i32,
                           groups: &[(&str, &[(&str, &str)])]| {
            for (g_idx, (title, items)) in groups.iter().enumerate() {
                if g_idx > 0 {
                    y += group_gap;
                }
                if y >= body_top && y + sec_h <= body_bot {
                    let bar_h = px(11).min(sec_h - px(6));
                    ui_icons::rounded_box(
                        frame,
                        Rect::new(col_x, y + (sec_h - bar_h) / 2, px(3).max(2), bar_h),
                        1.5,
                        Some(ui.accent),
                        None,
                    );
                    frame.text(
                        Rect::new(col_x + px(8), y + (sec_h - sec_lh) / 2, (col_w - px(8)).max(0), sec_lh),
                        *title,
                        sec_st,
                    );
                }
                y += sec_h;

                for (k, desc) in *items {
                    if y >= body_top && y + row_h <= body_bot {
                        let max_kw = (col_w * 46 / 100).max(px(64));
                        let kw = (m.text_width(k, &key_st) + px(12)).min(max_kw);
                        let kh = (key_lh + px(5)).max(px(19)).min(row_h - px(3));
                        let kr = Rect::new(col_x, y + (row_h - kh) / 2, kw, kh);
                        ui_icons::rounded_box(
                            frame,
                            kr,
                            px(4) as f32,
                            Some(ui.surface),
                            Some((ui.border_strong, 1.0, Dash::Solid)),
                        );
                        let shown_k = truncate_text(k, (kr.w - px(6)).max(px(12)), &key_st, m);
                        frame.text(Rect::new(kr.x, kr.y + (kr.h - key_lh) / 2, kr.w, key_lh), shown_k, key_st);

                        let dx = kr.right() + px(9);
                        let dw = (col_x + col_w - dx).max(0);
                        if dw > px(16) {
                            let shown_d = truncate_text(desc, dw, &desc_st, m);
                            frame.text(Rect::new(dx, y + (row_h - desc_lh) / 2, dw, desc_lh), shown_d, desc_st);
                        }
                    }
                    y += row_h;
                }
            }
            y
        };

        let pad_x = px(18);
        let pad_r = if self.help_max_scroll > 0 { pad_x + px(6) } else { pad_x };
        if two_col {
            let col_gap = px(24);
            let col_w = ((card.w - pad_x - pad_r - col_gap) / 2).max(px(80));
            let left_x = card.x + pad_x;
            let right_x = left_x + col_w + col_gap;
            let div_x = left_x + col_w + col_gap / 2;
            frame.fill(Rect::new(div_x, body_top, 1, body_h.max(0)), ui.border);
            draw_column(frame, left_x, col_w, body_top - scroll_y, LEFT_GROUPS);
            draw_column(frame, right_x, col_w, body_top - scroll_y, RIGHT_GROUPS);
        } else {
            let col_w = (card.w - pad_x - pad_r).max(px(80));
            let next_y = draw_column(frame, card.x + pad_x, col_w, body_top - scroll_y, LEFT_GROUPS);
            draw_column(frame, card.x + pad_x, col_w, next_y + group_gap, RIGHT_GROUPS);
        }

        // Subtle 4px rounded scrollbar on the right edge when shortcut content overflows vertically.
        if self.help_max_scroll > 0 && body_h > px(24) && content_h > 0 {
            let sb_pad = px(2);
            let track_y = body_top + sb_pad;
            let track_h = (body_h - sb_pad * 2).max(1);
            let thumb_h = ((body_h as f64 / content_h as f64) * track_h as f64)
                .round()
                .clamp(px(20) as f64, track_h as f64) as i32;
            let travel = (track_h - thumb_h).max(0);
            let ratio = (self.help_scroll as f64 / self.help_max_scroll as f64).clamp(0.0, 1.0);
            let thumb_y = track_y + (ratio * travel as f64).round() as i32;
            let bar_w = px(4).max(3);
            let thumb_x = card.right() - bar_w - px(5);
            ui_icons::rounded_box(
                frame,
                Rect::new(thumb_x, thumb_y, bar_w, thumb_h),
                bar_w as f32 * 0.5,
                Some(ui.scroll_thumb),
                None,
            );
        }
    }

    /// Draws the contextual right-side Edit / Save + Done cluster to the left of `right_cursor`.
    fn draw_topbar_edit_cluster(
        &mut self,
        frame: &mut Frame,
        right_cursor: i32,
        topbar_h: i32,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) -> i32 {
        let px = |v: i32| scale_px(v, self.scale);
        let btn_h = px(28);
        let btn_y = (topbar_h - btn_h) / 2;
        let icon_s = px(14);
        let stroke = (1.4 * self.scale).max(1.2);
        let compact = ctx.client_w < px(560)
            || ((ctx.ui_cfg.toolbar_pos == ToolbarPos::TopRight || !ctx.subview_trail.is_empty())
                && ctx.client_w < px(640));
        let mut cursor = right_cursor;

        if ctx.edit_mode || ctx.edit_dirty {
            // Right button: Done / exit edit mode (`完成`).
            let done_st = TextStyle::sized(px(12)).colored(ui.text);
            let done_label = "完成";
            let done_w = if compact {
                px(30)
            } else {
                px(8) + icon_s + px(4) + m.text_width(done_label, &done_st) + px(10)
            };
            let done_r = Rect::new(cursor - done_w, btn_y, done_w, btn_h);
            let done_pressed = self.pressed_hit == Some(HitZone::DoneEditBtn);
            let done_hovered = self.hover_hit == Some(HitZone::DoneEditBtn);
            let done_fill = if done_pressed {
                ui.surface_press
            } else if done_hovered {
                ui.surface_hover
            } else {
                ui.surface
            };
            ui_icons::rounded_box(
                frame,
                done_r,
                px(6) as f32,
                Some(done_fill),
                Some((ui.border_strong, 1.0, Dash::Solid)),
            );
            if compact {
                let ir = Rect::new(done_r.x + (done_r.w - icon_s) / 2, done_r.y + (done_r.h - icon_s) / 2, icon_s, icon_s);
                ui_icons::draw(frame, ir, UiIcon::Check, ui.text, stroke);
            } else {
                let ir = Rect::new(done_r.x + px(8), done_r.y + (done_r.h - icon_s) / 2, icon_s, icon_s);
                ui_icons::draw(frame, ir, UiIcon::Check, ui.text, stroke);
                let lh = m.line_height(&done_st);
                let tx = ir.right() + px(4);
                frame.text(Rect::new(tx, done_r.y + (done_r.h - lh) / 2, (done_r.right() - tx - px(4)).max(0), lh), done_label, done_st);
            }
            self.buttons.push((done_r, HitZone::DoneEditBtn, "退出编辑模式".into(), "Esc".into()));
            cursor = done_r.x - px(5);

            // Left button: Save (`保存`, accent-highlighted when dirty).
            let save_label = if ctx.edit_dirty { "保存" } else { "已保存" };
            let save_fg = if ctx.edit_dirty { ui.accent_fg } else { ui.text_muted };
            let save_st = TextStyle { bold: ctx.edit_dirty, ..TextStyle::sized(px(12)).colored(save_fg) };
            let save_w = if compact {
                px(30)
            } else {
                px(8) + icon_s + px(4) + m.text_width(save_label, &save_st) + px(10)
            };
            let save_r = Rect::new(cursor - save_w, btn_y, save_w, btn_h);
            let save_pressed = self.pressed_hit == Some(HitZone::SaveBtn);
            let save_hovered = self.hover_hit == Some(HitZone::SaveBtn);
            if ctx.edit_dirty {
                let fill = if save_pressed {
                    mix(ui.accent, Color::BLACK, 0.14)
                } else if save_hovered {
                    mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.14)
                } else {
                    ui.accent
                };
                ui_icons::rounded_box(frame, save_r, px(6) as f32, Some(fill), None);
            } else {
                let fill = if save_hovered { ui.surface_hover } else { ui.surface };
                ui_icons::rounded_box(
                    frame,
                    save_r,
                    px(6) as f32,
                    Some(fill),
                    Some((ui.border, 1.0, Dash::Solid)),
                );
            }
            if compact {
                let ir = Rect::new(save_r.x + (save_r.w - icon_s) / 2, save_r.y + (save_r.h - icon_s) / 2, icon_s, icon_s);
                ui_icons::draw(frame, ir, UiIcon::Save, save_fg, stroke);
            } else {
                let ir = Rect::new(save_r.x + px(8), save_r.y + (save_r.h - icon_s) / 2, icon_s, icon_s);
                ui_icons::draw(frame, ir, UiIcon::Save, save_fg, stroke);
                let lh = m.line_height(&save_st);
                let tx = ir.right() + px(4);
                frame.text(Rect::new(tx, save_r.y + (save_r.h - lh) / 2, (save_r.right() - tx - px(4)).max(0), lh), save_label, save_st);
            }
            self.buttons.push((save_r, HitZone::SaveBtn, "保存更改".into(), "Ctrl+S".into()));
            return save_r.x - px(8);
        }

        // Clean reading state: subtle single "编辑" pill button.
        let edit_st = TextStyle::sized(px(12)).colored(ui.text);
        let edit_label = "编辑";
        let edit_w = if compact {
            px(30)
        } else {
            px(8) + icon_s + px(4) + m.text_width(edit_label, &edit_st) + px(10)
        };
        let edit_r = Rect::new(cursor - edit_w, btn_y, edit_w, btn_h);
        let pressed = self.pressed_hit == Some(HitZone::EditToggle);
        let hovered = self.hover_hit == Some(HitZone::EditToggle);
        let fill = if pressed {
            Some(ui.surface_press)
        } else if hovered {
            Some(ui.surface_hover)
        } else {
            Some(ui.surface)
        };
        ui_icons::rounded_box(
            frame,
            edit_r,
            px(6) as f32,
            fill,
            Some((if hovered { ui.text_muted } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        let fg = if pressed || hovered { ui.text } else { ui.text_2 };
        if compact {
            let ir = Rect::new(edit_r.x + (edit_r.w - icon_s) / 2, edit_r.y + (edit_r.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, UiIcon::Edit, fg, stroke);
        } else {
            let ir = Rect::new(edit_r.x + px(8), edit_r.y + (edit_r.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, UiIcon::Edit, fg, stroke);
            let st = edit_st.colored(fg);
            let lh = m.line_height(&st);
            let tx = ir.right() + px(4);
            frame.text(Rect::new(tx, edit_r.y + (edit_r.h - lh) / 2, (edit_r.right() - tx - px(4)).max(0), lh), edit_label, st);
        }
        self.buttons.push((
            edit_r,
            HitZone::EditToggle,
            "编辑文档（也可直接双击段落）".into(),
            "Ctrl+E".into(),
        ));
        edit_r.x - px(8)
    }

    /// Draws the compact contextual OCR button on the right side of the topbar when previewing an image.
    fn draw_topbar_ocr_button(
        &mut self,
        frame: &mut Frame,
        right_cursor: i32,
        topbar_h: i32,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) -> i32 {
        let px = |v: i32| scale_px(v, self.scale);
        let btn_h = px(28);
        let btn_y = (topbar_h - btn_h) / 2;
        let icon_s = px(14);
        let stroke = (1.4 * self.scale).max(1.2);
        let compact = ctx.client_w < px(520);
        let active = ctx.ocr_running || self.ocr_open;
        let label = if ctx.ocr_running { "识别中..." } else { "OCR" };
        let fg = if active { ui.accent } else { ui.text_2 };
        let st = TextStyle { bold: active, ..TextStyle::sized(px(12)).colored(fg) };
        let btn_w = if compact {
            px(30)
        } else {
            px(8) + icon_s + px(4) + m.text_width(label, &st) + px(10)
        };
        let btn_r = Rect::new(right_cursor - btn_w, btn_y, btn_w, btn_h);
        let pressed = self.pressed_hit == Some(HitZone::OcrBtn);
        let hovered = self.hover_hit == Some(HitZone::OcrBtn);
        let fill = if pressed {
            ui.surface_press
        } else if active {
            ui.accent_soft
        } else if hovered {
            ui.surface_hover
        } else {
            ui.surface
        };
        let border = if active { mix(ui.accent, ui.border, 0.65) } else { ui.border_strong };
        ui_icons::rounded_box(frame, btn_r, px(6) as f32, Some(fill), Some((border, 1.0, Dash::Solid)));
        let fg = if active {
            ui.accent
        } else if pressed || hovered {
            ui.text
        } else {
            ui.text_2
        };
        if compact {
            let ir = Rect::new(btn_r.x + (btn_r.w - icon_s) / 2, btn_r.y + (btn_r.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, UiIcon::Ocr, fg, stroke);
        } else {
            let ir = Rect::new(btn_r.x + px(8), btn_r.y + (btn_r.h - icon_s) / 2, icon_s, icon_s);
            ui_icons::draw(frame, ir, UiIcon::Ocr, fg, stroke);
            let lh = m.line_height(&st);
            let tx = ir.right() + px(4);
            frame.text(Rect::new(tx, btn_r.y + (btn_r.h - lh) / 2, (btn_r.right() - tx - px(4)).max(0), lh), label, st.colored(fg));
        }
        self.buttons.push((btn_r, HitZone::OcrBtn, "离线识别图中文字 (OCR)".into(), "O".into()));
        btn_r.x - px(8)
    }

    /// Draws the themed floating popover card showing recognized offline OCR text with one-click copy.
    fn draw_ocr_card(
        &mut self,
        frame: &mut Frame,
        doc_rect: Rect,
        top_y: i32,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);
        let card_w = px(380).min((self.client_w - px(24)).max(px(230)));
        let hdr_h = px(40);
        let pad_x = px(14);
        let pad_v = px(10);
        let body_st = TextStyle::sized(px(12)).colored(ui.text);
        let lh = m.line_height(&body_st).max(px(18));
        let line_gap = px(4);
        let line_step = lh + line_gap;
        let inner_w = (card_w - pad_x * 2 - px(8)).max(px(120));
        let scale_tenths = (self.scale * 10.0).round() as i32;

        // Reuse cached wrapped lines so mouse moves never re-measure OCR text.
        let cache_hit = self
            .ocr_wrap_cache
            .as_ref()
            .is_some_and(|(t, w, s, _)| *w == inner_w && *s == scale_tenths && t == &self.ocr_text);
        if !cache_hit {
            let (lines, capped) = wrap_ocr_text(&self.ocr_text, inner_w, &body_st, m, 200);
            self.ocr_wrap_cache = Some((self.ocr_text.clone(), inner_w, scale_tenths, lines));
            self.ocr_wrap_capped = capped;
        }
        let line_count = self.ocr_wrap_cache.as_ref().map_or(0, |c| c.3.len());
        let capped = self.ocr_wrap_capped;

        let content_h = line_count as i32 * line_step + if capped { lh + px(4) } else { 0 };
        let max_ideal_body = 14 * line_step + if capped { lh + px(4) } else { 0 };
        let desired_card_h = hdr_h + pad_v * 2 + content_h.min(max_ideal_body);
        let base_y = match self.search_rect {
            Some(sr) => sr.bottom() + px(8),
            None => top_y.max(doc_rect.y) + px(12),
        };
        let max_card_h = (self.client_h - base_y - px(16)).max(hdr_h + px(60));
        let card_h = desired_card_h.min(max_card_h);
        let card_x = (doc_rect.right() - card_w - px(16))
            .clamp(px(8), (self.client_w - card_w - px(8)).max(px(8)));
        let card_y = base_y.clamp(px(8), (self.client_h - card_h - px(8)).max(px(8)));
        let card = Rect::new(card_x, card_y, card_w, card_h);
        self.ocr_card_rect = Some(card);

        let shadow = Rect::new(card.x + 1, card.y + px(3), card.w, card.h);
        ui_icons::rounded_box(frame, shadow, px(10) as f32, Some(ui.paper_shadow), None);
        ui_icons::rounded_box(
            frame,
            card,
            px(10) as f32,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        let stroke = (1.35 * self.scale).max(1.15);
        let icon_s = px(15);
        let icon_r = Rect::new(card.x + px(13), card.y + (hdr_h - icon_s) / 2, icon_s, icon_s);
        ui_icons::draw(frame, icon_r, UiIcon::Ocr, ui.accent, stroke);

        // Close button (`×`).
        let close_s = px(24);
        let close_r = Rect::new(card.right() - px(8) - close_s, card.y + (hdr_h - close_s) / 2, close_s, close_s);
        self.ocr_close_rect = close_r;
        let close_hot = self.hover_hit == Some(HitZone::OcrClose) || self.pressed_hit == Some(HitZone::OcrClose);
        if close_hot {
            ui_icons::rounded_box(frame, close_r, px(6) as f32, Some(ui.surface_hover), None);
        }
        let cis = px(11);
        ui_icons::draw(
            frame,
            Rect::new(close_r.x + (close_r.w - cis) / 2, close_r.y + (close_r.h - cis) / 2, cis, cis),
            UiIcon::Close,
            if close_hot { ui.text } else { ui.text_2 },
            stroke,
        );

        // Primary "复制全部" button.
        let copy_st = TextStyle { align: Align::Center, bold: true, ..TextStyle::sized(px(11)).colored(ui.accent_fg) };
        let copy_label = "复制全部";
        let copy_w = m.text_width(copy_label, &copy_st) + px(18);
        let copy_h = px(24);
        let copy_r = Rect::new(close_r.x - px(6) - copy_w, card.y + (hdr_h - copy_h) / 2, copy_w, copy_h);
        self.ocr_copy_rect = copy_r;
        let copy_hot = self.hover_hit == Some(HitZone::OcrCopyAll);
        let copy_fill = if self.pressed_hit == Some(HitZone::OcrCopyAll) {
            mix(ui.accent, Color::BLACK, 0.14)
        } else if copy_hot {
            mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.14)
        } else {
            ui.accent
        };
        ui_icons::rounded_box(frame, copy_r, px(6) as f32, Some(copy_fill), None);
        let clh = m.line_height(&copy_st);
        frame.text(Rect::new(copy_r.x, copy_r.y + (copy_r.h - clh) / 2, copy_r.w, clh), copy_label, copy_st);

        let title_st = TextStyle { bold: true, ..TextStyle::sized(px(13)).colored(ui.text) };
        let tlh = m.line_height(&title_st);
        let tx = icon_r.right() + px(8);
        let title_w = (copy_r.x - tx - px(8)).max(px(20));
        let shown_title = truncate_text("文字识别 (OCR)", title_w, &title_st, m);
        frame.text(
            Rect::new(tx, card.y + (hdr_h - tlh) / 2, title_w, tlh),
            shown_title,
            title_st,
        );
        frame.fill(Rect::new(card.x + 1, card.y + hdr_h - 1, card.w - 2, 1), ui.border);

        let body_top = card.y + hdr_h + pad_v;
        let body_bot = (card.bottom() - pad_v).max(body_top);
        let body_h = (body_bot - body_top).max(0);
        self.ocr_max_scroll = (content_h - body_h).max(0);
        self.ocr_scroll = self.ocr_scroll.clamp(0, self.ocr_max_scroll);

        let mut y = body_top - self.ocr_scroll;
        if let Some((_, _, _, wrapped)) = &self.ocr_wrap_cache {
            for line in wrapped {
                if y >= body_top && y + lh <= body_bot {
                    frame.text(Rect::new(card.x + pad_x, y, inner_w, lh), line.clone(), body_st);
                }
                y += line_step;
            }
        }
        if capped && y >= body_top && y + lh <= body_bot {
            let hint_st = TextStyle::sized(px(11)).colored(ui.text_muted);
            let shown_hint = truncate_text(
                "已达 200 行显示上限，点击「复制全部」获取完整文字",
                inner_w,
                &hint_st,
                m,
            );
            frame.text(
                Rect::new(card.x + pad_x, y, inner_w, m.line_height(&hint_st)),
                shown_hint,
                hint_st,
            );
        }

        // Subtle 4px rounded scrollbar on the right edge when OCR text overflows vertically.
        if self.ocr_max_scroll > 0 && body_h > px(24) && content_h > 0 {
            let sb_pad = px(2);
            let track_y = body_top + sb_pad;
            let track_h = (body_h - sb_pad * 2).max(1);
            let thumb_h = ((body_h as f64 / content_h as f64) * track_h as f64)
                .round()
                .clamp(px(20) as f64, track_h as f64) as i32;
            let travel = (track_h - thumb_h).max(0);
            let ratio = (self.ocr_scroll as f64 / self.ocr_max_scroll as f64).clamp(0.0, 1.0);
            let thumb_y = track_y + (ratio * travel as f64).round() as i32;
            let bar_w = px(4).max(3);
            let thumb_x = card.right() - bar_w - px(4);
            ui_icons::rounded_box(
                frame,
                Rect::new(thumb_x, thumb_y, bar_w, thumb_h),
                bar_w as f32 * 0.5,
                Some(ui.scroll_thumb),
                None,
            );
        }
    }

    /// Draws the centered themed confirmation modal for unsaved edits or save conflicts.
    fn draw_prompt_modal(
        &mut self,
        frame: &mut Frame,
        ctx: &ChromeContext<'_>,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let Some(p) = &self.prompt else { return };
        let px = |v: i32| scale_px(v, self.scale);
        let scrim_a: u8 = if ui.dark { 145 } else { 76 };
        let scrim = Arc::new(Bitmap {
            alpha: true,
            width: 1,
            height: 1,
            bgrx: vec![0, 0, 0, scrim_a],
        });
        frame.items.push(Item::Bitmap {
            rect: Rect::new(0, 0, ctx.client_w, ctx.client_h),
            bitmap: scrim,
        });

        let avail_w = (ctx.client_w - px(24)).max(px(160));
        let card_w = px(400).min(avail_w).max(px(310).min(avail_w));
        let pad_x = px(20);
        let title_st = TextStyle { bold: true, ..TextStyle::sized(px(14)).colored(ui.text) };
        let sub_st = TextStyle::sized(px(12)).colored(ui.text_2);
        let tlh = m.line_height(&title_st);
        let slh = m.line_height(&sub_st);
        let btn_h = px(32);
        let card_h = px(20) + tlh + px(10) + slh * 2 + px(22) + btn_h + px(18);
        let card_x = ((ctx.client_w - card_w) / 2).max(px(8));
        let card_y = ((ctx.client_h - card_h) / 2).max(px(8));
        let card = Rect::new(card_x, card_y, card_w, card_h);
        self.prompt_card_rect = Some(card);

        let shadow = Rect::new(card.x + px(1), card.y + px(4), card.w, card.h);
        ui_icons::rounded_box(frame, shadow, px(12) as f32, Some(ui.paper_shadow), None);
        ui_icons::rounded_box(
            frame,
            card,
            px(12) as f32,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        let inner_w = (card.w - pad_x * 2).max(px(120));
        let ty = card.y + px(18);
        let shown_title = truncate_text(&p.title, inner_w, &title_st, m);
        frame.text(Rect::new(card.x + pad_x, ty, inner_w, tlh), shown_title, title_st);

        // Two-line wrap for subtitle with clean trailing ellipsis if line 2 overflows.
        let sy = ty + tlh + px(10);
        let sub_clean = p.subtitle.replace('\r', "");
        let mut s_lines: Vec<String> = Vec::with_capacity(2);
        if let Some((first, rest_raw)) = sub_clean.split_once('\n') {
            if m.text_width(first, &sub_st) <= inner_w {
                s_lines.push(first.to_string());
                let rest = rest_raw.replace('\n', " ");
                if !rest.is_empty() {
                    s_lines.push(truncate_text(&rest, inner_w, &sub_st, m));
                }
            } else {
                let flat = sub_clean.replace('\n', " ");
                let (l1, l2) = split_two_lines(&flat, inner_w, &sub_st, m);
                s_lines.push(l1);
                if !l2.is_empty() {
                    s_lines.push(l2);
                }
            }
        } else {
            let (l1, l2) = split_two_lines(&sub_clean, inner_w, &sub_st, m);
            s_lines.push(l1);
            if !l2.is_empty() {
                s_lines.push(l2);
            }
        }
        for (i, line) in s_lines.iter().enumerate() {
            frame.text(Rect::new(card.x + pad_x, sy + i as i32 * (slh + px(2)), inner_w, slh), line.clone(), sub_st);
        }

        // Three buttons aligned right: [取消] [放弃更改] [保存并继续]
        let by = card.bottom() - px(16) - btn_h;
        let btn_gap = px(8);
        let pri_st = TextStyle { align: Align::Center, bold: true, ..TextStyle::sized(px(12)).colored(ui.accent_fg) };
        let sec_st = TextStyle { align: Align::Center, ..TextStyle::sized(px(12)).colored(ui.text) };
        let can_st = TextStyle { align: Align::Center, ..TextStyle::sized(px(12)).colored(ui.text_2) };

        let mut pw = (m.text_width(p.primary, &pri_st) + px(24)).max(px(86));
        let mut sw = (m.text_width(p.secondary, &sec_st) + px(20)).max(px(76));
        let mut cw = (m.text_width(p.cancel, &can_st) + px(20)).max(px(62));

        let total_btn_w = pw + sw + cw + btn_gap * 2;
        if total_btn_w > inner_w {
            let avail_btns = (inner_w - btn_gap * 2).max(px(60));
            let sum = (pw + sw + cw).max(1);
            pw = (((pw as i64 * avail_btns as i64) / sum as i64) as i32).max(px(20));
            sw = (((sw as i64 * avail_btns as i64) / sum as i64) as i32).max(px(20));
            cw = (avail_btns - pw - sw).max(px(16));
        }

        let pr = Rect::new(card.right() - pad_x - pw, by, pw, btn_h);
        let sr = Rect::new(pr.x - btn_gap - sw, by, sw, btn_h);
        let cr = Rect::new(sr.x - btn_gap - cw, by, cw, btn_h);
        self.prompt_btn_rects = [pr, sr, cr];

        let pri_fill = if self.pressed_hit == Some(HitZone::PromptPrimary) {
            mix(ui.accent, Color::BLACK, 0.14)
        } else if self.hover_hit == Some(HitZone::PromptPrimary) {
            mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.14)
        } else {
            ui.accent
        };
        ui_icons::rounded_box(frame, pr, px(7) as f32, Some(pri_fill), None);
        let plh = m.line_height(&pri_st);
        let shown_pri = truncate_text(p.primary, (pr.w - px(6)).max(px(12)), &pri_st, m);
        frame.text(Rect::new(pr.x, pr.y + (pr.h - plh) / 2, pr.w, plh), shown_pri, pri_st);

        let sec_fill = if self.pressed_hit == Some(HitZone::PromptSecondary) {
            ui.surface_press
        } else if self.hover_hit == Some(HitZone::PromptSecondary) {
            ui.surface_hover
        } else {
            ui.surface
        };
        ui_icons::rounded_box(frame, sr, px(7) as f32, Some(sec_fill), Some((ui.border_strong, 1.0, Dash::Solid)));
        let slh_b = m.line_height(&sec_st);
        let shown_sec = truncate_text(p.secondary, (sr.w - px(6)).max(px(12)), &sec_st, m);
        frame.text(Rect::new(sr.x, sr.y + (sr.h - slh_b) / 2, sr.w, slh_b), shown_sec, sec_st);

        let can_fill = if self.pressed_hit == Some(HitZone::PromptCancel) {
            Some(ui.surface_press)
        } else if self.hover_hit == Some(HitZone::PromptCancel) {
            Some(ui.surface_hover)
        } else {
            None
        };
        if can_fill.is_some() {
            ui_icons::rounded_box(frame, cr, px(7) as f32, can_fill, None);
        }
        let clh_b = m.line_height(&can_st);
        let shown_can = truncate_text(p.cancel, (cr.w - px(6)).max(px(12)), &can_st, m);
        frame.text(Rect::new(cr.x, cr.y + (cr.h - clh_b) / 2, cr.w, clh_b), shown_can, can_st);
    }

    fn draw_toast(
        &self,
        frame: &mut Frame,
        msg: &str,
        doc_rect: Rect,
        top_y: i32,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);
        let st = TextStyle { align: Align::Center, ..TextStyle::sized(px(12)).colored(ui.tip_text) };
        let lh = m.line_height(&st);
        let max_w = (self.client_w - px(40)).max(px(80));
        let shown = truncate_text(msg, max_w - px(28), &st, m);
        let tw = m.text_width(&shown, &st);
        let pill_w = (tw + px(28)).min(max_w);
        let pill_h = (lh + px(12)).max(px(28));
        let center_x = if doc_rect.w > px(120) {
            doc_rect.x + doc_rect.w / 2
        } else {
            self.client_w / 2
        };
        let x = (center_x - pill_w / 2).clamp(px(8), (self.client_w - pill_w - px(8)).max(px(8)));
        let y = (top_y + px(14)).clamp(px(8), (self.client_h - pill_h - px(8)).max(px(8)));
        let pill = Rect::new(x, y, pill_w, pill_h);
        ui_icons::rounded_box(frame, pill, (pill_h as f32 * 0.5).min(px(15) as f32), Some(ui.tip_bg), None);
        frame.text(Rect::new(pill.x, pill.y + (pill.h - lh) / 2, pill.w, lh), shown, st);
    }

    fn draw_tooltip(
        &self,
        frame: &mut Frame,
        title: &str,
        key: &str,
        anchor: Rect,
        ui: &UiColors,
        m: &dyn Measure,
    ) {
        let px = |v: i32| scale_px(v, self.scale);
        let title_st = TextStyle::sized(px(11)).colored(ui.tip_text);
        let key_st = TextStyle { align: Align::Center, ..TextStyle::sized(px(10)).colored(ui.tip_text) };
        let title_w = m.text_width(title, &title_st);
        let title_lh = m.line_height(&title_st);

        let has_key = !key.is_empty();
        let key_badge_w = if has_key { m.text_width(key, &key_st) + px(10) } else { 0 };
        let gap = if has_key { px(7) } else { 0 };
        let pad_x = px(9);
        let tip_w = (pad_x * 2 + title_w + gap + key_badge_w).min((self.client_w - px(16)).max(px(60)));
        let tip_h = (title_lh + px(10)).max(px(26));

        let in_left_rail = self.rail_rect.is_some_and(|r| contains(r, anchor.x + 2, anchor.y + 2));
        let (raw_x, raw_y) = if in_left_rail {
            (anchor.right() + px(8), anchor.y + (anchor.h - tip_h) / 2)
        } else if anchor.bottom() + px(6) + tip_h > self.client_h - px(8) {
            (anchor.x + (anchor.w - tip_w) / 2, anchor.y - tip_h - px(6))
        } else {
            (anchor.x + (anchor.w - tip_w) / 2, anchor.bottom() + px(6))
        };

        let tx = raw_x.clamp(px(8), (self.client_w - tip_w - px(8)).max(px(8)));
        let ty = raw_y.clamp(px(8), (self.client_h - tip_h - px(8)).max(px(8)));
        let box_r = Rect::new(tx, ty, tip_w, tip_h);

        ui_icons::rounded_box(frame, box_r, px(6) as f32, Some(ui.tip_bg), None);
        let title_avail = (tip_w - pad_x * 2 - gap - key_badge_w).max(px(16));
        let shown_title = truncate_text(title, title_avail, &title_st, m);
        frame.text(
            Rect::new(box_r.x + pad_x, box_r.y + (box_r.h - title_lh) / 2, title_avail, title_lh),
            shown_title,
            title_st,
        );

        if has_key {
            let klh = m.line_height(&key_st);
            let badge_h = (klh + px(4)).min(box_r.h - px(6));
            let badge = Rect::new(box_r.right() - pad_x - key_badge_w, box_r.y + (box_r.h - badge_h) / 2, key_badge_w, badge_h);
            let badge_bg = mix(ui.tip_bg, ui.tip_text, 0.16);
            ui_icons::rounded_box(frame, badge, px(4) as f32, Some(badge_bg), None);
            frame.text(Rect::new(badge.x, badge.y + (badge.h - klh) / 2, badge.w, klh), key, key_st);
        }
    }
}

fn collect_bricks(ids: &[String], ctx: &ChromeContext<'_>, ui: &UiColors) -> Vec<BrickSpec> {
    let mut out = Vec::new();
    for id in ids {
        if let Some(spec) = build_brick(id, ctx, ui) {
            out.push(spec);
        }
    }
    out
}

fn build_brick(id: &str, ctx: &ChromeContext<'_>, ui: &UiColors) -> Option<BrickSpec> {
    match id {
        "toc" => {
            if ctx.outline.len() < 2 {
                return None;
            }
            Some(BrickSpec {
                id: "toc".into(),
                icon: UiIcon::Toc,
                label: "大纲".into(),
                tip_title: if ctx.ui_cfg.toc_visible { "收起大纲" } else { "展开大纲" }.into(),
                tip_key: "Ctrl+Shift+L".into(),
                active: ctx.ui_cfg.toc_visible,
            })
        }
        "pin" => Some(BrickSpec {
            id: "pin".into(),
            icon: if ctx.pinned { UiIcon::PinOn } else { UiIcon::Pin },
            label: "置顶".into(),
            tip_title: if ctx.pinned { "取消置顶窗口" } else { "置顶独立窗口" }.into(),
            tip_key: "P".into(),
            active: ctx.pinned,
        }),
        "open" => {
            let tip = match ctx.default_app.filter(|s| !s.is_empty()) {
                Some(app) => format!("用 {app} 打开"),
                None => "用默认应用打开".into(),
            };
            Some(BrickSpec {
                id: "open".into(),
                icon: UiIcon::OpenDoc,
                label: "打开".into(),
                tip_title: tip,
                tip_key: "Enter".into(),
                active: false,
            })
        }
        "context" => {
            if let Some(exact) = ctx.docx_exact_mode {
                let label = if ctx.docx_upgrading {
                    "转换中"
                } else if exact {
                    "打印页"
                } else if ctx.doc_kind == "pptx" {
                    "原生"
                } else {
                    "流式"
                };
                let tip = if ctx.docx_upgrading {
                    "正在转换 Office 精确打印页"
                } else if exact {
                    "切换为极速原生视图"
                } else {
                    "切换为 Office 精确打印页"
                };
                return Some(BrickSpec {
                    id: "context".into(),
                    icon: UiIcon::DocMode,
                    label: label.into(),
                    tip_title: tip.into(),
                    tip_key: "M".into(),
                    active: exact || ctx.docx_upgrading,
                });
            }
            if let Some(rendered) = ctx.html_rendered_mode {
                return Some(BrickSpec {
                    id: "context".into(),
                    icon: UiIcon::DocMode,
                    label: if rendered { "网页" } else { "源码" }.into(),
                    tip_title: if rendered { "切换为 HTML 源码" } else { "切换为网页渲染视图" }.into(),
                    tip_key: "M".into(),
                    active: rendered,
                });
            }
            if ctx.view_key.is_some() {
                let is_fit = ctx.view_mode == ViewMode::Fit;
                return Some(BrickSpec {
                    id: "context".into(),
                    icon: UiIcon::Fit,
                    label: if is_fit { "整页" } else { "铺满" }.into(),
                    tip_title: if is_fit { "切换为铺满宽度" } else { "切换为适应整页" }.into(),
                    tip_key: "F".into(),
                    active: !is_fit,
                });
            }
            None
        }
        "docx_mode" => {
            let exact = ctx.docx_exact_mode?;
            Some(BrickSpec {
                id: "context".into(),
                icon: UiIcon::DocMode,
                label: "打印页".into(),
                tip_title: if exact { "切换为极速原生视图" } else { "切换为 Office 精确打印页" }.into(),
                tip_key: "M".into(),
                active: exact || ctx.docx_upgrading,
            })
        }
        "clean" => {
            let on = ctx.md_filter_ai?;
            Some(BrickSpec {
                id: "clean".into(),
                icon: UiIcon::Clean,
                label: "AI 净化".into(),
                tip_title: if on { "AI 净化已开启（点击展开思考块）" } else { "AI 净化（折叠思考块）" }.into(),
                tip_key: "C".into(),
                active: on,
            })
        }
        "folder" => Some(BrickSpec {
            id: "folder".into(),
            icon: UiIcon::Folder,
            label: "定位".into(),
            tip_title: "在资源管理器中定位".into(),
            tip_key: "Ctrl+L".into(),
            active: false,
        }),
        "copy" => Some(BrickSpec {
            id: "copy".into(),
            icon: UiIcon::Copy,
            label: "复制".into(),
            tip_title: "复制选中内容、图片或文件路径".into(),
            tip_key: "Ctrl+C".into(),
            active: false,
        }),
        "reload" => Some(BrickSpec {
            id: "reload".into(),
            icon: UiIcon::Reload,
            label: "刷新".into(),
            tip_title: "重新加载文件".into(),
            tip_key: "F5".into(),
            active: false,
        }),
        "theme" => Some(BrickSpec {
            id: "theme".into(),
            icon: UiIcon::Theme,
            label: "主题".into(),
            tip_title: if ui.dark { "切换至浅色主题" } else { "切换至深色主题" }.into(),
            tip_key: "T".into(),
            active: false,
        }),
        "img_rotate" | "rotate" => Some(BrickSpec {
            id: "img_rotate".into(),
            icon: UiIcon::Rotate,
            label: "旋转".into(),
            tip_title: "向右旋转 90°".into(),
            tip_key: "R".into(),
            active: false,
        }),
        "img_checker" | "checker" => Some(BrickSpec {
            id: "img_checker".into(),
            icon: UiIcon::Fit,
            label: "棋盘格".into(),
            tip_title: "透明棋盘格".into(),
            tip_key: "B".into(),
            active: ctx.image_checker,
        }),
        _ => None,
    }
}

/// Crisp circular `i` info icon for the EXIF / image info menu item and card header.
fn draw_info_icon(frame: &mut Frame, rect: Rect, color: Color, stroke_px: f32) {
    let side = rect.w.min(rect.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (rect.w as f32 - side) * 0.5;
    let oy = (rect.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let cx = px(9.0);
    let cy = py(9.0);
    let r = 6.8 * s;
    let k = r * 0.552_284_8;
    let pen = Pen { color, width: stroke_px.max(1.15), dash: Dash::Solid };
    let segs = vec![
        Seg::Move(cx, cy - r),
        Seg::Cubic([cx + k, cy - r, cx + r, cy - k, cx + r, cy]),
        Seg::Cubic([cx + r, cy + k, cx + k, cy + r, cx, cy + r]),
        Seg::Cubic([cx - k, cy + r, cx - r, cy + k, cx - r, cy]),
        Seg::Cubic([cx - r, cy - k, cx - k, cy - r, cx, cy - r]),
        Seg::Close,
        Seg::Move(px(9.0), py(5.4)),
        Seg::Line(px(9.0), py(6.1)),
        Seg::Move(px(9.0), py(8.2)),
        Seg::Line(px(9.0), py(12.8)),
    ];
    frame.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// Crisp circular `?` icon for the shortcut cheat-sheet menu item and modal header.
fn draw_help_icon(frame: &mut Frame, rect: Rect, color: Color, stroke_px: f32) {
    let side = rect.w.min(rect.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (rect.w as f32 - side) * 0.5;
    let oy = (rect.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let cx = px(9.0);
    let cy = py(9.0);
    let r = 6.8 * s;
    let k = r * 0.552_284_8;
    let pen = Pen { color, width: stroke_px.max(1.15), dash: Dash::Solid };
    let segs = vec![
        Seg::Move(cx, cy - r),
        Seg::Cubic([cx + k, cy - r, cx + r, cy - k, cx + r, cy]),
        Seg::Cubic([cx + r, cy + k, cx + k, cy + r, cx, cy + r]),
        Seg::Cubic([cx - k, cy + r, cx - r, cy + k, cx - r, cy]),
        Seg::Cubic([cx - r, cy - k, cx - k, cy - r, cx, cy - r]),
        Seg::Close,
        Seg::Move(px(7.0), py(7.2)),
        Seg::Cubic([px(7.0), py(5.2), px(11.2), py(5.2), px(11.2), py(7.3)]),
        Seg::Cubic([px(11.2), py(8.8), px(9.0), py(8.9), px(9.0), py(10.5)]),
        Seg::Move(px(9.0), py(12.6)),
        Seg::Line(px(9.0), py(13.3)),
    ];
    frame.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// Crisp vector magnifier icon for the Ctrl+F search capsule and context menu.
fn draw_magnifier_icon(frame: &mut Frame, rect: Rect, color: Color, stroke_px: f32) {
    let side = rect.w.min(rect.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (rect.w as f32 - side) * 0.5;
    let oy = (rect.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let cx = px(7.8);
    let cy = py(7.8);
    let r = 4.8 * s;
    let k = r * 0.552_284_8;
    let pen = Pen { color, width: stroke_px.max(1.15), dash: Dash::Solid };
    let segs = vec![
        Seg::Move(cx, cy - r),
        Seg::Cubic([cx + k, cy - r, cx + r, cy - k, cx + r, cy]),
        Seg::Cubic([cx + r, cy + k, cx + k, cy + r, cx, cy + r]),
        Seg::Cubic([cx - k, cy + r, cx - r, cy + k, cx - r, cy]),
        Seg::Cubic([cx - r, cy - k, cx - k, cy - r, cx, cy - r]),
        Seg::Close,
        Seg::Move(px(11.4), py(11.4)),
        Seg::Line(px(15.2), py(15.2)),
    ];
    frame.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// Crisp up/down chevron for search match navigation buttons.
fn draw_chevron_v(frame: &mut Frame, rect: Rect, up: bool, color: Color, stroke_px: f32) {
    let side = rect.w.min(rect.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (rect.w as f32 - side) * 0.5;
    let oy = (rect.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let pen = Pen { color, width: stroke_px.max(1.2), dash: Dash::Solid };
    let segs = if up {
        vec![Seg::Move(px(4.5), py(11.2)), Seg::Line(px(9.0), py(6.6)), Seg::Line(px(13.5), py(11.2))]
    } else {
        vec![Seg::Move(px(4.5), py(6.8)), Seg::Line(px(9.0), py(11.4)), Seg::Line(px(13.5), py(6.8))]
    };
    frame.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// Crisp left/right chevron for topbar sibling file switching buttons.
fn draw_chevron_h(frame: &mut Frame, rect: Rect, left: bool, color: Color, stroke_px: f32) {
    let side = rect.w.min(rect.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (rect.w as f32 - side) * 0.5;
    let oy = (rect.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let pen = Pen { color, width: stroke_px.max(1.2), dash: Dash::Solid };
    let segs = if left {
        vec![Seg::Move(px(11.4), py(4.2)), Seg::Line(px(6.4), py(9.0)), Seg::Line(px(11.4), py(13.8))]
    } else {
        vec![Seg::Move(px(6.6), py(4.2)), Seg::Line(px(11.6), py(9.0)), Seg::Line(px(6.6), py(13.8))]
    };
    frame.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// Fits the trailing suffix of `text` inside `max_w` (used by the search input so typing
/// keeps the newest characters and caret visible).
fn tail_text(text: &str, max_w: i32, style: &TextStyle, m: &dyn Measure) -> String {
    if max_w <= 0 || text.is_empty() {
        return String::new();
    }
    if m.text_width(text, style) <= max_w {
        return text.to_string();
    }
    let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let (mut lo, mut hi) = (0usize, starts.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        let idx = starts[mid];
        if m.text_width(&text[idx..], style) <= max_w {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    starts.get(lo).map(|&i| text[i..].to_string()).unwrap_or_default()
}

/// Crisp Win11 overlapping double-square Restore icon when maximized.
fn draw_restore_icon(frame: &mut Frame, rect: Rect, color: Color, stroke_px: f32) {
    let side = rect.w.min(rect.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (rect.w as f32 - side) * 0.5;
    let oy = (rect.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let pen = Pen { color, width: stroke_px.max(1.1), dash: Dash::Solid };
    let mut segs = file_icons::rounded_rect_segs(px(3.2), py(5.8), 9.0 * s, 9.0 * s, 1.4 * s);
    segs.extend([
        Seg::Move(px(6.0), py(5.8)),
        Seg::Line(px(6.0), py(3.6)),
        Seg::Line(px(14.8), py(3.6)),
        Seg::Line(px(14.8), py(12.2)),
        Seg::Line(px(12.2), py(12.2)),
    ]);
    frame.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// Truncates `text` cleanly on Unicode character boundaries with trailing `…` to fit `max_w`.
fn truncate_text(text: &str, max_w: i32, style: &TextStyle, m: &dyn Measure) -> String {
    if max_w <= 0 || text.is_empty() {
        return String::new();
    }
    if m.text_width(text, style) <= max_w {
        return text.to_string();
    }
    let ell_w = m.text_width("…", style);
    if ell_w >= max_w {
        return String::new();
    }
    let bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let (mut lo, mut hi) = (0usize, bounds.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let end = bounds.get(mid).copied().unwrap_or(text.len());
        if m.text_width(&text[..end], style) + ell_w <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let end = bounds.get(lo).copied().unwrap_or(0);
    format!("{}…", &text[..end])
}

/// Wraps multi-line OCR text to `max_w` using galloping + binary search (avoiding O(N²) per-char re-measurement),
/// capped at `max_lines`. Returns `(wrapped_lines, was_capped)`.
fn wrap_ocr_text(
    text: &str,
    max_w: i32,
    style: &TextStyle,
    m: &dyn Measure,
    max_lines: usize,
) -> (Vec<String>, bool) {
    let mut out: Vec<String> = Vec::new();
    let mut capped = false;
    for raw_line in text.lines() {
        if out.len() >= max_lines {
            capped = true;
            break;
        }
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        if m.text_width(raw_line, style) <= max_w {
            out.push(raw_line.to_string());
            continue;
        }
        let mut bounds: Vec<usize> = raw_line.char_indices().map(|(i, _)| i).collect();
        bounds.push(raw_line.len());
        let total_chars = bounds.len() - 1;
        let mut start = 0usize;
        while start < total_chars {
            if out.len() >= max_lines {
                capped = true;
                break;
            }
            let remain = total_chars - start;
            let mut lo = 1usize;
            let mut hi = 1usize;
            while hi < remain && m.text_width(&raw_line[bounds[start]..bounds[start + hi]], style) <= max_w {
                lo = hi;
                hi = (hi * 2).min(remain);
            }
            if hi == remain && m.text_width(&raw_line[bounds[start]..bounds[start + hi]], style) <= max_w {
                lo = remain;
            } else {
                while lo < hi {
                    let mid = (lo + hi + 1) / 2;
                    if m.text_width(&raw_line[bounds[start]..bounds[start + mid]], style) <= max_w {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
            }
            out.push(raw_line[bounds[start]..bounds[start + lo]].to_string());
            start += lo;
        }
        if capped {
            break;
        }
    }
    if out.is_empty() {
        out.push("未识别到文字内容".to_string());
    }
    (out, capped)
}

/// Splits `text` into at most two lines fitting `max_w`, truncating line 2 with `…` if it overflows.
fn split_two_lines(text: &str, max_w: i32, style: &TextStyle, m: &dyn Measure) -> (String, String) {
    if text.is_empty() || max_w <= 0 || m.text_width(text, style) <= max_w {
        return (text.to_string(), String::new());
    }
    let mut bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    bounds.push(text.len());
    let total_chars = bounds.len() - 1;
    let mut lo = 1usize;
    let mut hi = total_chars;
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        if m.text_width(&text[..bounds[mid]], style) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let l1 = text[..bounds[lo]].to_string();
    let rest = text[bounds[lo]..].trim_start();
    let l2 = if rest.is_empty() {
        String::new()
    } else {
        truncate_text(rest, max_w, style, m)
    };
    (l1, l2)
}

fn contains(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

fn scale_px(logical: i32, scale: f32) -> i32 {
    (logical as f32 * scale).round() as i32
}
