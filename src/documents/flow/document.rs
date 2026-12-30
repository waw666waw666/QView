//! The Document for every format that reads as one scrolling column (a **Flow document**):
//! Word, RTF, ODT, Markdown, contact and calendar cards.
//!
//! A format parses its file into [`Flowed`] blocks within a [`Budget`](super::Budget) and
//! hands them over with a [`PictureSource`] that knows how its picture keys name bytes in the
//! file. Everything else (layout, drawing, text selection, `busy`, `capped`) lives here.

use super::{Flowed, FlowView};
use crate::documents::{
    ooxml::Package,
    page_stack,
    theme::{self, Palette},
    Color, Document, EditBlockKind, EditTarget, Frame, Host, Measure, SearchHit, SourceSpan,
    Viewport,
};

/// Margins at 96 dpi, zoom 1.
const MARGIN_X: i32 = 28;
const MARGIN_Y: i32 = 20;
/// Maximum in-memory document-level undo/redo snapshots.
const EDIT_UNDO_CAP: usize = 50;
/// Maximum in-memory editable Markdown buffer size (4 MiB).
const EDIT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Soft dimmed paper colour for authored flow pages in dark mode (matches `pdf::DARK_PAPER`).
const DARK_PAPER: Color = Color::hex(0xEDEDED);

/// Normalizes CRLF and stray CR line endings to LF (`\n`).
pub(crate) fn normalize_newlines(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Serializes a normalized LF UTF-8 string back to disk bytes preserving original BOM and CRLF/LF.
pub(crate) fn serialize_text(raw: &str, has_bom: bool, use_crlf: bool) -> Vec<u8> {
    let extra = if has_bom { 3 } else { 0 } + if use_crlf { raw.len() / 16 } else { 0 };
    let mut out = Vec::with_capacity(raw.len() + extra);
    if has_bom {
        out.extend_from_slice(b"\xEF\xBB\xBF");
    }
    if use_crlf {
        let mut first = true;
        for part in raw.split('\n') {
            if !first {
                out.extend_from_slice(b"\r\n");
            }
            first = false;
            out.extend_from_slice(part.as_bytes());
        }
    } else {
        out.extend_from_slice(raw.as_bytes());
    }
    out
}

fn escape_table_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut bs_count = 0usize;
    for c in s.chars() {
        if c == '\n' {
            out.push(' ');
            bs_count = 0;
        } else if c == '\\' {
            out.push('\\');
            bs_count += 1;
        } else if c == '|' {
            if bs_count % 2 == 0 {
                out.push('\\');
            }
            out.push('|');
            bs_count = 0;
        } else {
            out.push(c);
            bs_count = 0;
        }
    }
    if bs_count % 2 == 1 {
        out.push(' ');
    }
    out
}

fn quote_line_prefix(first_line: &str) -> String {
    let indent_len = first_line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let indent = &first_line[..indent_len];
    let rest = &first_line[indent_len..];
    if !rest.starts_with('>') {
        return "> ".to_string();
    }
    let bytes = rest.as_bytes();
    let mut pos = 0usize;
    let mut prefix = String::from(indent);
    while pos < bytes.len() && bytes[pos] == b'>' {
        prefix.push('>');
        pos += 1;
        if pos < bytes.len() && bytes[pos] == b' ' {
            prefix.push(' ');
            pos += 1;
        }
    }
    if !prefix.ends_with(' ') {
        prefix.push(' ');
    }
    prefix
}

fn parse_fence_prefix(s: &str) -> Option<(usize, u8, usize)> {
    let b = s.as_bytes();
    let mut indent = 0;
    while indent < b.len() && indent < 3 && b[indent] == b' ' {
        indent += 1;
    }
    let ch = *b.get(indent)?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let mut end = indent;
    while end < b.len() && b[end] == ch {
        end += 1;
    }
    let count = end - indent;
    (count >= 3).then_some((indent, ch, count))
}

fn max_leading_fence_run(body: &str, ch: u8) -> usize {
    let mut max_run = 0usize;
    for line in body.split('\n') {
        let trimmed = line.trim_start_matches([' ', '\t']);
        let run = trimmed.bytes().take_while(|&b| b == ch).count();
        if run > max_run {
            max_run = run;
        }
    }
    max_run
}

fn format_replacement(span: &SourceSpan, old_inner: &str, after: &str, new_inner: &str) -> String {
    let mut norm = normalize_newlines(new_inner);
    match &span.kind {
        EditBlockKind::TableCell => escape_table_cell(&norm),
        EditBlockKind::Heading(_) => norm.replace('\n', " "),
        EditBlockKind::Quote => {
            let mut lines = norm.split('\n');
            let Some(first) = lines.next() else {
                return norm;
            };
            let prefix = quote_line_prefix(first);
            let mut out = String::with_capacity(norm.len() + 16);
            out.push_str(first);
            for line in lines {
                out.push('\n');
                if !line.trim().is_empty() && !line.trim_start().starts_with('>') {
                    out.push_str(&prefix);
                }
                out.push_str(line);
            }
            out
        }
        EditBlockKind::CodeFence { .. } => {
            if !norm.is_empty()
                && !norm.ends_with('\n')
                && (old_inner.ends_with('\n') || (!after.is_empty() && !after.starts_with('\n')))
            {
                norm.push('\n');
            }
            norm
        }
        EditBlockKind::MathBlock => {
            if !norm.is_empty() && !norm.ends_with('\n') && old_inner.ends_with('\n') {
                norm.push('\n');
            }
            norm
        }
        _ => norm,
    }
}

struct EditBuffer<P> {
    raw: String,
    saved_raw: String,
    has_bom: bool,
    use_crlf: bool,
    undo: Vec<String>,
    redo: Vec<String>,
    reparse_text: fn(&P, &str, &Palette) -> Flowed,
}

impl<P> EditBuffer<P> {
    fn from_bytes(raw_bytes: &[u8], reparse_text: fn(&P, &str, &Palette) -> Flowed) -> Option<Self> {
        let (has_bom, body) = match raw_bytes.strip_prefix(b"\xEF\xBB\xBF") {
            Some(rest) => (true, rest),
            None => (false, raw_bytes),
        };
        if body.contains(&0) {
            return None;
        }
        let text = std::str::from_utf8(body).ok()?;
        let use_crlf = text.contains("\r\n");
        let raw = normalize_newlines(text);
        let saved_raw = raw.clone();
        Some(EditBuffer {
            raw,
            saved_raw,
            has_bom,
            use_crlf,
            undo: Vec::new(),
            redo: Vec::new(),
            reparse_text,
        })
    }

    fn serialize(&self) -> Vec<u8> {
        serialize_text(&self.raw, self.has_bom, self.use_crlf)
    }
}

fn is_paper_kind(kind: &str) -> bool {
    matches!(kind, "docx" | "doc" | "rtf" | "odt")
}

/// Palette for an authored paper document (`docx`, `doc`, `rtf`, `odt`): uses soft dimmed
/// paper (`#EDEDED`) in dark mode to match `pdf::DARK_PAPER` without a brightness flash on
/// DOCX fast-flow -> Word PDF hot-swap. Legacy headless tests for `rtf` keep `#FFFFFF`.
fn authored_palette(kind: &str) -> Palette {
    if theme::is_dark()
        && (kind == "docx" || (matches!(kind, "doc" | "rtf" | "odt") && !page_stack::legacy_chrome()))
    {
        Palette { paper: DARK_PAPER, ..Palette::LIGHT }
    } else {
        Palette::LIGHT
    }
}

/// Where a flow document's pictures come from: the encoded bytes of the picture its parser
/// named `key`, read only when the picture first scrolls into view. Each format owns its key
/// convention ("pic:3", a zip part name, a file path).
pub trait PictureSource {
    fn load(&mut self, key: &str) -> Option<Vec<u8>>;
}

/// For documents without pictures: every key is missing (drawn as a placeholder).
pub struct NoPictures;

impl PictureSource for NoPictures {
    fn load(&mut self, _key: &str) -> Option<Vec<u8>> {
        None
    }
}

/// Zip packages (docx, odt) name pictures by part.
impl PictureSource for Package {
    fn load(&mut self, key: &str) -> Option<Vec<u8>> {
        self.read(key)
    }
}

/// Parses a plain flow document's file again in a palette's colours (see [`FlowDocument::plain`]).
pub type Reparse<P> = fn(&P, &Palette) -> Option<Flowed>;

/// A flow document: parsed blocks laid out a screen at a time, with pictures from `P`.
pub struct FlowDocument<P> {
    kind: &'static str,
    flow: FlowView,
    capped: bool,
    /// What "Show all" would cost, when it is offered.
    offer: Option<crate::documents::show_all::AllCost>,
    pictures: P,
    /// Plain content only: how to parse the file again when the theme changes.
    reparse: Option<Reparse<P>>,
    /// Markdown AI `<think>` filter state (`Some(on)` for Markdown documents, `None` otherwise).
    md_filter_ai: Option<bool>,
    /// In-memory lossless Markdown edit buffer with 50-step undo/redo.
    edit: Option<EditBuffer<P>>,
}

impl<P: PictureSource> FlowDocument<P> {
    /// An authored page (Word, RTF, ODT): drawn in the light palette, using soft dimmed paper
    /// (`#EDEDED`) in dark mode so DOCX fast-flow matches PDF dark paper with zero flash. `bg`
    /// wakes the window as pictures finish decoding.
    pub fn new(kind: &'static str, flowed: Flowed, pictures: P, bg: Host) -> Self {
        let pal = authored_palette(kind);
        let flow = FlowView::new(flowed.blocks, pal, MARGIN_X, MARGIN_Y, bg);
        FlowDocument { kind, flow, capped: flowed.capped, offer: flowed.offer, pictures, reparse: None, md_filter_ai: None, edit: None }
    }

    /// Plain content (Markdown, cards): `flowed` was parsed in `pal`, this thread's palette.
    /// Its colours are fixed when it is parsed, so when the theme changes the next view
    /// parses the file again with `reparse` (or, if that fails, keeps the old blocks and
    /// changes only the paper, text and rules).
    pub fn plain(kind: &'static str, flowed: Flowed, pal: Palette, pictures: P, reparse: Reparse<P>, bg: Host) -> Self {
        let flow = FlowView::new(flowed.blocks, pal, MARGIN_X, MARGIN_Y, bg);
        FlowDocument { kind, flow, capped: flowed.capped, offer: flowed.offer, pictures, reparse: Some(reparse), md_filter_ai: None, edit: None }
    }

    /// Sets centered max reading width (logical px) and line spacing percentage (e.g. 175 for Markdown).
    pub fn with_reading_layout(mut self, max_content_width: Option<i32>, line_spacing_pct: u16) -> Self {
        self.flow = self.flow.with_reading_layout(max_content_width, line_spacing_pct);
        self
    }

    /// Enables the Markdown AI `<think>` filter toggle and records its initial state.
    pub fn with_md_filter_ai(mut self, on: bool) -> Self {
        self.md_filter_ai = Some(on);
        self
    }

    /// Enables in-place Markdown block editing and single-click task checkbox toggling backed
    /// by an in-memory UTF-8 buffer (preserving original BOM and CRLF/LF on save).
    pub fn with_markdown_edit(
        mut self,
        raw_bytes: &[u8],
        reparse_text: fn(&P, &str, &Palette) -> Flowed,
    ) -> Self {
        if !self.capped {
            if let Some(buf) = EditBuffer::from_bytes(raw_bytes, reparse_text) {
                self.edit = Some(buf);
                self.flow.set_editable(true);
            }
        }
        self
    }

    /// Re-parses blocks from `self.edit.raw` in `self.flow`'s current palette, preserving
    /// AI `<think>` expanded/collapsed states.
    fn reparse_from_edit(&mut self) {
        let Some(edit) = &self.edit else {
            return;
        };
        let pal = self.flow.palette();
        let saved_think = self.md_filter_ai.map(|_| self.flow.think_states());
        let mut flowed = (edit.reparse_text)(&self.pictures, &edit.raw, &pal);
        self.capped = flowed.capped;
        self.offer = flowed.offer;
        if let (Some(filter_on), Some(states)) = (self.md_filter_ai, saved_think) {
            super::restore_think_states(&mut flowed.blocks, &states, !filter_on);
        }
        self.flow.set_editable(true);
        self.flow.restyle(pal, Some(flowed.blocks));
    }

    fn commit_edit_raw(&mut self, next: String) -> bool {
        let Some(edit) = self.edit.as_mut() else {
            return false;
        };
        if next == edit.raw {
            return false;
        }
        let old = std::mem::replace(&mut edit.raw, next);
        edit.undo.push(old);
        if edit.undo.len() > EDIT_UNDO_CAP {
            edit.undo.remove(0);
        }
        edit.redo.clear();
        self.reparse_from_edit();
        true
    }

    fn apply_task_toggle(&mut self, start: usize, end: usize, new_checked: bool) -> bool {
        if !self.supports_edit() {
            return false;
        }
        let next = {
            let Some(edit) = &self.edit else {
                return false;
            };
            if start > end
                || end > edit.raw.len()
                || !edit.raw.is_char_boundary(start)
                || !edit.raw.is_char_boundary(end)
            {
                return false;
            }
            let token = &edit.raw[start..end];
            if token.len() != 3 || !token.starts_with('[') || !token.ends_with(']') {
                return false;
            }
            let replacement = if new_checked { "[x]" } else { "[ ]" };
            let mut out = String::with_capacity(edit.raw.len());
            out.push_str(&edit.raw[..start]);
            out.push_str(replacement);
            out.push_str(&edit.raw[end..]);
            out
        };
        self.commit_edit_raw(next)
    }

    /// Parses again if this thread's palette is not the one the blocks were made in, or updates
    /// authored paper tint (`#FFFFFF` <-> `#EDEDED`) when dark mode toggles.
    fn follow_theme(&mut self) {
        if let Some(edit) = &self.edit {
            let pal = theme::palette();
            if self.flow.palette() == pal {
                return;
            }
            let saved_think = self.md_filter_ai.map(|_| self.flow.think_states());
            let mut flowed = (edit.reparse_text)(&self.pictures, &edit.raw, &pal);
            self.capped = flowed.capped;
            self.offer = flowed.offer;
            if let (Some(filter_on), Some(states)) = (self.md_filter_ai, saved_think) {
                super::restore_think_states(&mut flowed.blocks, &states, !filter_on);
            }
            self.flow.set_editable(true);
            self.flow.restyle(pal, Some(flowed.blocks));
            return;
        }
        let Some(reparse) = self.reparse else {
            if is_paper_kind(self.kind) {
                let pal = authored_palette(self.kind);
                if self.flow.palette() != pal {
                    self.flow.restyle(pal, None);
                }
            }
            return;
        };
        let pal = theme::palette();
        if self.flow.palette() == pal {
            return;
        }
        let saved_think = self.md_filter_ai.map(|_| self.flow.think_states());
        let mut flowed = reparse(&self.pictures, &pal);
        if let Some(f) = flowed.as_mut() {
            self.capped = f.capped;
            self.offer = f.offer;
            if let (Some(filter_on), Some(states)) = (self.md_filter_ai, saved_think) {
                super::restore_think_states(&mut f.blocks, &states, !filter_on);
            }
        }
        self.flow.restyle(pal, flowed.map(|f| f.blocks));
    }
}

impl<P: PictureSource + 'static> FlowDocument<P> {
    /// [`new`](Self::new), boxed as a format's `open` returns it.
    pub fn boxed(kind: &'static str, flowed: Flowed, pictures: P, bg: Host) -> Box<dyn Document> {
        Box::new(Self::new(kind, flowed, pictures, bg))
    }

    /// [`plain`](Self::plain), boxed.
    pub fn plain_boxed(kind: &'static str, flowed: Flowed, pal: Palette, pictures: P, reparse: Reparse<P>, bg: Host) -> Box<dyn Document> {
        Box::new(Self::plain(kind, flowed, pal, pictures, reparse, bg))
    }
}

impl<P: PictureSource> Document for FlowDocument<P> {
    fn kind(&self) -> &'static str {
        self.kind
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        self.follow_theme();
        let FlowDocument { flow, pictures, .. } = self;
        flow.view(vp, m, &mut |key| pictures.load(key))
    }

    fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        self.follow_theme();
        let res = self.flow.click(vp, m, x, y);
        if let Some((start, end, new_checked)) = self.flow.take_task_toggle() {
            if self.apply_task_toggle(start, end, new_checked) {
                return Some(*vp);
            }
        }
        res
    }

    fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.follow_theme();
        self.flow.clickable_at(vp, m, x, y)
    }

    fn hover(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.follow_theme();
        self.flow.hover(vp, m, x, y)
    }

    fn busy(&self) -> bool {
        self.flow.busy()
    }

    fn repaint_after(&self) -> Option<u32> {
        self.flow.repaint_after()
    }

    fn search(&mut self, query: &str, vp: &Viewport, m: &dyn Measure) -> Vec<SearchHit> {
        self.follow_theme();
        self.flow.search(query, vp, m)
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        self.flow.set_search_highlight(query, active);
    }

    fn capped(&self) -> bool {
        self.capped
    }

    fn show_all(&self) -> Option<crate::documents::show_all::AllCost> {
        self.offer.filter(|_| self.capped)
    }

    fn outline(&self) -> Vec<crate::documents::outline::OutlineItem> {
        self.flow.outline()
    }

    fn md_filter_ai(&self) -> Option<bool> {
        self.md_filter_ai
    }

    fn set_md_filter_ai(&mut self, on: bool) -> bool {
        let Some(cur) = self.md_filter_ai.as_mut() else {
            return false;
        };
        if *cur == on {
            return false;
        }
        *cur = on;
        self.flow.set_all_think_expanded(!on);
        true
    }

    fn supports_edit(&self) -> bool {
        self.edit.is_some()
    }

    fn edit_dirty(&self) -> bool {
        self.edit.as_ref().is_some_and(|e| e.raw != e.saved_raw)
    }

    fn edit_hit_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<EditTarget> {
        if !self.supports_edit() {
            return None;
        }
        self.follow_theme();
        let FlowDocument { flow, edit, .. } = self;
        let raw = &edit.as_ref()?.raw;
        flow.edit_hit_at(vp, m, x, y, raw)
    }

    fn edit_first_target(&mut self, vp: &Viewport, m: &dyn Measure) -> Option<EditTarget> {
        if !self.supports_edit() {
            return None;
        }
        self.follow_theme();
        let FlowDocument { flow, edit, .. } = self;
        let raw = &edit.as_ref()?.raw;
        flow.edit_first_target(vp, m, raw)
    }

    fn apply_edit_span(&mut self, span: &SourceSpan, new_inner: &str) -> bool {
        if !self.supports_edit() || new_inner.len() > EDIT_MAX_BYTES {
            return false;
        }
        let next = {
            let Some(edit) = &self.edit else {
                return false;
            };
            if span.inner_start > span.inner_end
                || span.inner_end > edit.raw.len()
                || !edit.raw.is_char_boundary(span.inner_start)
                || !edit.raw.is_char_boundary(span.inner_end)
            {
                return false;
            }
            let replacement = format_replacement(
                span,
                &edit.raw[span.inner_start..span.inner_end],
                &edit.raw[span.inner_end..],
                new_inner,
            );
            let mut widen_fence = None;
            if matches!(span.kind, EditBlockKind::CodeFence { .. })
                && span.outer_start <= span.inner_start
                && span.inner_end <= span.outer_end
                && span.outer_end <= edit.raw.len()
                && edit.raw.is_char_boundary(span.outer_start)
                && edit.raw.is_char_boundary(span.outer_end)
            {
                let open_part = &edit.raw[span.outer_start..span.inner_start];
                if let Some((open_indent, fch, open_count)) = parse_fence_prefix(open_part) {
                    let max_run = max_leading_fence_run(&replacement, fch);
                    if max_run >= open_count {
                        let new_count = max_run + 1;
                        let mut widened_open =
                            String::with_capacity(open_part.len() + (new_count - open_count));
                        widened_open.push_str(&open_part[..open_indent]);
                        for _ in 0..new_count {
                            widened_open.push(fch as char);
                        }
                        widened_open.push_str(&open_part[open_indent + open_count..]);

                        let close_part = &edit.raw[span.inner_end..span.outer_end];
                        let widened_close =
                            if let Some((c_indent, c_ch, c_count)) = parse_fence_prefix(close_part)
                            {
                                if c_ch == fch {
                                    let target = new_count.max(c_count);
                                    let mut s = String::with_capacity(
                                        close_part.len() + target.saturating_sub(c_count),
                                    );
                                    s.push_str(&close_part[..c_indent]);
                                    for _ in 0..target {
                                        s.push(fch as char);
                                    }
                                    s.push_str(&close_part[c_indent + c_count..]);
                                    s
                                } else {
                                    close_part.to_string()
                                }
                            } else {
                                close_part.to_string()
                            };
                        widen_fence = Some((widened_open, widened_close));
                    }
                }
            }

            let out = if let Some((widened_open, widened_close)) = widen_fence {
                let total_len = (edit.raw.len() - (span.outer_end - span.outer_start))
                    .saturating_add(widened_open.len())
                    .saturating_add(replacement.len())
                    .saturating_add(widened_close.len());
                if total_len > EDIT_MAX_BYTES {
                    return false;
                }
                let mut out = String::with_capacity(total_len);
                out.push_str(&edit.raw[..span.outer_start]);
                out.push_str(&widened_open);
                out.push_str(&replacement);
                out.push_str(&widened_close);
                out.push_str(&edit.raw[span.outer_end..]);
                out
            } else {
                let total_len = (edit.raw.len() - (span.inner_end - span.inner_start))
                    .saturating_add(replacement.len());
                if total_len > EDIT_MAX_BYTES {
                    return false;
                }
                let mut out = String::with_capacity(total_len);
                out.push_str(&edit.raw[..span.inner_start]);
                out.push_str(&replacement);
                out.push_str(&edit.raw[span.inner_end..]);
                out
            };
            if out.len() > EDIT_MAX_BYTES {
                return false;
            }
            out
        };
        self.commit_edit_raw(next)
    }

    fn edit_undo(&mut self) -> bool {
        let Some(edit) = self.edit.as_mut() else {
            return false;
        };
        let Some(prev) = edit.undo.pop() else {
            return false;
        };
        let cur = std::mem::replace(&mut edit.raw, prev);
        edit.redo.push(cur);
        if edit.redo.len() > EDIT_UNDO_CAP {
            edit.redo.remove(0);
        }
        self.reparse_from_edit();
        true
    }

    fn edit_redo(&mut self) -> bool {
        let Some(edit) = self.edit.as_mut() else {
            return false;
        };
        let Some(next) = edit.redo.pop() else {
            return false;
        };
        let cur = std::mem::replace(&mut edit.raw, next);
        edit.undo.push(cur);
        if edit.undo.len() > EDIT_UNDO_CAP {
            edit.undo.remove(0);
        }
        self.reparse_from_edit();
        true
    }

    fn edit_save_bytes(&self) -> Option<Vec<u8>> {
        self.edit.as_ref().map(EditBuffer::serialize)
    }

    fn mark_edit_saved(&mut self) {
        if let Some(edit) = self.edit.as_mut() {
            edit.saved_raw = edit.raw.clone();
        }
    }

    fn discard_edits(&mut self) -> bool {
        let Some(edit) = self.edit.as_mut() else {
            return false;
        };
        if edit.raw == edit.saved_raw {
            return false;
        }
        edit.raw = edit.saved_raw.clone();
        edit.undo.clear();
        edit.redo.clear();
        self.reparse_from_edit();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{flow::{Block, Inline, Para, RunStyle}, FixedMeasure};

    fn sample_flow() -> Flowed {
        Flowed {
            blocks: vec![Block::Para(Para {
                inlines: vec![Inline::Text("hello".into(), RunStyle::default())],
                ..Para::default()
            })],
            capped: false,
            offer: None,
        }
    }

    #[test]
    fn docx_flow_uses_soft_dark_paper_matching_pdf_in_dark_mode() {
        let prev_dark = theme::is_dark();
        let prev_legacy = page_stack::legacy_chrome();

        theme::set_dark(true);
        let mut docx = FlowDocument::new("docx", sample_flow(), NoPictures, Host::INLINE);
        let vp = Viewport::new(600, 400);
        assert_eq!(docx.view(&vp, &FixedMeasure).background, DARK_PAPER);

        theme::set_dark(false);
        assert_eq!(docx.view(&vp, &FixedMeasure).background, Color::WHITE);

        theme::set_dark(true);
        assert_eq!(docx.view(&vp, &FixedMeasure).background, DARK_PAPER);

        // Modern chrome (non-legacy) also gives doc/rtf/odt soft dark paper.
        page_stack::set_show_label(false);
        let mut rtf = FlowDocument::new("rtf", sample_flow(), NoPictures, Host::INLINE);
        assert_eq!(rtf.view(&vp, &FixedMeasure).background, DARK_PAPER);

        page_stack::set_show_label(prev_legacy);
        theme::set_dark(prev_dark);
    }

    #[test]
    fn escape_table_cell_protects_trailing_odd_backslashes_and_pipes() {
        assert_eq!(escape_table_cell(r"C:\dir\"), r"C:\dir\ ");
        assert_eq!(escape_table_cell(r"C:\dir\\"), r"C:\dir\\");
        assert_eq!(escape_table_cell(r"C:\dir\\\"), r"C:\dir\\\ ");
        assert_eq!(escape_table_cell("a|b"), r"a\|b");
        assert_eq!(escape_table_cell(r"a\|b"), r"a\|b");
        assert_eq!(escape_table_cell(r"a\\|b"), r"a\\\|b");
        assert_eq!(escape_table_cell("line1\nline2"), "line1 line2");
    }

    #[test]
    fn capped_reparse_never_locks_out_save_undo_redo_or_discard() {
        fn reparse_capping(_: &NoPictures, s: &str, _: &Palette) -> Flowed {
            Flowed {
                blocks: vec![Block::Para(Para {
                    inlines: vec![Inline::Text(s.to_string(), RunStyle::default())],
                    ..Para::default()
                })],
                capped: s.len() > 20,
                offer: None,
            }
        }

        let mut doc = FlowDocument::new("markdown", sample_flow(), NoPictures, Host::INLINE)
            .with_markdown_edit(b"hello", reparse_capping);
        assert!(doc.supports_edit());
        assert!(!doc.capped());

        let span = SourceSpan {
            outer_start: 0,
            outer_end: 5,
            inner_start: 0,
            inner_end: 5,
            kind: EditBlockKind::Paragraph,
        };
        let long_text = "x".repeat(64);
        assert!(doc.apply_edit_span(&span, &long_text));
        assert!(doc.capped(), "reparse marked document capped");
        assert!(doc.supports_edit(), "capped reparse must not disable edit support");
        assert_eq!(doc.edit_save_bytes().as_deref(), Some(long_text.as_bytes()));

        // Undo / redo / discard all remain functional even while capped.
        assert!(doc.edit_undo());
        assert_eq!(doc.edit_save_bytes().as_deref(), Some(b"hello".as_slice()));
        assert!(doc.edit_redo());
        assert!(doc.capped());
        assert_eq!(doc.edit_save_bytes().as_deref(), Some(long_text.as_bytes()));
        assert!(doc.discard_edits());
        assert!(!doc.edit_dirty());
        assert_eq!(doc.edit_save_bytes().as_deref(), Some(b"hello".as_slice()));

        // Over 4 MiB edit is rejected cleanly without mutating buffer.
        let huge = "a".repeat(EDIT_MAX_BYTES + 1);
        assert!(!doc.apply_edit_span(&span, &huge));
        assert_eq!(doc.edit_save_bytes().as_deref(), Some(b"hello".as_slice()));
    }
}
