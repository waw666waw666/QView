//! QView Zero-Scroll Visual Layout Customizer (`--settings`) and Administrator Settings
//! (`--admin-settings`).
//!
//! The user settings window is a custom-drawn, zero-scrollbar Win32 window rendered via
//! `qlite::documents::{Frame, ui_icons, theme}` and `super::paint::{Canvas, Gdi, paint_on_canvas}`.
//! It runs in a short-lived child process so the resident Helper stays ultra-low-RAM, edits
//! a live preview draft, and persists atomically on Save before signalling `RELOAD_SETTINGS`.

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use qlite::{
    documents::{
        theme::{Accent, Choice, Scheme, UiColors},
        ui_icons::{self, rounded_box, UiIcon},
        Align, Bitmap, Brush, Color, Dash, Family, Frame, Item, Measure, Pen, Rect, Seg, Size, Steps, TextStyle,
        Vector,
    },
    extensions::{self, CustomThemeColors, ExtKind, InstalledExt, PackageInspection, StoreItem},
    file_managers::FileManager,
    handover::{RELOAD_SETTINGS, SWITCH_SETTINGS_TAB},
    helper::Modifiers,
    host_frame::mix,
    hotkey::{self, Hotkey},
    settings::{
        self, AdminFile, Edit, Settings, SettingsPos, TocSide, ToolbarPos, TypeSet, UiSettings, WinSize, SWITCHES,
        TOOLBAR_IDS, WIN_H_MAX, WIN_H_MIN, WIN_W_MAX, WIN_W_MIN,
    },
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{BOOL, COLORREF, ERROR_SUCCESS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE},
            Gdi::{
                BeginPaint, CreateFontIndirectW, DeleteObject, EndPaint, GetMonitorInfoW, GetSysColorBrush,
                InvalidateRect, MonitorFromPoint, MonitorFromRect, MonitorFromWindow, ScreenToClient, SetBkMode,
                SetTextColor, COLOR_WINDOW, HDC, HFONT, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
                TRANSPARENT,
            },
        },
        System::{
            ApplicationInstallationAndServicing::{ActivateActCtx, CreateActCtxW, ACTCTXW},
            LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
            Registry::{RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ},
        },
        UI::{
            Controls::{INITCOMMONCONTROLSEX, ICC_STANDARD_CLASSES, ICC_TAB_CLASSES},
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow, SystemParametersInfoForDpi},
            Input::KeyboardAndMouse::{
                GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VIRTUAL_KEY,
                VK_BACK, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL,
                VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_TAB,
            },
            Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP},
            WindowsAndMessaging::*,
        },
    },
};

use super::{
    cursor, ext_store, instance,
    paint::{paint_composite, paint_on_canvas, Canvas, Gdi},
    theme, tray,
};

/// `ACTCTX_FLAG_RESOURCE_NAME_VALID | ACTCTX_FLAG_HMODULE_VALID` (winbase.h).
const ACTCTX_FROM_RESOURCE: u32 = 0x008 | 0x080;

const CLASS: PCWSTR = w!("qlite_settings");
const ADMIN_CLASS: PCWSTR = w!("qlite_admin_settings");

const LOGICAL_W: f32 = 980.0;
const LOGICAL_H: f32 = 680.0;
const TOPBAR_H: f32 = 44.0;
const FOOTER_H: f32 = 48.0;
const NAV_W: f32 = 168.0;

const MAX_OUTER_BUTTONS: usize = 6;
const WIN_SIZE_STEP: i32 = 20;
const ANIM_TIMER: usize = 1;
const ANIM_TICK_MS: u32 = 16;
const CARET_TIMER: usize = 2;
const CARET_BLINK_MS: u32 = 530;
const FLIP_DURATION: Duration = Duration::from_millis(190);
const TOAST_DURATION: Duration = Duration::from_millis(2200);
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_EXT_CATALOG_READY: u32 = WM_APP + 21;
const WM_EXT_INSTALL_DONE: u32 = WM_APP + 22;

const EXT_CAP_H: f32 = 10.0;
const EXT_CARD_W: f32 = 362.0;
const EXT_CARD_H: f32 = 104.0;
const EXT_COL_GAP: f32 = 12.0;
const EXT_ROW_GAP: f32 = 10.0;
const EXT_PAD_X: f32 = 14.0;
const EXT_PAD_Y: f32 = 2.0;

/// Turns on Common Controls 6 for this process (shared with `admin_window`).
pub(super) unsafe fn common_controls(hinst: HINSTANCE) {
    let ctx = ACTCTXW {
        cbSize: std::mem::size_of::<ACTCTXW>() as u32,
        dwFlags: ACTCTX_FROM_RESOURCE,
        lpResourceName: PCWSTR(2 as *const u16),
        hModule: hinst.into(),
        ..Default::default()
    };
    if let Ok(handle) = CreateActCtxW(&ctx) {
        let mut cookie = 0usize;
        let _ = ActivateActCtx(handle, &mut cookie);
    }
    let Ok(comctl) = LoadLibraryW(w!("comctl32.dll")) else { return };
    let Some(init) = GetProcAddress(comctl, windows::core::s!("InitCommonControlsEx")) else { return };
    let init: unsafe extern "system" fn(*const INITCOMMONCONTROLSEX) -> BOOL = std::mem::transmute(init);
    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_TAB_CLASSES | ICC_STANDARD_CLASSES,
    };
    let _ = init(&icc);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

// ---------------------------------------------------------------------------------------------
// Geometry & Animation Helpers

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectF {
    const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        RectF { x, y, w, h }
    }
    fn right(self) -> f32 {
        self.x + self.w
    }
    fn bottom(self) -> f32 {
        self.y + self.h
    }
    fn cx(self) -> f32 {
        self.x + self.w * 0.5
    }
    fn cy(self) -> f32 {
        self.y + self.h * 0.5
    }
    fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.right() && y >= self.y && y <= self.bottom()
    }
    fn inflate(self, pad: f32) -> Self {
        RectF::new(self.x - pad, self.y - pad, self.w + pad * 2.0, self.h + pad * 2.0)
    }
    fn lerp(self, to: Self, t: f32) -> Self {
        RectF {
            x: self.x + (to.x - self.x) * t,
            y: self.y + (to.y - self.y) * t,
            w: self.w + (to.w - self.w) * t,
            h: self.h + (to.h - self.h) * t,
        }
    }
    fn close_to(self, other: Self) -> bool {
        (self.x - other.x).abs() < 0.5
            && (self.y - other.y).abs() < 0.5
            && (self.w - other.w).abs() < 0.5
            && (self.h - other.h).abs() < 0.5
    }
    fn to_px(self, scale: f32) -> Rect {
        let x0 = (self.x * scale).round() as i32;
        let y0 = (self.y * scale).round() as i32;
        let x1 = (self.right() * scale).round() as i32;
        let y1 = (self.bottom() * scale).round() as i32;
        Rect::new(x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
    }
}

#[derive(Clone, Copy, Debug)]
struct FlipAnim {
    from: RectF,
    to: RectF,
    start: Instant,
    active: bool,
}

impl FlipAnim {
    fn settled(r: RectF, now: Instant) -> Self {
        FlipAnim { from: r, to: r, start: now, active: false }
    }

    fn current(&self, now: Instant) -> RectF {
        if !self.active {
            return self.to;
        }
        let elapsed = now.saturating_duration_since(self.start).as_secs_f32();
        let dur = FLIP_DURATION.as_secs_f32();
        let raw = (elapsed / dur).clamp(0.0, 1.0);
        // Smooth cubic-out easing.
        let eased = 1.0 - (1.0 - raw).powi(3);
        self.from.lerp(self.to, eased)
    }

    fn tick(&mut self, now: Instant) -> bool {
        if !self.active {
            return false;
        }
        if now.saturating_duration_since(self.start) >= FLIP_DURATION {
            self.from = self.to;
            self.active = false;
            return false;
        }
        true
    }
}

// ---------------------------------------------------------------------------------------------
// Button Definitions & UI State

fn button_meta(id: &str) -> (&'static str, &'static str, UiIcon) {
    match id {
        "toc" => ("大纲", "大纲 · 展开或收起文档目录", UiIcon::Toc),
        "pin" => ("置顶", "置顶 · 独立窗口保持前置", UiIcon::Pin),
        "open" => ("打开", "打开 · 使用系统默认应用打开", UiIcon::OpenDoc),
        "context" => ("打印页", "打印页 · 切换打印页与适应视图", UiIcon::DocMode),
        "docx_mode" => ("打印页", "打印页 · 切换 Word 精确打印页", UiIcon::DocMode),
        "clean" => ("AI 净化", "AI 净化 · 自动折叠思考块", UiIcon::Clean),
        "folder" => ("定位", "定位 · 在资源管理器中选中文件", UiIcon::Folder),
        "copy" => ("复制", "复制 · 复制选中内容或路径", UiIcon::Copy),
        "reload" => ("刷新", "刷新 · 重新加载当前文件", UiIcon::Reload),
        "theme" => ("主题", "主题 · 切换浅色/深色配色", UiIcon::Theme),
        "rotate" | "img_rotate" => ("旋转", "旋转 · 顺时针旋转图片 90°", UiIcon::Rotate),
        "checker" | "img_checker" => ("棋盘格", "棋盘格 · 切换透明背景棋盘格", UiIcon::Fit),
        _ => ("更多", "更多操作", UiIcon::More),
    }
}

fn canonical_id(id: &str) -> Option<&'static str> {
    TOOLBAR_IDS.iter().copied().find(|&known| known == id)
}

/// Ensures all 9 valid button IDs appear exactly once across `(toolbar_outer, toolbar_overflow)`
/// and `toolbar_outer.len() <= MAX_OUTER_BUTTONS`.
fn normalize_toolbar(ui: &mut UiSettings) {
    let mut seen: Vec<&'static str> = Vec::with_capacity(TOOLBAR_IDS.len());
    let mut outer: Vec<String> = Vec::new();
    let mut overflow: Vec<String> = Vec::new();

    for raw in &ui.toolbar_outer {
        if let Some(id) = canonical_id(raw) {
            if !seen.contains(&id) {
                seen.push(id);
                if outer.len() < MAX_OUTER_BUTTONS {
                    outer.push(id.to_string());
                } else {
                    overflow.push(id.to_string());
                }
            }
        }
    }
    for raw in &ui.toolbar_overflow {
        if let Some(id) = canonical_id(raw) {
            if !seen.contains(&id) {
                seen.push(id);
                overflow.push(id.to_string());
            }
        }
    }
    for &id in TOOLBAR_IDS {
        if !seen.contains(&id) {
            overflow.push(id.to_string());
        }
    }
    ui.toolbar_outer = outer;
    ui.toolbar_overflow = overflow;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Layout,
    Appearance,
    Preview,
    HotkeysAndFormats,
    Extensions,
}

impl Tab {
    fn from_arg(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "layout" => Some(Tab::Layout),
            "appearance" => Some(Tab::Appearance),
            "preview" => Some(Tab::Preview),
            "hotkeys" | "formats" | "hotkeys_and_formats" | "hotkeys-and-formats" => {
                Some(Tab::HotkeysAndFormats)
            }
            "extensions" | "ext" | "store" => Some(Tab::Extensions),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtSubTab {
    Installed,
    Discover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtFilter {
    All,
    Theme,
    Plugin,
}

impl ExtFilter {
    fn matches(self, kind: ExtKind) -> bool {
        match self {
            ExtFilter::All => true,
            ExtFilter::Theme => kind.has_theme(),
            ExtFilter::Plugin => kind.has_plugin(),
        }
    }
}

#[derive(Clone, Debug)]
enum StoreState {
    Idle,
    Loading,
    Loaded(Vec<StoreItem>),
    Error(String),
}

#[derive(Clone, Debug)]
enum TrustSource {
    Local(PathBuf),
    Store(StoreItem),
}

#[derive(Clone, Debug)]
struct PendingTrust {
    name: String,
    version: String,
    extensions: Vec<String>,
    entry: String,
    sha256: String,
    source: TrustSource,
}

impl PendingTrust {
    fn from_local(path: PathBuf, info: PackageInspection) -> Self {
        let (extensions, entry) = match info.manifest.plugin {
            Some(ref p) => (p.extensions.clone(), p.entry.clone()),
            None => (Vec::new(), "manifest.toml".to_string()),
        };
        PendingTrust {
            name: info.manifest.name,
            version: info.manifest.version,
            extensions,
            entry,
            sha256: info.sha256_hex,
            source: TrustSource::Local(path),
        }
    }

    fn from_store(item: StoreItem) -> Self {
        PendingTrust {
            name: item.name.clone(),
            version: item.version.clone(),
            extensions: item.extensions.clone(),
            entry: "压缩包内 manifest.toml 声明入口（安装时强制校验 SHA-256）".to_string(),
            sha256: item.sha256.clone(),
            source: TrustSource::Store(item),
        }
    }
}

const MOD_NONE: Modifiers = Modifiers {
    ctrl: false,
    shift: false,
    alt: false,
    win: false,
};

const HOTKEY_PRESETS: [(&str, Hotkey); 5] = [
    ("空格 Space", Hotkey { vk: hotkey::vk::SPACE, mods: MOD_NONE }),
    ("Shift+Space", Hotkey { vk: hotkey::vk::SPACE, mods: Modifiers { shift: true, ..MOD_NONE } }),
    ("Ctrl+Space", Hotkey { vk: hotkey::vk::SPACE, mods: Modifiers { ctrl: true, ..MOD_NONE } }),
    ("Alt+Space", Hotkey { vk: hotkey::vk::SPACE, mods: Modifiers { alt: true, ..MOD_NONE } }),
    ("F3", Hotkey { vk: hotkey::vk::F1 + 2, mods: MOD_NONE }),
];

struct TypeGroup {
    title: &'static str,
    hint: &'static str,
    keys: &'static [&'static str],
}

const TYPE_GROUPS: &[TypeGroup] = &[
    TypeGroup { title: "PDF 文档", hint: ".pdf", keys: &["pdf"] },
    TypeGroup { title: "Word 文档", hint: ".docx .doc .rtf", keys: &["docx", "doc", "rtf", "odt"] },
    TypeGroup { title: "表格与 CSV", hint: ".xlsx .xls .csv", keys: &["sheet", "csv"] },
    TypeGroup { title: "PPT 演示文稿", hint: ".pptx .odp", keys: &["pptx", "odp", "ppt"] },
    TypeGroup { title: "Markdown 笔记", hint: ".md（关闭看源码）", keys: &["markdown"] },
    TypeGroup { title: "纯文本 / 代码 / HTML", hint: ".txt .json .html .rs", keys: &["text"] },
    TypeGroup { title: "图片与设计稿", hint: ".png .gif .svg .psd", keys: &["image", "svg", "eps", "raw", "psd"] },
    TypeGroup { title: "压缩包与镜像", hint: ".zip .7z .rar .iso", keys: &["zip"] },
    TypeGroup { title: "文件夹列表", hint: "目录树与钻入浏览", keys: &["folder"] },
    TypeGroup { title: "音频与视频", hint: ".mp4 .mp3 .mkv", keys: &["audio", "video"] },
    TypeGroup { title: "电子书与笔记", hint: ".epub .ipynb", keys: &["epub", "ipynb"] },
    TypeGroup {
        title: "开发与系统卡片",
        hint: ".db .eml .exe .其他",
        keys: &["sqlite", "mail", "font", "program", "certificate", "ics", "vcf", "torrent", "other"],
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupState {
    AllOn,
    Partial,
    AllOff,
}

fn type_group_state(types: TypeSet, idx: usize) -> GroupState {
    let Some(g) = TYPE_GROUPS.get(idx) else {
        return GroupState::AllOff;
    };
    let on_count = g.keys.iter().filter(|&&k| types.is_on(k)).count();
    if on_count == g.keys.len() {
        GroupState::AllOn
    } else if on_count == 0 {
        GroupState::AllOff
    } else {
        GroupState::Partial
    }
}

const THIRD_PARTY_MANAGERS: [(FileManager, &str, &str); 4] = [
    (FileManager::Everything, "everything", "Everything"),
    (FileManager::QuickLookApps, "quicklook_apps", "Files / DOpus / TC (QuickLook 管道)"),
    (FileManager::FilePilot, "filepilot", "File Pilot"),
    (FileManager::OneCommander, "onecommander", "One Commander"),
];

const THIRD_PARTY_CHIP_WIDTHS: [f32; 4] = [132.0, 282.0, 128.0, 160.0];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct OfficeAvailability {
    word: bool,
    powerpoint: bool,
}

impl OfficeAvailability {
    fn badge(self) -> (&'static str, bool) {
        match (self.word, self.powerpoint) {
            (true, true) => ("Word + PPT 已就绪", true),
            (true, false) => ("Word 已就绪", true),
            (false, true) => ("PowerPoint 已就绪", true),
            (false, false) => ("未检测到 Office（仅用原生极速渲染）", false),
        }
    }
}

fn hkcr_key_exists(subkey: PCWSTR) -> bool {
    let mut hkey = HKEY::default();
    let ok = unsafe { RegOpenKeyExW(HKEY_CLASSES_ROOT, subkey, 0, KEY_READ, &mut hkey) == ERROR_SUCCESS };
    if ok {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
    }
    ok
}

fn detect_office_availability() -> OfficeAvailability {
    OfficeAvailability {
        word: hkcr_key_exists(w!("Word.Application\\CLSID")),
        powerpoint: hkcr_key_exists(w!("PowerPoint.Application\\CLSID")),
    }
}

fn key_locked(locked: &[(&str, &str)], section: &str, key: &str) -> bool {
    locked.iter().any(|&(s, k)| s == section && k == key)
}

fn ui_is_dirty(draft: &UiSettings, committed: &UiSettings, locked: &[(&str, &str)]) -> bool {
    (!key_locked(locked, "ui", "scheme") && draft.scheme != committed.scheme)
        || (!key_locked(locked, "ui", "accent") && draft.accent != committed.accent)
        || (!key_locked(locked, "ui", "toolbar_pos") && draft.toolbar_pos != committed.toolbar_pos)
        || (!key_locked(locked, "ui", "toc_side") && draft.toc_side != committed.toc_side)
        || (!key_locked(locked, "ui", "settings_pos") && draft.settings_pos != committed.settings_pos)
        || (!key_locked(locked, "ui", "win_size") && draft.win_size != committed.win_size)
        || (!key_locked(locked, "ui", "custom_width") && draft.custom_width != committed.custom_width)
        || (!key_locked(locked, "ui", "custom_height") && draft.custom_height != committed.custom_height)
        || (!key_locked(locked, "ui", "remember_window_size")
            && draft.remember_window_size != committed.remember_window_size)
        || (!key_locked(locked, "ui", "show_labels") && draft.show_labels != committed.show_labels)
        || (!key_locked(locked, "ui", "img_auto_hide_bar")
            && draft.img_auto_hide_bar != committed.img_auto_hide_bar)
        || (!key_locked(locked, "ui", "toc_visible") && draft.toc_visible != committed.toc_visible)
        || (!key_locked(locked, "ui", "toc_width") && draft.toc_width != committed.toc_width)
        || (!key_locked(locked, "ui", "md_filter_ai") && draft.md_filter_ai != committed.md_filter_ai)
        || (!key_locked(locked, "ui", "docx_exact_mode") && draft.docx_exact_mode != committed.docx_exact_mode)
        || (!key_locked(locked, "ui", "media_space_pause")
            && draft.media_space_pause != committed.media_space_pause)
        || (!key_locked(locked, "ui", "custom_theme") && draft.custom_theme != committed.custom_theme)
        || (!key_locked(locked, "ui", "toolbar_outer") && draft.toolbar_outer != committed.toolbar_outer)
        || (!key_locked(locked, "ui", "toolbar_overflow")
            && draft.toolbar_overflow != committed.toolbar_overflow)
}

fn settings_is_dirty(draft: &Settings, committed: &Settings, locked: &[(&str, &str)]) -> bool {
    let types_dirty = SWITCHES.iter().any(|sw| {
        !key_locked(locked, "types", sw.name) && draft.types.is_on(sw.name) != committed.types.is_on(sw.name)
    });
    let apps_dirty = THIRD_PARTY_MANAGERS.iter().any(|&(fm, key, _)| {
        !key_locked(locked, "apps", key) && draft.apps.on(fm) != committed.apps.on(fm)
    });
    ui_is_dirty(&draft.ui, &committed.ui, locked)
        || (!key_locked(locked, "view", "theme") && draft.theme != committed.theme)
        || (!key_locked(locked, "media", "autoplay") && draft.autoplay != committed.autoplay)
        || (!key_locked(locked, "keys", "preview") && draft.preview_key != committed.preview_key)
        || types_dirty
        || apps_dirty
}

fn compact_hotkey_label(hk: Hotkey) -> String {
    hk.name()
        .split('+')
        .map(|p| match p {
            "ctrl" => "Ctrl".to_string(),
            "shift" => "Shift".to_string(),
            "alt" => "Alt".to_string(),
            "win" => "Win".to_string(),
            "space" => "Space".to_string(),
            other => {
                let mut c = other.chars();
                c.next()
                    .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                    .unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn format_hotkey_error(err: &str) -> String {
    if err.contains("can't use that key") {
        "不支持该按键，请使用空格、字母、数字或 F1–F24".to_string()
    } else if err.contains("already") {
        "该按键已被预览窗占用，请换一个组合键".to_string()
    } else {
        format!("无法使用该热键：{err}")
    }
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(
        VIRTUAL_KEY(vk),
        VK_CONTROL
            | VK_SHIFT
            | VK_MENU
            | VK_LWIN
            | VK_RWIN
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LMENU
            | VK_RMENU
    )
}

unsafe fn current_modifiers(sys_alt: bool) -> Modifiers {
    let down = |k: VIRTUAL_KEY| (GetKeyState(k.0 as i32) as u16 & 0x8000) != 0;
    Modifiers {
        ctrl: down(VK_CONTROL),
        shift: down(VK_SHIFT),
        alt: sys_alt || down(VK_MENU),
        win: down(VK_LWIN) || down(VK_RWIN),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Zone {
    Outer,
    Overflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditingField {
    Width,
    Height,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverTarget {
    Minimize,
    Close,
    NavTab(Tab),
    ResetDefaults,
    NavAbout,
    Discard,
    Save,
    ToggleLabels,
    DockPreset(ToolbarPos),
    ToolbarGrip,
    TocGrip,
    SettingsGear,
    Button(Zone, &'static str),
    SchemeCard(Scheme),
    AccentChip(Accent),
    ExportTheme,
    WinSizeSeg(WinSize),
    WidthSlider,
    WidthDec,
    WidthPill,
    WidthInc,
    HeightSlider,
    HeightDec,
    HeightPill,
    HeightInc,
    RememberWinSize,
    PreviewRow(usize),
    FileManagerChip(usize),
    OpenConfigFile,
    ClearWordCache,
    HotkeyPreset(usize),
    HotkeyCapture,
    MediaSpacePause,
    EnableAllTypes,
    TypeGroup(usize),
    ExtSubTab(ExtSubTab),
    ExtFilter(ExtFilter),
    ExtImportLocal,
    ExtOpenFolder,
    ExtRefreshStore,
    ExtTrustApprove,
    ExtTrustCancel,
    ExtEmptyDiscover,
    ExtEmptyImport,
    ExtFilterShowAll,
    ExtStoreRetry,
    ExtScrollbar,
    ExtCardPrimary(usize),
    ExtCardToggle(usize),
    ExtCardUninstall(usize),
    ModalCancel,
    ModalDiscard,
    ModalSaveClose,
    AboutLicense,
    AboutNotices,
    AboutClose,
}

/// Deferred disk write + IPC payload extracted while `APP` is borrowed, then executed strictly
/// AFTER `APP.borrow_mut()` is released so synchronous Win32 IPC never triggers RefCell reentrancy.
struct PendingSave {
    path: Option<PathBuf>,
    edits: Vec<Edit>,
    autostart_change: Option<bool>,
    close_after: bool,
}

enum WinAction {
    None,
    Close,
    Minimize,
    Capture,
    Save(PendingSave),
    OpenConfig(PathBuf),
    OpenBundledDoc {
        candidates: &'static [&'static str],
        label: &'static str,
    },
    OpenStartupSettings,
    ExportTheme {
        default_name: String,
        id: String,
        name: String,
        ui: UiColors,
    },
    PickLocalExtension,
    OpenExtensionsDir(PathBuf),
    FetchStoreCatalog,
    StartStoreInstall(StoreItem),
    PersistExtensionChange {
        path: Option<PathBuf>,
        edits: Vec<Edit>,
        committed_custom_theme: Option<String>,
        reload_helper: bool,
    },
}

#[derive(Clone, Debug)]
enum DragState {
    Button {
        id: &'static str,
        start_pt: (f32, f32),
        current_pt: (f32, f32),
        grab_offset: (f32, f32),
        ghost_size: (f32, f32),
        dragging: bool,
    },
    ToolbarRegion {
        current_pt: (f32, f32),
        hovered: Option<ToolbarPos>,
    },
    TocRegion {
        current_pt: (f32, f32),
        hovered: Option<TocSide>,
    },
    SettingsRegion {
        current_pt: (f32, f32),
        hovered: Option<SettingsPos>,
    },
    WidthSlider,
    HeightSlider,
    ExtScrollbar {
        grab_offset_y: f32,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct WordCacheStats {
    count: usize,
    bytes: u64,
}

fn scan_word_cache() -> WordCacheStats {
    let Some(dir) = super::word_worker::cache_dir() else {
        return WordCacheStats::default();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return WordCacheStats::default();
    };
    let mut stats = WordCacheStats::default();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_pdf = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        if !is_pdf {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                stats.count += 1;
                stats.bytes = stats.bytes.saturating_add(meta.len());
            }
        }
    }
    stats
}

fn clear_word_cache() -> (usize, usize) {
    let Some(dir) = super::word_worker::cache_dir() else {
        return (0, 0);
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (0, 0);
    };
    let mut removed = 0usize;
    let mut failed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_pdf = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        if !is_pdf {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(_) => failed += 1,
        }
    }
    (removed, failed)
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / GB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

struct Toast {
    text: String,
    until: Instant,
}

/// Precomputed layout rectangles for Tab 1's wireframe so paint & hit-testing agree 100%.
#[derive(Clone, Default)]
struct LayoutGeom {
    wireframe: RectF,
    wf_topbar: RectF,
    wf_body: RectF,
    toc_rect: RectF,
    toc_grip: RectF,
    stage: RectF,
    paper: RectF,
    toolbar_box: RectF,
    toolbar_grip: RectF,
    more_btn: RectF,
    overflow_box: RectF,
    settings_btn: RectF,
    outer_slots: Vec<(&'static str, RectF)>,
    overflow_slots: Vec<(&'static str, RectF)>,
}

struct Customizer {
    hwnd: HWND,
    gdi: Gdi,
    canvas: Canvas,
    dpi: u32,
    scale: f32,
    monitor_res: (i32, i32),
    path: Option<PathBuf>,
    locked: Vec<(&'static str, &'static str)>,
    committed: Settings,
    draft: Settings,
    autostart_committed: bool,
    autostart_draft: bool,
    tab: Tab,
    hover: Option<HoverTarget>,
    drag: Option<DragState>,
    flips: HashMap<&'static str, FlipAnim>,
    geom: LayoutGeom,
    toast: Option<Toast>,
    word_cache: WordCacheStats,
    office: OfficeAvailability,
    ext_root: Option<PathBuf>,
    installed_exts: Vec<InstalledExt>,
    ext_subtab: ExtSubTab,
    ext_filter: ExtFilter,
    ext_scroll_y: f32,
    store_state: StoreState,
    installing_ids: Vec<String>,
    pending_trust: Option<PendingTrust>,
    drag_hover: bool,
    confirm_close: bool,
    show_about: bool,
    editing: Option<(EditingField, String)>,
    editing_select_all: bool,
    caret_visible: bool,
    caret_timer_on: bool,
    capturing_hotkey: bool,
    hotkey_error: Option<String>,
    suppress_next_syschar: bool,
    suppress_next_syskeyup: bool,
    timer_on: bool,
    tracking_mouse: bool,
}

thread_local! {
    static APP: RefCell<Option<Customizer>> = const { RefCell::new(None) };
}

impl Customizer {
    fn active_custom_theme_ext(&self) -> Option<&InstalledExt> {
        let id = self.draft.ui.custom_theme.trim();
        if id.is_empty() {
            return None;
        }
        self.installed_exts
            .iter()
            .find(|e| e.manifest.id == id && e.manifest.theme.is_some())
    }

    fn ui_colors(&self) -> UiColors {
        if let Some(ext) = self.active_custom_theme_ext() {
            if let Some(colors) = ext.manifest.theme {
                return colors.to_ui_colors();
            }
        }
        UiColors::for_scheme(self.draft.ui.scheme, self.draft.ui.accent)
    }

    fn is_locked(&self, section: &str, key: &str) -> bool {
        key_locked(&self.locked, section, key)
    }

    fn type_group_all_locked(&self, idx: usize) -> bool {
        TYPE_GROUPS
            .get(idx)
            .is_some_and(|g| g.keys.iter().all(|&k| self.is_locked("types", k)))
    }

    fn type_group_any_locked(&self, idx: usize) -> bool {
        TYPE_GROUPS
            .get(idx)
            .is_some_and(|g| g.keys.iter().any(|&k| self.is_locked("types", k)))
    }

    fn has_any_unlocked_off_type(&self) -> bool {
        TYPE_GROUPS.iter().any(|g| {
            g.keys
                .iter()
                .any(|&k| !self.is_locked("types", k) && !self.draft.types.is_on(k))
        })
    }

    fn all_type_groups_on(&self) -> bool {
        (0..TYPE_GROUPS.len()).all(|i| type_group_state(self.draft.types, i) == GroupState::AllOn)
    }

    fn can_enable_all_types(&self) -> bool {
        !self.all_type_groups_on() && self.has_any_unlocked_off_type()
    }

    fn preview_row_locked(&self, idx: usize) -> bool {
        match idx {
            0 => self.is_locked("ui", "docx_exact_mode"),
            1 => self.is_locked("ui", "toc_visible"),
            2 => self.is_locked("ui", "md_filter_ai"),
            3 => self.is_locked("ui", "img_auto_hide_bar"),
            4 => self.is_locked("media", "autoplay"),
            _ => false,
        }
    }

    fn is_target_locked(&self, target: HoverTarget) -> bool {
        match target {
            HoverTarget::ToggleLabels => self.is_locked("ui", "show_labels"),
            HoverTarget::DockPreset(_) | HoverTarget::ToolbarGrip => self.is_locked("ui", "toolbar_pos"),
            HoverTarget::TocGrip => self.is_locked("ui", "toc_side"),
            HoverTarget::SettingsGear => self.is_locked("ui", "settings_pos"),
            HoverTarget::Button(..) => {
                self.is_locked("ui", "toolbar_outer") || self.is_locked("ui", "toolbar_overflow")
            }
            HoverTarget::SchemeCard(_) => self.is_locked("ui", "scheme"),
            HoverTarget::AccentChip(_) => self.is_locked("ui", "accent"),
            HoverTarget::WinSizeSeg(_) => self.is_locked("ui", "win_size"),
            HoverTarget::WidthSlider
            | HoverTarget::WidthDec
            | HoverTarget::WidthPill
            | HoverTarget::WidthInc => self.is_locked("ui", "win_size") || self.is_locked("ui", "custom_width"),
            HoverTarget::HeightSlider
            | HoverTarget::HeightDec
            | HoverTarget::HeightPill
            | HoverTarget::HeightInc => self.is_locked("ui", "win_size") || self.is_locked("ui", "custom_height"),
            HoverTarget::RememberWinSize => self.is_locked("ui", "remember_window_size"),
            HoverTarget::PreviewRow(idx) => self.preview_row_locked(idx),
            HoverTarget::FileManagerChip(idx) => THIRD_PARTY_MANAGERS
                .get(idx)
                .is_some_and(|&(_, key, _)| self.is_locked("apps", key)),
            HoverTarget::HotkeyPreset(_) | HoverTarget::HotkeyCapture => self.is_locked("keys", "preview"),
            HoverTarget::MediaSpacePause => self.is_locked("ui", "media_space_pause"),
            HoverTarget::TypeGroup(idx) => self.type_group_all_locked(idx),
            _ => false,
        }
    }

    fn editing_has_change(&self) -> bool {
        let Some((field, buf)) = &self.editing else { return false };
        let Ok(val) = buf.parse::<i32>() else { return false };
        let (cur_w, cur_h) = self.committed.ui.effective_dimensions();
        match field {
            EditingField::Width => {
                !self.is_locked("ui", "win_size")
                    && !self.is_locked("ui", "custom_width")
                    && val.clamp(WIN_W_MIN, WIN_W_MAX) != cur_w
            }
            EditingField::Height => {
                !self.is_locked("ui", "win_size")
                    && !self.is_locked("ui", "custom_height")
                    && val.clamp(WIN_H_MIN, WIN_H_MAX) != cur_h
            }
        }
    }

    fn is_dirty(&self) -> bool {
        settings_is_dirty(&self.draft, &self.committed, &self.locked)
            || self.autostart_draft != self.autostart_committed
            || self.editing_has_change()
    }

    fn cancel_hotkey_capture(&mut self) {
        self.capturing_hotkey = false;
    }

    fn start_caret_timer(&mut self) {
        self.caret_visible = true;
        if !self.hwnd.0.is_null() {
            unsafe {
                SetTimer(self.hwnd, CARET_TIMER, CARET_BLINK_MS, None);
            }
            self.caret_timer_on = true;
        }
    }

    fn stop_caret_timer(&mut self) {
        if self.caret_timer_on && !self.hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.hwnd, CARET_TIMER);
            }
            self.caret_timer_on = false;
        }
        self.caret_visible = false;
    }

    fn start_editing(&mut self, field: EditingField) {
        let locked = match field {
            EditingField::Width => self.is_locked("ui", "win_size") || self.is_locked("ui", "custom_width"),
            EditingField::Height => self.is_locked("ui", "win_size") || self.is_locked("ui", "custom_height"),
        };
        if locked {
            return;
        }
        if let Some(active) = self.editing.as_ref().map(|(f, _)| *f) {
            if active == field {
                self.editing_select_all = false;
                self.start_caret_timer();
                self.invalidate();
                return;
            }
            self.commit_editing();
        }
        let (cur_w, cur_h) = self.draft.ui.effective_dimensions();
        let initial = match field {
            EditingField::Width => cur_w.to_string(),
            EditingField::Height => cur_h.to_string(),
        };
        self.editing = Some((field, initial));
        self.editing_select_all = true;
        self.start_caret_timer();
        self.invalidate();
    }

    fn commit_editing(&mut self) {
        let Some((field, buf)) = self.editing.take() else { return };
        self.editing_select_all = false;
        self.stop_caret_timer();
        if let Ok(raw) = buf.trim().parse::<i32>() {
            let (cur_w, cur_h) = self.draft.ui.effective_dimensions();
            match field {
                EditingField::Width => {
                    let clamped = raw.clamp(WIN_W_MIN, WIN_W_MAX);
                    if clamped != cur_w {
                        self.set_custom_width(clamped);
                    }
                }
                EditingField::Height => {
                    let clamped = raw.clamp(WIN_H_MIN, WIN_H_MAX);
                    if clamped != cur_h {
                        self.set_custom_height(clamped);
                    }
                }
            }
        }
    }

    fn cancel_editing(&mut self) {
        if self.editing.take().is_some() {
            self.editing_select_all = false;
            self.stop_caret_timer();
        }
    }

    fn on_char(&mut self, ch: char) {
        if self.confirm_close || self.show_about || !ch.is_ascii_digit() {
            return;
        }
        let changed = if let Some((_, buf)) = &mut self.editing {
            if self.editing_select_all {
                buf.clear();
                self.editing_select_all = false;
            }
            if buf.len() < 4 {
                buf.push(ch);
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.start_caret_timer();
            self.invalidate();
        }
    }

    fn on_key_down(&mut self, vk: u16, mods: Modifiers) -> (bool, WinAction) {
        if self.capturing_hotkey {
            if vk == VK_ESCAPE.0 {
                self.capturing_hotkey = false;
                self.hotkey_error = None;
                self.invalidate();
                return (false, WinAction::None);
            }
            if is_modifier_vk(vk) {
                return (false, WinAction::None);
            }
            if mods.alt {
                self.suppress_next_syschar = true;
                self.suppress_next_syskeyup = true;
            }
            match Hotkey::from_press(vk, mods) {
                Ok(hk) => {
                    self.draft.preview_key = hk;
                    self.hotkey_error = None;
                    self.capturing_hotkey = false;
                }
                Err(err) => {
                    self.hotkey_error = Some(format_hotkey_error(&err));
                }
            }
            self.invalidate();
            return (false, WinAction::None);
        }
        if vk == VK_ESCAPE.0 {
            if self.drag.take().is_some() {
                self.invalidate();
                return (true, WinAction::None);
            }
            if self.editing.is_some() {
                self.cancel_editing();
                self.invalidate();
                return (false, WinAction::None);
            }
            if self.confirm_close {
                self.confirm_close = false;
                self.hover = None;
                self.invalidate();
                return (false, WinAction::None);
            }
            if self.show_about {
                self.show_about = false;
                self.hover = None;
                self.invalidate();
                return (false, WinAction::None);
            }
            if self.tab == Tab::Extensions && self.pending_trust.take().is_some() {
                self.clamp_ext_scroll();
                self.hover = None;
                self.invalidate();
                return (false, WinAction::None);
            }
            return (false, self.request_close());
        }
        if vk == VK_RETURN.0 {
            if self.confirm_close {
                return (false, self.prepare_save(true));
            }
            if self.show_about {
                self.show_about = false;
                self.hover = None;
                self.invalidate();
                return (false, WinAction::None);
            }
            if self.editing.is_some() {
                self.commit_editing();
                self.invalidate();
            }
            return (false, WinAction::None);
        }
        if vk == VK_BACK.0 && !self.confirm_close && !self.show_about {
            let had_edit = if let Some((_, buf)) = &mut self.editing {
                if self.editing_select_all {
                    buf.clear();
                    self.editing_select_all = false;
                } else {
                    buf.pop();
                }
                true
            } else {
                false
            };
            if had_edit {
                self.start_caret_timer();
                self.invalidate();
            }
            return (false, WinAction::None);
        }
        if vk == VK_TAB.0 && !self.confirm_close && !self.show_about {
            if let Some(field) = self.editing.as_ref().map(|(f, _)| *f) {
                let next = match field {
                    EditingField::Width => EditingField::Height,
                    EditingField::Height => EditingField::Width,
                };
                self.commit_editing();
                self.start_editing(next);
            }
            return (false, WinAction::None);
        }
        (false, WinAction::None)
    }

    fn request_close(&mut self) -> WinAction {
        self.commit_editing();
        self.cancel_hotkey_capture();
        self.show_about = false;
        if self.is_dirty() {
            self.confirm_close = true;
            self.hover = None;
            self.invalidate();
            WinAction::None
        } else {
            WinAction::Close
        }
    }

    fn switch_to_tab(&mut self, target: Tab) -> bool {
        self.commit_editing();
        self.cancel_hotkey_capture();
        self.hotkey_error = None;
        self.show_about = false;
        self.confirm_close = false;
        self.hover = None;
        self.tab = target;
        match target {
            Tab::Preview => self.word_cache = scan_word_cache(),
            Tab::Extensions => self.refresh_installed_exts(),
            _ => {}
        }
        self.invalidate();
        true
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some(Toast {
            text: msg.into(),
            until: Instant::now() + TOAST_DURATION,
        });
        self.ensure_timer();
    }

    fn ensure_timer(&mut self) {
        if !self.timer_on && !self.hwnd.0.is_null() {
            unsafe {
                SetTimer(self.hwnd, ANIM_TIMER, ANIM_TICK_MS, None);
            }
            self.timer_on = true;
        }
    }

    fn stop_timer_if_idle(&mut self, now: Instant) {
        let mut any = false;
        for anim in self.flips.values_mut() {
            if anim.tick(now) {
                any = true;
            }
        }
        if let Some(t) = &self.toast {
            if now >= t.until {
                self.toast = None;
            } else {
                any = true;
            }
        }
        if !any && self.timer_on && !self.hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.hwnd, ANIM_TIMER);
            }
            self.timer_on = false;
        }
    }

    fn invalidate(&self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }
    }

    /// Recomputes Tab 1's wireframe geometry and schedules smooth FLIP transitions for any
    /// toolbar or overflow button whose target slot moved.
    fn relayout(&mut self, animate: bool) {
        let now = Instant::now();
        let g = compute_layout_geom(&self.draft.ui);
        let dragged_id = match &self.drag {
            Some(DragState::Button { id, dragging: true, .. }) => Some(*id),
            _ => None,
        };

        let mut targets: Vec<(&'static str, RectF)> = Vec::with_capacity(TOOLBAR_IDS.len());
        targets.extend(g.outer_slots.iter().copied());
        targets.extend(g.overflow_slots.iter().copied());

        let mut started_anim = false;
        for (id, target) in targets {
            if !animate || dragged_id == Some(id) {
                self.flips.insert(id, FlipAnim::settled(target, now));
                continue;
            }
            match self.flips.get_mut(&id) {
                Some(existing) => {
                    if !existing.to.close_to(target) {
                        let cur = existing.current(now);
                        existing.from = cur;
                        existing.to = target;
                        existing.start = now;
                        existing.active = true;
                        started_anim = true;
                    }
                }
                None => {
                    self.flips.insert(id, FlipAnim::settled(target, now));
                }
            }
        }
        self.geom = g;
        if started_anim {
            self.ensure_timer();
        }
    }

    fn button_rect_visual(&self, id: &'static str, now: Instant) -> Option<RectF> {
        self.flips.get(&id).map(|a| a.current(now))
    }

    fn button_target_rect(&self, id: &'static str) -> Option<(Zone, RectF)> {
        if let Some((_, r)) = self.geom.outer_slots.iter().find(|(k, _)| *k == id) {
            return Some((Zone::Outer, *r));
        }
        if let Some((_, r)) = self.geom.overflow_slots.iter().find(|(k, _)| *k == id) {
            return Some((Zone::Overflow, *r));
        }
        None
    }

    fn apply_scheme_live(&mut self, scheme: Scheme) {
        if self.is_locked("ui", "scheme") {
            return;
        }
        self.draft.ui.scheme = scheme;
        if !self.is_locked("ui", "custom_theme") {
            self.draft.ui.custom_theme.clear();
        }
        if !self.is_locked("view", "theme") {
            self.draft.theme = if scheme.is_dark() { Choice::Dark } else { Choice::Light };
        }
        theme::title_bar(self.hwnd, self.ui_colors().dark);
        self.invalidate();
    }

    fn set_custom_width(&mut self, w: i32) {
        let (_, cur_h) = self.draft.ui.effective_dimensions();
        self.draft.ui.win_size = WinSize::Custom;
        self.draft.ui.custom_width = w.clamp(WIN_W_MIN, WIN_W_MAX);
        self.draft.ui.custom_height = cur_h;
    }

    fn set_custom_height(&mut self, h: i32) {
        let (cur_w, _) = self.draft.ui.effective_dimensions();
        self.draft.ui.win_size = WinSize::Custom;
        self.draft.ui.custom_width = cur_w;
        self.draft.ui.custom_height = h.clamp(WIN_H_MIN, WIN_H_MAX);
    }

    fn step_custom_width(&mut self, delta: i32) {
        let (cur_w, _) = self.draft.ui.effective_dimensions();
        let snapped = ((cur_w + delta) / WIN_SIZE_STEP) * WIN_SIZE_STEP;
        let target = if snapped == cur_w { cur_w + delta } else { snapped };
        self.set_custom_width(target);
    }

    fn step_custom_height(&mut self, delta: i32) {
        let (_, cur_h) = self.draft.ui.effective_dimensions();
        let snapped = ((cur_h + delta) / WIN_SIZE_STEP) * WIN_SIZE_STEP;
        let target = if snapped == cur_h { cur_h + delta } else { snapped };
        self.set_custom_height(target);
    }

    fn reset_defaults(&mut self) {
        self.cancel_editing();
        self.cancel_hotkey_capture();
        self.hotkey_error = None;
        let def_ui = UiSettings::default();
        if !self.is_locked("ui", "scheme") {
            self.draft.ui.scheme = def_ui.scheme;
        }
        if !self.is_locked("ui", "accent") {
            self.draft.ui.accent = def_ui.accent;
        }
        if !self.is_locked("ui", "toolbar_pos") {
            self.draft.ui.toolbar_pos = def_ui.toolbar_pos;
        }
        if !self.is_locked("ui", "toc_side") {
            self.draft.ui.toc_side = def_ui.toc_side;
        }
        if !self.is_locked("ui", "settings_pos") {
            self.draft.ui.settings_pos = def_ui.settings_pos;
        }
        if !self.is_locked("ui", "win_size") {
            self.draft.ui.win_size = def_ui.win_size;
        }
        if !self.is_locked("ui", "custom_width") {
            self.draft.ui.custom_width = def_ui.custom_width;
        }
        if !self.is_locked("ui", "custom_height") {
            self.draft.ui.custom_height = def_ui.custom_height;
        }
        if !self.is_locked("ui", "remember_window_size") {
            self.draft.ui.remember_window_size = def_ui.remember_window_size;
        }
        if !self.is_locked("ui", "show_labels") {
            self.draft.ui.show_labels = def_ui.show_labels;
        }
        if !self.is_locked("ui", "img_auto_hide_bar") {
            self.draft.ui.img_auto_hide_bar = def_ui.img_auto_hide_bar;
        }
        if !self.is_locked("ui", "toc_visible") {
            self.draft.ui.toc_visible = def_ui.toc_visible;
        }
        if !self.is_locked("ui", "toc_width") {
            self.draft.ui.toc_width = def_ui.toc_width;
        }
        if !self.is_locked("ui", "md_filter_ai") {
            self.draft.ui.md_filter_ai = def_ui.md_filter_ai;
        }
        if !self.is_locked("ui", "docx_exact_mode") {
            self.draft.ui.docx_exact_mode = def_ui.docx_exact_mode;
        }
        if !self.is_locked("ui", "media_space_pause") {
            self.draft.ui.media_space_pause = def_ui.media_space_pause;
        }
        if !self.is_locked("ui", "custom_theme") {
            self.draft.ui.custom_theme.clear();
        }
        if !self.is_locked("ui", "toolbar_outer") && !self.is_locked("ui", "toolbar_overflow") {
            self.draft.ui.toolbar_outer = def_ui.toolbar_outer;
            self.draft.ui.toolbar_overflow = def_ui.toolbar_overflow;
            normalize_toolbar(&mut self.draft.ui);
        }
        if !self.is_locked("view", "theme") {
            self.draft.theme = if self.draft.ui.scheme.is_dark() {
                Choice::Dark
            } else {
                Choice::Light
            };
        }
        if !self.is_locked("media", "autoplay") {
            self.draft.autoplay = true;
        }
        if !self.is_locked("keys", "preview") {
            self.draft.preview_key = Hotkey::default();
        }
        for sw in SWITCHES {
            if !self.is_locked("types", sw.name) {
                self.draft.types.set(sw.name, true);
            }
        }
        for &(fm, key, _) in &THIRD_PARTY_MANAGERS {
            if !self.is_locked("apps", key) {
                self.draft.apps.set(fm, false);
            }
        }
        theme::title_bar(self.hwnd, self.ui_colors().dark);
        self.relayout(true);
        self.show_toast("已恢复推荐默认配置（点击右下角「保存并生效」后应用）");
        self.invalidate();
    }

    /// Builds a deferred [`PendingSave`] payload without performing disk I/O or IPC while
    /// `APP.borrow_mut()` is active (prevents RefCell reentrancy during `RELOAD_SETTINGS`).
    fn prepare_save(&mut self, close_after: bool) -> WinAction {
        self.commit_editing();
        self.cancel_hotkey_capture();
        if !self.is_locked("ui", "toolbar_outer") && !self.is_locked("ui", "toolbar_overflow") {
            normalize_toolbar(&mut self.draft.ui);
        }
        self.draft.ui.custom_width = self.draft.ui.custom_width.clamp(WIN_W_MIN, WIN_W_MAX);
        self.draft.ui.custom_height = self.draft.ui.custom_height.clamp(WIN_H_MIN, WIN_H_MAX);

        let scheme_changed = !self.is_locked("ui", "scheme") && self.draft.ui.scheme != self.committed.ui.scheme;
        if scheme_changed && !self.is_locked("view", "theme") {
            self.draft.theme = if self.draft.ui.scheme.is_dark() {
                Choice::Dark
            } else {
                Choice::Light
            };
        }

        let size_changed = (!self.is_locked("ui", "win_size")
            && self.draft.ui.win_size != self.committed.ui.win_size)
            || (!self.is_locked("ui", "custom_width")
                && self.draft.ui.custom_width != self.committed.ui.custom_width)
            || (!self.is_locked("ui", "custom_height")
                && self.draft.ui.custom_height != self.committed.ui.custom_height);

        let mut edits = Vec::new();
        if ui_is_dirty(&self.draft.ui, &self.committed.ui, &self.locked) {
            edits.extend(settings::ui_edits(&self.draft.ui));
        }
        if !self.is_locked("ui", "media_space_pause")
            && self.draft.ui.media_space_pause != self.committed.ui.media_space_pause
            && !edits
                .iter()
                .any(|e| matches!(e, Edit::Set { section: "ui", key: "media_space_pause", .. }))
        {
            edits.push(Edit::Set {
                section: "ui",
                key: "media_space_pause",
                value: self.draft.ui.media_space_pause.to_string(),
            });
        }
        if !self.is_locked("ui", "custom_theme")
            && self.draft.ui.custom_theme != self.committed.ui.custom_theme
            && !edits
                .iter()
                .any(|e| matches!(e, Edit::Set { section: "ui", key: "custom_theme", .. }))
        {
            edits.push(Edit::Set {
                section: "ui",
                key: "custom_theme",
                value: format!("\"{}\"", self.draft.ui.custom_theme),
            });
        }
        if !self.is_locked("view", "theme") && (scheme_changed || self.draft.theme != self.committed.theme) {
            edits.push(Edit::Set {
                section: "view",
                key: "theme",
                value: format!("\"{}\"", self.draft.theme.name()),
            });
        }
        // Clear cached [window] geometry so new default size takes effect immediately even when
        // remember_window_size = true.
        if size_changed {
            edits.push(Edit::ForgetWindow);
        }
        if !self.is_locked("keys", "preview") && self.draft.preview_key != self.committed.preview_key {
            edits.push(Edit::Set {
                section: "keys",
                key: "preview",
                value: format!("\"{}\"", self.draft.preview_key.name()),
            });
        }
        for sw in SWITCHES {
            let now = self.draft.types.is_on(sw.name);
            if !self.is_locked("types", sw.name) && now != self.committed.types.is_on(sw.name) {
                edits.push(Edit::Set {
                    section: "types",
                    key: sw.name,
                    value: now.to_string(),
                });
            }
        }
        for &(fm, key, _) in &THIRD_PARTY_MANAGERS {
            let now = self.draft.apps.on(fm);
            if !self.is_locked("apps", key) && now != self.committed.apps.on(fm) {
                edits.push(Edit::Set {
                    section: "apps",
                    key,
                    value: now.to_string(),
                });
            }
        }
        if !self.is_locked("media", "autoplay") && self.draft.autoplay != self.committed.autoplay {
            edits.push(Edit::Set {
                section: "media",
                key: "autoplay",
                value: self.draft.autoplay.to_string(),
            });
        }

        let unlocked = settings::unlocked(edits, &self.locked);
        let autostart_change = (self.autostart_draft != self.autostart_committed).then_some(self.autostart_draft);
        self.confirm_close = false;
        WinAction::Save(PendingSave {
            path: self.path.clone(),
            edits: unlocked,
            autostart_change,
            close_after,
        })
    }

    fn discard_and_close(&mut self) -> WinAction {
        self.cancel_editing();
        self.cancel_hotkey_capture();
        self.confirm_close = false;
        WinAction::Close
    }

    // -----------------------------------------------------------------------------------------
    // Extensions Center (Tab 5) Helpers & Actions

    fn refresh_installed_exts(&mut self) {
        self.installed_exts = self
            .ext_root
            .as_deref()
            .map(extensions::list_installed)
            .unwrap_or_default();
        self.clamp_ext_scroll();
    }

    fn ext_container_rect(&self) -> RectF {
        tab5_container_rect(self.pending_trust.is_some())
    }

    fn ext_list_clip_rect(&self) -> RectF {
        let c = self.ext_container_rect();
        RectF::new(c.x, c.y + EXT_CAP_H, c.w, (c.h - EXT_CAP_H * 2.0).max(1.0))
    }

    fn filtered_installed_indices(&self) -> Vec<usize> {
        self.installed_exts
            .iter()
            .enumerate()
            .filter(|(_, e)| self.ext_filter.matches(e.manifest.kind))
            .map(|(i, _)| i)
            .collect()
    }

    fn filtered_store_indices(&self) -> Vec<usize> {
        match &self.store_state {
            StoreState::Loaded(items) => items
                .iter()
                .enumerate()
                .filter(|(_, it)| self.ext_filter.matches(it.kind))
                .map(|(i, _)| i)
                .collect(),
            _ => Vec::new(),
        }
    }

    fn ext_visible_count(&self) -> usize {
        match self.ext_subtab {
            ExtSubTab::Installed => self.filtered_installed_indices().len(),
            ExtSubTab::Discover => self.filtered_store_indices().len(),
        }
    }

    fn ext_content_height(&self) -> f32 {
        ext_grid_content_height(self.ext_visible_count())
    }

    fn ext_max_scroll(&self) -> f32 {
        let clip_h = self.ext_list_clip_rect().h;
        (self.ext_content_height() - clip_h).max(0.0)
    }

    fn clamp_ext_scroll(&mut self) {
        let max_s = self.ext_max_scroll();
        self.ext_scroll_y = self.ext_scroll_y.clamp(0.0, max_s);
    }

    fn ext_card_rect(&self, visible_idx: usize) -> RectF {
        let clip = self.ext_list_clip_rect();
        let col = (visible_idx % 2) as f32;
        let row = (visible_idx / 2) as f32;
        let x = clip.x + EXT_PAD_X + col * (EXT_CARD_W + EXT_COL_GAP);
        let y = clip.y + EXT_PAD_Y + row * (EXT_CARD_H + EXT_ROW_GAP) - self.ext_scroll_y;
        RectF::new(x, y, EXT_CARD_W, EXT_CARD_H)
    }

    fn ext_scrollbar_rects(&self) -> Option<(RectF, RectF)> {
        let max_s = self.ext_max_scroll();
        if max_s <= 0.5 {
            return None;
        }
        let clip = self.ext_list_clip_rect();
        let track = RectF::new(clip.right() - 10.0, clip.y + 2.0, 6.0, (clip.h - 4.0).max(28.0));
        let content_h = self.ext_content_height().max(clip.h + 1.0);
        let thumb_h = ((clip.h / content_h) * track.h).clamp(28.0, track.h);
        let ratio = (self.ext_scroll_y / max_s).clamp(0.0, 1.0);
        let thumb_y = track.y + ratio * (track.h - thumb_h);
        Some((track, RectF::new(track.x, thumb_y, track.w, thumb_h)))
    }

    fn truncate_text(&self, text: &str, max_logical_w: f32, size_pt: f32, family: Family, bold: bool) -> String {
        if max_logical_w <= 8.0 || text.is_empty() {
            return String::new();
        }
        let style = TextStyle {
            size: (size_pt * self.scale).round().max(10.0) as i32,
            family,
            bold,
            ..TextStyle::default()
        };
        let max_px = (max_logical_w * self.scale).round() as i32;
        if self.gdi.text_width(text, &style) <= max_px {
            return text.to_string();
        }
        let ell = "…";
        let ell_w = self.gdi.text_width(ell, &style);
        let budget = (max_px - ell_w).max(0);
        let mut out = String::new();
        for ch in text.chars() {
            let prev = out.len();
            out.push(ch);
            if self.gdi.text_width(&out, &style) > budget {
                out.truncate(prev);
                break;
            }
        }
        out.push_str(ell);
        out
    }

    fn persist_custom_theme_action(&mut self, new_id: String, toast_msg: String) -> WinAction {
        let mut edits = Vec::new();
        let committed_custom_theme = if !self.is_locked("ui", "custom_theme") {
            self.draft.ui.custom_theme = new_id.clone();
            edits.push(Edit::Set {
                section: "ui",
                key: "custom_theme",
                value: format!("\"{new_id}\""),
            });
            Some(new_id)
        } else {
            None
        };
        theme::title_bar(self.hwnd, self.ui_colors().dark);
        self.show_toast(toast_msg);
        self.invalidate();
        WinAction::PersistExtensionChange {
            path: self.path.clone(),
            edits: settings::unlocked(edits, &self.locked),
            committed_custom_theme,
            reload_helper: true,
        }
    }

    fn handle_local_package(&mut self, path: PathBuf) -> WinAction {
        self.tab = Tab::Extensions;
        self.ext_subtab = ExtSubTab::Installed;
        self.confirm_close = false;
        self.show_about = false;
        self.hover = None;

        let info = match extensions::inspect_file(&path) {
            Ok(i) => i,
            Err(e) => {
                self.show_toast(format!("无法安装扩展：{e}"));
                self.invalidate();
                return WinAction::None;
            }
        };

        if !info.manifest.kind.has_plugin() {
            let Some(root) = self.ext_root.clone() else {
                self.show_toast("无法定位 QView 扩展目录");
                self.invalidate();
                return WinAction::None;
            };
            match extensions::install_from_file(&root, &path, Some(&info.sha256_hex)) {
                Ok(installed) => {
                    self.pending_trust = None;
                    self.refresh_installed_exts();
                    self.ext_scroll_y = 0.0;
                    if self.is_locked("ui", "custom_theme") {
                        self.show_toast(format!("已安装主题：{}（外部主题已被管理员锁定）", installed.manifest.name));
                        self.invalidate();
                        WinAction::PersistExtensionChange {
                            path: None,
                            edits: Vec::new(),
                            committed_custom_theme: None,
                            reload_helper: true,
                        }
                    } else {
                        let name = installed.manifest.name.clone();
                        let id = installed.manifest.id.clone();
                        self.persist_custom_theme_action(id, format!("已安装并应用主题：{name}"))
                    }
                }
                Err(e) => {
                    self.show_toast(format!("主题安装失败：{e}"));
                    self.invalidate();
                    WinAction::None
                }
            }
        } else {
            self.pending_trust = Some(PendingTrust::from_local(path, info));
            self.clamp_ext_scroll();
            self.invalidate();
            WinAction::None
        }
    }

    fn on_files_dropped(&mut self, paths: Vec<PathBuf>) -> WinAction {
        if paths.is_empty() {
            return WinAction::None;
        }
        let ext_paths: Vec<PathBuf> = paths.into_iter().filter(|p| is_extension_file(p)).collect();
        if ext_paths.is_empty() {
            self.tab = Tab::Extensions;
            self.show_about = false;
            self.show_toast("请拖入 .qview-ext、.qview-theme 或 .toml 扩展文件");
            self.invalidate();
            return WinAction::None;
        }
        if ext_paths.len() == 1 {
            return self.handle_local_package(ext_paths.into_iter().next().unwrap());
        }

        // Batch-install all valid pure themes and queue the first plugin for SHA-256 trust confirmation.
        self.tab = Tab::Extensions;
        self.ext_subtab = ExtSubTab::Installed;
        self.confirm_close = false;
        self.show_about = false;
        self.hover = None;

        let Some(root) = self.ext_root.clone() else {
            self.show_toast("无法定位 QView 扩展目录");
            self.invalidate();
            return WinAction::None;
        };

        let mut installed_themes = 0usize;
        let mut last_theme: Option<(String, String)> = None;
        let mut first_plugin: Option<PendingTrust> = None;
        let mut plugin_count = 0usize;
        let mut failed_count = 0usize;
        let mut last_err: Option<String> = None;

        for path in ext_paths {
            let info = match extensions::inspect_file(&path) {
                Ok(i) => i,
                Err(e) => {
                    failed_count += 1;
                    last_err = Some(e);
                    continue;
                }
            };
            if !info.manifest.kind.has_plugin() {
                match extensions::install_from_file(&root, &path, Some(&info.sha256_hex)) {
                    Ok(installed) => {
                        installed_themes += 1;
                        last_theme = Some((installed.manifest.id, installed.manifest.name));
                    }
                    Err(e) => {
                        failed_count += 1;
                        last_err = Some(e);
                    }
                }
            } else {
                plugin_count += 1;
                if first_plugin.is_none() {
                    first_plugin = Some(PendingTrust::from_local(path, info));
                }
            }
        }

        if let Some(pt) = first_plugin {
            self.pending_trust = Some(pt);
        } else if installed_themes > 0 {
            self.pending_trust = None;
        }

        if installed_themes > 0 {
            self.refresh_installed_exts();
            self.ext_scroll_y = 0.0;
            let plugin_note = match plugin_count {
                0 => String::new(),
                1 => "；另有 1 个插件待上方确认".to_string(),
                n => format!("；另有 {n} 个插件，首个已待确认"),
            };
            let fail_note = if failed_count > 0 {
                format!("（{failed_count} 个无效文件已跳过）")
            } else {
                String::new()
            };
            if self.is_locked("ui", "custom_theme") {
                self.show_toast(format!(
                    "已批量安装 {installed_themes} 个主题（外部主题已被管理员锁定）{plugin_note}{fail_note}"
                ));
                self.clamp_ext_scroll();
                self.invalidate();
                return WinAction::PersistExtensionChange {
                    path: None,
                    edits: Vec::new(),
                    committed_custom_theme: None,
                    reload_helper: true,
                };
            }
            let (last_id, last_name) = last_theme.unwrap();
            self.clamp_ext_scroll();
            return self.persist_custom_theme_action(
                last_id,
                format!("已批量安装 {installed_themes} 个主题并应用「{last_name}」{plugin_note}{fail_note}"),
            );
        }

        if plugin_count > 0 {
            self.clamp_ext_scroll();
            if plugin_count > 1 || failed_count > 0 {
                let fail_note = if failed_count > 0 {
                    format!("，跳过 {failed_count} 个无效文件")
                } else {
                    String::new()
                };
                self.show_toast(format!("已载入首个插件待信任确认（共 {plugin_count} 个插件{fail_note}）"));
            }
            self.invalidate();
            return WinAction::None;
        }

        let err = last_err.unwrap_or_else(|| "未检测到有效扩展包".to_string());
        self.show_toast(format!("无法安装扩展：{err}"));
        self.invalidate();
        WinAction::None
    }

    fn approve_pending_trust(&mut self) -> WinAction {
        let Some(pt) = self.pending_trust.take() else {
            return WinAction::None;
        };
        self.clamp_ext_scroll();
        match pt.source {
            TrustSource::Local(path) => {
                let Some(root) = self.ext_root.clone() else {
                    self.show_toast("无法定位 QView 扩展目录");
                    self.invalidate();
                    return WinAction::None;
                };
                match extensions::install_from_file(&root, &path, Some(&pt.sha256)) {
                    Ok(installed) => {
                        self.refresh_installed_exts();
                        if installed.manifest.kind.has_theme() && !self.is_locked("ui", "custom_theme") {
                            let id = installed.manifest.id.clone();
                            let name = installed.manifest.name.clone();
                            self.persist_custom_theme_action(id, format!("已信任并安装扩展：{name}"))
                        } else {
                            self.show_toast(format!("已信任并安装插件：{}", installed.manifest.name));
                            self.invalidate();
                            WinAction::PersistExtensionChange {
                                path: None,
                                edits: Vec::new(),
                                committed_custom_theme: None,
                                reload_helper: true,
                            }
                        }
                    }
                    Err(e) => {
                        self.show_toast(format!("插件安装失败：{e}"));
                        self.invalidate();
                        WinAction::None
                    }
                }
            }
            TrustSource::Store(item) => {
                if !self.installing_ids.contains(&item.id) {
                    self.installing_ids.push(item.id.clone());
                }
                self.show_toast(format!("正在下载并校验：{}...", item.name));
                self.invalidate();
                WinAction::StartStoreInstall(item)
            }
        }
    }

    fn on_store_install_done(&mut self, id: String, res: Result<InstalledExt, String>) -> WinAction {
        self.installing_ids.retain(|x| x != &id);
        match res {
            Ok(installed) => {
                self.refresh_installed_exts();
                if installed.manifest.kind.has_theme() && !self.is_locked("ui", "custom_theme") {
                    let ext_id = installed.manifest.id.clone();
                    let name = installed.manifest.name.clone();
                    let msg = if installed.manifest.kind.has_plugin() {
                        format!("已安装扩展并应用主题：{name}")
                    } else {
                        format!("已安装并应用主题：{name}")
                    };
                    self.persist_custom_theme_action(ext_id, msg)
                } else {
                    self.show_toast(format!("已安装扩展：{}", installed.manifest.name));
                    self.invalidate();
                    WinAction::PersistExtensionChange {
                        path: None,
                        edits: Vec::new(),
                        committed_custom_theme: None,
                        reload_helper: true,
                    }
                }
            }
            Err(e) => {
                self.show_toast(format!("安装失败：{e}"));
                self.invalidate();
                WinAction::None
            }
        }
    }

    fn apply_or_clear_installed_theme(&mut self, installed_idx: usize) -> WinAction {
        let Some(ext) = self.installed_exts.get(installed_idx).cloned() else {
            return WinAction::None;
        };
        if self.is_locked("ui", "custom_theme") {
            self.show_toast("外部主题切换已被管理员锁定");
            self.invalidate();
            return WinAction::None;
        }
        if self.draft.ui.custom_theme == ext.manifest.id {
            self.persist_custom_theme_action(String::new(), "已切回内置配色方案".to_string())
        } else {
            let id = ext.manifest.id.clone();
            let name = ext.manifest.name.clone();
            self.persist_custom_theme_action(id, format!("已应用主题：{name}"))
        }
    }

    fn toggle_installed_plugin(&mut self, installed_idx: usize) -> WinAction {
        let Some(ext) = self.installed_exts.get(installed_idx).cloned() else {
            return WinAction::None;
        };
        let Some(root) = self.ext_root.clone() else {
            self.show_toast("无法定位 QView 扩展目录");
            self.invalidate();
            return WinAction::None;
        };
        let next = !ext.enabled;
        match extensions::set_enabled(&root, &ext.manifest.id, next) {
            Ok(()) => {
                self.refresh_installed_exts();
                let msg = if next {
                    format!("已启用插件：{}", ext.manifest.name)
                } else {
                    format!("已停用插件：{}", ext.manifest.name)
                };
                self.show_toast(msg);
                self.invalidate();
                WinAction::PersistExtensionChange {
                    path: None,
                    edits: Vec::new(),
                    committed_custom_theme: None,
                    reload_helper: true,
                }
            }
            Err(e) => {
                self.show_toast(format!("切换插件状态失败：{e}"));
                self.invalidate();
                WinAction::None
            }
        }
    }

    fn uninstall_installed_ext(&mut self, installed_idx: usize) -> WinAction {
        let Some(ext) = self.installed_exts.get(installed_idx).cloned() else {
            return WinAction::None;
        };
        let was_active_theme = self.draft.ui.custom_theme == ext.manifest.id
            || self.committed.ui.custom_theme == ext.manifest.id;
        if was_active_theme && self.is_locked("ui", "custom_theme") {
            self.show_toast("当前外部主题已被管理员锁定，无法卸载");
            self.invalidate();
            return WinAction::None;
        }
        let Some(root) = self.ext_root.clone() else {
            self.show_toast("无法定位 QView 扩展目录");
            self.invalidate();
            return WinAction::None;
        };
        match extensions::uninstall(&root, &ext.manifest.id) {
            Ok(()) => {
                self.refresh_installed_exts();
                if was_active_theme && !self.is_locked("ui", "custom_theme") {
                    self.persist_custom_theme_action(
                        String::new(),
                        format!("已卸载主题「{}」并切回内置配色", ext.manifest.name),
                    )
                } else {
                    self.show_toast(format!("已卸载扩展：{}", ext.manifest.name));
                    self.invalidate();
                    WinAction::PersistExtensionChange {
                        path: None,
                        edits: Vec::new(),
                        committed_custom_theme: None,
                        reload_helper: true,
                    }
                }
            }
            Err(e) => {
                self.show_toast(format!("卸载失败：{e}"));
                self.invalidate();
                WinAction::None
            }
        }
    }

    fn trigger_store_install(&mut self, store_idx: usize) -> WinAction {
        let item = match &self.store_state {
            StoreState::Loaded(items) => items.get(store_idx).cloned(),
            _ => None,
        };
        let Some(item) = item else { return WinAction::None };
        if self.installing_ids.contains(&item.id) {
            return WinAction::None;
        }
        if let Some(inst) = self.installed_exts.iter().find(|e| e.manifest.id == item.id) {
            if inst.manifest.version == item.version {
                return WinAction::None;
            }
        }
        if item.kind.has_plugin() {
            self.pending_trust = Some(PendingTrust::from_store(item));
            self.clamp_ext_scroll();
            self.invalidate();
            WinAction::None
        } else {
            self.installing_ids.push(item.id.clone());
            self.show_toast(format!("正在下载主题：{}...", item.name));
            self.invalidate();
            WinAction::StartStoreInstall(item)
        }
    }

    fn build_export_theme_action(&self) -> WinAction {
        let ui = self.ui_colors();
        let (default_name, id, name) = if let Some(ext) = self.active_custom_theme_ext() {
            (
                format!("{}-export.qview-theme", ext.manifest.id),
                format!("{}-export", ext.manifest.id),
                format!("{} (导出)", ext.manifest.name),
            )
        } else {
            (
                format!("qview-{}-{}.qview-theme", self.draft.ui.scheme.name(), self.draft.ui.accent.name()),
                format!("qview-{}-{}", self.draft.ui.scheme.name(), self.draft.ui.accent.name()),
                format!("{} · {}", self.draft.ui.scheme.label(), self.draft.ui.accent.label()),
            )
        };
        WinAction::ExportTheme { default_name, id, name, ui }
    }
}

fn is_extension_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            e.eq_ignore_ascii_case("qview-ext")
                || e.eq_ignore_ascii_case("qview-theme")
                || e.eq_ignore_ascii_case("toml")
        })
}

unsafe fn extract_dropped_paths(hdrop: HDROP) -> Vec<PathBuf> {
    let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
    let mut out = Vec::with_capacity(count.min(32) as usize);
    for i in 0..count.min(32) {
        let len = DragQueryFileW(hdrop, i, None);
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let written = DragQueryFileW(hdrop, i, Some(&mut buf));
        if written > 0 {
            out.push(PathBuf::from(OsString::from_wide(&buf[..written as usize])));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Layout Geometry Computation (Strict Zero-Scroll 980x680 Logical Grid)

fn topbar_min_rect() -> RectF {
    RectF::new(LOGICAL_W - 84.0, 4.0, 38.0, 36.0)
}

fn topbar_close_rect() -> RectF {
    RectF::new(LOGICAL_W - 44.0, 4.0, 38.0, 36.0)
}

fn nav_tab_rect(idx: usize) -> RectF {
    RectF::new(10.0, TOPBAR_H + 14.0 + idx as f32 * 44.0, NAV_W - 20.0, 38.0)
}

fn nav_reset_rect() -> RectF {
    RectF::new(12.0, LOGICAL_H - FOOTER_H - 74.0, NAV_W - 24.0, 34.0)
}

fn nav_about_rect() -> RectF {
    RectF::new(6.0, LOGICAL_H - FOOTER_H - 32.0, NAV_W - 12.0, 24.0)
}

fn footer_discard_rect() -> RectF {
    RectF::new(LOGICAL_W - 264.0, LOGICAL_H - FOOTER_H + 8.0, 126.0, 32.0)
}

fn footer_save_rect() -> RectF {
    RectF::new(LOGICAL_W - 128.0, LOGICAL_H - FOOTER_H + 8.0, 112.0, 32.0)
}

fn tab1_labels_switch_rect() -> RectF {
    RectF::new(958.0 - 118.0, 58.0, 118.0, 24.0)
}

fn tab1_dock_preset_rect(idx: usize) -> RectF {
    let gap = 10.0;
    let w = (768.0 - gap * 3.0) / 4.0;
    RectF::new(190.0 + idx as f32 * (w + gap), 96.0, w, 34.0)
}

fn tab2_export_btn_rect() -> RectF {
    RectF::new(842.0, 56.0, 116.0, 26.0)
}

fn tab2_scheme_card_rect(idx: usize) -> RectF {
    let gap = 12.0;
    let w = (768.0 - gap * 4.0) / 5.0; // 144px
    RectF::new(190.0 + idx as f32 * (w + gap), 118.0, w, 126.0)
}

fn tab2_accent_chip_rect(idx: usize) -> RectF {
    let gap = 12.0;
    let w = (768.0 - gap * 3.0) / 4.0; // 183px
    RectF::new(190.0 + idx as f32 * (w + gap), 288.0, w, 48.0)
}

fn tab2_winsize_card_rect() -> RectF {
    RectF::new(190.0, 380.0, 768.0, 232.0)
}

fn tab2_winsize_seg_rect(idx: usize) -> RectF {
    let inner_x = 190.0 + 12.0; // 202.0
    let inner_w = 768.0 - 24.0; // 744.0
    let gap = 8.0;
    let w = (inner_w - gap * 3.0) / 4.0; // 180.0
    RectF::new(inner_x + idx as f32 * (w + gap), 392.0, w, 52.0)
}

fn tab2_width_track_rect() -> RectF {
    RectF::new(282.0, 481.5, 260.0, 5.0)
}

fn tab2_width_slider_rect() -> RectF {
    RectF::new(272.0, 470.0, 280.0, 28.0)
}

fn tab2_width_dec_rect() -> RectF {
    RectF::new(560.0, 471.0, 26.0, 26.0)
}

fn tab2_width_pill_rect() -> RectF {
    RectF::new(590.0, 471.0, 76.0, 26.0)
}

fn tab2_width_inc_rect() -> RectF {
    RectF::new(670.0, 471.0, 26.0, 26.0)
}

fn tab2_height_track_rect() -> RectF {
    RectF::new(282.0, 523.5, 260.0, 5.0)
}

fn tab2_height_slider_rect() -> RectF {
    RectF::new(272.0, 512.0, 280.0, 28.0)
}

fn tab2_height_dec_rect() -> RectF {
    RectF::new(560.0, 513.0, 26.0, 26.0)
}

fn tab2_height_pill_rect() -> RectF {
    RectF::new(590.0, 513.0, 76.0, 26.0)
}

fn tab2_height_inc_rect() -> RectF {
    RectF::new(670.0, 513.0, 26.0, 26.0)
}

fn tab2_remember_row_rect() -> RectF {
    RectF::new(200.0, 558.0, 500.0, 42.0)
}

fn tab2_preview_card_rect() -> RectF {
    RectF::new(720.0, 466.0, 226.0, 134.0)
}

fn modal_card_rect() -> RectF {
    RectF::new((LOGICAL_W - 408.0) * 0.5, (LOGICAL_H - 178.0) * 0.5, 408.0, 178.0)
}

fn modal_cancel_rect() -> RectF {
    let c = modal_card_rect();
    RectF::new(c.x + 24.0, c.y + 122.0, 104.0, 34.0)
}

fn modal_discard_rect() -> RectF {
    let c = modal_card_rect();
    RectF::new(c.x + 138.0, c.y + 122.0, 104.0, 34.0)
}

fn modal_save_rect() -> RectF {
    let c = modal_card_rect();
    RectF::new(c.x + 252.0, c.y + 122.0, 132.0, 34.0)
}

fn about_modal_rect() -> RectF {
    RectF::new((LOGICAL_W - 500.0) * 0.5, (LOGICAL_H - 278.0) * 0.5, 500.0, 278.0)
}

fn about_license_rect() -> RectF {
    let c = about_modal_rect();
    RectF::new(c.x + 24.0, c.bottom() - 54.0, 142.0, 34.0)
}

fn about_notices_rect() -> RectF {
    let c = about_modal_rect();
    RectF::new(c.x + 176.0, c.bottom() - 54.0, 142.0, 34.0)
}

fn about_close_rect() -> RectF {
    let c = about_modal_rect();
    RectF::new(c.right() - 108.0, c.bottom() - 54.0, 84.0, 34.0)
}

fn slider_thumb_x(val: i32, track: RectF, min: i32, max: i32) -> f32 {
    let t = ((val.clamp(min, max) - min) as f32 / (max - min).max(1) as f32).clamp(0.0, 1.0);
    track.x + t * track.w
}

fn slider_value_from_x(x: f32, track: RectF, min: i32, max: i32, step: i32) -> i32 {
    let t = ((x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
    let raw = min as f32 + t * (max - min) as f32;
    let steps = ((raw - min as f32) / step as f32).round() as i32;
    (min + steps * step).clamp(min, max)
}

fn tab3_card1_rect() -> RectF {
    RectF::new(190.0, 92.0, 768.0, 332.0)
}

fn tab3_row_rect(idx: usize) -> RectF {
    RectF::new(190.0, 96.0 + idx as f32 * 54.0, 768.0, 54.0)
}

fn tab3_fm_card_rect() -> RectF {
    RectF::new(190.0, 434.0, 768.0, 82.0)
}

fn tab3_fm_chip_rect(idx: usize) -> RectF {
    let mut x = 208.0;
    for &w in THIRD_PARTY_CHIP_WIDTHS.iter().take(idx) {
        x += w + 10.0;
    }
    RectF::new(x, 470.0, THIRD_PARTY_CHIP_WIDTHS[idx], 34.0)
}

fn tab3_mgmt_card_rect() -> RectF {
    RectF::new(190.0, 526.0, 768.0, 88.0)
}

fn tab3_open_file_btn_rect() -> RectF {
    RectF::new(958.0 - 122.0, 534.0, 106.0, 28.0)
}

fn tab3_clear_cache_btn_rect() -> RectF {
    RectF::new(958.0 - 122.0, 578.0, 106.0, 28.0)
}

fn tab4_card1_rect() -> RectF {
    RectF::new(190.0, 92.0, 768.0, 152.0)
}

const HOTKEY_PRESET_WIDTHS: [f32; 5] = [102.0, 108.0, 102.0, 98.0, 60.0];

fn tab4_hotkey_preset_rect(idx: usize) -> RectF {
    let mut x = 210.0;
    for &w in HOTKEY_PRESET_WIDTHS.iter().take(idx) {
        x += w + 8.0;
    }
    RectF::new(x, 134.0, HOTKEY_PRESET_WIDTHS[idx], 34.0)
}

fn tab4_hotkey_capture_rect() -> RectF {
    let mut x = 210.0;
    for &w in &HOTKEY_PRESET_WIDTHS {
        x += w + 8.0;
    }
    RectF::new(x, 134.0, 938.0 - x, 34.0)
}

fn tab4_media_space_row_rect() -> RectF {
    RectF::new(192.0, 185.0, 764.0, 57.0)
}

fn tab4_card2_rect() -> RectF {
    RectF::new(190.0, 256.0, 768.0, 356.0)
}

fn tab4_enable_all_rect() -> RectF {
    RectF::new(866.0, 267.0, 74.0, 24.0)
}

fn tab4_type_group_rect(idx: usize) -> RectF {
    let col = (idx % 3) as f32;
    let row = (idx / 3) as f32;
    let cell_w = 236.0;
    let cell_h = 64.0;
    let col_gap = 12.0;
    let row_gap = 10.0;
    RectF::new(
        208.0 + col * (cell_w + col_gap),
        311.0 + row * (cell_h + row_gap),
        cell_w,
        cell_h,
    )
}

fn tab5_seg_track_rect() -> RectF {
    RectF::new(190.0, 92.0, 198.0, 34.0)
}

fn tab5_subtab_rect(sub: ExtSubTab) -> RectF {
    match sub {
        ExtSubTab::Installed => RectF::new(193.0, 95.0, 98.0, 28.0),
        ExtSubTab::Discover => RectF::new(293.0, 95.0, 92.0, 28.0),
    }
}

fn tab5_filter_rect(idx: usize) -> RectF {
    RectF::new(402.0 + idx as f32 * 54.0, 94.0, 48.0, 30.0)
}

fn tab5_refresh_btn_rect() -> RectF {
    RectF::new(704.0, 94.0, 60.0, 30.0)
}

fn tab5_import_btn_rect() -> RectF {
    RectF::new(772.0, 94.0, 96.0, 30.0)
}

fn tab5_folder_btn_rect() -> RectF {
    RectF::new(876.0, 94.0, 82.0, 30.0)
}

fn tab5_trust_banner_rect() -> RectF {
    RectF::new(190.0, 136.0, 768.0, 82.0)
}

fn tab5_trust_approve_rect() -> RectF {
    RectF::new(776.0, 161.0, 100.0, 32.0)
}

fn tab5_trust_cancel_rect() -> RectF {
    RectF::new(884.0, 161.0, 60.0, 32.0)
}

fn tab5_container_rect(has_trust: bool) -> RectF {
    if has_trust {
        RectF::new(190.0, 228.0, 768.0, 386.0)
    } else {
        RectF::new(190.0, 136.0, 768.0, 478.0)
    }
}

fn ext_grid_content_height(count: usize) -> f32 {
    if count == 0 {
        return 0.0;
    }
    let rows = (count + 1) / 2;
    EXT_PAD_Y * 2.0 + rows as f32 * EXT_CARD_H + rows.saturating_sub(1) as f32 * EXT_ROW_GAP
}

fn ext_card_theme_btn_rect(card: RectF) -> RectF {
    RectF::new(card.right() - 146.0, card.y + 73.0, 76.0, 24.0)
}

fn ext_card_plugin_toggle_rect(card: RectF, is_bundle: bool) -> RectF {
    if is_bundle {
        RectF::new(card.x + 12.0, card.y + 75.0, 36.0, 20.0)
    } else {
        RectF::new(card.right() - 110.0, card.y + 75.0, 38.0, 20.0)
    }
}

fn ext_card_uninstall_btn_rect(card: RectF) -> RectF {
    RectF::new(card.right() - 64.0, card.y + 73.0, 52.0, 24.0)
}

fn ext_card_store_btn_rect(card: RectF) -> RectF {
    RectF::new(card.right() - 100.0, card.y + 73.0, 88.0, 24.0)
}

fn tab5_empty_discover_rect(clip: RectF) -> RectF {
    RectF::new(clip.cx() - 134.0, clip.cy() + 34.0, 136.0, 32.0)
}

fn tab5_empty_import_rect(clip: RectF) -> RectF {
    RectF::new(clip.cx() + 12.0, clip.cy() + 34.0, 122.0, 32.0)
}

fn tab5_filter_show_all_rect(clip: RectF) -> RectF {
    RectF::new(clip.cx() - 48.0, clip.cy() + 18.0, 96.0, 30.0)
}

fn tab5_store_retry_rect(clip: RectF) -> RectF {
    RectF::new(clip.cx() - 52.0, clip.cy() + 26.0, 104.0, 30.0)
}

fn compute_layout_geom(ui: &UiSettings) -> LayoutGeom {
    let wf = RectF::new(190.0, 140.0, 768.0, 478.0);
    let wf_topbar = RectF::new(wf.x, wf.y, wf.w, 44.0);
    let wf_body = RectF::new(wf.x, wf_topbar.bottom(), wf.w, wf.h - wf_topbar.h);

    let toc_w = 144.0;
    let (toc_rect, stage) = match ui.toc_side {
        TocSide::Left => (
            RectF::new(wf_body.x, wf_body.y, toc_w, wf_body.h),
            RectF::new(wf_body.x + toc_w, wf_body.y, wf_body.w - toc_w, wf_body.h),
        ),
        TocSide::Right => (
            RectF::new(wf_body.right() - toc_w, wf_body.y, toc_w, wf_body.h),
            RectF::new(wf_body.x, wf_body.y, wf_body.w - toc_w, wf_body.h),
        ),
    };
    let toc_grip = RectF::new(toc_rect.x + 8.0, toc_rect.y + 8.0, toc_rect.w - 16.0, 28.0);

    // Draggable dashed Settings gear button (computed first so TopRight toolbar aligns beside it).
    let settings_btn = match ui.settings_pos {
        SettingsPos::BottomLeft => RectF::new(wf.x + 12.0, wf.bottom() - 42.0, 32.0, 32.0),
        SettingsPos::BottomRight => RectF::new(wf.right() - 44.0, wf.bottom() - 42.0, 32.0, 32.0),
        SettingsPos::TopRight => RectF::new(wf.right() - 134.0, wf.y + 6.0, 32.0, 32.0),
    };

    // Paper card centered cleanly inside the stage (nudged when LeftRail or BottomCenter overlaps).
    let paper_w = 332.0;
    let paper_h = 316.0;
    let left_offset = match ui.toolbar_pos {
        ToolbarPos::LeftRail => if ui.show_labels { 44.0 } else { 26.0 },
        _ => 0.0,
    };
    let top_offset = match ui.toolbar_pos {
        ToolbarPos::BottomCenter => -16.0,
        ToolbarPos::TopLeft | ToolbarPos::TopRight | ToolbarPos::LeftRail => 0.0,
    };
    let paper = RectF::new(
        (stage.x + (stage.w - paper_w) * 0.5 + left_offset).clamp(stage.x + 16.0, stage.right() - paper_w - 16.0),
        (stage.y + (stage.h - paper_h) * 0.5 + top_offset).clamp(stage.y + 18.0, stage.bottom() - paper_h - 18.0),
        paper_w,
        paper_h,
    );

    // Outer toolbar sizing and button slots.
    let in_topbar = matches!(ui.toolbar_pos, ToolbarPos::TopLeft | ToolbarPos::TopRight);
    let pad = if in_topbar { 4.0 } else { 6.0 };
    let gap = if in_topbar { 3.0 } else { 4.0 };
    let is_vertical = ui.toolbar_pos == ToolbarPos::LeftRail;
    let mut outer_slots: Vec<(&'static str, RectF)> = Vec::with_capacity(ui.toolbar_outer.len());

    let (toolbar_box, toolbar_grip, more_btn) = if !is_vertical {
        let btn_w = if ui.show_labels {
            if in_topbar { 64.0 } else { 68.0 }
        } else if in_topbar {
            28.0
        } else {
            32.0
        };
        let btn_h = if in_topbar { 26.0 } else { 28.0 };
        let grip_w = if in_topbar { 16.0 } else { 18.0 };
        let more_w = if in_topbar { 30.0 } else { 34.0 };
        let n = ui.toolbar_outer.len();
        let inner_w = grip_w
            + gap
            + if n > 0 { n as f32 * btn_w + (n - 1) as f32 * gap + gap } else { 0.0 }
            + more_w;
        let bar_w = inner_w + pad * 2.0;
        let bar_h = btn_h + pad * 2.0;
        let (bx, by) = match ui.toolbar_pos {
            ToolbarPos::TopLeft => (
                wf_topbar.x + 8.0,
                wf_topbar.y + (wf_topbar.h - bar_h) * 0.5,
            ),
            ToolbarPos::TopRight => {
                let right_anchor = if ui.settings_pos == SettingsPos::TopRight {
                    settings_btn.x - 10.0
                } else {
                    wf_topbar.right() - 104.0
                };
                (
                    (right_anchor - bar_w).max(wf_topbar.x + 150.0),
                    wf_topbar.y + (wf_topbar.h - bar_h) * 0.5,
                )
            }
            ToolbarPos::BottomCenter => (stage.x + (stage.w - bar_w) * 0.5, stage.bottom() - bar_h - 14.0),
            ToolbarPos::LeftRail => unreachable!(),
        };
        let box_r = RectF::new(bx, by, bar_w, bar_h);
        let grip_r = RectF::new(bx + pad, by + pad, grip_w, btn_h);
        let mut cursor_x = grip_r.right() + gap;
        for raw in &ui.toolbar_outer {
            if let Some(id) = canonical_id(raw) {
                outer_slots.push((id, RectF::new(cursor_x, by + pad, btn_w, btn_h)));
                cursor_x += btn_w + gap;
            }
        }
        let more_r = RectF::new(cursor_x, by + pad, more_w, btn_h);
        (box_r, grip_r, more_r)
    } else {
        let btn_w = if ui.show_labels { 74.0 } else { 32.0 };
        let btn_h = 28.0;
        let grip_h = 18.0;
        let more_h = 28.0;
        let n = ui.toolbar_outer.len();
        let inner_h = grip_h
            + gap
            + if n > 0 { n as f32 * btn_h + (n - 1) as f32 * gap + gap } else { 0.0 }
            + more_h;
        let bar_w = btn_w + pad * 2.0;
        let bar_h = inner_h + pad * 2.0;
        let bx = stage.x + 12.0;
        let by = stage.y + 12.0;
        let box_r = RectF::new(bx, by, bar_w, bar_h);
        let grip_r = RectF::new(bx + pad, by + pad, btn_w, grip_h);
        let mut cursor_y = grip_r.bottom() + gap;
        for raw in &ui.toolbar_outer {
            if let Some(id) = canonical_id(raw) {
                outer_slots.push((id, RectF::new(bx + pad, cursor_y, btn_w, btn_h)));
                cursor_y += btn_h + gap;
            }
        }
        let more_r = RectF::new(bx + pad, cursor_y, btn_w, more_h);
        (box_r, grip_r, more_r)
    };

    // Always-expanded `···` Overflow Menu anchored dynamically right beside `more_btn`.
    let menu_w = 146.0;
    let menu_header_h = 24.0;
    let item_h = 28.0;
    let item_gap = 3.0;
    let menu_pad = 6.0;
    let n_over = ui.toolbar_overflow.len();
    let list_h = if n_over > 0 {
        n_over as f32 * item_h + (n_over - 1) as f32 * item_gap
    } else {
        36.0
    };
    let menu_h = menu_header_h + list_h + menu_pad * 2.0;

    let (mx, my) = match ui.toolbar_pos {
        ToolbarPos::TopLeft => (
            more_btn.x.clamp(wf.x + 10.0, wf.right() - menu_w - 10.0),
            (wf_topbar.bottom() + 8.0).min(stage.bottom() - menu_h - 10.0),
        ),
        ToolbarPos::TopRight => (
            (more_btn.right() - menu_w).clamp(wf.x + 10.0, wf.right() - menu_w - 10.0),
            (wf_topbar.bottom() + 8.0).min(stage.bottom() - menu_h - 10.0),
        ),
        ToolbarPos::LeftRail => (
            (more_btn.right() + 8.0).min(stage.right() - menu_w - 10.0),
            (more_btn.bottom() - menu_h).clamp(stage.y + 10.0, stage.bottom() - menu_h - 10.0),
        ),
        ToolbarPos::BottomCenter => (
            (more_btn.right() - menu_w).clamp(stage.x + 10.0, stage.right() - menu_w - 10.0),
            (more_btn.y - menu_h - 6.0).max(stage.y + 10.0),
        ),
    };
    let overflow_box = RectF::new(mx, my, menu_w, menu_h);
    let mut overflow_slots = Vec::with_capacity(n_over);
    let mut oy = overflow_box.y + menu_header_h + menu_pad * 0.5;
    for raw in &ui.toolbar_overflow {
        if let Some(id) = canonical_id(raw) {
            overflow_slots.push((id, RectF::new(overflow_box.x + menu_pad, oy, menu_w - menu_pad * 2.0, item_h)));
            oy += item_h + item_gap;
        }
    }

    LayoutGeom {
        wireframe: wf,
        wf_topbar,
        wf_body,
        toc_rect,
        toc_grip,
        stage,
        paper,
        toolbar_box,
        toolbar_grip,
        more_btn,
        overflow_box,
        settings_btn,
        outer_slots,
        overflow_slots,
    }
}

/// Drop zone rectangles for Toolbar magnetic region drag.
fn toolbar_drop_zones(wf_topbar: RectF, stage: RectF) -> [(ToolbarPos, RectF, &'static str); 4] {
    [
        (ToolbarPos::TopLeft, RectF::new(wf_topbar.x + 6.0, wf_topbar.y + 4.0, 214.0, wf_topbar.h - 8.0), "停靠左上方"),
        (ToolbarPos::TopRight, RectF::new(wf_topbar.right() - 352.0, wf_topbar.y + 4.0, 210.0, wf_topbar.h - 8.0), "停靠右上方"),
        (ToolbarPos::LeftRail, RectF::new(stage.x + 12.0, stage.y + 18.0, 74.0, 290.0), "左竖排"),
        (
            ToolbarPos::BottomCenter,
            RectF::new(stage.x + (stage.w - 260.0) * 0.5, stage.bottom() - 56.0, 260.0, 44.0),
            "底部居中悬浮",
        ),
    ]
}

/// Drop zone rectangles for Outline Sidebar magnetic region drag.
fn toc_drop_zones(wf_body: RectF) -> [(TocSide, RectF, &'static str); 2] {
    [
        (TocSide::Left, RectF::new(wf_body.x + 8.0, wf_body.y + 8.0, 136.0, wf_body.h - 16.0), "大纲放左侧"),
        (TocSide::Right, RectF::new(wf_body.right() - 144.0, wf_body.y + 8.0, 136.0, wf_body.h - 16.0), "大纲放右侧"),
    ]
}

/// Drop zone rectangles for Settings Gear magnetic region drag.
fn settings_drop_zones(wf: RectF) -> [(SettingsPos, RectF, &'static str); 3] {
    [
        (SettingsPos::BottomLeft, RectF::new(wf.x + 10.0, wf.bottom() - 48.0, 96.0, 38.0), "左下角"),
        (SettingsPos::BottomRight, RectF::new(wf.right() - 106.0, wf.bottom() - 48.0, 96.0, 38.0), "右下角"),
        (SettingsPos::TopRight, RectF::new(wf.right() - 202.0, wf.y + 4.0, 100.0, 36.0), "顶栏右侧"),
    ]
}

// ---------------------------------------------------------------------------------------------
// Drawing Primitives

fn s_px(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

fn draw_text_with_family(
    frame: &mut Frame,
    r: RectF,
    scale: f32,
    text: &str,
    size_pt: f32,
    family: Family,
    color: Color,
    bold: bool,
    align: Align,
) {
    let style = TextStyle {
        size: (size_pt * scale).round().max(10.0) as i32,
        family,
        bold,
        color,
        align,
        ..TextStyle::default()
    };
    let pr = r.to_px(scale);
    // Vertically center text inside `pr` using approximate cap/line height.
    let line_h = (size_pt * 1.25 * scale).round() as i32;
    let ty = pr.y + ((pr.h - line_h) / 2).max(0);
    frame.text(Rect::new(pr.x, ty, pr.w, pr.h.max(line_h)), text, style);
}

fn draw_text(
    frame: &mut Frame,
    r: RectF,
    scale: f32,
    text: &str,
    size_pt: f32,
    color: Color,
    bold: bool,
    align: Align,
) {
    draw_text_with_family(frame, r, scale, text, size_pt, Family::Sans, color, bold, align);
}

fn draw_mono_text(
    frame: &mut Frame,
    r: RectF,
    scale: f32,
    text: &str,
    size_pt: f32,
    color: Color,
    bold: bool,
    align: Align,
) {
    draw_text_with_family(frame, r, scale, text, size_pt, Family::Mono, color, bold, align);
}

fn draw_step_btn(
    frame: &mut Frame,
    r: RectF,
    scale: f32,
    plus: bool,
    hovered: bool,
    disabled: bool,
    ui: &UiColors,
) {
    let fill = if disabled {
        ui.surface
    } else if hovered {
        ui.surface_hover
    } else {
        ui.win_bg
    };
    let border = if !disabled && hovered {
        (ui.accent, 1.1, Dash::Solid)
    } else {
        (ui.border_strong, 1.0, Dash::Solid)
    };
    draw_rbox(frame, r, scale, 6.0, Some(fill), Some(border));

    let pr = r.to_px(scale);
    let cx = pr.w as f32 * 0.5;
    let cy = pr.h as f32 * 0.5;
    let arm = 4.0 * scale;
    let mut segs = vec![Seg::Move(cx - arm, cy), Seg::Line(cx + arm, cy)];
    if plus {
        segs.push(Seg::Move(cx, cy - arm));
        segs.push(Seg::Line(cx, cy + arm));
    }
    let stroke_col = if disabled {
        ui.border_strong
    } else if hovered {
        ui.accent
    } else {
        ui.text_2
    };
    frame.shape(
        pr,
        Arc::new(Vector {
            segs,
            fill: None,
            pen: Some(Pen { color: stroke_col, width: (1.5 * scale).max(1.2), dash: Dash::Solid }),
        }),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_slider(
    frame: &mut Frame,
    track: RectF,
    scale: f32,
    val: i32,
    min: i32,
    max: i32,
    hot: bool,
    dragging: bool,
    disabled: bool,
    ui: &UiColors,
) {
    let cy = track.cy();
    let thumb_x = slider_thumb_x(val, track, min, max);
    let track_bg = if disabled {
        mix(ui.surface, ui.border_strong, 0.45)
    } else {
        ui.border_strong
    };
    let fill_col = if disabled {
        mix(ui.surface, ui.accent, 0.35)
    } else {
        ui.accent
    };
    draw_rbox(frame, track, scale, track.h * 0.5, Some(track_bg), None);
    let filled_w = thumb_x - track.x;
    if filled_w >= 2.0 {
        draw_rbox(
            frame,
            RectF::new(track.x, track.y, filled_w, track.h),
            scale,
            track.h * 0.5,
            Some(fill_col),
            None,
        );
    }
    if !disabled && (hot || dragging) {
        let halo_r = if dragging { 11.5 } else { 10.0 };
        let halo_col = mix(ui.bar_bg, ui.accent, if dragging { 0.22 } else { 0.14 });
        draw_circle(frame, thumb_x, cy, halo_r, scale, halo_col);
    }
    let r = if !disabled && dragging { 7.5 } else { 7.0 };
    let thumb_bg = if disabled { ui.surface } else { ui.win_bg };
    draw_rbox(
        frame,
        RectF::new(thumb_x - r, cy - r, r * 2.0, r * 2.0),
        scale,
        r,
        Some(thumb_bg),
        Some((fill_col, 2.2, Dash::Solid)),
    );
}

fn draw_rbox(
    frame: &mut Frame,
    r: RectF,
    scale: f32,
    radius: f32,
    fill: Option<Color>,
    border: Option<(Color, f32, Dash)>,
) {
    let border = border.map(|(c, w, d)| (c, (w * scale).max(1.0), d));
    rounded_box(frame, r.to_px(scale), radius * scale, fill, border);
}

fn draw_circle(frame: &mut Frame, cx: f32, cy: f32, radius: f32, scale: f32, fill: Color) {
    let d = radius * 2.0;
    let r = RectF::new(cx - radius, cy - radius, d, d);
    draw_rbox(frame, r, scale, radius, Some(fill), None);
}

fn draw_toggle_state(
    frame: &mut Frame,
    r: RectF,
    scale: f32,
    state: GroupState,
    locked: bool,
    ui: &UiColors,
) {
    let off_track = if locked {
        mix(ui.surface, ui.border_strong, 0.45)
    } else {
        ui.border_strong
    };
    let on_track = if locked {
        mix(ui.surface, ui.accent, 0.35)
    } else {
        ui.accent
    };
    match state {
        GroupState::AllOn => {
            draw_rbox(frame, r, scale, r.h * 0.5, Some(on_track), None);
        }
        GroupState::AllOff => {
            draw_rbox(frame, r, scale, r.h * 0.5, Some(off_track), None);
        }
        GroupState::Partial => {
            draw_rbox(frame, r, scale, r.h * 0.5, Some(off_track), None);
            let half_w = (r.w * 0.56).max(r.h);
            draw_rbox(
                frame,
                RectF::new(r.x, r.y, half_w, r.h),
                scale,
                r.h * 0.5,
                Some(on_track),
                None,
            );
        }
    }
    let knob_d = r.h - 4.0;
    let knob_x = match state {
        GroupState::AllOn => r.right() - knob_d - 2.0,
        GroupState::Partial => r.cx() - knob_d * 0.5,
        GroupState::AllOff => r.x + 2.0,
    };
    let knob_color = if locked {
        mix(ui.win_bg, ui.border_strong, 0.38)
    } else if state == GroupState::AllOff {
        Color::WHITE
    } else {
        ui.accent_fg
    };
    let knob_border = if state == GroupState::Partial {
        Some((on_track, 1.1, Dash::Solid))
    } else {
        None
    };
    draw_rbox(
        frame,
        RectF::new(knob_x, r.y + 2.0, knob_d, knob_d),
        scale,
        knob_d * 0.5,
        Some(knob_color),
        knob_border,
    );
}

fn draw_lock_badge(frame: &mut Frame, r: RectF, scale: f32, text: &str, ui: &UiColors) {
    draw_rbox(
        frame,
        r,
        scale,
        r.h * 0.5,
        Some(ui.surface),
        Some((ui.border_strong, 1.0, Dash::Solid)),
    );
    draw_text(frame, r, scale, text, 9.6, ui.text_muted, false, Align::Center);
}

fn draw_mini_dock_icon(frame: &mut Frame, r: RectF, scale: f32, pos: ToolbarPos, active: bool, ui: &UiColors) {
    let bg = if active { ui.win_bg } else { ui.surface };
    let stroke = if active { ui.accent } else { ui.text_muted };
    draw_rbox(frame, r, scale, 3.0, Some(bg), Some((stroke, 1.0, Dash::Solid)));
    let bar = match pos {
        ToolbarPos::TopLeft => RectF::new(r.x + 2.5, r.y + 2.5, r.w * 0.52, 3.2),
        ToolbarPos::TopRight => RectF::new(r.right() - r.w * 0.52 - 2.5, r.y + 2.5, r.w * 0.52, 3.2),
        ToolbarPos::LeftRail => RectF::new(r.x + 2.5, r.y + 2.5, 3.4, r.h - 5.0),
        ToolbarPos::BottomCenter => RectF::new(r.x + r.w * 0.22, r.bottom() - 5.7, r.w * 0.56, 3.2),
    };
    let bar_color = if active { ui.accent } else { ui.text_2 };
    draw_rbox(frame, bar, scale, 1.5, Some(bar_color), None);
}

fn draw_checkmark(frame: &mut Frame, r: RectF, scale: f32, color: Color) {
    let pr = r.to_px(scale);
    let w = pr.w as f32;
    let h = pr.h as f32;
    let segs = vec![
        Seg::Move(w * 0.24, h * 0.52),
        Seg::Line(w * 0.43, h * 0.72),
        Seg::Line(w * 0.78, h * 0.30),
    ];
    let vec = Vector {
        segs,
        fill: None,
        pen: Some(Pen { color, width: (1.6 * scale).max(1.2), dash: Dash::Solid }),
    };
    frame.shape(pr, Arc::new(vec));
}

fn draw_keyboard_icon(frame: &mut Frame, r: RectF, scale: f32, color: Color) {
    let body = RectF::new(r.x + 1.0, r.y + 3.2, r.w - 2.0, r.h - 6.4);
    draw_rbox(frame, body, scale, 2.2, None, Some((color, 1.35, Dash::Solid)));

    let pr = r.to_px(scale);
    let side = pr.w.min(pr.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (pr.w as f32 - side) * 0.5;
    let oy = (pr.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let segs = vec![
        Seg::Move(px(4.5), py(7.2)),
        Seg::Line(px(6.1), py(7.2)),
        Seg::Move(px(8.2), py(7.2)),
        Seg::Line(px(9.8), py(7.2)),
        Seg::Move(px(11.9), py(7.2)),
        Seg::Line(px(13.5), py(7.2)),
        Seg::Move(px(5.4), py(10.8)),
        Seg::Line(px(12.6), py(10.8)),
    ];
    frame.shape(
        pr,
        Arc::new(Vector {
            segs,
            fill: None,
            pen: Some(Pen { color, width: (1.35 * scale).max(1.1), dash: Dash::Solid }),
        }),
    );
}

/// Crisp 4-block extensions grid vector icon matching the 1.35px stroke style of the nav icons.
fn draw_extensions_icon(frame: &mut Frame, r: RectF, scale: f32, color: Color) {
    let tile = (r.w * 0.35).clamp(4.5, 6.2);
    let rad = 1.4;
    let pen = Some((color, 1.35, Dash::Solid));
    draw_rbox(frame, RectF::new(r.x + 1.5, r.y + 2.2, tile, tile), scale, rad, None, pen);
    draw_rbox(frame, RectF::new(r.x + 1.5, r.bottom() - tile - 1.5, tile, tile), scale, rad, None, pen);
    draw_rbox(
        frame,
        RectF::new(r.right() - tile - 2.0, r.bottom() - tile - 1.5, tile, tile),
        scale,
        rad,
        None,
        pen,
    );
    // Top-right tile subtly offset outward to suggest modular add-ons / plugins.
    draw_rbox(frame, RectF::new(r.right() - tile - 1.0, r.y + 1.2, tile, tile), scale, rad, None, pen);
}

/// Clean vector drop-zone icon for the Extensions empty state.
fn draw_drop_zone_icon(frame: &mut Frame, r: RectF, scale: f32, color: Color) {
    draw_rbox(frame, r, scale, 10.0, None, Some((color, 1.4, Dash::Dash)));
    let pr = r.to_px(scale);
    let cx = pr.w as f32 * 0.5;
    let cy = pr.h as f32 * 0.5;
    let arm = 7.5 * scale;
    let segs = vec![
        Seg::Move(cx, cy - arm),
        Seg::Line(cx, cy + arm * 0.7),
        Seg::Move(cx - arm * 0.65, cy + arm * 0.1),
        Seg::Line(cx, cy + arm * 0.75),
        Seg::Line(cx + arm * 0.65, cy + arm * 0.1),
    ];
    frame.shape(
        pr,
        Arc::new(Vector {
            segs,
            fill: None,
            pen: Some(Pen { color, width: (1.6 * scale).max(1.2), dash: Dash::Solid }),
        }),
    );
}

/// Top half-rounded fill strip (`y..y+h`, flat bottom) used to frame the clipped Tab 5 card viewport.
fn draw_top_rounded_cap(frame: &mut Frame, rect_px: Rect, radius_px: f32, fill: Color) {
    if rect_px.w <= 0 || rect_px.h <= 0 {
        return;
    }
    let w = rect_px.w as f32;
    let h = rect_px.h as f32;
    let r = radius_px.min(w * 0.5).min(h);
    let k = r * 0.552_284_8;
    let segs = vec![
        Seg::Move(0.0, h),
        Seg::Line(0.0, r),
        Seg::Cubic([0.0, r - k, r - k, 0.0, r, 0.0]),
        Seg::Line(w - r, 0.0),
        Seg::Cubic([w - r + k, 0.0, w, r - k, w, r]),
        Seg::Line(w, h),
        Seg::Close,
    ];
    frame.shape(rect_px, Arc::new(Vector { segs, fill: Some(Brush::Solid(fill)), pen: None }));
}

/// Bottom half-rounded fill strip (`y..y+h`, flat top) used to frame the clipped Tab 5 card viewport.
fn draw_bottom_rounded_cap(frame: &mut Frame, rect_px: Rect, radius_px: f32, fill: Color) {
    if rect_px.w <= 0 || rect_px.h <= 0 {
        return;
    }
    let w = rect_px.w as f32;
    let h = rect_px.h as f32;
    let r = radius_px.min(w * 0.5).min(h);
    let k = r * 0.552_284_8;
    let segs = vec![
        Seg::Move(0.0, 0.0),
        Seg::Line(w, 0.0),
        Seg::Line(w, h - r),
        Seg::Cubic([w, h - r + k, w - r + k, h, w - r, h]),
        Seg::Line(r, h),
        Seg::Cubic([r - k, h, 0.0, h - r + k, 0.0, h - r]),
        Seg::Close,
    ];
    frame.shape(rect_px, Arc::new(Vector { segs, fill: Some(Brush::Solid(fill)), pen: None }));
}

// ---------------------------------------------------------------------------------------------
// Frame Builder

impl Customizer {
    fn build_frame(&self, client_w: i32, client_h: i32) -> Frame {
        let now = Instant::now();
        let ui = self.ui_colors();
        let sc = self.scale;
        let mut frame = Frame::new(
            ui.win_bg,
            Size { width: client_w, height: client_h },
            Steps { line_x: 1, line_y: 1, page_y: 1, wheel_y: 1 },
        );

        self.paint_topbar(&mut frame, &ui, sc);
        self.paint_nav(&mut frame, &ui, sc);
        self.paint_footer(&mut frame, &ui, sc);

        match self.tab {
            Tab::Layout => self.paint_tab_layout(&mut frame, &ui, sc, now),
            Tab::Appearance => self.paint_tab_appearance(&mut frame, &ui, sc),
            Tab::Preview => self.paint_tab_preview(&mut frame, &ui, sc),
            Tab::HotkeysAndFormats => self.paint_tab_hotkeys_formats(&mut frame, &ui, sc),
            Tab::Extensions => {}
        }

        self.paint_window_overlays(&mut frame, client_w, client_h, &ui, sc, now);
        frame
    }

    /// Composite builder for Tab 5 (`扩展中心`): renders the clipped scrollable card viewport
    /// into `doc_frame` (`doc_rect`) and outer chrome + rounded caps + scrollbar + overlays into
    /// `chrome_frame` for hardware-clipped, tear-free rendering via `paint_composite`.
    fn build_ext_composite(&self, client_w: i32, client_h: i32) -> (Color, Frame, Rect, Frame) {
        let now = Instant::now();
        let ui = self.ui_colors();
        let sc = self.scale;

        let container = self.ext_container_rect();
        let c_px = container.to_px(sc);
        let cap_px = (EXT_CAP_H * sc).round().max(1.0) as i32;
        let doc_rect = Rect::new(
            c_px.x,
            c_px.y + cap_px,
            c_px.w.max(1),
            (c_px.h - cap_px * 2).max(1),
        );

        let doc_frame = self.build_ext_list_frame(&ui, sc, doc_rect.w, doc_rect.h);

        let mut chrome = Frame::new(
            ui.win_bg,
            Size { width: client_w, height: client_h },
            Steps { line_x: 1, line_y: 1, page_y: 1, wheel_y: 1 },
        );
        self.paint_topbar(&mut chrome, &ui, sc);
        self.paint_nav(&mut chrome, &ui, sc);
        self.paint_footer(&mut chrome, &ui, sc);
        self.paint_tab_extensions_chrome(&mut chrome, c_px, cap_px, &ui, sc);
        self.paint_window_overlays(&mut chrome, client_w, client_h, &ui, sc, now);

        (ui.win_bg, doc_frame, doc_rect, chrome)
    }

    fn paint_window_overlays(
        &self,
        frame: &mut Frame,
        client_w: i32,
        client_h: i32,
        ui: &UiColors,
        sc: f32,
        now: Instant,
    ) {
        // Crisp 1px outer border around entire borderless window.
        let outer = Rect::new(0, 0, client_w, client_h);
        rounded_box(frame, outer, 0.0, None, Some((ui.border_strong, 1.0, Dash::Solid)));

        // Centered themed About & GPL-3.0 §5(d) disclosure modal overlay.
        if self.show_about && !self.confirm_close {
            self.paint_about_modal(frame, outer, ui, sc);
        }

        // Centered themed draft-loss confirmation modal overlay on Esc / × when dirty.
        if self.confirm_close {
            self.paint_confirm_modal(frame, outer, ui, sc);
        }

        // Floating toast overlay if active (drawn above modals so file/save errors remain visible).
        if let Some(toast) = &self.toast {
            if now < toast.until {
                let text_style = TextStyle::sized((12.0 * sc).round() as i32);
                let tw = (self.gdi.text_width(&toast.text, &text_style) as f32 / sc).clamp(180.0, 560.0);
                let pill_w = tw + 30.0;
                let pill_h = 30.0;
                let tr = RectF::new(
                    190.0 + (768.0 - pill_w) * 0.5,
                    LOGICAL_H - FOOTER_H - pill_h - 14.0,
                    pill_w,
                    pill_h,
                );
                draw_rbox(frame, tr, sc, 15.0, Some(ui.tip_bg), None);
                draw_text(frame, tr, sc, &toast.text, 12.0, ui.tip_text, false, Align::Center);
            }
        }
    }

    fn paint_about_modal(&self, frame: &mut Frame, outer: Rect, ui: &UiColors, sc: f32) {
        let scrim_a: u8 = if ui.dark { 0x84 } else { 0x52 };
        frame.items.push(Item::Bitmap {
            rect: outer,
            bitmap: Arc::new(Bitmap {
                alpha: true,
                width: 1,
                height: 1,
                bgrx: vec![0, 0, 0, scrim_a],
            }),
        });

        let card = about_modal_rect();
        draw_rbox(
            frame,
            RectF::new(card.x + 2.0, card.y + 6.0, card.w, card.h),
            sc,
            12.0,
            Some(ui.paper_shadow),
            None,
        );
        draw_rbox(
            frame,
            card,
            sc,
            12.0,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.2, Dash::Solid)),
        );

        draw_text(
            frame,
            RectF::new(card.x + 24.0, card.y + 20.0, 260.0, 26.0),
            sc,
            "关于与开源许可",
            15.5,
            ui.text,
            true,
            Align::Left,
        );
        let gpl_badge = RectF::new(card.right() - 134.0, card.y + 22.0, 110.0, 22.0);
        draw_rbox(frame, gpl_badge, sc, 11.0, Some(ui.accent_soft), None);
        draw_text(frame, gpl_badge, sc, "GPL-3.0-or-later", 10.6, ui.accent, true, Align::Center);

        let version_line = format!(
            "QView v{} — 基于 DavidMoffatt-web/qlite (v0.3.0) 修改开发（2026-12）",
            qlite::update::CURRENT
        );
        draw_text(
            frame,
            RectF::new(card.x + 24.0, card.y + 54.0, card.w - 48.0, 22.0),
            sc,
            &version_line,
            12.0,
            ui.text,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(card.x + 24.0, card.y + 78.0, card.w - 48.0, 20.0),
            sc,
            "轻量级 Windows 空格极速预览工具 · 遵循 GNU GPL v3.0 或更高版本开源协议",
            11.0,
            ui.text_muted,
            false,
            Align::Left,
        );

        let info_box = RectF::new(card.x + 24.0, card.y + 108.0, card.w - 48.0, 88.0);
        draw_rbox(
            frame,
            info_box,
            sc,
            8.0,
            Some(ui.stage_bg),
            Some((ui.border, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            RectF::new(info_box.x + 14.0, info_box.y + 10.0, info_box.w - 28.0, 20.0),
            sc,
            "开源协议：GNU GPL v3.0 or later",
            11.8,
            ui.text,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(info_box.x + 14.0, info_box.y + 34.0, info_box.w - 28.0, 20.0),
            sc,
            "本软件按「现状」免费提供，不附带任何明示或默示担保 / NO WARRANTY",
            11.2,
            ui.text_2,
            false,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(info_box.x + 14.0, info_box.y + 58.0, info_box.w - 28.0, 20.0),
            sc,
            "保留上游版权及修改声明，完整条款与第三方组件许可请查看随附文件。",
            10.6,
            ui.text_muted,
            false,
            Align::Left,
        );

        frame.fill(
            RectF::new(card.x + 20.0, card.bottom() - 68.0, card.w - 40.0, 1.0).to_px(sc),
            ui.border,
        );

        let lic_r = about_license_rect();
        let lic_hot = self.hover == Some(HoverTarget::AboutLicense);
        draw_rbox(
            frame,
            lic_r,
            sc,
            7.0,
            Some(if lic_hot { ui.surface_hover } else { ui.surface }),
            Some((if lic_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            lic_r,
            sc,
            "查看 LICENSE.txt",
            11.8,
            if lic_hot { ui.accent } else { ui.text },
            lic_hot,
            Align::Center,
        );

        let not_r = about_notices_rect();
        let not_hot = self.hover == Some(HoverTarget::AboutNotices);
        draw_rbox(
            frame,
            not_r,
            sc,
            7.0,
            Some(if not_hot { ui.surface_hover } else { ui.surface }),
            Some((if not_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            not_r,
            sc,
            "查看第三方声明",
            11.8,
            if not_hot { ui.accent } else { ui.text },
            not_hot,
            Align::Center,
        );

        let close_r = about_close_rect();
        let close_hot = self.hover == Some(HoverTarget::AboutClose);
        let close_bg = if close_hot {
            mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.12)
        } else {
            ui.accent
        };
        draw_rbox(frame, close_r, sc, 7.0, Some(close_bg), None);
        draw_text(frame, close_r, sc, "关闭", 12.2, ui.accent_fg, true, Align::Center);
    }

    fn paint_confirm_modal(&self, frame: &mut Frame, outer: Rect, ui: &UiColors, sc: f32) {
        let scrim_a: u8 = if ui.dark { 0x84 } else { 0x52 };
        frame.items.push(Item::Bitmap {
            rect: outer,
            bitmap: Arc::new(Bitmap {
                alpha: true,
                width: 1,
                height: 1,
                bgrx: vec![0, 0, 0, scrim_a],
            }),
        });

        let card = modal_card_rect();
        draw_rbox(
            frame,
            RectF::new(card.x + 2.0, card.y + 6.0, card.w, card.h),
            sc,
            12.0,
            Some(ui.paper_shadow),
            None,
        );
        draw_rbox(
            frame,
            card,
            sc,
            12.0,
            Some(ui.popover_bg),
            Some((ui.border_strong, 1.2, Dash::Solid)),
        );

        draw_text(
            frame,
            RectF::new(card.x + 24.0, card.y + 24.0, card.w - 48.0, 26.0),
            sc,
            "有未保存的更改",
            15.0,
            ui.text,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(card.x + 24.0, card.y + 56.0, card.w - 48.0, 24.0),
            sc,
            "关闭前是否保存当前布局与偏好设置？",
            12.5,
            ui.text_2,
            false,
            Align::Left,
        );
        frame.fill(
            RectF::new(card.x + 20.0, card.y + 104.0, card.w - 40.0, 1.0).to_px(sc),
            ui.border,
        );

        // Button 1: Secondary "继续编辑"
        let cancel_r = modal_cancel_rect();
        let cancel_hot = self.hover == Some(HoverTarget::ModalCancel);
        draw_rbox(
            frame,
            cancel_r,
            sc,
            7.0,
            Some(if cancel_hot { ui.surface_hover } else { ui.surface }),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );
        draw_text(frame, cancel_r, sc, "继续编辑", 12.2, ui.text, false, Align::Center);

        // Button 2: Danger/Subtle "放弃更改"
        let discard_r = modal_discard_rect();
        let discard_hot = self.hover == Some(HoverTarget::ModalDiscard);
        let danger_fg = if discard_hot {
            Color::WHITE
        } else if ui.dark {
            Color::hex(0xF87171)
        } else {
            Color::hex(0xC62828)
        };
        let discard_bg = if discard_hot {
            ui.danger_hover
        } else {
            mix(ui.popover_bg, ui.danger_hover, if ui.dark { 0.14 } else { 0.08 })
        };
        let discard_border = if discard_hot {
            ui.danger_hover
        } else {
            mix(ui.border_strong, ui.danger_hover, 0.35)
        };
        draw_rbox(
            frame,
            discard_r,
            sc,
            7.0,
            Some(discard_bg),
            Some((discard_border, 1.0, Dash::Solid)),
        );
        draw_text(frame, discard_r, sc, "放弃更改", 12.2, danger_fg, discard_hot, Align::Center);

        // Button 3: Primary Accent "保存并关闭"
        let save_r = modal_save_rect();
        let save_hot = self.hover == Some(HoverTarget::ModalSaveClose);
        let save_bg = if save_hot {
            mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.12)
        } else {
            ui.accent
        };
        draw_rbox(frame, save_r, sc, 7.0, Some(save_bg), None);
        draw_text(frame, save_r, sc, "保存并关闭", 12.4, ui.accent_fg, true, Align::Center);
    }

    fn paint_topbar(&self, frame: &mut Frame, ui: &UiColors, sc: f32) {
        let bar = RectF::new(0.0, 0.0, LOGICAL_W, TOPBAR_H);
        frame.fill(bar.to_px(sc), ui.bar_bg);
        frame.fill(RectF::new(0.0, TOPBAR_H - 1.0, LOGICAL_W, 1.0).to_px(sc), ui.border);

        // Gear icon + Title.
        ui_icons::draw(frame, RectF::new(16.0, 13.0, 18.0, 18.0).to_px(sc), UiIcon::Gear, ui.accent, 1.4 * sc);
        draw_text(
            frame,
            RectF::new(40.0, 0.0, 210.0, TOPBAR_H),
            sc,
            "QView 设置与自定义布局",
            14.0,
            ui.text,
            true,
            Align::Left,
        );

        // Draft mode pill badge.
        let dirty = self.is_dirty();
        let pill_bg = if dirty {
            if ui.dark { Color::hex(0x3B2E14) } else { Color::hex(0xFEF3C7) }
        } else {
            ui.surface
        };
        let pill_fg = if dirty {
            if ui.dark { Color::hex(0xF59E0B) } else { Color::hex(0xB45309) }
        } else {
            ui.text_muted
        };
        let badge = RectF::new(220.0, 11.0, 138.0, 22.0);
        draw_rbox(frame, badge, sc, 11.0, Some(pill_bg), None);
        draw_text(frame, badge, sc, "草稿模式 · 保存后生效", 11.0, pill_fg, false, Align::Center);

        // Minimize & Close buttons.
        let min_r = topbar_min_rect();
        if self.hover == Some(HoverTarget::Minimize) {
            draw_rbox(frame, min_r, sc, 6.0, Some(ui.surface_hover), None);
        }
        ui_icons::draw(
            frame,
            RectF::new(min_r.cx() - 7.0, min_r.cy() - 7.0, 14.0, 14.0).to_px(sc),
            UiIcon::Minimize,
            ui.text_2,
            1.3 * sc,
        );

        let close_r = topbar_close_rect();
        let close_hot = self.hover == Some(HoverTarget::Close);
        if close_hot {
            draw_rbox(frame, close_r, sc, 6.0, Some(ui.danger_hover), None);
        }
        ui_icons::draw(
            frame,
            RectF::new(close_r.cx() - 7.0, close_r.cy() - 7.0, 14.0, 14.0).to_px(sc),
            UiIcon::Close,
            if close_hot { Color::WHITE } else { ui.text_2 },
            1.3 * sc,
        );
    }

    fn paint_nav(&self, frame: &mut Frame, ui: &UiColors, sc: f32) {
        let nav = RectF::new(0.0, TOPBAR_H, NAV_W, LOGICAL_H - TOPBAR_H - FOOTER_H);
        frame.fill(nav.to_px(sc), ui.toc_bg);
        frame.fill(RectF::new(NAV_W - 1.0, TOPBAR_H, 1.0, nav.h).to_px(sc), ui.border);

        let tabs = [
            (Tab::Layout, Some(UiIcon::Layout), "自定义布局"),
            (Tab::Appearance, Some(UiIcon::Theme), "外观与尺寸"),
            (Tab::Preview, Some(UiIcon::DocMode), "预览与格式"),
            (Tab::HotkeysAndFormats, None, "热键与格式"),
            (Tab::Extensions, None, "扩展中心"),
        ];
        for (i, (tab, icon, label)) in tabs.into_iter().enumerate() {
            let r = nav_tab_rect(i);
            let active = self.tab == tab;
            let hovered = self.hover == Some(HoverTarget::NavTab(tab));
            if active {
                draw_rbox(frame, r, sc, 8.0, Some(ui.accent_soft), None);
                draw_rbox(
                    frame,
                    RectF::new(r.x, r.y + 8.0, 3.0, r.h - 16.0),
                    sc,
                    1.5,
                    Some(ui.accent),
                    None,
                );
            } else if hovered {
                draw_rbox(frame, r, sc, 8.0, Some(ui.surface_hover), None);
            }
            let fg = if active { ui.text } else { ui.text_2 };
            let ic = if active { ui.accent } else { ui.text_muted };
            let icon_r = RectF::new(r.x + 12.0, r.cy() - 8.5, 17.0, 17.0);
            match (tab, icon) {
                (_, Some(kind)) => ui_icons::draw(frame, icon_r.to_px(sc), kind, ic, 1.35 * sc),
                (Tab::Extensions, None) => draw_extensions_icon(frame, icon_r, sc, ic),
                (_, None) => draw_keyboard_icon(frame, icon_r, sc, ic),
            }
            draw_text(
                frame,
                RectF::new(r.x + 36.0, r.y, r.w - 42.0, r.h),
                sc,
                label,
                13.0,
                fg,
                active,
                Align::Left,
            );
        }

        // Bottom Reset Defaults button.
        let rr = nav_reset_rect();
        let reset_hot = self.hover == Some(HoverTarget::ResetDefaults);
        draw_rbox(
            frame,
            rr,
            sc,
            7.0,
            Some(if reset_hot { ui.surface_hover } else { ui.win_bg }),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );
        ui_icons::draw(
            frame,
            RectF::new(rr.x + 16.0, rr.cy() - 7.0, 14.0, 14.0).to_px(sc),
            UiIcon::Reload,
            ui.text_2,
            1.25 * sc,
        );
        draw_text(
            frame,
            RectF::new(rr.x + 34.0, rr.y, rr.w - 40.0, rr.h),
            sc,
            "恢复推荐默认",
            12.0,
            ui.text_2,
            false,
            Align::Left,
        );

        // Compact GPL-3.0 §5(d) About & License disclosure link below Reset Defaults.
        let about_r = nav_about_rect();
        let about_hot = self.hover == Some(HoverTarget::NavAbout);
        if about_hot {
            draw_rbox(frame, about_r, sc, 6.0, Some(ui.surface_hover), None);
        }
        let about_label = format!("关于 QView v{} · GPL-3.0", qlite::update::CURRENT);
        draw_text(
            frame,
            about_r,
            sc,
            &about_label,
            9.8,
            if about_hot { ui.accent } else { ui.text_muted },
            about_hot,
            Align::Center,
        );
    }

    fn paint_footer(&self, frame: &mut Frame, ui: &UiColors, sc: f32) {
        let fy = LOGICAL_H - FOOTER_H;
        frame.fill(RectF::new(0.0, fy, LOGICAL_W, FOOTER_H).to_px(sc), ui.bar_bg);
        frame.fill(RectF::new(0.0, fy, LOGICAL_W, 1.0).to_px(sc), ui.border);

        let dirty = self.is_dirty();
        let dot_color = if dirty { Color::hex(0xD97706) } else { ui.text_muted };
        draw_circle(frame, 22.0, fy + FOOTER_H * 0.5, 4.0, sc, dot_color);
        let status = if dirty {
            "有未保存的改动，点击右侧「保存并生效」后应用到主窗口"
        } else {
            "当前草稿与生效配置一致"
        };
        draw_text(
            frame,
            RectF::new(34.0, fy, 640.0, FOOTER_H),
            sc,
            status,
            12.0,
            if dirty { ui.text } else { ui.text_muted },
            false,
            Align::Left,
        );

        let discard_r = footer_discard_rect();
        let discard_hot = self.hover == Some(HoverTarget::Discard);
        draw_rbox(
            frame,
            discard_r,
            sc,
            7.0,
            Some(if discard_hot { ui.surface_hover } else { ui.surface }),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );
        draw_text(frame, discard_r, sc, "返回 / 放弃修改", 12.0, ui.text, false, Align::Center);

        let save_r = footer_save_rect();
        if dirty {
            let save_hot = self.hover == Some(HoverTarget::Save);
            let save_bg = if save_hot {
                mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.12)
            } else {
                ui.accent
            };
            draw_rbox(frame, save_r, sc, 7.0, Some(save_bg), None);
            draw_text(frame, save_r, sc, "保存并生效", 12.5, ui.accent_fg, true, Align::Center);
        } else {
            draw_rbox(
                frame,
                save_r,
                sc,
                7.0,
                Some(ui.surface),
                Some((ui.border, 1.0, Dash::Solid)),
            );
            draw_text(frame, save_r, sc, "保存并生效", 12.5, ui.text_muted, false, Align::Center);
        }
    }

    fn paint_tab_layout(&self, frame: &mut Frame, ui: &UiColors, sc: f32, now: Instant) {
        let labels_locked = self.is_locked("ui", "show_labels");
        let dock_locked = self.is_locked("ui", "toolbar_pos");
        let toc_locked = self.is_locked("ui", "toc_side");
        let gear_locked = self.is_locked("ui", "settings_pos");
        let btns_locked = self.is_locked("ui", "toolbar_outer") || self.is_locked("ui", "toolbar_overflow");
        let any_layout_locked = labels_locked || dock_locked || toc_locked || gear_locked || btns_locked;

        // Header row (y: 54..84, aligned with Tab 2 & Tab 3).
        draw_text(frame, RectF::new(190.0, 54.0, 120.0, 30.0), sc, "自定义布局", 15.0, ui.text, true, Align::Left);
        if any_layout_locked {
            draw_lock_badge(frame, RectF::new(278.0, 60.0, 64.0, 17.0), sc, "管理员锁定", ui);
            draw_text(
                frame,
                RectF::new(348.0, 56.0, 400.0, 28.0),
                sc,
                "拖拽图标实时挤压排序或进出「更多」菜单，拖拽握把切换停靠区",
                11.5,
                ui.text_muted,
                false,
                Align::Left,
            );
        } else {
            draw_text(
                frame,
                RectF::new(280.0, 56.0, 460.0, 28.0),
                sc,
                "拖拽图标实时挤压排序或进出「更多」菜单，拖拽握把切换停靠区",
                11.5,
                ui.text_muted,
                false,
                Align::Left,
            );
        }

        // Outer count pill (`外显 X/6`).
        let count_pill = RectF::new(756.0, 58.0, 72.0, 24.0);
        let outer_n = self.draft.ui.toolbar_outer.len();
        draw_rbox(frame, count_pill, sc, 12.0, Some(ui.accent_soft), None);
        draw_text(
            frame,
            count_pill,
            sc,
            &format!("外显 {outer_n}/{MAX_OUTER_BUTTONS}"),
            11.5,
            ui.accent,
            true,
            Align::Center,
        );

        // Inline `图标带文字` toggle switch.
        let sw_hit = tab1_labels_switch_rect();
        if !labels_locked && self.hover == Some(HoverTarget::ToggleLabels) {
            draw_rbox(frame, sw_hit.inflate(2.0), sc, 6.0, Some(ui.surface_hover), None);
        }
        draw_text(
            frame,
            RectF::new(sw_hit.x + 2.0, sw_hit.y, 74.0, sw_hit.h),
            sc,
            "图标带文字",
            12.0,
            if labels_locked { ui.text_muted } else { ui.text_2 },
            false,
            Align::Left,
        );
        draw_toggle_state(
            frame,
            RectF::new(sw_hit.right() - 38.0, sw_hit.y + 2.0, 36.0, 20.0),
            sc,
            if self.draft.ui.show_labels { GroupState::AllOn } else { GroupState::AllOff },
            labels_locked,
            ui,
        );

        // Dock quick-switcher strip (y: 96..130).
        let docks = [
            (ToolbarPos::TopLeft, "左上方"),
            (ToolbarPos::LeftRail, "左竖排"),
            (ToolbarPos::TopRight, "右上方"),
            (ToolbarPos::BottomCenter, "底部居中"),
        ];
        for (i, (pos, label)) in docks.into_iter().enumerate() {
            let r = tab1_dock_preset_rect(i);
            let active = self.draft.ui.toolbar_pos == pos;
            let hovered = !dock_locked && self.hover == Some(HoverTarget::DockPreset(pos));
            let fill = if dock_locked {
                ui.surface
            } else if active {
                ui.accent_soft
            } else if hovered {
                ui.surface_hover
            } else {
                ui.bar_bg
            };
            let border = if dock_locked {
                (if active { ui.border_strong } else { ui.border }, 1.0, Dash::Solid)
            } else if active {
                (ui.accent, 1.5, Dash::Solid)
            } else {
                (ui.border_strong, 1.0, Dash::Solid)
            };
            draw_rbox(frame, r, sc, 8.0, Some(fill), Some(border));
            draw_mini_dock_icon(
                frame,
                RectF::new(r.x + 48.0, r.cy() - 7.5, 22.0, 15.0),
                sc,
                pos,
                active && !dock_locked,
                ui,
            );
            draw_text(
                frame,
                RectF::new(r.x + 78.0, r.y, r.w - 86.0, r.h),
                sc,
                label,
                12.5,
                if dock_locked {
                    ui.text_muted
                } else if active {
                    ui.text
                } else {
                    ui.text_2
                },
                active && !dock_locked,
                Align::Left,
            );
        }

        // Hero Whole-Window Neutral Gray/Charcoal Skeleton Wireframe.
        let g = &self.geom;
        // Subtle outer wireframe shadow + rounded container.
        draw_rbox(frame, RectF::new(g.wireframe.x + 1.0, g.wireframe.y + 2.0, g.wireframe.w, g.wireframe.h), sc, 10.0, Some(ui.paper_shadow), None);
        draw_rbox(frame, g.wireframe, sc, 10.0, Some(ui.stage_bg), Some((ui.border_strong, 1.5, Dash::Solid)));

        // Wireframe Topbar (42px).
        let top = g.wf_topbar;
        let top_inner = RectF::new(top.x + 1.0, top.y + 1.0, top.w - 2.0, top.h - 1.0);
        draw_rbox(frame, top_inner, sc, 9.0, Some(ui.bar_bg), None);
        // Square off bottom corners of wireframe topbar cleanly.
        frame.fill(RectF::new(top.x + 1.0, top.bottom() - 10.0, top.w - 2.0, 10.0).to_px(sc), ui.bar_bg);
        frame.fill(RectF::new(top.x + 1.0, top.bottom() - 1.0, top.w - 2.0, 1.0).to_px(sc), ui.border);

        // Neutral gray dot + dark charcoal title bar + light gray meta bar (ZERO fake MD text/icon),
        // positioned cleanly beside the in-topbar toolbar when docked TopLeft or TopRight.
        let charcoal = mix(ui.text_2, ui.skel_strong, 0.35);
        let title_start = match self.draft.ui.toolbar_pos {
            ToolbarPos::TopLeft => g.toolbar_box.right() + 14.0,
            _ => top.x + 16.0,
        };
        let title_limit = match self.draft.ui.toolbar_pos {
            ToolbarPos::TopRight => g.toolbar_box.x - 12.0,
            _ => {
                if self.draft.ui.settings_pos == SettingsPos::TopRight {
                    g.settings_btn.x - 14.0
                } else {
                    top.right() - 104.0
                }
            }
        };
        let avail = (title_limit - title_start).max(0.0);
        if avail >= 36.0 {
            draw_circle(frame, title_start + 5.0, top.cy(), 5.0, sc, ui.skel_strong);
            let title_w = (avail - 18.0).min(118.0);
            if title_w >= 24.0 {
                draw_rbox(frame, RectF::new(title_start + 18.0, top.cy() - 4.5, title_w, 9.0), sc, 4.5, Some(charcoal), None);
            }
            let meta_avail = avail - 18.0 - title_w - 10.0;
            if meta_avail >= 24.0 {
                let meta_w = meta_avail.min(68.0);
                draw_rbox(frame, RectF::new(title_start + 18.0 + title_w + 10.0, top.cy() - 3.5, meta_w, 7.0), sc, 3.5, Some(ui.skel_mid), None);
            }
        }

        // Subtle divider separating app topbar controls (settings gear / top-right toolbar) from `- □ ×`.
        frame.fill(RectF::new(top.right() - 94.0, top.y + 13.0, 1.0, 18.0).to_px(sc), ui.border);

        // Wireframe topbar `- □ ×` window control skeletons.
        for (idx, icon) in [UiIcon::Minimize, UiIcon::Maximize, UiIcon::Close].into_iter().enumerate() {
            let cx = top.right() - 84.0 + idx as f32 * 26.0;
            ui_icons::draw(frame, RectF::new(cx, top.cy() - 6.0, 12.0, 12.0).to_px(sc), icon, ui.text_muted, 1.15 * sc);
        }

        // Wireframe Outline Sidebar (144px, docks Left or Right).
        let toc = g.toc_rect;
        let toc_inner = RectF::new(toc.x + 1.0, toc.y, toc.w - 1.0, toc.h - 1.0);
        frame.fill(toc_inner.to_px(sc), ui.toc_bg);
        let div_x = if self.draft.ui.toc_side == TocSide::Left { toc.right() - 1.0 } else { toc.x };
        frame.fill(RectF::new(div_x, toc.y, 1.0, toc.h - 1.0).to_px(sc), ui.border);

        // Draggable Outline Sidebar Header (`⋮⋮ 大纲栏（可拖）`).
        let toc_hot = !toc_locked && self.hover == Some(HoverTarget::TocGrip);
        draw_rbox(
            frame,
            g.toc_grip,
            sc,
            6.0,
            Some(if toc_hot { ui.surface_hover } else { ui.surface }),
            Some((
                if toc_hot {
                    ui.accent
                } else if toc_locked {
                    ui.border
                } else {
                    ui.border_strong
                },
                1.0,
                Dash::Dash,
            )),
        );
        ui_icons::draw(
            frame,
            RectF::new(g.toc_grip.x + 5.0, g.toc_grip.cy() - 6.5, 13.0, 13.0).to_px(sc),
            UiIcon::GripV,
            ui.text_muted,
            1.1 * sc,
        );
        draw_text(
            frame,
            RectF::new(g.toc_grip.x + 20.0, g.toc_grip.y, g.toc_grip.w - 22.0, g.toc_grip.h),
            sc,
            if toc_locked { "大纲栏（已锁定）" } else { "大纲栏（可拖）" },
            11.0,
            if toc_locked { ui.text_muted } else { ui.text_2 },
            false,
            Align::Left,
        );

        // 1 highlighted dark bar + 5 subtle gray bars inside Outline Sidebar.
        let active_item = RectF::new(toc.x + 10.0, toc.y + 46.0, toc.w - 20.0, 26.0);
        draw_rbox(frame, active_item, sc, 6.0, Some(ui.accent_soft), None);
        draw_rbox(frame, RectF::new(active_item.x, active_item.y + 5.0, 3.0, active_item.h - 10.0), sc, 1.5, Some(ui.accent), None);
        draw_rbox(frame, RectF::new(active_item.x + 12.0, active_item.cy() - 4.0, 74.0, 8.0), sc, 4.0, Some(charcoal), None);

        let skel_rows: [(f32, f32); 5] = [(10.0, 86.0), (20.0, 70.0), (20.0, 62.0), (10.0, 92.0), (20.0, 56.0)];
        for (i, (indent, w)) in skel_rows.into_iter().enumerate() {
            let y = toc.y + 84.0 + i as f32 * 26.0;
            let bar_col = if indent <= 12.0 { ui.skel_strong } else { ui.skel_mid };
            draw_rbox(frame, RectF::new(toc.x + 10.0 + indent, y, w, 7.0), sc, 3.5, Some(bar_col), None);
        }

        // Wireframe Centered Paper Card (ONLY abstract neutral dark/gray skeleton bars + subtle table block).
        let p = g.paper;
        draw_rbox(frame, RectF::new(p.x + 2.0, p.y + 3.0, p.w, p.h), sc, 7.0, Some(ui.paper_shadow), None);
        draw_rbox(frame, p, sc, 7.0, Some(ui.paper_bg), Some((ui.border, 1.0, Dash::Solid)));
        let p_dark = if ui.dark { Color::hex(0x6E6E6E) } else { Color::hex(0x4B5563) };
        let p_mid = if ui.dark { Color::hex(0xA6A6A6) } else { Color::hex(0xCBD2D9) };
        let p_soft = if ui.dark { Color::hex(0xC2C2C2) } else { Color::hex(0xE2E7EC) };
        let p_tbl_bg = if ui.dark { Color::hex(0xDFDFDF) } else { Color::hex(0xF4F6F8) };
        let p_tbl_hd = if ui.dark { Color::hex(0xCCCCCC) } else { Color::hex(0xE7EBF0) };
        let p_tbl_ln = if ui.dark { Color::hex(0xBDBDBD) } else { Color::hex(0xDCE1E8) };

        let px = p.x + 26.0;
        let pw = p.w - 52.0;
        draw_rbox(frame, RectF::new(px, p.y + 24.0, pw * 0.56, 11.0), sc, 5.0, Some(p_dark), None);
        draw_rbox(frame, RectF::new(px, p.y + 43.0, pw * 0.34, 7.0), sc, 3.5, Some(p_mid), None);
        frame.fill(RectF::new(px, p.y + 60.0, pw, 1.0).to_px(sc), p_tbl_ln);

        // Paragraph 1 skeleton lines.
        draw_rbox(frame, RectF::new(px, p.y + 74.0, pw * 0.94, 7.0), sc, 3.5, Some(p_mid), None);
        draw_rbox(frame, RectF::new(px, p.y + 89.0, pw * 0.86, 7.0), sc, 3.5, Some(p_soft), None);
        draw_rbox(frame, RectF::new(px, p.y + 104.0, pw * 0.62, 7.0), sc, 3.5, Some(p_soft), None);

        // Subtle table block.
        let tbl = RectF::new(px, p.y + 124.0, pw, 86.0);
        draw_rbox(frame, tbl, sc, 6.0, Some(p_tbl_bg), Some((p_tbl_ln, 1.0, Dash::Solid)));
        draw_rbox(frame, RectF::new(tbl.x + 1.0, tbl.y + 1.0, tbl.w - 2.0, 22.0), sc, 5.0, Some(p_tbl_hd), None);
        frame.fill(RectF::new(tbl.x + 1.0, tbl.y + 23.0, tbl.w - 2.0, 1.0).to_px(sc), p_tbl_ln);
        frame.fill(RectF::new(tbl.x + 1.0, tbl.y + 44.0, tbl.w - 2.0, 1.0).to_px(sc), p_tbl_ln);
        frame.fill(RectF::new(tbl.x + 1.0, tbl.y + 65.0, tbl.w - 2.0, 1.0).to_px(sc), p_tbl_ln);
        let c1 = tbl.x + tbl.w * 0.34;
        let c2 = tbl.x + tbl.w * 0.68;
        frame.fill(RectF::new(c1, tbl.y + 1.0, 1.0, tbl.h - 2.0).to_px(sc), p_tbl_ln);
        frame.fill(RectF::new(c2, tbl.y + 1.0, 1.0, tbl.h - 2.0).to_px(sc), p_tbl_ln);
        for row in 0..4 {
            let ry = tbl.y + 8.0 + row as f32 * 21.0;
            let col = if row == 0 { p_dark } else { p_mid };
            draw_rbox(frame, RectF::new(tbl.x + 10.0, ry, 52.0, 5.5), sc, 2.5, Some(col), None);
            draw_rbox(frame, RectF::new(c1 + 10.0, ry, 46.0, 5.5), sc, 2.5, Some(col), None);
            draw_rbox(frame, RectF::new(c2 + 10.0, ry, 40.0, 5.5), sc, 2.5, Some(col), None);
        }

        // Paragraph 2 skeleton lines.
        draw_rbox(frame, RectF::new(px, p.y + 226.0, pw * 0.90, 7.0), sc, 3.5, Some(p_mid), None);
        draw_rbox(frame, RectF::new(px, p.y + 241.0, pw * 0.96, 7.0), sc, 3.5, Some(p_soft), None);
        draw_rbox(frame, RectF::new(px, p.y + 256.0, pw * 0.72, 7.0), sc, 3.5, Some(p_soft), None);
        draw_rbox(frame, RectF::new(px, p.y + 278.0, pw * 0.44, 7.0), sc, 3.5, Some(p_mid), None);

        // Live Toolbar Container.
        let tb = g.toolbar_box;
        draw_rbox(frame, RectF::new(tb.x + 1.0, tb.y + 2.0, tb.w, tb.h), sc, 9.0, Some(ui.paper_shadow), None);
        draw_rbox(frame, tb, sc, 9.0, Some(ui.popover_bg), Some((ui.border_strong, 1.0, Dash::Solid)));

        // Toolbar Grab Handle (`⋮⋮`).
        let grip_hot = !dock_locked && self.hover == Some(HoverTarget::ToolbarGrip);
        if grip_hot {
            draw_rbox(frame, g.toolbar_grip, sc, 5.0, Some(ui.surface_hover), None);
        }
        let grip_icon = if self.draft.ui.toolbar_pos == ToolbarPos::LeftRail {
            UiIcon::GripH
        } else {
            UiIcon::GripV
        };
        ui_icons::draw(
            frame,
            RectF::new(g.toolbar_grip.cx() - 7.0, g.toolbar_grip.cy() - 7.0, 14.0, 14.0).to_px(sc),
            grip_icon,
            if grip_hot { ui.accent } else { ui.text_muted },
            1.15 * sc,
        );

        // `···` Overflow trigger badge (active look because overflow menu is always expanded).
        draw_rbox(frame, g.more_btn, sc, 6.0, Some(ui.accent_soft), Some((ui.accent, 1.0, Dash::Solid)));
        ui_icons::draw(
            frame,
            RectF::new(g.more_btn.cx() - 7.5, g.more_btn.cy() - 7.5, 15.0, 15.0).to_px(sc),
            UiIcon::More,
            ui.accent,
            1.2 * sc,
        );

        // Always-Expanded `···` Overflow Menu container.
        let ob = g.overflow_box;
        draw_rbox(frame, RectF::new(ob.x + 1.0, ob.y + 2.0, ob.w, ob.h), sc, 9.0, Some(ui.paper_shadow), None);
        draw_rbox(frame, ob, sc, 9.0, Some(ui.popover_bg), Some((ui.border_strong, 1.0, Dash::Solid)));
        draw_text(
            frame,
            RectF::new(ob.x + 8.0, ob.y + 3.0, ob.w - 16.0, 20.0),
            sc,
            "更多菜单（可拖入/拖出）",
            10.5,
            ui.text_muted,
            false,
            Align::Left,
        );
        if g.overflow_slots.is_empty() {
            let empty_r = RectF::new(ob.x + 8.0, ob.y + 26.0, ob.w - 16.0, 30.0);
            draw_rbox(frame, empty_r, sc, 6.0, Some(ui.surface), Some((ui.border_strong, 1.0, Dash::Dash)));
            draw_text(frame, empty_r, sc, "拖到此处收纳", 11.0, ui.text_muted, false, Align::Center);
        }

        // Render outer & overflow buttons (using live FLIP positions; dragged slot shows dashed placeholder).
        let dragged_btn = match &self.drag {
            Some(DragState::Button { id, dragging: true, .. }) => Some(*id),
            _ => None,
        };

        for &(id, slot) in &g.outer_slots {
            if dragged_btn == Some(id) {
                draw_rbox(frame, slot, sc, 6.0, Some(ui.accent_soft), Some((ui.accent, 1.4, Dash::Dash)));
            } else {
                let r = self.button_rect_visual(id, now).unwrap_or(slot);
                let hot = !btns_locked && self.hover == Some(HoverTarget::Button(Zone::Outer, id));
                self.paint_toolbar_button(frame, r, id, Zone::Outer, hot, false, btns_locked, ui, sc);
            }
        }
        for &(id, slot) in &g.overflow_slots {
            if dragged_btn == Some(id) {
                draw_rbox(frame, slot, sc, 6.0, Some(ui.accent_soft), Some((ui.accent, 1.4, Dash::Dash)));
            } else {
                let r = self.button_rect_visual(id, now).unwrap_or(slot);
                let hot = !btns_locked && self.hover == Some(HoverTarget::Button(Zone::Overflow, id));
                self.paint_toolbar_button(frame, r, id, Zone::Overflow, hot, false, btns_locked, ui, sc);
            }
        }

        // Draggable dashed Settings Gear button.
        let gear_hot = !gear_locked && self.hover == Some(HoverTarget::SettingsGear);
        let gear_dragging = matches!(self.drag, Some(DragState::SettingsRegion { .. }));
        draw_rbox(
            frame,
            g.settings_btn,
            sc,
            8.0,
            Some(if gear_locked {
                ui.surface
            } else if gear_hot || gear_dragging {
                ui.accent_soft
            } else {
                ui.win_bg
            }),
            Some((
                if gear_locked {
                    ui.border
                } else if gear_hot || gear_dragging {
                    ui.accent
                } else {
                    ui.border_strong
                },
                1.4,
                Dash::Dash,
            )),
        );
        ui_icons::draw(
            frame,
            RectF::new(g.settings_btn.cx() - 7.5, g.settings_btn.cy() - 7.5, 15.0, 15.0).to_px(sc),
            UiIcon::Gear,
            if gear_locked {
                ui.text_muted
            } else if gear_hot || gear_dragging {
                ui.accent
            } else {
                ui.text_2
            },
            1.35 * sc,
        );

        // Magnetic Region Drop Overlays & Floating Ghost Card (drawn on top!).
        match &self.drag {
            Some(DragState::ToolbarRegion { current_pt, hovered }) => {
                for (pos, zr, label) in toolbar_drop_zones(g.wf_topbar, g.stage) {
                    let active = *hovered == Some(pos);
                    self.paint_drop_zone(frame, zr, label, active, ui, sc);
                }
                self.paint_drag_chip(frame, *current_pt, "移动工具栏停靠位置", ui, sc);
            }
            Some(DragState::TocRegion { current_pt, hovered }) => {
                for (side, zr, label) in toc_drop_zones(g.wf_body) {
                    let active = *hovered == Some(side);
                    self.paint_drop_zone(frame, zr, label, active, ui, sc);
                }
                self.paint_drag_chip(frame, *current_pt, "移动大纲栏位置", ui, sc);
            }
            Some(DragState::SettingsRegion { current_pt, hovered }) => {
                for (pos, zr, label) in settings_drop_zones(g.wireframe) {
                    let active = *hovered == Some(pos);
                    self.paint_drop_zone(frame, zr, label, active, ui, sc);
                }
                self.paint_drag_chip(frame, *current_pt, "移动设置入口位置", ui, sc);
            }
            Some(DragState::Button { id, current_pt, grab_offset, ghost_size, dragging: true, .. }) => {
                let ghost = RectF::new(
                    current_pt.0 - grab_offset.0,
                    current_pt.1 - grab_offset.1,
                    ghost_size.0,
                    ghost_size.1,
                );
                let in_overflow = self.draft.ui.toolbar_overflow.iter().any(|k| k == id);
                let zone = if in_overflow { Zone::Overflow } else { Zone::Outer };
                draw_rbox(
                    frame,
                    RectF::new(ghost.x + 2.0, ghost.y + 4.0, ghost.w, ghost.h),
                    sc,
                    7.0,
                    Some(ui.paper_shadow),
                    None,
                );
                self.paint_toolbar_button(frame, ghost, id, zone, true, true, false, ui, sc);
            }
            _ => {}
        }

        // Wireframe brick hover tooltip pill (drawn above wireframe controls when not dragging).
        if self.drag.is_none() && !self.confirm_close && !self.show_about {
            let tip_info: Option<(RectF, &str)> = match self.hover {
                Some(HoverTarget::Button(_, id)) => {
                    let anchor = self
                        .button_rect_visual(id, now)
                        .or_else(|| self.button_target_rect(id).map(|(_, r)| r));
                    let text = if btns_locked {
                        "管理员锁定 · 无法调整工具栏按钮"
                    } else {
                        button_meta(id).1
                    };
                    anchor.map(|r| (r, text))
                }
                Some(HoverTarget::SettingsGear) => Some((
                    g.settings_btn,
                    if gear_locked {
                        "设置入口 · 管理员锁定"
                    } else {
                        "设置入口 · 拖拽调整停靠角落"
                    },
                )),
                _ => None,
            };
            if let Some((anchor, tip_text)) = tip_info {
                self.paint_layout_tooltip(frame, anchor, tip_text, ui, sc);
            }
        }
    }

    fn paint_layout_tooltip(&self, frame: &mut Frame, anchor: RectF, text: &str, ui: &UiColors, sc: f32) {
        let style = TextStyle::sized((11.0 * sc).round().max(10.0) as i32);
        let tw = (self.gdi.text_width(text, &style) as f32 / sc).clamp(48.0, 260.0);
        let tip_w = tw + 18.0;
        let tip_h = 24.0;
        let wf = self.geom.wireframe;
        let tx = (anchor.cx() - tip_w * 0.5).clamp(wf.x + 6.0, (wf.right() - tip_w - 6.0).max(wf.x + 6.0));
        let above_y = anchor.y - tip_h - 6.0;
        let ty = if above_y >= wf.y + 4.0 {
            above_y
        } else {
            (anchor.bottom() + 6.0).min(wf.bottom() - tip_h - 6.0)
        };
        let tip_r = RectF::new(tx, ty, tip_w, tip_h);
        draw_rbox(
            frame,
            RectF::new(tip_r.x + 1.0, tip_r.y + 2.0, tip_r.w, tip_r.h),
            sc,
            6.0,
            Some(ui.paper_shadow),
            None,
        );
        draw_rbox(frame, tip_r, sc, 6.0, Some(ui.tip_bg), None);
        draw_text(frame, tip_r, sc, text, 11.0, ui.tip_text, false, Align::Center);
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_toolbar_button(
        &self,
        frame: &mut Frame,
        r: RectF,
        id: &'static str,
        zone: Zone,
        hovered: bool,
        ghost: bool,
        locked: bool,
        ui: &UiColors,
        sc: f32,
    ) {
        let (label, _, icon) = button_meta(id);
        let fill = if ghost {
            ui.popover_bg
        } else if locked {
            ui.surface
        } else if hovered {
            ui.surface_hover
        } else {
            ui.surface
        };
        let border = if ghost {
            Some((ui.accent, 1.5, Dash::Solid))
        } else if !locked && hovered {
            Some((ui.border_strong, 1.0, Dash::Solid))
        } else {
            None
        };
        draw_rbox(frame, r, sc, 6.0, Some(fill), border);

        let show_text = zone == Zone::Overflow || self.draft.ui.show_labels;
        let icon_color = if ghost {
            ui.accent
        } else if locked {
            ui.text_muted
        } else {
            ui.text
        };
        if show_text {
            let icon_x = if zone == Zone::Overflow { r.x + 7.0 } else { r.x + 5.5 };
            let text_x = if zone == Zone::Overflow { r.x + 25.0 } else { r.x + 22.0 };
            let text_w = if zone == Zone::Overflow {
                (r.w - 41.0).max(12.0)
            } else {
                (r.w - 25.0).max(12.0)
            };
            ui_icons::draw(frame, RectF::new(icon_x, r.cy() - 7.0, 14.0, 14.0).to_px(sc), icon, icon_color, 1.25 * sc);
            draw_text(
                frame,
                RectF::new(text_x, r.y, text_w, r.h),
                sc,
                label,
                11.0,
                if locked { ui.text_muted } else { ui.text },
                ghost,
                Align::Left,
            );
            if zone == Zone::Overflow {
                ui_icons::draw(
                    frame,
                    RectF::new(r.right() - 16.0, r.cy() - 5.5, 11.0, 11.0).to_px(sc),
                    UiIcon::GripV,
                    ui.text_muted,
                    1.0 * sc,
                );
            }
        } else {
            ui_icons::draw(
                frame,
                RectF::new(r.cx() - 7.5, r.cy() - 7.5, 15.0, 15.0).to_px(sc),
                icon,
                icon_color,
                1.3 * sc,
            );
        }
    }

    fn paint_drop_zone(&self, frame: &mut Frame, r: RectF, label: &str, active: bool, ui: &UiColors, sc: f32) {
        let fill = if active { ui.accent_soft } else { mix(ui.stage_bg, ui.accent, 0.05) };
        let border_col = if active { ui.accent } else { ui.text_muted };
        let border_w = if active { 2.0 } else { 1.3 };
        let dash = if active { Dash::Solid } else { Dash::Dash };
        draw_rbox(frame, r, sc, 10.0, Some(fill), Some((border_col, border_w, dash)));
        draw_text(
            frame,
            r,
            sc,
            label,
            12.0,
            if active { ui.accent } else { ui.text_2 },
            active,
            Align::Center,
        );
    }

    fn paint_drag_chip(&self, frame: &mut Frame, pt: (f32, f32), label: &str, ui: &UiColors, sc: f32) {
        let w = 136.0;
        let h = 28.0;
        let r = RectF::new(pt.0 - w * 0.5, pt.1 - h - 10.0, w, h);
        draw_rbox(frame, RectF::new(r.x + 1.0, r.y + 3.0, r.w, r.h), sc, 14.0, Some(ui.paper_shadow), None);
        draw_rbox(frame, r, sc, 14.0, Some(ui.popover_bg), Some((ui.accent, 1.4, Dash::Solid)));
        draw_text(frame, r, sc, label, 11.5, ui.accent, true, Align::Center);
    }

    fn paint_tab_appearance(&self, frame: &mut Frame, ui: &UiColors, sc: f32) {
        // Header (y: 54..84).
        draw_text(frame, RectF::new(190.0, 54.0, 200.0, 30.0), sc, "外观与尺寸", 15.0, ui.text, true, Align::Left);
        draw_text(
            frame,
            RectF::new(280.0, 56.0, 550.0, 28.0),
            sc,
            "点击配色卡片与强调色即可在本窗口实时预览，保存后同步生效到所有预览窗",
            11.5,
            ui.text_muted,
            false,
            Align::Left,
        );

        // Sleek compact "导出当前配色" button on the right of Tab 2 header.
        let exp_r = tab2_export_btn_rect();
        let exp_hot = self.hover == Some(HoverTarget::ExportTheme);
        draw_rbox(
            frame,
            exp_r,
            sc,
            7.0,
            Some(if exp_hot { ui.surface_hover } else { ui.win_bg }),
            Some((if exp_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            exp_r,
            sc,
            "导出当前配色",
            11.2,
            if exp_hot { ui.accent } else { ui.text_2 },
            exp_hot,
            Align::Center,
        );

        // Section 1: 5 native scheme preview cards (y: 92..246, cards 118..244).
        let scheme_locked = self.is_locked("ui", "scheme");
        let accent_locked = self.is_locked("ui", "accent");
        let winsize_locked = self.is_locked("ui", "win_size");
        let width_locked = winsize_locked || self.is_locked("ui", "custom_width");
        let height_locked = winsize_locked || self.is_locked("ui", "custom_height");
        let remember_locked = self.is_locked("ui", "remember_window_size");
        let has_custom_theme = !self.draft.ui.custom_theme.trim().is_empty();

        draw_text(frame, RectF::new(190.0, 92.0, 96.0, 20.0), sc, "界面配色方案", 12.5, ui.text, true, Align::Left);
        let mut badge_x = 286.0;
        if scheme_locked {
            draw_lock_badge(frame, RectF::new(badge_x, 93.5, 64.0, 17.0), sc, "管理员锁定", ui);
            badge_x += 72.0;
        }
        if has_custom_theme {
            let ext_name = self
                .active_custom_theme_ext()
                .map(|e| e.manifest.name.as_str())
                .unwrap_or(self.draft.ui.custom_theme.as_str());
            let badge_text = format!("当前使用外部主题：{ext_name}");
            let badge_style = TextStyle {
                size: (10.6 * sc).round().max(10.0) as i32,
                family: Family::Sans,
                bold: true,
                ..TextStyle::default()
            };
            let max_pill_w = (958.0 - badge_x).clamp(80.0, 380.0);
            let pill_label = self.truncate_text(&badge_text, max_pill_w - 18.0, 10.6, Family::Sans, true);
            let measured = self.gdi.text_width(&pill_label, &badge_style) as f32 / sc;
            let pill_w = (measured + 18.0).min(max_pill_w);
            let pill_r = RectF::new(badge_x, 91.5, pill_w, 21.0);
            draw_rbox(
                frame,
                pill_r,
                sc,
                10.5,
                Some(ui.accent_soft),
                Some((mix(ui.border, ui.accent, 0.55), 1.0, Dash::Solid)),
            );
            draw_text(frame, pill_r, sc, &pill_label, 10.6, ui.accent, true, Align::Center);
            let hint_x = pill_r.right() + 10.0;
            if 958.0 - hint_x >= 120.0 {
                draw_text(
                    frame,
                    RectF::new(hint_x, 92.0, 958.0 - hint_x, 20.0),
                    sc,
                    "点击下方任意内置方案即可切回内置配色",
                    10.8,
                    ui.text_muted,
                    false,
                    Align::Left,
                );
            }
        }
        for (i, scheme) in Scheme::ALL.into_iter().enumerate() {
            let r = tab2_scheme_card_rect(i);
            let active = !has_custom_theme && self.draft.ui.scheme == scheme;
            let hovered = !scheme_locked && self.hover == Some(HoverTarget::SchemeCard(scheme));
            let pal = UiColors::for_scheme(scheme, self.draft.ui.accent);

            let card_border = if scheme_locked {
                (if active { ui.border_strong } else { ui.border }, if active { 1.5 } else { 1.0 }, Dash::Solid)
            } else if active {
                (ui.accent, 2.0, Dash::Solid)
            } else if hovered {
                (ui.text_muted, 1.2, Dash::Solid)
            } else {
                (ui.border_strong, 1.0, Dash::Solid)
            };
            draw_rbox(frame, r, sc, 10.0, Some(if scheme_locked { ui.surface } else { ui.bar_bg }), Some(card_border));

            // Mini QView window thumbnail inside card.
            let thumb = RectF::new(r.x + 8.0, r.y + 8.0, r.w - 16.0, 78.0);
            draw_rbox(frame, thumb, sc, 6.0, Some(pal.stage_bg), Some((pal.border, 1.0, Dash::Solid)));
            // Mini topbar.
            draw_rbox(frame, RectF::new(thumb.x + 1.0, thumb.y + 1.0, thumb.w - 2.0, 15.0), sc, 5.0, Some(pal.bar_bg), None);
            frame.fill(RectF::new(thumb.x + 1.0, thumb.y + 11.0, thumb.w - 2.0, 5.0).to_px(sc), pal.bar_bg);
            draw_circle(frame, thumb.x + 8.0, thumb.y + 8.5, 2.1, sc, pal.accent);
            draw_rbox(frame, RectF::new(thumb.x + 15.0, thumb.y + 6.5, 36.0, 4.0), sc, 2.0, Some(pal.skel_strong), None);
            // Mini sidebar.
            frame.fill(RectF::new(thumb.x + 1.0, thumb.y + 16.0, 28.0, thumb.h - 17.0).to_px(sc), pal.toc_bg);
            draw_rbox(frame, RectF::new(thumb.x + 5.0, thumb.y + 22.0, 18.0, 4.0), sc, 2.0, Some(pal.accent), None);
            draw_rbox(frame, RectF::new(thumb.x + 5.0, thumb.y + 31.0, 15.0, 3.5), sc, 1.5, Some(pal.skel_mid), None);
            draw_rbox(frame, RectF::new(thumb.x + 5.0, thumb.y + 39.0, 17.0, 3.5), sc, 1.5, Some(pal.skel_mid), None);
            // Mini paper card.
            let mp = RectF::new(thumb.x + 36.0, thumb.y + 22.0, thumb.w - 44.0, thumb.h - 28.0);
            draw_rbox(frame, mp, sc, 4.0, Some(pal.paper_bg), Some((pal.border, 1.0, Dash::Solid)));
            let line_a = if pal.dark { Color::hex(0x666666) } else { Color::hex(0x4B5563) };
            let line_b = if pal.dark { Color::hex(0xA6A6A6) } else { Color::hex(0xD2D6DC) };
            draw_rbox(frame, RectF::new(mp.x + 7.0, mp.y + 8.0, mp.w * 0.55, 5.0), sc, 2.5, Some(line_a), None);
            draw_rbox(frame, RectF::new(mp.x + 7.0, mp.y + 18.0, mp.w * 0.78, 4.0), sc, 2.0, Some(line_b), None);
            draw_rbox(frame, RectF::new(mp.x + 7.0, mp.y + 27.0, mp.w * 0.64, 4.0), sc, 2.0, Some(line_b), None);
            draw_rbox(frame, RectF::new(mp.x + 7.0, mp.y + 36.0, mp.w * 0.45, 4.0), sc, 2.0, Some(line_b), None);

            // Check badge if selected.
            if active {
                let cb = RectF::new(r.right() - 23.0, r.y + 12.0, 16.0, 16.0);
                let cb_bg = if scheme_locked { mix(ui.surface, ui.accent, 0.4) } else { ui.accent };
                draw_rbox(frame, cb, sc, 8.0, Some(cb_bg), None);
                draw_checkmark(frame, cb, sc, ui.accent_fg);
            }

            // Scheme name + polarity tag.
            draw_text(
                frame,
                RectF::new(r.x + 10.0, r.y + 93.0, r.w - 50.0, 24.0),
                sc,
                scheme.label(),
                12.5,
                if scheme_locked { ui.text_muted } else { ui.text },
                active && !scheme_locked,
                Align::Left,
            );
            draw_text(
                frame,
                RectF::new(r.right() - 42.0, r.y + 94.0, 32.0, 22.0),
                sc,
                if scheme.is_dark() { "深色" } else { "浅色" },
                10.5,
                ui.text_muted,
                false,
                Align::Right,
            );
        }

        // Section 2: 4 restrained accent chips (y: 262..338, chips 288..336).
        draw_text(
            frame,
            RectF::new(190.0, 262.0, 300.0, 20.0),
            sc,
            "界面强调色（用于开关、选中轮廓与导航高亮）",
            12.5,
            ui.text,
            true,
            Align::Left,
        );
        if accent_locked {
            draw_lock_badge(frame, RectF::new(492.0, 263.5, 64.0, 17.0), sc, "管理员锁定", ui);
        }
        let accents = [
            (Accent::Ink, "纯墨（默认）"),
            (Accent::Slate, "石板蓝"),
            (Accent::Pine, "松烟绿"),
            (Accent::Clay, "暖陶棕"),
        ];
        for (i, (acc, label)) in accents.into_iter().enumerate() {
            let r = tab2_accent_chip_rect(i);
            let active = !has_custom_theme && self.draft.ui.accent == acc;
            let hovered = !accent_locked && self.hover == Some(HoverTarget::AccentChip(acc));
            let fill = if accent_locked {
                ui.surface
            } else if active {
                ui.accent_soft
            } else if hovered {
                ui.surface_hover
            } else {
                ui.bar_bg
            };
            let border = if accent_locked {
                (if active { ui.border_strong } else { ui.border }, 1.0, Dash::Solid)
            } else if active {
                (ui.accent, 1.8, Dash::Solid)
            } else {
                (ui.border_strong, 1.0, Dash::Solid)
            };
            draw_rbox(frame, r, sc, 9.0, Some(fill), Some(border));
            let swatch = if accent_locked {
                mix(ui.surface, acc.color(ui.dark), 0.45)
            } else {
                acc.color(ui.dark)
            };
            draw_circle(frame, r.x + 24.0, r.cy(), 8.5, sc, swatch);
            if active {
                draw_checkmark(frame, RectF::new(r.x + 17.0, r.cy() - 7.0, 14.0, 14.0), sc, ui.accent_fg);
            }
            draw_text(
                frame,
                RectF::new(r.x + 42.0, r.y, r.w - 50.0, r.h),
                sc,
                label,
                12.5,
                if accent_locked { ui.text_muted } else { ui.text },
                active && !accent_locked,
                Align::Left,
            );
        }

        // Section 3: Default preview window size presets + custom sliders + real-monitor ratio preview (y: 354..612).
        draw_text(
            frame,
            RectF::new(190.0, 354.0, 120.0, 20.0),
            sc,
            "默认预览窗口尺寸",
            12.5,
            ui.text,
            true,
            Align::Left,
        );
        if winsize_locked || width_locked || height_locked {
            draw_lock_badge(frame, RectF::new(308.0, 355.5, 64.0, 17.0), sc, "管理员锁定", ui);
            draw_text(
                frame,
                RectF::new(380.0, 355.0, 578.0, 18.0),
                sc,
                "支持预设切换、滑块微调或点击数值精准输入，右侧实时呈现当前屏幕占比",
                11.0,
                ui.text_muted,
                false,
                Align::Left,
            );
        } else {
            draw_text(
                frame,
                RectF::new(314.0, 355.0, 644.0, 18.0),
                sc,
                "支持预设切换、滑块微调或点击数值精准输入，右侧实时呈现当前屏幕占比",
                11.0,
                ui.text_muted,
                false,
                Align::Left,
            );
        }

        let card = tab2_winsize_card_rect();
        draw_rbox(frame, card, sc, 10.0, Some(ui.bar_bg), Some((ui.border_strong, 1.0, Dash::Solid)));

        // Top half: 4-way preset segmented bar inside subtle recessed tray (y: 388..448).
        let (cur_w, cur_h) = self.draft.ui.effective_dimensions();
        draw_rbox(frame, RectF::new(198.0, 388.0, 752.0, 60.0), sc, 8.0, Some(ui.stage_bg), None);
        let custom_sub = if self.draft.ui.win_size == WinSize::Custom {
            format!("{cur_w} × {cur_h}")
        } else {
            "拖动下方自由调节".to_string()
        };
        let sizes: [(WinSize, &str, &str); 4] = [
            (WinSize::Compact, "紧凑", "740 × 560"),
            (WinSize::Standard, "标准", "980 × 680（默认）"),
            (WinSize::Wide, "宽屏", "1180 × 740"),
            (WinSize::Custom, "自定义", &custom_sub),
        ];
        for (i, (ws, title, sub)) in sizes.into_iter().enumerate() {
            let r = tab2_winsize_seg_rect(i);
            let active = self.draft.ui.win_size == ws;
            let hovered = !winsize_locked && self.hover == Some(HoverTarget::WinSizeSeg(ws));
            if active {
                let bcol = if winsize_locked { ui.border_strong } else { ui.accent };
                draw_rbox(frame, r, sc, 7.0, Some(if winsize_locked { ui.surface } else { ui.win_bg }), Some((bcol, 1.6, Dash::Solid)));
            } else if hovered {
                draw_rbox(frame, r, sc, 7.0, Some(ui.surface_hover), None);
            }
            draw_text(
                frame,
                RectF::new(r.x, r.y + 6.0, r.w, 22.0),
                sc,
                title,
                13.0,
                if winsize_locked {
                    ui.text_muted
                } else if active {
                    ui.accent
                } else {
                    ui.text
                },
                !winsize_locked,
                Align::Center,
            );
            draw_text(
                frame,
                RectF::new(r.x, r.y + 28.0, r.w, 18.0),
                sc,
                sub,
                10.5,
                if !winsize_locked && active && ws == WinSize::Custom { ui.text_2 } else { ui.text_muted },
                false,
                Align::Center,
            );
        }

        // Divider between top segmented bar and bottom custom panel.
        frame.fill(RectF::new(204.0, 456.0, 740.0, 1.0).to_px(sc), ui.border);

        // Bottom-left: Width slider, Height slider, and Remember-size switch.
        // Row 1: Width (y: 468..500).
        draw_text(
            frame,
            RectF::new(204.0, 468.0, 64.0, 32.0),
            sc,
            "默认宽度",
            12.5,
            if width_locked { ui.text_muted } else { ui.text },
            false,
            Align::Left,
        );
        draw_slider(
            frame,
            tab2_width_track_rect(),
            sc,
            cur_w,
            WIN_W_MIN,
            WIN_W_MAX,
            !width_locked && self.hover == Some(HoverTarget::WidthSlider),
            !width_locked && matches!(self.drag, Some(DragState::WidthSlider)),
            width_locked,
            ui,
        );
        draw_step_btn(
            frame,
            tab2_width_dec_rect(),
            sc,
            false,
            !width_locked && self.hover == Some(HoverTarget::WidthDec),
            width_locked || cur_w <= WIN_W_MIN,
            ui,
        );
        self.paint_dim_pill(
            frame,
            tab2_width_pill_rect(),
            EditingField::Width,
            cur_w,
            !width_locked && self.hover == Some(HoverTarget::WidthPill),
            width_locked,
            ui,
            sc,
        );
        draw_step_btn(
            frame,
            tab2_width_inc_rect(),
            sc,
            true,
            !width_locked && self.hover == Some(HoverTarget::WidthInc),
            width_locked || cur_w >= WIN_W_MAX,
            ui,
        );

        // Row 2: Height (y: 510..542).
        draw_text(
            frame,
            RectF::new(204.0, 510.0, 64.0, 32.0),
            sc,
            "默认高度",
            12.5,
            if height_locked { ui.text_muted } else { ui.text },
            false,
            Align::Left,
        );
        draw_slider(
            frame,
            tab2_height_track_rect(),
            sc,
            cur_h,
            WIN_H_MIN,
            WIN_H_MAX,
            !height_locked && self.hover == Some(HoverTarget::HeightSlider),
            !height_locked && matches!(self.drag, Some(DragState::HeightSlider)),
            height_locked,
            ui,
        );
        draw_step_btn(
            frame,
            tab2_height_dec_rect(),
            sc,
            false,
            !height_locked && self.hover == Some(HoverTarget::HeightDec),
            height_locked || cur_h <= WIN_H_MIN,
            ui,
        );
        self.paint_dim_pill(
            frame,
            tab2_height_pill_rect(),
            EditingField::Height,
            cur_h,
            !height_locked && self.hover == Some(HoverTarget::HeightPill),
            height_locked,
            ui,
            sc,
        );
        draw_step_btn(
            frame,
            tab2_height_inc_rect(),
            sc,
            true,
            !height_locked && self.hover == Some(HoverTarget::HeightInc),
            height_locked || cur_h >= WIN_H_MAX,
            ui,
        );

        // Row 3: Remember window size & position toggle (y: 556..600).
        frame.fill(RectF::new(204.0, 551.0, 492.0, 1.0).to_px(sc), ui.border);
        let rem_row = tab2_remember_row_rect();
        if !remember_locked && self.hover == Some(HoverTarget::RememberWinSize) {
            draw_rbox(frame, rem_row, sc, 7.0, Some(ui.surface_hover), None);
        }
        draw_text(
            frame,
            RectF::new(206.0, 559.0, 376.0, 20.0),
            sc,
            "记忆上次手动拖拽的窗口尺寸与位置",
            12.2,
            if remember_locked { ui.text_muted } else { ui.text },
            false,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(206.0, 580.0, 442.0, 18.0),
            sc,
            "关闭后每次按空格均严格按上方设定尺寸在屏幕正居中打开",
            10.8,
            ui.text_muted,
            false,
            Align::Left,
        );
        if remember_locked {
            draw_lock_badge(frame, RectF::new(584.0, 570.5, 64.0, 17.0), sc, "管理员锁定", ui);
        }
        draw_toggle_state(
            frame,
            RectF::new(654.0, 568.0, 40.0, 22.0),
            sc,
            if self.draft.ui.remember_window_size { GroupState::AllOn } else { GroupState::AllOff },
            remember_locked,
            ui,
        );

        // Bottom-right: Real-time current-monitor proportion preview card (x: 720..946, y: 466..600).
        let pv = tab2_preview_card_rect();
        draw_rbox(frame, pv, sc, 9.0, Some(ui.win_bg), Some((ui.border, 1.0, Dash::Solid)));

        // Fit mini monitor frame to the real monitor's exact aspect ratio.
        let (mon_w, mon_h) = self.monitor_res;
        let aspect = (mon_w as f32 / mon_h.max(1) as f32).clamp(0.5, 3.0);
        let max_sw = 196.0_f32;
        let max_sh = 96.0_f32;
        let (sw, sh) = if max_sw / max_sh > aspect {
            (max_sh * aspect, max_sh)
        } else {
            (max_sw, max_sw / aspect)
        };
        let sx = pv.x + (pv.w - sw) * 0.5;
        let sy = pv.y + 8.0 + (max_sh - sh) * 0.5;
        let screen = RectF::new(sx, sy, sw, sh);
        draw_rbox(frame, screen, sc, 5.0, Some(ui.stage_bg), None);
        // Subtle taskbar strip along bottom of mini desktop.
        frame.fill(
            RectF::new(sx + 1.5, sy + sh - 5.5, sw - 3.0, 4.0).to_px(sc),
            mix(ui.stage_bg, ui.border_strong, 0.55),
        );
        draw_rbox(frame, screen, sc, 5.0, None, Some((ui.border_strong, 1.2, Dash::Solid)));

        // Centered proportional mini QView preview window using real monitor resolution + DPI.
        let dpi_scale = self.dpi.max(96) as f32 / 96.0;
        let uw = sw - 6.0;
        let uh = sh - 9.0;
        let phys_w = cur_w as f32 * dpi_scale;
        let phys_h = cur_h as f32 * dpi_scale;
        let w_frac = (phys_w / mon_w.max(1) as f32).clamp(0.15, 1.0);
        let h_frac = (phys_h / mon_h.max(1) as f32).clamp(0.15, 1.0);
        let mw = (w_frac * uw).clamp(32.0, uw);
        let mh = (h_frac * uh).clamp(24.0, uh);
        let mx = sx + (sw - mw) * 0.5;
        let my = sy + (sh - 5.0 - mh) * 0.5;
        let mini_win = RectF::new(mx, my, mw, mh);

        draw_rbox(
            frame,
            RectF::new(mx + 1.5, my + 2.0, mw, mh),
            sc,
            3.5,
            Some(ui.paper_shadow),
            None,
        );
        draw_rbox(frame, mini_win, sc, 3.5, Some(ui.popover_bg), None);
        let mini_bar_h = 8.0;
        draw_rbox(
            frame,
            RectF::new(mx + 0.5, my + 0.5, (mw - 1.0).max(2.0), mini_bar_h),
            sc,
            3.0,
            Some(ui.bar_bg),
            None,
        );
        frame.fill(RectF::new(mx + 1.0, my + 5.0, (mw - 2.0).max(2.0), 4.0).to_px(sc), ui.bar_bg);
        frame.fill(RectF::new(mx + 1.0, my + mini_bar_h + 1.0, (mw - 2.0).max(2.0), 1.0).to_px(sc), ui.border);
        draw_circle(frame, mx + 5.0, my + 5.0, 1.4, sc, ui.accent);
        if mw >= 44.0 {
            draw_circle(frame, mx + mw - 5.0, my + 5.0, 1.1, sc, ui.text_muted);
            draw_circle(frame, mx + mw - 9.5, my + 5.0, 1.1, sc, ui.text_muted);
        }
        draw_rbox(frame, mini_win, sc, 3.5, None, Some((ui.accent, 1.3, Dash::Solid)));

        let pct_w = ((phys_w / mon_w.max(1) as f32) * 100.0).round().clamp(1.0, 100.0) as i32;
        let pct_h = ((phys_h / mon_h.max(1) as f32) * 100.0).round().clamp(1.0, 100.0) as i32;
        let fits_inside = mw >= 58.0 && mh >= 30.0;
        if fits_inside {
            let dim_label = if mw >= 76.0 {
                format!("{cur_w} × {cur_h}")
            } else {
                format!("{cur_w}×{cur_h}")
            };
            draw_mono_text(
                frame,
                RectF::new(mx + 2.0, my + mini_bar_h + 1.5, mw - 4.0, mh - mini_bar_h - 2.5),
                sc,
                &dim_label,
                10.5,
                ui.accent,
                true,
                Align::Center,
            );
        } else {
            let bx = mx + 5.0;
            let bw = (mw - 10.0).max(8.0);
            draw_rbox(frame, RectF::new(bx, my + mini_bar_h + 5.0, bw * 0.72, 3.0), sc, 1.5, Some(ui.skel_strong), None);
            if mh >= 28.0 {
                draw_rbox(frame, RectF::new(bx, my + mini_bar_h + 11.0, bw * 0.52, 2.5), sc, 1.2, Some(ui.skel_mid), None);
            }
        }

        let caption = format!("当前屏幕 {mon_w} × {mon_h} · {pct_w}%×{pct_h}%");
        draw_text(
            frame,
            RectF::new(pv.x + 4.0, pv.y + 109.0, pv.w - 8.0, 18.0),
            sc,
            &caption,
            10.2,
            ui.text_muted,
            false,
            Align::Center,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_dim_pill(
        &self,
        frame: &mut Frame,
        pill: RectF,
        field: EditingField,
        val: i32,
        hovered: bool,
        locked: bool,
        ui: &UiColors,
        sc: f32,
    ) {
        let active_buf = if locked {
            None
        } else {
            self.editing
                .as_ref()
                .filter(|(f, _)| *f == field)
                .map(|(_, buf)| buf.as_str())
        };
        if let Some(buf) = active_buf {
            let fill = mix(ui.win_bg, ui.accent, if ui.dark { 0.08 } else { 0.03 });
            draw_rbox(frame, pill, sc, 6.0, Some(fill), Some((ui.accent, 1.8, Dash::Solid)));
            let style = TextStyle {
                size: (12.0 * sc).round().max(10.0) as i32,
                family: Family::Mono,
                bold: true,
                color: ui.text,
                align: Align::Center,
                ..TextStyle::default()
            };
            let text_w = if buf.is_empty() {
                0.0
            } else {
                self.gdi.text_width(buf, &style) as f32 / sc
            };
            if self.editing_select_all && !buf.is_empty() {
                let sel_w = (text_w + 6.0).min(pill.w - 8.0);
                let sel_r = RectF::new(pill.cx() - sel_w * 0.5, pill.y + 4.0, sel_w, pill.h - 8.0);
                draw_rbox(frame, sel_r, sc, 3.0, Some(ui.accent_soft), None);
            }
            if !buf.is_empty() {
                draw_mono_text(frame, pill, sc, buf, 12.0, ui.text, true, Align::Center);
            }
            if self.caret_visible {
                let caret_x = (pill.cx() + text_w * 0.5 + 1.5).min(pill.right() - 6.0);
                let caret = RectF::new(caret_x, pill.y + 5.0, 1.5, pill.h - 10.0);
                frame.fill(caret.to_px(sc), ui.accent);
            }
        } else {
            let fill = if locked { ui.surface } else { ui.win_bg };
            let border = if !locked && hovered {
                (ui.accent, 1.2, Dash::Solid)
            } else {
                (ui.border, 1.0, Dash::Solid)
            };
            draw_rbox(frame, pill, sc, 6.0, Some(fill), Some(border));
            draw_mono_text(
                frame,
                pill,
                sc,
                &format!("{val} px"),
                12.0,
                if locked { ui.text_muted } else { ui.text },
                !locked,
                Align::Center,
            );
        }
    }

    fn paint_tab_preview(&self, frame: &mut Frame, ui: &UiColors, sc: f32) {
        // Header (y: 54..84).
        draw_text(frame, RectF::new(190.0, 54.0, 200.0, 30.0), sc, "预览与格式", 15.0, ui.text, true, Align::Left);
        draw_text(
            frame,
            RectF::new(280.0, 56.0, 678.0, 28.0),
            sc,
            "配置 Office 引擎、阅读与启动习惯、第三方文件管理器兼容，以及本地缓存",
            11.5,
            ui.text_muted,
            false,
            Align::Left,
        );

        // Card 1: Document rendering, interaction & autostart toggles (y: 92..424, 6 rows × 54px + 8px pad).
        let card = tab3_card1_rect();
        draw_rbox(frame, card, sc, 10.0, Some(ui.bar_bg), Some((ui.border_strong, 1.0, Dash::Solid)));

        let rows: [(&str, &str, bool); 6] = [
            (
                "Office 精确打印页引擎（Word / PPTX）",
                "后台调用纯净无插件 Office 渲染原版打印页并本地缓存，兼顾秒开与零走样",
                self.draft.ui.docx_exact_mode,
            ),
            (
                "文档大纲栏默认展开",
                "打开含标题或书签的 Markdown、DOCX、PDF 时自动展开目录导航栏",
                self.draft.ui.toc_visible,
            ),
            (
                "Markdown 默认折叠 AI 思考链 (<think>)",
                "自动收起大模型导出文本中的思考过程与状态变量块，正文阅读更清爽",
                self.draft.ui.md_filter_ai,
            ),
            (
                "查看高清大图时自动隐藏顶栏",
                "预览图片时自动收起顶部操作栏，鼠标移至顶部边缘平滑显现",
                self.draft.ui.img_auto_hide_bar,
            ),
            (
                "音视频预览自动播放",
                "打开音频或视频文件时立即播放，关闭则停留首帧等待点击",
                self.draft.autoplay,
            ),
            (
                "开机自动启动 QView",
                "登录 Windows 时自动在后台驻留托盘，随时按空格极速预览",
                self.autostart_draft,
            ),
        ];

        for (i, (title, desc, on)) in rows.into_iter().enumerate() {
            let r = tab3_row_rect(i);
            let locked = self.preview_row_locked(i);
            if !locked && self.hover == Some(HoverTarget::PreviewRow(i)) {
                let inner = RectF::new(r.x + 4.0, r.y + 2.0, r.w - 8.0, r.h - 4.0);
                draw_rbox(frame, inner, sc, 7.0, Some(ui.surface_hover), None);
            }
            if i > 0 {
                frame.fill(RectF::new(r.x + 16.0, r.y, r.w - 32.0, 1.0).to_px(sc), ui.border);
            }
            let text_w = if locked { r.w - 170.0 } else { r.w - 110.0 };
            draw_text(
                frame,
                RectF::new(r.x + 20.0, r.y + 7.0, text_w, 20.0),
                sc,
                title,
                12.6,
                if locked { ui.text_muted } else { ui.text },
                !locked,
                Align::Left,
            );
            if i == 0 {
                let title_style = TextStyle {
                    size: (12.6 * sc).round().max(10.0) as i32,
                    family: Family::Sans,
                    bold: !locked,
                    color: ui.text,
                    align: Align::Left,
                    ..TextStyle::default()
                };
                let title_w = self.gdi.text_width(title, &title_style) as f32 / sc;
                let (badge_text, available) = self.office.badge();
                let badge_style = TextStyle {
                    size: (10.2 * sc).round().max(10.0) as i32,
                    family: Family::Sans,
                    bold: false,
                    color: ui.text,
                    align: Align::Center,
                    ..TextStyle::default()
                };
                let badge_text_w = self.gdi.text_width(badge_text, &badge_style) as f32 / sc;
                let badge_x = r.x + 20.0 + title_w + 8.0;
                let max_right = if locked { r.right() - 142.0 } else { r.right() - 74.0 };
                let avail_w = (max_right - badge_x).max(0.0);
                if avail_w >= 48.0 {
                    let badge_w = (badge_text_w + 14.0).min(avail_w);
                    let badge_r = RectF::new(badge_x, r.y + 8.0, badge_w, 18.0);
                    let (fg, bg, border_col) = if available {
                        let pine = Accent::Pine.color(ui.dark);
                        (
                            pine,
                            mix(ui.bar_bg, pine, if ui.dark { 0.18 } else { 0.11 }),
                            mix(ui.border, pine, if ui.dark { 0.36 } else { 0.28 }),
                        )
                    } else {
                        (ui.text_muted, ui.surface, ui.border_strong)
                    };
                    draw_rbox(frame, badge_r, sc, 9.0, Some(bg), Some((border_col, 1.0, Dash::Solid)));
                    draw_text(frame, badge_r, sc, badge_text, 10.2, fg, false, Align::Center);
                }
            }
            draw_text(
                frame,
                RectF::new(r.x + 20.0, r.y + 29.0, text_w, 18.0),
                sc,
                desc,
                11.0,
                ui.text_muted,
                false,
                Align::Left,
            );
            if locked {
                draw_lock_badge(
                    frame,
                    RectF::new(r.right() - 134.0, r.cy() - 8.5, 64.0, 17.0),
                    sc,
                    "管理员锁定",
                    ui,
                );
            }
            draw_toggle_state(
                frame,
                RectF::new(r.right() - 62.0, r.cy() - 11.0, 42.0, 22.0),
                sc,
                if on { GroupState::AllOn } else { GroupState::AllOff },
                locked,
                ui,
            );
        }

        // Card 2: Third-party file manager compatibility (y: 434..516, height 82px).
        let fm_card = tab3_fm_card_rect();
        draw_rbox(frame, fm_card, sc, 10.0, Some(ui.bar_bg), Some((ui.border_strong, 1.0, Dash::Solid)));
        let any_app_locked = THIRD_PARTY_MANAGERS
            .iter()
            .any(|&(_, key, _)| self.is_locked("apps", key));
        draw_text(
            frame,
            RectF::new(208.0, 443.0, 160.0, 20.0),
            sc,
            "第三方文件管理器兼容",
            12.6,
            ui.text,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(348.0, 444.0, if any_app_locked { 520.0 } else { 592.0 }, 18.0),
            sc,
            "开启后支持在下列文件管理器中按空格极速预览（保存后即时生效）",
            10.8,
            ui.text_muted,
            false,
            Align::Left,
        );
        if any_app_locked {
            draw_lock_badge(frame, RectF::new(876.0, 444.5, 64.0, 17.0), sc, "管理员锁定", ui);
        }

        for (i, &(fm, key, label)) in THIRD_PARTY_MANAGERS.iter().enumerate() {
            let r = tab3_fm_chip_rect(i);
            let on = self.draft.apps.on(fm);
            let locked = self.is_locked("apps", key);
            let hovered = !locked && self.hover == Some(HoverTarget::FileManagerChip(i));
            let fill = if locked {
                ui.surface
            } else if on {
                if hovered {
                    mix(ui.accent_soft, ui.accent, 0.08)
                } else {
                    ui.accent_soft
                }
            } else if hovered {
                ui.surface_hover
            } else {
                ui.win_bg
            };
            let border = if locked {
                (if on { ui.border_strong } else { ui.border }, 1.0, Dash::Solid)
            } else if on {
                (ui.accent, 1.5, Dash::Solid)
            } else if hovered {
                (ui.text_muted, 1.0, Dash::Solid)
            } else {
                (ui.border_strong, 1.0, Dash::Solid)
            };
            let fg = if locked {
                ui.text_muted
            } else if on || hovered {
                ui.text
            } else {
                ui.text_2
            };
            draw_rbox(frame, r, sc, 17.0, Some(fill), Some(border));

            let ind = RectF::new(r.x + 10.0, r.cy() - 7.5, 15.0, 15.0);
            if on {
                let dot_bg = if locked {
                    mix(ui.surface, ui.accent, 0.35)
                } else {
                    ui.accent
                };
                let check_fg = if locked {
                    mix(ui.win_bg, ui.border_strong, 0.38)
                } else {
                    ui.accent_fg
                };
                draw_rbox(frame, ind, sc, 7.5, Some(dot_bg), None);
                draw_checkmark(frame, ind, sc, check_fg);
            } else {
                let ring_col = if locked {
                    ui.border
                } else if hovered {
                    ui.text_muted
                } else {
                    ui.border_strong
                };
                draw_rbox(
                    frame,
                    ind,
                    sc,
                    7.5,
                    Some(if locked { ui.surface } else { ui.win_bg }),
                    Some((ring_col, 1.2, Dash::Solid)),
                );
                if hovered {
                    draw_circle(frame, ind.cx(), ind.cy(), 2.4, sc, ui.text_muted);
                }
            }
            draw_text(
                frame,
                RectF::new(r.x + 30.0, r.y, r.w - 38.0, r.h),
                sc,
                label,
                11.6,
                fg,
                on && !locked,
                Align::Left,
            );
        }

        // Card 3: Config file & local cache management (y: 526..614, height 88px = 2 × 44px).
        let mgmt = tab3_mgmt_card_rect();
        draw_rbox(frame, mgmt, sc, 10.0, Some(ui.bar_bg), Some((ui.border_strong, 1.0, Dash::Solid)));
        frame.fill(RectF::new(mgmt.x + 16.0, 570.0, mgmt.w - 32.0, 1.0).to_px(sc), ui.border);

        // Row 1 (y: 526..570): Config file path + Open button.
        ui_icons::draw(
            frame,
            RectF::new(mgmt.x + 18.0, 548.0 - 7.5, 15.0, 15.0).to_px(sc),
            UiIcon::DocMode,
            ui.text_muted,
            1.25 * sc,
        );
        let path_str = self
            .path
            .as_ref()
            .map(|p| format!("配置文件：{}", p.display()))
            .unwrap_or_else(|| "配置文件：使用内置默认配置".to_string());
        draw_text(
            frame,
            RectF::new(mgmt.x + 40.0, 526.0, mgmt.w - 178.0, 44.0),
            sc,
            &path_str,
            11.6,
            ui.text_2,
            false,
            Align::Left,
        );
        let open_btn = tab3_open_file_btn_rect();
        let open_hot = self.hover == Some(HoverTarget::OpenConfigFile);
        draw_rbox(
            frame,
            open_btn,
            sc,
            7.0,
            Some(if open_hot { ui.surface_hover } else { ui.win_bg }),
            Some((if open_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            open_btn,
            sc,
            "打开配置文件",
            11.4,
            if open_hot { ui.text } else { ui.text_2 },
            false,
            Align::Center,
        );

        // Row 2 (y: 570..614): Office exact-page cache stats + Clear button.
        ui_icons::draw(
            frame,
            RectF::new(mgmt.x + 18.0, 592.0 - 7.5, 15.0, 15.0).to_px(sc),
            UiIcon::Clean,
            ui.text_muted,
            1.25 * sc,
        );
        let cache_str = if self.word_cache.count == 0 {
            "Office 精确页缓存：暂无缓存文件".to_string()
        } else {
            format!(
                "Office 精确页缓存：{} 个文件，共 {}（上限 200 MB）",
                self.word_cache.count,
                format_bytes(self.word_cache.bytes),
            )
        };
        draw_text(
            frame,
            RectF::new(mgmt.x + 40.0, 570.0, mgmt.w - 178.0, 44.0),
            sc,
            &cache_str,
            11.6,
            ui.text_2,
            false,
            Align::Left,
        );
        let clear_btn = tab3_clear_cache_btn_rect();
        let clear_hot = self.hover == Some(HoverTarget::ClearWordCache);
        draw_rbox(
            frame,
            clear_btn,
            sc,
            7.0,
            Some(if clear_hot { ui.surface_hover } else { ui.win_bg }),
            Some((if clear_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            clear_btn,
            sc,
            "清理缓存",
            11.4,
            if clear_hot {
                ui.text
            } else if self.word_cache.count == 0 {
                ui.text_muted
            } else {
                ui.text_2
            },
            false,
            Align::Center,
        );
    }

    fn paint_tab_hotkeys_formats(&self, frame: &mut Frame, ui: &UiColors, sc: f32) {
        let keys_locked = self.is_locked("keys", "preview");
        let media_space_locked = self.is_locked("ui", "media_space_pause");
        let all_types_locked = (0..TYPE_GROUPS.len()).all(|i| self.type_group_all_locked(i));

        // Header (y: 54..84).
        draw_text(frame, RectF::new(190.0, 54.0, 120.0, 30.0), sc, "热键与格式", 15.0, ui.text, true, Align::Left);
        draw_text(
            frame,
            RectF::new(280.0, 56.0, 678.0, 28.0),
            sc,
            "自定义空格唤醒热键、视频播放按键行为，以及按类别开启或关闭文件预览",
            11.5,
            ui.text_muted,
            false,
            Align::Left,
        );

        // Card 1: Preview hotkey presets + interactive capture + video Space pause toggle (y: 92..244).
        let card1 = tab4_card1_rect();
        draw_rbox(frame, card1, sc, 10.0, Some(ui.bar_bg), Some((ui.border_strong, 1.0, Dash::Solid)));

        // Row 1 header + live status / capture guidance / validation hint.
        draw_text(
            frame,
            RectF::new(210.0, 104.0, 140.0, 20.0),
            sc,
            "唤醒与关闭预览热键",
            12.8,
            if keys_locked { ui.text_muted } else { ui.text },
            !keys_locked,
            Align::Left,
        );
        if keys_locked {
            draw_lock_badge(frame, RectF::new(344.0, 105.5, 64.0, 17.0), sc, "管理员锁定", ui);
        }
        let hint_r = RectF::new(416.0, 104.0, 522.0, 20.0);
        if keys_locked {
            let cur_lbl = format!("当前设定：{}", compact_hotkey_label(self.draft.preview_key));
            draw_text(frame, hint_r, sc, &cur_lbl, 11.2, ui.text_muted, false, Align::Right);
        } else if let Some(err) = &self.hotkey_error {
            let err_col = if ui.dark { Color::hex(0xF87171) } else { Color::hex(0xC62828) };
            draw_text(frame, hint_r, sc, err, 11.2, err_col, false, Align::Right);
        } else if self.capturing_hotkey {
            draw_text(
                frame,
                hint_r,
                sc,
                "请按下新组合键（支持 Ctrl / Shift / Alt + 按键，按 Esc 取消）",
                11.2,
                ui.accent,
                false,
                Align::Right,
            );
        } else {
            let cur_lbl = format!("当前设定：{}", compact_hotkey_label(self.draft.preview_key));
            draw_text(frame, hint_r, sc, &cur_lbl, 11.2, ui.text_muted, false, Align::Right);
        }

        // Row 1 pills: 5 presets + 1 interactive capture pill (y: 134..168).
        let mut matched_preset = false;
        for (i, (label, hk)) in HOTKEY_PRESETS.into_iter().enumerate() {
            let r = tab4_hotkey_preset_rect(i);
            let is_current = self.draft.preview_key == hk;
            if is_current {
                matched_preset = true;
            }
            let active = !self.capturing_hotkey && is_current;
            let hovered = !keys_locked && self.hover == Some(HoverTarget::HotkeyPreset(i));
            let fill = if keys_locked {
                ui.surface
            } else if active {
                ui.accent_soft
            } else if hovered {
                ui.surface_hover
            } else {
                ui.win_bg
            };
            let border = if keys_locked {
                (if active { ui.border_strong } else { ui.border }, 1.0, Dash::Solid)
            } else if active {
                (ui.accent, 1.6, Dash::Solid)
            } else if hovered {
                (ui.text_muted, 1.0, Dash::Solid)
            } else {
                (ui.border_strong, 1.0, Dash::Solid)
            };
            let fg = if keys_locked {
                ui.text_muted
            } else if active {
                ui.accent
            } else if hovered {
                ui.text
            } else {
                ui.text_2
            };
            draw_rbox(frame, r, sc, 8.0, Some(fill), Some(border));
            draw_text(frame, r, sc, label, 12.0, fg, active && !keys_locked, Align::Center);
        }

        let cap_r = tab4_hotkey_capture_rect();
        let cap_hot = !keys_locked && self.hover == Some(HoverTarget::HotkeyCapture);
        if !keys_locked && self.capturing_hotkey {
            let fill = mix(ui.win_bg, ui.accent, if ui.dark { 0.18 } else { 0.09 });
            draw_rbox(frame, cap_r, sc, 8.0, Some(fill), Some((ui.accent, 1.8, Dash::Solid)));
            draw_text(
                frame,
                cap_r,
                sc,
                "请按下新组合键... (Esc 取消)",
                11.4,
                ui.accent,
                true,
                Align::Center,
            );
        } else if !matched_preset {
            let custom_lbl = format!("自定义: {}", compact_hotkey_label(self.draft.preview_key));
            let fill = if keys_locked {
                ui.surface
            } else if cap_hot {
                mix(ui.accent_soft, ui.accent, 0.08)
            } else {
                ui.accent_soft
            };
            let border = if keys_locked {
                (ui.border_strong, 1.0, Dash::Solid)
            } else {
                (ui.accent, 1.6, Dash::Solid)
            };
            draw_rbox(frame, cap_r, sc, 8.0, Some(fill), Some(border));
            draw_text(
                frame,
                cap_r,
                sc,
                &custom_lbl,
                11.8,
                if keys_locked { ui.text_muted } else { ui.accent },
                !keys_locked,
                Align::Center,
            );
        } else {
            let fill = if keys_locked {
                ui.surface
            } else if cap_hot {
                ui.surface_hover
            } else {
                ui.win_bg
            };
            let border = (
                if keys_locked {
                    ui.border
                } else if cap_hot {
                    ui.accent
                } else {
                    ui.border_strong
                },
                1.1,
                Dash::Dash,
            );
            draw_rbox(frame, cap_r, sc, 8.0, Some(fill), Some(border));
            draw_text(
                frame,
                cap_r,
                sc,
                "自定义按键",
                12.0,
                if keys_locked {
                    ui.text_muted
                } else if cap_hot {
                    ui.text
                } else {
                    ui.text_2
                },
                false,
                Align::Center,
            );
        }

        // Divider + Row 2: Video Space-to-pause toggle (y: 182..244).
        frame.fill(RectF::new(206.0, 182.0, 736.0, 1.0).to_px(sc), ui.border);
        let row2 = tab4_media_space_row_rect();
        if !media_space_locked && self.hover == Some(HoverTarget::MediaSpacePause) {
            draw_rbox(frame, row2, sc, 7.0, Some(ui.surface_hover), None);
        }
        let row2_text_w = if media_space_locked { 606.0 } else { 668.0 };
        draw_text(
            frame,
            RectF::new(210.0, 193.0, row2_text_w, 20.0),
            sc,
            "视频播放时按空格暂停/继续",
            12.8,
            if media_space_locked { ui.text_muted } else { ui.text },
            !media_space_locked,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(210.0, 215.0, row2_text_w, 19.0),
            sc,
            "开启后看视频按空格切换暂停，按 Esc 关闭窗口；关闭则保持全格式空格关窗",
            11.2,
            ui.text_muted,
            false,
            Align::Left,
        );
        if media_space_locked {
            draw_lock_badge(frame, RectF::new(824.0, 205.0, 64.0, 17.0), sc, "管理员锁定", ui);
        }
        draw_toggle_state(
            frame,
            RectF::new(896.0, 202.5, 42.0, 22.0),
            sc,
            if self.draft.ui.media_space_pause {
                GroupState::AllOn
            } else {
                GroupState::AllOff
            },
            media_space_locked,
            ui,
        );

        // Card 2: File-type preview switches (3 cols × 4 rows = 12 compact capsule cards, y: 256..612).
        let card2 = tab4_card2_rect();
        draw_rbox(frame, card2, sc, 10.0, Some(ui.bar_bg), Some((ui.border_strong, 1.0, Dash::Solid)));

        draw_text(
            frame,
            RectF::new(208.0, 266.0, 90.0, 26.0),
            sc,
            "文件格式开关",
            12.8,
            ui.text,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(298.0, 267.0, if all_types_locked { 442.0 } else { 514.0 }, 24.0),
            sc,
            "关闭后按空格不再拦截该类文件，Markdown / SVG 关闭后按纯文本查看",
            11.0,
            ui.text_muted,
            false,
            Align::Left,
        );
        if all_types_locked {
            draw_lock_badge(frame, RectF::new(744.0, 270.5, 64.0, 17.0), sc, "管理员锁定", ui);
        }

        let enabled_count = (0..TYPE_GROUPS.len())
            .filter(|&i| type_group_state(self.draft.types, i) == GroupState::AllOn)
            .count();
        let can_enable_all = self.can_enable_all_types();
        draw_text(
            frame,
            RectF::new(812.0, 267.0, 48.0, 24.0),
            sc,
            &format!("{enabled_count}/{}", TYPE_GROUPS.len()),
            11.0,
            ui.text_muted,
            false,
            Align::Right,
        );

        let all_r = tab4_enable_all_rect();
        let all_hot = can_enable_all && self.hover == Some(HoverTarget::EnableAllTypes);
        let all_fill = if !can_enable_all {
            ui.surface
        } else if all_hot {
            ui.accent_soft
        } else {
            ui.win_bg
        };
        let all_border = if !can_enable_all {
            (ui.border, 1.0, Dash::Solid)
        } else if all_hot {
            (ui.accent, 1.1, Dash::Solid)
        } else {
            (ui.border_strong, 1.0, Dash::Solid)
        };
        let all_fg = if !can_enable_all {
            ui.text_muted
        } else if all_hot {
            ui.accent
        } else {
            ui.text
        };
        draw_rbox(frame, all_r, sc, 6.0, Some(all_fill), Some(all_border));
        draw_text(frame, all_r, sc, "全部开启", 11.2, all_fg, all_hot, Align::Center);

        frame.fill(RectF::new(206.0, 299.0, 736.0, 1.0).to_px(sc), ui.border);

        for (i, group) in TYPE_GROUPS.iter().enumerate() {
            let cell = tab4_type_group_rect(i);
            let state = type_group_state(self.draft.types, i);
            let all_locked = self.type_group_all_locked(i);
            let any_locked = self.type_group_any_locked(i);
            let hovered = !all_locked && self.hover == Some(HoverTarget::TypeGroup(i));
            let active_look = state != GroupState::AllOff;

            let fill = if all_locked {
                ui.surface
            } else if hovered {
                ui.surface_hover
            } else if active_look {
                ui.win_bg
            } else {
                ui.surface
            };
            let border = if all_locked {
                (ui.border, 1.0, Dash::Solid)
            } else if hovered {
                (if active_look { ui.accent } else { ui.text_muted }, 1.15, Dash::Solid)
            } else if state == GroupState::Partial {
                (mix(ui.border_strong, ui.accent, 0.55), 1.15, Dash::Solid)
            } else if state == GroupState::AllOn {
                (ui.border_strong, 1.0, Dash::Solid)
            } else {
                (ui.border, 1.0, Dash::Solid)
            };
            draw_rbox(frame, cell, sc, 8.0, Some(fill), Some(border));

            let has_bottom_badge = all_locked || any_locked || state == GroupState::Partial;
            let hint_w = if all_locked || any_locked {
                cell.w - 90.0
            } else {
                cell.w - 66.0
            };
            draw_text(
                frame,
                RectF::new(cell.x + 12.0, cell.y + 11.0, cell.w - 66.0, 20.0),
                sc,
                group.title,
                12.4,
                if all_locked || !active_look { ui.text_muted } else { ui.text },
                !all_locked && active_look,
                Align::Left,
            );
            draw_text(
                frame,
                RectF::new(cell.x + 12.0, cell.y + 34.0, hint_w, 18.0),
                sc,
                group.hint,
                10.8,
                ui.text_muted,
                false,
                Align::Left,
            );

            let toggle_y = if has_bottom_badge {
                cell.y + 12.0
            } else {
                cell.cy() - 10.0
            };
            draw_toggle_state(
                frame,
                RectF::new(cell.right() - 48.0, toggle_y, 36.0, 20.0),
                sc,
                state,
                all_locked,
                ui,
            );

            if all_locked {
                draw_lock_badge(
                    frame,
                    RectF::new(cell.right() - 74.0, cell.y + 38.0, 64.0, 16.0),
                    sc,
                    "管理员锁定",
                    ui,
                );
            } else if state == GroupState::Partial {
                let badge_w = if any_locked { 58.0 } else { 36.0 };
                let badge_x = cell.right() - 12.0 - badge_w;
                let badge_r = RectF::new(badge_x, cell.y + 38.0, badge_w, 16.0);
                let badge_lbl = if any_locked { "部分·锁定" } else { "部分" };
                draw_rbox(
                    frame,
                    badge_r,
                    sc,
                    8.0,
                    Some(ui.accent_soft),
                    Some((mix(ui.border, ui.accent, 0.35), 1.0, Dash::Solid)),
                );
                draw_text(frame, badge_r, sc, badge_lbl, 9.6, ui.accent, true, Align::Center);
            } else if any_locked {
                draw_lock_badge(
                    frame,
                    RectF::new(cell.right() - 68.0, cell.y + 38.0, 56.0, 16.0),
                    sc,
                    "部分锁定",
                    ui,
                );
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Tab 5: Extensions Center (`扩展中心`)

    fn paint_tab_extensions_chrome(
        &self,
        frame: &mut Frame,
        c_px: Rect,
        cap_px: i32,
        ui: &UiColors,
        sc: f32,
    ) {
        // Header (y: 54..84, aligned with Tabs 1-4).
        draw_text(
            frame,
            RectF::new(190.0, 54.0, 88.0, 30.0),
            sc,
            "扩展中心",
            15.0,
            ui.text,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(274.0, 56.0, 684.0, 28.0),
            sc,
            "统一管理主题包与格式插件；支持直接拖入 .qview-ext / .qview-theme 安装",
            11.5,
            ui.text_muted,
            false,
            Align::Left,
        );

        // Control toolbar (y: 92..126).
        let seg_track = tab5_seg_track_rect();
        draw_rbox(
            frame,
            seg_track,
            sc,
            8.0,
            Some(ui.stage_bg),
            Some((ui.border, 1.0, Dash::Solid)),
        );
        let inst_label = format!("已安装 ({})", self.installed_exts.len());
        let subtabs = [
            (ExtSubTab::Installed, inst_label.as_str()),
            (ExtSubTab::Discover, "发现商店"),
        ];
        for (sub, label) in subtabs {
            let r = tab5_subtab_rect(sub);
            let active = self.ext_subtab == sub;
            let hovered = !active && self.hover == Some(HoverTarget::ExtSubTab(sub));
            if active {
                draw_rbox(
                    frame,
                    r,
                    sc,
                    6.0,
                    Some(ui.win_bg),
                    Some((ui.border_strong, 1.0, Dash::Solid)),
                );
            } else if hovered {
                draw_rbox(frame, r, sc, 6.0, Some(ui.surface_hover), None);
            }
            draw_text(
                frame,
                r,
                sc,
                label,
                11.8,
                if active { ui.text } else { ui.text_2 },
                active,
                Align::Center,
            );
        }

        // Middle filter pills: 全部 | 主题 | 插件.
        let filters = [
            (ExtFilter::All, "全部"),
            (ExtFilter::Theme, "主题"),
            (ExtFilter::Plugin, "插件"),
        ];
        for (i, (flt, label)) in filters.into_iter().enumerate() {
            let r = tab5_filter_rect(i);
            let active = self.ext_filter == flt;
            let hovered = !active && self.hover == Some(HoverTarget::ExtFilter(flt));
            let fill = if active {
                ui.accent_soft
            } else if hovered {
                ui.surface_hover
            } else {
                ui.bar_bg
            };
            let border = if active {
                (ui.accent, 1.3, Dash::Solid)
            } else {
                (ui.border_strong, 1.0, Dash::Solid)
            };
            draw_rbox(frame, r, sc, 7.0, Some(fill), Some(border));
            draw_text(
                frame,
                r,
                sc,
                label,
                11.4,
                if active { ui.accent } else { ui.text_2 },
                active,
                Align::Center,
            );
        }

        // Right toolbar actions: [刷新 in Discover] + 导入本地包 + 打开目录.
        if self.ext_subtab == ExtSubTab::Discover {
            let loading = matches!(self.store_state, StoreState::Loading);
            let rf = tab5_refresh_btn_rect();
            let rf_hot = !loading && self.hover == Some(HoverTarget::ExtRefreshStore);
            draw_rbox(
                frame,
                rf,
                sc,
                7.0,
                Some(if loading {
                    ui.surface
                } else if rf_hot {
                    ui.surface_hover
                } else {
                    ui.win_bg
                }),
                Some((
                    if rf_hot { ui.accent } else { ui.border_strong },
                    1.0,
                    Dash::Solid,
                )),
            );
            draw_text(
                frame,
                rf,
                sc,
                if loading { "加载中" } else { "刷新" },
                11.2,
                if loading {
                    ui.text_muted
                } else if rf_hot {
                    ui.accent
                } else {
                    ui.text_2
                },
                false,
                Align::Center,
            );
        }

        let imp = tab5_import_btn_rect();
        let imp_hot = self.hover == Some(HoverTarget::ExtImportLocal);
        draw_rbox(
            frame,
            imp,
            sc,
            7.0,
            Some(if imp_hot { ui.surface_hover } else { ui.win_bg }),
            Some((if imp_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            imp,
            sc,
            "导入本地包",
            11.4,
            if imp_hot { ui.accent } else { ui.text },
            imp_hot,
            Align::Center,
        );

        let fld = tab5_folder_btn_rect();
        let fld_hot = self.hover == Some(HoverTarget::ExtOpenFolder);
        draw_rbox(
            frame,
            fld,
            sc,
            7.0,
            Some(if fld_hot { ui.surface_hover } else { ui.win_bg }),
            Some((if fld_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            fld,
            sc,
            "打开目录",
            11.4,
            if fld_hot { ui.accent } else { ui.text_2 },
            false,
            Align::Center,
        );

        // Optional inline Plugin SHA-256 Trust Confirmation Banner (y: 136..218).
        if let Some(pt) = &self.pending_trust {
            let b = tab5_trust_banner_rect();
            let (bg, border, title_col, body_col, btn_bg, btn_hover) = if ui.dark {
                (
                    Color::hex(0x2B2314),
                    Color::hex(0xD97706),
                    Color::hex(0xFBBF24),
                    Color::hex(0xE5C07B),
                    Color::hex(0xD97706),
                    Color::hex(0xB45309),
                )
            } else {
                (
                    Color::hex(0xFFFBEB),
                    Color::hex(0xD97706),
                    Color::hex(0x92400E),
                    Color::hex(0x78350F),
                    Color::hex(0xB45309),
                    Color::hex(0x92400E),
                )
            };
            draw_rbox(frame, b, sc, 9.0, Some(bg), Some((border, 1.3, Dash::Solid)));
            draw_rbox(
                frame,
                RectF::new(b.x + 1.0, b.y + 8.0, 4.0, b.h - 16.0),
                sc,
                2.0,
                Some(border),
                None,
            );

            let line1_raw = format!("安全确认 · 格式插件将执行本地转换脚本：{} (v{})", pt.name, pt.version);
            let line1 = self.truncate_text(&line1_raw, 554.0, 12.2, Family::Sans, true);
            draw_text(
                frame,
                RectF::new(b.x + 16.0, b.y + 8.0, 556.0, 20.0),
                sc,
                &line1,
                12.2,
                title_col,
                true,
                Align::Left,
            );

            let exts_str = if pt.extensions.is_empty() {
                "无声明后缀".to_string()
            } else {
                pt.extensions.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(", ")
            };
            let line2_raw = format!("声明后缀：{exts_str}   ·   入口文件：{}", pt.entry);
            let line2 = self.truncate_text(&line2_raw, 554.0, 11.0, Family::Sans, false);
            draw_text(
                frame,
                RectF::new(b.x + 16.0, b.y + 31.0, 556.0, 18.0),
                sc,
                &line2,
                11.0,
                body_col,
                false,
                Align::Left,
            );

            let sha_raw = format!("SHA-256: {}", pt.sha256);
            let sha_line = self.truncate_text(&sha_raw, 554.0, 10.2, Family::Mono, false);
            draw_mono_text(
                frame,
                RectF::new(b.x + 16.0, b.y + 53.0, 556.0, 18.0),
                sc,
                &sha_line,
                10.2,
                body_col,
                false,
                Align::Left,
            );

            let ok_r = tab5_trust_approve_rect();
            let ok_hot = self.hover == Some(HoverTarget::ExtTrustApprove);
            draw_rbox(
                frame,
                ok_r,
                sc,
                7.0,
                Some(if ok_hot { btn_hover } else { btn_bg }),
                None,
            );
            draw_text(frame, ok_r, sc, "信任并安装", 11.8, Color::WHITE, true, Align::Center);

            let can_r = tab5_trust_cancel_rect();
            let can_hot = self.hover == Some(HoverTarget::ExtTrustCancel);
            draw_rbox(
                frame,
                can_r,
                sc,
                7.0,
                Some(if can_hot { ui.surface_hover } else { ui.win_bg }),
                Some((ui.border_strong, 1.0, Dash::Solid)),
            );
            draw_text(frame, can_r, sc, "取消", 11.6, ui.text_2, false, Align::Center);
        }

        // Complete the rounded card container around the clipped `doc_rect` viewport.
        draw_top_rounded_cap(frame, Rect::new(c_px.x, c_px.y, c_px.w, cap_px), cap_px as f32, ui.stage_bg);
        draw_bottom_rounded_cap(
            frame,
            Rect::new(c_px.x, c_px.bottom() - cap_px, c_px.w, cap_px),
            cap_px as f32,
            ui.stage_bg,
        );
        let (outline_col, outline_w, outline_dash) = if self.drag_hover {
            (ui.accent, (2.0 * sc).max(1.5), Dash::Dash)
        } else {
            (ui.border_strong, (1.0 * sc).max(1.0), Dash::Solid)
        };
        rounded_box(frame, c_px, EXT_CAP_H * sc, None, Some((outline_col, outline_w, outline_dash)));

        // Clean 6px rounded scrollbar thumb ONLY when card count exceeds viewport height.
        if let Some((_, thumb)) = self.ext_scrollbar_rects() {
            let hot = self.hover == Some(HoverTarget::ExtScrollbar)
                || matches!(self.drag, Some(DragState::ExtScrollbar { .. }));
            draw_rbox(
                frame,
                thumb,
                sc,
                3.0,
                Some(if hot { ui.scroll_thumb_hover } else { ui.scroll_thumb }),
                None,
            );
        }
    }

    fn build_ext_list_frame(&self, ui: &UiColors, sc: f32, doc_w: i32, doc_h: i32) -> Frame {
        let mut frame = Frame::new(
            ui.stage_bg,
            Size { width: doc_w, height: doc_h },
            Steps { line_x: 1, line_y: 1, page_y: 1, wheel_y: 1 },
        );
        let clip = self.ext_list_clip_rect();
        let local_clip = RectF::new(0.0, 0.0, clip.w, clip.h);

        match self.ext_subtab {
            ExtSubTab::Installed => {
                if self.installed_exts.is_empty() {
                    self.paint_ext_empty_installed(&mut frame, local_clip, ui, sc);
                    return frame;
                }
                let indices = self.filtered_installed_indices();
                if indices.is_empty() {
                    self.paint_ext_filtered_empty(&mut frame, local_clip, true, ui, sc);
                    return frame;
                }
                for (vis_idx, real_idx) in indices.into_iter().enumerate() {
                    let card_win = self.ext_card_rect(vis_idx);
                    let card = RectF::new(card_win.x - clip.x, card_win.y - clip.y, card_win.w, card_win.h);
                    if card.bottom() < -4.0 || card.y > local_clip.h + 4.0 {
                        continue;
                    }
                    if let Some(ext) = self.installed_exts.get(real_idx) {
                        self.paint_installed_ext_card(&mut frame, card, real_idx, ext, ui, sc);
                    }
                }
            }
            ExtSubTab::Discover => match &self.store_state {
                StoreState::Idle | StoreState::Loading => {
                    draw_text(
                        &mut frame,
                        RectF::new(40.0, local_clip.cy() - 24.0, local_clip.w - 80.0, 24.0),
                        sc,
                        "正在连接在线扩展商店...",
                        13.5,
                        ui.text,
                        true,
                        Align::Center,
                    );
                    draw_text(
                        &mut frame,
                        RectF::new(40.0, local_clip.cy() + 6.0, local_clip.w - 80.0, 20.0),
                        sc,
                        "依次尝试 GitHub Raw 与 jsDelivr CDN 镜像源（仅 HTTPS 传输）",
                        11.4,
                        ui.text_muted,
                        false,
                        Align::Center,
                    );
                }
                StoreState::Error(err) => {
                    draw_text(
                        &mut frame,
                        RectF::new(40.0, local_clip.cy() - 52.0, local_clip.w - 80.0, 24.0),
                        sc,
                        "暂时无法加载在线扩展商店",
                        13.8,
                        ui.text,
                        true,
                        Align::Center,
                    );
                    let err_line = self.truncate_text(err, local_clip.w - 120.0, 11.2, Family::Sans, false);
                    draw_text(
                        &mut frame,
                        RectF::new(60.0, local_clip.cy() - 22.0, local_clip.w - 120.0, 20.0),
                        sc,
                        &err_line,
                        11.2,
                        ui.text_muted,
                        false,
                        Align::Center,
                    );
                    draw_text(
                        &mut frame,
                        RectF::new(60.0, local_clip.cy() + 1.0, local_clip.w - 120.0, 18.0),
                        sc,
                        "您仍可直接拖入本地 .qview-ext 或 .qview-theme 文件安装",
                        10.8,
                        ui.text_muted,
                        false,
                        Align::Center,
                    );
                    let retry_r = tab5_store_retry_rect(local_clip);
                    let retry_hot = self.hover == Some(HoverTarget::ExtStoreRetry);
                    let retry_bg = if retry_hot {
                        mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.12)
                    } else {
                        ui.accent
                    };
                    draw_rbox(&mut frame, retry_r, sc, 7.0, Some(retry_bg), None);
                    draw_text(&mut frame, retry_r, sc, "重试加载", 11.8, ui.accent_fg, true, Align::Center);
                }
                StoreState::Loaded(items) => {
                    let indices = self.filtered_store_indices();
                    if indices.is_empty() {
                        self.paint_ext_filtered_empty(&mut frame, local_clip, false, ui, sc);
                        return frame;
                    }
                    for (vis_idx, real_idx) in indices.into_iter().enumerate() {
                        let card_win = self.ext_card_rect(vis_idx);
                        let card = RectF::new(card_win.x - clip.x, card_win.y - clip.y, card_win.w, card_win.h);
                        if card.bottom() < -4.0 || card.y > local_clip.h + 4.0 {
                            continue;
                        }
                        if let Some(item) = items.get(real_idx) {
                            self.paint_store_item_card(&mut frame, card, real_idx, item, ui, sc);
                        }
                    }
                }
            },
        }
        frame
    }

    fn paint_ext_empty_installed(&self, frame: &mut Frame, local_clip: RectF, ui: &UiColors, sc: f32) {
        let icon_r = RectF::new(local_clip.cx() - 24.0, local_clip.cy() - 86.0, 48.0, 48.0);
        draw_drop_zone_icon(frame, icon_r, sc, ui.text_muted);

        draw_text(
            frame,
            RectF::new(40.0, local_clip.cy() - 28.0, local_clip.w - 80.0, 24.0),
            sc,
            "暂无已安装扩展",
            14.0,
            ui.text,
            true,
            Align::Center,
        );
        draw_text(
            frame,
            RectF::new(40.0, local_clip.cy() + 2.0, local_clip.w - 80.0, 22.0),
            sc,
            "将 .qview-ext 或 .qview-theme 拖入此处，或切换到「发现商店」一键安装",
            11.6,
            ui.text_muted,
            false,
            Align::Center,
        );

        let cta = tab5_empty_discover_rect(local_clip);
        let cta_hot = self.hover == Some(HoverTarget::ExtEmptyDiscover);
        let cta_bg = if cta_hot {
            mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.12)
        } else {
            ui.accent
        };
        draw_rbox(frame, cta, sc, 7.0, Some(cta_bg), None);
        draw_text(frame, cta, sc, "浏览发现商店", 12.0, ui.accent_fg, true, Align::Center);

        let imp = tab5_empty_import_rect(local_clip);
        let imp_hot = self.hover == Some(HoverTarget::ExtEmptyImport);
        draw_rbox(
            frame,
            imp,
            sc,
            7.0,
            Some(if imp_hot { ui.surface_hover } else { ui.win_bg }),
            Some((if imp_hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            imp,
            sc,
            "导入本地扩展",
            11.8,
            if imp_hot { ui.accent } else { ui.text },
            false,
            Align::Center,
        );
    }

    fn paint_ext_filtered_empty(
        &self,
        frame: &mut Frame,
        local_clip: RectF,
        is_installed: bool,
        ui: &UiColors,
        sc: f32,
    ) {
        let msg = if is_installed {
            "当前筛选分类下暂无已安装扩展"
        } else {
            "当前筛选分类下暂无可发现的扩展"
        };
        draw_text(
            frame,
            RectF::new(40.0, local_clip.cy() - 18.0, local_clip.w - 80.0, 24.0),
            sc,
            msg,
            13.0,
            ui.text_muted,
            false,
            Align::Center,
        );
        let btn = tab5_filter_show_all_rect(local_clip);
        let hot = self.hover == Some(HoverTarget::ExtFilterShowAll);
        draw_rbox(
            frame,
            btn,
            sc,
            7.0,
            Some(if hot { ui.surface_hover } else { ui.win_bg }),
            Some((if hot { ui.accent } else { ui.border_strong }, 1.0, Dash::Solid)),
        );
        draw_text(
            frame,
            btn,
            sc,
            "查看全部",
            11.6,
            if hot { ui.accent } else { ui.text },
            false,
            Align::Center,
        );
    }

    fn paint_ext_swatches(&self, frame: &mut Frame, start_x: f32, cy: f32, swatches: &[Color], ui: &UiColors, sc: f32) {
        for (i, &col) in swatches.iter().take(5).enumerate() {
            let cx = start_x + i as f32 * 14.0;
            let dot = RectF::new(cx - 5.5, cy - 5.5, 11.0, 11.0);
            draw_rbox(
                frame,
                dot,
                sc,
                5.5,
                Some(col),
                Some((ui.border_strong, 0.9, Dash::Solid)),
            );
        }
    }

    fn paint_ext_chips(
        &self,
        frame: &mut Frame,
        mut x: f32,
        y: f32,
        max_right: f32,
        exts: &[String],
        ui: &UiColors,
        sc: f32,
    ) {
        let style = TextStyle {
            size: (9.8 * sc).round().max(9.0) as i32,
            family: Family::Mono,
            ..TextStyle::default()
        };
        let mut shown = 0usize;
        for ext in exts.iter().take(4) {
            let lbl = format!(".{ext}");
            let w = ((self.gdi.text_width(&lbl, &style) as f32 / sc) + 10.0).clamp(28.0, 74.0);
            if x + w > max_right {
                break;
            }
            let chip = RectF::new(x, y, w, 18.0);
            draw_rbox(frame, chip, sc, 5.0, Some(ui.surface), Some((ui.border, 0.9, Dash::Solid)));
            draw_mono_text(frame, chip, sc, &lbl, 9.8, ui.text_2, false, Align::Center);
            x += w + 5.0;
            shown += 1;
        }
        let remain = exts.len().saturating_sub(shown);
        if remain > 0 && x + 28.0 <= max_right {
            let more = RectF::new(x, y, 28.0, 18.0);
            draw_rbox(frame, more, sc, 5.0, Some(ui.surface), None);
            draw_mono_text(frame, more, sc, &format!("+{remain}"), 9.6, ui.text_muted, false, Align::Center);
        }
    }

    fn paint_installed_ext_card(
        &self,
        frame: &mut Frame,
        card: RectF,
        real_idx: usize,
        ext: &InstalledExt,
        ui: &UiColors,
        sc: f32,
    ) {
        let is_active_theme = ext.manifest.theme.is_some() && self.draft.ui.custom_theme == ext.manifest.id;
        let is_bundle = ext.manifest.kind == ExtKind::Bundle;
        let has_theme = ext.manifest.theme.is_some();
        let has_plugin = ext.manifest.plugin.is_some();
        let theme_locked = self.is_locked("ui", "custom_theme");

        let border = if is_active_theme {
            (ui.accent, 1.6, Dash::Solid)
        } else {
            (ui.border_strong, 1.0, Dash::Solid)
        };
        draw_rbox(frame, card, sc, 9.0, Some(ui.win_bg), Some(border));

        // Top row (y + 10..28): palette swatches or plugin pill + extension chips.
        if let Some(colors) = ext.manifest.theme {
            let sw = colors.swatches();
            self.paint_ext_swatches(frame, card.x + 17.5, card.y + 19.0, &sw, ui, sc);
            if let Some(ref spec) = ext.manifest.plugin {
                self.paint_ext_chips(frame, card.x + 92.0, card.y + 10.0, card.right() - 72.0, &spec.extensions, ui, sc);
            }
            let tag = if is_bundle { "组合扩展" } else { "主题包" };
            let tag_r = RectF::new(card.right() - 66.0, card.y + 10.0, 54.0, 18.0);
            draw_rbox(
                frame,
                tag_r,
                sc,
                9.0,
                Some(if is_active_theme { ui.accent_soft } else { ui.surface }),
                None,
            );
            draw_text(
                frame,
                tag_r,
                sc,
                tag,
                9.8,
                if is_active_theme { ui.accent } else { ui.text_muted },
                is_active_theme,
                Align::Center,
            );
        } else {
            let pill_r = RectF::new(card.x + 12.0, card.y + 10.0, 56.0, 18.0);
            draw_rbox(frame, pill_r, sc, 9.0, Some(ui.accent_soft), None);
            draw_text(frame, pill_r, sc, "格式插件", 9.8, ui.accent, true, Align::Center);
            if let Some(ref spec) = ext.manifest.plugin {
                self.paint_ext_chips(frame, card.x + 74.0, card.y + 10.0, card.right() - 12.0, &spec.extensions, ui, sc);
            }
        }

        // Middle row: Name + vX.Y · Author.
        let meta_raw = format!("v{} · {}", ext.manifest.version, ext.manifest.author);
        let meta = self.truncate_text(&meta_raw, 132.0, 10.4, Family::Sans, false);
        let name = self.truncate_text(&ext.manifest.name, 204.0, 12.8, Family::Sans, true);
        let name_col = if has_plugin && !has_theme && !ext.enabled {
            ui.text_muted
        } else {
            ui.text
        };
        draw_text(
            frame,
            RectF::new(card.x + 12.0, card.y + 31.0, 206.0, 20.0),
            sc,
            &name,
            12.8,
            name_col,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(card.right() - 144.0, card.y + 32.0, 132.0, 18.0),
            sc,
            &meta,
            10.4,
            ui.text_muted,
            false,
            Align::Right,
        );

        // Description row.
        let desc_src = if ext.manifest.description.trim().is_empty() {
            if has_plugin {
                "本地格式转换插件扩展"
            } else {
                "自定义界面配色主题扩展"
            }
        } else {
            ext.manifest.description.as_str()
        };
        let desc = self.truncate_text(desc_src, card.w - 24.0, 11.0, Family::Sans, false);
        draw_text(
            frame,
            RectF::new(card.x + 12.0, card.y + 52.0, card.w - 24.0, 17.0),
            sc,
            &desc,
            11.0,
            ui.text_2,
            false,
            Align::Left,
        );

        // Bottom row: Status / toggles / Apply + Uninstall.
        if has_theme {
            if is_bundle && has_plugin {
                let sw_r = ext_card_plugin_toggle_rect(card, true);
                draw_toggle_state(
                    frame,
                    sw_r,
                    sc,
                    if ext.enabled { GroupState::AllOn } else { GroupState::AllOff },
                    false,
                    ui,
                );
                draw_text(
                    frame,
                    RectF::new(sw_r.right() + 6.0, card.y + 75.0, 120.0, 20.0),
                    sc,
                    if ext.enabled { "插件已启用" } else { "插件已停用" },
                    10.4,
                    ui.text_muted,
                    false,
                    Align::Left,
                );
            } else {
                let mode_tag = if ext.manifest.theme.is_some_and(|c| c.dark) {
                    "深色主题 · 纯配色"
                } else {
                    "浅色主题 · 纯配色"
                };
                draw_text(
                    frame,
                    RectF::new(card.x + 12.0, card.y + 75.0, 196.0, 20.0),
                    sc,
                    mode_tag,
                    10.4,
                    ui.text_muted,
                    false,
                    Align::Left,
                );
            }

            let apply_r = ext_card_theme_btn_rect(card);
            let apply_hot = !theme_locked && self.hover == Some(HoverTarget::ExtCardPrimary(real_idx));
            if is_active_theme {
                let fill = if theme_locked {
                    ui.surface
                } else if apply_hot {
                    mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.12)
                } else {
                    ui.accent
                };
                draw_rbox(frame, apply_r, sc, 6.0, Some(fill), None);
                draw_text(
                    frame,
                    apply_r,
                    sc,
                    "当前使用",
                    11.0,
                    if theme_locked { ui.text_muted } else { ui.accent_fg },
                    true,
                    Align::Center,
                );
            } else {
                let fill = if theme_locked {
                    ui.surface
                } else if apply_hot {
                    ui.accent_soft
                } else {
                    ui.surface
                };
                let brd = if theme_locked {
                    (ui.border, 1.0, Dash::Solid)
                } else if apply_hot {
                    (ui.accent, 1.2, Dash::Solid)
                } else {
                    (ui.border_strong, 1.0, Dash::Solid)
                };
                draw_rbox(frame, apply_r, sc, 6.0, Some(fill), Some(brd));
                draw_text(
                    frame,
                    apply_r,
                    sc,
                    "应用",
                    11.2,
                    if theme_locked {
                        ui.text_muted
                    } else if apply_hot {
                        ui.accent
                    } else {
                        ui.text
                    },
                    apply_hot,
                    Align::Center,
                );
            }
        } else if has_plugin {
            let status_txt = if ext.trusted_entry_sha256.is_none() {
                "缺少信任指纹，请重新安装".to_string()
            } else if ext.enabled {
                let out_lbl = ext
                    .manifest
                    .plugin
                    .as_ref()
                    .map(|p| p.output.label())
                    .unwrap_or("文档");
                format!("已启用 · 输出 {out_lbl}")
            } else {
                "已停用".to_string()
            };
            let status_col = if ext.trusted_entry_sha256.is_none() {
                if ui.dark { Color::hex(0xFBBF24) } else { Color::hex(0xB45309) }
            } else {
                ui.text_muted
            };
            draw_text(
                frame,
                RectF::new(card.x + 12.0, card.y + 75.0, 224.0, 20.0),
                sc,
                &status_txt,
                10.4,
                status_col,
                false,
                Align::Left,
            );
            let sw_r = ext_card_plugin_toggle_rect(card, false);
            draw_toggle_state(
                frame,
                sw_r,
                sc,
                if ext.enabled { GroupState::AllOn } else { GroupState::AllOff },
                false,
                ui,
            );
        }

        // Bottom-right "卸载" button.
        let un_r = ext_card_uninstall_btn_rect(card);
        let un_hot = self.hover == Some(HoverTarget::ExtCardUninstall(real_idx));
        let danger_fg = if un_hot {
            Color::WHITE
        } else {
            ui.text_muted
        };
        let un_fill = if un_hot { ui.danger_hover } else { ui.win_bg };
        let un_border = if un_hot { ui.danger_hover } else { ui.border_strong };
        draw_rbox(frame, un_r, sc, 6.0, Some(un_fill), Some((un_border, 1.0, Dash::Solid)));
        draw_text(frame, un_r, sc, "卸载", 11.0, danger_fg, un_hot, Align::Center);
    }

    fn paint_store_item_card(
        &self,
        frame: &mut Frame,
        card: RectF,
        real_idx: usize,
        item: &StoreItem,
        ui: &UiColors,
        sc: f32,
    ) {
        let installed = self.installed_exts.iter().find(|e| e.manifest.id == item.id);
        let installing = self.installing_ids.contains(&item.id);
        let is_up_to_date = installed.is_some_and(|e| e.manifest.version == item.version);

        draw_rbox(
            frame,
            card,
            sc,
            9.0,
            Some(ui.win_bg),
            Some((ui.border_strong, 1.0, Dash::Solid)),
        );

        // Top row: swatches (theme) or plugin pill + extension chips.
        if item.kind.has_theme() && !item.swatches.is_empty() {
            self.paint_ext_swatches(frame, card.x + 17.5, card.y + 19.0, &item.swatches, ui, sc);
            if !item.extensions.is_empty() {
                self.paint_ext_chips(frame, card.x + 92.0, card.y + 10.0, card.right() - 72.0, &item.extensions, ui, sc);
            }
            let tag_r = RectF::new(card.right() - 66.0, card.y + 10.0, 54.0, 18.0);
            draw_rbox(frame, tag_r, sc, 9.0, Some(ui.surface), None);
            draw_text(frame, tag_r, sc, item.kind.label(), 9.8, ui.text_muted, false, Align::Center);
        } else {
            let pill_r = RectF::new(card.x + 12.0, card.y + 10.0, 56.0, 18.0);
            draw_rbox(frame, pill_r, sc, 9.0, Some(ui.accent_soft), None);
            draw_text(frame, pill_r, sc, item.kind.label(), 9.8, ui.accent, true, Align::Center);
            self.paint_ext_chips(frame, card.x + 74.0, card.y + 10.0, card.right() - 12.0, &item.extensions, ui, sc);
        }

        // Middle row: Name + vX.Y · Author.
        let meta_raw = format!("v{} · {}", item.version, item.author);
        let meta = self.truncate_text(&meta_raw, 132.0, 10.4, Family::Sans, false);
        let name = self.truncate_text(&item.name, 204.0, 12.8, Family::Sans, true);
        draw_text(
            frame,
            RectF::new(card.x + 12.0, card.y + 31.0, 206.0, 20.0),
            sc,
            &name,
            12.8,
            ui.text,
            true,
            Align::Left,
        );
        draw_text(
            frame,
            RectF::new(card.right() - 144.0, card.y + 32.0, 132.0, 18.0),
            sc,
            &meta,
            10.4,
            ui.text_muted,
            false,
            Align::Right,
        );

        // Description row.
        let desc = self.truncate_text(&item.description, card.w - 24.0, 11.0, Family::Sans, false);
        draw_text(
            frame,
            RectF::new(card.x + 12.0, card.y + 52.0, card.w - 24.0, 17.0),
            sc,
            &desc,
            11.0,
            ui.text_2,
            false,
            Align::Left,
        );

        // Bottom row: size & security note + Install / Installed / Downloading button.
        let size_part = if item.size_bytes > 0 {
            format!("{} · ", format_bytes(item.size_bytes))
        } else {
            String::new()
        };
        let sec_hint = if item.kind.has_plugin() {
            format!("{size_part}需 SHA-256 信任确认")
        } else {
            format!("{size_part}纯配色免执行")
        };
        draw_text(
            frame,
            RectF::new(card.x + 12.0, card.y + 75.0, 240.0, 20.0),
            sc,
            &sec_hint,
            10.4,
            ui.text_muted,
            false,
            Align::Left,
        );

        let btn = ext_card_store_btn_rect(card);
        let hot = self.hover == Some(HoverTarget::ExtCardPrimary(real_idx));
        if installing {
            draw_rbox(frame, btn, sc, 6.0, Some(ui.surface), Some((ui.border, 1.0, Dash::Solid)));
            draw_text(frame, btn, sc, "下载中...", 11.0, ui.text_muted, false, Align::Center);
        } else if is_up_to_date {
            draw_rbox(frame, btn, sc, 6.0, Some(ui.surface), Some((ui.border, 1.0, Dash::Solid)));
            draw_text(frame, btn, sc, "已安装", 11.0, ui.text_muted, false, Align::Center);
        } else if installed.is_some() {
            let fill = if hot { ui.accent } else { ui.accent_soft };
            let fg = if hot { ui.accent_fg } else { ui.accent };
            draw_rbox(frame, btn, sc, 6.0, Some(fill), Some((ui.accent, 1.1, Dash::Solid)));
            draw_text(frame, btn, sc, "更新扩展", 11.2, fg, true, Align::Center);
        } else {
            let fill = if hot {
                mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.12)
            } else {
                ui.accent
            };
            draw_rbox(frame, btn, sc, 6.0, Some(fill), None);
            draw_text(frame, btn, sc, "一键安装", 11.2, ui.accent_fg, true, Align::Center);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Hit Testing & Pointer / FLIP Drag Logic

impl Customizer {
    fn hit_test(&self, x: f32, y: f32) -> Option<HoverTarget> {
        if self.confirm_close {
            if modal_save_rect().contains(x, y) {
                return Some(HoverTarget::ModalSaveClose);
            }
            if modal_discard_rect().contains(x, y) {
                return Some(HoverTarget::ModalDiscard);
            }
            if modal_cancel_rect().contains(x, y) {
                return Some(HoverTarget::ModalCancel);
            }
            return None;
        }
        if self.show_about {
            if about_license_rect().contains(x, y) {
                return Some(HoverTarget::AboutLicense);
            }
            if about_notices_rect().contains(x, y) {
                return Some(HoverTarget::AboutNotices);
            }
            if about_close_rect().contains(x, y) {
                return Some(HoverTarget::AboutClose);
            }
            return None;
        }
        if topbar_close_rect().contains(x, y) {
            return Some(HoverTarget::Close);
        }
        if topbar_min_rect().contains(x, y) {
            return Some(HoverTarget::Minimize);
        }
        if footer_save_rect().contains(x, y) {
            return Some(HoverTarget::Save);
        }
        if footer_discard_rect().contains(x, y) {
            return Some(HoverTarget::Discard);
        }
        if nav_reset_rect().contains(x, y) {
            return Some(HoverTarget::ResetDefaults);
        }
        if nav_about_rect().contains(x, y) {
            return Some(HoverTarget::NavAbout);
        }
        for (i, tab) in [
            Tab::Layout,
            Tab::Appearance,
            Tab::Preview,
            Tab::HotkeysAndFormats,
            Tab::Extensions,
        ]
        .into_iter()
        .enumerate()
        {
            if nav_tab_rect(i).contains(x, y) {
                return Some(HoverTarget::NavTab(tab));
            }
        }

        match self.tab {
            Tab::Layout => {
                if tab1_labels_switch_rect().contains(x, y) {
                    return Some(HoverTarget::ToggleLabels);
                }
                for (i, pos) in [ToolbarPos::TopLeft, ToolbarPos::LeftRail, ToolbarPos::TopRight, ToolbarPos::BottomCenter]
                    .into_iter()
                    .enumerate()
                {
                    if tab1_dock_preset_rect(i).contains(x, y) {
                        return Some(HoverTarget::DockPreset(pos));
                    }
                }
                let g = &self.geom;
                if g.settings_btn.contains(x, y) {
                    return Some(HoverTarget::SettingsGear);
                }
                if g.toolbar_grip.contains(x, y) {
                    return Some(HoverTarget::ToolbarGrip);
                }
                for &(id, r) in &g.outer_slots {
                    if r.contains(x, y) {
                        return Some(HoverTarget::Button(Zone::Outer, id));
                    }
                }
                for &(id, r) in &g.overflow_slots {
                    if r.contains(x, y) {
                        return Some(HoverTarget::Button(Zone::Overflow, id));
                    }
                }
                if g.toc_grip.contains(x, y) {
                    return Some(HoverTarget::TocGrip);
                }
                None
            }
            Tab::Appearance => {
                if tab2_export_btn_rect().contains(x, y) {
                    return Some(HoverTarget::ExportTheme);
                }
                for (i, s) in Scheme::ALL.into_iter().enumerate() {
                    if tab2_scheme_card_rect(i).contains(x, y) {
                        return Some(HoverTarget::SchemeCard(s));
                    }
                }
                for (i, a) in Accent::ALL.into_iter().enumerate() {
                    if tab2_accent_chip_rect(i).contains(x, y) {
                        return Some(HoverTarget::AccentChip(a));
                    }
                }
                for (i, w) in WinSize::ALL.into_iter().enumerate() {
                    if tab2_winsize_seg_rect(i).contains(x, y) {
                        return Some(HoverTarget::WinSizeSeg(w));
                    }
                }
                if tab2_width_slider_rect().contains(x, y) {
                    return Some(HoverTarget::WidthSlider);
                }
                if tab2_width_dec_rect().contains(x, y) {
                    return Some(HoverTarget::WidthDec);
                }
                if tab2_width_pill_rect().contains(x, y) {
                    return Some(HoverTarget::WidthPill);
                }
                if tab2_width_inc_rect().contains(x, y) {
                    return Some(HoverTarget::WidthInc);
                }
                if tab2_height_slider_rect().contains(x, y) {
                    return Some(HoverTarget::HeightSlider);
                }
                if tab2_height_dec_rect().contains(x, y) {
                    return Some(HoverTarget::HeightDec);
                }
                if tab2_height_pill_rect().contains(x, y) {
                    return Some(HoverTarget::HeightPill);
                }
                if tab2_height_inc_rect().contains(x, y) {
                    return Some(HoverTarget::HeightInc);
                }
                if tab2_remember_row_rect().contains(x, y) {
                    return Some(HoverTarget::RememberWinSize);
                }
                None
            }
            Tab::Preview => {
                if tab3_open_file_btn_rect().contains(x, y) {
                    return Some(HoverTarget::OpenConfigFile);
                }
                if tab3_clear_cache_btn_rect().contains(x, y) {
                    return Some(HoverTarget::ClearWordCache);
                }
                for i in 0..THIRD_PARTY_MANAGERS.len() {
                    if tab3_fm_chip_rect(i).contains(x, y) {
                        return Some(HoverTarget::FileManagerChip(i));
                    }
                }
                for i in 0..6 {
                    if tab3_row_rect(i).contains(x, y) {
                        return Some(HoverTarget::PreviewRow(i));
                    }
                }
                None
            }
            Tab::HotkeysAndFormats => {
                for i in 0..HOTKEY_PRESETS.len() {
                    if tab4_hotkey_preset_rect(i).contains(x, y) {
                        return Some(HoverTarget::HotkeyPreset(i));
                    }
                }
                if tab4_hotkey_capture_rect().contains(x, y) {
                    return Some(HoverTarget::HotkeyCapture);
                }
                if tab4_media_space_row_rect().contains(x, y) {
                    return Some(HoverTarget::MediaSpacePause);
                }
                if tab4_enable_all_rect().contains(x, y) {
                    return Some(HoverTarget::EnableAllTypes);
                }
                for i in 0..TYPE_GROUPS.len() {
                    if tab4_type_group_rect(i).contains(x, y) {
                        return Some(HoverTarget::TypeGroup(i));
                    }
                }
                None
            }
            Tab::Extensions => {
                if tab5_subtab_rect(ExtSubTab::Installed).contains(x, y) {
                    return Some(HoverTarget::ExtSubTab(ExtSubTab::Installed));
                }
                if tab5_subtab_rect(ExtSubTab::Discover).contains(x, y) {
                    return Some(HoverTarget::ExtSubTab(ExtSubTab::Discover));
                }
                for (i, flt) in [ExtFilter::All, ExtFilter::Theme, ExtFilter::Plugin].into_iter().enumerate() {
                    if tab5_filter_rect(i).contains(x, y) {
                        return Some(HoverTarget::ExtFilter(flt));
                    }
                }
                if self.ext_subtab == ExtSubTab::Discover && tab5_refresh_btn_rect().contains(x, y) {
                    return Some(HoverTarget::ExtRefreshStore);
                }
                if tab5_import_btn_rect().contains(x, y) {
                    return Some(HoverTarget::ExtImportLocal);
                }
                if tab5_folder_btn_rect().contains(x, y) {
                    return Some(HoverTarget::ExtOpenFolder);
                }
                if self.pending_trust.is_some() {
                    if tab5_trust_approve_rect().contains(x, y) {
                        return Some(HoverTarget::ExtTrustApprove);
                    }
                    if tab5_trust_cancel_rect().contains(x, y) {
                        return Some(HoverTarget::ExtTrustCancel);
                    }
                }
                if let Some((track, _)) = self.ext_scrollbar_rects() {
                    if track.inflate(4.0).contains(x, y) {
                        return Some(HoverTarget::ExtScrollbar);
                    }
                }
                let clip = self.ext_list_clip_rect();
                if !clip.contains(x, y) {
                    return None;
                }
                match self.ext_subtab {
                    ExtSubTab::Installed => {
                        if self.installed_exts.is_empty() {
                            if tab5_empty_discover_rect(clip).contains(x, y) {
                                return Some(HoverTarget::ExtEmptyDiscover);
                            }
                            if tab5_empty_import_rect(clip).contains(x, y) {
                                return Some(HoverTarget::ExtEmptyImport);
                            }
                            return None;
                        }
                        let indices = self.filtered_installed_indices();
                        if indices.is_empty() {
                            if tab5_filter_show_all_rect(clip).contains(x, y) {
                                return Some(HoverTarget::ExtFilterShowAll);
                            }
                            return None;
                        }
                        for (vis_idx, real_idx) in indices.into_iter().enumerate() {
                            let card = self.ext_card_rect(vis_idx);
                            if card.bottom() < clip.y || card.y > clip.bottom() || !card.contains(x, y) {
                                continue;
                            }
                            let Some(ext) = self.installed_exts.get(real_idx) else { continue };
                            if ext_card_uninstall_btn_rect(card).contains(x, y) {
                                return Some(HoverTarget::ExtCardUninstall(real_idx));
                            }
                            if ext.manifest.theme.is_some() && ext_card_theme_btn_rect(card).contains(x, y) {
                                return Some(HoverTarget::ExtCardPrimary(real_idx));
                            }
                            if ext.manifest.plugin.is_some() {
                                let is_bundle = ext.manifest.kind == ExtKind::Bundle;
                                if ext_card_plugin_toggle_rect(card, is_bundle).inflate(3.0).contains(x, y) {
                                    return Some(HoverTarget::ExtCardToggle(real_idx));
                                }
                            }
                            return None;
                        }
                        None
                    }
                    ExtSubTab::Discover => match &self.store_state {
                        StoreState::Error(_) => {
                            if tab5_store_retry_rect(clip).contains(x, y) {
                                return Some(HoverTarget::ExtStoreRetry);
                            }
                            None
                        }
                        StoreState::Loaded(_) => {
                            let indices = self.filtered_store_indices();
                            if indices.is_empty() {
                                if tab5_filter_show_all_rect(clip).contains(x, y) {
                                    return Some(HoverTarget::ExtFilterShowAll);
                                }
                                return None;
                            }
                            for (vis_idx, real_idx) in indices.into_iter().enumerate() {
                                let card = self.ext_card_rect(vis_idx);
                                if card.bottom() < clip.y || card.y > clip.bottom() || !card.contains(x, y) {
                                    continue;
                                }
                                if ext_card_store_btn_rect(card).contains(x, y) {
                                    return Some(HoverTarget::ExtCardPrimary(real_idx));
                                }
                                return None;
                            }
                            None
                        }
                        _ => None,
                    },
                }
            }
        }
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> WinAction {
        let hit = self.hit_test(x, y);
        if self.confirm_close {
            return match hit {
                Some(HoverTarget::ModalSaveClose) => self.prepare_save(true),
                Some(HoverTarget::ModalDiscard) => self.discard_and_close(),
                Some(HoverTarget::ModalCancel) => {
                    self.confirm_close = false;
                    self.hover = None;
                    self.invalidate();
                    WinAction::None
                }
                _ => WinAction::None,
            };
        }
        if self.show_about {
            return match hit {
                Some(HoverTarget::AboutLicense) => WinAction::OpenBundledDoc {
                    candidates: &["LICENSE.txt", "LICENSE"],
                    label: "LICENSE.txt",
                },
                Some(HoverTarget::AboutNotices) => WinAction::OpenBundledDoc {
                    candidates: &["THIRD-PARTY-NOTICES.txt"],
                    label: "THIRD-PARTY-NOTICES.txt",
                },
                Some(HoverTarget::AboutClose) => {
                    self.show_about = false;
                    self.hover = None;
                    self.invalidate();
                    WinAction::None
                }
                _ => {
                    if !about_modal_rect().contains(x, y) {
                        self.show_about = false;
                        self.hover = None;
                        self.invalidate();
                    }
                    WinAction::None
                }
            };
        }

        // Click outside active numeric pill commits the typed value cleanly first.
        if self.editing.is_some() && !matches!(hit, Some(HoverTarget::WidthPill | HoverTarget::HeightPill)) {
            self.commit_editing();
            self.invalidate();
        }
        // Click anywhere outside the capture pill cancels hotkey capture cleanly.
        if self.capturing_hotkey && !matches!(hit, Some(HoverTarget::HotkeyCapture)) {
            self.capturing_hotkey = false;
            self.hotkey_error = None;
            self.invalidate();
        }

        // Administrator-locked controls are visually muted and ignore all clicks/drags.
        if hit.is_some_and(|target| self.is_target_locked(target)) {
            return WinAction::None;
        }

        match hit {
            Some(HoverTarget::Minimize) => WinAction::Minimize,
            Some(HoverTarget::Close) => self.request_close(),
            Some(HoverTarget::Discard) => self.discard_and_close(),
            Some(HoverTarget::Save) => {
                if self.is_dirty() {
                    self.prepare_save(true)
                } else {
                    WinAction::None
                }
            }
            Some(HoverTarget::NavTab(t)) => {
                if self.tab != t {
                    self.tab = t;
                    self.hotkey_error = None;
                    if t == Tab::Preview {
                        self.word_cache = scan_word_cache();
                    } else if t == Tab::Extensions {
                        self.refresh_installed_exts();
                    }
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::ResetDefaults) => {
                self.reset_defaults();
                WinAction::None
            }
            Some(HoverTarget::NavAbout) => {
                self.show_about = true;
                self.hover = None;
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::ToggleLabels) => {
                self.draft.ui.show_labels = !self.draft.ui.show_labels;
                self.relayout(true);
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::DockPreset(pos)) => {
                if self.draft.ui.toolbar_pos != pos {
                    self.draft.ui.toolbar_pos = pos;
                    self.relayout(true);
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::Button(_, id)) => {
                if let Some((_, rect)) = self.button_target_rect(id) {
                    self.drag = Some(DragState::Button {
                        id,
                        start_pt: (x, y),
                        current_pt: (x, y),
                        grab_offset: (x - rect.x, y - rect.y),
                        ghost_size: (rect.w, rect.h),
                        dragging: false,
                    });
                    self.invalidate();
                    return WinAction::Capture;
                }
                WinAction::None
            }
            Some(HoverTarget::ToolbarGrip) => {
                self.drag = Some(DragState::ToolbarRegion {
                    current_pt: (x, y),
                    hovered: Some(self.draft.ui.toolbar_pos),
                });
                self.invalidate();
                WinAction::Capture
            }
            Some(HoverTarget::TocGrip) => {
                self.drag = Some(DragState::TocRegion {
                    current_pt: (x, y),
                    hovered: Some(self.draft.ui.toc_side),
                });
                self.invalidate();
                WinAction::Capture
            }
            Some(HoverTarget::SettingsGear) => {
                self.drag = Some(DragState::SettingsRegion {
                    current_pt: (x, y),
                    hovered: Some(self.draft.ui.settings_pos),
                });
                self.invalidate();
                WinAction::Capture
            }
            Some(HoverTarget::SchemeCard(scheme)) => {
                self.apply_scheme_live(scheme);
                WinAction::None
            }
            Some(HoverTarget::AccentChip(accent)) => {
                if !self.draft.ui.custom_theme.trim().is_empty() {
                    if self.is_locked("ui", "custom_theme") {
                        self.show_toast("外部主题已被管理员锁定，无法切回内置强调色");
                        self.invalidate();
                        return WinAction::None;
                    }
                    self.draft.ui.custom_theme.clear();
                    if !self.is_locked("view", "theme") {
                        self.draft.theme = if self.draft.ui.scheme.is_dark() {
                            Choice::Dark
                        } else {
                            Choice::Light
                        };
                    }
                }
                self.draft.ui.accent = accent;
                theme::title_bar(self.hwnd, self.ui_colors().dark);
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::ExportTheme) => self.build_export_theme_action(),
            Some(HoverTarget::WinSizeSeg(ws)) => {
                match ws {
                    WinSize::Custom => {
                        let (ew, eh) = self.draft.ui.effective_dimensions();
                        if !self.is_locked("ui", "custom_width") {
                            self.draft.ui.custom_width = ew;
                        }
                        if !self.is_locked("ui", "custom_height") {
                            self.draft.ui.custom_height = eh;
                        }
                        self.draft.ui.win_size = WinSize::Custom;
                    }
                    preset => {
                        let (pw, ph) = preset.dimensions();
                        self.draft.ui.win_size = preset;
                        if !self.is_locked("ui", "custom_width") {
                            self.draft.ui.custom_width = pw;
                        }
                        if !self.is_locked("ui", "custom_height") {
                            self.draft.ui.custom_height = ph;
                        }
                    }
                }
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::WidthSlider) => {
                let next_w = slider_value_from_x(x, tab2_width_track_rect(), WIN_W_MIN, WIN_W_MAX, WIN_SIZE_STEP);
                self.set_custom_width(next_w);
                self.drag = Some(DragState::WidthSlider);
                self.invalidate();
                WinAction::Capture
            }
            Some(HoverTarget::HeightSlider) => {
                let next_h = slider_value_from_x(x, tab2_height_track_rect(), WIN_H_MIN, WIN_H_MAX, WIN_SIZE_STEP);
                self.set_custom_height(next_h);
                self.drag = Some(DragState::HeightSlider);
                self.invalidate();
                WinAction::Capture
            }
            Some(HoverTarget::WidthDec) => {
                self.step_custom_width(-WIN_SIZE_STEP);
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::WidthPill) => {
                self.start_editing(EditingField::Width);
                WinAction::None
            }
            Some(HoverTarget::WidthInc) => {
                self.step_custom_width(WIN_SIZE_STEP);
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::HeightDec) => {
                self.step_custom_height(-WIN_SIZE_STEP);
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::HeightPill) => {
                self.start_editing(EditingField::Height);
                WinAction::None
            }
            Some(HoverTarget::HeightInc) => {
                self.step_custom_height(WIN_SIZE_STEP);
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::RememberWinSize) => {
                self.draft.ui.remember_window_size = !self.draft.ui.remember_window_size;
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::PreviewRow(idx)) => {
                match idx {
                    0 => self.draft.ui.docx_exact_mode = !self.draft.ui.docx_exact_mode,
                    1 => self.draft.ui.toc_visible = !self.draft.ui.toc_visible,
                    2 => self.draft.ui.md_filter_ai = !self.draft.ui.md_filter_ai,
                    3 => self.draft.ui.img_auto_hide_bar = !self.draft.ui.img_auto_hide_bar,
                    4 => self.draft.autoplay = !self.draft.autoplay,
                    5 => {
                        if super::package::packaged() {
                            return WinAction::OpenStartupSettings;
                        }
                        self.autostart_draft = !self.autostart_draft;
                    }
                    _ => {}
                }
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::FileManagerChip(idx)) => {
                if let Some(&(fm, _, _)) = THIRD_PARTY_MANAGERS.get(idx) {
                    let next = !self.draft.apps.on(fm);
                    self.draft.apps.set(fm, next);
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::OpenConfigFile) => match &self.path {
                Some(path) => WinAction::OpenConfig(path.clone()),
                None => WinAction::None,
            },
            Some(HoverTarget::ClearWordCache) => {
                let before = self.word_cache.count;
                let (removed, failed) = clear_word_cache();
                self.word_cache = scan_word_cache();
                if removed > 0 && failed == 0 {
                    self.show_toast("已清理 Office 精确页缓存");
                } else if removed > 0 && failed > 0 {
                    self.show_toast(format!("已清理 {removed} 个缓存文件，另有 {failed} 个正在使用中"));
                } else if failed > 0 {
                    self.show_toast("缓存文件正在预览中，请关闭对应预览窗后再清理");
                } else if before == 0 {
                    self.show_toast("当前暂无 Office 精确页缓存");
                } else {
                    self.show_toast("已清理 Office 精确页缓存");
                }
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::HotkeyPreset(idx)) => {
                if let Some(&(_, hk)) = HOTKEY_PRESETS.get(idx) {
                    self.draft.preview_key = hk;
                    self.hotkey_error = None;
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::HotkeyCapture) => {
                self.cancel_editing();
                self.capturing_hotkey = !self.capturing_hotkey;
                self.hotkey_error = None;
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::MediaSpacePause) => {
                self.draft.ui.media_space_pause = !self.draft.ui.media_space_pause;
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::EnableAllTypes) => {
                if self.can_enable_all_types() {
                    for g in TYPE_GROUPS {
                        for &k in g.keys {
                            if !self.is_locked("types", k) {
                                self.draft.types.set(k, true);
                            }
                        }
                    }
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::TypeGroup(idx)) => {
                if let Some(group) = TYPE_GROUPS.get(idx) {
                    // Clicking Partial or AllOff enables all unlocked keys; clicking AllOn disables them.
                    let all_unlocked_on = group
                        .keys
                        .iter()
                        .filter(|&&k| !self.is_locked("types", k))
                        .all(|&k| self.draft.types.is_on(k));
                    let next = !all_unlocked_on;
                    for &k in group.keys {
                        if !self.is_locked("types", k) {
                            self.draft.types.set(k, next);
                        }
                    }
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::ExtSubTab(sub)) => {
                if self.ext_subtab != sub {
                    self.ext_subtab = sub;
                    self.ext_scroll_y = 0.0;
                    if sub == ExtSubTab::Installed {
                        self.refresh_installed_exts();
                        self.invalidate();
                        return WinAction::None;
                    }
                    // Lazily fetch online store catalog ONLY when Discover is opened while Idle.
                    if matches!(self.store_state, StoreState::Idle) {
                        self.store_state = StoreState::Loading;
                        self.invalidate();
                        return WinAction::FetchStoreCatalog;
                    }
                    self.clamp_ext_scroll();
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::ExtFilter(flt)) => {
                if self.ext_filter != flt {
                    self.ext_filter = flt;
                    self.ext_scroll_y = 0.0;
                    self.clamp_ext_scroll();
                    self.invalidate();
                }
                WinAction::None
            }
            Some(HoverTarget::ExtFilterShowAll) => {
                self.ext_filter = ExtFilter::All;
                self.ext_scroll_y = 0.0;
                self.clamp_ext_scroll();
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::ExtImportLocal | HoverTarget::ExtEmptyImport) => WinAction::PickLocalExtension,
            Some(HoverTarget::ExtOpenFolder) => match &self.ext_root {
                Some(dir) => WinAction::OpenExtensionsDir(dir.clone()),
                None => {
                    self.show_toast("无法定位 QView 扩展目录");
                    self.invalidate();
                    WinAction::None
                }
            },
            Some(HoverTarget::ExtRefreshStore | HoverTarget::ExtStoreRetry) => {
                if !matches!(self.store_state, StoreState::Loading) {
                    self.store_state = StoreState::Loading;
                    self.ext_scroll_y = 0.0;
                    self.invalidate();
                    WinAction::FetchStoreCatalog
                } else {
                    WinAction::None
                }
            }
            Some(HoverTarget::ExtEmptyDiscover) => {
                self.ext_subtab = ExtSubTab::Discover;
                self.ext_scroll_y = 0.0;
                if matches!(self.store_state, StoreState::Idle | StoreState::Error(_)) {
                    self.store_state = StoreState::Loading;
                    self.invalidate();
                    WinAction::FetchStoreCatalog
                } else {
                    self.clamp_ext_scroll();
                    self.invalidate();
                    WinAction::None
                }
            }
            Some(HoverTarget::ExtTrustApprove) => self.approve_pending_trust(),
            Some(HoverTarget::ExtTrustCancel) => {
                self.pending_trust = None;
                self.clamp_ext_scroll();
                self.invalidate();
                WinAction::None
            }
            Some(HoverTarget::ExtScrollbar) => {
                if let Some((track, thumb)) = self.ext_scrollbar_rects() {
                    let grab_offset_y = if y >= thumb.y && y <= thumb.bottom() {
                        y - thumb.y
                    } else {
                        let max_s = self.ext_max_scroll();
                        let travel = (track.h - thumb.h).max(1.0);
                        let new_top = (y - thumb.h * 0.5 - track.y).clamp(0.0, travel);
                        self.ext_scroll_y = (new_top / travel * max_s).clamp(0.0, max_s);
                        thumb.h * 0.5
                    };
                    self.drag = Some(DragState::ExtScrollbar { grab_offset_y });
                    self.invalidate();
                    return WinAction::Capture;
                }
                WinAction::None
            }
            Some(HoverTarget::ExtCardPrimary(real_idx)) => match self.ext_subtab {
                ExtSubTab::Installed => self.apply_or_clear_installed_theme(real_idx),
                ExtSubTab::Discover => self.trigger_store_install(real_idx),
            },
            Some(HoverTarget::ExtCardToggle(real_idx)) => self.toggle_installed_plugin(real_idx),
            Some(HoverTarget::ExtCardUninstall(real_idx)) => self.uninstall_installed_ext(real_idx),
            Some(
                HoverTarget::ModalCancel
                | HoverTarget::ModalDiscard
                | HoverTarget::ModalSaveClose
                | HoverTarget::AboutLicense
                | HoverTarget::AboutNotices
                | HoverTarget::AboutClose,
            )
            | None => WinAction::None,
        }
    }

    fn on_mouse_move(&mut self, x: f32, y: f32) {
        if !self.tracking_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking_mouse = true;
        }

        if let Some(drag) = self.drag.take() {
            let next_drag = self.update_drag(drag, x, y);
            self.drag = Some(next_drag);
            self.invalidate();
            return;
        }

        let new_hover = self.hit_test(x, y);
        if new_hover != self.hover {
            self.hover = new_hover;
            self.invalidate();
        }
    }

    fn update_drag(&mut self, drag: DragState, x: f32, y: f32) -> DragState {
        match drag {
            DragState::Button { id, start_pt, mut grab_offset, mut ghost_size, mut dragging, .. } => {
                if !dragging {
                    let dx = x - start_pt.0;
                    let dy = y - start_pt.1;
                    if dx * dx + dy * dy >= 16.0 {
                        dragging = true;
                    }
                }
                if dragging {
                    self.squeeze_sort_button(id, x, y);
                    // Adapt ghost width/height proportionally if button crossed between outer <-> overflow.
                    if let Some((_, target_rect)) = self.button_target_rect(id) {
                        let old_w = ghost_size.0.max(1.0);
                        let old_h = ghost_size.1.max(1.0);
                        if (target_rect.w - old_w).abs() > 0.5 || (target_rect.h - old_h).abs() > 0.5 {
                            grab_offset.0 = (grab_offset.0 / old_w * target_rect.w).clamp(4.0, (target_rect.w - 4.0).max(4.0));
                            grab_offset.1 = (grab_offset.1 / old_h * target_rect.h).clamp(4.0, (target_rect.h - 4.0).max(4.0));
                            ghost_size = (target_rect.w, target_rect.h);
                        }
                    }
                }
                DragState::Button {
                    id,
                    start_pt,
                    current_pt: (x, y),
                    grab_offset,
                    ghost_size,
                    dragging,
                }
            }
            DragState::ToolbarRegion { .. } => {
                let hovered = toolbar_drop_zones(self.geom.wf_topbar, self.geom.stage)
                    .into_iter()
                    .find(|(_, zr, _)| zr.inflate(16.0).contains(x, y))
                    .map(|(pos, _, _)| pos);
                DragState::ToolbarRegion { current_pt: (x, y), hovered }
            }
            DragState::TocRegion { .. } => {
                let hovered = toc_drop_zones(self.geom.wf_body)
                    .into_iter()
                    .find(|(_, zr, _)| zr.inflate(24.0).contains(x, y))
                    .map(|(side, _, _)| side);
                DragState::TocRegion { current_pt: (x, y), hovered }
            }
            DragState::SettingsRegion { .. } => {
                let hovered = settings_drop_zones(self.geom.wireframe)
                    .into_iter()
                    .find(|(_, zr, _)| zr.inflate(24.0).contains(x, y))
                    .map(|(pos, _, _)| pos);
                DragState::SettingsRegion { current_pt: (x, y), hovered }
            }
            DragState::WidthSlider => {
                let next_w = slider_value_from_x(x, tab2_width_track_rect(), WIN_W_MIN, WIN_W_MAX, WIN_SIZE_STEP);
                self.set_custom_width(next_w);
                DragState::WidthSlider
            }
            DragState::HeightSlider => {
                let next_h = slider_value_from_x(x, tab2_height_track_rect(), WIN_H_MIN, WIN_H_MAX, WIN_SIZE_STEP);
                self.set_custom_height(next_h);
                DragState::HeightSlider
            }
            DragState::ExtScrollbar { grab_offset_y } => {
                if let Some((track, thumb)) = self.ext_scrollbar_rects() {
                    let max_s = self.ext_max_scroll();
                    let travel = (track.h - thumb.h).max(1.0);
                    let top = (y - grab_offset_y - track.y).clamp(0.0, travel);
                    self.ext_scroll_y = (top / travel * max_s).clamp(0.0, max_s);
                }
                DragState::ExtScrollbar { grab_offset_y }
            }
        }
    }

    /// Real-time midpoint squeeze-sorting across both the outer toolbar and the expanded
    /// overflow menu, triggering 190ms cubic-out FLIP transitions on every displaced neighbor.
    fn squeeze_sort_button(&mut self, id: &'static str, cx: f32, cy: f32) {
        let cur_outer_idx = self.draft.ui.toolbar_outer.iter().position(|k| k == id);
        let cur_over_idx = self.draft.ui.toolbar_overflow.iter().position(|k| k == id);
        let current_zone = if cur_outer_idx.is_some() {
            Zone::Outer
        } else if cur_over_idx.is_some() {
            Zone::Overflow
        } else {
            return;
        };

        let outer_hit = self.geom.toolbar_box.inflate(22.0);
        let over_hit = self.geom.overflow_box.inflate(22.0);
        let target_zone = if outer_hit.contains(cx, cy) && !over_hit.contains(cx, cy) {
            Zone::Outer
        } else if over_hit.contains(cx, cy) && !outer_hit.contains(cx, cy) {
            Zone::Overflow
        } else if outer_hit.contains(cx, cy) && over_hit.contains(cx, cy) {
            let d_out = (cx - self.geom.toolbar_box.cx()).hypot(cy - self.geom.toolbar_box.cy());
            let d_over = (cx - self.geom.overflow_box.cx()).hypot(cy - self.geom.overflow_box.cy());
            if d_out <= d_over { Zone::Outer } else { Zone::Overflow }
        } else {
            current_zone
        };

        // Enforce maximum 6 outer buttons when dragging from overflow into toolbar.
        if target_zone == Zone::Outer && current_zone == Zone::Overflow && self.draft.ui.toolbar_outer.len() >= MAX_OUTER_BUTTONS {
            self.show_toast("工具栏最多外显 6 个按钮，请先将其他按钮拖入「更多」菜单");
            return;
        }

        // Compute target insertion index using midpoints of the OTHER buttons in target zone.
        let is_vertical_outer = self.draft.ui.toolbar_pos == ToolbarPos::LeftRail;
        let target_idx = match target_zone {
            Zone::Outer => {
                let mut idx = 0usize;
                for &(other_id, r) in &self.geom.outer_slots {
                    if other_id == id {
                        continue;
                    }
                    let past = if is_vertical_outer { cy > r.cy() } else { cx > r.cx() };
                    if past {
                        idx += 1;
                    }
                }
                idx
            }
            Zone::Overflow => {
                let mut idx = 0usize;
                for &(other_id, r) in &self.geom.overflow_slots {
                    if other_id == id {
                        continue;
                    }
                    if cy > r.cy() {
                        idx += 1;
                    }
                }
                idx
            }
        };

        let already_there = match (current_zone, target_zone) {
            (Zone::Outer, Zone::Outer) => cur_outer_idx == Some(target_idx),
            (Zone::Overflow, Zone::Overflow) => cur_over_idx == Some(target_idx),
            _ => false,
        };
        if already_there {
            return;
        }

        // Mutate draft lists and trigger FLIP animation for all displaced neighbors.
        self.draft.ui.toolbar_outer.retain(|k| k != id);
        self.draft.ui.toolbar_overflow.retain(|k| k != id);
        match target_zone {
            Zone::Outer => {
                let pos = target_idx.min(self.draft.ui.toolbar_outer.len());
                self.draft.ui.toolbar_outer.insert(pos, id.to_string());
            }
            Zone::Overflow => {
                let pos = target_idx.min(self.draft.ui.toolbar_overflow.len());
                self.draft.ui.toolbar_overflow.insert(pos, id.to_string());
            }
        }
        self.relayout(true);
    }

    fn on_mouse_up(&mut self) -> bool {
        let Some(drag) = self.drag.take() else { return false };
        let now = Instant::now();
        match drag {
            DragState::Button { id, current_pt, grab_offset, ghost_size, dragging: true, .. } => {
                // Smoothly land the floating ghost card right into its snapped slot.
                if let Some((_, target)) = self.button_target_rect(id) {
                    let ghost = RectF::new(
                        current_pt.0 - grab_offset.0,
                        current_pt.1 - grab_offset.1,
                        ghost_size.0,
                        ghost_size.1,
                    );
                    self.flips.insert(
                        id,
                        FlipAnim { from: ghost, to: target, start: now, active: true },
                    );
                    self.ensure_timer();
                }
            }
            DragState::ToolbarRegion { hovered: Some(pos), .. } => {
                if self.draft.ui.toolbar_pos != pos {
                    self.draft.ui.toolbar_pos = pos;
                    self.relayout(true);
                }
            }
            DragState::TocRegion { hovered: Some(side), .. } => {
                if self.draft.ui.toc_side != side {
                    self.draft.ui.toc_side = side;
                    self.relayout(true);
                }
            }
            DragState::SettingsRegion { hovered: Some(pos), .. } => {
                if self.draft.ui.settings_pos != pos {
                    self.draft.ui.settings_pos = pos;
                    self.relayout(false);
                }
            }
            _ => {}
        }
        self.invalidate();
        true
    }

    fn update_cursor(&self) {
        let hcursor = unsafe {
            match &self.drag {
                Some(DragState::WidthSlider | DragState::HeightSlider | DragState::ExtScrollbar { .. }) => {
                    LoadCursorW(None, IDC_HAND).unwrap_or_default()
                }
                Some(_) => cursor::closed_hand(),
                None => match self.hover {
                    Some(target) if self.is_target_locked(target) => {
                        LoadCursorW(None, IDC_ARROW).unwrap_or_default()
                    }
                    Some(HoverTarget::Button(..) | HoverTarget::ToolbarGrip | HoverTarget::TocGrip | HoverTarget::SettingsGear) => {
                        cursor::open_hand()
                    }
                    Some(HoverTarget::WidthPill | HoverTarget::HeightPill) => {
                        LoadCursorW(None, IDC_IBEAM).unwrap_or_default()
                    }
                    Some(HoverTarget::Save) if !self.is_dirty() => {
                        LoadCursorW(None, IDC_ARROW).unwrap_or_default()
                    }
                    Some(HoverTarget::EnableAllTypes) if !self.can_enable_all_types() => {
                        LoadCursorW(None, IDC_ARROW).unwrap_or_default()
                    }
                    Some(HoverTarget::ExtRefreshStore) if matches!(self.store_state, StoreState::Loading) => {
                        LoadCursorW(None, IDC_ARROW).unwrap_or_default()
                    }
                    Some(HoverTarget::ExtCardPrimary(idx)) if !self.ext_primary_clickable(idx) => {
                        LoadCursorW(None, IDC_ARROW).unwrap_or_default()
                    }
                    Some(_) => LoadCursorW(None, IDC_HAND).unwrap_or_default(),
                    None => LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                },
            }
        };
        unsafe {
            SetCursor(hcursor);
        }
    }

    fn ext_primary_clickable(&self, real_idx: usize) -> bool {
        match self.ext_subtab {
            ExtSubTab::Installed => !self.is_locked("ui", "custom_theme"),
            ExtSubTab::Discover => match &self.store_state {
                StoreState::Loaded(items) => items.get(real_idx).is_some_and(|item| {
                    if self.installing_ids.contains(&item.id) {
                        return false;
                    }
                    !self
                        .installed_exts
                        .iter()
                        .any(|e| e.manifest.id == item.id && e.manifest.version == item.version)
                }),
                _ => false,
            },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Monitor & DPI Helpers + Settings Window Entry Point

fn scale_and_res_from_mi(dpi: u32, mi: &MONITORINFO) -> (f32, (i32, i32)) {
    let work_w = (mi.rcWork.right - mi.rcWork.left - 24).max(640) as f32;
    let work_h = (mi.rcWork.bottom - mi.rcWork.top - 24).max(480) as f32;
    let scale = (dpi.max(96) as f32 / 96.0)
        .min(work_w / LOGICAL_W)
        .min(work_h / LOGICAL_H)
        .max(0.5);
    let mon_w = (mi.rcMonitor.right - mi.rcMonitor.left).max(640);
    let mon_h = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(480);
    (scale, (mon_w, mon_h))
}

unsafe fn query_monitor_res(hwnd: HWND) -> (i32, i32) {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if GetMonitorInfoW(mon, &mut mi).as_bool() {
        let mw = (mi.rcMonitor.right - mi.rcMonitor.left).max(640);
        let mh = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(480);
        (mw, mh)
    } else {
        (1920, 1080)
    }
}

unsafe fn scale_and_res_for_rect(dpi: u32, rect: &RECT) -> (f32, (i32, i32)) {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST);
    if GetMonitorInfoW(mon, &mut mi).as_bool() {
        scale_and_res_from_mi(dpi, &mi)
    } else {
        ((dpi.max(96) as f32 / 96.0).max(0.5), (1920, 1080))
    }
}

/// Runs QView's modern zero-scroll Visual Layout Customizer (`qview.exe --settings`).
pub fn run(_updated_from: Option<&str>, initial_tab: Option<&str>) {
    unsafe {
        // Single instance: bring an already-open Settings window forward (switching tab if asked).
        if let Ok(open) = FindWindowW(CLASS, PCWSTR::null()) {
            if !open.0.is_null() {
                if let Some(tab_name) = initial_tab.map(str::trim).filter(|s| !s.is_empty()) {
                    let _ = instance::send(open, SWITCH_SETTINGS_TAB, Some(Path::new(tab_name)));
                }
                let _ = ShowWindow(open, SW_RESTORE);
                let _ = SetForegroundWindow(open);
                return;
            }
        }

        let hinst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
        let dpi_sys = GetDpiForSystem().max(96);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(customizer_proc),
            hInstance: hinst,
            hIcon: super::icon::load(super::icon::big_px(dpi_sys)).unwrap_or_default(),
            hIconSm: super::icon::load(super::icon::small_px(dpi_sys)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut mi);

        let path = settings::default_path();
        let loaded = super::load_settings();
        let mut committed = loaded.settings;
        normalize_toolbar(&mut committed.ui);
        let draft = committed.clone();
        let autostart = tray::startup_on();

        // Borderless Win11 rounded window with native DWM drop shadow (via WS_THICKFRAME + WM_NCCALCSIZE -> 0).
        let style = WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN;
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            w!("QView 设置与自定义布局"),
            style,
            mi.rcWork.left,
            mi.rcWork.top,
            100,
            100,
            None,
            None,
            hinst,
            None,
        ) else {
            return;
        };

        let dpi = GetDpiForWindow(hwnd).max(96);
        let (scale, monitor_res) = scale_and_res_from_mi(dpi, &mi);
        let win_w = (LOGICAL_W * scale).round() as i32;
        let win_h = (LOGICAL_H * scale).round() as i32;
        let x = mi.rcWork.left + (mi.rcWork.right - mi.rcWork.left - win_w) / 2;
        let y = mi.rcWork.top + (mi.rcWork.bottom - mi.rcWork.top - win_h) / 2;

        // Win11 rounded corners (DWMWA_WINDOW_CORNER_PREFERENCE = 33, DWMWCP_ROUND = 2).
        let corner_pref: u32 = 2;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(33),
            std::ptr::from_ref(&corner_pref).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let ext_root = extensions::extensions_dir();
        let installed_exts = ext_root
            .as_deref()
            .map(extensions::list_installed)
            .unwrap_or_default();
        let init_dark = installed_exts
            .iter()
            .find(|e| !draft.ui.custom_theme.is_empty() && e.manifest.id == draft.ui.custom_theme)
            .and_then(|e| e.manifest.theme)
            .map(|c| c.dark)
            .unwrap_or_else(|| draft.ui.scheme.is_dark());
        theme::title_bar(hwnd, init_dark);

        let start_tab = initial_tab.and_then(Tab::from_arg).unwrap_or(Tab::Layout);

        let mut app = Customizer {
            hwnd,
            gdi: Gdi::new(),
            canvas: Canvas::new(),
            dpi,
            scale,
            monitor_res,
            path,
            locked: loaded.locked,
            committed,
            draft,
            autostart_committed: autostart,
            autostart_draft: autostart,
            tab: start_tab,
            hover: None,
            drag: None,
            flips: HashMap::new(),
            geom: LayoutGeom::default(),
            toast: None,
            word_cache: scan_word_cache(),
            office: detect_office_availability(),
            ext_root,
            installed_exts,
            ext_subtab: ExtSubTab::Installed,
            ext_filter: ExtFilter::All,
            ext_scroll_y: 0.0,
            store_state: StoreState::Idle,
            installing_ids: Vec::new(),
            pending_trust: None,
            drag_hover: false,
            confirm_close: false,
            show_about: false,
            editing: None,
            editing_select_all: false,
            caret_visible: false,
            caret_timer_on: false,
            capturing_hotkey: false,
            hotkey_error: None,
            suppress_next_syschar: false,
            suppress_next_syskeyup: false,
            timer_on: false,
            tracking_mouse: false,
        };
        app.relayout(false);
        APP.with(|cell| *cell.borrow_mut() = Some(app));

        let _ = SetWindowPos(hwnd, None, x, y, win_w, win_h, SWP_NOZORDER | SWP_FRAMECHANGED);
        let actual_res = query_monitor_res(hwnd);
        with_app(|a| a.monitor_res = actual_res);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|cell| *cell.borrow_mut() = None);
    }
}

fn with_app<R>(f: impl FnOnce(&mut Customizer) -> R) -> Option<R> {
    APP.with(|cell| cell.borrow_mut().as_mut().map(f))
}

fn lparam_xy(lparam: LPARAM, scale: f32) -> (f32, f32) {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    (x / scale, y / scale)
}

fn resolve_bundled_doc(candidates: &[&str]) -> Option<PathBuf> {
    let exe_dir = super::exe_dir();
    let mut dirs = Vec::with_capacity(3);
    if !exe_dir.as_os_str().is_empty() {
        dirs.push(exe_dir.clone());
        if let Some(p1) = exe_dir.parent() {
            dirs.push(p1.to_path_buf());
            if let Some(p2) = p1.parent() {
                dirs.push(p2.to_path_buf());
            }
        }
    }
    for dir in dirs {
        for &name in candidates {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Runs side-effectful Win32/disk/IPC actions strictly AFTER `APP.borrow_mut()` has been dropped,
/// eliminating RefCell reentrancy during `SendMessageTimeoutW` (`RELOAD_SETTINGS`) or `DestroyWindow`.
unsafe fn execute_win_action(hwnd: HWND, action: WinAction) {
    match action {
        WinAction::None => {}
        WinAction::Close => {
            let _ = DestroyWindow(hwnd);
        }
        WinAction::Minimize => {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        WinAction::Capture => {
            SetCapture(hwnd);
        }
        WinAction::OpenConfig(path) => {
            tray::open_in_notepad(&path);
        }
        WinAction::OpenBundledDoc { candidates, label } => {
            if let Some(path) = resolve_bundled_doc(candidates) {
                tray::open_in_notepad(&path);
            } else {
                with_app(|a| {
                    a.show_toast(format!("未在程序目录找到 {label}"));
                    a.invalidate();
                });
            }
        }
        WinAction::OpenStartupSettings => {
            super::package::open_startup_settings();
        }
        WinAction::ExportTheme { default_name, id, name, ui } => {
            if let Some(dest) = ext_store::pick_export_theme_file(hwnd, &default_name) {
                let file_id = dest
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&id);
                let toml = CustomThemeColors::export_toml(file_id, &name, "QView User", &ui);
                match std::fs::write(&dest, toml) {
                    Ok(()) => {
                        with_app(|a| {
                            a.show_toast("已导出主题包");
                            a.invalidate();
                        });
                    }
                    Err(e) => {
                        with_app(|a| {
                            a.show_toast(format!("导出主题包失败：{e}"));
                            a.invalidate();
                        });
                    }
                }
            }
        }
        WinAction::PickLocalExtension => {
            if let Some(path) = ext_store::pick_extension_file(hwnd) {
                let next_action = with_app(|a| a.handle_local_package(path)).unwrap_or(WinAction::None);
                execute_win_action(hwnd, next_action);
            }
        }
        WinAction::OpenExtensionsDir(dir) => {
            ext_store::open_folder(&dir);
        }
        WinAction::FetchStoreCatalog => {
            ext_store::spawn_fetch_catalog(hwnd, WM_EXT_CATALOG_READY);
        }
        WinAction::StartStoreInstall(item) => {
            ext_store::spawn_install_store_item(hwnd, WM_EXT_INSTALL_DONE, item);
        }
        WinAction::PersistExtensionChange {
            path,
            edits,
            committed_custom_theme,
            reload_helper,
        } => {
            let mut saved_ok = true;
            if !edits.is_empty() {
                if let Some(cfg_path) = &path {
                    if let Err(e) = super::settings_save::locked(|| settings::save_edits(cfg_path, &edits)) {
                        with_app(|a| {
                            a.show_toast(format!("保存扩展配置失败：{e}"));
                            a.invalidate();
                        });
                        return;
                    }
                } else {
                    saved_ok = false;
                }
            }
            if saved_ok {
                if let Some(new_id) = committed_custom_theme {
                    with_app(|a| {
                        a.committed.ui.custom_theme = new_id;
                        a.invalidate();
                    });
                }
            }
            if reload_helper {
                if let Some(helper) = instance::helper_window() {
                    instance::send(helper, RELOAD_SETTINGS, None);
                }
            }
        }
        WinAction::Save(pending) => {
            if !pending.edits.is_empty() {
                if let Some(path) = &pending.path {
                    if let Err(e) = super::settings_save::locked(|| settings::save_edits(path, &pending.edits)) {
                        with_app(|a| {
                            a.confirm_close = false;
                            a.show_toast(format!("保存配置失败：{e}"));
                            a.invalidate();
                        });
                        return;
                    }
                }
            }
            if let Some(on) = pending.autostart_change {
                let ok = std::env::current_exe()
                    .map(|exe| tray::set_startup_enabled(on, &exe))
                    .unwrap_or(false);
                if !ok {
                    with_app(|a| {
                        a.confirm_close = false;
                        a.show_toast("设置开机自启失败，请检查系统权限");
                        a.invalidate();
                    });
                    return;
                }
            }
            if !pending.edits.is_empty() {
                if let Some(helper) = instance::helper_window() {
                    instance::send(helper, RELOAD_SETTINGS, None);
                }
            }
            if pending.close_after {
                let _ = DestroyWindow(hwnd);
            } else {
                with_app(|a| {
                    a.committed = a.draft.clone();
                    a.autostart_committed = a.autostart_draft;
                    a.invalidate();
                });
            }
        }
    }
}

extern "system" fn customizer_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CREATE => {
                DragAcceptFiles(hwnd, true);
                LRESULT(0)
            }
            WM_COPYDATA => {
                let Some((tag, data)) = instance::received(lparam) else {
                    return LRESULT(0);
                };
                if tag == SWITCH_SETTINGS_TAB {
                    let tab_str = data.as_ref().map(|p| p.to_string_lossy());
                    let switched = tab_str
                        .as_deref()
                        .and_then(Tab::from_arg)
                        .is_some_and(|target| with_app(|a| a.switch_to_tab(target)).unwrap_or(false));
                    if switched {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                    return LRESULT(switched as isize);
                }
                LRESULT(0)
            }
            WM_DROPFILES => {
                let hdrop = HDROP(wparam.0 as *mut std::ffi::c_void);
                let paths = extract_dropped_paths(hdrop);
                DragFinish(hdrop);
                let action = with_app(|a| {
                    a.drag_hover = false;
                    a.on_files_dropped(paths)
                })
                .unwrap_or(WinAction::None);
                execute_win_action(hwnd, action);
                LRESULT(0)
            }
            WM_EXT_CATALOG_READY => {
                if lparam.0 != 0 {
                    let res = *Box::from_raw(lparam.0 as *mut Result<Vec<StoreItem>, String>);
                    with_app(|a| {
                        match res {
                            Ok(items) => {
                                a.store_state = StoreState::Loaded(items);
                            }
                            Err(err) => {
                                a.store_state = StoreState::Error(err);
                            }
                        }
                        a.clamp_ext_scroll();
                        a.invalidate();
                    });
                }
                LRESULT(0)
            }
            WM_EXT_INSTALL_DONE => {
                if lparam.0 != 0 {
                    let (id, res) = *Box::from_raw(lparam.0 as *mut (String, Result<InstalledExt, String>));
                    let action = with_app(|a| a.on_store_install_done(id, res)).unwrap_or(WinAction::None);
                    execute_win_action(hwnd, action);
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) as i16) as f32;
                with_app(|a| {
                    if a.tab == Tab::Extensions && !a.confirm_close && !a.show_about {
                        let max_s = a.ext_max_scroll();
                        if max_s > 0.5 {
                            let next = (a.ext_scroll_y - (delta / 120.0) * 52.0).clamp(0.0, max_s);
                            if (next - a.ext_scroll_y).abs() > 0.1 {
                                a.ext_scroll_y = next;
                                let mut pt = POINT::default();
                                if GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool() {
                                    let lx = pt.x as f32 / a.scale;
                                    let ly = pt.y as f32 / a.scale;
                                    a.hover = a.hit_test(lx, ly);
                                    a.update_cursor();
                                }
                                a.invalidate();
                            }
                        }
                    }
                });
                LRESULT(0)
            }
            // Remove standard non-client borders while keeping native Win11 DWM shadow & rounded corners.
            WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
            WM_NCACTIVATE => LRESULT(1),
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => {
                let mut pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut pt);
                let is_caption = with_app(|a| {
                    if a.drag.is_some() || a.confirm_close || a.show_about {
                        return false;
                    }
                    let lx = pt.x as f32 / a.scale;
                    let ly = pt.y as f32 / a.scale;
                    ly >= 0.0
                        && ly < TOPBAR_H
                        && !topbar_min_rect().contains(lx, ly)
                        && !topbar_close_rect().contains(lx, ly)
                })
                .unwrap_or(false);
                LRESULT(if is_caption { HTCAPTION } else { HTCLIENT } as isize)
            }
            WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
                with_app(|a| a.update_cursor());
                LRESULT(1)
            }
            WM_MOUSEMOVE => {
                with_app(|a| {
                    let (x, y) = lparam_xy(lparam, a.scale);
                    a.on_mouse_move(x, y);
                    a.update_cursor();
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_app(|a| {
                    a.tracking_mouse = false;
                    if a.drag.is_none() && a.hover.take().is_some() {
                        a.invalidate();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let action = with_app(|a| {
                    let (x, y) = lparam_xy(lparam, a.scale);
                    let act = a.on_mouse_down(x, y);
                    a.update_cursor();
                    act
                })
                .unwrap_or(WinAction::None);
                execute_win_action(hwnd, action);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let had_drag = with_app(|a| {
                    let had = a.on_mouse_up();
                    a.update_cursor();
                    had
                })
                .unwrap_or(false);
                if had_drag {
                    let _ = ReleaseCapture();
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                with_app(|a| {
                    let _ = a.on_mouse_up();
                    a.update_cursor();
                });
                LRESULT(0)
            }
            WM_NCLBUTTONDOWN => {
                with_app(|a| {
                    if a.capturing_hotkey {
                        a.capturing_hotkey = false;
                        a.hotkey_error = None;
                        a.invalidate();
                    }
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KILLFOCUS => {
                with_app(|a| {
                    a.suppress_next_syschar = false;
                    a.suppress_next_syskeyup = false;
                    if a.capturing_hotkey {
                        a.capturing_hotkey = false;
                        a.hotkey_error = None;
                        a.invalidate();
                    }
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wparam.0 as u16;
                let sys_alt = msg == WM_SYSKEYDOWN && ((lparam.0 >> 29) & 1 != 0);
                let is_capturing = with_app(|a| a.capturing_hotkey).unwrap_or(false);
                if msg == WM_SYSKEYDOWN && !is_capturing {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                }
                let mods = current_modifiers(sys_alt);
                let (release_capture, action) = with_app(|a| a.on_key_down(vk, mods))
                    .unwrap_or((false, WinAction::None));
                if release_capture {
                    let _ = ReleaseCapture();
                }
                execute_win_action(hwnd, action);
                LRESULT(0)
            }
            WM_KEYUP => {
                let vk = wparam.0 as u16;
                if matches!(VIRTUAL_KEY(vk), VK_MENU | VK_LMENU | VK_RMENU) {
                    with_app(|a| a.suppress_next_syskeyup = false);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SYSKEYUP => {
                let vk = wparam.0 as u16;
                let swallow = with_app(|a| {
                    a.suppress_next_syschar = false;
                    if a.capturing_hotkey {
                        true
                    } else if a.suppress_next_syskeyup {
                        if matches!(VIRTUAL_KEY(vk), VK_MENU | VK_LMENU | VK_RMENU) {
                            a.suppress_next_syskeyup = false;
                        }
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
                if swallow {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_SYSCHAR => {
                let swallow = with_app(|a| {
                    if a.capturing_hotkey || a.suppress_next_syschar {
                        a.suppress_next_syschar = false;
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
                if swallow {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_CHAR => {
                if let Some(ch) = char::from_u32(wparam.0 as u32) {
                    with_app(|a| a.on_char(ch));
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == ANIM_TIMER => {
                with_app(|a| {
                    a.stop_timer_if_idle(Instant::now());
                    a.invalidate();
                });
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == CARET_TIMER => {
                with_app(|a| {
                    if a.editing.is_some() {
                        a.caret_visible = !a.caret_visible;
                        a.invalidate();
                    } else {
                        a.stop_caret_timer();
                    }
                });
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let dpi = ((wparam.0 & 0xFFFF) as u32).max(96);
                let suggested = &*(lparam.0 as *const RECT);
                let (scale, monitor_res) = scale_and_res_for_rect(dpi, suggested);
                let w = (LOGICAL_W * scale).round() as i32;
                let h = (LOGICAL_H * scale).round() as i32;
                with_app(|a| {
                    a.dpi = dpi;
                    a.scale = scale;
                    a.monitor_res = monitor_res;
                });
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(0)
            }
            WM_MOVE | WM_DISPLAYCHANGE => {
                let res = query_monitor_res(hwnd);
                with_app(|a| {
                    if a.monitor_res != res {
                        a.monitor_res = res;
                        if a.tab == Tab::Appearance {
                            a.invalidate();
                        }
                    }
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let cw = (rc.right - rc.left).max(1);
                let ch = (rc.bottom - rc.top).max(1);
                with_app(|a| {
                    if a.tab == Tab::Extensions {
                        let (bg, doc_frame, doc_rect, chrome_frame) = a.build_ext_composite(cw, ch);
                        paint_composite(hdc, &mut a.canvas, &a.gdi, bg, &doc_frame, doc_rect, &chrome_frame, rc, None);
                    } else {
                        let frame = a.build_frame(cw, ch);
                        paint_on_canvas(hdc, &mut a.canvas, &a.gdi, &frame, rc);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_CLOSE => {
                let action = with_app(|a| {
                    if a.confirm_close {
                        WinAction::Close
                    } else {
                        a.request_close()
                    }
                })
                .unwrap_or(WinAction::Close);
                execute_win_action(hwnd, action);
                LRESULT(0)
            }
            WM_DESTROY => {
                with_app(|a| {
                    if a.timer_on {
                        let _ = KillTimer(hwnd, ANIM_TIMER);
                        a.timer_on = false;
                    }
                    a.stop_caret_timer();
                    a.canvas.release();
                });
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Compact Administrator Settings Window (`--admin-settings`, called from win/mod.rs)

struct AdminDialog {
    before: AdminFile,
    font: HFONT,
}

thread_local! {
    static ADMIN: RefCell<Option<AdminDialog>> = const { RefCell::new(None) };
}

const ADM_SANDBOX: i32 = 101;
const ADM_DEBUG: i32 = 102;
const ADM_UPDCHECK: i32 = 103;
const ADM_AUTOPLAY: i32 = 104;
const ADM_TYPE_BASE: i32 = 200;
const ADM_OK: i32 = 1;
const ADM_CANCEL: i32 = 2;

/// Compact elevated administrator settings dialog over `%ProgramData%\qlite\settings.toml`.
pub fn run_admin() {
    unsafe {
        if let Ok(open) = FindWindowW(ADMIN_CLASS, PCWSTR::null()) {
            if !open.0.is_null() {
                let _ = ShowWindow(open, SW_RESTORE);
                let _ = SetForegroundWindow(open);
                return;
            }
        }
        let Some(path) = settings::admin_path() else { return };
        if !super::trust::elevated() {
            let msg = wide("全局管理员设置需要以管理员身份运行 QView。");
            MessageBoxW(HWND::default(), PCWSTR(msg.as_ptr()), w!("QView 管理员设置"), MB_OK | MB_ICONWARNING);
            return;
        }
        let text = match super::trust::read_admin_file() {
            settings::AdminFileState::Missing => String::new(),
            settings::AdminFileState::Honoured(text) => text,
            settings::AdminFileState::Ignored(why) => {
                let msg = wide(&format!("当前系统忽略了 {}：{}。\n\n{}", path.display(), why.reason(), why.fix()));
                MessageBoxW(HWND::default(), PCWSTR(msg.as_ptr()), w!("QView 管理员设置"), MB_OK | MB_ICONWARNING);
                return;
            }
        };
        let before = AdminFile::read(&text);
        let hinst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
        common_controls(hinst);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(admin_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: ADMIN_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            ADMIN_CLASS,
            w!("QView 全局管理员设置"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            None,
            None,
            hinst,
            None,
        ) else {
            return;
        };
        let dpi = GetDpiForWindow(hwnd).max(96);
        let cw = 520;
        let ch = 540;
        let mut rc = RECT { left: 0, top: 0, right: s_px(cw as f32, dpi as f32 / 96.0), bottom: s_px(ch as f32, dpi as f32 / 96.0) };
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, WS_EX_CONTROLPARENT, dpi);
        let _ = SetWindowPos(hwnd, None, 0, 0, rc.right - rc.left, rc.bottom - rc.top, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        theme::title_bar(hwnd, theme::resolve(Choice::System));

        let mut controls = Vec::new();
        let mut add_ctl = |class: PCWSTR, label: &str, st: u32, id: i32, rect: (i32, i32, i32, i32)| {
            let t = wide(label);
            let h = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(t.as_ptr()),
                WINDOW_STYLE(st) | WS_CHILD | WS_VISIBLE,
                0,
                0,
                0,
                0,
                hwnd,
                HMENU(id as isize as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();
            controls.push((h, rect));
            h
        };

        let tri_st = BS_AUTO3STATE as u32 | WS_TABSTOP.0;
        add_ctl(w!("STATIC"), "三态复选框：勾选=强制启用，空=强制关闭，半选=由用户自行决定。", 0, -1, (14, 12, 492, 20));
        add_ctl(w!("BUTTON"), "启用预览进程沙盒隔离（推荐）", tri_st, ADM_SANDBOX, (14, 38, 460, 22));
        add_ctl(w!("BUTTON"), "启用调试日志", tri_st, ADM_DEBUG, (14, 64, 460, 22));
        add_ctl(w!("BUTTON"), "允许检查更新", tri_st, ADM_UPDCHECK, (14, 90, 460, 22));
        add_ctl(w!("BUTTON"), "音视频自动播放", tri_st, ADM_AUTOPLAY, (14, 116, 460, 22));
        add_ctl(w!("STATIC"), "允许预览的文件类型（三态）：", 0, -1, (14, 146, 460, 20));

        let max_shown = SWITCHES.len().min(32);
        for (i, sw) in SWITCHES.iter().take(max_shown).enumerate() {
            let col = (i % 2) as i32;
            let row = (i / 2) as i32;
            add_ctl(w!("BUTTON"), sw.label, tri_st, ADM_TYPE_BASE + i as i32, (14 + col * 246, 170 + row * 20, 240, 19));
        }

        add_ctl(w!("BUTTON"), "保存", BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0, ADM_OK, (320, ch - 42, 88, 30));
        add_ctl(w!("BUTTON"), "取消", BS_PUSHBUTTON as u32 | WS_TABSTOP.0, ADM_CANCEL, (416, ch - 42, 88, 30));

        let mut ncm = NONCLIENTMETRICSW { cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        let font = if SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS.0, ncm.cbSize, Some(std::ptr::from_mut(&mut ncm).cast()), 0, dpi).is_ok() {
            CreateFontIndirectW(&ncm.lfMessageFont)
        } else {
            HFONT::default()
        };
        let sc = dpi as f32 / 96.0;
        for &(h, (x, y, w, hgt)) in &controls {
            let _ = SetWindowPos(h, None, s_px(x as f32, sc), s_px(y as f32, sc), s_px(w as f32, sc), s_px(hgt as f32, sc), SWP_NOZORDER | SWP_NOACTIVATE);
            SendMessageW(h, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
        }

        let set_tri = |id: i32, val: Option<bool>| {
            let st = val.map_or(2usize, usize::from);
            if let Ok(h) = GetDlgItem(hwnd, id) {
                SendMessageW(h, BM_SETCHECK, WPARAM(st), LPARAM(0));
            }
        };
        let v = &before.settings;
        set_tri(ADM_SANDBOX, before.sets("security", "sandbox").then_some(v.sandbox));
        set_tri(ADM_DEBUG, before.sets("debug", "enabled").then_some(v.debug));
        set_tri(ADM_UPDCHECK, before.sets("updates", "check").then_some(v.update_check));
        set_tri(ADM_AUTOPLAY, before.sets("media", "autoplay").then_some(v.autoplay));
        for (i, sw) in SWITCHES.iter().take(max_shown).enumerate() {
            set_tri(ADM_TYPE_BASE + i as i32, before.sets("types", sw.name).then_some(v.types.is_on(sw.name)));
        }

        ADMIN.with(|a| *a.borrow_mut() = Some(AdminDialog { before, font }));

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if IsDialogMessageW(hwnd, &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        ADMIN.with(|a| {
            if let Some(d) = a.borrow_mut().take() {
                let _ = DeleteObject(d.font);
            }
        });
    }
}

unsafe fn admin_save(hwnd: HWND) -> bool {
    let read_tri = |id: i32| -> Option<bool> {
        let h = GetDlgItem(hwnd, id).ok()?;
        match SendMessageW(h, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 as usize {
            2 => None,
            st => Some(st == 1),
        }
    };
    let Some(before) = ADMIN.with(|a| a.borrow().as_ref().map(|d| d.before.clone())) else {
        return false;
    };
    let mut s = before.settings.clone();
    let max_shown = SWITCHES.len().min(32);
    let mut managed: Vec<(&'static str, &'static str)> = vec![
        ("security", "sandbox"),
        ("debug", "enabled"),
        ("updates", "check"),
        ("media", "autoplay"),
    ];
    managed.extend(SWITCHES.iter().take(max_shown).map(|sw| ("types", sw.name)));
    let mut set: Vec<(&'static str, &'static str)> = before.set.iter().copied().filter(|k| !managed.contains(k)).collect();

    let mut apply_bool = |id: i32, sec: &'static str, key: &'static str, put: fn(&mut Settings, bool)| {
        if let Some(val) = read_tri(id) {
            put(&mut s, val);
            if !set.contains(&(sec, key)) {
                set.push((sec, key));
            }
        }
    };
    apply_bool(ADM_SANDBOX, "security", "sandbox", |st, v| st.sandbox = v);
    apply_bool(ADM_DEBUG, "debug", "enabled", |st, v| st.debug = v);
    apply_bool(ADM_UPDCHECK, "updates", "check", |st, v| st.update_check = v);
    apply_bool(ADM_AUTOPLAY, "media", "autoplay", |st, v| st.autoplay = v);
    for (i, sw) in SWITCHES.iter().take(max_shown).enumerate() {
        if let Some(on) = read_tri(ADM_TYPE_BASE + i as i32) {
            s.types.set(sw.name, on);
            if !set.contains(&("types", sw.name)) {
                set.push(("types", sw.name));
            }
        }
    }
    let after = AdminFile { settings: s, set, locks: before.locks.clone() };
    let edits = after.edits_from(&before);
    if !edits.is_empty() {
        if let Err(why) = super::admin_window::save_admin_file(&edits) {
            let msg = wide(&why);
            MessageBoxW(hwnd, PCWSTR(msg.as_ptr()), w!("QView 管理员设置"), MB_OK | MB_ICONWARNING);
            return false;
        }
        if let Some(helper) = instance::helper_window() {
            instance::send(helper, RELOAD_SETTINGS, None);
        }
    }
    true
}

extern "system" fn admin_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = (wparam.0 >> 16) as u32;
                if code == BN_CLICKED {
                    if id == ADM_OK && admin_save(hwnd) {
                        let _ = DestroyWindow(hwnd);
                    } else if id == ADM_CANCEL {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut _);
                SetTextColor(dc, COLORREF(0x0040_4040));
                SetBkMode(dc, TRANSPARENT);
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_groups_cover_all_32_switches_without_duplicates() {
        let mut seen: Vec<&str> = Vec::new();
        for g in TYPE_GROUPS {
            for &k in g.keys {
                assert!(
                    !seen.contains(&k),
                    "duplicate switch key in TYPE_GROUPS: {k}"
                );
                assert!(
                    SWITCHES.iter().any(|sw| sw.name == k),
                    "unknown switch key in TYPE_GROUPS: {k}"
                );
                seen.push(k);
            }
        }
        for sw in SWITCHES {
            assert!(
                seen.contains(&sw.name),
                "SWITCHES key missing from TYPE_GROUPS: {}",
                sw.name
            );
        }
        assert_eq!(seen.len(), SWITCHES.len());
        assert!(TYPE_GROUPS[11].keys.contains(&"other"));
    }

    #[test]
    fn type_group_state_distinguishes_all_on_partial_and_all_off() {
        let all_on = TypeSet::default();
        for i in 0..TYPE_GROUPS.len() {
            assert_eq!(type_group_state(all_on, i), GroupState::AllOn);
        }

        let no_svg = all_on.without("svg");
        assert_eq!(type_group_state(no_svg, 6), GroupState::Partial);
        assert!(
            !(0..TYPE_GROUPS.len()).all(|i| type_group_state(no_svg, i) == GroupState::AllOn)
        );

        let no_other = all_on.without("other");
        assert_eq!(type_group_state(no_other, 11), GroupState::Partial);

        let mut no_images = all_on;
        for &k in TYPE_GROUPS[6].keys {
            no_images.set(k, false);
        }
        assert_eq!(type_group_state(no_images, 6), GroupState::AllOff);
    }

    #[test]
    fn settings_is_dirty_ignores_locked_keys_and_tracks_all_four_apps() {
        let committed = Settings::default();
        let mut draft = committed.clone();
        draft.autoplay = false;
        draft.types.set("other", false);
        draft.apps.set(FileManager::FilePilot, true);
        draft.ui.docx_exact_mode = false;

        let all_locked = [
            ("media", "autoplay"),
            ("types", "other"),
            ("apps", "filepilot"),
            ("ui", "docx_exact_mode"),
        ];
        assert!(!settings_is_dirty(&draft, &committed, &all_locked));

        // Any single unlocked change makes draft dirty.
        for &(fm, key, _) in &THIRD_PARTY_MANAGERS {
            assert_eq!(FileManager::from_setting(key), Some(fm));
            let mut app_draft = committed.clone();
            app_draft.apps.set(fm, true);
            assert!(settings_is_dirty(&app_draft, &committed, &[]));
            assert!(!settings_is_dirty(&app_draft, &committed, &[("apps", key)]));
        }
    }

    #[test]
    fn office_availability_badges_cover_all_four_states() {
        assert_eq!(
            OfficeAvailability { word: true, powerpoint: true }.badge(),
            ("Word + PPT 已就绪", true)
        );
        assert_eq!(
            OfficeAvailability { word: true, powerpoint: false }.badge(),
            ("Word 已就绪", true)
        );
        assert_eq!(
            OfficeAvailability { word: false, powerpoint: true }.badge(),
            ("PowerPoint 已就绪", true)
        );
        assert_eq!(
            OfficeAvailability { word: false, powerpoint: false }.badge(),
            ("未检测到 Office（仅用原生极速渲染）", false)
        );
    }

    #[test]
    fn tab3_geometry_fits_zero_scroll_viewport_without_overlap() {
        let c1 = tab3_card1_rect();
        let c2 = tab3_fm_card_rect();
        let c3 = tab3_mgmt_card_rect();
        let footer_y = LOGICAL_H - FOOTER_H;

        assert_eq!((c1.y, c1.bottom()), (92.0, 424.0));
        assert_eq!((c2.y, c2.bottom()), (434.0, 516.0));
        assert_eq!((c3.y, c3.bottom()), (526.0, 614.0));
        assert!(c1.bottom() < c2.y);
        assert!(c2.bottom() < c3.y);
        assert!(c3.bottom() <= footer_y - 16.0);

        for i in 0..6 {
            let r = tab3_row_rect(i);
            assert!(r.y >= c1.y && r.bottom() <= c1.bottom());
        }
        let mut prev_right = c2.x;
        for i in 0..THIRD_PARTY_MANAGERS.len() {
            let chip = tab3_fm_chip_rect(i);
            assert!(chip.x > prev_right);
            assert!(chip.y >= c2.y && chip.bottom() <= c2.bottom());
            assert!(chip.right() <= c2.right() - 18.0 + 0.01);
            prev_right = chip.right();
        }
        let open_btn = tab3_open_file_btn_rect();
        let clear_btn = tab3_clear_cache_btn_rect();
        assert!(open_btn.y >= c3.y && open_btn.bottom() < clear_btn.y);
        assert!(clear_btn.bottom() <= c3.bottom());
    }

    #[test]
    fn tab5_geometry_and_custom_theme_dirty_tracking() {
        let footer_y = LOGICAL_H - FOOTER_H;
        // 5th nav tab fits well above Reset Defaults button.
        let nav4 = nav_tab_rect(4);
        assert!(nav4.bottom() < nav_reset_rect().y - 100.0);

        // Toolbar buttons sit strictly within 190..958 without horizontal overlap.
        let seg = tab5_seg_track_rect();
        let flt0 = tab5_filter_rect(0);
        let flt2 = tab5_filter_rect(2);
        let rf = tab5_refresh_btn_rect();
        let imp = tab5_import_btn_rect();
        let fld = tab5_folder_btn_rect();
        assert!(seg.right() < flt0.x);
        assert!(flt2.right() < rf.x);
        assert!(rf.right() < imp.x);
        assert!(imp.right() < fld.x);
        assert!((fld.right() - 958.0).abs() < 0.01);

        // Container bounds with and without inline trust banner stay cleanly above footer.
        let c_normal = tab5_container_rect(false);
        let trust = tab5_trust_banner_rect();
        let c_trust = tab5_container_rect(true);
        assert_eq!((c_normal.y, c_normal.bottom()), (136.0, 614.0));
        assert!(trust.bottom() < c_trust.y);
        assert_eq!(c_trust.bottom(), 614.0);
        assert!(c_normal.bottom() <= footer_y - 16.0);

        // 2-column card grid fits inside container width and 8 cards fit with zero scrollbar.
        let clip_h = c_normal.h - EXT_CAP_H * 2.0;
        assert!(EXT_PAD_X + EXT_CARD_W * 2.0 + EXT_COL_GAP <= c_normal.w - 14.0);
        assert!(ext_grid_content_height(8) <= clip_h);
        assert!(ext_grid_content_height(9) > clip_h);

        // `ui.custom_theme` participates in dirty tracking and respects admin locks.
        let committed = Settings::default();
        let mut draft = committed.clone();
        draft.ui.custom_theme = "nord-frost".to_string();
        assert!(settings_is_dirty(&draft, &committed, &[]));
        assert!(!settings_is_dirty(&draft, &committed, &[("ui", "custom_theme")]));
    }

    #[test]
    fn about_modal_and_tab_arg_geometry() {
        assert_eq!(Tab::from_arg("layout"), Some(Tab::Layout));
        assert_eq!(Tab::from_arg("Appearance"), Some(Tab::Appearance));
        assert_eq!(Tab::from_arg("preview"), Some(Tab::Preview));
        assert_eq!(Tab::from_arg("hotkeys"), Some(Tab::HotkeysAndFormats));
        assert_eq!(Tab::from_arg("  extensions  "), Some(Tab::Extensions));
        assert_eq!(Tab::from_arg("unknown"), None);

        let footer_y = LOGICAL_H - FOOTER_H;
        let reset = nav_reset_rect();
        let about = nav_about_rect();
        assert!(reset.bottom() < about.y);
        assert!(about.bottom() <= footer_y - 4.0);
        assert!(about.x >= 0.0 && about.right() < NAV_W);

        let modal = about_modal_rect();
        let lic = about_license_rect();
        let not = about_notices_rect();
        let cls = about_close_rect();
        assert!(modal.x > 0.0 && modal.right() < LOGICAL_W);
        assert!(modal.y > 0.0 && modal.bottom() < LOGICAL_H);
        assert!(lic.x >= modal.x && lic.right() < not.x);
        assert!(not.right() < cls.x && cls.right() <= modal.right());
        assert!(lic.bottom() <= modal.bottom() && cls.bottom() <= modal.bottom());
    }
}
