//! Light and dark: which one the Preview is drawn in, and the colours that change with it.
//!
//! Documents fall into three groups:
//!
//! - **Plain content** (text, code, CSV, Markdown, calendar and contact cards, a sheet with no
//!   styling of its own) is drawn with this thread's [`palette`]: each colour it uses is named
//!   by what it is for (paper, text, rule, selection...), and the palette gives its light or
//!   dark value. Pictures in it are blended on the palette's paper when they are decoded.
//!   Colours fixed when a file is parsed (Markdown links, card labels) come from the palette
//!   too, so those documents parse again when the mode changes.
//! - **Authored pages** (PDF, Word, PowerPoint, a styled workbook, an email's HTML body) keep
//!   the author's colours in both modes: they are drawn with [`Palette::LIGHT`], and white
//!   paper stays white.
//! - **The surround** behind pages and pictures, the folder list and the File card ask for
//!   their colours here ([`surround`]), dark grey in dark mode and light grey in light mode.
//!
//! The mode is per thread, set by the window before it paints ([`set_dark`]); tests that
//! never set it see light mode.

use std::cell::Cell;

use super::Color;
use crate::host_frame::{mix, HostColours};

/// Visual theme scheme for QView chrome and plain-content documents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scheme {
    /// 经典纯白（默认，纯白纸感、零蓝光）
    #[default]
    LightClassic,
    /// 暖纸护眼
    LightPaper,
    /// 素雅浅灰
    LightCool,
    /// 中性石墨
    DarkGraphite,
    /// 柔和深炭
    DarkWarm,
}

impl Scheme {
    pub const ALL: [Scheme; 5] = [
        Scheme::LightClassic,
        Scheme::LightPaper,
        Scheme::LightCool,
        Scheme::DarkGraphite,
        Scheme::DarkWarm,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Scheme::LightClassic => "light-classic",
            Scheme::LightPaper => "light-paper",
            Scheme::LightCool => "light-cool",
            Scheme::DarkGraphite => "dark-graphite",
            Scheme::DarkWarm => "dark-warm",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Scheme::LightClassic => "经典纯白",
            Scheme::LightPaper => "暖纸护眼",
            Scheme::LightCool => "素雅浅灰",
            Scheme::DarkGraphite => "中性石墨",
            Scheme::DarkWarm => "柔和深炭",
        }
    }

    pub fn from_name(s: &str) -> Option<Scheme> {
        Scheme::ALL.into_iter().find(|c| c.name() == s)
    }

    pub fn is_dark(self) -> bool {
        matches!(self, Scheme::DarkGraphite | Scheme::DarkWarm)
    }
}

/// Accent colour choice for active states, focus rings and interactive pills.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Accent {
    /// 纯墨（默认）
    #[default]
    Ink,
    /// 石板蓝
    Slate,
    /// 松烟绿
    Pine,
    /// 暖陶棕
    Clay,
}

impl Accent {
    pub const ALL: [Accent; 4] = [Accent::Ink, Accent::Slate, Accent::Pine, Accent::Clay];

    pub fn name(self) -> &'static str {
        match self {
            Accent::Ink => "ink",
            Accent::Slate => "slate",
            Accent::Pine => "pine",
            Accent::Clay => "clay",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Accent::Ink => "纯墨",
            Accent::Slate => "石板蓝",
            Accent::Pine => "松烟绿",
            Accent::Clay => "暖陶棕",
        }
    }

    pub fn from_name(s: &str) -> Option<Accent> {
        Accent::ALL.into_iter().find(|a| a.name() == s)
    }

    /// Accent colour for light (`dark = false`) or dark (`dark = true`) schemes.
    pub const fn color(self, dark: bool) -> Color {
        match (self, dark) {
            (Accent::Ink, false) => Color::hex(0x22252A),
            (Accent::Ink, true) => Color::hex(0xD8D8D8),
            (Accent::Slate, false) => Color::hex(0x2F5D8A),
            (Accent::Slate, true) => Color::hex(0x6B9BC7),
            (Accent::Pine, false) => Color::hex(0x2D6A56),
            (Accent::Pine, true) => Color::hex(0x68A890),
            (Accent::Clay, false) => Color::hex(0x9A5534),
            (Accent::Clay, true) => Color::hex(0xC98666),
        }
    }
}

/// Complete chrome and surface colour tokens for the modern QView UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiColors {
    pub dark: bool,
    pub win_bg: Color,
    pub bar_bg: Color,
    pub toc_bg: Color,
    pub content_bg: Color,
    pub stage_bg: Color,
    pub surface: Color,
    pub surface_hover: Color,
    pub surface_press: Color,
    pub border: Color,
    pub border_strong: Color,
    pub text: Color,
    pub text_2: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub accent_fg: Color,
    pub popover_bg: Color,
    pub tip_bg: Color,
    pub tip_text: Color,
    pub scroll_thumb: Color,
    pub scroll_thumb_hover: Color,
    pub paper_bg: Color,
    pub paper_shadow: Color,
    pub danger_hover: Color,
    pub skel_strong: Color,
    pub skel_mid: Color,
    pub skel_soft: Color,
    pub skel_block: Color,
    pub flash_bg: Color,
    pub quote_bg: Color,
    pub code_bg: Color,
    pub inline_code_bg: Color,
}

impl UiColors {
    /// Builds the full UI colour token set for `scheme` and `accent`.
    pub fn for_scheme(scheme: Scheme, accent: Accent) -> UiColors {
        let dark = scheme.is_dark();
        let acc = accent.color(dark);
        let accent_fg = if dark { Color::hex(0x1A1A1A) } else { Color::WHITE };
        let mut c = match scheme {
            Scheme::LightClassic => UiColors {
                dark: false,
                win_bg: Color::hex(0xFFFFFF),
                bar_bg: Color::hex(0xF6F7F8),
                toc_bg: Color::hex(0xFAFAFA),
                content_bg: Color::hex(0xFFFFFF),
                stage_bg: Color::hex(0xF1F3F5),
                surface: Color::hex(0xECEFF2),
                surface_hover: Color::hex(0xE2E6EB),
                surface_press: Color::hex(0xD5DBE2),
                border: Color::hex(0xEBECEF),
                border_strong: Color::hex(0xDADDE2),
                text: Color::hex(0x1B1D20),
                text_2: Color::hex(0x4B5563),
                text_muted: Color::hex(0x78808A),
                accent: acc,
                accent_soft: Color::hex(0xECEFF2),
                accent_fg,
                popover_bg: Color::hex(0xFFFFFF),
                tip_bg: Color::hex(0x1F2328),
                tip_text: Color::hex(0xF6F7F8),
                scroll_thumb: Color::hex(0xD0D5DC),
                scroll_thumb_hover: Color::hex(0xADB5BF),
                paper_bg: Color::hex(0xFFFFFF),
                paper_shadow: Color::hex(0xDDE1E6),
                danger_hover: Color::hex(0xE81123),
                skel_strong: Color::hex(0xDCE0E5),
                skel_mid: Color::hex(0xE7EAEE),
                skel_soft: Color::hex(0xEFF1F4),
                skel_block: Color::hex(0xF3F5F7),
                flash_bg: Color::hex(0xFFF6CC),
                quote_bg: Color::hex(0xF8F9FA),
                code_bg: Color::hex(0xF6F7F8),
                inline_code_bg: Color::hex(0xEEF0F3),
            },
            Scheme::LightPaper => UiColors {
                dark: false,
                win_bg: Color::hex(0xFBFAF6),
                bar_bg: Color::hex(0xF3EFE7),
                toc_bg: Color::hex(0xF7F4EC),
                content_bg: Color::hex(0xFBFAF6),
                stage_bg: Color::hex(0xEEEAE1),
                surface: Color::hex(0xEAE4D9),
                surface_hover: Color::hex(0xE0D9CB),
                surface_press: Color::hex(0xD4CBBB),
                border: Color::hex(0xE7E1D6),
                border_strong: Color::hex(0xD5CEC0),
                text: Color::hex(0x24211C),
                text_2: Color::hex(0x575046),
                text_muted: Color::hex(0x827A6E),
                accent: acc,
                accent_soft: Color::hex(0xEAE4D9),
                accent_fg,
                popover_bg: Color::hex(0xFFFEFB),
                tip_bg: Color::hex(0x2B2721),
                tip_text: Color::hex(0xF7F4EC),
                scroll_thumb: Color::hex(0xD2CBBF),
                scroll_thumb_hover: Color::hex(0xB5AC9E),
                paper_bg: Color::hex(0xFFFEFB),
                paper_shadow: Color::hex(0xDDD6C9),
                danger_hover: Color::hex(0xD93025),
                skel_strong: Color::hex(0xDFD8CB),
                skel_mid: Color::hex(0xEAE4D9),
                skel_soft: Color::hex(0xF1ECE3),
                skel_block: Color::hex(0xF5F1E9),
                flash_bg: Color::hex(0xFBF0C4),
                quote_bg: Color::hex(0xF5F1E8),
                code_bg: Color::hex(0xF3EFE7),
                inline_code_bg: Color::hex(0xECE6DA),
            },
            Scheme::LightCool => UiColors {
                dark: false,
                win_bg: Color::hex(0xF5F6F8),
                bar_bg: Color::hex(0xEBEDF1),
                toc_bg: Color::hex(0xF0F2F5),
                content_bg: Color::hex(0xF5F6F8),
                stage_bg: Color::hex(0xE6EAEF),
                surface: Color::hex(0xE2E6EC),
                surface_hover: Color::hex(0xD7DCE4),
                surface_press: Color::hex(0xCAD1DC),
                border: Color::hex(0xE1E4EA),
                border_strong: Color::hex(0xCFD5DE),
                text: Color::hex(0x1B1F24),
                text_2: Color::hex(0x4A5564),
                text_muted: Color::hex(0x747E8B),
                accent: acc,
                accent_soft: Color::hex(0xE2E6EC),
                accent_fg,
                popover_bg: Color::hex(0xFAFBFD),
                tip_bg: Color::hex(0x1D2228),
                tip_text: Color::hex(0xF0F2F5),
                scroll_thumb: Color::hex(0xC6CDD6),
                scroll_thumb_hover: Color::hex(0xA3AEBC),
                paper_bg: Color::hex(0xFFFFFF),
                paper_shadow: Color::hex(0xD5DBE3),
                danger_hover: Color::hex(0xE81123),
                skel_strong: Color::hex(0xD3D9E1),
                skel_mid: Color::hex(0xE0E5EC),
                skel_soft: Color::hex(0xE9EDF2),
                skel_block: Color::hex(0xEDF0F5),
                flash_bg: Color::hex(0xFFF3C2),
                quote_bg: Color::hex(0xEEF1F5),
                code_bg: Color::hex(0xEBEDF1),
                inline_code_bg: Color::hex(0xE3E7ED),
            },
            Scheme::DarkGraphite => UiColors {
                dark: true,
                win_bg: Color::hex(0x1F1F1F),
                bar_bg: Color::hex(0x262626),
                toc_bg: Color::hex(0x222222),
                content_bg: Color::hex(0x1F1F1F),
                stage_bg: Color::hex(0x171717),
                surface: Color::hex(0x2E2E2E),
                surface_hover: Color::hex(0x383838),
                surface_press: Color::hex(0x424242),
                border: Color::hex(0x323232),
                border_strong: Color::hex(0x454545),
                text: Color::hex(0xE5E5E5),
                text_2: Color::hex(0xB0B0B0),
                text_muted: Color::hex(0x8A8A8A),
                accent: acc,
                accent_soft: Color::hex(0x2E2E2E),
                accent_fg,
                popover_bg: Color::hex(0x282828),
                tip_bg: Color::hex(0x3A3A3A),
                tip_text: Color::hex(0xF0F0F0),
                scroll_thumb: Color::hex(0x4A4A4A),
                scroll_thumb_hover: Color::hex(0x666666),
                paper_bg: Color::hex(0xEDEDED),
                paper_shadow: Color::hex(0x0D0D0D),
                danger_hover: Color::hex(0xC42B1C),
                skel_strong: Color::hex(0x3B3B3B),
                skel_mid: Color::hex(0x303030),
                skel_soft: Color::hex(0x282828),
                skel_block: Color::hex(0x262626),
                flash_bg: Color::hex(0x4A4020),
                quote_bg: Color::hex(0x272727),
                code_bg: Color::hex(0x262626),
                inline_code_bg: Color::hex(0x303030),
            },
            Scheme::DarkWarm => UiColors {
                dark: true,
                win_bg: Color::hex(0x22201D),
                bar_bg: Color::hex(0x2A2723),
                toc_bg: Color::hex(0x25221F),
                content_bg: Color::hex(0x22201D),
                stage_bg: Color::hex(0x1A1815),
                surface: Color::hex(0x322E29),
                surface_hover: Color::hex(0x3D3832),
                surface_press: Color::hex(0x47413A),
                border: Color::hex(0x36322D),
                border_strong: Color::hex(0x4A443D),
                text: Color::hex(0xE6E0D6),
                text_2: Color::hex(0xB5ACA0),
                text_muted: Color::hex(0x8C8478),
                accent: acc,
                accent_soft: Color::hex(0x322E29),
                accent_fg,
                popover_bg: Color::hex(0x2C2925),
                tip_bg: Color::hex(0x3E3933),
                tip_text: Color::hex(0xF2ECE2),
                scroll_thumb: Color::hex(0x4E4840),
                scroll_thumb_hover: Color::hex(0x696156),
                paper_bg: Color::hex(0xE9E4DA),
                paper_shadow: Color::hex(0x0F0D0B),
                danger_hover: Color::hex(0xC42B1C),
                skel_strong: Color::hex(0x403B34),
                skel_mid: Color::hex(0x34302A),
                skel_soft: Color::hex(0x2B2823),
                skel_block: Color::hex(0x292622),
                flash_bg: Color::hex(0x4C4122),
                quote_bg: Color::hex(0x2A2723),
                code_bg: Color::hex(0x2A2723),
                inline_code_bg: Color::hex(0x34302B),
            },
        };
        c.accent_soft = mix(c.win_bg, acc, if dark { 0.16 } else { 0.10 });
        c
    }
}

thread_local! {
    static DARK: Cell<bool> = const { Cell::new(false) };
    static SCHEME: Cell<Scheme> = const { Cell::new(Scheme::LightClassic) };
    static ACCENT: Cell<Accent> = const { Cell::new(Accent::Ink) };
    static HOST: Cell<Option<HostColours>> = const { Cell::new(None) };
    static CUSTOM_UI: Cell<Option<UiColors>> = const { Cell::new(None) };
}

/// A hosted Preview's colours (see `crate::host_frame`), on top of light or dark; None again
/// when the Preview is no longer hosted.
pub fn set_host_colours(colours: Option<HostColours>) {
    HOST.with(|h| h.set(colours));
}

/// The user's choice in the settings file and the tray menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// Light or dark as Windows' app mode says, following it when it changes.
    #[default]
    System,
    Light,
    Dark,
}

impl Choice {
    pub const ALL: [Choice; 3] = [Choice::System, Choice::Light, Choice::Dark];

    /// The name in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            Choice::System => "system",
            Choice::Light => "light",
            Choice::Dark => "dark",
        }
    }

    pub fn from_name(s: &str) -> Option<Choice> {
        Choice::ALL.into_iter().find(|c| c.name() == s)
    }

    /// A small number for window messages; [`from_code`](Self::from_code) reads it back.
    pub fn code(self) -> usize {
        self as usize
    }

    pub fn from_code(code: usize) -> Option<Choice> {
        Choice::ALL.get(code).copied()
    }

    /// Whether to draw dark, given whether Windows' apps are in dark mode now.
    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Choice::System => system_dark,
            Choice::Light => false,
            Choice::Dark => true,
        }
    }
}

/// Whether this thread draws in dark mode.
pub fn is_dark() -> bool {
    DARK.with(Cell::get)
}

/// Switches this thread's mode. The window repaints after; frames are built on every paint,
/// so nothing else needs telling. If the active [`Scheme`]'s polarity differs from `dark`,
/// switches it to [`Scheme::DarkGraphite`] or [`Scheme::LightClassic`].
pub fn set_dark(dark: bool) {
    DARK.with(|d| d.set(dark));
    SCHEME.with(|s| {
        if s.get().is_dark() != dark {
            s.set(if dark { Scheme::DarkGraphite } else { Scheme::LightClassic });
        }
    });
}

/// Active visual theme scheme for this thread.
pub fn scheme() -> Scheme {
    SCHEME.with(Cell::get)
}

/// Sets this thread's visual theme scheme and syncs [`is_dark`].
pub fn set_scheme(scheme: Scheme) {
    SCHEME.with(|s| s.set(scheme));
    DARK.with(|d| d.set(scheme.is_dark()));
}

/// Active accent colour for this thread.
pub fn accent() -> Accent {
    ACCENT.with(Cell::get)
}

/// Sets this thread's accent colour.
pub fn set_accent(accent: Accent) {
    ACCENT.with(|a| a.set(accent));
}

/// Sets or clears an external custom theme override for this thread.
/// When `Some`, [`ui_colors`] returns it and [`is_dark`] reflects its polarity;
/// when `None`, restores the active built-in [`Scheme`]'s polarity.
pub fn set_custom_ui(colors: Option<UiColors>) {
    CUSTOM_UI.with(|c| c.set(colors));
    match colors {
        Some(ui) => DARK.with(|d| d.set(ui.dark)),
        None => DARK.with(|d| d.set(scheme().is_dark())),
    }
}

/// Active external custom theme colors, if any.
pub fn custom_ui() -> Option<UiColors> {
    CUSTOM_UI.with(Cell::get)
}

/// Chrome and surface colour tokens for this thread's active custom theme or [`Scheme`] + [`Accent`].
pub fn ui_colors() -> UiColors {
    CUSTOM_UI
        .with(Cell::get)
        .unwrap_or_else(|| UiColors::for_scheme(scheme(), accent()))
}

/// Colours of the surround and of the views drawn straight on it (folder list, File card,
/// page label, an attachment that can't be shown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surround {
    pub bg: Color,
    /// Headings and the page label.
    pub title: Color,
    /// Body text.
    pub text: Color,
    /// Secondary text (sizes, dates, reasons).
    pub soft: Color,
    pub dim: Color,
}

/// The surround's colours in this thread's mode.
pub fn surround() -> Surround {
    let ui = ui_colors();
    let mut s = Surround {
        bg: ui.stage_bg,
        title: ui.text,
        text: ui.text,
        soft: ui.text_2,
        dim: ui.text_muted,
    };
    if let Some(host) = HOST.with(Cell::get) {
        s.bg = host.bg.unwrap_or(s.bg);
        if let Some(text) = host.text {
            s.title = text;
            s.text = text;
            s.soft = mix(text, s.bg, 0.25);
            s.dim = mix(text, s.bg, 0.4);
        }
    }
    s
}

/// The colours plain content is drawn in, by what each one is for. [`palette`] gives this
/// thread's set; authored pages are drawn with [`Palette::LIGHT`] in both modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// True for the dark set (syntax colours pick their own dark set from it).
    pub dark: bool,
    /// The page under the content, and what pictures with see-through parts are blended on.
    pub paper: Color,
    /// Body text.
    pub text: Color,
    /// Secondary text (card labels, the "only the first part" note).
    pub soft: Color,
    /// An email header's field labels.
    pub label: Color,
    /// A placeholder box's label.
    pub placeholder_text: Color,
    /// Behind an email's sections.
    pub band: Color,
    /// An email header and the tabs that are not picked.
    pub panel: Color,
    /// The tab strip.
    pub strip: Color,
    /// A grid's row and column headers.
    pub header: Color,
    /// An email header's attachment chips.
    pub chip: Color,
    /// Inside a placeholder box.
    pub placeholder_fill: Color,
    /// A picture still being decoded.
    pub loading: Color,
    /// Grid lines, and the rule under an email header.
    pub grid: Color,
    /// A horizontal rule in a document.
    pub rule: Color,
    /// Tab, chip and placeholder edges.
    pub edge: Color,
    /// Table borders.
    pub border: Color,
    /// The line along frozen panes.
    pub freeze: Color,
    /// Selected cells, their headers and their outline.
    pub selection: Color,
    pub selection_header: Color,
    pub selection_edge: Color,
    /// The name of the tab that is picked.
    pub accent: Color,
    /// Links, quotes and code in Markdown.
    pub link: Color,
    pub muted: Color,
    pub code: Color,
    pub code_bg: Color,
    /// A yellow note band ("only the first rows are shown") and its text.
    pub note_bg: Color,
    pub note_text: Color,
}

impl Palette {
    pub const LIGHT: Palette = Palette {
        dark: false,
        paper: Color::WHITE,
        text: Color::hex(0x1B1D20),
        soft: Color::hex(0x6A6A6A),
        label: Color::hex(0x707070),
        placeholder_text: Color::hex(0x606060),
        band: Color::hex(0xE6E6E6),
        panel: Color::hex(0xF4F4F4),
        strip: Color::hex(0xE4E4E4),
        header: Color::hex(0xEEEEEE),
        chip: Color::hex(0xE2E2E2),
        placeholder_fill: Color::hex(0xF2F2F2),
        loading: Color::hex(0xF0F0F0),
        grid: Color::hex(0xD0D0D0),
        rule: Color::hex(0xDADDE2),
        edge: Color::hex(0xB8B8B8),
        border: Color::hex(0xA0A0A0),
        freeze: Color::hex(0x9A9A9A),
        selection: Color::hex(0xCCE4F7),
        selection_header: Color::hex(0xD2D2D2),
        selection_edge: Color::hex(0x217346),
        accent: Color::hex(0x22252A),
        link: Color::hex(0x0969DA),
        muted: Color::hex(0x78808A),
        code: Color::hex(0x953800),
        code_bg: Color::hex(0xF6F7F8),
        note_bg: Color::hex(0xFFF4CE),
        note_text: Color::hex(0x5A4A00),
    };

    pub const DARK: Palette = Palette {
        dark: true,
        paper: Color::hex(0x1F1F1F),
        text: Color::hex(0xE5E5E5),
        soft: Color::hex(0x9E9E9E),
        label: Color::hex(0xA6A6A6),
        placeholder_text: Color::hex(0xA6A6A6),
        band: Color::hex(0x181818),
        panel: Color::hex(0x252526),
        strip: Color::hex(0x1B1B1C),
        header: Color::hex(0x2B2B2B),
        chip: Color::hex(0x3A3A3A),
        placeholder_fill: Color::hex(0x2D2D2D),
        loading: Color::hex(0x2A2A2A),
        grid: Color::hex(0x3A3A3A),
        rule: Color::hex(0x454545),
        edge: Color::hex(0x505050),
        border: Color::hex(0x5A5A5A),
        freeze: Color::hex(0x666666),
        selection: Color::hex(0x264F78),
        selection_header: Color::hex(0x454545),
        selection_edge: Color::hex(0x4CAF73),
        accent: Color::hex(0xD8D8D8),
        link: Color::hex(0x4493F8),
        muted: Color::hex(0x8A8A8A),
        code: Color::hex(0xFFA657),
        code_bg: Color::hex(0x262626),
        note_bg: Color::hex(0x3D3415),
        note_text: Color::hex(0xE8D48A),
    };

    /// `self` with other paper: an email header is drawn on [`panel`](Self::panel).
    pub const fn on(self, paper: Color) -> Palette {
        Palette { paper, ..self }
    }
}

impl Default for Palette {
    fn default() -> Self {
        Palette::LIGHT
    }
}

/// The palette of this thread's mode, reflecting the active [`Scheme`] and [`Accent`].
pub fn palette() -> Palette {
    let ui = ui_colors();
    let mut p = if ui.dark { Palette::DARK } else { Palette::LIGHT };
    p.paper = ui.content_bg;
    p.text = ui.text;
    p.accent = ui.accent;
    p.code_bg = ui.code_bg;
    p.muted = ui.text_muted;
    p.rule = ui.border_strong;
    if let Some(host) = HOST.with(Cell::get) {
        p.paper = host.bg.unwrap_or(p.paper);
        if let Some(text) = host.text {
            p.text = text;
            p.soft = mix(text, p.paper, 0.35);
            p.muted = p.soft;
        }
        if let Some(accent) = host.accent {
            p.accent = accent;
            p.link = accent;
        }
    }
    p
}

/// [`palette`] for plain content, [`Palette::LIGHT`] for an authored page.
pub fn palette_for(themed: bool) -> Palette {
    if themed {
        palette()
    } else {
        Palette::LIGHT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_and_accent_round_trip() {
        for s in Scheme::ALL {
            assert_eq!(Scheme::from_name(s.name()), Some(s));
            assert!(!s.label().is_empty());
        }
        assert_eq!(Scheme::from_name("unknown"), None);
        assert!(!Scheme::LightClassic.is_dark());
        assert!(!Scheme::LightPaper.is_dark());
        assert!(!Scheme::LightCool.is_dark());
        assert!(Scheme::DarkGraphite.is_dark());
        assert!(Scheme::DarkWarm.is_dark());

        for a in Accent::ALL {
            assert_eq!(Accent::from_name(a.name()), Some(a));
            assert!(!a.label().is_empty());
        }
        assert_eq!(Accent::from_name("unknown"), None);
    }

    #[test]
    fn set_dark_switches_scheme_only_when_polarity_differs() {
        set_scheme(Scheme::LightPaper);
        assert!(!is_dark());
        set_dark(false);
        assert_eq!(scheme(), Scheme::LightPaper);
        set_dark(true);
        assert_eq!(scheme(), Scheme::DarkGraphite);
        assert!(is_dark());

        set_scheme(Scheme::DarkWarm);
        set_dark(true);
        assert_eq!(scheme(), Scheme::DarkWarm);
        set_dark(false);
        assert_eq!(scheme(), Scheme::LightClassic);
        assert!(!is_dark());
    }

    #[test]
    fn ui_colors_and_palette_reflect_scheme_and_accent() {
        set_scheme(Scheme::LightPaper);
        set_accent(Accent::Pine);
        let ui = ui_colors();
        assert_eq!(ui.win_bg, Color::hex(0xFBFAF6));
        assert_eq!(ui.bar_bg, Color::hex(0xF3EFE7));
        assert_eq!(ui.stage_bg, Color::hex(0xEEEAE1));
        assert_eq!(ui.paper_bg, Color::hex(0xFFFEFB));
        assert_eq!(ui.accent, Color::hex(0x2D6A56));

        let pal = palette();
        assert_eq!(pal.paper, Color::hex(0xFBFAF6));
        assert_eq!(pal.text, Color::hex(0x24211C));
        assert_eq!(pal.accent, Color::hex(0x2D6A56));
        assert_eq!(surround().bg, Color::hex(0xEEEAE1));

        // Reset thread-locals to defaults.
        set_accent(Accent::Ink);
        set_scheme(Scheme::LightClassic);
        assert_eq!(palette(), Palette::LIGHT);
    }
}
