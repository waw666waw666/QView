//! Preview card for QView extension packages (`.qview-ext` and `.qview-theme`).
//!
//! Parses package metadata in memory via [`crate::extensions::inspect_bytes`] using
//! [`super::file_access::open`] (AppContainer-safe, zero disk extraction), renders a
//! clean preview card with color swatches + mini window mockup for themes and capability +
//! SHA-256 fingerprint + security notice for format-converter plugins, and delegates
//! installation to the Helper via `Platform::trigger_action("install_extension")`.

use std::io::Read;
use std::path::Path;

use crate::extensions::{self, CustomThemeColors, ExtKind, PackageInspection};
use crate::host_frame::mix;

use super::{
    file_access, file_card, theme, ui_icons, wrap, Align, Color, Dash, Document, Family, Format,
    Frame, Host, Measure, OpenContext, Rect, Selectable, Size, Steps, TextStyle, Viewport,
};

pub const EXTENSIONS: &[&str] = &["qview-ext", "qview-theme"];

pub const FORMAT: Format = Format {
    name: "ext_pack",
    extensions: EXTENSIONS,
    folders: false,
    open,
};

/// True for `.qview-ext` and `.qview-theme` paths (case-insensitive).
pub fn is_ext_pack_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Opens a `.qview-ext` or `.qview-theme` file as an interactive extension preview card.
pub fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let file = file_access::open(path).map_err(|e| format!("无法读取扩展包：{e}"))?;
    let meta = file.metadata().map_err(|e| format!("无法读取扩展包信息：{e}"))?;
    if meta.len() == 0 {
        return Err("扩展包文件为空".to_string());
    }
    if meta.len() > extensions::MAX_EXT_ZIP_BYTES as u64 {
        return Err("扩展包超过 32 MB 体积上限".to_string());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take((extensions::MAX_EXT_ZIP_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取扩展包失败：{e}"))?;
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "extension".to_string());
    Ok(Box::new(ExtPackDoc::from_bytes(&bytes, &filename, ctx.host)?))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum InstallState {
    Idle,
    Installing,
    Installed(String),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BtnDef {
    label: &'static str,
    action: &'static str,
    primary: bool,
    enabled: bool,
    completed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BtnHit {
    rect: Rect,
    action: &'static str,
    enabled: bool,
}

/// Interactive preview card for `.qview-ext` and `.qview-theme` extension packages.
pub struct ExtPackDoc {
    inspection: PackageInspection,
    host: Host,
    install_state: InstallState,
    buttons: Vec<BtnHit>,
    buttons_key: Option<(i32, i32, i32, u32)>,
    hover_btn: Option<usize>,
    pressed_btn: Option<usize>,
}

impl ExtPackDoc {
    /// Parses extension package bytes in memory into an interactive preview card.
    pub fn from_bytes(bytes: &[u8], filename: &str, host: Host) -> Result<Self, String> {
        let inspection = extensions::inspect_bytes(bytes, filename)?;
        Ok(ExtPackDoc {
            inspection,
            host,
            install_state: InstallState::Idle,
            buttons: Vec::new(),
            buttons_key: None,
            hover_btn: None,
            pressed_btn: None,
        })
    }

    /// Read-only access to the parsed package inspection metadata.
    pub fn inspection(&self) -> &PackageInspection {
        &self.inspection
    }

    fn layout_key(vp: &Viewport) -> (i32, i32, i32, u32) {
        (vp.width, vp.height, vp.scroll_y, vp.scale.to_bits())
    }

    fn action_defs(&self) -> [BtnDef; 2] {
        let kind = self.inspection.manifest.kind;
        let primary = match &self.install_state {
            InstallState::Idle | InstallState::Failed(_) => BtnDef {
                label: if kind == ExtKind::Theme {
                    "一键安装并应用"
                } else {
                    "信任并安装扩展"
                },
                action: "install_extension",
                primary: true,
                enabled: true,
                completed: false,
            },
            InstallState::Installing => BtnDef {
                label: "正在安装...",
                action: "install_extension",
                primary: true,
                enabled: false,
                completed: false,
            },
            InstallState::Installed(_) => BtnDef {
                label: "已安装",
                action: "install_extension",
                primary: true,
                enabled: false,
                completed: true,
            },
        };
        let secondary = BtnDef {
            label: "打开扩展中心",
            action: "open_settings_extensions",
            primary: false,
            enabled: true,
            completed: false,
        };
        [primary, secondary]
    }

    fn status_banner(&self) -> Option<(bool, String)> {
        match &self.install_state {
            InstallState::Installed(msg) => {
                let text = if msg.is_empty() {
                    if self.inspection.manifest.kind == ExtKind::Theme {
                        "主题扩展已安装并应用生效".to_string()
                    } else {
                        "扩展已安装并锁定校验指纹".to_string()
                    }
                } else {
                    msg.clone()
                };
                Some((true, text))
            }
            InstallState::Failed(msg) => {
                let text = if msg.is_empty() {
                    "安装失败，请检查权限或重试".to_string()
                } else {
                    format!("安装失败：{msg}")
                };
                Some((false, text))
            }
            InstallState::Idle | InstallState::Installing => None,
        }
    }

    fn compute_layout(&self, vp: &Viewport, m: &dyn Measure) -> CardLayout {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let manifest = &self.inspection.manifest;

        let margin = u.px(24).min((vp.width / 10).max(u.px(8).min(vp.width / 4))).max(0);
        let max_card_w = (vp.width - 2 * margin).max(1);
        let min_card_w = u.px(260).min(max_card_w);
        let card_w = max_card_w.clamp(min_card_w, u.px(560).max(min_card_w));
        let pad_x = u.px(28).min(card_w / 6).max(0);
        let pad_top = u.px(24);
        let pad_bot = u.px(24);
        let inner_w = (card_w - 2 * pad_x).max(1);
        let line_gap = u.px(3);

        let badge_style =
            TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(u.px(11)) }.colored(ui.accent);
        let ver_style =
            TextStyle { align: Align::Center, ..TextStyle::sized(u.px(11)) }.colored(ui.text_2);
        let size_style =
            TextStyle { align: Align::Right, ..TextStyle::sized(u.px(11)) }.colored(ui.text_muted);
        let title_style = TextStyle { bold: true, ..TextStyle::sized(u.px(18)) }.colored(ui.text);
        let meta_style = TextStyle::sized(u.px(12)).colored(ui.text_muted);
        let desc_style = TextStyle::sized(u.px(13)).colored(ui.text_2);
        let sec_style = TextStyle { bold: true, ..TextStyle::sized(u.px(12)) }.colored(ui.text_2);
        let mono_sm_style =
            TextStyle { family: Family::Mono, align: Align::Center, ..TextStyle::sized(u.px(10)) }
                .colored(ui.text_muted);
        let ext_pill_style =
            TextStyle { family: Family::Mono, bold: true, align: Align::Center, ..TextStyle::sized(u.px(11)) }
                .colored(ui.accent);
        let info_style = TextStyle::sized(u.px(12)).colored(ui.text_2);
        let info_mono_style =
            TextStyle { family: Family::Mono, ..TextStyle::sized(u.px(11)) }.colored(ui.text_muted);
        let notice_style = TextStyle::sized(u.px(11)).colored(ui.text_2);
        let status_style =
            TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text);
        let btn_style =
            TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(u.px(12)) }.colored(ui.text);

        let badge_lh = m.line_height(&badge_style);
        let ver_lh = m.line_height(&ver_style);
        let size_lh = m.line_height(&size_style);
        let title_lh = m.line_height(&title_style);
        let meta_lh = m.line_height(&meta_style);
        let desc_lh = m.line_height(&desc_style);
        let sec_lh = m.line_height(&sec_style);
        let mono_sm_lh = m.line_height(&mono_sm_style);
        let ext_pill_lh = m.line_height(&ext_pill_style);
        let info_lh = m.line_height(&info_style);
        let info_mono_lh = m.line_height(&info_mono_style);
        let notice_lh = m.line_height(&notice_style);
        let status_lh = m.line_height(&status_style);
        let btn_lh = m.line_height(&btn_style);

        let mut rel_y = pad_top;

        // Top badge row: kind pill + version pill + compact file size on right.
        let badge_text = manifest.kind.label();
        let ver_text = format!("v{}", manifest.version);
        let size_text = file_card::size_text_short(self.inspection.size_bytes);
        let pill_h = (badge_lh.max(ver_lh) + u.px(8)).max(u.px(22));
        let badge_w = (m.text_width(badge_text, &badge_style) + u.px(18)).min(inner_w).max(1);
        let ver_w = (m.text_width(&ver_text, &ver_style) + u.px(14)).min(inner_w).max(1);
        let size_w = m.text_width(&size_text, &size_style);
        let top_row_y = rel_y;
        rel_y += pill_h + u.px(14);

        // Title, author/meta, and optional description.
        let title_y = rel_y;
        let title_lines = wrap_lines(&manifest.name, inner_w, &title_style, m);
        rel_y += block_h(title_lines.len(), title_lh, line_gap) + u.px(6);

        let mut meta_parts = vec![
            format!("作者：{}", manifest.author),
            format!("ID：{}", manifest.id),
        ];
        if let Some(t) = manifest.theme {
            meta_parts.push(if t.dark { "暗色主题" } else { "浅色主题" }.to_string());
        }
        let meta_text = meta_parts.join("  \u{b7}  ");
        let meta_y = rel_y;
        let meta_lines = wrap_lines(&meta_text, inner_w, &meta_style, m);
        rel_y += block_h(meta_lines.len(), meta_lh, line_gap);

        let desc_y = rel_y + u.px(10);
        let desc_lines = if manifest.description.trim().is_empty() {
            Vec::new()
        } else {
            let lines = wrap_lines(manifest.description.trim(), inner_w, &desc_style, m);
            rel_y = desc_y + block_h(lines.len(), desc_lh, line_gap);
            lines
        };

        // Theme section (5-color swatch row + mini preview mockup box).
        let theme_section = manifest.theme.map(|colors| {
            rel_y += u.px(16);
            let divider_y = rel_y;
            rel_y += u.px(14);
            let label_y = rel_y;
            rel_y += sec_lh + u.px(10);

            let swatch_y = rel_y;
            let swatch_h = u.px(28);
            let caption_y = swatch_y + swatch_h + u.px(4);
            rel_y = caption_y + mono_sm_lh + u.px(12);

            let mockup_y = rel_y;
            let mockup_h = u.px(116);
            rel_y = mockup_y + mockup_h;

            ThemeLayout {
                colors,
                divider_y,
                label_y,
                swatch_y,
                swatch_h,
                caption_y,
                mockup_y,
                mockup_h,
            }
        });

        // Plugin section (extensions pills + output format badge + entry + SHA-256 + security notice).
        let plugin_section = manifest.plugin.as_ref().map(|spec| {
            rel_y += u.px(16);
            let divider_y = rel_y;
            rel_y += u.px(14);
            let label_y = rel_y;
            rel_y += sec_lh + u.px(10);

            // Wrapped extension pills.
            let ext_pill_h = (ext_pill_lh + u.px(8)).max(u.px(22));
            let ext_pad_x = u.px(10);
            let ext_gap_x = u.px(6);
            let ext_gap_y = u.px(6);
            let mut ext_pills: Vec<(Rect, String)> = Vec::new();
            let mut px = 0i32;
            let mut py = rel_y;
            for ext in &spec.extensions {
                let tag = format!(".{ext}");
                let pw = (m.text_width(&tag, &ext_pill_style) + 2 * ext_pad_x).min(inner_w).max(1);
                if px > 0 && px + pw > inner_w {
                    px = 0;
                    py += ext_pill_h + ext_gap_y;
                }
                ext_pills.push((Rect::new(px, py, pw, ext_pill_h), tag));
                px += pw + ext_gap_x;
            }
            if !ext_pills.is_empty() {
                rel_y = py + ext_pill_h + u.px(10);
            }

            // Output format badge + timeout pill.
            let out_badge_y = rel_y;
            let out_badge_text = format!("输出格式：{}", spec.output.label());
            let out_badge_w = (m.text_width(&out_badge_text, &ver_style) + u.px(16)).min(inner_w).max(1);
            let timeout_text = format!("超时：{} 秒  ·  包内文件：{} 个", spec.timeout_secs, self.inspection.file_count);
            rel_y += pill_h + u.px(10);

            // Entry script & truncated SHA-256 fingerprint.
            let entry_y = rel_y;
            let entry_text = format!("入口脚本：{}", spec.entry);
            let entry_lines = wrap_lines(&entry_text, inner_w, &info_style, m);
            rel_y += block_h(entry_lines.len(), info_lh, line_gap) + u.px(4);

            let hash_raw = self
                .inspection
                .entry_sha256_hex
                .as_deref()
                .unwrap_or(&self.inspection.sha256_hex);
            let sha_text = short_sha256(hash_raw);
            let sha_y = rel_y;
            let sha_lines = wrap_lines(&sha_text, inner_w, &info_mono_style, m);
            rel_y += block_h(sha_lines.len(), info_mono_lh, line_gap) + u.px(12);

            // Clear security notice banner.
            let notice_pad_x = u.px(12).min((inner_w / 6).max(0));
            let notice_pad_y = u.px(9);
            let notice_bar_w = u.px(3).max(2);
            let notice_text_max_w = (inner_w - 2 * notice_pad_x - notice_bar_w - u.px(6)).max(1);
            let notice_lines = wrap_lines(
                "外部转换程序 · 仅在预览上述后缀时限时受控运行，安装后锁定清单与入口哈希防篡改",
                notice_text_max_w,
                &notice_style,
                m,
            );
            let notice_y = rel_y;
            let notice_h = block_h(notice_lines.len(), notice_lh, line_gap) + 2 * notice_pad_y;
            rel_y = notice_y + notice_h;

            PluginLayout {
                divider_y,
                label_y,
                ext_pills,
                out_badge_y,
                out_badge_w,
                out_badge_text,
                timeout_text,
                entry_y,
                entry_lines,
                sha_y,
                sha_lines,
                notice_y,
                notice_h,
                notice_pad_x,
                notice_pad_y,
                notice_bar_w,
                notice_lines,
            }
        });

        // Optional install status banner.
        let status_section = self.status_banner().map(|(ok, msg)| {
            rel_y += u.px(14);
            let pad_bx = u.px(14).min((inner_w / 6).max(0));
            let pad_by = u.px(8);
            let max_w = (inner_w - 2 * pad_bx).max(1);
            let lines = wrap_lines(&msg, max_w, &status_style, m);
            let y = rel_y;
            let h = block_h(lines.len(), status_lh, line_gap) + 2 * pad_by;
            rel_y = y + h;
            StatusLayout { ok, y, h, pad_x: pad_bx, pad_y: pad_by, lines }
        });

        // Bottom action buttons arranged in centered wrapped rows inside `inner_w`.
        rel_y += u.px(18);
        let btn_h = (btn_lh + u.px(14)).max(u.px(34));
        let btn_pad_x = u.px(18);
        let btn_gap_x = u.px(10);
        let btn_gap_y = u.px(8);
        let defs = self.action_defs();
        let mut rows: Vec<Vec<(BtnDef, i32)>> = Vec::new();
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
        let btns_start_y = rel_y;
        let btns_h = if rows.is_empty() {
            0
        } else {
            rows.len() as i32 * btn_h + (rows.len() as i32 - 1) * btn_gap_y
        };
        rel_y += btns_h + pad_bot;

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
            pill_h,
            top_row_y,
            badge_text,
            badge_w,
            ver_text,
            ver_w,
            size_text,
            size_w,
            title_y,
            title_lines,
            meta_y,
            meta_lines,
            desc_y,
            desc_lines,
            theme_section,
            plugin_section,
            status_section,
            buttons,
            badge_style,
            ver_style,
            size_style,
            title_style,
            meta_style,
            desc_style,
            sec_style,
            mono_sm_style,
            ext_pill_style,
            info_style,
            info_mono_style,
            notice_style,
            status_style,
            btn_style,
            badge_lh,
            ver_lh,
            size_lh,
            title_lh,
            meta_lh,
            desc_lh,
            sec_lh,
            mono_sm_lh,
            ext_pill_lh,
            info_lh,
            info_mono_lh,
            notice_lh,
            status_lh,
            btn_lh,
        }
    }

    fn ensure_buttons(&mut self, vp: &Viewport, m: &dyn Measure) {
        let key = Self::layout_key(vp);
        if self.buttons_key != Some(key) {
            let l = self.compute_layout(vp, m);
            self.buttons = l
                .buttons
                .into_iter()
                .map(|(rect, b)| BtnHit { rect, action: b.action, enabled: b.enabled })
                .collect();
            self.buttons_key = Some(key);
        }
    }
}

struct ThemeLayout {
    colors: CustomThemeColors,
    divider_y: i32,
    label_y: i32,
    swatch_y: i32,
    swatch_h: i32,
    caption_y: i32,
    mockup_y: i32,
    mockup_h: i32,
}

struct PluginLayout {
    divider_y: i32,
    label_y: i32,
    ext_pills: Vec<(Rect, String)>,
    out_badge_y: i32,
    out_badge_w: i32,
    out_badge_text: String,
    timeout_text: String,
    entry_y: i32,
    entry_lines: Vec<String>,
    sha_y: i32,
    sha_lines: Vec<String>,
    notice_y: i32,
    notice_h: i32,
    notice_pad_x: i32,
    notice_pad_y: i32,
    notice_bar_w: i32,
    notice_lines: Vec<String>,
}

struct StatusLayout {
    ok: bool,
    y: i32,
    h: i32,
    pad_x: i32,
    pad_y: i32,
    lines: Vec<String>,
}

struct CardLayout {
    card_rect: Rect,
    extent_h: i32,
    pad_x: i32,
    inner_w: i32,
    line_gap: i32,
    pill_h: i32,
    top_row_y: i32,
    badge_text: &'static str,
    badge_w: i32,
    ver_text: String,
    ver_w: i32,
    size_text: String,
    size_w: i32,
    title_y: i32,
    title_lines: Vec<String>,
    meta_y: i32,
    meta_lines: Vec<String>,
    desc_y: i32,
    desc_lines: Vec<String>,
    theme_section: Option<ThemeLayout>,
    plugin_section: Option<PluginLayout>,
    status_section: Option<StatusLayout>,
    buttons: Vec<(Rect, BtnDef)>,
    badge_style: TextStyle,
    ver_style: TextStyle,
    size_style: TextStyle,
    title_style: TextStyle,
    meta_style: TextStyle,
    desc_style: TextStyle,
    sec_style: TextStyle,
    mono_sm_style: TextStyle,
    ext_pill_style: TextStyle,
    info_style: TextStyle,
    info_mono_style: TextStyle,
    notice_style: TextStyle,
    status_style: TextStyle,
    btn_style: TextStyle,
    badge_lh: i32,
    ver_lh: i32,
    size_lh: i32,
    title_lh: i32,
    meta_lh: i32,
    desc_lh: i32,
    sec_lh: i32,
    mono_sm_lh: i32,
    ext_pill_lh: i32,
    info_lh: i32,
    info_mono_lh: i32,
    notice_lh: i32,
    status_lh: i32,
    btn_lh: i32,
}

impl Document for ExtPackDoc {
    fn kind(&self) -> &'static str {
        "ext-pack"
    }

    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Nothing
    }

    fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.ensure_buttons(vp, m);
        self.buttons.iter().any(|b| b.enabled && hit_rect(b.rect, x, y))
    }

    fn hover(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.ensure_buttons(vp, m);
        let next = if x < 0 || y < 0 {
            None
        } else {
            self.buttons.iter().position(|b| b.enabled && hit_rect(b.rect, x, y))
        };
        std::mem::replace(&mut self.hover_btn, next) != next
    }

    fn press_visual(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.ensure_buttons(vp, m);
        let next = if x < 0 || y < 0 {
            None
        } else {
            self.buttons.iter().position(|b| b.enabled && hit_rect(b.rect, x, y))
        };
        std::mem::replace(&mut self.pressed_btn, next) != next
    }

    fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        self.ensure_buttons(vp, m);
        let action = self
            .buttons
            .iter()
            .find_map(|b| (b.enabled && hit_rect(b.rect, x, y)).then_some(b.action))?;
        self.pressed_btn = None;
        if action == "install_extension" {
            self.install_state = InstallState::Installing;
            self.buttons_key = None;
            self.hover_btn = None;
            (self.host.platform.trigger_action)("install_extension");
        } else {
            (self.host.platform.trigger_action)(action);
        }
        Some(*vp)
    }

    fn install_extension_done(&mut self, ok: bool, msg: &str) -> bool {
        let cleaned = msg.trim().to_string();
        self.install_state = if ok {
            InstallState::Installed(cleaned)
        } else {
            InstallState::Failed(cleaned)
        };
        self.buttons_key = None;
        self.pressed_btn = None;
        true
    }

    fn extension_sha256(&self) -> Option<&str> {
        Some(&self.inspection.sha256_hex)
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let surround = theme::surround();
        let l = self.compute_layout(vp, m);
        self.buttons = l
            .buttons
            .iter()
            .map(|&(rect, b)| BtnHit { rect, action: b.action, enabled: b.enabled })
            .collect();
        self.buttons_key = Some(Self::layout_key(vp));

        let mut f = Frame::new(
            surround.bg,
            Size { width: vp.width, height: l.extent_h },
            Steps::for_viewport(vp),
        );

        let card_rect = l.card_rect;
        let card_x = card_rect.x;
        let card_y = card_rect.y;
        let left_x = card_x + l.pad_x;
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

        // Top badge row: kind pill + version pill + compact file size.
        let top_y = card_y + l.top_row_y;
        let pill_r = (l.pill_h as f32 * 0.5).min(u.px(12) as f32);
        let badge_rect = Rect::new(left_x, top_y, l.badge_w, l.pill_h);
        ui_icons::rounded_box(
            &mut f,
            badge_rect,
            pill_r,
            Some(ui.accent_soft),
            Some((ui.border_strong, stroke_w, Dash::Solid)),
        );
        f.text(
            Rect::new(badge_rect.x, badge_rect.y + (badge_rect.h - l.badge_lh) / 2, badge_rect.w, l.badge_lh),
            l.badge_text,
            l.badge_style,
        );

        let ver_x = left_x + l.badge_w + u.px(8);
        if ver_x + l.ver_w <= left_x + l.inner_w {
            let ver_rect = Rect::new(ver_x, top_y, l.ver_w, l.pill_h);
            ui_icons::rounded_box(
                &mut f,
                ver_rect,
                pill_r,
                Some(ui.surface),
                Some((ui.border, stroke_w, Dash::Solid)),
            );
            f.text(
                Rect::new(ver_rect.x, ver_rect.y + (ver_rect.h - l.ver_lh) / 2, ver_rect.w, l.ver_lh),
                l.ver_text.clone(),
                l.ver_style,
            );
            let right_edge = left_x + l.inner_w;
            let size_x = right_edge - l.size_w;
            if size_x > ver_rect.right() + u.px(8) {
                f.text(
                    Rect::new(size_x, top_y + (l.pill_h - l.size_lh) / 2, l.size_w, l.size_lh),
                    l.size_text.clone(),
                    l.size_style,
                );
            }
        }

        // Extension title, author/id meta, and description.
        draw_lines(&mut f, left_x, card_y + l.title_y, l.inner_w, l.title_lh, l.line_gap, &l.title_lines, l.title_style);
        draw_lines(&mut f, left_x, card_y + l.meta_y, l.inner_w, l.meta_lh, l.line_gap, &l.meta_lines, l.meta_style);
        if !l.desc_lines.is_empty() {
            draw_lines(&mut f, left_x, card_y + l.desc_y, l.inner_w, l.desc_lh, l.line_gap, &l.desc_lines, l.desc_style);
        }

        // Theme section: 5-color swatch row + mini preview mockup box.
        if let Some(ref ts) = l.theme_section {
            f.fill(Rect::new(left_x, card_y + ts.divider_y, l.inner_w, u.px(1).max(1)), ui.border);
            f.text(Rect::new(left_x, card_y + ts.label_y, l.inner_w, l.sec_lh), "配色方案预览", l.sec_style);

            let swatches = ts.colors.swatches();
            let sw_gap = u.px(8).min((l.inner_w / 20).max(2));
            let sw_w = ((l.inner_w - 4 * sw_gap) / 5).max(1);
            let sw_r = u.px(7) as f32;
            for (i, &col) in swatches.iter().enumerate() {
                let sx = left_x + i as i32 * (sw_w + sw_gap);
                let w = if i == 4 { (left_x + l.inner_w - sx).max(1) } else { sw_w };
                ui_icons::rounded_box(
                    &mut f,
                    Rect::new(sx, card_y + ts.swatch_y, w, ts.swatch_h),
                    sw_r,
                    Some(col),
                    Some((ui.border_strong, stroke_w, Dash::Solid)),
                );
                let cap = format!("#{}", extensions::hex_of(col));
                f.text(Rect::new(sx, card_y + ts.caption_y, w, l.mono_sm_lh), cap, l.mono_sm_style);
            }

            let mockup_rect = Rect::new(left_x, card_y + ts.mockup_y, l.inner_w, ts.mockup_h);
            draw_theme_mockup(&mut f, mockup_rect, ts.colors, &u, stroke_w);
        }

        // Plugin section: supported extension pills + output format + entry + SHA-256 + security notice.
        if let Some(ref ps) = l.plugin_section {
            f.fill(Rect::new(left_x, card_y + ps.divider_y, l.inner_w, u.px(1).max(1)), ui.border);
            f.text(Rect::new(left_x, card_y + ps.label_y, l.inner_w, l.sec_lh), "格式插件规格", l.sec_style);

            for (rel_r, tag) in &ps.ext_pills {
                let r = Rect::new(left_x + rel_r.x, card_y + rel_r.y, rel_r.w, rel_r.h);
                let rr = (r.h as f32 * 0.5).min(u.px(11) as f32);
                ui_icons::rounded_box(
                    &mut f,
                    r,
                    rr,
                    Some(ui.accent_soft),
                    Some((ui.border_strong, stroke_w, Dash::Solid)),
                );
                f.text(
                    Rect::new(r.x, r.y + (r.h - l.ext_pill_lh) / 2, r.w, l.ext_pill_lh),
                    tag.clone(),
                    l.ext_pill_style,
                );
            }

            let out_rect = Rect::new(left_x, card_y + ps.out_badge_y, ps.out_badge_w, l.pill_h);
            ui_icons::rounded_box(
                &mut f,
                out_rect,
                pill_r,
                Some(ui.surface),
                Some((ui.border, stroke_w, Dash::Solid)),
            );
            f.text(
                Rect::new(out_rect.x, out_rect.y + (out_rect.h - l.ver_lh) / 2, out_rect.w, l.ver_lh),
                ps.out_badge_text.clone(),
                l.ver_style,
            );
            let timeout_x = out_rect.right() + u.px(10);
            let timeout_avail = (left_x + l.inner_w) - timeout_x;
            if timeout_avail > u.px(48) {
                let to_style = TextStyle { align: Align::Left, ..l.size_style };
                f.text(
                    Rect::new(timeout_x, out_rect.y + (out_rect.h - l.size_lh) / 2, timeout_avail, l.size_lh),
                    ps.timeout_text.clone(),
                    to_style,
                );
            }

            draw_lines(&mut f, left_x, card_y + ps.entry_y, l.inner_w, l.info_lh, l.line_gap, &ps.entry_lines, l.info_style);
            draw_lines(&mut f, left_x, card_y + ps.sha_y, l.inner_w, l.info_mono_lh, l.line_gap, &ps.sha_lines, l.info_mono_style);

            // Security notice card with calm left indicator bar.
            let n_rect = Rect::new(left_x, card_y + ps.notice_y, l.inner_w, ps.notice_h);
            ui_icons::rounded_box(
                &mut f,
                n_rect,
                u.px(8) as f32,
                Some(ui.surface),
                Some((ui.border_strong, stroke_w, Dash::Solid)),
            );
            let bar_inset = u.px(6);
            if n_rect.h > 2 * bar_inset {
                ui_icons::rounded_box(
                    &mut f,
                    Rect::new(n_rect.x + u.px(5), n_rect.y + bar_inset, ps.notice_bar_w, n_rect.h - 2 * bar_inset),
                    (ps.notice_bar_w as f32) * 0.5,
                    Some(ui.text_muted),
                    None,
                );
            }
            let n_tx = n_rect.x + ps.notice_pad_x + ps.notice_bar_w + u.px(4);
            let n_tw = (n_rect.right() - n_tx - ps.notice_pad_x).max(0);
            draw_lines(
                &mut f,
                n_tx,
                n_rect.y + ps.notice_pad_y,
                n_tw,
                l.notice_lh,
                l.line_gap,
                &ps.notice_lines,
                l.notice_style,
            );
        }

        // Install result status banner.
        if let Some(ref sb) = l.status_section {
            let s_rect = Rect::new(left_x, card_y + sb.y, l.inner_w, sb.h);
            let (fill, bd) = if sb.ok {
                (ui.accent_soft, ui.border_strong)
            } else {
                (
                    mix(ui.win_bg, ui.danger_hover, if ui.dark { 0.20 } else { 0.08 }),
                    mix(ui.border, ui.danger_hover, 0.45),
                )
            };
            ui_icons::rounded_box(
                &mut f,
                s_rect,
                u.px(8) as f32,
                Some(fill),
                Some((bd, stroke_w, Dash::Solid)),
            );
            draw_lines(
                &mut f,
                s_rect.x + sb.pad_x,
                s_rect.y + sb.pad_y,
                (s_rect.w - 2 * sb.pad_x).max(0),
                l.status_lh,
                l.line_gap,
                &sb.lines,
                l.status_style,
            );
        }

        // Bottom action buttons with hover and press states.
        let btn_r = u.px(8) as f32;
        for (idx, &(rect, btn)) in l.buttons.iter().enumerate() {
            let hovered = btn.enabled && self.hover_btn == Some(idx);
            let pressed = btn.enabled && self.pressed_btn == Some(idx);
            let (fill, border, fg) = if !btn.enabled {
                if btn.completed {
                    (ui.accent_soft, Some((ui.border_strong, stroke_w, Dash::Solid)), ui.accent)
                } else {
                    (ui.surface, Some((ui.border, stroke_w, Dash::Solid)), ui.text_muted)
                }
            } else if btn.primary {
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

/// Draws a miniature QView window mockup (mini topbar + mini TOC sidebar + mini content pane)
/// using `colors.to_ui_colors()` so users see the real palette hierarchy before installing.
fn draw_theme_mockup(f: &mut Frame, rect: Rect, colors: CustomThemeColors, u: &Viewport, stroke_w: f32) {
    let p = colors.to_ui_colors();
    ui_icons::rounded_box(
        f,
        rect,
        u.px(10) as f32,
        Some(p.win_bg),
        Some((p.border_strong, stroke_w, Dash::Solid)),
    );

    let pad = u.px(6);
    if rect.w <= 2 * pad + u.px(40) || rect.h <= 2 * pad + u.px(36) {
        return;
    }

    let inner_x = rect.x + pad;
    let inner_y = rect.y + pad;
    let inner_w = rect.w - 2 * pad;
    let inner_h = rect.h - 2 * pad;

    // Mini topbar.
    let bar_h = u.px(22).min(inner_h / 3).max(u.px(14));
    let bar_rect = Rect::new(inner_x, inner_y, inner_w, bar_h);
    ui_icons::rounded_box(
        f,
        bar_rect,
        u.px(6) as f32,
        Some(p.bar_bg),
        Some((p.border, stroke_w, Dash::Solid)),
    );

    // Mini topbar tool pills (left) + filename pill (center) + window controls (right).
    let tool_h = (bar_h - u.px(10)).max(u.px(6));
    let tool_y = bar_rect.y + (bar_h - tool_h) / 2;
    let tool_r = u.px(3) as f32;
    let mut tx = bar_rect.x + u.px(6);
    for &(tw, active) in &[(u.px(16), false), (u.px(16), false), (u.px(24), true)] {
        if tx + tw > bar_rect.right() - u.px(24) {
            break;
        }
        let col = if active { p.accent_soft } else { p.surface };
        ui_icons::rounded_box(f, Rect::new(tx, tool_y, tw, tool_h), tool_r, Some(col), None);
        if active && tw > u.px(8) {
            ui_icons::rounded_box(
                f,
                Rect::new(tx + u.px(4), tool_y + tool_h / 2 - 1, tw - u.px(8), u.px(3).max(2)),
                1.5,
                Some(p.accent),
                None,
            );
        }
        tx += tw + u.px(4);
    }

    let title_bar_w = (bar_rect.w / 4).clamp(u.px(24), u.px(96));
    let title_bar_h = u.px(5).max(3);
    let title_bar_x = bar_rect.x + (bar_rect.w - title_bar_w) / 2;
    if title_bar_x > tx + u.px(6) {
        ui_icons::rounded_box(
            f,
            Rect::new(title_bar_x, bar_rect.y + (bar_h - title_bar_h) / 2, title_bar_w, title_bar_h),
            title_bar_h as f32 * 0.5,
            Some(p.skel_strong),
            None,
        );
    }

    let dot = u.px(5).max(3);
    let dot_y = bar_rect.y + (bar_h - dot) / 2;
    for i in 0..3 {
        let dx = bar_rect.right() - u.px(8) - (2 - i) * (dot + u.px(4)) - dot;
        if dx > title_bar_x + title_bar_w + u.px(6) {
            ui_icons::rounded_box(f, Rect::new(dx, dot_y, dot, dot), dot as f32 * 0.5, Some(p.text_muted), None);
        }
    }

    // Split body: mini TOC sidebar (left) + mini content column (right).
    let gap = u.px(5);
    let body_y = bar_rect.bottom() + gap;
    let body_h = (inner_y + inner_h - body_y).max(0);
    if body_h < u.px(24) {
        return;
    }

    let side_w = (inner_w * 27 / 100).clamp(u.px(46), u.px(130)).min(inner_w / 2);
    let side_rect = Rect::new(inner_x, body_y, side_w, body_h);
    ui_icons::rounded_box(
        f,
        side_rect,
        u.px(6) as f32,
        Some(p.toc_bg),
        Some((p.border, stroke_w, Dash::Solid)),
    );

    let s_pad = u.px(6);
    let s_inner_w = (side_rect.w - 2 * s_pad).max(1);
    let active_row_h = u.px(13).min(body_h / 3).max(u.px(8));
    let mut sy = side_rect.y + s_pad;
    if sy + active_row_h <= side_rect.bottom() - s_pad {
        ui_icons::rounded_box(
            f,
            Rect::new(side_rect.x + s_pad, sy, s_inner_w, active_row_h),
            u.px(3) as f32,
            Some(p.accent_soft),
            None,
        );
        ui_icons::rounded_box(
            f,
            Rect::new(side_rect.x + s_pad + u.px(2), sy + u.px(2), u.px(2).max(2), (active_row_h - u.px(4)).max(2)),
            1.0,
            Some(p.accent),
            None,
        );
        let lw = (s_inner_w * 64 / 100).max(u.px(10)).min(s_inner_w - u.px(8)).max(1);
        let lh = u.px(4).max(2);
        ui_icons::rounded_box(
            f,
            Rect::new(side_rect.x + s_pad + u.px(7), sy + (active_row_h - lh) / 2, lw, lh),
            lh as f32 * 0.5,
            Some(p.accent),
            None,
        );
        sy += active_row_h + u.px(6);
    }
    for (pct, col) in [(72, p.skel_strong), (58, p.skel_mid), (80, p.skel_soft)] {
        let lh = u.px(4).max(2);
        if sy + lh > side_rect.bottom() - s_pad {
            break;
        }
        let lw = (s_inner_w * pct / 100).max(u.px(8)).min(s_inner_w);
        ui_icons::rounded_box(
            f,
            Rect::new(side_rect.x + s_pad + u.px(2), sy, lw, lh),
            lh as f32 * 0.5,
            Some(col),
            None,
        );
        sy += lh + u.px(6);
    }

    // Mini content pane on the right.
    let main_x = side_rect.right() + gap;
    let main_w = (inner_x + inner_w - main_x).max(0);
    if main_w < u.px(32) {
        return;
    }
    let main_rect = Rect::new(main_x, body_y, main_w, body_h);
    ui_icons::rounded_box(
        f,
        main_rect,
        u.px(6) as f32,
        Some(p.content_bg),
        Some((p.border, stroke_w, Dash::Solid)),
    );

    let m_pad = u.px(10);
    let m_w = (main_rect.w - 2 * m_pad).max(1);
    let mut my = main_rect.y + u.px(8);

    // Heading line.
    let h_bar = u.px(7).max(4);
    if my + h_bar <= main_rect.bottom() - u.px(6) {
        ui_icons::rounded_box(
            f,
            Rect::new(main_rect.x + m_pad, my, (m_w * 46 / 100).max(u.px(20)).min(m_w), h_bar),
            h_bar as f32 * 0.5,
            Some(mix(p.text, p.content_bg, 0.12)),
            None,
        );
        my += h_bar + u.px(7);
    }

    // Body text skeleton lines.
    let line_h = u.px(4).max(2);
    for &(pct, shade) in &[(88, 0.28f32), (70, 0.40f32)] {
        if my + line_h > main_rect.bottom() - u.px(6) {
            break;
        }
        ui_icons::rounded_box(
            f,
            Rect::new(main_rect.x + m_pad, my, (m_w * pct / 100).max(u.px(16)).min(m_w), line_h),
            line_h as f32 * 0.5,
            Some(mix(p.text_2, p.content_bg, shade)),
            None,
        );
        my += line_h + u.px(5);
    }

    // Mini code/quote card + bottom-right accent pill.
    let avail_h = main_rect.bottom() - u.px(7) - my;
    if avail_h >= u.px(18) {
        let pill_w = u.px(36).min(m_w / 3);
        let code_w = if m_w > pill_w + u.px(24) { m_w - pill_w - u.px(8) } else { m_w };
        let code_rect = Rect::new(main_rect.x + m_pad, my, code_w, avail_h.min(u.px(24)));
        ui_icons::rounded_box(
            f,
            code_rect,
            u.px(4) as f32,
            Some(p.code_bg),
            Some((p.border, stroke_w, Dash::Solid)),
        );
        ui_icons::rounded_box(
            f,
            Rect::new(code_rect.x + u.px(3), code_rect.y + u.px(3), u.px(2).max(2), (code_rect.h - u.px(6)).max(2)),
            1.0,
            Some(p.accent),
            None,
        );
        let cw = (code_rect.w - u.px(14)).max(1);
        ui_icons::rounded_box(
            f,
            Rect::new(code_rect.x + u.px(9), code_rect.y + (code_rect.h - line_h) / 2, (cw * 68 / 100).max(u.px(8)).min(cw), line_h),
            line_h as f32 * 0.5,
            Some(p.skel_strong),
            None,
        );

        if m_w > pill_w + u.px(24) {
            let act_h = u.px(14).min(code_rect.h);
            let act_rect = Rect::new(
                main_rect.right() - m_pad - pill_w,
                code_rect.y + (code_rect.h - act_h) / 2,
                pill_w,
                act_h,
            );
            ui_icons::rounded_box(f, act_rect, u.px(4) as f32, Some(p.accent), None);
            let fg_w = (act_rect.w / 2).max(u.px(6));
            let fg_h = u.px(3).max(2);
            ui_icons::rounded_box(
                f,
                Rect::new(act_rect.x + (act_rect.w - fg_w) / 2, act_rect.y + (act_rect.h - fg_h) / 2, fg_w, fg_h),
                fg_h as f32 * 0.5,
                Some(p.accent_fg),
                None,
            );
        }
    }
}

fn short_sha256(hex: &str) -> String {
    let prefix: String = hex.chars().take(16).collect();
    if hex.chars().count() > 16 {
        format!("SHA-256: {prefix}...")
    } else {
        format!("SHA-256: {prefix}")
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

fn draw_lines(f: &mut Frame, x: i32, mut y: i32, w: i32, lh: i32, gap: i32, lines: &[String], style: TextStyle) {
    for (i, line) in lines.iter().enumerate() {
        f.text(Rect::new(x, y, w, lh), line.clone(), style);
        y += lh + if i + 1 < lines.len() { gap } else { 0 };
    }
}

fn hit_rect(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{
        platform::{Platform, PORTABLE},
        FixedMeasure, Item,
    };
    use std::io::Write;
    use std::sync::Mutex;

    static ACTIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record_action(act: &str) {
        ACTIONS.lock().unwrap().push(act.to_string());
    }

    static TEST_PLATFORM: Platform = Platform { trigger_action: record_action, ..PORTABLE };
    const TEST_HOST: Host = Host { platform: &TEST_PLATFORM, ..Host::INLINE };

    fn find_center(f: &Frame, label: &str) -> (i32, i32) {
        f.items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == label => Some((rect.x + rect.w / 2, rect.y + rect.h / 2)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label:?} not found in {:?}", f.texts()))
    }

    #[test]
    fn theme_pack_renders_swatches_mockup_and_install_lifecycle() {
        let toml = r##"
id = "nord-frost"
name = "北欧冷雾"
version = "1.2.0"
author = "QView"
description = "柔和冷蓝暗色护眼主题"
kind = "theme"

[colors]
dark = true
win_bg = "#2E3440"
bar_bg = "#272C36"
content_bg = "#2E3440"
text = "#ECEFF4"
accent = "#88C0D0"
border = "#3B4252"
"##;
        let mut doc = ExtPackDoc::from_bytes(toml.as_bytes(), "nord.qview-theme", TEST_HOST).expect("parse theme");
        assert_eq!(doc.kind(), "ext-pack");
        assert_eq!(doc.extension_sha256(), Some(doc.inspection().sha256_hex.as_str()));
        assert!(matches!(doc.selectable(), Selectable::Nothing));

        let vp = Viewport::new(820, 680);
        let f = doc.view(&vp, &FixedMeasure);
        let texts = f.texts();
        assert!(texts.contains(&"主题包"));
        assert!(texts.contains(&"v1.2.0"));
        assert!(texts.contains(&"北欧冷雾"));
        assert!(texts.contains(&"#2E3440"));
        assert!(texts.contains(&"#88C0D0"));
        assert!(texts.contains(&"一键安装并应用"));
        assert!(texts.contains(&"打开扩展中心"));

        ACTIONS.lock().unwrap().clear();
        let (ix, iy) = find_center(&f, "一键安装并应用");
        assert!(doc.clickable_at(&vp, &FixedMeasure, ix, iy));
        assert!(doc.hover(&vp, &FixedMeasure, ix, iy));
        assert!(doc.press_visual(&vp, &FixedMeasure, ix, iy));
        assert!(doc.click(&vp, &FixedMeasure, ix, iy).is_some());
        assert_eq!(ACTIONS.lock().unwrap().as_slice(), &["install_extension"]);

        // Pending state shows "正在安装..." and disables double click.
        let f_pending = doc.view(&vp, &FixedMeasure);
        assert!(f_pending.texts().contains(&"正在安装..."));
        let (px, py) = find_center(&f_pending, "正在安装...");
        assert!(!doc.clickable_at(&vp, &FixedMeasure, px, py));

        // Completion updates label to "已安装" and shows status banner.
        assert!(doc.install_extension_done(true, "已安装并应用 北欧冷雾"));
        let f_done = doc.view(&vp, &FixedMeasure);
        assert!(f_done.texts().contains(&"已安装"));
        assert!(f_done.texts().iter().any(|t| t.contains("北欧冷雾")));

        // Secondary button opens Extensions settings tab.
        let (sx, sy) = find_center(&f_done, "打开扩展中心");
        assert!(doc.clickable_at(&vp, &FixedMeasure, sx, sy));
        assert!(doc.click(&vp, &FixedMeasure, sx, sy).is_some());
        assert_eq!(ACTIONS.lock().unwrap().last().map(String::as_str), Some("open_settings_extensions"));
    }

    #[test]
    fn plugin_zip_renders_specs_sha256_notice_and_retry_on_error() {
        let manifest = r#"
id = "xmind-outline"
name = "XMind 思维导图预览"
version = "0.9.1"
author = "Community"
description = "将 XMind 思维导图转为 Markdown 大纲预览"
kind = "plugin"

[plugin]
extensions = ["xmind", "mm"]
entry = "run.ps1"
output = "markdown"
timeout_secs = 12
"#;
        let mut cur = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut cur);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("manifest.toml", opts).unwrap();
            z.write_all(manifest.as_bytes()).unwrap();
            z.start_file("run.ps1", opts).unwrap();
            z.write_all(b"Write-Output '# Outline'\n").unwrap();
            z.finish().unwrap();
        }

        let mut doc = ExtPackDoc::from_bytes(&cur.into_inner(), "xmind.qview-ext", TEST_HOST).expect("parse plugin zip");
        let vp = Viewport::new(820, 700);
        let f = doc.view(&vp, &FixedMeasure);
        let joined = f.texts().join(" ");
        assert!(joined.contains("格式插件"), "{joined}");
        assert!(joined.contains("v0.9.1"), "{joined}");
        assert!(joined.contains(".xmind"), "{joined}");
        assert!(joined.contains(".mm"), "{joined}");
        assert!(joined.contains("输出格式：Markdown"), "{joined}");
        assert!(joined.contains("run.ps1"), "{joined}");
        assert!(joined.contains("SHA-256:"), "{joined}");
        assert!(joined.contains("外部转换程序"), "{joined}");
        assert!(joined.contains("信任并安装扩展"), "{joined}");

        // Error state shows failure banner and keeps install button clickable for retry.
        assert!(doc.install_extension_done(false, "校验失败"));
        let f_err = doc.view(&vp, &FixedMeasure);
        assert!(f_err.texts().iter().any(|t| t.contains("校验失败")));
        let (rx, ry) = find_center(&f_err, "信任并安装扩展");
        assert!(doc.clickable_at(&vp, &FixedMeasure, rx, ry));

        // Narrow viewports never overflow or panic.
        for w in [260, 160, 80] {
            let nvp = Viewport::new(w, 500);
            let l = doc.compute_layout(&nvp, &FixedMeasure);
            assert!(l.card_rect.x >= 0 && l.card_rect.right() <= w);
        }
    }
}
