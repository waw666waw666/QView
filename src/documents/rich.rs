//! Rich text layout: one paragraph of differently styled runs and inline boxes (pictures,
//! placeholders) broken into lines no wider than a given width. Shared by docx paragraphs,
//! markdown paragraphs and pptx text boxes; plain single-style text uses [`wrap`](super::wrap)
//! instead.
//!
//! Latin words break at whitespace (never inside a word, even across style changes like
//! "**bold**er"); CJK characters break per character while respecting Chinese opening and
//! closing punctuation prohibition rules (避头尾标点). Any single unit wider than a line is
//! broken between characters.

use std::ops::Range;

use super::{Align, Item, Measure, Rect, TextStyle, Wrapped};

/// One piece of a paragraph's content, in reading order.
#[derive(Clone, Debug)]
pub enum Atom {
    Text(String, TextStyle),
    /// Something drawn by the caller (`id` is theirs) in a `w` x `h` box on the line.
    Box { w: i32, h: i32, id: usize },
    /// A forced line break.
    Break,
}

/// A laid-out line. Piece positions are relative to the line's left edge and top.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    /// Width of the content, without trailing whitespace.
    pub width: i32,
    pub height: i32,
    pub pieces: Vec<Piece>,
    /// The line continues the one above, wrapped to fit (not after a forced break).
    pub wrapped: bool,
    /// How this wrapped line joins the one above when copied (`Space` vs `Join`).
    wrap_kind: Wrapped,
    /// Source atom index for each piece (`usize::MAX` for boxes), used for inline styling hooks.
    atoms: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Text { x: i32, y: i32, w: i32, h: i32, text: String, style: TextStyle },
    Box { x: i32, y: i32, w: i32, h: i32, id: usize },
}

/// A run of one atom's text: `range` into that atom's string, its width, and whether it ends
/// in whitespace (where the line may break).
#[derive(Clone)]
struct Part {
    atom: usize,
    range: Range<usize>,
    /// Width with and without trailing whitespace.
    full: i32,
    trim: i32,
}

enum Unit {
    /// A single contiguous part (the common case for CJK characters and single-style words),
    /// avoiding a heap `Vec` allocation per character.
    Single(Part),
    /// Parts that must stay on one line across style changes (e.g. `**bold**er` or `《**重点**》`).
    Word(Vec<Part>),
    Box(usize),
    Break,
}

/// Lays `atoms` out in lines no wider than `width`. A paragraph with no content is one empty
/// line as tall as `empty` text.
pub fn layout(atoms: &[Atom], width: i32, empty: &TextStyle, m: &dyn Measure) -> Vec<Line> {
    let width = width.max(1);
    let mut units = split_units(atoms, m);
    let ends_with_break = matches!(units.last(), Some(Unit::Break));
    let mut lines = Vec::new();
    let mut cur: Vec<Unit> = Vec::new();
    let mut cur_w = 0; // including trailing whitespace of the last unit
    // How the line being filled continues the one above after a wrap.
    let mut wrap_next = Wrapped::No;
    let mut i = 0;
    while i < units.len() {
        let (full, trim) = unit_width(&units[i], atoms);
        if matches!(units[i], Unit::Break) {
            let mut line = finish(std::mem::take(&mut cur), atoms, empty, m);
            line.wrapped = wrap_next != Wrapped::No;
            line.wrap_kind = wrap_next;
            lines.push(line);
            wrap_next = Wrapped::No;
            cur_w = 0;
            i += 1;
            continue;
        }
        if cur_w + trim > width && !cur.is_empty() {
            let next_wrap = if ends_with_ws(&cur) { Wrapped::Space } else { Wrapped::Join };
            let mut line = finish(std::mem::take(&mut cur), atoms, empty, m);
            line.wrapped = wrap_next != Wrapped::No;
            line.wrap_kind = wrap_next;
            lines.push(line);
            cur_w = 0;
            wrap_next = next_wrap;
            continue;
        }
        if trim > width && cur.is_empty() {
            match &units[i] {
                Unit::Single(part) => {
                    if let Some((head, tail)) = split_first_fit(part, width, atoms, m) {
                        let next_wrap = if head.full > head.trim { Wrapped::Space } else { Wrapped::Join };
                        let mut line = finish(vec![Unit::Single(head)], atoms, empty, m);
                        line.wrapped = wrap_next != Wrapped::No;
                        line.wrap_kind = wrap_next;
                        lines.push(line);
                        wrap_next = next_wrap;
                        units[i] = Unit::Single(tail);
                        continue;
                    }
                }
                Unit::Word(parts) if parts.len() == 1 => {
                    if let Some((head, tail)) = split_first_fit(&parts[0], width, atoms, m) {
                        let next_wrap = if head.full > head.trim { Wrapped::Space } else { Wrapped::Join };
                        let mut line = finish(vec![Unit::Single(head)], atoms, empty, m);
                        line.wrapped = wrap_next != Wrapped::No;
                        line.wrap_kind = wrap_next;
                        lines.push(line);
                        wrap_next = next_wrap;
                        units[i] = Unit::Single(tail);
                        continue;
                    }
                }
                Unit::Word(parts) => {
                    if let Some(split) = split_chars(parts, atoms, m) {
                        units.splice(i..=i, split);
                        continue;
                    }
                }
                _ => {}
            }
        }
        cur_w += full;
        cur.push(std::mem::replace(&mut units[i], Unit::Break));
        i += 1;
    }
    if !cur.is_empty() || lines.is_empty() || ends_with_break {
        let mut line = finish(cur, atoms, empty, m);
        line.wrapped = wrap_next != Wrapped::No;
        line.wrap_kind = wrap_next;
        lines.push(line);
    }
    lines
}

/// Total height of `lines`.
pub fn height(lines: &[Line]) -> i32 {
    lines.iter().map(|l| l.height).sum()
}

/// Effective advance height of `line` at `line_spacing_pct` (100 = default metrics,
/// e.g. 175 = ~1.75x font size for comfortable CJK/Markdown reading).
pub fn line_advance(line: &Line, line_spacing_pct: u16) -> i32 {
    if line_spacing_pct <= 100 {
        return line.height;
    }
    let max_text = line
        .pieces
        .iter()
        .filter_map(|p| match p {
            Piece::Text { style, .. } => Some(style.size),
            Piece::Box { .. } => None,
        })
        .max()
        .unwrap_or(0);
    if max_text <= 0 {
        return line.height;
    }
    let target = (max_text * i32::from(line_spacing_pct) + 50) / 100;
    line.height.max(target)
}

/// Places `lines` with their top-left at (`x`, `y`) in a column `width` wide, aligned as asked:
/// text becomes [`Item::Text`] in `out`, and `on_box` is called with each box's rect and id.
/// Returns the y below the last line.
pub fn emit(
    lines: &[Line],
    x: i32,
    y: i32,
    width: i32,
    align: Align,
    out: &mut Vec<Item>,
    on_box: impl FnMut(Rect, usize),
) -> i32 {
    emit_with(lines, x, y, width, align, 100, out, |_, _, _| {}, on_box)
}

/// Like [`emit`], with configurable `line_spacing_pct` (100 = normal) and an `on_text` hook
/// invoked right before each [`Item::Text`] is pushed (with its placed rect and source atom
/// index, e.g. to draw an inline background pill behind code runs).
#[allow(clippy::too_many_arguments)]
pub fn emit_with(
    lines: &[Line],
    x: i32,
    mut y: i32,
    width: i32,
    align: Align,
    line_spacing_pct: u16,
    out: &mut Vec<Item>,
    mut on_text: impl FnMut(Rect, usize, &mut Vec<Item>),
    mut on_box: impl FnMut(Rect, usize),
) -> i32 {
    for line in lines {
        let advance = line_advance(line, line_spacing_pct);
        let lead = (advance - line.height) / 2;
        let dx = match align {
            Align::Left => 0,
            Align::Center => ((width - line.width) / 2).max(0),
            Align::Right => (width - line.width).max(0),
        };
        for (idx, p) in line.pieces.iter().enumerate() {
            match p {
                Piece::Text { x: px, y: py, w, h, text, style } => {
                    let style = if line.wrapped { TextStyle { wrapped: line.wrap_kind, ..*style } } else { *style };
                    let rect = Rect::new(x + dx + px, y + lead + py, *w, *h);
                    if let Some(&atom) = line.atoms.get(idx) {
                        if atom != usize::MAX {
                            on_text(rect, atom, out);
                        }
                    }
                    out.push(Item::Text { rect, text: text.clone(), style });
                }
                Piece::Box { x: px, y: py, w, h, id } => on_box(Rect::new(x + dx + px, y + lead + py, *w, *h), *id),
            }
        }
        y += advance;
    }
    y
}

/// CJK Unified Ideographs, CJK Compatibility, Hiragana, Katakana, Hangul, Fullwidth forms,
/// and CJK symbols that may wrap per character.
fn is_cjk_breakable(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x11FF   // Hangul Jamo
        | 0x2E80..=0x2FDF // CJK Radicals / Kangxi Radicals
        | 0x3000..=0x303F // CJK Symbols and Punctuation
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x3100..=0x312F // Bopomofo
        | 0x3130..=0x318F // Hangul Compatibility Jamo
        | 0x31A0..=0x31FF // Bopomofo Extended / Katakana Phonetic Extensions
        | 0x3200..=0x33FF // Enclosed CJK / CJK Compatibility
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFE30..=0xFE6F // CJK Compatibility Forms / Small Form Variants
        | 0xFF00..=0xFFEF // Halfwidth and Fullwidth Forms
        | 0x20000..=0x2FA1F // CJK Extensions B..F & Compatibility Supplement
        | 0x30000..=0x323AF // CJK Extensions G..H
    )
}

/// Line-start-prohibited closing punctuation (避头标点): attaches to the preceding unit.
fn is_no_start(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '；'
            | '：'
            | '、'
            | '》'
            | '」'
            | '』'
            | '）'
            | '】'
            | '”'
            | '’'
            | '…'
            | '—'
            | '〉'
            | '〕'
            | '〗'
            | '〙'
            | '〛'
            | ','
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | ')'
            | ']'
            | '}'
            | '%'
    )
}

/// Line-end-prohibited opening punctuation (避尾标点): attaches to the following unit.
fn is_no_end(c: char) -> bool {
    matches!(
        c,
        '《' | '「' | '『' | '（' | '【' | '“' | '‘' | '〈' | '〔' | '〖' | '〘' | '〚' | '(' | '['
    )
}

/// Fullwidth CJK ideographs and Hangul syllables that share one uniform em-square width
/// per [`TextStyle`], letting `split_units` measure once per style instead of once per char.
fn is_uniform_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF   // CJK Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2FA1F
        | 0x30000..=0x323AF
    )
}

/// Per-paragraph text width cache avoiding thousands of redundant GDI calls on CJK paragraphs.
struct WidthCache {
    cjk: Vec<(TextStyle, i32)>,
    punct: Vec<(TextStyle, char, i32)>,
}

impl WidthCache {
    fn new() -> Self {
        WidthCache { cjk: Vec::new(), punct: Vec::new() }
    }

    fn cjk_width(&mut self, style: &TextStyle, m: &dyn Measure) -> i32 {
        if let Some(&(_, w)) = self.cjk.iter().find(|(s, _)| s == style) {
            return w;
        }
        let w = m.text_width("中", style);
        self.cjk.push((*style, w));
        w
    }

    fn char_width(&mut self, c: char, slice: &str, style: &TextStyle, m: &dyn Measure) -> i32 {
        if is_uniform_cjk(c) {
            return self.cjk_width(style, m);
        }
        if !c.is_ascii() {
            if let Some(&(_, _, w)) = self.punct.iter().find(|(s, ch, _)| s == style && *ch == c) {
                return w;
            }
            let w = m.text_width(slice, style);
            if self.punct.len() < 64 {
                self.punct.push((*style, c, w));
            }
            return w;
        }
        m.text_width(slice, style)
    }
}

fn push_word(units: &mut Vec<Unit>, word: &mut Vec<Part>) {
    if word.len() == 1 {
        units.push(Unit::Single(word.pop().expect("len 1")));
    } else if !word.is_empty() {
        units.push(Unit::Word(std::mem::take(word)));
    }
}

fn append_non_ws(parts: &mut Vec<Part>, atom: usize, text: &str, style: &TextStyle, range: Range<usize>, m: &dyn Measure) {
    if let Some(last) = parts.last_mut() {
        if last.atom == atom && last.range.end == range.start && last.full == last.trim {
            last.range.end = range.end;
            let w = m.text_width(&text[last.range.clone()], style);
            last.full = w;
            last.trim = w;
            return;
        }
    }
    let w = m.text_width(&text[range.clone()], style);
    parts.push(Part { atom, range, full: w, trim: w });
}

fn append_non_ws_known(parts: &mut Vec<Part>, atom: usize, range: Range<usize>, cw: i32) {
    if let Some(last) = parts.last_mut() {
        if last.atom == atom && last.range.end == range.start && last.full == last.trim {
            last.range.end = range.end;
            last.full += cw;
            last.trim += cw;
            return;
        }
    }
    parts.push(Part { atom, range, full: cw, trim: cw });
}

fn append_ws(parts: &mut Vec<Part>, atom: usize, text: &str, style: &TextStyle, range: Range<usize>, m: &dyn Measure) {
    let ws_w = m.text_width(&text[range.clone()], style);
    if let Some(last) = parts.last_mut() {
        if last.atom == atom && last.range.end == range.start {
            last.range.end = range.end;
            last.full += ws_w;
            return;
        }
    }
    parts.push(Part { atom, range, full: ws_w, trim: 0 });
}

fn attach_non_ws_to_prev(units: &mut [Unit], atom: usize, range: Range<usize>, cw: i32) -> bool {
    let Some(last) = units.last_mut() else {
        return false;
    };
    let promoted = match last {
        Unit::Single(prev) => {
            if prev.atom == atom && prev.range.end == range.start && prev.full == prev.trim {
                prev.range.end = range.end;
                prev.full += cw;
                prev.trim += cw;
                return true;
            }
            vec![prev.clone(), Part { atom, range, full: cw, trim: cw }]
        }
        Unit::Word(prev) => {
            append_non_ws_known(prev, atom, range, cw);
            return true;
        }
        _ => return false,
    };
    *last = Unit::Word(promoted);
    true
}

fn attach_ws_to_prev(units: &mut [Unit], atom: usize, text: &str, style: &TextStyle, range: Range<usize>, m: &dyn Measure) -> bool {
    let Some(last) = units.last_mut() else {
        return false;
    };
    let ws_w = m.text_width(&text[range.clone()], style);
    let promoted = match last {
        Unit::Single(prev) => {
            if prev.atom == atom && prev.range.end == range.start {
                prev.range.end = range.end;
                prev.full += ws_w;
                return true;
            }
            vec![prev.clone(), Part { atom, range, full: ws_w, trim: 0 }]
        }
        Unit::Word(prev) => {
            if let Some(p) = prev.last_mut() {
                if p.atom == atom && p.range.end == range.start {
                    p.range.end = range.end;
                    p.full += ws_w;
                    return true;
                }
            }
            prev.push(Part { atom, range, full: ws_w, trim: 0 });
            return true;
        }
        _ => return false,
    };
    *last = Unit::Word(promoted);
    true
}

fn split_units(atoms: &[Atom], m: &dyn Measure) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut word: Vec<Part> = Vec::new();
    let mut word_has_body = false;
    let mut word_is_latin = false;
    let mut prev_ended_ws = true;
    let mut cache = WidthCache::new();

    for (ai, atom) in atoms.iter().enumerate() {
        match atom {
            Atom::Text(text, style) => {
                let mut at = 0;
                while at < text.len() {
                    let c = text[at..].chars().next().expect("non-empty slice");
                    if c.is_whitespace() {
                        let end = text[at..].find(|ch: char| !ch.is_whitespace()).map_or(text.len(), |i| at + i);
                        if !word.is_empty() {
                            append_ws(&mut word, ai, text, style, at..end, m);
                            push_word(&mut units, &mut word);
                            word_has_body = false;
                            word_is_latin = false;
                        } else if !prev_ended_ws && attach_ws_to_prev(&mut units, ai, text, style, at..end, m) {
                            // Attached trailing whitespace directly to previous unit.
                        } else {
                            let ws_w = m.text_width(&text[at..end], style);
                            units.push(Unit::Single(Part { atom: ai, range: at..end, full: ws_w, trim: 0 }));
                        }
                        prev_ended_ws = true;
                        at = end;
                    } else if is_no_start(c) {
                        let end = at + c.len_utf8();
                        let cw = cache.char_width(c, &text[at..end], style, m);
                        if !word.is_empty() {
                            if c.is_ascii() {
                                append_non_ws(&mut word, ai, text, style, at..end, m);
                                word_has_body = true;
                            } else {
                                append_non_ws_known(&mut word, ai, at..end, cw);
                                push_word(&mut units, &mut word);
                                word_has_body = false;
                                word_is_latin = false;
                                prev_ended_ws = false;
                            }
                        } else if !prev_ended_ws && attach_non_ws_to_prev(&mut units, ai, at..end, cw) {
                            // Attached closing punctuation to previous unit.
                        } else if !c.is_ascii() {
                            units.push(Unit::Single(Part { atom: ai, range: at..end, full: cw, trim: cw }));
                            prev_ended_ws = false;
                        } else {
                            append_non_ws(&mut word, ai, text, style, at..end, m);
                            word_has_body = true;
                            word_is_latin = true;
                        }
                        at = end;
                    } else if is_no_end(c) {
                        let end = at + c.len_utf8();
                        let cw = cache.char_width(c, &text[at..end], style, m);
                        if !word.is_empty() && word_has_body {
                            if c.is_ascii() && word_is_latin {
                                // Keep ASCII parens/brackets inside Latin identifiers like "foo(bar)".
                                append_non_ws(&mut word, ai, text, style, at..end, m);
                            } else {
                                push_word(&mut units, &mut word);
                                prev_ended_ws = false;
                                append_non_ws_known(&mut word, ai, at..end, cw);
                                word_has_body = false;
                                word_is_latin = false;
                            }
                        } else {
                            append_non_ws_known(&mut word, ai, at..end, cw);
                        }
                        at = end;
                    } else if is_cjk_breakable(c) {
                        let end = at + c.len_utf8();
                        let cw = cache.char_width(c, &text[at..end], style, m);
                        if word.is_empty() {
                            units.push(Unit::Single(Part { atom: ai, range: at..end, full: cw, trim: cw }));
                        } else {
                            if word_has_body {
                                push_word(&mut units, &mut word);
                                units.push(Unit::Single(Part { atom: ai, range: at..end, full: cw, trim: cw }));
                            } else {
                                append_non_ws_known(&mut word, ai, at..end, cw);
                                push_word(&mut units, &mut word);
                            }
                        }
                        word_has_body = false;
                        word_is_latin = false;
                        prev_ended_ws = false;
                        at = end;
                    } else {
                        let end = text[at..]
                            .find(|ch: char| ch.is_whitespace() || is_no_start(ch) || is_no_end(ch) || is_cjk_breakable(ch))
                            .map_or(text.len(), |i| at + i);
                        append_non_ws(&mut word, ai, text, style, at..end, m);
                        word_has_body = true;
                        word_is_latin = true;
                        at = end;
                    }
                }
            }
            Atom::Box { id, .. } => {
                if !word.is_empty() {
                    push_word(&mut units, &mut word);
                    word_has_body = false;
                    word_is_latin = false;
                }
                units.push(Unit::Box(*id));
                prev_ended_ws = false;
            }
            Atom::Break => {
                if !word.is_empty() {
                    push_word(&mut units, &mut word);
                    word_has_body = false;
                    word_is_latin = false;
                }
                units.push(Unit::Break);
                prev_ended_ws = true;
            }
        }
    }
    push_word(&mut units, &mut word);
    units
}

fn ends_with_ws(cur: &[Unit]) -> bool {
    cur.last().is_some_and(|u| match u {
        Unit::Single(p) => p.full > p.trim,
        Unit::Word(parts) => parts.last().is_some_and(|p| p.full > p.trim),
        _ => false,
    })
}

/// (width with trailing whitespace, width without).
fn unit_width(u: &Unit, atoms: &[Atom]) -> (i32, i32) {
    match u {
        Unit::Single(p) => (p.full, p.trim),
        Unit::Word(parts) => {
            let before: i32 = parts[..parts.len() - 1].iter().map(|p| p.full).sum();
            let last = parts.last().map_or((0, 0), |p| (p.full, p.trim));
            (before + last.0, before + last.1)
        }
        Unit::Box(id) => {
            let w = box_of(atoms, *id).map_or(0, |(w, _)| w);
            (w, w)
        }
        Unit::Break => (0, 0),
    }
}

fn box_of(atoms: &[Atom], id: usize) -> Option<(i32, i32)> {
    atoms.iter().find_map(|a| match a {
        Atom::Box { w, h, id: i } if *i == id => Some((*w, *h)),
        _ => None,
    })
}

/// Splits the first line-fitting prefix off an over-long single-part word using exponential
/// probing + O(log N) binary search over char boundaries (always advancing by >= 1 char).
fn split_first_fit(part: &Part, width: i32, atoms: &[Atom], m: &dyn Measure) -> Option<(Part, Part)> {
    let Atom::Text(text, style) = &atoms[part.atom] else { return None };
    let s = &text[part.range.clone()];
    let mut first_end = None;
    let char_w = (style.size / 2).max(1);
    let est = ((width / char_w).max(1) as usize).saturating_mul(2).saturating_add(8);
    let mut ends: Vec<usize> = Vec::with_capacity(est.min(s.len()) + 1);
    let mut lo = 0usize;
    let mut hi = 0usize;
    let mut found_hi = false;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if first_end.is_none() {
            first_end = Some(next);
        }
        ends.push(next);
        let n = ends.len();
        if n == est || (n > est && n.is_power_of_two()) {
            if m.text_width(&s[..next], style) > width {
                hi = n;
                found_hi = true;
                break;
            } else {
                lo = n;
            }
        }
    }
    let first_end = first_end?;
    if ends.len() <= 1 {
        return None;
    }
    if !found_hi {
        hi = ends.len();
        if m.text_width(&s[..ends[hi - 1]], style) <= width {
            return None;
        }
    }
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if m.text_width(&s[..ends[mid - 1]], style) <= width {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let cut = if lo == 0 { first_end } else { ends[lo - 1] };
    if cut >= s.len() {
        return None;
    }
    let mid_byte = part.range.start + cut;
    let head_s = &s[..cut];
    let head_trim_s = head_s.trim_end();
    let head_trim = if head_trim_s.is_empty() { 0 } else { m.text_width(head_trim_s, style) };
    let head_full = if head_trim_s.len() == head_s.len() { head_trim } else { m.text_width(head_s, style) };

    let tail_s = &s[cut..];
    // Avoid re-measuring a huge tail on every line; measure exactly once short enough to possibly fit.
    let (tail_full, tail_trim) = if part.trim - head_trim <= width || tail_s.len() <= est.saturating_mul(4) {
        let tt = tail_s.trim_end();
        let tw = if tt.is_empty() { 0 } else { m.text_width(tt, style) };
        let tf = if tt.len() == tail_s.len() { tw } else { m.text_width(tail_s, style) };
        (tf, tw)
    } else {
        ((part.full - head_full).max(width + 1), (part.trim - head_trim).max(width + 1))
    };
    Some((
        Part { atom: part.atom, range: part.range.start..mid_byte, full: head_full, trim: head_trim },
        Part { atom: part.atom, range: mid_byte..part.range.end, full: tail_full, trim: tail_trim },
    ))
}

/// An over-long multi-part word as one unit per character. `None` if it is a single character already.
fn split_chars(parts: &[Part], atoms: &[Atom], m: &dyn Measure) -> Option<Vec<Unit>> {
    let mut out = Vec::new();
    for p in parts {
        let Atom::Text(text, style) = &atoms[p.atom] else { continue };
        for (i, c) in text[p.range.clone()].char_indices() {
            let s = p.range.start + i;
            let r = s..s + c.len_utf8();
            let w = m.text_width(&text[r.clone()], style);
            let trim = if c.is_whitespace() { 0 } else { w };
            out.push(Part { atom: p.atom, range: r, full: w, trim });
        }
    }
    (out.len() > 1).then(|| out.into_iter().map(Unit::Single).collect())
}

/// Turns the units of one line into positioned pieces, merging neighbouring parts of the same
/// run into one text piece and dropping the line's trailing whitespace.
fn finish(units: Vec<Unit>, atoms: &[Atom], empty: &TextStyle, m: &dyn Measure) -> Line {
    // (atom, range) for text, or a box id, in order.
    enum Seg {
        Text(usize, Range<usize>),
        Box(usize),
    }
    let mut segs: Vec<Seg> = Vec::new();
    let push_part = |segs: &mut Vec<Seg>, p: Part| match segs.last_mut() {
        Some(Seg::Text(a, r)) if *a == p.atom && r.end == p.range.start => r.end = p.range.end,
        _ => segs.push(Seg::Text(p.atom, p.range)),
    };
    for u in units {
        match u {
            Unit::Single(p) => push_part(&mut segs, p),
            Unit::Word(parts) => {
                for p in parts {
                    push_part(&mut segs, p);
                }
            }
            Unit::Box(id) => segs.push(Seg::Box(id)),
            Unit::Break => {}
        }
    }
    // Trailing whitespace of the last text piece does not count.
    while let Some(Seg::Text(a, r)) = segs.last_mut() {
        if let Atom::Text(text, _) = &atoms[*a] {
            r.end = r.start + text[r.clone()].trim_end().len();
            if r.start == r.end {
                segs.pop();
                continue;
            }
        }
        break;
    }

    let mut pieces = Vec::new();
    let mut piece_atoms = Vec::new();
    let mut x = 0;
    let mut height = 0;
    for s in segs {
        match s {
            Seg::Text(a, r) => {
                let Atom::Text(text, style) = &atoms[a] else { continue };
                let t = &text[r];
                let w = m.text_width(t, style);
                let h = m.line_height(style);
                height = height.max(h);
                if !t.is_empty() {
                    pieces.push(Piece::Text { x, y: 0, w, h, text: t.to_string(), style: *style });
                    piece_atoms.push(a);
                }
                x += w;
            }
            Seg::Box(id) => {
                let (w, h) = box_of(atoms, id).unwrap_or((0, 0));
                height = height.max(h);
                pieces.push(Piece::Box { x, y: 0, w, h, id });
                piece_atoms.push(usize::MAX);
                x += w;
            }
        }
    }
    if height == 0 {
        height = m.line_height(empty);
    }
    // Everything sits on the line's bottom edge.
    for p in &mut pieces {
        match p {
            Piece::Text { y, h, .. } | Piece::Box { y, h, .. } => *y = height - *h,
        }
    }
    Line { width: x, height, pieces, wrapped: false, wrap_kind: Wrapped::No, atoms: piece_atoms }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::FixedMeasure;

    fn t(s: &str, size: i32) -> Atom {
        Atom::Text(s.into(), TextStyle::sized(size))
    }

    fn line_texts(l: &Line) -> Vec<&str> {
        l.pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn joined_lines(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| line_texts(l).concat()).collect()
    }

    #[test]
    fn runs_wrap_at_spaces_and_merge_per_line() {
        // size 20: 11 px per char. 100 px fits 9 chars.
        let atoms = [t("one two ", 20), t("three four", 20)];
        let lines = layout(&atoms, 100, &TextStyle::default(), &FixedMeasure);
        let got: Vec<Vec<&str>> = lines.iter().map(line_texts).collect();
        assert_eq!(got, vec![vec!["one two"], vec!["three"], vec!["four"]]);
        assert_eq!(lines[1].wrap_kind, Wrapped::Space);
    }

    #[test]
    fn a_word_split_across_styles_stays_together() {
        let bold = Atom::Text("bold".into(), TextStyle { bold: true, ..TextStyle::sized(20) });
        let atoms = [t("aaaa ", 20), bold, t("er", 20)];
        let lines = layout(&atoms, 100, &TextStyle::default(), &FixedMeasure);
        assert_eq!(lines.iter().map(line_texts).collect::<Vec<_>>(), vec![vec!["aaaa"], vec!["bold", "er"]]);
        let Piece::Text { x, .. } = &lines[1].pieces[1] else { panic!() };
        assert_eq!(*x, 44, "'er' follows 'bold'");
    }

    #[test]
    fn long_words_break_between_characters() {
        let lines = layout(&[t("abcdefghijkl", 20)], 50, &TextStyle::default(), &FixedMeasure);
        assert_eq!(lines.iter().map(line_texts).collect::<Vec<_>>(), vec![vec!["abcd"], vec!["efgh"], vec!["ijkl"]]);
    }

    #[test]
    fn boxes_and_breaks() {
        let atoms = [t("a", 20), Atom::Box { w: 60, h: 40, id: 7 }, Atom::Break, t("b", 20)];
        let lines = layout(&atoms, 500, &TextStyle::default(), &FixedMeasure);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].height, 40);
        assert!(matches!(lines[0].pieces[1], Piece::Box { x: 11, y: 0, w: 60, h: 40, id: 7 }));
        let Piece::Text { y, .. } = lines[0].pieces[0] else { panic!() };
        assert_eq!(y, 40 - 25, "text sits on the line's bottom");
    }

    #[test]
    fn cjk_wraps_per_character_without_spurious_spaces() {
        // size 20: 11 px per char. 44 px fits 4 chars.
        let lines = layout(&[t("中文排版测试效果", 20)], 44, &TextStyle::default(), &FixedMeasure);
        assert_eq!(joined_lines(&lines), vec!["中文排版", "测试效果"]);
        assert!(lines[1].wrapped);
        assert_eq!(lines[1].wrap_kind, Wrapped::Join);
    }

    #[test]
    fn cjk_closing_punctuation_never_starts_a_line() {
        // 44 px fits 4 chars; "气，" must stay together and move to line 2 rather than orphan "，".
        let lines = layout(&[t("今天天气，真好！", 20)], 44, &TextStyle::default(), &FixedMeasure);
        let got = joined_lines(&lines);
        assert_eq!(got, vec!["今天天", "气，真", "好！"]);
        for l in &got {
            let first = l.chars().next().unwrap();
            assert!(!is_no_start(first), "line started with prohibited closing punct: {got:?}");
        }
    }

    #[test]
    fn cjk_opening_punctuation_never_ends_a_line() {
        // 33 px fits 3 chars; "《红" must move together so "《" is never stranded at end of line 1.
        let lines = layout(&[t("请看《红楼梦》", 20)], 33, &TextStyle::default(), &FixedMeasure);
        let got = joined_lines(&lines);
        assert_eq!(got, vec!["请看", "《红楼", "梦》"]);
        for l in &got {
            let last = l.chars().last().unwrap();
            assert!(!is_no_end(last), "line ended with prohibited opening punct: {got:?}");
            let first = l.chars().next().unwrap();
            assert!(!is_no_start(first), "line started with prohibited closing punct: {got:?}");
        }
    }

    #[test]
    fn mixed_cjk_and_english_keeps_latin_words_intact() {
        // 55 px fits 5 chars: "使用" (2) + "Rust" (4) = 6 > 5, so "Rust" moves intact to line 2.
        let lines = layout(&[t("使用Rust开发v0.3.0版", 20)], 55, &TextStyle::default(), &FixedMeasure);
        let got = joined_lines(&lines);
        assert_eq!(got, vec!["使用", "Rust开", "发", "v0.3.", "0版"]);
        assert!(got[1].starts_with("Rust"));
        // 66 px fits 6 chars: keeps "v0.3.0" intact as one Latin word.
        let wide = layout(&[t("使用Rust开发v0.3.0版", 20)], 66, &TextStyle::default(), &FixedMeasure);
        assert_eq!(joined_lines(&wide), vec!["使用Rust", "开发", "v0.3.0", "版"]);
    }

    #[test]
    fn punctuation_attaches_across_style_boundaries() {
        let bold = Atom::Text("重点".into(), TextStyle { bold: true, ..TextStyle::sized(20) });
        let atoms = [t("请看《", 20), bold, t("》，结束", 20)];
        // 33 px fits 3 chars: "请看" | "《重点" (actually 3 chars: 《, 重, 点 -> 33px fits!) | Wait:
        // "重" attaches to "《" => "《重" (22), "点》，" attaches across atoms => "点》，" (33)!
        let lines = layout(&atoms, 44, &TextStyle::default(), &FixedMeasure);
        let got = joined_lines(&lines);
        assert_eq!(got, vec!["请看《重", "点》，结", "束"]);
        for l in &got {
            assert!(!is_no_end(l.chars().last().unwrap()), "{got:?}");
            assert!(!is_no_start(l.chars().next().unwrap()), "{got:?}");
        }
    }
}
