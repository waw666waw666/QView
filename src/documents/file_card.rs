//! The File card: shown for anything that cannot be previewed (unknown type, missing,
//! locked or corrupt file, or a file that crashed the last Viewer). It shows the file's
//! name, type, size and date, and the reason there is no preview.

use std::{
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use super::{
    file_icons::{self, FileIconKind},
    locale::{self, CivilTime},
    theme, ui_icons, wrap, Align, Dash, Document, Frame, Measure, Rect, Selectable, Size, Steps, TextStyle, Viewport,
};


pub struct FileCard {
    name: String,
    icon_kind: FileIconKind,
    /// "PDF 文件", "文件夹", "普通文件".
    kind: String,
    /// Size and date, when the file could be read: "2.5 KB · 2021-03-04 12:00".
    details: Option<String>,
    reason: String,
}

/// A File card for `path`. `reason` = why it could not be previewed; `None` = unsupported type.
/// A file that cannot be found or read says so, whatever `reason` was given.
pub fn open(path: &Path, reason: Option<&str>) -> Box<dyn Document> {
    let meta = crate::documents::file_access::metadata(path);
    let reason = match (&meta, reason) {
        (Err(e), _) => io_reason(e),
        (Ok(_), Some(r)) => r.to_string(),
        (Ok(m), None) if m.is_dir() => "暂不支持预览文件夹".to_string(),
        (Ok(_), None) => match path.extension() {
            Some(e) => format!("暂不支持预览 .{} 文件", e.to_string_lossy()),
            None => "暂不支持预览此文件类型".to_string(),
        },
    };
    card(path, meta.ok(), reason)
}

/// The card a fresh Viewer shows for the file the previous Viewer died on, without
/// opening that file again.
pub fn couldnt_preview(path: &Path) -> Box<dyn Document> {
    card(
        path,
        crate::documents::file_access::metadata(path).ok(),
        "预览此文件时窗口异常退出，已跳过自动重试".to_string(),
    )
}

/// The card for a file that isn't on disk to look at (one inside an archive that couldn't
/// be copied out), saying why.
pub fn not_on_disk(path: &Path, reason: &str) -> Box<dyn Document> {
    card(path, None, reason.to_string())
}

/// The card a pinned window shows when its file is renamed, moved or deleted while pinned.
pub fn moved_or_deleted(path: &Path) -> Box<dyn Document> {
    card(path, None, "此文件已被移动或删除".to_string())
}

fn card(path: &Path, meta: Option<std::fs::Metadata>, reason: String) -> Box<dyn Document> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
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
    let details = meta.map(|m| {
        let mut parts = Vec::new();
        if !m.is_dir() {
            parts.push(size_text(m.len()));
        }
        if let Ok(t) = m.modified() {
            parts.push(date_text(t));
        }
        parts.join("  \u{b7}  ")
    });
    Box::new(FileCard { name, icon_kind, kind, details: details.filter(|d| !d.is_empty()), reason })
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

impl Document for FileCard {
    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Nothing
    }

    fn kind(&self) -> &'static str {
        "file-card"
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let surround = theme::surround();

        let margin = u.px(24);
        let avail_w = (vp.width - 2 * margin).max(0);
        let card_w = avail_w.clamp(u.px(240), u.px(440)).min(vp.width.max(u.px(120)));
        let pad_x = u.px(28).min(card_w / 6);
        let pad_top = u.px(32);
        let pad_bot = u.px(28);
        let inner_w = (card_w - 2 * pad_x).max(u.px(80));
        let icon_sz = u.px(48);

        let title_style = TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(u.px(16)) }.colored(ui.text);
        let meta_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text_muted);
        let reason_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text_2);

        let wrap_lines = |text: &str, max_w: i32, st: &TextStyle| -> Vec<String> {
            let mut out: Vec<String> = wrap::wrap(text, max_w.max(u.px(40)), st, m)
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
        let meta = match &self.details {
            Some(d) => format!("{}  \u{b7}  {d}", self.kind),
            None => self.kind.clone(),
        };
        let meta_lines = wrap_lines(&meta, inner_w, &meta_style);

        let pill_pad_x = u.px(14);
        let pill_pad_y = u.px(8);
        let reason_max_w = (inner_w - 2 * pill_pad_x).max(u.px(60));
        let reason_lines = wrap_lines(&self.reason, reason_max_w, &reason_style);

        let title_lh = m.line_height(&title_style);
        let meta_lh = m.line_height(&meta_style);
        let reason_lh = m.line_height(&reason_style);
        let gap_icon = u.px(16);
        let gap_meta = u.px(6);
        let gap_pill = u.px(18);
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

        let card_h = pad_top
            + icon_sz
            + gap_icon
            + title_h
            + gap_meta
            + meta_h
            + if pill_h > 0 { gap_pill + pill_h } else { 0 }
            + pad_bot;

        let extent_h = vp.height.max(card_h + 2 * margin);
        let mut f = Frame::new(surround.bg, Size { width: vp.width, height: extent_h }, Steps::for_viewport(vp));

        let card_x = (vp.width - card_w) / 2;
        let card_y = (((vp.height - card_h) * 44) / 100).max(margin) - vp.scroll_y;
        let card_rect = Rect::new(card_x, card_y, card_w, card_h);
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

        let mut y = card_y + pad_top;
        file_icons::draw(
            &mut f,
            Rect::new(card_x + (card_w - icon_sz) / 2, y, icon_sz, icon_sz),
            self.icon_kind,
            ui.dark,
        );
        y += icon_sz + gap_icon;

        let text_x = card_x + pad_x;
        for (i, line) in title_lines.iter().enumerate() {
            f.text(Rect::new(text_x, y, inner_w, title_lh), line.clone(), title_style);
            y += title_lh + if i + 1 < title_lines.len() { line_gap } else { 0 };
        }
        y += gap_meta;

        for (i, line) in meta_lines.iter().enumerate() {
            f.text(Rect::new(text_x, y, inner_w, meta_lh), line.clone(), meta_style);
            y += meta_lh + if i + 1 < meta_lines.len() { line_gap } else { 0 };
        }

        if pill_h > 0 {
            y += gap_pill;
            let pill_x = card_x + (card_w - pill_w) / 2;
            let pill_rect = Rect::new(pill_x, y, pill_w, pill_h);
            let pill_r = if reason_lines.len() == 1 {
                (pill_h as f32 * 0.5).min(u.px(16) as f32)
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
            let mut ry = y + pill_pad_y;
            let rx = pill_x + pill_pad_x;
            let rw = (pill_w - 2 * pill_pad_x).max(0);
            for (i, line) in reason_lines.iter().enumerate() {
                f.text(Rect::new(rx, ry, rw, reason_lh), line.clone(), reason_style);
                ry += reason_lh + if i + 1 < reason_lines.len() { line_gap } else { 0 };
            }
        }
        f
    }
}
