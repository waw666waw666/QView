//! The File card: shown for anything that cannot be previewed (unknown type, missing,
//! locked or corrupt file, or a file that crashed the last Viewer). It shows the file's
//! name, type, size and date, and the reason there is no preview.

use std::{
    io,
    path::Path,
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use super::{
    file_icons::{self, FileIconKind},
    locale::{self, CivilTime},
    theme, ui_icons, wrap, Align, Color, Dash, Document, Frame, Measure, Rect, Selectable, Size, Steps, TextStyle, Viewport,
};
use crate::host_frame::mix;

/// Files up to 2 MB that failed simply because their extension is unrecognized can be viewed
/// as plain text via the FileCard "按纯文本查看" action button.
const FORCE_TEXT_MAX_BYTES: u64 = 2 * 1024 * 1024;

static ACTION_HOOK: OnceLock<fn(&str)> = OnceLock::new();

/// Installs the Viewer action hook (`"open_external"`, `"reveal_explorer"`, `"open_as_text"`, `"open_as_hex"`),
/// once at startup from `win::platform::install()`.
pub fn install_action_hook(f: fn(&str)) -> bool {
    ACTION_HOOK.set(f).is_ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActionBtn {
    label: &'static str,
    action: &'static str,
    primary: bool,
}

pub struct FileCard {
    name: String,
    icon_kind: FileIconKind,
    /// "PDF 文件", "文件夹", "普通文件".
    kind: String,
    /// File byte size when on disk and not a directory (formatted at paint time).
    file_size: Option<u64>,
    /// Last modified time when available on disk.
    modified: Option<SystemTime>,
    reason: String,
    /// True when the item exists on disk (offers default-app open and Explorer reveal).
    on_disk: bool,
    /// True when the file exists on disk, is non-empty, <= 2 MB, and failed simply due to
    /// an unrecognized file type (offers "按纯文本查看").
    can_force_text: bool,
    /// Action buttons as last laid out in window coordinates.
    buttons: Vec<(Rect, &'static str)>,
    /// Viewport key `(width, height, scroll_y, scale_bits)` for which `buttons` was computed.
    buttons_key: Option<(i32, i32, i32, u32)>,
    /// Index of the currently hovered action button.
    hover_btn: Option<usize>,
    /// Optional per-instance action hook (for tests); falls back to [`ACTION_HOOK`].
    action_hook: Option<fn(&str)>,
}

/// A File card for `path`. `reason` = why it could not be previewed; `None` = unsupported type.
/// A file that cannot be found or read says so, whatever `reason` was given.
pub fn open(path: &Path, reason: Option<&str>) -> Box<dyn Document> {
    let meta = crate::documents::file_access::metadata(path);
    let unknown_type = meta.as_ref().is_ok_and(|m| m.is_file()) && reason.is_none();
    let reason = match (&meta, reason) {
        (Err(e), _) => io_reason(e),
        (Ok(_), Some(r)) => r.to_string(),
        (Ok(m), None) if m.is_dir() => "暂不支持预览文件夹".to_string(),
        (Ok(_), None) => match path.extension() {
            Some(e) => format!("暂不支持预览 .{} 文件", e.to_string_lossy()),
            None => "暂不支持预览此文件类型".to_string(),
        },
    };
    card(path, meta.ok(), reason, unknown_type)
}

/// The card a fresh Viewer shows for the file the previous Viewer died on, without
/// opening that file again.
pub fn couldnt_preview(path: &Path) -> Box<dyn Document> {
    card(
        path,
        crate::documents::file_access::metadata(path).ok(),
        "预览此文件时窗口异常退出，已跳过自动重试".to_string(),
        false,
    )
}

/// The card for a file that isn't on disk to look at (one inside an archive that couldn't
/// be copied out), saying why.
pub fn not_on_disk(path: &Path, reason: &str) -> Box<dyn Document> {
    card(path, None, reason.to_string(), false)
}

/// The card a pinned window shows when its file is renamed, moved or deleted while pinned.
pub fn moved_or_deleted(path: &Path) -> Box<dyn Document> {
    card(path, None, "此文件已被移动或删除".to_string(), false)
}

fn card(path: &Path, meta: Option<std::fs::Metadata>, reason: String, unknown_type: bool) -> Box<dyn Document> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let on_disk = meta.is_some();
    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let icon_kind = FileIconKind::for_path(path, is_dir);
    let kind = if is_dir {
        "文件夹".to_string()
    } else {
        match path.extension() {
            Some(e) => format!("{} 文件", e.to_string_lossy().to_uppercase()),
            None => "普通文件".to_string(),
        }
    };
    let file_size = meta.as_ref().filter(|m| !m.is_dir()).map(|m| m.len());
    let modified = meta.as_ref().and_then(|m| m.modified().ok());
    let can_force_text = unknown_type && file_size.is_some_and(|n| n > 0 && n <= FORCE_TEXT_MAX_BYTES);
    Box::new(FileCard {
        name,
        icon_kind,
        kind,
        file_size,
        modified,
        reason,
        on_disk,
        can_force_text,
        buttons: Vec::new(),
        buttons_key: None,
        hover_btn: None,
        action_hook: None,
    })
}

fn io_reason(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "找不到该文件，可能已被移动或删除".to_string(),
        io::ErrorKind::PermissionDenied => "无权限读取此文件".to_string(),
        _ => format!("无法读取此文件：{e}"),
    }
}

pub fn size_text(n: u64) -> String {
    const KB: f64 = 1024.0;
    match n {
        1 => "1 byte".to_string(),
        n if n < 1024 => format!("{n} bytes"),
        n if (n as f64) < KB * KB => format!("{:.1} KB", n as f64 / KB),
        n if (n as f64) < KB * KB * KB => format!("{:.1} MB", n as f64 / (KB * KB)),
        n => format!("{:.1} GB", n as f64 / (KB * KB * KB)),
    }
}

/// Compact size string (`B / KB / MB / GB`) matching the QView topbar format.
pub fn size_text_short(n: u64) -> String {
    const KB: f64 = 1024.0;
    match n {
        n if n < 1024 => format!("{n} B"),
        n if (n as f64) < KB * KB => format!("{:.1} KB", n as f64 / KB),
        n if (n as f64) < KB * KB * KB => format!("{:.1} MB", n as f64 / (KB * KB)),
        n => format!("{:.1} GB", n as f64 / (KB * KB * KB)),
    }
}

/// Display size matching the active chrome mode: compact `B / KB / MB / GB` in modern QView
/// chrome, preserving `"bytes"` / `"byte"` in legacy / headless unit tests.
pub(super) fn display_size(n: u64) -> String {
    if super::page_stack::legacy_chrome() {
        size_text(n)
    } else {
        size_text_short(n)
    }
}

/// "YYYY-MM-DD HH:MM", in local time (UTC until the Windows side installs its clock).
pub(super) fn date_text(t: SystemTime) -> String {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    date_text_civil(civil(secs))
}

/// [`date_text`] for a UTC date and time.
pub(super) fn date_text_civil(utc: CivilTime) -> String {
    let CivilTime { year, month, day, hour, minute } = (locale::get().local_time)(utc);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// The UTC date and time for seconds since 1970 (Howard Hinnant's algorithm).
pub(super) fn civil(secs: i64) -> CivilTime {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    CivilTime { year, month, day, hour: (rem / 3600) as u32, minute: (rem % 3600 / 60) as u32 }
}

fn hit_rect(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

struct CardLayout {
    card_rect: Rect,
    extent_h: i32,
    pad_x: i32,
    pad_top: i32,
    inner_w: i32,
    icon_sz: i32,
    gap_icon: i32,
    gap_meta: i32,
    gap_pill: i32,
    line_gap: i32,
    title_style: TextStyle,
    meta_style: TextStyle,
    reason_style: TextStyle,
    btn_style: TextStyle,
    title_lh: i32,
    meta_lh: i32,
    reason_lh: i32,
    btn_lh: i32,
    title_lines: Vec<String>,
    meta_lines: Vec<String>,
    reason_lines: Vec<String>,
    pill_pad_x: i32,
    pill_pad_y: i32,
    pill_w: i32,
    pill_h: i32,
    buttons: Vec<(Rect, ActionBtn)>,
}

impl FileCard {
    fn can_force_hex(&self) -> bool {
        self.on_disk && self.file_size.is_some_and(|n| n > 0)
    }

    fn action_defs(&self) -> Vec<ActionBtn> {
        if !self.on_disk {
            return Vec::new();
        }
        let mut out = vec![
            ActionBtn { label: "用默认应用打开", action: "open_external", primary: true },
            ActionBtn { label: "定位文件", action: "reveal_explorer", primary: false },
        ];
        if self.can_force_text {
            out.push(ActionBtn { label: "按纯文本查看", action: "open_as_text", primary: false });
        }
        if self.can_force_hex() {
            out.push(ActionBtn { label: "按 Hex 查看", action: "open_as_hex", primary: false });
        }
        out
    }

    fn details_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(n) = self.file_size {
            parts.push(display_size(n));
        }
        if let Some(t) = self.modified {
            parts.push(date_text(t));
        }
        (!parts.is_empty()).then(|| parts.join("  \u{b7}  "))
    }

    fn compute_layout(&self, vp: &Viewport, m: &dyn Measure) -> CardLayout {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();

        let margin = u.px(24).min((vp.width / 10).max(u.px(8).min(vp.width / 4))).max(0);
        let max_card_w = (vp.width - 2 * margin).max(1);
        let min_card_w = u.px(240).min(max_card_w);
        let card_w = max_card_w.clamp(min_card_w, u.px(520).max(min_card_w));
        let pad_x = u.px(28).min(card_w / 6).max(0);
        let pad_top = u.px(32);
        let pad_bot = u.px(28);
        let inner_w = (card_w - 2 * pad_x).max(1);
        let icon_sz = u.px(48);

        let title_style = TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(u.px(16)) }.colored(ui.text);
        let meta_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text_muted);
        let reason_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text_2);
        let btn_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text);

        let wrap_lines = |text: &str, max_w: i32, st: &TextStyle| -> Vec<String> {
            let mut out: Vec<String> = wrap::wrap(text, max_w.max(1), st, m)
                .into_iter()
                .map(|r| text[r].trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if out.is_empty() && !text.is_empty() {
                out.push(text.to_string());
            }
            out
        };

        let title_lines = wrap_lines(&self.name, inner_w, &title_style);
        let meta = match self.details_text() {
            Some(d) => format!("{}  \u{b7}  {d}", self.kind),
            None => self.kind.clone(),
        };
        let meta_lines = wrap_lines(&meta, inner_w, &meta_style);

        let pill_pad_x = u.px(14).min((inner_w / 6).max(0));
        let pill_pad_y = u.px(8);
        let reason_max_w = (inner_w - 2 * pill_pad_x).max(1);
        let reason_lines = wrap_lines(&self.reason, reason_max_w, &reason_style);

        let title_lh = m.line_height(&title_style);
        let meta_lh = m.line_height(&meta_style);
        let reason_lh = m.line_height(&reason_style);
        let btn_lh = m.line_height(&btn_style);
        let gap_icon = u.px(16);
        let gap_meta = u.px(6);
        let gap_pill = u.px(18);
        let gap_btns = u.px(16);
        let line_gap = u.px(2);

        let block_h = |count: usize, lh: i32| -> i32 {
            if count == 0 {
                0
            } else {
                count as i32 * lh + (count as i32 - 1) * line_gap
            }
        };
        let title_h = block_h(title_lines.len(), title_lh);
        let meta_h = block_h(meta_lines.len(), meta_lh);
        let reason_h = block_h(reason_lines.len(), reason_lh);
        let pill_h = if reason_lines.is_empty() { 0 } else { reason_h + 2 * pill_pad_y };
        let pill_w = if reason_lines.len() == 1 {
            (m.text_width(&reason_lines[0], &reason_style) + 2 * pill_pad_x)
                .min(inner_w)
                .max(u.px(120).min(inner_w))
        } else {
            inner_w
        };

        // Arrange action buttons into centered wrapped rows inside `inner_w`.
        let defs = self.action_defs();
        let btn_h = (btn_lh + u.px(12)).max(u.px(30));
        let btn_pad_x = u.px(14);
        let btn_gap_x = u.px(8);
        let btn_gap_y = u.px(8);
        let mut rows: Vec<Vec<(ActionBtn, i32)>> = Vec::new();
        for b in defs {
            let bw = (m.text_width(b.label, &btn_style) + 2 * btn_pad_x).min(inner_w).max(1);
            let fits = rows.last().is_some_and(|row| {
                let cur_w: i32 = row.iter().map(|(_, w)| *w).sum::<i32>() + row.len() as i32 * btn_gap_x;
                cur_w + bw <= inner_w
            });
            if fits {
                rows.last_mut().unwrap().push((b, bw));
            } else {
                rows.push(vec![(b, bw)]);
            }
        }
        let btns_h = if rows.is_empty() {
            0
        } else {
            rows.len() as i32 * btn_h + (rows.len() as i32 - 1) * btn_gap_y
        };

        let card_h = pad_top
            + icon_sz
            + gap_icon
            + title_h
            + gap_meta
            + meta_h
            + if pill_h > 0 { gap_pill + pill_h } else { 0 }
            + if btns_h > 0 { gap_btns + btns_h } else { 0 }
            + pad_bot;

        let extent_h = vp.height.max(card_h + 2 * margin);
        let card_x = (vp.width - card_w) / 2;
        let card_y = (((vp.height - card_h) * 44) / 100).max(margin) - vp.scroll_y;
        let card_rect = Rect::new(card_x, card_y, card_w, card_h);

        let mut buttons = Vec::new();
        if !rows.is_empty() {
            let mut by = card_y + pad_top + icon_sz + gap_icon + title_h + gap_meta + meta_h
                + if pill_h > 0 { gap_pill + pill_h } else { 0 }
                + gap_btns;
            for row in rows {
                let row_w: i32 = row.iter().map(|(_, w)| *w).sum::<i32>() + (row.len().saturating_sub(1) as i32) * btn_gap_x;
                let mut bx = card_x + (card_w - row_w) / 2;
                for (b, bw) in row {
                    buttons.push((Rect::new(bx, by, bw, btn_h), b));
                    bx += bw + btn_gap_x;
                }
                by += btn_h + btn_gap_y;
            }
        }

        CardLayout {
            card_rect,
            extent_h,
            pad_x,
            pad_top,
            inner_w,
            icon_sz,
            gap_icon,
            gap_meta,
            gap_pill,
            line_gap,
            title_style,
            meta_style,
            reason_style,
            btn_style,
            title_lh,
            meta_lh,
            reason_lh,
            btn_lh,
            title_lines,
            meta_lines,
            reason_lines,
            pill_pad_x,
            pill_pad_y,
            pill_w,
            pill_h,
            buttons,
        }
    }

    fn layout_key(vp: &Viewport) -> (i32, i32, i32, u32) {
        (vp.width, vp.height, vp.scroll_y, vp.scale.to_bits())
    }

    fn ensure_buttons(&mut self, vp: &Viewport, m: &dyn Measure) {
        let key = Self::layout_key(vp);
        if self.buttons_key != Some(key) {
            if self.on_disk {
                let l = self.compute_layout(vp, m);
                self.buttons = l.buttons.into_iter().map(|(r, b)| (r, b.action)).collect();
            } else {
                self.buttons.clear();
            }
            self.buttons_key = Some(key);
        }
    }
}

impl Document for FileCard {
    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Nothing
    }

    fn kind(&self) -> &'static str {
        "file-card"
    }

    fn force_text_available(&self) -> bool {
        self.can_force_text
    }

    fn force_hex_available(&self) -> bool {
        self.can_force_hex()
    }

    fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.ensure_buttons(vp, m);
        self.buttons.iter().any(|&(r, _)| hit_rect(r, x, y))
    }

    fn hover(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.ensure_buttons(vp, m);
        let next = if x < 0 || y < 0 {
            None
        } else {
            self.buttons.iter().position(|&(r, _)| hit_rect(r, x, y))
        };
        std::mem::replace(&mut self.hover_btn, next) != next
    }

    fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        self.ensure_buttons(vp, m);
        let action = self.buttons.iter().find_map(|&(r, act)| hit_rect(r, x, y).then_some(act))?;
        if let Some(hook) = self.action_hook.or_else(|| ACTION_HOOK.get().copied()) {
            hook(action);
        }
        Some(*vp)
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let surround = theme::surround();
        let l = self.compute_layout(vp, m);
        self.buttons = l.buttons.iter().map(|&(r, b)| (r, b.action)).collect();
        self.buttons_key = Some(Self::layout_key(vp));

        let mut f = Frame::new(surround.bg, Size { width: vp.width, height: l.extent_h }, Steps::for_viewport(vp));

        let card_rect = l.card_rect;
        let card_x = card_rect.x;
        let card_y = card_rect.y;
        let card_w = card_rect.w;
        let card_r = u.px(14) as f32;
        let stroke_w = u.px(1).max(1) as f32;

        // Soft elevation shadow + crisp rounded card container.
        ui_icons::rounded_box(
            &mut f,
            Rect::new(card_rect.x, card_rect.y + u.px(3).max(2), card_rect.w, card_rect.h),
            card_r,
            Some(ui.paper_shadow),
            None,
        );
        ui_icons::rounded_box(
            &mut f,
            card_rect,
            card_r,
            Some(ui.win_bg),
            Some((ui.border, stroke_w, Dash::Solid)),
        );

        let mut y = card_y + l.pad_top;
        file_icons::draw_entry(
            &mut f,
            Rect::new(card_x + (card_w - l.icon_sz) / 2, y, l.icon_sz, l.icon_sz),
            &self.name,
            self.icon_kind == FileIconKind::Folder,
            ui.dark,
        );
        y += l.icon_sz + l.gap_icon;

        let text_x = card_x + l.pad_x;
        for (i, line) in l.title_lines.iter().enumerate() {
            f.text(Rect::new(text_x, y, l.inner_w, l.title_lh), line.clone(), l.title_style);
            y += l.title_lh + if i + 1 < l.title_lines.len() { l.line_gap } else { 0 };
        }
        y += l.gap_meta;

        for (i, line) in l.meta_lines.iter().enumerate() {
            f.text(Rect::new(text_x, y, l.inner_w, l.meta_lh), line.clone(), l.meta_style);
            y += l.meta_lh + if i + 1 < l.meta_lines.len() { l.line_gap } else { 0 };
        }

        if l.pill_h > 0 {
            y += l.gap_pill;
            let pill_x = card_x + (card_w - l.pill_w) / 2;
            let pill_rect = Rect::new(pill_x, y, l.pill_w, l.pill_h);
            let pill_r = if l.reason_lines.len() == 1 {
                (l.pill_h as f32 * 0.5).min(u.px(16) as f32)
            } else {
                u.px(10) as f32
            };
            ui_icons::rounded_box(
                &mut f,
                pill_rect,
                pill_r,
                Some(ui.surface),
                Some((ui.border, stroke_w, Dash::Solid)),
            );
            let mut ry = y + l.pill_pad_y;
            let rx = pill_x + l.pill_pad_x;
            let rw = (l.pill_w - 2 * l.pill_pad_x).max(0);
            for (i, line) in l.reason_lines.iter().enumerate() {
                f.text(Rect::new(rx, ry, rw, l.reason_lh), line.clone(), l.reason_style);
                ry += l.reason_lh + if i + 1 < l.reason_lines.len() { l.line_gap } else { 0 };
            }
        }

        let btn_r = u.px(8) as f32;
        for (idx, &(rect, btn)) in l.buttons.iter().enumerate() {
            let hovered = self.hover_btn == Some(idx);
            let (fill, border, fg) = if btn.primary {
                let bg = if hovered {
                    mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.16)
                } else {
                    ui.accent
                };
                (bg, None, ui.accent_fg)
            } else {
                let bg = if hovered { ui.surface_hover } else { ui.surface };
                let bd = if hovered { ui.text_muted } else { ui.border_strong };
                (bg, Some((bd, stroke_w, Dash::Solid)), ui.text)
            };
            ui_icons::rounded_box(&mut f, rect, btn_r, Some(fill), border);
            let st = TextStyle { color: fg, ..l.btn_style };
            f.text(Rect::new(rect.x, rect.y + (rect.h - l.btn_lh) / 2, rect.w, l.btn_lh), btn.label, st);
        }
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{page_stack, FixedMeasure, Item};
    use std::sync::Mutex;

    static RECORDED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record_action(act: &str) {
        RECORDED.lock().unwrap().push(act.to_string());
    }

    #[test]
    fn size_text_short_matches_topbar_units() {
        assert_eq!(size_text_short(0), "0 B");
        assert_eq!(size_text_short(1), "1 B");
        assert_eq!(size_text_short(107), "107 B");
        assert_eq!(size_text_short(1024), "1.0 KB");
        assert_eq!(size_text_short(1024 * 1024 * 3), "3.0 MB");
    }

    #[test]
    fn file_card_buttons_hover_click_and_force_text_eligibility() {
        let dir = std::env::temp_dir().join(format!("qlite-fc-btn-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("blob.mystery");
        std::fs::write(&p, vec![0u8; 107]).unwrap();

        let meta = std::fs::metadata(&p).unwrap();
        let mut fc = FileCard {
            name: "blob.mystery".into(),
            icon_kind: FileIconKind::for_path(&p, false),
            kind: "MYSTERY 文件".into(),
            file_size: Some(meta.len()),
            modified: meta.modified().ok(),
            reason: "暂不支持预览 .mystery 文件".into(),
            on_disk: true,
            can_force_text: true,
            buttons: Vec::new(),
            buttons_key: None,
            hover_btn: None,
            action_hook: Some(record_action),
        };
        assert!(fc.force_text_available());
        assert!(fc.force_hex_available());

        // In modern chrome, size formats with "107 B".
        page_stack::set_show_label(false);
        let vp = Viewport::new(700, 500);
        let f = fc.view(&vp, &FixedMeasure);
        page_stack::set_show_label(true);
        let texts = f.texts();
        assert!(texts.iter().any(|t| t.contains("107 B")), "{texts:?}");
        assert!(texts.contains(&"用默认应用打开"));
        assert!(texts.contains(&"定位文件"));
        assert!(texts.contains(&"按纯文本查看"));
        assert!(texts.contains(&"按 Hex 查看"));

        let btn_center = |label: &str| {
            f.items
                .iter()
                .find_map(|i| match i {
                    Item::Text { rect, text, .. } if text == label => Some((rect.x + rect.w / 2, rect.y + rect.h / 2)),
                    _ => None,
                })
                .unwrap()
        };

        RECORDED.lock().unwrap().clear();
        for (label, want) in [
            ("用默认应用打开", "open_external"),
            ("定位文件", "reveal_explorer"),
            ("按纯文本查看", "open_as_text"),
            ("按 Hex 查看", "open_as_hex"),
        ] {
            let (x, y) = btn_center(label);
            assert!(fc.clickable_at(&vp, &FixedMeasure, x, y), "{label}");
            assert!(fc.hover(&vp, &FixedMeasure, x, y), "hover {label}");
            assert!(fc.click(&vp, &FixedMeasure, x, y).is_some(), "click {label}");
            assert_eq!(RECORDED.lock().unwrap().last().map(String::as_str), Some(want));
        }
        assert!(fc.hover(&vp, &FixedMeasure, -1, -1));

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn force_hex_available_only_for_non_empty_on_disk_files() {
        let dir = std::env::temp_dir().join(format!("qlite-fc-hex-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let vp = Viewport::new(700, 500);

        let bin = dir.join("payload.bin");
        std::fs::write(&bin, [0x89u8, 0x50, 0x4E, 0x47]).unwrap();
        let mut doc = open(&bin, Some("damaged file"));
        assert!(doc.force_hex_available());
        assert!(!doc.force_text_available());
        assert!(doc.view(&vp, &FixedMeasure).texts().contains(&"按 Hex 查看"));

        let empty = dir.join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        let mut empty_doc = open(&empty, None);
        assert!(!empty_doc.force_hex_available());
        assert!(!empty_doc.view(&vp, &FixedMeasure).texts().contains(&"按 Hex 查看"));

        let missing = dir.join("missing.bin");
        let mut missing_doc = open(&missing, None);
        assert!(!missing_doc.force_hex_available());
        assert!(!missing_doc.view(&vp, &FixedMeasure).texts().contains(&"按 Hex 查看"));

        let mut dir_doc = open(&dir, None);
        assert!(!dir_doc.force_hex_available());
        assert!(!dir_doc.view(&vp, &FixedMeasure).texts().contains(&"按 Hex 查看"));

        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&empty);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn narrow_viewport_keeps_margins_and_buttons_recompute_on_resize_or_scroll() {
        let dir = std::env::temp_dir().join(format!("qlite-fc-narrow-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("very-long-filename-example.mystery");
        std::fs::write(&p, vec![1u8; 64]).unwrap();

        let meta = std::fs::metadata(&p).unwrap();
        let mut fc = FileCard {
            name: "very-long-filename-example.mystery".into(),
            icon_kind: FileIconKind::for_path(&p, false),
            kind: "MYSTERY 文件".into(),
            file_size: Some(meta.len()),
            modified: meta.modified().ok(),
            reason: "暂不支持预览 .mystery 文件".into(),
            on_disk: true,
            can_force_text: true,
            buttons: Vec::new(),
            buttons_key: None,
            hover_btn: None,
            action_hook: Some(record_action),
        };

        // Narrow viewports (< 288 px) keep positive horizontal margins and never overflow.
        for w in [260, 200, 120, 60] {
            let vp = Viewport::new(w, 400);
            let l = fc.compute_layout(&vp, &FixedMeasure);
            assert!(l.card_rect.x > 0, "w={w}: x={}", l.card_rect.x);
            assert!(l.card_rect.right() < w, "w={w}: right={}", l.card_rect.right());
            assert!(l.inner_w <= l.card_rect.w, "w={w}: inner_w={} > card_w={}", l.inner_w, l.card_rect.w);
        }

        // Buttons refresh cleanly when viewport resizes or scrolls without an intervening view().
        let vp1 = Viewport::new(700, 500);
        let _ = fc.view(&vp1, &FixedMeasure);
        let b1 = fc.buttons[0].0;
        let vp2 = Viewport::new(900, 500).scrolled(0, 40);
        assert!(fc.clickable_at(&vp2, &FixedMeasure, b1.x + 100 + b1.w / 2, b1.y - 40 + b1.h / 2));
        let b2 = fc.buttons[0].0;
        assert_eq!(b2.x, b1.x + 100);
        assert_eq!(b2.y, b1.y - 40);

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir(&dir);
    }
}
