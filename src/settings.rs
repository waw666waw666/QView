//! The settings file: plain TOML in the user's AppData folder, created with defaults and
//! comments on first run, read by the Helper at start and by each Viewer when it opens.
//!
//! The file is read line by line rather than as one TOML document, so one bad line (a typo,
//! a missing quote) only costs that value: it falls back to its default and is reported in
//! [`Loaded::problems`], and every other value still applies. Writes are [`Edit`]s made in
//! place ([`save_edits`]): the Helper saves a [`Change`] (a placement, a Fill/Fit choice, the
//! tray's theme), the settings window saves what the user changed, and every other line,
//! comments included, stays as the user wrote it.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::documents::{
    theme::{Accent, Choice, Scheme},
    OpenContext, ViewMode,
};
/// Re-export of [`Scheme`] for IPC/helper callers referencing `settings::ColorScheme`.
pub use crate::documents::theme::Scheme as ColorScheme;
use crate::file_managers::{self, spec, FileManager, Switches};
use crate::hotkey::Hotkey;

/// What Space does on a file whose type is switched off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhenOff {
    /// Nothing: Explorer keeps the key, and a file handed to this type by its header gets a
    /// File card saying the type is off.
    Nothing,
    /// The file shows as plain text, while `text` is on (Markdown source, SVG's XML).
    AsText,
}

/// One `[types]` switch: everything about it that isn't the reader itself.
pub struct TypeSwitch {
    /// The key under `[types]`: a format's name (see `documents::formats`), or `other`.
    pub name: &'static str,
    /// Its checkbox in the settings window.
    pub label: &'static str,
    /// A word the README's "What it previews" table must contain; empty for none.
    pub readme: &'static str,
    pub off: WhenOff,
}

/// Every file type switch, in the order the settings file and window list them. A new switch
/// is a row here and a commented line in [`DEFAULT_FILE`]'s `[types]` block.
pub const SWITCHES: &[TypeSwitch] = &[
    TypeSwitch { name: "pdf", label: "PDF", readme: "PDF", off: WhenOff::Nothing },
    TypeSwitch { name: "sheet", label: "Spreadsheets (xlsx, xls, ods)", readme: "xlsx", off: WhenOff::Nothing },
    TypeSwitch { name: "csv", label: "CSV and TSV", readme: "csv", off: WhenOff::Nothing },
    TypeSwitch { name: "text", label: "Text, logs, code, JSON, XML", readme: "text", off: WhenOff::Nothing },
    TypeSwitch { name: "markdown", label: "Markdown, formatted", readme: "Markdown", off: WhenOff::AsText },
    TypeSwitch { name: "svg", label: "SVG drawings", readme: "SVG", off: WhenOff::AsText },
    TypeSwitch { name: "eps", label: "Illustrator and EPS (ai, eps)", readme: "EPS", off: WhenOff::Nothing },
    TypeSwitch { name: "image", label: "Pictures, incl. HEIC, AVIF, icons", readme: "png", off: WhenOff::Nothing },
    TypeSwitch { name: "raw", label: "Camera RAW (cr2, nef, arw, dng)", readme: "RAW", off: WhenOff::Nothing },
    TypeSwitch { name: "psd", label: "Photoshop (psd, psb)", readme: "psd", off: WhenOff::Nothing },
    TypeSwitch { name: "docx", label: "Word (docx)", readme: "docx", off: WhenOff::Nothing },
    TypeSwitch { name: "doc", label: "Word 97-2003 (doc)", readme: "doc", off: WhenOff::Nothing },
    TypeSwitch { name: "rtf", label: "Rich text (rtf)", readme: "rtf", off: WhenOff::Nothing },
    TypeSwitch { name: "odt", label: "OpenDocument text", readme: "odt", off: WhenOff::Nothing },
    TypeSwitch { name: "epub", label: "E-books (epub)", readme: "epub", off: WhenOff::Nothing },
    TypeSwitch { name: "ipynb", label: "Jupyter notebooks", readme: "ipynb", off: WhenOff::Nothing },
    TypeSwitch { name: "pptx", label: "PowerPoint (pptx)", readme: "pptx", off: WhenOff::Nothing },
    TypeSwitch { name: "odp", label: "OpenDocument slides", readme: "odp", off: WhenOff::Nothing },
    TypeSwitch { name: "ppt", label: "PowerPoint 97-2003", readme: "ppt", off: WhenOff::Nothing },
    TypeSwitch { name: "mail", label: "Emails (msg, eml)", readme: "msg", off: WhenOff::Nothing },
    TypeSwitch { name: "zip", label: "Archives (zip, 7z, rar, tar, iso)", readme: "zip", off: WhenOff::Nothing },
    TypeSwitch { name: "ics", label: "Calendar invites", readme: "calendar", off: WhenOff::Nothing },
    TypeSwitch { name: "vcf", label: "Contact cards", readme: "contact", off: WhenOff::Nothing },
    TypeSwitch { name: "sqlite", label: "SQLite databases", readme: "SQLite", off: WhenOff::Nothing },
    TypeSwitch { name: "font", label: "Fonts (ttf, otf, woff)", readme: "fonts", off: WhenOff::Nothing },
    TypeSwitch { name: "program", label: "Programs (exe, dll, msi)", readme: "exe", off: WhenOff::Nothing },
    TypeSwitch { name: "certificate", label: "Certificates (cer, pem, pfx)", readme: "certificates", off: WhenOff::Nothing },
    TypeSwitch { name: "torrent", label: "Torrents", readme: "torrents", off: WhenOff::Nothing },
    TypeSwitch { name: "audio", label: "Audio (mp3, m4a, flac, wav)", readme: "mp3", off: WhenOff::Nothing },
    TypeSwitch { name: "video", label: "Video (mp4, mov, mkv, wmv)", readme: "mp4", off: WhenOff::Nothing },
    TypeSwitch { name: "folder", label: "Folders", readme: "folders", off: WhenOff::Nothing },
    TypeSwitch { name: "other", label: "Anything else (File card)", readme: "", off: WhenOff::Nothing },
];

/// The names in [`SWITCHES`]: file types that can be switched off, by format name, plus
/// `other` for everything that would get a File card.
pub const TYPES: &[&str] = &type_names::<{ SWITCHES.len() }>();

const fn type_names<const N: usize>() -> [&'static str; N] {
    let mut out = [""; N];
    let mut i = 0;
    while i < N {
        out[i] = SWITCHES[i].name;
        i += 1;
    }
    out
}

const _: () = assert!(SWITCHES.len() <= 64, "TypeSet holds 64 switches");

/// Which [`SWITCHES`] are off, one bit each (all on by default). The Helper asks it on every
/// Space and arrow, and each opened document carries a copy in its [`OpenContext`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TypeSet {
    off: u64,
}

/// What [`TypeSet::shown`] says a type gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// Its own preview.
    Preview,
    /// Plain text (its switch is off, [`WhenOff::AsText`], and `text` is on).
    Text,
    /// Nothing: switched off.
    Off,
}

impl TypeSet {
    fn bit(name: &str) -> Option<u64> {
        SWITCHES.iter().position(|t| t.name == name).map(|i| 1 << i)
    }

    /// Whether switch `name` is on. A name that is no switch is never off.
    pub fn is_on(&self, name: &str) -> bool {
        Self::bit(name).is_none_or(|b| self.off & b == 0)
    }

    /// Switches `name` on or off; a name that is no switch is ignored.
    pub fn set(&mut self, name: &str, on: bool) {
        if let Some(b) = Self::bit(name) {
            if on {
                self.off &= !b;
            } else {
                self.off |= b;
            }
        }
    }

    /// This set with `name` switched off.
    pub fn without(mut self, name: &str) -> Self {
        self.set(name, false);
        self
    }

    /// Every switch off.
    pub fn none() -> Self {
        TypeSet { off: u64::MAX >> (64 - SWITCHES.len()) }
    }

    /// What a file of type `name` gets, given what that switch's off means.
    pub fn shown(&self, name: &str) -> Shown {
        if self.is_on(name) {
            return Shown::Preview;
        }
        match SWITCHES.iter().find(|t| t.name == name).map(|t| t.off) {
            Some(WhenOff::AsText) if self.is_on("text") => Shown::Text,
            _ => Shown::Off,
        }
    }
}

/// The switch named `name`, if there is one.
pub fn switch(name: &str) -> Option<&'static TypeSwitch> {
    SWITCHES.iter().find(|t| t.name == name)
}

/// Documents with a Fill/Fit toggle, by [view key](crate::documents::Document::view_key), and
/// how each opens until the user picks.
pub const VIEWS: &[(&str, ViewMode)] =
    &[("pdf", ViewMode::Fill), ("pptx", ViewMode::Fit), ("tiff", ViewMode::Fill), ("image", ViewMode::Fit)];

/// What a fresh settings file says. Parsing it gives [`Settings::default`].
pub const DEFAULT_FILE: &str = r#"# qlite settings. Settings in the tray menu edits this file for you and applies changes at
# once. Edited by hand, changes apply to the next Preview (file types: the next time the
# Helper starts). A value qlite can't read falls back to its default, and the tray says so
# once.

[types]
# Set a type to false to leave it alone: Space on such a file then does nothing.
pdf = true
sheet = true    # xlsx, xlsm, xlsb, xls, ods
csv = true      # csv, tsv
text = true     # txt, log, code and other plain text; code, JSON and XML are coloured. Also any
                # type not listed here whose start looks like text (README, .bashrc)
markdown = true # .md formatted; false shows it as plain text
svg = true      # SVG drawings drawn as pictures; false shows them as XML text
eps = true      # Illustrator .ai (its PDF copy) and EPS (the preview picture saved in it)
image = true    # png, jpg, gif, bmp, tiff, webp, heic, avif, ico, cur, emf, wmf, jxr
raw = true      # camera RAW (cr2, cr3, nef, arw, dng, raf, rw2...): the JPEG inside it
psd = true      # Photoshop psd and psb: the flattened picture, layers aren't read
docx = true
doc = true      # Word 97-2003
rtf = true
odt = true      # OpenDocument text (.odt, .ott); .ods opens as a sheet
epub = true     # e-books: the chapters as one scrolling page; DRM-protected books can't be shown
ipynb = true    # Jupyter notebooks: cells, coloured code and saved outputs; nothing is run
pptx = true
odp = true      # OpenDocument presentations (.odp, .otp), drawn like PowerPoint slides
ppt = true      # PowerPoint 97-2003: the text of each slide
mail = true     # Outlook msg and eml emails, with their attachments
zip = true      # archives: zip, 7z, rar, tar, gz, xz, bz2, iso, and zip-based packages (jar, apk,
                # nupkg, vsix, whl, cbz, msix...): the list of files inside; nothing is extracted
ics = true      # calendar events and meeting invitations
vcf = true      # contact cards
sqlite = true   # SQLite databases (sqlite, db...): the tables and their first rows, read-only
font = true     # ttf, otf, ttc, woff, woff2: names, licence and samples in the font
program = true  # exe, dll, msi...: version, maker and signer; never run or installed
certificate = true # cer, crt, pem, p7b, pfx: who it is for, dates, thumbprints
torrent = true  # .torrent: name, size, info hash, trackers and files; nothing is downloaded
audio = true    # mp3, m4a, aac, wav, wma, flac, ogg, opus, aiff, played by Windows
video = true    # mp4, mov, wmv, avi, mkv, webm, mpg, ts, flv..., played by Windows without the GPU
folder = true
other = true    # anything else, shown as a File card (as text if it looks like text)

[sheet]
# Spreadsheets and CSV grids show at most this many rows and columns.
max_rows = 5000
max_cols = 60

[view]
# Colours: "light" (default pure white), "dark", or "system" (follows Windows app mode).
# Theme in the tray menu changes this. PDFs, Word and PowerPoint pages and pictures keep
# their own colours in dark mode.
theme = "light"
# How each kind of preview is sized: "fill" (as wide as the window) or "fit" (a whole page
# or picture in view). The Fill / Fit button at the top right of a Preview (or F) changes
# these.
pdf = "fill"
pptx = "fit"
tiff = "fill"   # multi-page TIFF scans and faxes
image = "fit"   # single pictures; fill scrolls a tall screenshot at window width

[media]
# Audio and video start playing as soon as the Preview opens; false shows a video's first
# frame and waits for a click on it.
autoplay = true
# How loud audio and video play, 0 to 100 (100 is as loud as Windows plays them). The volume
# slider in a Preview changes this, so the next file plays as loud as the last one.
volume = 100

[program]
# Programs and installers (exe, dll, msi...): work out the file's SHA-256 once the card has
# opened, and compare it with a SHA256SUMS or <name>.sha256 file next to it. It reads the
# whole file in the background, which keeps a core busy for a moment on a big installer.
hash = false
# A "Look up on VirusTotal" link next to that hash: it opens VirusTotal's page for the hash
# in your browser. qlite itself sends nothing. Needs hash = true.
virustotal = false

[keys]
# The key that opens and closes a Preview: "space", or modifiers and one key joined by +,
# such as "ctrl+space", "alt+q" or "f3". Applies at once from the settings window, else when
# the Helper next starts.
preview = "space"

[apps]
# Experimental, not yet tested with these apps: Space in other file managers. Turning one on
# also turns on debug mode (see [debug]); if something goes wrong, please open an issue at
# https://github.com/davidmoffatt-web/qlite/issues. Applies at once from the settings
# window, else when the Helper next starts.
# Everything (voidtools): Space, the arrow keys and clicks in its results. Everything 1.4
# can't tell other programs which file is selected, so there qlite asks it to copy the path,
# reads it from the clipboard, then puts your clipboard back. Space only in 1.4.
everything = false
# File Pilot can't tell other programs which file is selected, so qlite presses its
# copy-path keys (Ctrl+Shift+C), reads the path from the clipboard, then puts your clipboard
# back. The path may show up in clipboard history (Win+V). Space only; arrows don't follow.
filepilot = false
# One Commander, the same way (its copy-path keys are also Ctrl+Shift+C).
onecommander = false
# RustyFiles, Arke and other apps that send the selected file to QuickLook themselves: qlite
# answers on QuickLook's pipe in its place. Turn on the app's QuickLook option (RustyFiles:
# Settings > DirectLook > "Space opens QuickLook"); the preview follows the selection. Quit
# QuickLook first, or it keeps the pipe.
quicklook_apps = false
# Whether Space also reaches File Pilot or One Commander after qlite opens or closes a
# preview there. Off, so their own Space actions (File Pilot's side panel, One Commander's
# preview) don't open alongside qlite's; turn on to keep them.
space_to_app = false

[debug]
# Log every event and metric (timings, memory, handles, key presses, selections) to
# qlite-debug.log in %LOCALAPPDATA%\qlite. Applies at once from the settings window, else when
# the Helper next starts.
enabled = false

[security]
# Each Preview locks itself down before it opens a file: it can read files but not change
# them, can't load add-in DLLs or run downloaded code, and can't read the clipboard. Set to
# false only if previews stop working (some remote-desktop add-ins need to load into every
# program). Applies to the next Preview.
sandbox = true
# Computers that pictures in a previewed file (Markdown, SVG) may be loaded from without
# asking, for example ["fs01", "files.corp.local"]. Opening a file on another computer signs
# in to it as you, so a link to a computer not listed here (or the file's own) isn't opened:
# the Preview says so and offers to load it for that file. Drive letters, mapped drives too,
# are always allowed. A short name (fs01) also covers its full name (fs01.corp.local).
trusted_servers = []
# Also start Previews in an AppContainer, so a file that takes one over can't read your
# other files, use the network or end your programs. If the container can't start, the
# Preview opens as before. Needs sandbox = true. Applies to the next Preview.
container = true

[updates]
# Look for a newer qlite when the settings window opens: one plain request to github.com,
# the only time qlite uses the network. false turns it off (Check now still works).
check = true
# Which builds the check offers: "stable" (releases), "beta" (beta builds too) or "test"
# (test builds too: the newest work, least tried). Going back to "stable" keeps the build
# you have until a release is newer.
channel = "stable"

[ui]
# Visual scheme: "light-classic", "light-paper", "light-cool", "dark-graphite", "dark-warm".
scheme = "light-classic"
# Accent colour: "ink", "slate", "pine", "clay".
accent = "ink"
# Active external theme extension ID from %APPDATA%\QView\extensions (empty = use built-in scheme).
custom_theme = ""
# Floating/docked toolbar placement: "top-left", "left-rail", "top-right", "bottom-center".
toolbar_pos = "top-left"
# Outline/TOC sidebar side: "left" or "right".
toc_side = "left"
# Settings trigger placement: "top-right" (default), "bottom-left", "bottom-right".
settings_pos = "top-right"
# Default preview window size preset: "compact" (740x560), "standard" (980x680), "wide" (1180x740), "custom".
win_size = "standard"
# Custom default preview window width in logical pixels (480..=1920), used when win_size = "custom".
custom_width = 980
# Custom default preview window height in logical pixels (380..=1200), used when win_size = "custom".
custom_height = 680
# Remember the window size/position from the last manual drag/resize.
remember_window_size = true
# Show text labels beside toolbar icons.
show_labels = false
# Auto-hide the toolbar while viewing images until the pointer moves near it.
img_auto_hide_bar = false
# Show the outline/TOC sidebar when a document has headings or bookmarks.
toc_visible = true
# Width of the outline/TOC sidebar in logical pixels (156..=300).
toc_width = 208
# Markdown: fold AI <think> / <UpdateVariable> blocks by default.
md_filter_ai = true
# DOCX/PPTX: automatically request background clean Office exact print-page conversion.
docx_exact_mode = true
# Media: pressing Space while viewing audio/video toggles play/pause instead of closing the Preview.
media_space_pause = false
# Toolbar buttons shown directly on the main bar (valid: toc, pin, open, context, clean, folder, copy, reload, theme).
toolbar_outer = ["toc", "pin", "open", "context"]
# Toolbar buttons placed inside the overflow menu.
toolbar_overflow = ["clean", "folder", "copy", "reload", "theme"]

[window]
# Where the Preview was last left, in screen pixels. qlite writes these when a Preview
# closes; delete them to have the next Preview open beside Explorer again.
"#;

/// Where the toolbar sits inside the Preview window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolbarPos {
    /// 左上横排（默认）
    #[default]
    TopLeft,
    /// 左侧竖条
    LeftRail,
    /// 右上横排
    TopRight,
    /// 底部居中
    BottomCenter,
}

impl ToolbarPos {
    pub const ALL: [ToolbarPos; 4] = [
        ToolbarPos::TopLeft,
        ToolbarPos::LeftRail,
        ToolbarPos::TopRight,
        ToolbarPos::BottomCenter,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ToolbarPos::TopLeft => "top-left",
            ToolbarPos::LeftRail => "left-rail",
            ToolbarPos::TopRight => "top-right",
            ToolbarPos::BottomCenter => "bottom-center",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ToolbarPos::TopLeft => "左上横排",
            ToolbarPos::LeftRail => "左侧竖条",
            ToolbarPos::TopRight => "右上横排",
            ToolbarPos::BottomCenter => "底部居中",
        }
    }

    pub fn from_name(s: &str) -> Option<ToolbarPos> {
        ToolbarPos::ALL.into_iter().find(|v| v.name() == s)
    }
}

/// Which edge the outline/TOC sidebar docks on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TocSide {
    /// 左侧（默认）
    #[default]
    Left,
    /// 右侧
    Right,
}

impl TocSide {
    pub const ALL: [TocSide; 2] = [TocSide::Left, TocSide::Right];

    pub fn name(self) -> &'static str {
        match self {
            TocSide::Left => "left",
            TocSide::Right => "right",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TocSide::Left => "左侧",
            TocSide::Right => "右侧",
        }
    }

    pub fn from_name(s: &str) -> Option<TocSide> {
        TocSide::ALL.into_iter().find(|v| v.name() == s)
    }
}

/// Where the settings trigger button sits in the Preview window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsPos {
    /// 左下角
    BottomLeft,
    /// 右下角
    BottomRight,
    /// 顶栏右侧（默认）
    #[default]
    TopRight,
}

impl SettingsPos {
    pub const ALL: [SettingsPos; 3] = [
        SettingsPos::BottomLeft,
        SettingsPos::BottomRight,
        SettingsPos::TopRight,
    ];

    pub fn name(self) -> &'static str {
        match self {
            SettingsPos::BottomLeft => "bottom-left",
            SettingsPos::BottomRight => "bottom-right",
            SettingsPos::TopRight => "top-right",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SettingsPos::BottomLeft => "左下角",
            SettingsPos::BottomRight => "右下角",
            SettingsPos::TopRight => "右上角",
        }
    }

    pub fn from_name(s: &str) -> Option<SettingsPos> {
        SettingsPos::ALL.into_iter().find(|v| v.name() == s)
    }
}

/// Default Preview window size preset (at 100% DPI scaling).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WinSize {
    /// 紧凑（740x560）
    Compact,
    /// 标准（980x680，默认）
    #[default]
    Standard,
    /// 宽屏（1180x740）
    Wide,
    /// 自定义宽高（取 `custom_width` × `custom_height`）
    Custom,
}

impl WinSize {
    pub const ALL: [WinSize; 4] = [WinSize::Compact, WinSize::Standard, WinSize::Wide, WinSize::Custom];

    pub fn name(self) -> &'static str {
        match self {
            WinSize::Compact => "compact",
            WinSize::Standard => "standard",
            WinSize::Wide => "wide",
            WinSize::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WinSize::Compact => "紧凑 (740×560)",
            WinSize::Standard => "标准 (980×680)",
            WinSize::Wide => "宽屏 (1180×740)",
            WinSize::Custom => "自定义尺寸",
        }
    }

    pub fn from_name(s: &str) -> Option<WinSize> {
        WinSize::ALL.into_iter().find(|v| v.name() == s)
    }

    /// Logical pixel `(width, height)` at 100% scaling (for presets; [`WinSize::Custom`]
    /// falls back to Standard here — use [`UiSettings::effective_dimensions`] for custom size).
    pub fn dimensions(self) -> (i32, i32) {
        match self {
            WinSize::Compact => (740, 560),
            WinSize::Standard | WinSize::Custom => (980, 680),
            WinSize::Wide => (1180, 740),
        }
    }
}

/// Bounds and defaults for `[ui] custom_width` / `custom_height`, in logical pixels.
pub const WIN_W_MIN: i32 = 480;
pub const WIN_W_MAX: i32 = 1920;
pub const WIN_H_MIN: i32 = 380;
pub const WIN_H_MAX: i32 = 1200;
pub const WIN_W_DEFAULT: i32 = 980;
pub const WIN_H_DEFAULT: i32 = 680;

/// Bounds and default for `[ui] toc_width`, in logical pixels.
pub const TOC_WIDTH_MIN: i32 = 156;
pub const TOC_WIDTH_MAX: i32 = 300;
pub const TOC_WIDTH_DEFAULT: i32 = 208;

/// All valid button IDs for `[ui] toolbar_outer` and `[ui] toolbar_overflow`.
pub const TOOLBAR_IDS: &[&str] = &["toc", "pin", "open", "context", "clean", "folder", "copy", "reload", "theme"];

/// Default buttons placed on the outer toolbar.
pub const DEFAULT_TOOLBAR_OUTER: &[&str] = &["toc", "pin", "open", "context"];

/// Default buttons placed inside the overflow popover.
pub const DEFAULT_TOOLBAR_OVERFLOW: &[&str] = &["clean", "folder", "copy", "reload", "theme"];

/// Modern QView UI chrome, layout and document-interaction settings (`[ui]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSettings {
    pub scheme: Scheme,
    pub accent: Accent,
    pub toolbar_pos: ToolbarPos,
    pub toc_side: TocSide,
    pub settings_pos: SettingsPos,
    pub win_size: WinSize,
    pub custom_width: i32,
    pub custom_height: i32,
    pub remember_window_size: bool,
    pub show_labels: bool,
    pub img_auto_hide_bar: bool,
    pub toc_visible: bool,
    pub toc_width: i32,
    pub md_filter_ai: bool,
    pub docx_exact_mode: bool,
    pub media_space_pause: bool,
    pub custom_theme: String,
    /// Ephemeral in-memory custom theme handover spec populated by Helper for AppContainer Viewers.
    pub runtime_theme_colors: Option<String>,
    /// Ephemeral in-memory enabled plugin routes populated by Helper for AppContainer Viewers.
    pub runtime_plugin_routes: Vec<crate::extensions::PluginRoute>,
    pub toolbar_outer: Vec<String>,
    pub toolbar_overflow: Vec<String>,
}

impl UiSettings {
    /// Effective logical `(width, height)` at 100% scaling, respecting [`WinSize::Custom`].
    pub fn effective_dimensions(&self) -> (i32, i32) {
        match self.win_size {
            WinSize::Custom => (
                self.custom_width.clamp(WIN_W_MIN, WIN_W_MAX),
                self.custom_height.clamp(WIN_H_MIN, WIN_H_MAX),
            ),
            preset => preset.dimensions(),
        }
    }
}

impl Default for UiSettings {
    fn default() -> Self {
        UiSettings {
            scheme: Scheme::LightClassic,
            accent: Accent::Ink,
            toolbar_pos: ToolbarPos::TopLeft,
            toc_side: TocSide::Left,
            settings_pos: SettingsPos::TopRight,
            win_size: WinSize::Standard,
            custom_width: WIN_W_DEFAULT,
            custom_height: WIN_H_DEFAULT,
            remember_window_size: true,
            show_labels: false,
            img_auto_hide_bar: false,
            toc_visible: true,
            toc_width: TOC_WIDTH_DEFAULT,
            md_filter_ai: true,
            docx_exact_mode: true,
            media_space_pause: false,
            custom_theme: String::new(),
            runtime_theme_colors: None,
            runtime_plugin_routes: Vec::new(),
            toolbar_outer: DEFAULT_TOOLBAR_OUTER.iter().map(|s| (*s).to_string()).collect(),
            toolbar_overflow: DEFAULT_TOOLBAR_OVERFLOW.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

/// The Preview's outer window rectangle, in physical screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The file type switches.
    pub types: TypeSet,
    pub max_rows: usize,
    pub max_cols: usize,
    /// Last placement of the Preview; `None` before the first Preview has closed.
    pub window: Option<WindowRect>,
    /// Debug mode (see `crate::debug`).
    pub debug: bool,
    /// Fill/Fit choices that differ from [`VIEWS`]' defaults, by view key.
    pub views: Vec<(&'static str, ViewMode)>,
    /// Light, dark, or as Windows is.
    pub theme: Choice,
    /// Whether a Viewer locks itself down before it opens a file.
    pub sandbox: bool,
    /// Computers a previewed file's picture links may reach without asking (see
    /// `documents::linked`).
    pub trusted_servers: Vec<String>,
    /// Whether the Helper starts Viewers in an AppContainer (on by default):
    /// they then read only the file they show, given to them as a handle.
    pub container: bool,
    /// Whether audio and video start playing as soon as they open.
    pub autoplay: bool,
    /// How loud audio and video play, 0 to [`MAX_VOLUME`].
    pub volume: u8,
    /// Whether a program's card works out its SHA-256.
    pub program_hash: bool,
    /// Whether that hash gets a "Look up on VirusTotal" link.
    pub virustotal: bool,
    /// The key that opens and closes a Preview.
    pub preview_key: Hotkey,
    /// The opt-in file managers switched on under `[apps]` (experimental, all off unless
    /// asked): one key per [`crate::file_managers::Spec::setting`].
    pub apps: Switches,
    /// Let Space through to File Pilot and One Commander too, after qlite acts on it.
    pub space_to_app: bool,
    /// Whether the settings window looks for a newer version when it opens.
    pub update_check: bool,
    /// Which builds the update check offers.
    pub update_channel: crate::update::Channel,
    /// Modern QView chrome, layout and document-interaction settings (`[ui]`).
    pub ui: UiSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            types: TypeSet::default(),
            max_rows: 5_000,
            max_cols: 60,
            window: None,
            debug: false,
            views: Vec::new(),
            theme: Choice::Light,
            sandbox: true,
            trusted_servers: Vec::new(),
            container: true,
            autoplay: true,
            volume: MAX_VOLUME,
            program_hash: false,
            virustotal: false,
            preview_key: Hotkey::default(),
            apps: Switches::default(),
            space_to_app: false,
            update_check: true,
            update_channel: crate::update::Channel::Stable,
            ui: UiSettings::default(),
        }
    }
}

/// The values the Helper's keyboard hook and shell side go by: the preview key and `[apps]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookKeys {
    pub preview_key: Hotkey,
    pub space_to_app: bool,
    pub apps: Switches,
}

/// The settings, and what could not be read (each one fell back to its default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loaded {
    pub settings: Settings,
    /// One line per value that fell back, for the one-time notice. Empty when all is well.
    pub problems: Vec<String>,
    /// The `(section, key)` pairs the administrator's file sets (see [`admin_path`]); their
    /// values in `settings` are the administrator's. Empty without such a file.
    pub locked: Vec<(&'static str, &'static str)>,
    /// Names in the administrator's `[admin] lock` that are no section qlite can lock (for the
    /// debug log: a typo there locks nothing).
    pub unknown_locks: Vec<String>,
}

impl Settings {
    /// Whether Space previews files of this type (a name from [`TYPES`]).
    pub fn type_enabled(&self, name: &str) -> bool {
        // Markdown and SVG switched off still preview, as plain text.
        self.types.shown(name) != Shown::Off
    }

    /// How documents with view key `key` open (Fill for an unknown key).
    pub fn view_mode(&self, key: &str) -> ViewMode {
        let set = self.views.iter().find(|(k, _)| *k == key);
        let default = VIEWS.iter().find(|(k, _)| *k == key);
        set.or(default).map_or(ViewMode::Fill, |(_, m)| *m)
    }

    /// Records `mode` for `key`, as the file would after saving [`Change::View`].
    pub fn set_view_mode(&mut self, key: &str, mode: ViewMode) {
        let Some(&(key, _)) = VIEWS.iter().find(|(k, _)| *k == key) else { return };
        self.views.retain(|(k, _)| *k != key);
        // Only choices that differ from the default are kept, so the defaults compare equal.
        if VIEWS.iter().any(|&(k, m)| k == key && m != mode) {
            self.views.push((key, mode));
        }
    }

    /// The experimental file manager supports switched on, by name, for the notice.
    pub fn experimental_apps(&self) -> Vec<&'static str> {
        self.apps.opt_in_on().into_iter().map(|m| spec(m).name).collect()
    }

    /// Debug mode: asked for, or on because an experimental file manager support is.
    /// What the Helper's keyboard hook goes by (see [`HookKeys`]).
    pub fn keys(&self) -> HookKeys {
        HookKeys {
            preview_key: self.preview_key,
            space_to_app: self.space_to_app,
            apps: self.apps,
        }
    }

    pub fn debug_on(&self) -> bool {
        self.debug
    }

    /// What a Viewer passes to every document it opens.
    pub fn open_context(&self, pdfium: Option<PathBuf>) -> OpenContext {
        OpenContext {
            max_rows: self.max_rows,
            max_cols: self.max_cols,
            pdfium,
            types: self.types,
            autoplay: self.autoplay,
            volume: self.volume,
            program_hash: self.program_hash,
            virustotal: self.virustotal,
            trusted_servers: self.trusted_servers.clone(),
            md_filter_ai: self.ui.md_filter_ai,
            docx_exact_mode: self.ui.docx_exact_mode,
            plugin_routes: self.ui.runtime_plugin_routes.clone(),
            ..OpenContext::default()
        }
    }

    pub fn parse(text: &str) -> Loaded {
        let mut s = Settings::default();
        let mut problems = Vec::new();
        let mut section = String::new();
        let (mut wx, mut wy, mut ww, mut wh) = (None, None, None, None);

        // Some editors (Notepad's "UTF-8 with BOM") start the file with a byte order mark.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for (n, raw) in text.lines().enumerate() {
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            let mut bad = |what: String| problems.push(format!("line {}: {what}", n + 1));
            if let Some(name) = line.strip_prefix('[') {
                match name.strip_suffix(']').map(str::trim) {
                    Some(name) => section = name.to_string(),
                    None => {
                        bad(format!("can't read section header {line:?}"));
                        section.clear();
                    }
                }
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                bad(format!("expected `name = value`, found {line:?}"));
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            if section == "runtime" {
                let unquoted = value.trim_matches('"');
                match key {
                    "theme_colors" => {
                        if unquoted.is_empty() {
                            s.ui.runtime_theme_colors = None;
                        } else {
                            s.ui.runtime_theme_colors = Some(unquoted.to_string());
                        }
                    }
                    "plugin_routes" => {
                        s.ui.runtime_plugin_routes = crate::extensions::decode_routes(unquoted);
                    }
                    _ => {}
                }
                continue;
            }
            if section == "window" && matches!(key, "x" | "y" | "width" | "height") {
                match value.parse::<i32>() {
                    Ok(v) => match key {
                        "x" => wx = Some(v),
                        "y" => wy = Some(v),
                        "width" => ww = Some(v),
                        _ => wh = Some(v),
                    },
                    Err(_) => bad(format!("window.{key} should be a whole number, found {value:?}")),
                }
                continue;
            }
            match field(&section, key) {
                Some(f) => {
                    if let Err(why) = (f.read)(&mut s, key, value) {
                        let default = (f.write)(&Settings::default(), key);
                        bad(format!("{section}.{key} {why}, found {value:?}; using {}", default.trim_matches('"')));
                    }
                }
                None => {
                    let full = if section.is_empty() { key.to_string() } else { format!("{section}.{key}") };
                    bad(format!("unknown setting {full:?}, ignored"));
                }
            }
        }

        // A placement is all or nothing; a partial one means "open beside Explorer".
        if let (Some(x), Some(y), Some(width), Some(height)) = (wx, wy, ww, wh) {
            if width > 0 && height > 0 {
                s.window = Some(WindowRect { x, y, width, height });
            }
        }
        Loaded { settings: s, problems, locked: Vec::new(), unknown_locks: Vec::new() }
    }
}

/// One setting (or a family of them, like the file types) in the file: its section and keys,
/// and how its value is read from and written to the file's text. Reading and every save go
/// through this table, so a new setting is a field on [`Settings`], its default, a line in
/// [`DEFAULT_FILE`] and one row here. The window placement is the one exception: its four
/// values only count together.
struct Field {
    section: &'static str,
    keys: Keys,
    /// The value for `key` as the file writes it (strings quoted).
    write: fn(&Settings, &str) -> String,
    /// Takes the file's value for `key`; Err says what it should have been.
    read: fn(&mut Settings, &str, &str) -> Result<(), String>,
}

#[derive(Clone, Copy)]
enum Keys {
    One(&'static str),
    /// Every name in [`TYPES`].
    Types,
    /// Every key in [`VIEWS`].
    Views,
    /// Every opt-in file manager's switch ([`crate::file_managers::Spec::setting`]).
    Apps,
}

impl Keys {
    fn has(self, key: &str) -> bool {
        match self {
            Keys::One(k) => k == key,
            Keys::Types => TYPES.contains(&key),
            Keys::Views => VIEWS.iter().any(|(k, _)| *k == key),
            Keys::Apps => FileManager::from_setting(key).is_some(),
        }
    }

    fn each(self) -> Vec<&'static str> {
        match self {
            Keys::One(k) => vec![k],
            Keys::Types => TYPES.to_vec(),
            Keys::Views => VIEWS.iter().map(|(k, _)| *k).collect(),
            Keys::Apps => file_managers::ALL.iter().filter_map(|m| spec(*m).setting).collect(),
        }
    }
}

fn want_bool(v: &str) -> Result<bool, String> {
    parse_bool(v).ok_or_else(|| "should be true or false".to_string())
}

fn want_count(v: &str) -> Result<usize, String> {
    parse_count(v).ok_or_else(|| "should be a whole number above 0".to_string())
}

/// The loudest `[media] volume`: as loud as Windows plays the file.
pub const MAX_VOLUME: u8 = 100;

/// A volume as the settings file (or a Viewer's save) writes it: 0 to [`MAX_VOLUME`].
pub fn parse_volume(v: &str) -> Option<u8> {
    v.bytes().all(|b| b.is_ascii_digit()).then(|| v.parse::<u8>().ok()).flatten().filter(|&n| n <= MAX_VOLUME)
}

/// Parses a positive integer setting and clamps it into `min..=max`.
pub fn parse_clamped_i32(v: &str, min: i32, max: i32) -> Option<i32> {
    let clean = v.trim().replace('_', "");
    if clean.is_empty() || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    clean.parse::<i32>().ok().filter(|&n| n > 0).map(|n| n.clamp(min, max))
}

/// Parses `[ui] toc_width` from a settings file, clamping positive values to
/// [`TOC_WIDTH_MIN`]..=[`TOC_WIDTH_MAX`].
pub fn parse_toc_width(v: &str) -> Option<i32> {
    parse_clamped_i32(v, TOC_WIDTH_MIN, TOC_WIDTH_MAX)
}

/// Parses a toolbar button ID list, ensuring every ID belongs to [`TOOLBAR_IDS`].
pub fn parse_toolbar_ids(v: &str) -> Option<Vec<String>> {
    let raw = parse_list(v)?;
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let lower = item.to_ascii_lowercase();
        let valid = TOOLBAR_IDS.iter().copied().find(|&id| id == lower)?;
        out.push(valid.to_string());
    }
    Some(out)
}

/// A list of names on one line: `["fs01", "files.corp.local"]` (`[]` for none). Names are
/// quoted, and may not hold a quote, a comma or a bracket.
pub fn parse_list(v: &str) -> Option<Vec<String>> {
    let inner = v.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut out: Vec<String> = Vec::new();
    for item in inner.split(',').map(str::trim) {
        if item.is_empty() {
            continue;
        }
        let name = item.strip_prefix('"')?.strip_suffix('"')?.trim();
        if name.is_empty() || name.contains(['"', '[', ']']) {
            return None;
        }
        if !out.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            out.push(name.to_string());
        }
    }
    Some(out)
}

fn write_list(names: &[String]) -> String {
    format!("[{}]", names.iter().map(|n| quoted(n)).collect::<Vec<_>>().join(", "))
}

fn quoted(v: &str) -> String {
    format!("\"{v}\"")
}

/// A true/false setting held in one field of [`Settings`].
macro_rules! flag {
    ($section:literal, $key:literal, $field:ident) => {
        Field {
            section: $section,
            keys: Keys::One($key),
            write: |s, _| s.$field.to_string(),
            read: |s, _, v| {
                s.$field = want_bool(v)?;
                Ok(())
            },
        }
    };
}

/// Every setting, in the order [`DEFAULT_FILE`] lists them.
const FIELDS: &[Field] = &[
    Field {
        section: "types",
        keys: Keys::Types,
        write: |s, k| s.types.is_on(k).to_string(),
        read: |s, k, v| {
            s.types.set(k, want_bool(v)?);
            Ok(())
        },
    },
    Field {
        section: "sheet",
        keys: Keys::One("max_rows"),
        write: |s, _| s.max_rows.to_string(),
        read: |s, _, v| {
            s.max_rows = want_count(v)?;
            Ok(())
        },
    },
    Field {
        section: "sheet",
        keys: Keys::One("max_cols"),
        write: |s, _| s.max_cols.to_string(),
        read: |s, _, v| {
            s.max_cols = want_count(v)?;
            Ok(())
        },
    },
    Field {
        section: "view",
        keys: Keys::One("theme"),
        write: |s, _| quoted(s.theme.name()),
        read: |s, _, v| {
            s.theme = Choice::from_name(v.trim_matches('"')).ok_or_else(|| "should be \"system\", \"light\" or \"dark\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "view",
        keys: Keys::Views,
        write: |s, k| quoted(s.view_mode(k).name()),
        read: |s, k, v| {
            let mode = ViewMode::from_name(v.trim_matches('"')).ok_or_else(|| "should be \"fill\" or \"fit\"".to_string())?;
            s.set_view_mode(k, mode);
            Ok(())
        },
    },
    flag!("media", "autoplay", autoplay),
    Field {
        section: "media",
        keys: Keys::One("volume"),
        write: |s, _| s.volume.to_string(),
        read: |s, _, v| {
            s.volume = parse_volume(v.trim()).ok_or_else(|| format!("should be a whole number from 0 to {MAX_VOLUME}"))?;
            Ok(())
        },
    },
    flag!("program", "hash", program_hash),
    flag!("program", "virustotal", virustotal),
    Field {
        section: "keys",
        keys: Keys::One("preview"),
        write: |s, _| quoted(&s.preview_key.name()),
        read: |s, _, v| {
            s.preview_key = Hotkey::parse(v.trim_matches('"')).map_err(|why| format!("can't be used: {why}"))?;
            Ok(())
        },
    },
    Field {
        section: "apps",
        keys: Keys::Apps,
        write: |s, k| FileManager::from_setting(k).is_some_and(|m| s.apps.on(m)).to_string(),
        read: |s, k, v| {
            if let Some(m) = FileManager::from_setting(k) {
                s.apps.set(m, want_bool(v)?);
            }
            Ok(())
        },
    },
    flag!("apps", "space_to_app", space_to_app),
    flag!("debug", "enabled", debug),
    flag!("security", "sandbox", sandbox),
    Field {
        section: "security",
        keys: Keys::One("trusted_servers"),
        write: |s, _| write_list(&s.trusted_servers),
        read: |s, _, v| {
            s.trusted_servers = parse_list(v).ok_or_else(|| "should be a list of names, like [\"fs01\", \"files.corp.local\", \"*.corp.local\"]".to_string())?;
            Ok(())
        },
    },
    flag!("security", "container", container),
    flag!("updates", "check", update_check),
    Field {
        section: "updates",
        keys: Keys::One("channel"),
        write: |s, _| quoted(s.update_channel.name()),
        read: |s, _, v| {
            s.update_channel = crate::update::Channel::from_name(v.trim_matches('"')).ok_or_else(|| "should be \"stable\", \"beta\" or \"test\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("scheme"),
        write: |s, _| quoted(s.ui.scheme.name()),
        read: |s, _, v| {
            s.ui.scheme = Scheme::from_name(v.trim_matches('"'))
                .ok_or_else(|| "should be \"light-classic\", \"light-paper\", \"light-cool\", \"dark-graphite\" or \"dark-warm\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("accent"),
        write: |s, _| quoted(s.ui.accent.name()),
        read: |s, _, v| {
            s.ui.accent = Accent::from_name(v.trim_matches('"'))
                .ok_or_else(|| "should be \"ink\", \"slate\", \"pine\" or \"clay\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("custom_theme"),
        write: |s, _| quoted(&s.ui.custom_theme),
        read: |s, _, v| {
            let clean = v.trim_matches('"').trim();
            if clean.is_empty() {
                s.ui.custom_theme.clear();
                Ok(())
            } else if crate::extensions::is_valid_ext_id(clean) {
                s.ui.custom_theme = clean.to_string();
                Ok(())
            } else {
                Err("should be an empty string or valid extension id".to_string())
            }
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("toolbar_pos"),
        write: |s, _| quoted(s.ui.toolbar_pos.name()),
        read: |s, _, v| {
            s.ui.toolbar_pos = ToolbarPos::from_name(v.trim_matches('"'))
                .ok_or_else(|| "should be \"top-left\", \"left-rail\", \"top-right\" or \"bottom-center\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("toc_side"),
        write: |s, _| quoted(s.ui.toc_side.name()),
        read: |s, _, v| {
            s.ui.toc_side = TocSide::from_name(v.trim_matches('"'))
                .ok_or_else(|| "should be \"left\" or \"right\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("settings_pos"),
        write: |s, _| quoted(s.ui.settings_pos.name()),
        read: |s, _, v| {
            s.ui.settings_pos = SettingsPos::from_name(v.trim_matches('"'))
                .ok_or_else(|| "should be \"bottom-left\", \"bottom-right\" or \"top-right\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("win_size"),
        write: |s, _| quoted(s.ui.win_size.name()),
        read: |s, _, v| {
            s.ui.win_size = WinSize::from_name(v.trim_matches('"'))
                .ok_or_else(|| "should be \"compact\", \"standard\", \"wide\" or \"custom\"".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("custom_width"),
        write: |s, _| s.ui.custom_width.clamp(WIN_W_MIN, WIN_W_MAX).to_string(),
        read: |s, _, v| {
            s.ui.custom_width = parse_clamped_i32(v, WIN_W_MIN, WIN_W_MAX)
                .ok_or_else(|| format!("should be a whole number from {WIN_W_MIN} to {WIN_W_MAX}"))?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("custom_height"),
        write: |s, _| s.ui.custom_height.clamp(WIN_H_MIN, WIN_H_MAX).to_string(),
        read: |s, _, v| {
            s.ui.custom_height = parse_clamped_i32(v, WIN_H_MIN, WIN_H_MAX)
                .ok_or_else(|| format!("should be a whole number from {WIN_H_MIN} to {WIN_H_MAX}"))?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("remember_window_size"),
        write: |s, _| s.ui.remember_window_size.to_string(),
        read: |s, _, v| {
            s.ui.remember_window_size = want_bool(v)?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("show_labels"),
        write: |s, _| s.ui.show_labels.to_string(),
        read: |s, _, v| {
            s.ui.show_labels = want_bool(v)?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("img_auto_hide_bar"),
        write: |s, _| s.ui.img_auto_hide_bar.to_string(),
        read: |s, _, v| {
            s.ui.img_auto_hide_bar = want_bool(v)?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("toc_visible"),
        write: |s, _| s.ui.toc_visible.to_string(),
        read: |s, _, v| {
            s.ui.toc_visible = want_bool(v)?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("toc_width"),
        write: |s, _| s.ui.toc_width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX).to_string(),
        read: |s, _, v| {
            s.ui.toc_width = parse_toc_width(v)
                .ok_or_else(|| format!("should be a whole number from {TOC_WIDTH_MIN} to {TOC_WIDTH_MAX}"))?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("md_filter_ai"),
        write: |s, _| s.ui.md_filter_ai.to_string(),
        read: |s, _, v| {
            s.ui.md_filter_ai = want_bool(v)?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("docx_exact_mode"),
        write: |s, _| s.ui.docx_exact_mode.to_string(),
        read: |s, _, v| {
            s.ui.docx_exact_mode = want_bool(v)?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("media_space_pause"),
        write: |s, _| s.ui.media_space_pause.to_string(),
        read: |s, _, v| {
            s.ui.media_space_pause = want_bool(v)?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("toolbar_outer"),
        write: |s, _| write_list(&s.ui.toolbar_outer),
        read: |s, _, v| {
            s.ui.toolbar_outer = parse_toolbar_ids(v)
                .ok_or_else(|| "should be a list of valid toolbar button ids".to_string())?;
            Ok(())
        },
    },
    Field {
        section: "ui",
        keys: Keys::One("toolbar_overflow"),
        write: |s, _| write_list(&s.ui.toolbar_overflow),
        read: |s, _, v| {
            s.ui.toolbar_overflow = parse_toolbar_ids(v)
                .ok_or_else(|| "should be a list of valid toolbar button ids".to_string())?;
            Ok(())
        },
    },
];

/// The row for `section.key`, if qlite knows that setting.
fn field(section: &str, key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.section == section && f.keys.has(key))
}

/// Every setting the table knows, as `(section, key)`, in file order. The window placement
/// isn't included.
pub fn known_keys() -> Vec<(&'static str, &'static str)> {
    FIELDS.iter().flat_map(|f| f.keys.each().into_iter().map(move |k| (f.section, k))).collect()
}

/// The settings file: `settings.toml` beside the executable if there is one (portable use, say
/// from a USB stick), else `%APPDATA%\QView\settings.toml` (roaming, with one-time
/// non-destructive migration from legacy `%APPDATA%\qlite\settings.toml`).
///
/// Worked out once per process. The Helper passes its answer to the processes it starts
/// (`launch::Launch::settings_path`), so a Viewer doesn't look in the exe's folder again: on a Shared host
/// that folder is often a network share, and every Preview would pay the round trip.
pub fn default_path() -> Option<PathBuf> {
    static PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        if let Some(p) = &crate::launch::given().settings_path {
            return Some(p.clone());
        }
        let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
        choose_qview_path(exe_dir.as_deref(), std::env::var_os("APPDATA").map(PathBuf::from).as_deref())
    })
    .clone()
}

/// Legacy path chooser kept for backward-compatible tests (`%APPDATA%\qlite\settings.toml`).
pub fn choose_path(exe_dir: Option<&Path>, appdata: Option<&Path>) -> Option<PathBuf> {
    let beside = exe_dir.map(|d| d.join(PORTABLE_FILE));
    beside.filter(|p| p.is_file()).or_else(|| appdata.map(|d| d.join("qlite").join("settings.toml")))
}

/// QView roaming settings path chooser (`settings.toml` beside the exe when portable, else
/// `%APPDATA%\QView\settings.toml`), automatically copying a legacy
/// `%APPDATA%\qlite\settings.toml` once if the new file does not exist yet (never deleting
/// the legacy file).
pub fn choose_qview_path(exe_dir: Option<&Path>, appdata: Option<&Path>) -> Option<PathBuf> {
    let beside = exe_dir.map(|d| d.join(PORTABLE_FILE));
    if let Some(portable) = beside.filter(|p| p.is_file()) {
        return Some(portable);
    }
    let roaming = appdata?;
    let target = roaming.join("QView").join(PORTABLE_FILE);
    let legacy = roaming.join("qlite").join(PORTABLE_FILE);
    migrate_legacy_file(&legacy, &target);
    Some(target)
}

/// One-time non-destructive migration: if `target` does not exist yet and `legacy` is a
/// regular file, copies `legacy` into `target` without ever deleting `legacy`.
pub fn migrate_legacy_file(legacy: &Path, target: &Path) {
    if target.exists() || !legacy.is_file() {
        return;
    }
    let Ok(bytes) = std::fs::read(legacy) else { return };
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true).open(target) {
        let _ = std::io::Write::write_all(&mut file, &bytes);
    }
}

fn maybe_migrate_sibling_legacy(path: &Path) {
    let is_settings_file = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(PORTABLE_FILE));
    if !is_settings_file {
        return;
    }
    let Some(parent) = path.parent() else { return };
    let is_qview_dir = parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("QView"));
    if !is_qview_dir {
        return;
    }
    let Some(root) = parent.parent() else { return };
    let legacy = root.join("qlite").join(PORTABLE_FILE);
    migrate_legacy_file(&legacy, path);
}

/// The settings file's name beside the exe that makes QView portable.
pub const PORTABLE_FILE: &str = "settings.toml";

/// `%LOCALAPPDATA%\QView`: the user's own folder for the debug log, first-launch marker,
/// cache and the logs of every process except the Viewer, which writes in `AppData\LocalLow\qlite`
/// (`win::low_dir`). The exe's folder is shared (and often read-only) on a Shared host.
pub fn log_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("QView"))
}

/// Reads the settings file, creating it with [`DEFAULT_FILE`] if there is none (after
/// checking for a legacy `%APPDATA%\qlite\settings.toml` to migrate). Never fails:
/// a file that can't be read gives the defaults and says why in `problems`.
pub fn load_or_create(path: &Path) -> Loaded {
    match std::fs::read_to_string(path) {
        Ok(text) => Settings::parse(&text),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            maybe_migrate_sibling_legacy(path);
            if let Ok(text) = std::fs::read_to_string(path) {
                return Settings::parse(&text);
            }
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, DEFAULT_FILE);
            Settings::parse(DEFAULT_FILE)
        }
        Err(e) => Loaded {
            settings: Settings::default(),
            problems: vec![format!("can't read {}: {e}; using the defaults", path.display())],
            locked: Vec::new(),
            unknown_locks: Vec::new(),
        },
    }
}

/// The administrator's settings file: `%ProgramData%\QView\settings.toml` (falling back to
/// `%ProgramData%\qlite\settings.toml` when an existing legacy administrator file is present),
/// in the same format as the user's. Every key it sets overrides the user's value in every
/// process (see [`merge_admin`]). QView only reads it: it never writes or creates it. None
/// without `%ProgramData%`. Any user can create files here, so a caller must only honour the
/// file when [`admin_file_trusted`] says so (`win::trust` gathers what it needs).
pub fn admin_path() -> Option<PathBuf> {
    admin_dir().map(|d| d.join("settings.toml"))
}

/// `%ProgramData%\QView` (with fallback to legacy `%ProgramData%\qlite` if a legacy admin
/// settings file exists there and `%ProgramData%\QView\settings.toml` does not).
pub fn admin_dir() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("PROGRAMDATA").filter(|d| !d.is_empty())?);
    let qview = root.join("QView");
    let legacy = root.join("qlite");
    if !qview.join("settings.toml").exists() && legacy.join("settings.toml").exists() {
        return Some(legacy);
    }
    Some(qview)
}

/// The owners whose files in `%ProgramData%\qlite` count as the administrator's:
/// BUILTIN\Administrators, SYSTEM and TrustedInstaller, as string SIDs.
pub const ADMIN_OWNERS: [&str; 3] = [
    "S-1-5-32-544",
    "S-1-5-18",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// Whether an owner (a string SID, None when it couldn't be read) is an administrator
/// principal.
pub fn admin_owner_allowed(owner: Option<&str>) -> bool {
    owner.is_some_and(|sid| ADMIN_OWNERS.iter().any(|a| a.eq_ignore_ascii_case(sid)))
}

/// What was seen of one open file or folder: its owner, whether it is a reparse point (a
/// link or junction), and how many names (hard links) it has.
#[derive(Clone, Copy, Debug)]
pub struct Seen<'a> {
    pub owner: Option<&'a str>,
    pub reparse: bool,
    pub links: u32,
}

impl Seen<'_> {
    /// Itself, not a way to somewhere else: neither a link nor a second name of a file that
    /// lives elsewhere.
    pub fn plain(&self) -> bool {
        !self.reparse && self.links <= 1
    }

    /// An administrator's own, and [`plain`](Self::plain).
    pub fn trusted(&self) -> bool {
        self.plain() && admin_owner_allowed(self.owner)
    }
}

/// One entry of a file's or folder's permission list, as [`others_may_change`] reads it.
#[derive(Clone, Copy, Debug)]
pub struct Ace<'a> {
    /// An "allow" entry (deny entries only take rights away, so they never count here).
    pub allow: bool,
    /// The entry is only passed on to what is made inside, not applied to the item itself.
    pub inherit_only: bool,
    pub mask: u32,
    pub sid: &'a str,
}

/// Whether a permission list lets everyone, all signed-in users, or the Users or Guests group
/// change the item: write to a file or add to a folder, or change its permissions or owner.
/// What an administrator or the item's own creator was given doesn't count: these are the
/// entries that would let any other user of a shared computer change it. `None` (no list at
/// all) lets anyone do anything.
pub fn others_may_change<'a>(aces: Option<impl IntoIterator<Item = Ace<'a>>>) -> bool {
    // Everyone, Anonymous, Interactive, Authenticated Users, Users, Guests.
    const OTHERS: [&str; 6] = ["S-1-1-0", "S-1-5-7", "S-1-5-4", "S-1-5-11", "S-1-5-32-545", "S-1-5-32-546"];
    // Write data / add file, append data / add folder, change permissions, take ownership,
    // generic all, generic write.
    const CHANGE: u32 = 0x2 | 0x4 | 0x4_0000 | 0x8_0000 | 0x1000_0000 | 0x4000_0000;
    let Some(aces) = aces else { return true };
    aces.into_iter().any(|a| a.allow && !a.inherit_only && a.mask & CHANGE != 0 && OTHERS.contains(&a.sid))
}

/// Whether the administrator's settings file is honoured: its folder and the file are both
/// an administrator's and neither is a reparse point.
pub fn admin_file_trusted(folder: Seen, file: Seen) -> bool {
    folder.trusted() && file.trusted()
}

/// What became of the administrator's settings file (`win::trust::admin_file` reads it; the
/// Helper holds the last result, see [`AdminFileState::after`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AdminFileState {
    /// There is none: every user's own settings apply.
    #[default]
    Missing,
    /// It is the administrator's, and every user's qlite follows this text.
    Honoured(String),
    /// It is there, but every user's qlite ignores it.
    Ignored(Ignored),
}

/// Why the administrator's settings file is ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ignored {
    /// Its folder isn't an administrator's, or is a link.
    Folder,
    /// The file is a link or a hard link, or isn't an administrator's.
    File,
    /// An administrator's file that other users' permissions let them change.
    Writable,
    /// It couldn't be opened or read (the text says why).
    Unreadable(String),
}

impl Ignored {
    /// Why, as the end of "qlite ignores it because ...".
    pub fn reason(&self) -> &str {
        match self {
            Ignored::Unreadable(why) => why,
            other => other.reason_static(),
        }
    }

    /// [`reason`](Self::reason) without the error's own words.
    pub fn reason_static(&self) -> &'static str {
        match self {
            Ignored::Folder => "its folder isn't owned by an administrator or is a link",
            Ignored::File => "it is a link, or isn't owned by an administrator",
            Ignored::Writable => "its permissions let other users change it",
            Ignored::Unreadable(_) => "it couldn't be read",
        }
    }

    /// What an administrator does about it, for the administrator's windows.
    pub fn fix(&self) -> &'static str {
        match self {
            Ignored::Folder | Ignored::File => {
                "In Explorer: right-click C:\\ProgramData\\qlite > Properties > Security > Advanced, change the owner to this computer's \
                 Administrators group and tick \"Replace owner on subcontainers and objects\". Or delete that folder and qlite makes a new one."
            }
            Ignored::Writable => {
                "In Explorer: right-click settings.toml in C:\\ProgramData\\qlite > Properties > Security, and take Modify and Write away from \
                 Everyone, Users, Authenticated Users and Guests (Read is fine). Or delete the file and save Settings for everyone again."
            }
            Ignored::Unreadable(_) => "Check that nothing holds the file open, then save Settings for everyone again.",
        }
    }
}

impl AdminFileState {
    /// The text every user's qlite follows, if any.
    pub fn text(&self) -> Option<&str> {
        match self {
            AdminFileState::Honoured(text) => Some(text),
            _ => None,
        }
    }

    /// What to hold after reading the file again while `held` was held: a file that is there
    /// but couldn't be read this time (held open for a moment, say) keeps the honoured text,
    /// so a hiccup doesn't drop the administrator's values and locks. Anything else replaces it.
    pub fn after(self, held: &AdminFileState) -> AdminFileState {
        match (self, held) {
            (AdminFileState::Ignored(Ignored::Unreadable(_)), AdminFileState::Honoured(text)) => AdminFileState::Honoured(text.clone()),
            (now, _) => now,
        }
    }

    /// One line for the administrator's window.
    pub fn status(&self) -> String {
        match self {
            AdminFileState::Missing => "Settings for everyone: none set yet.".to_string(),
            AdminFileState::Honoured(_) => "Settings for everyone: in use by every user's qlite.".to_string(),
            AdminFileState::Ignored(why) => format!("Settings for everyone are IGNORED by every user's qlite: {}. How to fix it is in the box below.", why.reason()),
        }
    }
}

/// Puts what the administrator's file `admin` sets on top of `s`: only the keys it has, each
/// read as the user's file reads it. A line that can't be read, or names no setting, is
/// skipped (so a typo costs that one value, and a file that isn't settings at all changes
/// nothing). The window placement is the user's own and isn't taken.
///
/// `lock = ["types", "apps"]` under `[admin]` locks whole sections: every key in them takes
/// qlite's default unless the file sets it, whatever the user's file says. Returns the keys
/// set, those sections' keys included.
pub fn merge_admin(s: &mut Settings, admin: &str) -> Vec<(&'static str, &'static str)> {
    let admin = admin.strip_prefix('\u{feff}').unwrap_or(admin);
    let mut locked: Vec<(&'static str, &'static str)> = Vec::new();
    let defaults = Settings::default();
    let sections = admin_locks(admin);
    for f in FIELDS.iter().filter(|f| sections.contains(&f.section)) {
        for key in f.keys.each() {
            let _ = (f.read)(s, key, &(f.write)(&defaults, key));
            if !locked.contains(&(f.section, key)) {
                locked.push((f.section, key));
            }
        }
    }
    for key in merge_keys(s, admin) {
        if !locked.contains(&key) {
            locked.push(key);
        }
    }
    locked
}

/// Takes each value `admin` sets into `s` (as the user's file reads it) and returns those
/// keys, in file order. Lines that can't be read, or name no setting, are skipped.
fn merge_keys(s: &mut Settings, admin: &str) -> Vec<(&'static str, &'static str)> {
    let mut set: Vec<(&'static str, &'static str)> = Vec::new();
    let mut section = String::new();
    for raw in admin.lines() {
        let line = strip_comment(raw).trim();
        if let Some(name) = header(line) {
            section = name.to_string();
            continue;
        }
        if line.starts_with('[') {
            // A header that can't be read: its keys belong to no section we know, as in `parse`.
            section.clear();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim());
        let Some(f) = field(&section, key) else { continue };
        let Some(known) = f.keys.each().into_iter().find(|k| *k == key) else { continue };
        if (f.read)(s, key, value).is_ok() && !set.contains(&(f.section, known)) {
            set.push((f.section, known));
        }
    }
    set
}

/// The sections that can be locked whole with `[admin] lock`: every section of the file but
/// `[window]`, which is each user's own (and isn't in [`FIELDS`]), in the file's order.
pub fn lockable() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for f in FIELDS {
        if !out.contains(&f.section) {
            out.push(f.section);
        }
    }
    out
}

/// The sections `lock` under `[admin]` names: a list (`["types", "apps"]`, on one line or
/// several) or one name (`"apps"`). Names qlite doesn't know are skipped ([`admin_lock_names`]
/// gives them).
pub fn admin_locks(admin: &str) -> Vec<&'static str> {
    admin_lock_names(admin).0
}

/// [`admin_locks`], and the names in `lock` that are no section qlite can lock.
pub fn admin_lock_names(admin: &str) -> (Vec<&'static str>, Vec<String>) {
    let (mut out, mut unknown) = (Vec::new(), Vec::new());
    let lockable = lockable();
    for name in admin_list(admin, "lock") {
        match lockable.iter().find(|l| l.eq_ignore_ascii_case(&name)) {
            Some(known) if !out.contains(known) => out.push(*known),
            Some(_) => {}
            None => unknown.push(name),
        }
    }
    (out, unknown)
}

/// The strings `key` under `[admin]` holds: a list (`["a", "b"]`, on one line or several) or
/// one value (`"a"`), unquoted (`\\` in a quoted value is one backslash). Empty without it.
pub fn admin_list(admin: &str, key: &str) -> Vec<String> {
    let mut section = "";
    let mut out = Vec::new();
    let mut lines = admin.lines();
    while let Some(raw) = lines.next() {
        let line = strip_comment(raw).trim();
        if line.starts_with('[') {
            section = header(line).unwrap_or("");
            continue;
        }
        let Some((k, value)) = line.split_once('=') else { continue };
        if section != "admin" || k.trim() != key {
            continue;
        }
        let mut value = value.trim().to_string();
        // A list spread over several lines runs to its `]`.
        if value.starts_with('[') {
            while !value.contains(']') {
                let Some(more) = lines.next() else { break };
                value.push(' ');
                value.push_str(strip_comment(more).trim());
            }
        }
        let list = value.strip_prefix('[').map_or(value.as_str(), |v| v.split(']').next().unwrap_or(v));
        for name in list.split(',').map(|n| n.trim()).filter(|n| !n.is_empty()) {
            let name = match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
                Some(quoted) => quoted.replace("\\\\", "\\"),
                None => name.trim_matches('"').to_string(),
            };
            if !name.trim().is_empty() {
                out.push(name.trim().to_string());
            }
        }
    }
    out
}

/// [`load_or_create`] for `path` (the defaults when None), with the text of the
/// administrator's file `admin` merged over it. The caller reads that file, through a handle
/// it has checked (see [`admin_file_trusted`]).
pub fn load(path: Option<&Path>, admin: Option<&str>) -> Loaded {
    let loaded = match path {
        Some(p) => load_or_create(p),
        None => Settings::parse(DEFAULT_FILE),
    };
    with_admin(loaded, admin)
}

/// [`load`] from the files' text, read by someone else: a Viewer in an AppContainer can open
/// neither file, so the Helper passes their text (`launch::Launch::settings_text`, `admin_text`).
pub fn load_text(user: &str, admin: Option<&str>) -> Loaded {
    with_admin(Settings::parse(user), admin)
}

/// Removes any pre-existing `[runtime]` section (and its key-value lines up to the next
/// section header) so user-edited `settings.toml` files can never inject or retain runtime
/// extension handover fields.
fn strip_runtime_section(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = String::with_capacity(text.len());
    let mut in_runtime = false;
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if let Some(name) = header(line) {
            in_runtime = name.eq_ignore_ascii_case("runtime");
            if in_runtime {
                continue;
            }
        } else if line.starts_with('[') {
            in_runtime = false;
        }
        if !in_runtime {
            out.push_str(raw);
            out.push('\n');
        }
    }
    out
}

/// Strips any rogue `[runtime]` block from `base` and appends a clean ephemeral `[runtime]`
/// section containing resolved custom theme hex tokens and active plugin extension routes
/// (emitting empty strings when none are active), so sandboxed AppContainer Viewers receive
/// authoritative runtime state without needing read access to `%APPDATA%\QView\extensions`.
pub fn enrich_handover_text(base: &str, custom_theme_id: &str, ext_root: Option<&Path>) -> String {
    let cleaned = strip_runtime_section(base);
    let (theme_spec, routes) = match ext_root {
        Some(root) => (
            crate::extensions::active_custom_theme_spec(root, custom_theme_id),
            crate::extensions::active_plugin_routes(root),
        ),
        None => (None, Vec::new()),
    };
    let mut out = String::with_capacity(cleaned.len() + 256);
    out.push_str(&cleaned);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("\n[runtime]\n");
    out.push_str(&format!("theme_colors = \"{}\"\n", theme_spec.as_deref().unwrap_or("")));
    out.push_str(&format!("plugin_routes = \"{}\"\n", crate::extensions::encode_routes(&routes)));
    out
}

/// Authoritatively overwrites in-memory `runtime_theme_colors` and `runtime_plugin_routes`
/// directly from `ext_root`, ignoring any rogue `[runtime]` block in a user's `settings.toml`
/// (used by non-AppContainer standalone Viewers and Settings windows).
pub fn hydrate_runtime_extensions(settings: &mut Settings, ext_root: Option<&Path>) {
    match ext_root {
        Some(root) => {
            settings.ui.runtime_theme_colors = if settings.ui.custom_theme.is_empty() {
                None
            } else {
                crate::extensions::active_custom_theme_spec(root, &settings.ui.custom_theme)
            };
            settings.ui.runtime_plugin_routes = crate::extensions::active_plugin_routes(root);
        }
        None => {
            settings.ui.runtime_theme_colors = None;
            settings.ui.runtime_plugin_routes.clear();
        }
    }
}

/// Applies `settings`'s active built-in scheme/accent or custom theme colors to this thread's theme state.
pub fn apply_ui_theme(ui: &UiSettings) {
    crate::documents::theme::set_scheme(ui.scheme);
    crate::documents::theme::set_accent(ui.accent);
    if let Some(ref spec) = ui.runtime_theme_colors {
        if let Some(custom) = crate::extensions::CustomThemeColors::decode_handover(spec) {
            crate::documents::theme::set_custom_ui(Some(custom.to_ui_colors()));
            return;
        }
    }
    crate::documents::theme::set_custom_ui(None);
}

fn with_admin(mut loaded: Loaded, admin: Option<&str>) -> Loaded {
    if let Some(text) = admin {
        loaded.locked = merge_admin(&mut loaded.settings, &text);
        loaded.unknown_locks = admin_lock_names(text.strip_prefix('\u{feff}').unwrap_or(&text)).1;
    }
    loaded
}

/// `edits` without the ones for a key in `locked`: the administrator's values are never
/// written into the user's file.
pub fn unlocked(edits: Vec<Edit>, locked: &[(&str, &str)]) -> Vec<Edit> {
    edits.into_iter().filter(|e| !matches!(e, Edit::Set { section, key, .. } if locked.contains(&(*section, *key)))).collect()
}

/// What the administrator's file says, as the administrator's settings window shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminFile {
    /// qlite's defaults, with each value the file sets taken in.
    pub settings: Settings,
    /// The keys the file sets, in file order: every other key is each user's choice.
    pub set: Vec<(&'static str, &'static str)>,
    /// The sections `[admin] lock` names.
    pub locks: Vec<&'static str>,
}

impl AdminFile {
    /// Reads the administrator's file `text` (empty when there is none).
    pub fn read(text: &str) -> AdminFile {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut settings = Settings::default();
        let set = merge_keys(&mut settings, text);
        AdminFile { settings, set, locks: admin_locks(text) }
    }

    /// Whether the file sets `section.key`.
    pub fn sets(&self, section: &str, key: &str) -> bool {
        self.set.iter().any(|(s, k)| *s == section && *k == key)
    }

    /// The edits that turn the file `before` describes into this one: a value for each key
    /// this one sets that `before` didn't set or set differently, a removal for each key only
    /// `before` set, and `[admin] lock` when the locked sections differ. Nothing else in the
    /// file changes, so comments, keys qlite doesn't know and lines it couldn't read all stay.
    pub fn edits_from(&self, before: &AdminFile) -> Vec<Edit> {
        let mut out = Vec::new();
        for f in FIELDS {
            for key in f.keys.each() {
                let (was, now) = (before.sets(f.section, key), self.sets(f.section, key));
                let value = (f.write)(&self.settings, key);
                if now && (!was || (f.write)(&before.settings, key) != value) {
                    out.push(Edit::Set { section: f.section, key, value });
                } else if was && !now {
                    out.push(Edit::Remove { section: f.section, key });
                }
            }
        }
        let same = self.locks.len() == before.locks.len() && self.locks.iter().all(|l| before.locks.contains(l));
        if !same {
            if self.locks.is_empty() {
                out.push(Edit::Remove { section: "admin", key: "lock" });
            } else {
                // In the file's section order, so the line reads the same however it was ticked.
                let names: Vec<String> = lockable().into_iter().filter(|l| self.locks.contains(l)).map(quoted).collect();
                out.push(Edit::Set { section: "admin", key: "lock", value: format!("[{}]", names.join(", ")) });
            }
        }
        out
    }
}

/// What a new administrator's file starts as, before the first value goes in.
pub const ADMIN_FILE_HEADER: &str = "# qlite settings for every user of this computer, made by qlite's administrator window.\n\
# A key set here overrides each user's own value; a key left out stays each user's choice.\n\
# [admin] lock = [\"types\", ...] takes whole sections out of users' hands.\n";

/// The administrator's file's new text: `current` (None when there is no file yet, which
/// starts as [`ADMIN_FILE_HEADER`], never [`DEFAULT_FILE`], which would set every key for
/// everyone) with `edits` made.
pub fn admin_text(current: Option<&str>, edits: &[Edit]) -> String {
    let text = current.unwrap_or(ADMIN_FILE_HEADER);
    apply_edits(text.strip_prefix('\u{feff}').unwrap_or(text), edits)
}

/// Makes `edits` in the administrator's file at `path`, read fresh (see [`admin_text`]),
/// written as [`save_edits`] writes, in one step. For tests and tools: qlite's own
/// administrator window writes through handles it has checked (`win::admin_window`).
pub fn save_admin_edits(path: &Path, edits: &[Edit]) -> std::io::Result<()> {
    if edits.is_empty() {
        return Ok(());
    }
    let current = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    replace_file(path, &admin_text(current.as_deref(), edits))
}

/// One value to write into the settings file, as the file holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// Sets `section.key` to `value` (already in the file's form: strings quoted).
    Set { section: &'static str, key: &'static str, value: String },
    /// Takes `section.key` out of the file (only the administrator's file does this: a key it
    /// doesn't set is each user's choice again).
    Remove { section: &'static str, key: &'static str },
    /// Drops the Preview's remembered placement, so the next one opens beside Explorer.
    ForgetWindow,
}

/// What it takes to turn `before` into `after`: one [`Edit`] per value that differs, and
/// nothing for the rest. The settings window passes what it loaded and what its controls
/// show, so only what the user changed is written, and whatever the file has gained since
/// (a placement a Preview saved, a theme picked from the tray) stays.
pub fn edits(before: &Settings, after: &Settings) -> Vec<Edit> {
    let mut out = Vec::new();
    for f in FIELDS {
        for key in f.keys.each() {
            let now = (f.write)(after, key);
            if (f.write)(before, key) != now {
                out.push(Edit::Set { section: f.section, key, value: now });
            }
        }
    }
    if before.window != after.window {
        match after.window {
            Some(rect) => out.extend(window_edits(rect)),
            None => out.push(Edit::ForgetWindow),
        }
    }
    out
}

/// Returns all `[ui]` edits for `ui`, allowing the settings window to atomically persist an
/// entire UI draft with [`save_edits`].
pub fn ui_edits(ui: &UiSettings) -> Vec<Edit> {
    let clamped_width = ui.toc_width.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX);
    let custom_w = ui.custom_width.clamp(WIN_W_MIN, WIN_W_MAX);
    let custom_h = ui.custom_height.clamp(WIN_H_MIN, WIN_H_MAX);
    vec![
        Edit::Set { section: "ui", key: "scheme", value: quoted(ui.scheme.name()) },
        Edit::Set { section: "ui", key: "accent", value: quoted(ui.accent.name()) },
        Edit::Set { section: "ui", key: "toolbar_pos", value: quoted(ui.toolbar_pos.name()) },
        Edit::Set { section: "ui", key: "toc_side", value: quoted(ui.toc_side.name()) },
        Edit::Set { section: "ui", key: "settings_pos", value: quoted(ui.settings_pos.name()) },
        Edit::Set { section: "ui", key: "win_size", value: quoted(ui.win_size.name()) },
        Edit::Set { section: "ui", key: "custom_width", value: custom_w.to_string() },
        Edit::Set { section: "ui", key: "custom_height", value: custom_h.to_string() },
        Edit::Set { section: "ui", key: "remember_window_size", value: ui.remember_window_size.to_string() },
        Edit::Set { section: "ui", key: "show_labels", value: ui.show_labels.to_string() },
        Edit::Set { section: "ui", key: "img_auto_hide_bar", value: ui.img_auto_hide_bar.to_string() },
        Edit::Set { section: "ui", key: "toc_visible", value: ui.toc_visible.to_string() },
        Edit::Set { section: "ui", key: "toc_width", value: clamped_width.to_string() },
        Edit::Set { section: "ui", key: "md_filter_ai", value: ui.md_filter_ai.to_string() },
        Edit::Set { section: "ui", key: "docx_exact_mode", value: ui.docx_exact_mode.to_string() },
        Edit::Set { section: "ui", key: "media_space_pause", value: ui.media_space_pause.to_string() },
        Edit::Set { section: "ui", key: "custom_theme", value: quoted(&ui.custom_theme) },
        Edit::Set { section: "ui", key: "toolbar_outer", value: write_list(&ui.toolbar_outer) },
        Edit::Set { section: "ui", key: "toolbar_overflow", value: write_list(&ui.toolbar_overflow) },
    ]
}

fn window_edits(rect: WindowRect) -> Vec<Edit> {
    [("x", rect.x), ("y", rect.y), ("width", rect.width), ("height", rect.height)]
        .into_iter()
        .map(|(key, v)| Edit::Set { section: "window", key, value: v.to_string() })
        .collect()
}

/// `text` with `edits` made. Each value already in the file changes where it stands, keeping
/// its comment; a missing one goes under its section's header (a missing section is added at
/// the end). Every other line, comments included, is kept as the user wrote it.
pub fn apply_edits(text: &str, edits: &[Edit]) -> String {
    let mut sections: Vec<(&str, Vec<(&str, String)>)> = Vec::new();
    let mut forget = false;
    let mut removed: Vec<(&str, &str)> = Vec::new();
    for e in edits {
        match e {
            Edit::Set { section, key, value } => match sections.iter_mut().find(|(s, _)| s == section) {
                Some((_, values)) => values.push((key, value.clone())),
                None => sections.push((section, vec![(key, value.clone())])),
            },
            Edit::Remove { section, key } => removed.push((*section, *key)),
            Edit::ForgetWindow => forget = true,
        }
    }
    let mut out = text.to_string();
    if !removed.is_empty() {
        out = without_keys(&out, &removed);
    }
    for (section, values) in &sections {
        out = with_values(&out, section, values);
    }
    if forget {
        out = without_window(&out);
    }
    out
}

/// Makes `edits` in the settings file, read fresh (a missing file starts from
/// [`DEFAULT_FILE`]). No edits, no write. The new text replaces the file in one step, so a
/// reader never sees half of it. Two writers (the Helper and the settings window) must not
/// run this at the same moment; on Windows they take the session's settings lock around it.
pub fn save_edits(path: &Path, edits: &[Edit]) -> std::io::Result<()> {
    if edits.is_empty() {
        return Ok(());
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => DEFAULT_FILE.to_string(),
        Err(e) => return Err(e),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    replace_file(path, &apply_edits(text, edits))
}

/// The session-wide named mutex that the Helper and the settings window hold around
/// [`save_edits`].
pub const SETTINGS_LOCK: &str = "Local\\qlite-settings";

/// One thing qlite writes back to the settings file by itself (everything else is the
/// user's, through the settings window). Every one goes through [`save`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Where the live Preview was when it closed.
    Window(WindowRect),
    /// The Fill/Fit choice for a key from [`VIEWS`].
    View(&'static str, ViewMode),
    /// The theme picked from the tray menu.
    Theme(Choice),
    /// The volume last set on an audio or video Preview's slider (0 to [`MAX_VOLUME`]).
    Volume(u8),
    /// The outline/TOC sidebar width dragged by the user (`TOC_WIDTH_MIN..=TOC_WIDTH_MAX`).
    TocWidth(i32),
    /// Whether the outline/TOC sidebar is visible.
    TocVisible(bool),
    /// Color scheme toggled from the Viewer (`T` hotkey or topbar button); keeps `[view] theme` in sync.
    Scheme(ColorScheme),
}

impl Change {
    /// The edits that make this change.
    pub fn edits(&self) -> Vec<Edit> {
        match *self {
            Change::Window(rect) => window_edits(rect),
            Change::View(key, mode) => vec![Edit::Set { section: "view", key, value: quoted(mode.name()) }],
            Change::Theme(choice) => vec![Edit::Set { section: "view", key: "theme", value: quoted(choice.name()) }],
            Change::Volume(v) => vec![Edit::Set { section: "media", key: "volume", value: v.min(MAX_VOLUME).to_string() }],
            Change::TocWidth(w) => vec![Edit::Set {
                section: "ui",
                key: "toc_width",
                value: w.clamp(TOC_WIDTH_MIN, TOC_WIDTH_MAX).to_string(),
            }],
            Change::TocVisible(v) => vec![Edit::Set { section: "ui", key: "toc_visible", value: v.to_string() }],
            Change::Scheme(s) => {
                let theme_choice = if s.is_dark() { Choice::Dark } else { Choice::Light };
                vec![
                    Edit::Set { section: "ui", key: "scheme", value: quoted(s.name()) },
                    Edit::Set { section: "view", key: "theme", value: quoted(theme_choice.name()) },
                ]
            }
        }
    }

    /// `text` with this change made, every other line kept as the user wrote it.
    pub fn apply(&self, text: &str) -> String {
        apply_edits(text, &self.edits())
    }
}

/// Makes `change` in the settings file, keeping everything else in it (see [`save_edits`]).
pub fn save(path: &Path, change: &Change) -> std::io::Result<()> {
    save_edits(path, &change.edits())
}

/// Writes `text` to `settings.toml.new` beside `path` and renames it over `path`. If the
/// rename is refused (say an editor holds the file open without sharing delete), writes
/// `path` in place instead; the `.new` file stays and the next save overwrites it.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".new");
    let temp = PathBuf::from(temp);
    if std::fs::write(&temp, text).is_ok() && std::fs::rename(&temp, path).is_ok() {
        return Ok(());
    }
    std::fs::write(path, text)
}

/// `text` with its `[window]` placement replaced by `rect`. Every other line, comments
/// included, is kept as the user wrote it; a missing `[window]` section is added at the end.
pub fn with_window(text: &str, rect: WindowRect) -> String {
    Change::Window(rect).apply(text)
}

/// `text` with `[view]`'s `theme` set to `choice`, every other line kept as the user wrote it.
pub fn with_theme(text: &str, choice: Choice) -> String {
    Change::Theme(choice).apply(text)
}

/// `text` with `[view]`'s `key` set to `mode`, every other line kept as the user wrote it.
pub fn with_view(text: &str, key: &'static str, mode: ViewMode) -> String {
    Change::View(key, mode).apply(text)
}

/// `text` without the lines that set any of `keys` (each a `(section, key)`); every other
/// line, the sections' headers and comments included, stays as it was.
fn without_keys(text: &str, keys: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut current = String::new();
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if let Some(name) = header(line) {
            current = name.to_string();
        } else if let Some((k, _)) = line.split_once('=') {
            if keys.iter().any(|(s, key)| *s == current && *key == k.trim()) {
                continue;
            }
        }
        out.push_str(raw);
        out.push('\n');
    }
    out
}

/// `text` without the `[window]` placement values; the section and its comments stay.
fn without_window(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut current = String::new();
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if let Some(name) = header(line) {
            current = name.to_string();
        } else if current == "window" {
            let key = line.split_once('=').map(|(k, _)| k.trim());
            if matches!(key, Some("x" | "y" | "width" | "height")) {
                continue;
            }
        }
        out.push_str(raw);
        out.push('\n');
    }
    out
}

/// `text` with `section`'s `values` set. A value already in the section is changed where it
/// stands (keeping its trailing comment, dropping any repeat of it); the rest go after the
/// first `[section]` header and the comments directly under it, and a missing section is
/// added at the end. Every other line, comments included, is kept as the user wrote it.
fn with_values(text: &str, section: &str, values: &[(&str, String)]) -> String {
    let mut done = vec![false; values.len()];
    let mut out = String::with_capacity(text.len() + 64);
    let mut current = String::new();
    // Where the first `[section]` header's comments end, for values not already there.
    let mut insert_at = None;
    let mut in_header_comments = false;
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if let Some(name) = header(line) {
            current = name.to_string();
            out.push_str(raw);
            out.push('\n');
            in_header_comments = current == section && insert_at.is_none();
            if in_header_comments {
                insert_at = Some(out.len());
            }
            continue;
        }
        if in_header_comments && raw.trim_start().starts_with('#') {
            out.push_str(raw);
            out.push('\n');
            insert_at = Some(out.len());
            continue;
        }
        in_header_comments = false;
        let found = (current == section)
            .then(|| line.split_once('=').and_then(|(k, _)| values.iter().position(|(name, _)| *name == k.trim())))
            .flatten();
        match found {
            Some(i) if done[i] => continue, // a repeat: the first one now holds the value
            Some(i) => {
                done[i] = true;
                let comment = &raw[strip_comment(raw).len()..];
                let (k, v) = &values[i];
                let spacer = if comment.is_empty() { "" } else { "   " };
                out.push_str(&format!("{k} = {v}{spacer}{}\n", comment.trim_start()));
            }
            None => {
                out.push_str(raw);
                out.push('\n');
            }
        }
    }
    let mut rest = String::new();
    for (i, (k, v)) in values.iter().enumerate() {
        if !done[i] {
            rest.push_str(&format!("{k} = {v}\n"));
        }
    }
    match insert_at {
        Some(at) => out.insert_str(at, &rest),
        None if !rest.is_empty() => {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[{section}]\n"));
            out.push_str(&rest);
        }
        None => {}
    }
    out
}

/// The section name, if `line` (comment already stripped) is a `[section]` header.
fn header(line: &str) -> Option<&str> {
    line.strip_prefix('[')?.strip_suffix(']').map(str::trim)
}

/// The line without a trailing `# comment` (a `#` inside a quoted string is kept).
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// A positive whole number; TOML allows `_` between digits (`5_000`).
fn parse_count(v: &str) -> Option<usize> {
    v.replace('_', "").parse::<usize>().ok().filter(|&n| n > 0)
}

#[cfg(test)]
mod ui_tests {
    use super::*;

    #[test]
    fn ui_enums_round_trip_and_dimensions() {
        for p in ToolbarPos::ALL {
            assert_eq!(ToolbarPos::from_name(p.name()), Some(p));
            assert!(!p.label().is_empty());
        }
        for s in TocSide::ALL {
            assert_eq!(TocSide::from_name(s.name()), Some(s));
            assert!(!s.label().is_empty());
        }
        for p in SettingsPos::ALL {
            assert_eq!(SettingsPos::from_name(p.name()), Some(p));
            assert!(!p.label().is_empty());
        }
        for w in WinSize::ALL {
            assert_eq!(WinSize::from_name(w.name()), Some(w));
            assert!(!w.label().is_empty());
        }
        assert_eq!(WinSize::Compact.dimensions(), (740, 560));
        assert_eq!(WinSize::Standard.dimensions(), (980, 680));
        assert_eq!(WinSize::Wide.dimensions(), (1180, 740));
        assert_eq!(Settings::default().theme, Choice::Light);
    }

    #[test]
    fn ui_settings_parse_clamp_and_edits_round_trip() {
        let loaded = Settings::parse(DEFAULT_FILE);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert_eq!(loaded.settings, Settings::default());

        let draft = UiSettings {
            scheme: Scheme::DarkWarm,
            accent: Accent::Clay,
            toolbar_pos: ToolbarPos::LeftRail,
            toc_side: TocSide::Right,
            settings_pos: SettingsPos::BottomRight,
            win_size: WinSize::Custom,
            custom_width: 1120,
            custom_height: 760,
            remember_window_size: false,
            show_labels: true,
            img_auto_hide_bar: true,
            toc_visible: false,
            toc_width: 420,
            md_filter_ai: false,
            docx_exact_mode: false,
            media_space_pause: true,
            toolbar_outer: vec!["toc".into(), "open".into()],
            toolbar_overflow: vec!["pin".into(), "theme".into()],
            ..UiSettings::default()
        };
        let out = apply_edits(DEFAULT_FILE, &ui_edits(&draft));
        let back = Settings::parse(&out);
        assert!(back.problems.is_empty(), "{:?}", back.problems);
        assert_eq!(back.settings.ui.toc_width, TOC_WIDTH_MAX);
        assert_eq!(back.settings.ui.scheme, Scheme::DarkWarm);
        assert_eq!(back.settings.ui.accent, Accent::Clay);
        assert_eq!(back.settings.ui.toolbar_pos, ToolbarPos::LeftRail);
        assert_eq!(back.settings.ui.toc_side, TocSide::Right);
        assert_eq!(back.settings.ui.settings_pos, SettingsPos::BottomRight);
        assert_eq!(back.settings.ui.win_size, WinSize::Custom);
        assert_eq!(back.settings.ui.custom_width, 1120);
        assert_eq!(back.settings.ui.custom_height, 760);
        assert_eq!(back.settings.ui.effective_dimensions(), (1120, 760));
        assert!(!back.settings.ui.remember_window_size);
        assert!(back.settings.ui.show_labels);
        assert!(back.settings.ui.img_auto_hide_bar);
        assert!(!back.settings.ui.toc_visible);
        assert!(!back.settings.ui.md_filter_ai);
        assert!(!back.settings.ui.docx_exact_mode);
        assert_eq!(back.settings.ui.toolbar_outer, vec!["toc", "open"]);
        assert_eq!(back.settings.ui.toolbar_overflow, vec!["pin", "theme"]);

        let ctx = back.settings.open_context(None);
        assert!(!ctx.md_filter_ai);
        assert!(!ctx.docx_exact_mode);

        // Clamping & bad values
        let clamped = Settings::parse("[ui]\ntoc_width = 80\n");
        assert!(clamped.problems.is_empty());
        assert_eq!(clamped.settings.ui.toc_width, TOC_WIDTH_MIN);
        let bad = Settings::parse("[ui]\ntoc_width = 0\ntoolbar_outer = [\"toc\", \"bogus\"]\n");
        assert_eq!(bad.problems.len(), 2, "{:?}", bad.problems);
        assert_eq!(bad.settings.ui.toc_width, TOC_WIDTH_DEFAULT);
        assert_eq!(bad.settings.ui.toolbar_outer, UiSettings::default().toolbar_outer);
    }

    #[test]
    fn toc_changes_apply_in_place() {
        let out = Change::TocWidth(260).apply(&Change::TocVisible(false).apply(DEFAULT_FILE));
        let loaded = Settings::parse(&out);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert_eq!(loaded.settings.ui.toc_width, 260);
        assert!(!loaded.settings.ui.toc_visible);
        assert_eq!(out.lines().count(), DEFAULT_FILE.lines().count());
    }

    #[test]
    fn qview_config_path_migrates_legacy_without_deleting() {
        let uniq = format!(
            "qview_migrate_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let exe_dir = root.join("bin");
        let appdata = root.join("appdata");
        let legacy_dir = appdata.join("qlite");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_file = legacy_dir.join("settings.toml");
        let legacy_body = "[ui]\nscheme = \"dark-warm\"\ndocx_exact_mode = false\n";
        std::fs::write(&legacy_file, legacy_body).unwrap();

        let chosen = choose_qview_path(Some(&exe_dir), Some(&appdata)).unwrap();
        assert_eq!(chosen, appdata.join("QView").join("settings.toml"));
        assert!(chosen.is_file());
        assert!(legacy_file.is_file(), "legacy file must never be deleted");
        assert_eq!(std::fs::read_to_string(&chosen).unwrap(), legacy_body);

        // Subsequent edits to QView config are never overwritten by legacy.
        let updated = "[ui]\nscheme = \"light-paper\"\n";
        std::fs::write(&chosen, updated).unwrap();
        let chosen_again = choose_qview_path(Some(&exe_dir), Some(&appdata)).unwrap();
        assert_eq!(std::fs::read_to_string(&chosen_again).unwrap(), updated);

        // Portable settings.toml beside exe takes precedence over roaming QView.
        let portable = exe_dir.join("settings.toml");
        std::fs::write(&portable, "").unwrap();
        assert_eq!(choose_qview_path(Some(&exe_dir), Some(&appdata)), Some(portable));

        let _ = std::fs::remove_dir_all(&root);
    }
}
