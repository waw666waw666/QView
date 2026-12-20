//! Async wrapper document for files previewed through an installed external converter plugin.
//!
//! On construction, [`PluginDoc::open`] asks the Helper's DecoderBroker to run the trusted
//! plugin via `Platform::request_plugin_convert`. While the conversion runs, it renders a clean
//! loading card with fallback buttons (`按纯文本查看` / `按 Hex 查看`). Once the broker delivers
//! a converted output handle, the Viewer builds a native QView [`Document`] via
//! [`super::open_plugin_output_file`] / [`super::open_plugin_output`] and hot-swaps it in via
//! [`Document::apply_plugin_output`], after which `PluginDoc` transparently delegates every
//! `Document` trait method to the inner native document.

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use crate::extensions::PluginRoute;
use crate::host_frame::mix;

use super::{
    file_icons,
    media, outline, show_all, theme, ui_icons, wrap, Align, Bitmap, Color, Dash, Document, Frame,
    Host, Measure, OpenContext, Rect, SearchHit, Selectable, Size, Steps, TextStyle, Viewport,
};

const BROKER_UNAVAILABLE_MSG: &str = "后台服务未响应，请确保 QView 托盘进程已运行";

enum PluginState {
    Loading,
    Ready(Box<dyn Document>),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActionBtn {
    label: &'static str,
    action: &'static str,
    primary: bool,
}

/// Wrapper document for a file claimed by an installed format-converter plugin.
pub struct PluginDoc {
    plugin_id: String,
    plugin_name: String,
    source_path: PathBuf,
    host: Host,
    state: PluginState,
    started_at: Instant,
    buttons: Vec<(Rect, &'static str)>,
    buttons_key: Option<(i32, i32, i32, u32)>,
    hover_btn: Option<usize>,
    pressed_btn: Option<usize>,
}

impl PluginDoc {
    /// Constructs a `PluginDoc` and immediately requests background conversion from the broker.
    pub fn new(path: &Path, route: &PluginRoute, host: Host) -> Self {
        let dispatched = (host.platform.request_plugin_convert)(&route.plugin_id, path);
        let state = if dispatched {
            PluginState::Loading
        } else {
            PluginState::Failed(BROKER_UNAVAILABLE_MSG.to_string())
        };
        PluginDoc {
            plugin_id: route.plugin_id.clone(),
            plugin_name: route.plugin_name.clone(),
            source_path: path.to_path_buf(),
            host,
            state,
            started_at: Instant::now(),
            buttons: Vec::new(),
            buttons_key: None,
            hover_btn: None,
            pressed_btn: None,
        }
    }

    /// Opens a file routed to an installed converter plugin, boxed as a [`Document`].
    pub fn open(path: &Path, route: &PluginRoute, ctx: &OpenContext) -> Box<dyn Document> {
        Box::new(Self::new(path, route, ctx.host))
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn plugin_name(&self) -> &str {
        &self.plugin_name
    }

    pub fn source_path(&self) -> &Path {
        &self.source_path
    }

    fn file_name(&self) -> String {
        self.source_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.source_path.display().to_string())
    }

    fn layout_key(vp: &Viewport) -> (i32, i32, i32, u32) {
        (vp.width, vp.height, vp.scroll_y, vp.scale.to_bits())
    }

    fn action_defs(&self) -> Vec<ActionBtn> {
        match &self.state {
            PluginState::Loading => vec![
                ActionBtn { label: "按纯文本查看", action: "open_as_text", primary: false },
                ActionBtn { label: "按 Hex 查看", action: "open_as_hex", primary: false },
            ],
            PluginState::Failed(_) => vec![
                ActionBtn { label: "重试", action: "retry_plugin", primary: true },
                ActionBtn { label: "打开扩展中心", action: "open_settings_extensions", primary: false },
                ActionBtn { label: "按纯文本查看", action: "open_as_text", primary: false },
                ActionBtn { label: "按 Hex 查看", action: "open_as_hex", primary: false },
            ],
            PluginState::Ready(_) => Vec::new(),
        }
    }

    fn compute_card_layout(&self, vp: &Viewport, m: &dyn Measure) -> CardLayout {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let is_loading = matches!(self.state, PluginState::Loading);

        let margin = u.px(24).min((vp.width / 10).max(u.px(8).min(vp.width / 4))).max(0);
        let max_card_w = (vp.width - 2 * margin).max(1);
        let min_card_w = u.px(240).min(max_card_w);
        let card_w = max_card_w.clamp(min_card_w, u.px(520).max(min_card_w));
        let pad_x = u.px(28).min(card_w / 6).max(0);
        let pad_top = u.px(26);
        let pad_bot = u.px(26);
        let inner_w = (card_w - 2 * pad_x).max(1);
        let line_gap = u.px(3);

        let badge_style = TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(u.px(11)) }
            .colored(if is_loading { ui.accent } else { ui.text });
        let title_style = TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(u.px(16)) }.colored(ui.text);
        let sub_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text_2);
        let btn_style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text);

        let badge_lh = m.line_height(&badge_style);
        let title_lh = m.line_height(&title_style);
        let sub_lh = m.line_height(&sub_style);
        let btn_lh = m.line_height(&btn_style);

        let mut rel_y = pad_top;

        // Top badge pill.
        let badge_text = if is_loading {
            format!("格式插件 · {}", self.plugin_name)
        } else {
            format!("插件转换失败 · {}", self.plugin_name)
        };
        let badge_h = (badge_lh + u.px(8)).max(u.px(22));
        let badge_w = (m.text_width(&badge_text, &badge_style) + u.px(18)).min(inner_w).max(1);
        let badge_y = rel_y;
        rel_y += badge_h + u.px(16);

        // File icon.
        let icon_sz = u.px(44);
        let icon_y = rel_y;
        rel_y += icon_sz + u.px(14);

        // Target filename.
        let title_y = rel_y;
        let name = self.file_name();
        let title_lines = wrap_lines(&name, inner_w, &title_style, m);
        rel_y += block_h(title_lines.len(), title_lh, line_gap) + u.px(16);

        // Thin animated progress bar when loading.
        let track_h = u.px(6).max(4);
        let track_y = if is_loading {
            let y = rel_y;
            rel_y += track_h + u.px(12);
            Some(y)
        } else {
            None
        };

        // Status / error message pill.
        let msg_text = match &self.state {
            PluginState::Loading => format!("正在通过插件 {} 转换...", self.plugin_name),
            PluginState::Failed(reason) => reason.clone(),
            PluginState::Ready(_) => String::new(),
        };
        let pill_pad_x = u.px(14).min((inner_w / 6).max(0));
        let pill_pad_y = u.px(8);
        let msg_max_w = (inner_w - 2 * pill_pad_x).max(1);
        let msg_lines = wrap_lines(&msg_text, msg_max_w, &sub_style, m);
        let msg_y = rel_y;
        let msg_h = if msg_lines.is_empty() {
            0
        } else {
            block_h(msg_lines.len(), sub_lh, line_gap) + 2 * pill_pad_y
        };
        let msg_w = if msg_lines.len() == 1 {
            (m.text_width(&msg_lines[0], &sub_style) + 2 * pill_pad_x)
                .min(inner_w)
                .max(u.px(140).min(inner_w))
        } else {
            inner_w
        };
        if msg_h > 0 {
            rel_y += msg_h;
        }

        // Action buttons arranged in centered wrapped rows inside `inner_w`.
        let defs = self.action_defs();
        let btn_h = (btn_lh + u.px(12)).max(u.px(32));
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
        let btns_start_y = rel_y + u.px(18);
        let btns_h = if rows.is_empty() {
            0
        } else {
            rows.len() as i32 * btn_h + (rows.len() as i32 - 1) * btn_gap_y
        };
        if btns_h > 0 {
            rel_y = btns_start_y + btns_h;
        }
        rel_y += pad_bot;

        let card_h = rel_y;
        let extent_h = vp.height.max(card_h + 2 * margin);
        let card_x = (vp.width - card_w) / 2;
        let card_y = (((vp.height - card_h) * 44) / 100).max(margin) - vp.scroll_y;
        let card_rect = Rect::new(card_x, card_y, card_w, card_h);

        let mut buttons = Vec::new();
        let mut by = card_y + btns_start_y;
        for row in rows {
            let row_w: i32 = row.iter().map(|(_, w)| *w).sum::<i32>()
                + (row.len().saturating_sub(1) as i32) * btn_gap_x;
            let mut bx = card_x + (card_w - row_w) / 2;
            for (b, bw) in row {
                buttons.push((Rect::new(bx, by, bw, btn_h), b));
                bx += bw + btn_gap_x;
            }
            by += btn_h + btn_gap_y;
        }

        CardLayout {
            card_rect,
            extent_h,
            pad_x,
            inner_w,
            line_gap,
            is_loading,
            badge_y,
            badge_w,
            badge_h,
            badge_text,
            icon_y,
            icon_sz,
            title_y,
            title_lines,
            track_y,
            track_h,
            msg_y,
            msg_w,
            msg_h,
            pill_pad_x,
            pill_pad_y,
            msg_lines,
            buttons,
            badge_style,
            title_style,
            sub_style,
            btn_style,
            badge_lh,
            title_lh,
            sub_lh,
            btn_lh,
        }
    }

    fn ensure_buttons(&mut self, vp: &Viewport, m: &dyn Measure) {
        if matches!(self.state, PluginState::Ready(_)) {
            return;
        }
        let key = Self::layout_key(vp);
        if self.buttons_key != Some(key) {
            let l = self.compute_card_layout(vp, m);
            self.buttons = l.buttons.into_iter().map(|(r, b)| (r, b.action)).collect();
            self.buttons_key = Some(key);
        }
    }

    fn render_card(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let surround = theme::surround();
        let l = self.compute_card_layout(vp, m);
        self.buttons = l.buttons.iter().map(|&(r, b)| (r, b.action)).collect();
        self.buttons_key = Some(Self::layout_key(vp));

        let mut f = Frame::new(
            surround.bg,
            Size { width: vp.width, height: l.extent_h },
            Steps::for_viewport(vp),
        );

        let card_rect = l.card_rect;
        let card_x = card_rect.x;
        let card_y = card_rect.y;
        let card_w = card_rect.w;
        let card_r = u.px(14) as f32;
        let stroke_w = u.px(1).max(1) as f32;

        // Soft elevation shadow + crisp rounded card shell.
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

        // Top badge pill.
        let badge_rect = Rect::new(card_x + (card_w - l.badge_w) / 2, card_y + l.badge_y, l.badge_w, l.badge_h);
        let badge_r = (l.badge_h as f32 * 0.5).min(u.px(12) as f32);
        let (badge_fill, badge_bd) = if l.is_loading {
            (ui.accent_soft, ui.border_strong)
        } else {
            (
                mix(ui.win_bg, ui.danger_hover, if ui.dark { 0.20 } else { 0.09 }),
                mix(ui.border, ui.danger_hover, 0.45),
            )
        };
        ui_icons::rounded_box(
            &mut f,
            badge_rect,
            badge_r,
            Some(badge_fill),
            Some((badge_bd, stroke_w, Dash::Solid)),
        );
        f.text(
            Rect::new(badge_rect.x, badge_rect.y + (badge_rect.h - l.badge_lh) / 2, badge_rect.w, l.badge_lh),
            l.badge_text,
            l.badge_style,
        );

        // File icon.
        let file_name = self.source_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        file_icons::draw_entry(
            &mut f,
            Rect::new(card_x + (card_w - l.icon_sz) / 2, card_y + l.icon_y, l.icon_sz, l.icon_sz),
            file_name,
            false,
            ui.dark,
        );

        // Target filename.
        let text_x = card_x + l.pad_x;
        let mut y = card_y + l.title_y;
        for (i, line) in l.title_lines.iter().enumerate() {
            f.text(Rect::new(text_x, y, l.inner_w, l.title_lh), line.clone(), l.title_style);
            y += l.title_lh + if i + 1 < l.title_lines.len() { l.line_gap } else { 0 };
        }

        // Smooth indeterminate progress pill while loading.
        if let Some(track_rel_y) = l.track_y {
            let track_w = l.inner_w.min(u.px(280)).max(u.px(40).min(l.inner_w));
            let track_x = card_x + (card_w - track_w) / 2;
            let track_y = card_y + track_rel_y;
            let track_r = (l.track_h as f32) * 0.5;
            ui_icons::rounded_box(
                &mut f,
                Rect::new(track_x, track_y, track_w, l.track_h),
                track_r,
                Some(ui.surface),
                None,
            );
            let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
            let cycle_ms = 1400u64;
            let phase = (elapsed_ms % cycle_ms) as f32 / cycle_ms as f32;
            let tri = if phase < 0.5 { phase * 2.0 } else { (1.0 - phase) * 2.0 };
            let ease = tri * tri * (3.0 - 2.0 * tri);
            let thumb_w = (track_w * 34 / 100).max(u.px(28).min(track_w)).min(track_w);
            let travel = (track_w - thumb_w).max(0);
            let thumb_x = track_x + (travel as f32 * ease).round() as i32;
            ui_icons::rounded_box(
                &mut f,
                Rect::new(thumb_x, track_y, thumb_w, l.track_h),
                track_r,
                Some(ui.accent),
                None,
            );
        }

        // Status / error message pill.
        if l.msg_h > 0 {
            let pill_x = card_x + (card_w - l.msg_w) / 2;
            let pill_y = card_y + l.msg_y;
            let pill_r = if l.msg_lines.len() == 1 {
                (l.msg_h as f32 * 0.5).min(u.px(16) as f32)
            } else {
                u.px(10) as f32
            };
            ui_icons::rounded_box(
                &mut f,
                Rect::new(pill_x, pill_y, l.msg_w, l.msg_h),
                pill_r,
                Some(ui.surface),
                Some((ui.border, stroke_w, Dash::Solid)),
            );
            let mut my = pill_y + l.pill_pad_y;
            let mx = pill_x + l.pill_pad_x;
            let mw = (l.msg_w - 2 * l.pill_pad_x).max(0);
            for (i, line) in l.msg_lines.iter().enumerate() {
                f.text(Rect::new(mx, my, mw, l.sub_lh), line.clone(), l.sub_style);
                my += l.sub_lh + if i + 1 < l.msg_lines.len() { l.line_gap } else { 0 };
            }
        }

        // Action buttons.
        let btn_r = u.px(8) as f32;
        for (idx, &(rect, btn)) in l.buttons.iter().enumerate() {
            let hovered = self.hover_btn == Some(idx);
            let pressed = self.pressed_btn == Some(idx);
            let (fill, border, fg) = if btn.primary {
                let bg = if pressed {
                    mix(ui.accent, if ui.dark { Color::WHITE } else { Color::BLACK }, 0.16)
                } else if hovered {
                    mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.14)
                } else {
                    ui.accent
                };
                (bg, None, ui.accent_fg)
            } else {
                let bg = if pressed {
                    ui.surface_press
                } else if hovered {
                    ui.surface_hover
                } else {
                    ui.surface
                };
                let bd = if pressed {
                    ui.text_2
                } else if hovered {
                    ui.text_muted
                } else {
                    ui.border_strong
                };
                (bg, Some((bd, stroke_w, Dash::Solid)), ui.text)
            };
            ui_icons::rounded_box(&mut f, rect, btn_r, Some(fill), border);
            let st = TextStyle { color: fg, bold: btn.primary, ..l.btn_style };
            f.text(
                Rect::new(rect.x, rect.y + (rect.h - l.btn_lh) / 2, rect.w, l.btn_lh),
                btn.label,
                st,
            );
        }

        f
    }
}

struct CardLayout {
    card_rect: Rect,
    extent_h: i32,
    pad_x: i32,
    inner_w: i32,
    line_gap: i32,
    is_loading: bool,
    badge_y: i32,
    badge_w: i32,
    badge_h: i32,
    badge_text: String,
    icon_y: i32,
    icon_sz: i32,
    title_y: i32,
    title_lines: Vec<String>,
    track_y: Option<i32>,
    track_h: i32,
    msg_y: i32,
    msg_w: i32,
    msg_h: i32,
    pill_pad_x: i32,
    pill_pad_y: i32,
    msg_lines: Vec<String>,
    buttons: Vec<(Rect, ActionBtn)>,
    badge_style: TextStyle,
    title_style: TextStyle,
    sub_style: TextStyle,
    btn_style: TextStyle,
    badge_lh: i32,
    title_lh: i32,
    sub_lh: i32,
    btn_lh: i32,
}

impl Document for PluginDoc {
    fn kind(&self) -> &'static str {
        match &self.state {
            PluginState::Ready(inner) => inner.kind(),
            PluginState::Loading => "plugin-loading",
            PluginState::Failed(_) => "plugin-failed",
        }
    }

    fn view(&mut self, vp: &Viewport, measure: &dyn Measure) -> Frame {
        if let PluginState::Ready(inner) = &mut self.state {
            return inner.view(vp, measure);
        }
        self.render_card(vp, measure)
    }

    fn tabs(&self) -> Vec<String> {
        match &self.state {
            PluginState::Ready(inner) => inner.tabs(),
            _ => Vec::new(),
        }
    }

    fn active_tab(&self) -> usize {
        match &self.state {
            PluginState::Ready(inner) => inner.active_tab(),
            _ => 0,
        }
    }

    fn select_tab(&mut self, index: usize) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.select_tab(index),
            _ => false,
        }
    }

    fn click(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        if let PluginState::Ready(inner) = &mut self.state {
            return inner.click(vp, measure, x, y);
        }
        self.ensure_buttons(vp, measure);
        let action = self.buttons.iter().find_map(|&(r, act)| hit_rect(r, x, y).then_some(act))?;
        self.pressed_btn = None;
        (self.host.platform.trigger_action)(action);
        Some(*vp)
    }

    fn click_with(
        &mut self,
        vp: &Viewport,
        measure: &dyn Measure,
        x: i32,
        y: i32,
        ctrl: bool,
        shift: bool,
    ) -> Option<Viewport> {
        if let PluginState::Ready(inner) = &mut self.state {
            return inner.click_with(vp, measure, x, y, ctrl, shift);
        }
        self.click(vp, measure, x, y)
    }

    fn clickable_at(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        if let PluginState::Ready(inner) = &mut self.state {
            return inner.clickable_at(vp, measure, x, y);
        }
        self.ensure_buttons(vp, measure);
        self.buttons.iter().any(|&(r, _)| hit_rect(r, x, y))
    }

    fn selectable(&mut self) -> Selectable<'_> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.selectable(),
            _ => Selectable::Nothing,
        }
    }

    fn busy(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.busy(),
            _ => false,
        }
    }

    fn capped(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.capped(),
            _ => false,
        }
    }

    fn show_all(&self) -> Option<show_all::AllCost> {
        match &self.state {
            PluginState::Ready(inner) => inner.show_all(),
            _ => None,
        }
    }

    fn view_key(&self) -> Option<&'static str> {
        match &self.state {
            PluginState::Ready(inner) => inner.view_key(),
            _ => None,
        }
    }

    fn stop_before_exit(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.stop_before_exit(),
            _ => false,
        }
    }

    fn page_at(&self, vp: &Viewport) -> Option<usize> {
        match &self.state {
            PluginState::Ready(inner) => inner.page_at(vp),
            _ => None,
        }
    }

    fn page_scroll(&self, vp: &Viewport, page: usize) -> Option<i32> {
        match &self.state {
            PluginState::Ready(inner) => inner.page_scroll(vp, page),
            _ => None,
        }
    }

    fn media_key(&mut self, key: media::PlayKey) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.media_key(key),
            _ => false,
        }
    }

    fn drag(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.drag(vp, x, y),
            _ => false,
        }
    }

    fn take_volume(&mut self) -> Option<u8> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.take_volume(),
            _ => None,
        }
    }

    fn repaint_after(&self) -> Option<u32> {
        match &self.state {
            PluginState::Ready(inner) => inner.repaint_after(),
            PluginState::Loading => Some(80),
            PluginState::Failed(_) => None,
        }
    }

    fn servers_answered(&mut self, ask: u32, yes: bool) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.servers_answered(ask, yes),
            _ => false,
        }
    }

    fn outline(&self) -> Vec<outline::OutlineItem> {
        match &self.state {
            PluginState::Ready(inner) => inner.outline(),
            _ => Vec::new(),
        }
    }

    fn outline_scroll(&self, vp: &Viewport, item: &outline::OutlineItem) -> i32 {
        match &self.state {
            PluginState::Ready(inner) => inner.outline_scroll(vp, item),
            _ => item.target_y,
        }
    }

    fn active_outline(&self, vp: &Viewport) -> Option<usize> {
        match &self.state {
            PluginState::Ready(inner) => inner.active_outline(vp),
            _ => None,
        }
    }

    fn docx_exact_mode(&self) -> Option<bool> {
        match &self.state {
            PluginState::Ready(inner) => inner.docx_exact_mode(),
            _ => None,
        }
    }

    fn docx_upgrading(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.docx_upgrading(),
            _ => false,
        }
    }

    fn toggle_docx_mode(&mut self) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.toggle_docx_mode(),
            _ => false,
        }
    }

    fn apply_word_pdf(&mut self, pdf: Box<dyn Document>) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.apply_word_pdf(pdf),
            _ => false,
        }
    }

    fn word_pdf_failed(&mut self) {
        if let PluginState::Ready(inner) = &mut self.state {
            inner.word_pdf_failed();
        }
    }

    fn md_filter_ai(&self) -> Option<bool> {
        match &self.state {
            PluginState::Ready(inner) => inner.md_filter_ai(),
            _ => None,
        }
    }

    fn set_md_filter_ai(&mut self, on: bool) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.set_md_filter_ai(on),
            _ => false,
        }
    }

    fn rotate_image_cw(&mut self) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.rotate_image_cw(),
            _ => false,
        }
    }

    fn toggle_image_checker(&mut self) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.toggle_image_checker(),
            _ => false,
        }
    }

    fn image_checker(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.image_checker(),
            _ => false,
        }
    }

    fn in_subview(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.in_subview(),
            _ => false,
        }
    }

    fn subview_trail(&self) -> Vec<String> {
        match &self.state {
            PluginState::Ready(inner) => inner.subview_trail(),
            _ => Vec::new(),
        }
    }

    fn subview_path(&self) -> Option<PathBuf> {
        match &self.state {
            PluginState::Ready(inner) => inner.subview_path(),
            _ => None,
        }
    }

    fn go_back(&mut self) -> Option<Viewport> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.go_back(),
            _ => None,
        }
    }

    fn hover(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        if let PluginState::Ready(inner) = &mut self.state {
            return inner.hover(vp, measure, x, y);
        }
        self.ensure_buttons(vp, measure);
        let next = if x < 0 || y < 0 {
            None
        } else {
            self.buttons.iter().position(|&(r, _)| hit_rect(r, x, y))
        };
        std::mem::replace(&mut self.hover_btn, next) != next
    }

    fn press_visual(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        if let PluginState::Ready(inner) = &mut self.state {
            return inner.press_visual(vp, measure, x, y);
        }
        self.ensure_buttons(vp, measure);
        let next = if x < 0 || y < 0 {
            None
        } else {
            self.buttons.iter().position(|&(r, _)| hit_rect(r, x, y))
        };
        std::mem::replace(&mut self.pressed_btn, next) != next
    }

    fn click_on_release_at(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.click_on_release_at(vp, measure, x, y),
            _ => false,
        }
    }

    fn list_key(&mut self, vp: &Viewport, measure: &dyn Measure, cmd: i32) -> Option<Viewport> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.list_key(vp, measure, cmd),
            _ => None,
        }
    }

    fn page_count(&self) -> Option<usize> {
        match &self.state {
            PluginState::Ready(inner) => inner.page_count(),
            _ => None,
        }
    }

    fn copy_image(&mut self) -> Option<Bitmap> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.copy_image(),
            _ => None,
        }
    }

    fn toggle_wrap(&mut self) -> Option<bool> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.toggle_wrap(),
            _ => None,
        }
    }

    fn encoding_label(&self) -> Option<&'static str> {
        match &self.state {
            PluginState::Ready(inner) => inner.encoding_label(),
            _ => None,
        }
    }

    fn go_back_to(&mut self, depth: usize) -> Option<Viewport> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.go_back_to(depth),
            _ => None,
        }
    }

    fn search(&mut self, query: &str, vp: &Viewport, measure: &dyn Measure) -> Vec<SearchHit> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.search(query, vp, measure),
            _ => Vec::new(),
        }
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        if let PluginState::Ready(inner) = &mut self.state {
            inner.set_search_highlight(query, active);
        }
    }

    fn force_text_available(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.force_text_available(),
            PluginState::Loading | PluginState::Failed(_) => true,
        }
    }

    fn force_hex_available(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.force_hex_available(),
            PluginState::Loading | PluginState::Failed(_) => true,
        }
    }

    fn html_rendered_mode(&self) -> Option<bool> {
        match &self.state {
            PluginState::Ready(inner) => inner.html_rendered_mode(),
            _ => None,
        }
    }

    fn toggle_html_mode(&mut self) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.toggle_html_mode(),
            _ => false,
        }
    }

    fn is_media(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.is_media(),
            _ => false,
        }
    }

    fn meta_badge(&self) -> Option<String> {
        match &self.state {
            PluginState::Ready(inner) => inner.meta_badge(),
            _ => None,
        }
    }

    fn actual_size_zoom(&self, vp: &Viewport) -> Option<f32> {
        match &self.state {
            PluginState::Ready(inner) => inner.actual_size_zoom(vp),
            _ => None,
        }
    }

    fn exif_info(&mut self) -> Vec<(&'static str, String)> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.exif_info(),
            _ => Vec::new(),
        }
    }

    fn toggle_search_filter(&mut self) -> Option<bool> {
        match &mut self.state {
            PluginState::Ready(inner) => inner.toggle_search_filter(),
            _ => None,
        }
    }

    fn search_filter_active(&self) -> bool {
        match &self.state {
            PluginState::Ready(inner) => inner.search_filter_active(),
            _ => false,
        }
    }

    fn plugin_pending(&self) -> Option<(String, String)> {
        match &self.state {
            PluginState::Loading => Some((self.plugin_id.clone(), self.plugin_name.clone())),
            _ => None,
        }
    }

    fn apply_plugin_output(&mut self, doc: Box<dyn Document>) -> bool {
        self.state = PluginState::Ready(doc);
        self.buttons.clear();
        self.buttons_key = None;
        self.hover_btn = None;
        self.pressed_btn = None;
        true
    }

    fn plugin_failed(&mut self, reason: String) {
        if !matches!(self.state, PluginState::Ready(_)) {
            let cleaned = reason.trim();
            let msg = if cleaned.is_empty() {
                "插件转换失败，未返回有效内容".to_string()
            } else {
                cleaned.to_string()
            };
            self.state = PluginState::Failed(msg);
            self.buttons.clear();
            self.buttons_key = None;
            self.hover_btn = None;
            self.pressed_btn = None;
        }
    }

    fn install_extension_done(&mut self, ok: bool, msg: &str) -> bool {
        match &mut self.state {
            PluginState::Ready(inner) => inner.install_extension_done(ok, msg),
            _ => false,
        }
    }

    fn extension_sha256(&self) -> Option<&str> {
        match &self.state {
            PluginState::Ready(inner) => inner.extension_sha256(),
            _ => None,
        }
    }
}

fn wrap_lines(text: &str, max_w: i32, st: &TextStyle, m: &dyn Measure) -> Vec<String> {
    let mut out: Vec<String> = wrap::wrap(text, max_w.max(1), st, m)
        .into_iter()
        .map(|r| text[r].trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if out.is_empty() && !text.is_empty() {
        out.push(text.to_string());
    }
    out
}

fn block_h(count: usize, lh: i32, gap: i32) -> i32 {
    if count == 0 {
        0
    } else {
        count as i32 * lh + (count as i32 - 1) * gap
    }
}

fn hit_rect(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{
        open_plugin_output,
        platform::{Platform, PORTABLE},
        FixedMeasure, Item,
    };
    use crate::extensions::PluginOutputKind;
    use std::sync::Mutex;

    static LAST_ACTION: Mutex<Option<String>> = Mutex::new(None);
    static LAST_REQ: Mutex<Option<(String, PathBuf)>> = Mutex::new(None);

    fn rec_action(act: &str) {
        *LAST_ACTION.lock().unwrap() = Some(act.to_string());
    }

    fn req_ok(id: &str, p: &Path) -> bool {
        *LAST_REQ.lock().unwrap() = Some((id.to_string(), p.to_path_buf()));
        true
    }

    fn req_fail(_id: &str, _p: &Path) -> bool {
        false
    }

    static OK_PLATFORM: Platform = Platform {
        request_plugin_convert: req_ok,
        trigger_action: rec_action,
        ..PORTABLE
    };
    static FAIL_PLATFORM: Platform = Platform {
        request_plugin_convert: req_fail,
        trigger_action: rec_action,
        ..PORTABLE
    };
    const OK_HOST: Host = Host { platform: &OK_PLATFORM, ..Host::INLINE };
    const FAIL_HOST: Host = Host { platform: &FAIL_PLATFORM, ..Host::INLINE };

    fn route() -> PluginRoute {
        PluginRoute {
            ext: "xmind".into(),
            plugin_id: "xmind-outline".into(),
            plugin_name: "XMind 导图".into(),
        }
    }

    fn center_of(f: &Frame, label: &str) -> (i32, i32) {
        f.items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == label => Some((rect.x + rect.w / 2, rect.y + rect.h / 2)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label:?} not found in {:?}", f.texts()))
    }

    #[test]
    fn broker_unavailable_starts_in_failed_state_with_fallbacks() {
        let ctx = OpenContext { host: FAIL_HOST, ..OpenContext::default() };
        let mut doc = PluginDoc::open(Path::new("plan.xmind"), &route(), &ctx);
        assert_eq!(doc.kind(), "plugin-failed");
        assert_eq!(doc.plugin_pending(), None);
        assert_eq!(doc.repaint_after(), None);

        let vp = Viewport::new(760, 560);
        let f = doc.view(&vp, &FixedMeasure);
        let texts = f.texts();
        assert!(texts.iter().any(|t| t.contains("托盘进程")));
        assert!(texts.contains(&"重试"));
        assert!(texts.contains(&"打开扩展中心"));
        assert!(texts.contains(&"按纯文本查看"));
        assert!(texts.contains(&"按 Hex 查看"));

        for (label, want) in [
            ("重试", "retry_plugin"),
            ("打开扩展中心", "open_settings_extensions"),
            ("按纯文本查看", "open_as_text"),
            ("按 Hex 查看", "open_as_hex"),
        ] {
            let (x, y) = center_of(&f, label);
            assert!(doc.clickable_at(&vp, &FixedMeasure, x, y));
            assert!(doc.click(&vp, &FixedMeasure, x, y).is_some());
            assert_eq!(LAST_ACTION.lock().unwrap().as_deref(), Some(want));
        }
    }

    #[test]
    fn loading_hot_swaps_to_ready_markdown_and_delegates_document_methods() {
        let ctx = OpenContext { host: OK_HOST, ..OpenContext::default() };
        let path = Path::new("notes.xmind");
        let mut doc = PluginDoc::open(path, &route(), &ctx);
        assert_eq!(doc.kind(), "plugin-loading");
        assert_eq!(doc.plugin_pending(), Some(("xmind-outline".into(), "XMind 导图".into())));
        assert!(doc.repaint_after().is_some());
        assert_eq!(
            LAST_REQ.lock().unwrap().as_ref().map(|(id, p)| (id.as_str(), p.as_path())),
            Some(("xmind-outline", path))
        );

        let vp = Viewport::new(820, 620);
        let f = doc.view(&vp, &FixedMeasure);
        assert!(f.texts().iter().any(|t| t.contains("正在通过插件 XMind 导图 转换")));
        assert!(f.texts().contains(&"按纯文本查看"));
        assert!(f.texts().contains(&"按 Hex 查看"));

        // Convert Markdown bytes via open_plugin_output and hot-swap in.
        let md = "# 思维导图\n\n- 核心节点\n".as_bytes().to_vec();
        let inner = open_plugin_output(md, PluginOutputKind::Markdown, path, &ctx).expect("open md output");
        assert!(doc.apply_plugin_output(inner));

        assert_eq!(doc.kind(), "markdown");
        assert_eq!(doc.plugin_pending(), None);
        assert_eq!(doc.repaint_after(), None);
        assert!(matches!(doc.selectable(), Selectable::Text));

        let rf = doc.view(&vp, &FixedMeasure);
        let joined = rf.texts().join(" ");
        assert!(joined.contains("思维导图") && joined.contains("核心节点"), "{joined}");
        assert_eq!(doc.outline().len(), 1);
        assert_eq!(doc.search("核心节点", &vp, &FixedMeasure).len(), 1);
    }

    #[test]
    fn plugin_failed_transitions_loading_to_failed_card() {
        fn ok_quiet(_id: &str, _p: &Path) -> bool {
            true
        }
        static QUIET_PLATFORM: Platform = Platform { request_plugin_convert: ok_quiet, ..PORTABLE };
        const QUIET_HOST: Host = Host { platform: &QUIET_PLATFORM, ..Host::INLINE };

        let ctx = OpenContext { host: QUIET_HOST, ..OpenContext::default() };
        let mut doc = PluginDoc::open(Path::new("broken.xmind"), &route(), &ctx);
        assert_eq!(doc.kind(), "plugin-loading");
        doc.plugin_failed("脚本执行超时 (10s)".into());
        assert_eq!(doc.kind(), "plugin-failed");
        assert_eq!(doc.plugin_pending(), None);
        let f = doc.view(&Viewport::new(720, 520), &FixedMeasure);
        assert!(f.texts().iter().any(|t| t.contains("脚本执行超时")));
    }
}
