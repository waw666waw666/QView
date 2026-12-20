//! Unified QView Extensions system (`kind = "theme" | "plugin" | "bundle"`).
//!
//! One package format covers both custom color themes and external format-converter plugins:
//! - `.qview-theme` (or plain `.toml` theme): pure static color tokens, zero code execution.
//! - `.qview-ext`: standard ZIP archive containing `manifest.toml` plus optional converter
//!   executable/script, protected against Zip Slip, size bombs, and post-install tampering
//!   via pure-Rust SHA-256 verification.
//!
//! AppContainer Viewers never touch `%APPDATA%\QView\extensions` directly: the Helper resolves
//! active custom theme colors and enabled plugin extension routes and appends them to the
//! in-memory handover settings snapshot.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

use crate::documents::{cert::hash::sha256, theme::UiColors, Color};
use crate::host_frame::mix;

/// Default GitHub repository hosting the official static extension store catalog.
pub const DEFAULT_STORE_REPO: &str = "waw666waw666/QView";

/// Primary + CDN mirror URLs for the official static `registry.json` catalog.
pub const DEFAULT_REGISTRY_URLS: &[&str] = &[
    "https://raw.githubusercontent.com/waw666waw666/QView/main/extensions/registry.json",
    "https://cdn.jsdelivr.net/gh/waw666waw666/QView@main/extensions/registry.json",
];

/// Maximum accepted size for a single-file `.qview-theme` (256 KiB).
pub const MAX_THEME_BYTES: usize = 256 * 1024;
/// Maximum accepted size for a `.qview-ext` ZIP package (32 MiB).
pub const MAX_EXT_ZIP_BYTES: usize = 32 * 1024 * 1024;
/// Maximum total extracted size of a `.qview-ext` archive (64 MiB).
pub const MAX_EXT_EXTRACTED_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum files permitted inside one `.qview-ext` archive.
pub const MAX_EXT_FILES: usize = 256;
/// Maximum size of a plugin's converted output document (32 MiB).
pub const MAX_PLUGIN_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
/// Default and maximum plugin execution timeouts (seconds).
pub const DEFAULT_PLUGIN_TIMEOUT_SECS: u64 = 10;
pub const MAX_PLUGIN_TIMEOUT_SECS: u64 = 30;

/// Extension category controlling UI badges and installation trust flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtKind {
    Theme,
    Plugin,
    Bundle,
}

impl ExtKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ExtKind::Theme => "theme",
            ExtKind::Plugin => "plugin",
            ExtKind::Bundle => "bundle",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ExtKind::Theme => "主题包",
            ExtKind::Plugin => "格式插件",
            ExtKind::Bundle => "组合扩展",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "theme" => Some(ExtKind::Theme),
            "plugin" => Some(ExtKind::Plugin),
            "bundle" => Some(ExtKind::Bundle),
            _ => None,
        }
    }

    pub fn has_plugin(self) -> bool {
        matches!(self, ExtKind::Plugin | ExtKind::Bundle)
    }

    pub fn has_theme(self) -> bool {
        matches!(self, ExtKind::Theme | ExtKind::Bundle)
    }
}

/// Safe native QView document type produced by a format-converter plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginOutputKind {
    Markdown,
    Html,
    Text,
    Image,
    Pdf,
}

impl PluginOutputKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginOutputKind::Markdown => "markdown",
            PluginOutputKind::Html => "html",
            PluginOutputKind::Text => "text",
            PluginOutputKind::Image => "image",
            PluginOutputKind::Pdf => "pdf",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PluginOutputKind::Markdown => "Markdown",
            PluginOutputKind::Html => "HTML",
            PluginOutputKind::Text => "纯文本",
            PluginOutputKind::Image => "图片",
            PluginOutputKind::Pdf => "PDF",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            PluginOutputKind::Markdown => "md",
            PluginOutputKind::Html => "html",
            PluginOutputKind::Text => "txt",
            PluginOutputKind::Image => "png",
            PluginOutputKind::Pdf => "pdf",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "markdown" | "md" => Some(PluginOutputKind::Markdown),
            "html" | "htm" => Some(PluginOutputKind::Html),
            "text" | "txt" => Some(PluginOutputKind::Text),
            "image" | "png" | "jpg" | "jpeg" => Some(PluginOutputKind::Image),
            "pdf" => Some(PluginOutputKind::Pdf),
            _ => None,
        }
    }
}

/// Custom theme color definition (6 core tokens + optional fine-grained overrides).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomThemeColors {
    pub dark: bool,
    pub win_bg: Color,
    pub bar_bg: Color,
    pub content_bg: Color,
    pub text: Color,
    pub accent: Color,
    pub border: Color,
    pub toc_bg: Option<Color>,
    pub stage_bg: Option<Color>,
    pub surface: Option<Color>,
    pub text_2: Option<Color>,
    pub text_muted: Option<Color>,
    pub code_bg: Option<Color>,
    pub quote_bg: Option<Color>,
    pub paper_bg: Option<Color>,
}

impl CustomThemeColors {
    /// Expands core colors into the full 33-token [`UiColors`] palette with harmonious mixing.
    pub fn to_ui_colors(self) -> UiColors {
        let dark = self.dark;
        let win_bg = self.win_bg;
        let bar_bg = self.bar_bg;
        let content_bg = self.content_bg;
        let text = self.text;
        let accent = self.accent;
        let border = self.border;

        let toc_bg = self.toc_bg.unwrap_or_else(|| mix(win_bg, bar_bg, 0.55));
        let stage_bg = self.stage_bg.unwrap_or_else(|| {
            if dark {
                mix(content_bg, Color::hex(0x0A0A0D), 0.28)
            } else {
                mix(content_bg, border, 0.42)
            }
        });
        let surface = self.surface.unwrap_or_else(|| {
            if dark {
                mix(bar_bg, text, 0.08)
            } else {
                mix(bar_bg, border, 0.48)
            }
        });
        let surface_hover = if dark {
            mix(surface, text, 0.09)
        } else {
            mix(surface, text, 0.07)
        };
        let surface_press = if dark {
            mix(surface, text, 0.16)
        } else {
            mix(surface, text, 0.14)
        };
        let border_strong = mix(border, text, if dark { 0.16 } else { 0.14 });
        let text_2 = self.text_2.unwrap_or_else(|| mix(text, content_bg, 0.28));
        let text_muted = self.text_muted.unwrap_or_else(|| mix(text, content_bg, 0.50));
        let accent_soft = mix(content_bg, accent, if dark { 0.22 } else { 0.13 });
        let accent_luma = (accent.r as u32 * 299 + accent.g as u32 * 587 + accent.b as u32 * 114) / 1000;
        let accent_fg = if accent_luma > 155 { Color::hex(0x16181C) } else { Color::WHITE };
        let popover_bg = if dark { mix(bar_bg, text, 0.05) } else { win_bg };
        let tip_bg = if dark { mix(text, content_bg, 0.10) } else { Color::hex(0x1F2328) };
        let tip_text = if dark { content_bg } else { Color::hex(0xF6F7F8) };
        let scroll_thumb = mix(border_strong, text_muted, 0.35);
        let scroll_thumb_hover = mix(text_muted, text, 0.25);
        let paper_bg = self.paper_bg.unwrap_or(if dark { Color::hex(0xEDEDED) } else { win_bg });
        let paper_shadow = if dark { Color::hex(0x0B0B0E) } else { mix(stage_bg, text, 0.14) };
        let skel_strong = mix(content_bg, text, if dark { 0.22 } else { 0.16 });
        let skel_mid = mix(content_bg, text, if dark { 0.15 } else { 0.11 });
        let skel_soft = mix(content_bg, text, if dark { 0.10 } else { 0.07 });
        let skel_block = mix(content_bg, text, if dark { 0.07 } else { 0.05 });
        let flash_bg = if dark { mix(content_bg, Color::hex(0xD6A62E), 0.32) } else { Color::hex(0xFFF6CC) };
        let quote_bg = self.quote_bg.unwrap_or_else(|| mix(content_bg, bar_bg, 0.65));
        let code_bg = self.code_bg.unwrap_or_else(|| mix(content_bg, bar_bg, 0.85));
        let inline_code_bg = mix(code_bg, border, 0.45);

        UiColors {
            dark,
            win_bg,
            bar_bg,
            toc_bg,
            content_bg,
            stage_bg,
            surface,
            surface_hover,
            surface_press,
            border,
            border_strong,
            text,
            text_2,
            text_muted,
            accent,
            accent_soft,
            accent_fg,
            popover_bg,
            tip_bg,
            tip_text,
            scroll_thumb,
            scroll_thumb_hover,
            paper_bg,
            paper_shadow,
            danger_hover: Color::hex(0xE81123),
            skel_strong,
            skel_mid,
            skel_soft,
            skel_block,
            flash_bg,
            quote_bg,
            code_bg,
            inline_code_bg,
        }
    }

    /// Five representative swatch colors for cards and preview strips.
    pub fn swatches(self) -> [Color; 5] {
        [self.win_bg, self.bar_bg, self.content_bg, self.text, self.accent]
    }

    /// Compact single-line representation for in-memory AppContainer settings handover.
    pub fn encode_handover(self) -> String {
        let opt = |c: Option<Color>| c.map(hex_of).unwrap_or_default();
        format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            if self.dark { '1' } else { '0' },
            hex_of(self.win_bg),
            hex_of(self.bar_bg),
            hex_of(self.content_bg),
            hex_of(self.text),
            hex_of(self.accent),
            hex_of(self.border),
            opt(self.toc_bg),
            opt(self.stage_bg),
            opt(self.surface),
            opt(self.text_2),
            opt(self.text_muted),
            opt(self.code_bg),
            opt(self.quote_bg),
            opt(self.paper_bg),
        )
    }

    /// Parses [`encode_handover`](Self::encode_handover).
    pub fn decode_handover(s: &str) -> Option<Self> {
        let parts: Vec<&str> = s.trim().split(',').collect();
        if parts.len() < 7 {
            return None;
        }
        let dark = match parts[0] {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let opt = |i: usize| parts.get(i).and_then(|v| if v.is_empty() { None } else { parse_hex_color(v) });
        Some(CustomThemeColors {
            dark,
            win_bg: parse_hex_color(parts[1])?,
            bar_bg: parse_hex_color(parts[2])?,
            content_bg: parse_hex_color(parts[3])?,
            text: parse_hex_color(parts[4])?,
            accent: parse_hex_color(parts[5])?,
            border: parse_hex_color(parts[6])?,
            toc_bg: opt(7),
            stage_bg: opt(8),
            surface: opt(9),
            text_2: opt(10),
            text_muted: opt(11),
            code_bg: opt(12),
            quote_bg: opt(13),
            paper_bg: opt(14),
        })
    }

    /// Exports an active [`UiColors`] palette as a shareable `.qview-theme` TOML document.
    pub fn export_toml(id: &str, name: &str, author: &str, ui: &UiColors) -> String {
        let safe_id = sanitize_id(id);
        let esc = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"").replace(['\r', '\n'], " ");
        format!(
            "# QView 主题扩展包 (.qview-theme)\n\
             id = \"{}\"\n\
             name = \"{}\"\n\
             version = \"1.0.0\"\n\
             author = \"{}\"\n\
             description = \"从 QView 导出的自定义配色方案\"\n\
             kind = \"theme\"\n\
             \n\
             [colors]\n\
             dark = {}\n\
             win_bg = \"#{}\"\n\
             bar_bg = \"#{}\"\n\
             toc_bg = \"#{}\"\n\
             content_bg = \"#{}\"\n\
             stage_bg = \"#{}\"\n\
             surface = \"#{}\"\n\
             border = \"#{}\"\n\
             text = \"#{}\"\n\
             text_2 = \"#{}\"\n\
             text_muted = \"#{}\"\n\
             accent = \"#{}\"\n\
             code_bg = \"#{}\"\n\
             quote_bg = \"#{}\"\n\
             paper_bg = \"#{}\"\n",
            safe_id,
            esc(name),
            esc(author),
            ui.dark,
            hex_of(ui.win_bg),
            hex_of(ui.bar_bg),
            hex_of(ui.toc_bg),
            hex_of(ui.content_bg),
            hex_of(ui.stage_bg),
            hex_of(ui.surface),
            hex_of(ui.border),
            hex_of(ui.text),
            hex_of(ui.text_2),
            hex_of(ui.text_muted),
            hex_of(ui.accent),
            hex_of(ui.code_bg),
            hex_of(ui.quote_bg),
            hex_of(ui.paper_bg),
        )
    }
}

/// Converter plugin metadata declared under `[plugin]` in `manifest.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSpec {
    /// Claimed file extensions (lowercase, without leading dot), e.g. `["xmind", "gguf"]`.
    pub extensions: Vec<String>,
    /// Relative executable/script path inside the extension folder (e.g. `"run.ps1"`).
    pub entry: String,
    /// Optional command arguments (`{input}` and `{output}` placeholders).
    pub args: Vec<String>,
    /// Intermediate QView-native format emitted to `{output}`.
    pub output: PluginOutputKind,
    /// Hard execution timeout in seconds (`1..=30`).
    pub timeout_secs: u64,
}

/// Parsed `manifest.toml` (or `.qview-theme`) metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub kind: ExtKind,
    pub homepage: String,
    pub theme: Option<CustomThemeColors>,
    pub plugin: Option<PluginSpec>,
}

/// Compact plugin route entry carried inside in-memory Viewer settings handover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRoute {
    pub ext: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

/// Read-only inspection result of an extension file (works inside AppContainer Viewer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageInspection {
    pub manifest: ExtManifest,
    pub sha256_hex: String,
    pub entry_sha256_hex: Option<String>,
    pub size_bytes: u64,
    pub is_zip: bool,
    pub file_count: usize,
}

/// Installed extension discovered on disk under `%APPDATA%\QView\extensions\<id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledExt {
    pub manifest: ExtManifest,
    pub dir: PathBuf,
    pub enabled: bool,
    pub trusted_entry_sha256: Option<String>,
    pub trusted_manifest_sha256: Option<String>,
    pub package_sha256: String,
}

/// One entry in the official static store catalog (`extensions/registry.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreItem {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub kind: ExtKind,
    pub download_url: String,
    pub mirror_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub swatches: Vec<Color>,
    pub extensions: Vec<String>,
}

/// Hex encoding of `Color` without leading `#` (6 uppercase ASCII hex chars).
pub fn hex_of(c: Color) -> String {
    format!("{:02X}{:02X}{:02X}", c.r, c.g, c.b)
}

/// Parses `#RRGGBB` or `RRGGBB` into [`Color`].
pub fn parse_hex_color(s: &str) -> Option<Color> {
    let raw = s.trim().trim_matches('"').trim_start_matches('#');
    if raw.len() != 6 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(raw, 16).ok()?;
    Some(Color::hex(val))
}

/// Lowercase 64-char SHA-256 hex digest using QView's pure-Rust SHA-256 implementation.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn is_windows_reserved_name(stem: &str) -> bool {
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    )
}

/// Strict extension identifier: lowercase ASCII `[a-z0-9][a-z0-9_-]{0,63}`, never path-like
/// or a Windows reserved device name.
pub fn is_valid_ext_id(id: &str) -> bool {
    let b = id.as_bytes();
    if b.is_empty() || b.len() > 64 {
        return false;
    }
    if !b[0].is_ascii_lowercase() && !b[0].is_ascii_digit() {
        return false;
    }
    if !b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_') {
        return false;
    }
    !is_windows_reserved_name(id)
}

fn sanitize_id(raw: &str) -> String {
    let mut out: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .take(48)
        .collect();
    while out.starts_with(['-', '_']) {
        out.remove(0);
    }
    if out.is_empty() || is_windows_reserved_name(&out) {
        "custom-theme".to_string()
    } else {
        out
    }
}

/// Strict Zip-Slip and path-traversal validator for archive entry names and plugin `entry` paths.
pub fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.len() > 260 || rel.contains('\0') || rel.contains(':') || rel.contains('\\') {
        return false;
    }
    if rel.chars().any(|c| c.is_control()) {
        return false;
    }
    if rel.starts_with('/') || rel.ends_with('/') {
        return false;
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
        // Reject Windows trailing dot/space tricks and reserved device names (e.g. `CON .ps1`).
        if seg.ends_with(['.', ' ']) {
            return false;
        }
        let stem = seg.split('.').next().unwrap_or("").trim_end_matches([' ', '.']);
        if is_windows_reserved_name(stem) {
            return false;
        }
    }
    true
}

/// Default extensions root folder (`%APPDATA%\QView\extensions`, or `extensions` next to portable `settings.toml`).
pub fn extensions_dir() -> Option<PathBuf> {
    if let Some(p) = crate::settings::default_path() {
        if let Some(parent) = p.parent() {
            return Some(parent.join("extensions"));
        }
    }
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("QView").join("extensions"))
}

/// Local cache folder for plugin conversion outputs (`%LOCALAPPDATA%\QView\plugin_cache`).
pub fn plugin_cache_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("QView").join("plugin_cache"))
}

/// Encodes plugin routes into one line for AppContainer handover (`ext=id|name;...`),
/// stripping control chars and TOML/delimiter special chars so handover encoding can never
/// inject NULs or break TOML quoting/comments.
pub fn encode_routes(routes: &[PluginRoute]) -> String {
    routes
        .iter()
        .filter(|r| valid_plugin_ext(&r.ext) && is_valid_ext_id(&r.plugin_id))
        .map(|r| {
            let safe_name: String = r
                .plugin_name
                .chars()
                .filter(|&c| !c.is_control() && !matches!(c, '"' | '#' | ';' | '|' | '='))
                .take(64)
                .collect();
            let trimmed = safe_name.trim();
            let display = if trimmed.is_empty() { r.plugin_id.as_str() } else { trimmed };
            format!("{}={}|{}", r.ext, r.plugin_id, display)
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// Decodes [`encode_routes`].
pub fn decode_routes(raw: &str) -> Vec<PluginRoute> {
    let mut out = Vec::new();
    for item in raw.split(';') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let Some((ext, rest)) = item.split_once('=') else { continue };
        let Some((id, name)) = rest.split_once('|') else { continue };
        let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        let id = id.trim();
        let clean_name: String = name.chars().filter(|&c| !c.is_control()).collect();
        let clean_name = clean_name.trim();
        if valid_plugin_ext(&ext) && is_valid_ext_id(id) {
            out.push(PluginRoute {
                ext,
                plugin_id: id.to_string(),
                plugin_name: if clean_name.is_empty() { id.to_string() } else { clean_name.to_string() },
            });
        }
    }
    out
}

fn valid_plugin_ext(ext: &str) -> bool {
    !ext.is_empty()
        && ext.len() <= 24
        && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !matches!(ext, "qview-ext" | "qview-theme")
}

// ---------------------------------------------------------------------------------------------
// Manifest TOML Parser (line-based, zero external dependency)

fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut esc = false;
    for (i, ch) in line.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '\\' if in_str => esc = true,
            '"' => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let t = raw.trim();
    if let Some(inner) = t.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    if let Some(inner) = t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.to_string());
    }
    None
}

fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let inner = raw.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut quote = '"';
    let mut esc = false;
    for ch in inner.chars() {
        if in_str {
            cur.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' && quote == '"' {
                esc = true;
            } else if ch == quote {
                in_str = false;
            }
        } else {
            match ch {
                '"' | '\'' => {
                    in_str = true;
                    quote = ch;
                    cur.push(ch);
                }
                ',' => {
                    let item = cur.trim();
                    if !item.is_empty() {
                        out.push(parse_toml_string(item)?);
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        out.push(parse_toml_string(tail)?);
    }
    Some(out)
}

fn sanitize_meta_text(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            let u = c as u32;
            u >= 0x20 && u != 0x7F && !c.is_control() && !matches!(c, '"' | '#')
        })
        .collect()
}

/// Parses a `manifest.toml` or `.qview-theme` text document into a validated [`ExtManifest`].
pub fn parse_manifest(text: &str) -> Result<ExtManifest, String> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut section = String::new();
    let mut root: HashMap<String, String> = HashMap::new();
    let mut colors: HashMap<String, String> = HashMap::new();
    let mut plugin: HashMap<String, String> = HashMap::new();

    for raw_line in clean.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = sec.trim().to_ascii_lowercase();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim().to_string();
        match section.as_str() {
            "" | "extension" | "manifest" => {
                root.insert(k, v);
            }
            "colors" | "theme" => {
                colors.insert(k, v);
            }
            "plugin" => {
                plugin.insert(k, v);
            }
            _ => {}
        }
    }

    let get_str = |m: &HashMap<String, String>, key: &str| -> Option<String> {
        m.get(key).and_then(|v| parse_toml_string(v))
    };

    let id = get_str(&root, "id").ok_or_else(|| "清单缺少 id 字段".to_string())?;
    if !is_valid_ext_id(&id) {
        return Err(format!("扩展 id 非法（仅允许小写字母、数字、-、_）：{id}"));
    }
    let name = get_str(&root, "name")
        .map(|s| sanitize_meta_text(&s))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| id.clone());
    let version = get_str(&root, "version")
        .map(|s| sanitize_meta_text(&s))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "1.0.0".to_string());
    let author = get_str(&root, "author")
        .map(|s| sanitize_meta_text(&s))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "社区作者".to_string());
    let description = get_str(&root, "description")
        .map(|s| sanitize_meta_text(&s))
        .unwrap_or_default();
    let homepage = get_str(&root, "homepage").unwrap_or_default();
    let kind_raw = get_str(&root, "kind").unwrap_or_else(|| {
        if !colors.is_empty() && !plugin.is_empty() {
            "bundle".to_string()
        } else if !plugin.is_empty() {
            "plugin".to_string()
        } else {
            "theme".to_string()
        }
    });
    let kind = ExtKind::from_str(&kind_raw).ok_or_else(|| format!("不支持的扩展类型：{kind_raw}"))?;

    let theme = if kind.has_theme() {
        let dark = colors
            .get("dark")
            .and_then(|v| match v.trim() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            })
            .unwrap_or(false);
        let req_color = |k: &str| -> Result<Color, String> {
            let v = colors.get(k).ok_or_else(|| format!("主题缺少必填颜色 [colors].{k}"))?;
            parse_hex_color(v).ok_or_else(|| format!("主题颜色格式无效 [colors].{k} = {v}"))
        };
        let opt_color = |k: &str| -> Option<Color> { colors.get(k).and_then(|v| parse_hex_color(v)) };
        Some(CustomThemeColors {
            dark,
            win_bg: req_color("win_bg")?,
            bar_bg: req_color("bar_bg")?,
            content_bg: req_color("content_bg")?,
            text: req_color("text")?,
            accent: req_color("accent")?,
            border: req_color("border")?,
            toc_bg: opt_color("toc_bg"),
            stage_bg: opt_color("stage_bg"),
            surface: opt_color("surface"),
            text_2: opt_color("text_2"),
            text_muted: opt_color("text_muted"),
            code_bg: opt_color("code_bg"),
            quote_bg: opt_color("quote_bg"),
            paper_bg: opt_color("paper_bg"),
        })
    } else {
        None
    };

    let plugin_spec = if kind.has_plugin() {
        let exts_raw = plugin
            .get("extensions")
            .and_then(|v| parse_toml_string_array(v))
            .ok_or_else(|| "插件缺少 [plugin].extensions 数组".to_string())?;
        let mut exts = Vec::new();
        for e in exts_raw {
            let clean_e = e.trim().trim_start_matches('.').to_ascii_lowercase();
            if valid_plugin_ext(&clean_e) && !exts.contains(&clean_e) {
                exts.push(clean_e);
            }
        }
        if exts.is_empty() {
            return Err("插件未声明有效的支持后缀".to_string());
        }
        let entry = get_str(&plugin, "entry").ok_or_else(|| "插件缺少 [plugin].entry 入口文件".to_string())?;
        if !is_safe_rel_path(&entry) {
            return Err(format!("插件入口路径不安全：{entry}"));
        }
        let entry_ext = Path::new(&entry)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if !matches!(entry_ext.as_deref(), Some("exe" | "ps1" | "py")) {
            return Err(format!("插件入口仅允许 .exe / .ps1 / .py 文件，已拒绝：{entry}"));
        }
        let args = plugin
            .get("args")
            .and_then(|v| parse_toml_string_array(v))
            .unwrap_or_else(|| vec!["{input}".to_string(), "{output}".to_string()]);
        let output_str = get_str(&plugin, "output").unwrap_or_else(|| "markdown".to_string());
        let output = PluginOutputKind::from_str(&output_str)
            .ok_or_else(|| format!("插件输出格式不受支持：{output_str}"))?;
        let timeout_secs = plugin
            .get("timeout_secs")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_PLUGIN_TIMEOUT_SECS)
            .clamp(1, MAX_PLUGIN_TIMEOUT_SECS);
        Some(PluginSpec { extensions: exts, entry, args, output, timeout_secs })
    } else {
        None
    };

    Ok(ExtManifest { id, name, version, author, description, kind, homepage, theme, plugin: plugin_spec })
}

// ---------------------------------------------------------------------------------------------
// Package Inspection & Atomic Installation

fn looks_like_zip(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[..4] == b"PK\x03\x04"
}

fn unique_nonce() -> (u32, u128) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u128;
    (pid, nanos.wrapping_add(seq))
}

/// Inspects an extension package in memory without touching disk (AppContainer-safe).
pub fn inspect_bytes(bytes: &[u8], _filename: &str) -> Result<PackageInspection, String> {
    if bytes.is_empty() {
        return Err("扩展包文件为空".to_string());
    }
    let sha = sha256_hex(bytes);
    if looks_like_zip(bytes) {
        if bytes.len() > MAX_EXT_ZIP_BYTES {
            return Err("扩展包超过 32 MB 体积上限".to_string());
        }
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
            .map_err(|e| format!("无法解析 .qview-ext 压缩包：{e}"))?;
        if archive.len() > MAX_EXT_FILES {
            return Err("扩展包文件数量过多".to_string());
        }
        if archive.has_duplicate_names() {
            return Err("扩展包包含重复文件名条目，已拒绝".to_string());
        }
        let mut total_unpacked = 0u64;
        let mut manifest_text: Option<String> = None;
        let mut file_names = Vec::new();
        let mut seen_lower: HashSet<String> = HashSet::new();
        for i in 0..archive.len() {
            let f = archive.by_index(i).map_err(|e| format!("读取压缩条目失败：{e}"))?;
            if f.is_symlink() {
                return Err("扩展包包含符号链接条目，已拒绝".to_string());
            }
            let raw_name = f.name().map_err(|e| format!("读取压缩条目路径失败：{e}"))?.into_owned();
            if !seen_lower.insert(raw_name.to_ascii_lowercase()) {
                return Err(format!("扩展包包含大小写冲突路径：{raw_name}"));
            }
            if raw_name.ends_with('/') {
                let dir_clean = raw_name.trim_end_matches('/');
                if !dir_clean.is_empty() && !is_safe_rel_path(dir_clean) {
                    return Err(format!("扩展包包含非法路径：{raw_name}"));
                }
                continue;
            }
            if !is_safe_rel_path(&raw_name) {
                return Err(format!("扩展包包含危险路径穿越：{raw_name}"));
            }
            total_unpacked = total_unpacked.saturating_add(f.size());
            if total_unpacked > MAX_EXT_EXTRACTED_BYTES {
                return Err("扩展包解压后体积超过 64 MB 上限".to_string());
            }
            file_names.push(raw_name.clone());
            if raw_name.eq_ignore_ascii_case("manifest.toml") {
                if f.size() > MAX_THEME_BYTES as u64 {
                    return Err("manifest.toml 体积异常过大".to_string());
                }
                let mut raw_manifest = Vec::new();
                f.take(MAX_THEME_BYTES as u64 + 1)
                    .read_to_end(&mut raw_manifest)
                    .map_err(|e| format!("读取 manifest.toml 失败：{e}"))?;
                if raw_manifest.len() > MAX_THEME_BYTES {
                    return Err("manifest.toml 体积异常过大".to_string());
                }
                let buf = String::from_utf8(raw_manifest)
                    .map_err(|e| format!("manifest.toml 非合法 UTF-8：{e}"))?;
                manifest_text = Some(buf);
            }
        }
        let mtext = manifest_text.ok_or_else(|| "扩展包内缺少 manifest.toml".to_string())?;
        let manifest = parse_manifest(&mtext)?;
        let entry_sha256_hex = if let Some(ref p) = manifest.plugin {
            let entry_file = archive
                .by_name(&p.entry)
                .map_err(|_| format!("扩展包缺少声明的插件入口文件：{}", p.entry))?;
            if entry_file.is_symlink() {
                return Err("插件入口文件不允许为符号链接".to_string());
            }
            let mut entry_bytes = Vec::new();
            entry_file
                .take(MAX_EXT_EXTRACTED_BYTES + 1)
                .read_to_end(&mut entry_bytes)
                .map_err(|e| format!("读取插件入口文件失败：{e}"))?;
            if entry_bytes.len() as u64 > MAX_EXT_EXTRACTED_BYTES {
                return Err("插件入口文件过大".to_string());
            }
            Some(sha256_hex(&entry_bytes))
        } else {
            None
        };
        Ok(PackageInspection {
            manifest,
            sha256_hex: sha,
            entry_sha256_hex,
            size_bytes: bytes.len() as u64,
            is_zip: true,
            file_count: file_names.len(),
        })
    } else {
        if bytes.len() > MAX_THEME_BYTES {
            return Err("主题文件超过 256 KB 体积上限".to_string());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| "主题文件必须为 UTF-8 编码的 TOML".to_string())?;
        let manifest = parse_manifest(text)?;
        if manifest.kind.has_plugin() {
            return Err("含可执行插件的扩展必须打包为 .qview-ext 压缩包".to_string());
        }
        Ok(PackageInspection {
            manifest,
            sha256_hex: sha,
            entry_sha256_hex: None,
            size_bytes: bytes.len() as u64,
            is_zip: false,
            file_count: 1,
        })
    }
}

/// Reads and inspects a local extension package file.
pub fn inspect_file(path: &Path) -> Result<PackageInspection, String> {
    let meta = fs::metadata(path).map_err(|e| format!("无法读取扩展文件：{e}"))?;
    if meta.len() > MAX_EXT_ZIP_BYTES as u64 {
        return Err("扩展包超过 32 MB 体积上限".to_string());
    }
    let bytes = fs::read(path).map_err(|e| format!("读取扩展包失败：{e}"))?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("extension");
    inspect_bytes(&bytes, name)
}

#[derive(Clone, Debug, Default)]
struct StateEntry {
    enabled: bool,
    trusted_entry_sha256: Option<String>,
    trusted_manifest_sha256: Option<String>,
    package_sha256: String,
}

fn state_path(root: &Path) -> PathBuf {
    root.join("state.toml")
}

fn load_state(root: &Path) -> HashMap<String, StateEntry> {
    let mut map: HashMap<String, StateEntry> = HashMap::new();
    let Ok(text) = fs::read_to_string(state_path(root)) else {
        return map;
    };
    let mut cur_id: Option<String> = None;
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let id = sec.trim().to_string();
            if is_valid_ext_id(&id) {
                map.entry(id.clone()).or_insert_with(|| StateEntry {
                    enabled: true,
                    trusted_entry_sha256: None,
                    trusted_manifest_sha256: None,
                    package_sha256: String::new(),
                });
                cur_id = Some(id);
            } else {
                cur_id = None;
            }
            continue;
        }
        let Some(ref id) = cur_id else { continue };
        let Some((k, v)) = line.split_once('=') else { continue };
        let entry = map.entry(id.clone()).or_default();
        match k.trim() {
            "enabled" => entry.enabled = v.trim() == "true",
            "trusted_entry_sha256" => {
                if let Some(s) = parse_toml_string(v) {
                    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                        entry.trusted_entry_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
            }
            "trusted_manifest_sha256" => {
                if let Some(s) = parse_toml_string(v) {
                    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                        entry.trusted_manifest_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
            }
            "package_sha256" => {
                if let Some(s) = parse_toml_string(v) {
                    entry.package_sha256 = s.to_ascii_lowercase();
                }
            }
            _ => {}
        }
    }
    map
}

fn save_state(root: &Path, state: &HashMap<String, StateEntry>) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|e| format!("无法创建扩展目录：{e}"))?;
    let mut keys: Vec<&String> = state.keys().collect();
    keys.sort();
    let mut out = String::from("# QView 扩展启用状态与插件安全信任指纹（自动维护，请勿随意篡改）\n");
    for id in keys {
        let e = &state[id];
        out.push_str(&format!("\n[{id}]\n"));
        out.push_str(&format!("enabled = {}\n", e.enabled));
        if !e.package_sha256.is_empty() {
            out.push_str(&format!("package_sha256 = \"{}\"\n", e.package_sha256));
        }
        if let Some(ref h) = e.trusted_entry_sha256 {
            out.push_str(&format!("trusted_entry_sha256 = \"{h}\"\n"));
        }
        if let Some(ref h) = e.trusted_manifest_sha256 {
            out.push_str(&format!("trusted_manifest_sha256 = \"{h}\"\n"));
        }
    }
    let (pid, nanos) = unique_nonce();
    let tmp = root.join(format!("state.{pid}.{nanos}.tmp"));
    fs::write(&tmp, out).map_err(|e| format!("写入状态文件失败：{e}"))?;
    let target = state_path(root);
    if let Err(first_err) = fs::rename(&tmp, &target) {
        if target.exists() {
            let bak = root.join(format!("state.{pid}.{nanos}.bak"));
            let _ = fs::remove_file(&bak);
            if let Err(bak_err) = fs::rename(&target, &bak) {
                let _ = fs::remove_file(&tmp);
                return Err(format!("替换状态文件失败（备份旧状态失败：{bak_err}；原错误：{first_err}）"));
            }
            if let Err(swap_err) = fs::rename(&tmp, &target) {
                let _ = fs::rename(&bak, &target);
                let _ = fs::remove_file(&tmp);
                return Err(format!("替换状态文件失败（已回滚旧状态）：{swap_err}"));
            }
            let _ = fs::remove_file(&bak);
        } else {
            let _ = fs::remove_file(&tmp);
            return Err(format!("替换状态文件失败：{first_err}"));
        }
    }
    Ok(())
}

/// Atomically verifies and installs an extension package from raw bytes into `root/<id>`.
pub fn install_from_bytes(
    root: &Path,
    bytes: &[u8],
    filename: &str,
    expected_sha256: Option<&str>,
) -> Result<InstalledExt, String> {
    let info = inspect_bytes(bytes, filename)?;
    if let Some(want) = expected_sha256 {
        let want_clean = want.trim().to_ascii_lowercase();
        if want_clean.len() != 64 || info.sha256_hex != want_clean {
            return Err("扩展包 SHA-256 校验不匹配，已拒绝安装".to_string());
        }
    }

    fs::create_dir_all(root).map_err(|e| format!("无法创建扩展目录：{e}"))?;
    let (pid, nanos) = unique_nonce();
    let stage = root.join(format!(".staging-{}-{pid}-{nanos}", info.manifest.id));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|e| format!("无法创建临时安装目录：{e}"))?;

    let mut manifest_sha256_hex: Option<String> = None;
    let unpack_res = (|| -> Result<(), String> {
        if info.is_zip {
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
                .map_err(|e| format!("解压扩展包失败：{e}"))?;
            if archive.len() > MAX_EXT_FILES {
                return Err("扩展包文件数量过多".to_string());
            }
            if archive.has_duplicate_names() {
                return Err("扩展包包含重复文件名条目，已拒绝".to_string());
            }
            let mut seen_lower: HashSet<String> = HashSet::new();
            let mut total = 0u64;
            for i in 0..archive.len() {
                let f = archive.by_index(i).map_err(|e| format!("读取条目失败：{e}"))?;
                if f.is_symlink() {
                    return Err("扩展包包含符号链接条目，已拒绝".to_string());
                }
                let raw_name = f.name().map_err(|e| format!("读取条目路径失败：{e}"))?.into_owned();
                if !seen_lower.insert(raw_name.to_ascii_lowercase()) {
                    return Err(format!("扩展包包含大小写冲突路径：{raw_name}"));
                }
                if raw_name.ends_with('/') {
                    let dir_clean = raw_name.trim_end_matches('/');
                    if !dir_clean.is_empty() && !is_safe_rel_path(dir_clean) {
                        return Err(format!("拦截非法路径：{raw_name}"));
                    }
                    continue;
                }
                if !is_safe_rel_path(&raw_name) {
                    return Err(format!("拦截非法路径：{raw_name}"));
                }
                let is_manifest = raw_name.eq_ignore_ascii_case("manifest.toml");
                let dest = if is_manifest {
                    stage.join("manifest.toml")
                } else {
                    stage.join(&raw_name)
                };
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("创建子目录失败：{e}"))?;
                }
                let per_file_cap = if is_manifest {
                    (MAX_THEME_BYTES as u64).min(MAX_EXT_EXTRACTED_BYTES.saturating_sub(total))
                } else {
                    MAX_EXT_EXTRACTED_BYTES.saturating_sub(total)
                };
                let mut buf = Vec::new();
                f.take(per_file_cap.saturating_add(1))
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("解压文件失败：{e}"))?;
                if is_manifest && buf.len() > MAX_THEME_BYTES {
                    return Err("manifest.toml 体积异常过大".to_string());
                }
                total = total.saturating_add(buf.len() as u64);
                if total > MAX_EXT_EXTRACTED_BYTES {
                    return Err("扩展包解压体积超限".to_string());
                }
                if is_manifest {
                    manifest_sha256_hex = Some(sha256_hex(&buf));
                }
                fs::write(&dest, &buf).map_err(|e| format!("写出文件失败：{e}"))?;
            }
        } else {
            manifest_sha256_hex = Some(info.sha256_hex.clone());
            fs::write(stage.join("manifest.toml"), bytes).map_err(|e| format!("写入主题清单失败：{e}"))?;
        }
        Ok(())
    })();

    if let Err(e) = unpack_res {
        let _ = fs::remove_dir_all(&stage);
        return Err(e);
    }

    let manifest_sha = match manifest_sha256_hex {
        Some(h) => h,
        None => {
            let _ = fs::remove_dir_all(&stage);
            return Err("扩展包内缺少 manifest.toml".to_string());
        }
    };

    let final_dir = root.join(&info.manifest.id);
    let backup_dir = root.join(format!(".backup-{}-{pid}-{nanos}", info.manifest.id));
    let had_old = if final_dir.exists() {
        fs::rename(&final_dir, &backup_dir).map_err(|e| {
            let _ = fs::remove_dir_all(&stage);
            format!("备份旧版扩展目录失败：{e}")
        })?;
        true
    } else {
        false
    };
    if let Err(e) = fs::rename(&stage, &final_dir) {
        if had_old {
            let _ = fs::rename(&backup_dir, &final_dir);
        }
        let _ = fs::remove_dir_all(&stage);
        return Err(format!("切换扩展安装目录失败：{e}"));
    }
    if had_old {
        let _ = fs::remove_dir_all(&backup_dir);
    }

    let mut state = load_state(root);
    state.insert(
        info.manifest.id.clone(),
        StateEntry {
            enabled: true,
            trusted_entry_sha256: info.entry_sha256_hex.clone(),
            trusted_manifest_sha256: Some(manifest_sha.clone()),
            package_sha256: info.sha256_hex.clone(),
        },
    );
    save_state(root, &state)?;

    Ok(InstalledExt {
        manifest: info.manifest,
        dir: final_dir,
        enabled: true,
        trusted_entry_sha256: info.entry_sha256_hex,
        trusted_manifest_sha256: Some(manifest_sha),
        package_sha256: info.sha256_hex,
    })
}

/// Installs an extension from a local `.qview-ext` or `.qview-theme` file path.
pub fn install_from_file(
    root: &Path,
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<InstalledExt, String> {
    let meta = fs::metadata(path).map_err(|e| format!("无法访问扩展文件：{e}"))?;
    if meta.len() > MAX_EXT_ZIP_BYTES as u64 {
        return Err("扩展包超过 32 MB 体积上限".to_string());
    }
    let bytes = fs::read(path).map_err(|e| format!("读取扩展文件失败：{e}"))?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("extension");
    install_from_bytes(root, &bytes, name, expected_sha256)
}

/// Removes an installed extension directory and its state record.
pub fn uninstall(root: &Path, id: &str) -> Result<(), String> {
    if !is_valid_ext_id(id) {
        return Err("非法扩展 ID".to_string());
    }
    let dir = root.join(id);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("删除扩展目录失败：{e}"))?;
    }
    let mut state = load_state(root);
    state.remove(id);
    save_state(root, &state)?;
    Ok(())
}

/// Toggles an installed extension's enabled state.
pub fn set_enabled(root: &Path, id: &str, enabled: bool) -> Result<(), String> {
    if !is_valid_ext_id(id) {
        return Err("非法扩展 ID".to_string());
    }
    let mut state = load_state(root);
    let entry = state.entry(id.to_string()).or_insert_with(|| StateEntry {
        enabled,
        trusted_entry_sha256: None,
        trusted_manifest_sha256: None,
        package_sha256: String::new(),
    });
    entry.enabled = enabled;
    save_state(root, &state)
}

/// Lists all valid installed extensions in `root`, sorted by kind (themes first) then name.
pub fn list_installed(root: &Path) -> Vec<InstalledExt> {
    let state = load_state(root);
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let dir = ent.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(fname) = dir.file_name().and_then(|s| s.to_str()) else { continue };
        if !is_valid_ext_id(fname) {
            continue;
        }
        let manifest_path = dir.join("manifest.toml");
        let Ok(text) = fs::read_to_string(&manifest_path) else { continue };
        let Ok(manifest) = parse_manifest(&text) else { continue };
        if manifest.id != fname {
            continue;
        }
        let st = state.get(&manifest.id);
        let enabled = st.map(|s| s.enabled).unwrap_or(!manifest.kind.has_plugin());
        let trusted_entry_sha256 = st.and_then(|s| s.trusted_entry_sha256.clone());
        let trusted_manifest_sha256 = st.and_then(|s| s.trusted_manifest_sha256.clone());
        let package_sha256 = st.map(|s| s.package_sha256.clone()).unwrap_or_default();
        out.push(InstalledExt {
            manifest,
            dir,
            enabled,
            trusted_entry_sha256,
            trusted_manifest_sha256,
            package_sha256,
        });
    }
    out.sort_by(|a, b| {
        let rank = |k: ExtKind| match k {
            ExtKind::Theme => 0,
            ExtKind::Bundle => 1,
            ExtKind::Plugin => 2,
        };
        rank(a.manifest.kind)
            .cmp(&rank(b.manifest.kind))
            .then_with(|| a.manifest.name.to_lowercase().cmp(&b.manifest.name.to_lowercase()))
    });
    out
}

/// Verifies that both a plugin's `manifest.toml` and entry file exist inside `ext.dir` and
/// still match their trusted SHA-256 digests recorded at install time.
pub fn verify_plugin_entry(ext: &InstalledExt) -> Result<PathBuf, String> {
    let spec = ext.manifest.plugin.as_ref().ok_or_else(|| "该扩展不含插件定义".to_string())?;
    if !ext.enabled {
        return Err("该插件已被禁用".to_string());
    }
    let want_manifest_hash = ext
        .trusted_manifest_sha256
        .as_deref()
        .ok_or_else(|| "插件缺少清单信任指纹，请通过扩展中心重新安装授权".to_string())?;
    let want_hash = ext
        .trusted_entry_sha256
        .as_deref()
        .ok_or_else(|| "插件缺少信任指纹，请通过扩展中心重新安装授权".to_string())?;
    if !is_safe_rel_path(&spec.entry) {
        return Err("插件入口路径不安全".to_string());
    }
    let canon_dir = fs::canonicalize(&ext.dir).map_err(|_| "无法定位扩展目录".to_string())?;

    let manifest_path = ext.dir.join("manifest.toml");
    let canon_manifest = fs::canonicalize(&manifest_path).map_err(|_| "插件清单文件不存在".to_string())?;
    if !canon_manifest.starts_with(&canon_dir) {
        return Err("插件清单越界逃逸扩展目录".to_string());
    }
    let manifest_bytes = fs::read(&canon_manifest).map_err(|e| format!("读取插件清单失败：{e}"))?;
    if sha256_hex(&manifest_bytes) != want_manifest_hash {
        return Err("插件清单文件已被外部修改（SHA-256 不一致），已拦截执行".to_string());
    }

    let entry_path = ext.dir.join(&spec.entry);
    let canon_entry = fs::canonicalize(&entry_path).map_err(|_| "插件入口文件不存在".to_string())?;
    if !canon_entry.starts_with(&canon_dir) {
        return Err("插件入口越界逃逸扩展目录".to_string());
    }
    let bytes = fs::read(&canon_entry).map_err(|e| format!("读取插件入口失败：{e}"))?;
    let got_hash = sha256_hex(&bytes);
    if got_hash != want_hash {
        return Err("插件入口文件已被外部修改（SHA-256 不一致），已拦截执行".to_string());
    }
    Ok(canon_entry)
}

/// Resolves the handover hex spec for `custom_theme_id`, if installed and valid.
pub fn active_custom_theme_spec(root: &Path, custom_theme_id: &str) -> Option<String> {
    let id = custom_theme_id.trim();
    if id.is_empty() || !is_valid_ext_id(id) {
        return None;
    }
    let manifest_path = root.join(id).join("manifest.toml");
    let text = fs::read_to_string(manifest_path).ok()?;
    let manifest = parse_manifest(&text).ok()?;
    manifest.theme.map(|t| t.encode_handover())
}

/// Returns all currently enabled & integrity-tracked plugin routes for Viewer handover.
pub fn active_plugin_routes(root: &Path) -> Vec<PluginRoute> {
    let mut out = Vec::new();
    for ext in list_installed(root) {
        if !ext.enabled || ext.trusted_entry_sha256.is_none() || ext.trusted_manifest_sha256.is_none() {
            continue;
        }
        let Some(ref spec) = ext.manifest.plugin else { continue };
        for file_ext in &spec.extensions {
            if !out.iter().any(|r: &PluginRoute| r.ext == *file_ext) {
                out.push(PluginRoute {
                    ext: file_ext.clone(),
                    plugin_id: ext.manifest.id.clone(),
                    plugin_name: ext.manifest.name.clone(),
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Zero-Dependency Static Store `registry.json` Parser

#[derive(Clone, Debug)]
enum JsonVal {
    Str(String),
    Num(u64),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
    Other,
}

impl JsonVal {
    fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        match self {
            JsonVal::Num(n) => Some(*n),
            _ => None,
        }
    }
    fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            JsonVal::Arr(v) => Some(v.as_slice()),
            _ => None,
        }
    }
    fn get(&self, key: &str) -> Option<&JsonVal> {
        match self {
            JsonVal::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    b: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        Self { b: s.as_bytes(), pos: 0, depth: 0 }
    }
    fn skip_ws(&mut self) {
        while self.pos < self.b.len() && matches!(self.b[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.b.get(self.pos).copied()
    }
    fn parse_val(&mut self) -> Result<JsonVal, String> {
        if self.depth > 16 {
            return Err("JSON 嵌套过深".to_string());
        }
        self.depth += 1;
        let res = match self.peek() {
            Some(b'"') => self.parse_str().map(JsonVal::Str),
            Some(b'[') => self.parse_arr(),
            Some(b'{') => self.parse_obj(),
            Some(b'0'..=b'9') => self.parse_num().map(JsonVal::Num),
            Some(_) => self.skip_lit().map(|()| JsonVal::Other),
            None => Err("JSON 意外结束".to_string()),
        };
        self.depth -= 1;
        res
    }
    fn parse_str(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.b.get(self.pos) != Some(&b'"') {
            return Err("期望 JSON 字符串".to_string());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.b.len() {
            let c = self.b[self.pos];
            self.pos += 1;
            if c == b'"' {
                return Ok(out);
            }
            if c == b'\\' {
                let esc = *self.b.get(self.pos).ok_or_else(|| "转义截断".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if self.pos + 4 > self.b.len() {
                            return Err("无效 \\u 转义".to_string());
                        }
                        let hex = std::str::from_utf8(&self.b[self.pos..self.pos + 4]).map_err(|_| "无效编码")?;
                        self.pos += 4;
                        if let Ok(code) = u32::from_str_radix(hex, 16) {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                    }
                    _ => out.push(esc as char),
                }
            } else {
                // Copy full UTF-8 character safely
                let start = self.pos - 1;
                while self.pos < self.b.len() && (self.b[self.pos] & 0xC0) == 0x80 {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.b[start..self.pos]).map_err(|_| "无效 UTF-8")?;
                out.push_str(s);
            }
        }
        Err("未闭合的字符串".to_string())
    }
    fn parse_num(&mut self) -> Result<u64, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.b.len() && (self.b[self.pos].is_ascii_digit() || matches!(self.b[self.pos], b'.' | b'e' | b'E' | b'+' | b'-')) {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.pos]).map_err(|_| "数字编码错误")?;
        let int_part = s.split(['.', 'e', 'E']).next().unwrap_or("0");
        Ok(int_part.parse::<u64>().unwrap_or(0))
    }
    fn skip_lit(&mut self) -> Result<(), String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.b.len()
            && !matches!(self.b[self.pos], b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
        if self.pos == start {
            return Err("无效 JSON 字面量".to_string());
        }
        Ok(())
    }
    fn parse_arr(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            match self.peek() {
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                None => return Err("数组未闭合".to_string()),
                _ => {
                    items.push(self.parse_val()?);
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    }
                }
            }
        }
    }
    fn parse_obj(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        self.pos += 1; // '{'
        let mut pairs = Vec::new();
        loop {
            match self.peek() {
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(pairs));
                }
                None => return Err("对象未闭合".to_string()),
                _ => {
                    let k = self.parse_str()?;
                    if self.peek() != Some(b':') {
                        return Err("对象缺少冒号".to_string());
                    }
                    self.pos += 1;
                    let v = self.parse_val()?;
                    pairs.push((k, v));
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    }
                }
            }
        }
    }
}

/// Exact allowlisted hostnames permitted for official extension store catalog & package downloads.
pub const ALLOWED_STORE_HOSTS: &[&str] = &[
    "raw.githubusercontent.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "cdn.jsdelivr.net",
];

/// Validates that a store download/redirect URL uses `https://` and targets an exact allowlisted
/// official host (case-insensitive, portless or `:443`, rejecting IP literals, `@` userinfo,
/// single-label intranet hosts, backslashes, whitespace, and control chars).
pub fn is_allowed_store_url(url: &str) -> bool {
    if url.is_empty() || url.contains('\\') || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some(rest) = url
        .get(..8)
        .filter(|s| s.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])
    else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.is_empty() || (!tail.is_empty() && !tail.starts_with('/')) {
        return false;
    }
    if authority.contains('@') || authority.contains('[') || authority.contains(']') {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port != "443" || h.contains(':') {
                return false;
            }
            h
        }
        None => authority,
    };
    if host.is_empty()
        || !host.contains('.')
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || host.parse::<std::net::IpAddr>().is_ok()
    {
        return false;
    }
    ALLOWED_STORE_HOSTS.iter().any(|allowed| host.eq_ignore_ascii_case(allowed))
}

/// Validates that a store download URL is strictly HTTPS against the official host allowlist.
pub fn is_safe_store_url(url: &str) -> bool {
    is_allowed_store_url(url)
}

/// Parses the official `extensions/registry.json` catalog text into validated [`StoreItem`]s.
pub fn parse_registry_json(text: &str) -> Result<Vec<StoreItem>, String> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let root = JsonParser::new(clean).parse_val()?;
    let arr = root
        .get("items")
        .and_then(|v| v.as_arr())
        .or_else(|| root.as_arr())
        .ok_or_else(|| "商店清单缺少 items 数组".to_string())?;
    let mut items = Vec::new();
    for entry in arr {
        let Some(id) = entry.get("id").and_then(|v| v.as_str()).filter(|s| is_valid_ext_id(s)) else {
            continue;
        };
        let Some(name) = entry.get("name").and_then(|v| v.as_str()) else { continue };
        let Some(kind) = entry.get("kind").and_then(|v| v.as_str()).and_then(ExtKind::from_str) else {
            continue;
        };
        let Some(download_url) = entry
            .get("download_url")
            .and_then(|v| v.as_str())
            .filter(|u| is_allowed_store_url(u))
        else {
            continue;
        };
        let mirror_url = entry
            .get("mirror_url")
            .and_then(|v| v.as_str())
            .filter(|u| is_allowed_store_url(u))
            .unwrap_or("")
            .to_string();
        let Some(sha256_str) = entry.get("sha256").and_then(|v| v.as_str()) else { continue };
        let sha256_clean = sha256_str.trim().to_ascii_lowercase();
        if sha256_clean.len() != 64 || !sha256_clean.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let version = entry.get("version").and_then(|v| v.as_str()).unwrap_or("1.0.0").to_string();
        let author = entry.get("author").and_then(|v| v.as_str()).unwrap_or("QView").to_string();
        let description = entry.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let size_bytes = entry.get("size_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
        let swatches = entry
            .get("swatches")
            .and_then(|v| v.as_arr())
            .map(|a| a.iter().filter_map(|x| x.as_str().and_then(parse_hex_color)).take(5).collect())
            .unwrap_or_default();
        let extensions = entry
            .get("extensions")
            .and_then(|v| v.as_arr())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|s| valid_plugin_ext(s))
                    .collect()
            })
            .unwrap_or_default();
        items.push(StoreItem {
            id: id.to_string(),
            name: name.to_string(),
            version,
            author,
            description,
            kind,
            download_url: download_url.to_string(),
            mirror_url,
            sha256: sha256_clean,
            size_bytes,
            swatches,
            extensions,
        });
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_manifest_and_handover_roundtrip() {
        let toml = r##"
id = "nord-frost"
name = "北欧冷雾"
version = "1.0.0"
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
        let m = parse_manifest(toml).expect("valid theme manifest");
        assert_eq!(m.id, "nord-frost");
        assert_eq!(m.kind, ExtKind::Theme);
        let c = m.theme.expect("theme colors");
        assert!(c.dark);
        let encoded = c.encode_handover();
        assert_eq!(CustomThemeColors::decode_handover(&encoded), Some(c));
        let ui = c.to_ui_colors();
        assert!(ui.dark);
        assert_eq!(ui.win_bg, Color::hex(0x2E3440));
        assert_eq!(ui.accent, Color::hex(0x88C0D0));

        // Export and re-parse cleanly.
        let exported = CustomThemeColors::export_toml("my-export", "导出测试", "Tester", &ui);
        let m2 = parse_manifest(&exported).expect("re-parse exported theme");
        assert_eq!(m2.id, "my-export");
        assert_eq!(m2.theme.unwrap().win_bg, Color::hex(0x2E3440));
    }

    #[test]
    fn zip_slip_and_bad_ids_rejected() {
        assert!(!is_valid_ext_id("../evil"));
        assert!(!is_valid_ext_id("BadUpper"));
        assert!(!is_valid_ext_id("con"));
        assert!(!is_valid_ext_id("nul"));
        assert!(!is_valid_ext_id("com1"));
        assert!(!is_valid_ext_id("lpt9"));
        assert!(is_valid_ext_id("xmind-outline_1"));
        assert!(!is_safe_rel_path("../outside.ps1"));
        assert!(!is_safe_rel_path("a\\b.ps1"));
        assert!(!is_safe_rel_path("C:evil.exe"));
        assert!(!is_safe_rel_path("sub/CON.txt"));
        assert!(!is_safe_rel_path("CON .ps1"));
        assert!(!is_safe_rel_path("sub/aux  .py"));
        assert!(is_safe_rel_path("scripts/run.ps1"));
    }

    #[test]
    fn plugin_routes_roundtrip() {
        let routes = vec![
            PluginRoute { ext: "xmind".into(), plugin_id: "xmind-outline".into(), plugin_name: "XMind 导图".into() },
            PluginRoute { ext: "gguf".into(), plugin_id: "gguf-inspector".into(), plugin_name: "GGUF 模型".into() },
        ];
        let enc = encode_routes(&routes);
        assert_eq!(decode_routes(&enc), routes);

        let dirty = vec![PluginRoute {
            ext: "xmind".into(),
            plugin_id: "xmind-outline".into(),
            plugin_name: "Bad\0\"\r\n#;|=Name".into(),
        }];
        let clean_enc = encode_routes(&dirty);
        assert!(!clean_enc.contains(['\0', '\r', '\n', '"', '#']));
        assert_eq!(decode_routes(&clean_enc)[0].plugin_name, "BadName");
    }

    #[test]
    fn registry_json_parses_and_filters_unsafe_urls() {
        let hash = "a".repeat(64);
        let json = format!(
            r##"{{
  "version": 1,
  "items": [
    {{
      "id": "nord-frost",
      "name": "北欧冷雾",
      "version": "1.0.0",
      "author": "QView",
      "description": "Nord 主题",
      "kind": "theme",
      "download_url": "https://raw.githubusercontent.com/waw666waw666/QView/main/extensions/dist/nord.qview-theme",
      "mirror_url": "https://cdn.jsdelivr.net/gh/waw666waw666/QView@main/extensions/dist/nord.qview-theme",
      "sha256": "{hash}",
      "size_bytes": 512,
      "swatches": ["#2E3440", "#88C0D0"]
    }},
    {{
      "id": "bad-http",
      "name": "Insecure",
      "kind": "plugin",
      "download_url": "http://evil.local/p.qview-ext",
      "sha256": "{hash}"
    }},
    {{
      "id": "bad-ip",
      "name": "Localhost",
      "kind": "theme",
      "download_url": "https://127.0.0.1/nord.qview-theme",
      "sha256": "{hash}"
    }},
    {{
      "id": "bad-intranet",
      "name": "Intranet",
      "kind": "theme",
      "download_url": "https://intranet/nord.qview-theme",
      "sha256": "{hash}"
    }},
    {{
      "id": "bad-host",
      "name": "Untrusted",
      "kind": "theme",
      "download_url": "https://evil.com/nord.qview-theme",
      "sha256": "{hash}"
    }}
  ]
}}"##
        );
        let items = parse_registry_json(&json).expect("parse registry");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "nord-frost");
        assert_eq!(items[0].swatches.len(), 2);
        assert!(is_allowed_store_url("https://raw.githubusercontent.com/a/b"));
        assert!(is_allowed_store_url("https://CDN.JSDELIVR.NET:443/gh/a/b"));
        assert!(!is_allowed_store_url("https://127.0.0.1/a"));
        assert!(!is_allowed_store_url("https://[::1]/a"));
        assert!(!is_allowed_store_url("https://intranet/a"));
        assert!(!is_allowed_store_url("https://evil.com/a"));
        assert!(!is_allowed_store_url("https://github.com@evil.com/a"));
        assert!(!is_allowed_store_url("https://github.com:8443/a"));
        assert!(parse_registry_json("[}]").is_err());
    }
}
