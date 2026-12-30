//! Markdown (.md), rendered as a formatted document laid out by [`flow`](super::flow):
//! headings, emphasis, strikethrough, lists and task lists, block quotes, syntax-highlighted
//! fenced code cards with copy button, academic three-line tables, rules, links, local
//! pictures, and collapsible AI `<think>` / `<thinking>` / `<UpdateVariable>` cards.
//! Parsing is CommonMark (pulldown-cmark) with tables, strikethrough and task lists.
//!
//! Pictures load only from files on disk, relative to the document or absolute; nothing is
//! ever fetched from the network, so a web picture shows its description instead. Raw HTML
//! shows its text without the tags.
//!
//! Files over [`MAX_BYTES`], and every .md file while the `markdown` setting is off, open
//! in the plain [`text`](super::text) view instead, whose cost doesn't grow with the file.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::host_frame::mix;

use super::flow::{
    self, budget, labels, Block, Budget, Cell, DiagramBlock, DiagramKind, FlowDocument, Flowed, Inline, Para,
    PictureSource, RunStyle, Table,
};
use super::syntax::{self, Syntax};
use super::{
    linked::{Check, Target},
    math_render, mermaid_render,
    theme::{self, Palette},
    Align, Document, EditBlockKind, Family, Format, OpenContext, SourceSpan,
};

pub const EXTENSIONS: &[&str] = &["md", "markdown", "mdown", "mkd", "mkdn"];

pub const FORMAT: Format = Format { name: "markdown", extensions: EXTENSIONS, folders: false, open };

/// Larger files show as plain text. Raised to 4 MiB so rich Markdown files up to several
/// megabytes still open formatted (protected by the flow character [`Budget`]).
pub const MAX_BYTES: u64 = 4 << 20;
/// Default character budget for Markdown previews (2.5M chars so multi-megabyte CJK
/// Markdown documents render completely with a full outline).
const DEFAULT_MAX_CHARS: usize = 2_500_000;
/// A local picture larger than this is not read.
const MAX_PICTURE: u64 = 16 << 20;

fn budget_for(show_all: bool) -> Budget {
    if show_all {
        Budget::for_all(true)
    } else {
        Budget::new(DEFAULT_MAX_CHARS)
    }
}

/// Body size and the code size, in points.
const BODY_PT: f32 = 11.0;
const CODE_PT: f32 = 10.0;
/// Centered reading column width (logical px) and line spacing for editorial readability.
const READING_MAX_WIDTH: i32 = 720;
const READING_LINE_SPACING_PCT: u16 = 175;
/// Twips per list or nested quote level.
const STEP: i32 = 360;
/// Size of a picture whose size can't be read, at 96 dpi.
const DEFAULT_BOX: (i32, i32) = (240, 140);

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let len = crate::documents::file_access::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_BYTES {
        return super::text::open_text(path, ctx).map(|d| Box::new(d) as Box<dyn Document>);
    }
    super::link_strip::open(path, ctx, open_checked)
}

/// The file, its picture links judged by `links`.
fn open_checked(path: &Path, ctx: &OpenContext, links: Arc<Check>) -> Result<Box<dyn Document>, String> {
    let raw_bytes = crate::documents::file_access::read(path).map_err(|e| format!("This file can't be read: {e}"))?;
    let body = raw_bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw_bytes);
    let editable_utf8 = !body.contains(&0) && std::str::from_utf8(body).is_ok();
    let text = flow::normalize_newlines(&String::from_utf8_lossy(body));
    let pal = theme::palette();
    let flowed = parse_with_budget(&text, &links, &pal, ctx.md_filter_ai, budget_for(ctx.show_all), ctx.show_all);
    let capped = flowed.capped;
    let mut doc = FlowDocument::plain(
        "markdown",
        flowed,
        pal,
        LocalPictures { path: path.to_path_buf(), links, md_filter_ai: ctx.md_filter_ai, show_all: ctx.show_all },
        reparse,
        ctx.host,
    )
    .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT)
    .with_md_filter_ai(ctx.md_filter_ai);
    if editable_utf8 && !capped {
        doc = doc.with_markdown_edit(&raw_bytes, reparse_from_text);
    }
    Ok(Box::new(doc))
}

/// Parses the file again in `pal`'s colours, when the theme changes (read-only fallback).
fn reparse(src: &LocalPictures, pal: &Palette) -> Option<Flowed> {
    let bytes = crate::documents::file_access::read(&src.path).ok()?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let text = flow::normalize_newlines(&String::from_utf8_lossy(bytes));
    Some(parse_with_budget(
        &text,
        &src.links,
        pal,
        src.md_filter_ai,
        budget_for(src.show_all),
        src.show_all,
    ))
}

/// Parses normalized in-memory Markdown text in `pal`'s colours (used by in-place edit mode).
fn reparse_from_text(src: &LocalPictures, text: &str, pal: &Palette) -> Flowed {
    parse_with_budget(
        text,
        &src.links,
        pal,
        src.md_filter_ai,
        budget_for(src.show_all),
        src.show_all,
    )
}

/// Pictures named by their path on disk (links judged when parsed), and the file itself, to
/// parse again in the other theme's colours.
struct LocalPictures {
    path: PathBuf,
    links: Arc<Check>,
    md_filter_ai: bool,
    show_all: bool,
}

impl PictureSource for LocalPictures {
    fn load(&mut self, key: &str) -> Option<Vec<u8>> {
        read_picture(&self.links, Path::new(key))
    }
}

/// A picture `links` led to, if it is not too big to read.
pub(crate) fn read_picture(links: &Check, path: &Path) -> Option<Vec<u8>> {
    links.read_picture(path, MAX_PICTURE)
}

// ---------------------------------------------------------------------------------------------
// Fence-aware AI tag preprocessor (<think>, <thinking>, <UpdateVariable>).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AiBlockKind {
    Think,
    UpdateVariable,
}

#[derive(Debug, PartialEq, Eq)]
enum Segment<'a> {
    Markdown {
        text: &'a str,
        base_offset: usize,
    },
    AiBlock {
        kind: AiBlockKind,
        content: &'a str,
        outer_start: usize,
        outer_end: usize,
        inner_start: usize,
        inner_end: usize,
    },
    DisplayMath {
        content: &'a str,
        outer_start: usize,
        outer_end: usize,
        inner_start: usize,
        inner_end: usize,
    },
}

/// Parses a CommonMark fenced code opening (` ``` ` or `~~~` with 0..=3 leading spaces).
fn parse_fence_open(line: &str) -> Option<(u8, usize)> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && i < 3 && b[i] == b' ' {
        i += 1;
    }
    let ch = *b.get(i)?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let start = i;
    while i < b.len() && b[i] == ch {
        i += 1;
    }
    let count = i - start;
    if count < 3 {
        return None;
    }
    // Backtick fence info string cannot contain backticks.
    if ch == b'`' && b[i..].contains(&b'`') {
        return None;
    }
    Some((ch, count))
}

/// True if `line` closes a fence opened with `(ch, min_count)`.
fn is_fence_close(line: &str, ch: u8, min_count: usize) -> bool {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && i < 3 && b[i] == b' ' {
        i += 1;
    }
    let start = i;
    while i < b.len() && b[i] == ch {
        i += 1;
    }
    let count = i - start;
    count >= min_count && b[i..].iter().all(|&c| c == b' ' || c == b'\t')
}

/// If `s` (starting at `'<'`) opens `<think>`, `<thinking>`, or `<UpdateVariable>`
/// (ASCII case-insensitive, non-self-closing), returns `(kind, close_tag_lower, end_after_gt)`.
fn match_ai_open(s: &str) -> Option<(AiBlockKind, &'static str, usize)> {
    let b = s.as_bytes();
    if b.first() != Some(&b'<') {
        return None;
    }
    const TAGS: [(&str, AiBlockKind); 3] = [
        ("thinking", AiBlockKind::Think),
        ("think", AiBlockKind::Think),
        ("updatevariable", AiBlockKind::UpdateVariable),
    ];
    for (name, kind) in TAGS {
        let after = 1 + name.len();
        if b.len() > after && b[1..after].eq_ignore_ascii_case(name.as_bytes()) {
            let next = b[after];
            if next != b'>' && !next.is_ascii_whitespace() {
                continue;
            }
            let gt = memchr::memchr(b'>', &b[after..])? + after;
            // Ignore self-closing tags like `<think/>`.
            if gt > after && b[gt - 1] == b'/' {
                return None;
            }
            return Some((kind, name, gt + 1));
        }
    }
    None
}

/// Finds `</tag>` (ASCII case-insensitive, optional whitespace around name) in `s`.
/// Returns `(start_byte, end_byte_after_gt)`.
fn find_ai_close(s: &str, tag: &str) -> Option<(usize, usize)> {
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(rel) = memchr::memchr(b'<', &b[i..]) {
        let start = i + rel;
        let mut j = start + 1;
        if b.get(j) == Some(&b'/') {
            j += 1;
            while b.get(j).is_some_and(u8::is_ascii_whitespace) {
                j += 1;
            }
            let end_name = j + tag.len();
            if b.len() > end_name && b[j..end_name].eq_ignore_ascii_case(tag.as_bytes()) {
                let mut k = end_name;
                while b.get(k).is_some_and(u8::is_ascii_whitespace) {
                    k += 1;
                }
                if b.get(k) == Some(&b'>') {
                    return Some((start, k + 1));
                }
            }
        }
        i = start + 1;
    }
    None
}

/// Skips an inline backtick code span starting at `c` on `line` if a matching closing run of
/// the exact same length exists on this line; otherwise skips just the opening backticks.
fn skip_inline_code_span(b: &[u8], c: usize) -> usize {
    let mut n = 0;
    while c + n < b.len() && b[c + n] == b'`' {
        n += 1;
    }
    let mut j = c + n;
    while j < b.len() {
        if b[j] == b'`' {
            let mut m = 0;
            while j + m < b.len() && b[j + m] == b'`' {
                m += 1;
            }
            if m == n {
                return j + m;
            }
            j += m;
        } else {
            j += 1;
        }
    }
    c + n
}

/// Trims one immediate leading/trailing newline around an AI block's inner content so
/// `<think>\n...\n</think>` edits cleanly without synthetic blank lines while preserving
/// single-line `<think>...</think>` verbatim.
fn ai_inner_bounds(src: &str, content_start: usize, content_end: usize) -> (usize, usize) {
    let b = src.as_bytes();
    let mut is = content_start;
    let mut ie = content_end;
    if is + 2 <= ie && b.get(is) == Some(&b'\r') && b.get(is + 1) == Some(&b'\n') {
        is += 2;
    } else if is < ie && b.get(is) == Some(&b'\n') {
        is += 1;
    }
    if ie >= is + 2 && b.get(ie - 2) == Some(&b'\r') && b.get(ie - 1) == Some(&b'\n') {
        ie -= 2;
    } else if ie > is && b.get(ie - 1) == Some(&b'\n') {
        ie -= 1;
    }
    (is, ie)
}

/// True if `line` is a top-level (0..=3 leading spaces, no leading tab) `$$` display-math fence.
/// Four or more leading spaces or a leading tab denote a CommonMark indented code block.
fn is_display_math_fence(line: &str) -> bool {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i] == b' ' {
        i += 1;
        if i >= 4 {
            return false;
        }
    }
    if b.get(i) == Some(&b'\t') {
        return false;
    }
    line[i..].trim_end_matches([' ', '\t']) == "$$"
}

/// Splits Markdown text into alternating normal Markdown slices and extracted AI blocks,
/// strictly ignoring any tags inside ```` ``` ```` or `~~~` code fences or inline code spans.
fn split_ai_segments(src: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut active_ai: Option<(AiBlockKind, &'static str, usize, usize)> = None;
    let mut md_start = 0usize;
    let mut pos = 0usize;

    while pos < src.len() {
        let line_end = memchr::memchr(b'\n', &src.as_bytes()[pos..]).map_or(src.len(), |i| pos + i + 1);
        let line_raw = &src[pos..line_end];
        let line = line_raw.trim_end_matches(['\r', '\n']);

        if let Some((fch, fcnt)) = fence {
            if is_fence_close(line, fch, fcnt) {
                fence = None;
            }
            pos = line_end;
            continue;
        }

        if let Some(open) = parse_fence_open(line) {
            fence = Some(open);
            pos = line_end;
            continue;
        }

        // Fence-like multi-line display math (`$$\n...\n$$`) outside code fences and AI tags.
        // Stop lookahead at any fenced code opening so an unclosed `$$` never pairs with a `$$`
        // inside a code fence and total work stays strictly O(N).
        if active_ai.is_none() && is_display_math_fence(line) {
            let mut scan = line_end;
            let mut found_close = None;
            while scan < src.len() {
                let next_end = memchr::memchr(b'\n', &src.as_bytes()[scan..]).map_or(src.len(), |i| scan + i + 1);
                let next_line = src[scan..next_end].trim_end_matches(['\r', '\n']);
                if parse_fence_open(next_line).is_some() {
                    break;
                }
                if is_display_math_fence(next_line) {
                    found_close = Some((scan, next_end));
                    break;
                }
                scan = next_end;
            }
            if let Some((close_start, close_end)) = found_close {
                let before = &src[md_start..pos];
                if !before.trim().is_empty() {
                    out.push(Segment::Markdown { text: before, base_offset: md_start });
                }
                out.push(Segment::DisplayMath {
                    content: &src[line_end..close_start],
                    outer_start: pos,
                    outer_end: close_end,
                    inner_start: line_end,
                    inner_end: close_start,
                });
                pos = close_end;
                md_start = close_end;
                continue;
            }
        }

        let b = line.as_bytes();
        let mut c = 0usize;
        while c < b.len() {
            if let Some((kind, close_tag, open_start, content_start)) = active_ai {
                if let Some((rel_s, rel_e)) = find_ai_close(&line[c..], close_tag) {
                    let close_s = pos + c + rel_s;
                    let close_e = pos + c + rel_e;
                    let (inner_start, inner_end) = ai_inner_bounds(src, content_start, close_s);
                    out.push(Segment::AiBlock {
                        kind,
                        content: &src[content_start..close_s],
                        outer_start: open_start,
                        outer_end: close_e,
                        inner_start,
                        inner_end,
                    });
                    active_ai = None;
                    md_start = close_e;
                    c += rel_e;
                } else {
                    break;
                }
            } else if b[c] == b'`' {
                c = skip_inline_code_span(b, c);
            } else if b[c] == b'<' {
                if let Some((kind, close_tag, tag_end)) = match_ai_open(&line[c..]) {
                    let before = &src[md_start..pos + c];
                    if !before.trim().is_empty() {
                        out.push(Segment::Markdown { text: before, base_offset: md_start });
                    }
                    active_ai = Some((kind, close_tag, pos + c, pos + c + tag_end));
                    c += tag_end;
                } else {
                    c += 1;
                }
            } else {
                c += line[c..].chars().next().map_or(1, char::len_utf8);
            }
        }
        pos = line_end;
    }

    if let Some((kind, _, open_start, content_start)) = active_ai {
        let (inner_start, inner_end) = ai_inner_bounds(src, content_start, src.len());
        out.push(Segment::AiBlock {
            kind,
            content: &src[content_start..],
            outer_start: open_start,
            outer_end: src.len(),
            inner_start,
            inner_end,
        });
    } else if md_start < src.len() {
        let rest = &src[md_start..];
        if !rest.is_empty() {
            out.push(Segment::Markdown { text: rest, base_offset: md_start });
        }
    }
    out
}

fn syntax_for_lang(lang: &str) -> Syntax {
    let l = lang.trim().to_ascii_lowercase();
    if l.is_empty() {
        return Syntax::Plain;
    }
    let ext = match l.as_str() {
        "rust" | "rs" => "rs",
        "python" | "python3" | "py" | "ipython" => "py",
        "javascript" | "js" | "node" => "js",
        "typescript" | "ts" => "ts",
        "jsx" => "jsx",
        "tsx" => "tsx",
        "c++" | "cpp" | "cxx" | "cc" => "cpp",
        "c" => "c",
        "c#" | "csharp" | "cs" => "cs",
        "java" => "java",
        "kotlin" | "kt" => "kt",
        "scala" => "scala",
        "go" | "golang" => "go",
        "swift" => "swift",
        "dart" => "dart",
        "ruby" | "rb" => "rb",
        "php" => "php",
        "perl" | "pl" => "pl",
        "lua" => "lua",
        "sql" | "mysql" | "postgres" | "postgresql" | "sqlite" => "sql",
        "bash" | "sh" | "shell" | "zsh" | "console" => "sh",
        "powershell" | "pwsh" | "ps1" => "ps1",
        "batch" | "bat" | "cmd" | "dos" => "bat",
        "vb" | "vbs" | "vba" => "vbs",
        "css" | "scss" | "less" => "css",
        "html" | "htm" | "xhtml" | "vue" | "svelte" => "html",
        "xml" | "svg" | "xaml" | "plist" => "xml",
        "json" | "jsonc" | "json5" => "json",
        "jsonl" | "ndjson" => "jsonl",
        "yaml" | "yml" => "yaml",
        "toml" | "ini" | "cfg" | "conf" | "env" | "properties" => "toml",
        "diff" | "patch" => "diff",
        other => other,
    };
    Syntax::for_extension(ext)
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

// ---------------------------------------------------------------------------------------------
// Parsing.

/// Markdown text into flow blocks, links, quotes and code in `pal`'s colours. `links` judges
/// picture links (and notes the servers it skips). AI `<think>` blocks are folded by default.
pub fn parse(text: &str, links: &Arc<Check>, pal: &Palette) -> Flowed {
    parse_with(text, links, pal, true)
}

/// Like [`parse`], allowing the caller to control whether AI `<think>` / `<UpdateVariable>`
/// blocks start collapsed (`md_filter_ai = true`) or expanded (`false`).
pub fn parse_with(text: &str, links: &Arc<Check>, pal: &Palette, md_filter_ai: bool) -> Flowed {
    parse_with_budget(text, links, pal, md_filter_ai, budget_for(false), false)
}

fn heading_span(src: &str, outer_s: usize, outer_e: usize, level: u8) -> SourceSpan {
    let slice = &src[outer_s..outer_e];
    let mut rel_e = slice.len();
    while rel_e > 0 && matches!(slice.as_bytes()[rel_e - 1], b'\n' | b'\r') {
        rel_e -= 1;
    }
    let trimmed_end = &slice[..rel_e];
    let mut rel_s = 0usize;
    while rel_s < trimmed_end.len() && trimmed_end.as_bytes()[rel_s] == b' ' {
        rel_s += 1;
    }
    if trimmed_end.as_bytes().get(rel_s) == Some(&b'#') {
        while rel_s < trimmed_end.len() && trimmed_end.as_bytes()[rel_s] == b'#' {
            rel_s += 1;
        }
        while rel_s < trimmed_end.len() && matches!(trimmed_end.as_bytes()[rel_s], b' ' | b'\t') {
            rel_s += 1;
        }
        let mut ce = rel_e;
        while ce > rel_s && matches!(slice.as_bytes()[ce - 1], b' ' | b'\t') {
            ce -= 1;
        }
        let mut hash_start = ce;
        while hash_start > rel_s && slice.as_bytes()[hash_start - 1] == b'#' {
            hash_start -= 1;
        }
        if hash_start < ce
            && (hash_start == rel_s || matches!(slice.as_bytes()[hash_start - 1], b' ' | b'\t'))
        {
            let mut sp = hash_start;
            while sp > rel_s && matches!(slice.as_bytes()[sp - 1], b' ' | b'\t') {
                sp -= 1;
            }
            rel_e = sp;
        }
    } else if let Some(nl) = trimmed_end.rfind('\n') {
        rel_s = 0;
        rel_e = nl;
        while rel_e > 0 && slice.as_bytes()[rel_e - 1] == b'\r' {
            rel_e -= 1;
        }
    }
    let inner_s = outer_s + rel_s.min(rel_e);
    let inner_e = outer_s + rel_e;
    SourceSpan {
        outer_start: outer_s,
        outer_end: outer_e,
        inner_start: inner_s,
        inner_end: inner_e,
        kind: EditBlockKind::Heading(level),
    }
}

fn code_fence_span(src: &str, outer_s: usize, outer_e: usize, lang: &str) -> Option<SourceSpan> {
    let slice = src.get(outer_s..outer_e)?;
    let first_nl = memchr::memchr(b'\n', slice.as_bytes())?;
    let inner_s = outer_s + first_nl + 1;
    if inner_s > outer_e {
        return None;
    }
    let open_line = slice[..first_nl].trim_end_matches('\r');
    let (fch, fcnt) = parse_fence_open(open_line)?;
    let body_and_close = &slice[first_nl + 1..];
    let mut trim_e = body_and_close.len();
    while trim_e > 0 && matches!(body_and_close.as_bytes()[trim_e - 1], b'\n' | b'\r') {
        trim_e -= 1;
    }
    let last_line_start = memchr::memrchr(b'\n', &body_and_close.as_bytes()[..trim_e]).map_or(0, |i| i + 1);
    let last_line = body_and_close[last_line_start..trim_e].trim_end_matches('\r');
    let inner_e = if is_fence_close(last_line, fch, fcnt) {
        inner_s + last_line_start
    } else {
        outer_e
    };
    Some(SourceSpan {
        outer_start: outer_s,
        outer_end: outer_e,
        inner_start: inner_s,
        inner_end: inner_e.max(inner_s),
        kind: EditBlockKind::CodeFence { lang: lang.to_string() },
    })
}

fn display_math_span(src: &str, abs_s: usize, abs_e: usize) -> Option<SourceSpan> {
    let slice = src.get(abs_s..abs_e)?;
    if slice.len() >= 4 && slice.starts_with("$$") && slice.ends_with("$$") {
        Some(SourceSpan {
            outer_start: abs_s,
            outer_end: abs_e,
            inner_start: abs_s + 2,
            inner_end: abs_e - 2,
            kind: EditBlockKind::MathBlock,
        })
    } else {
        None
    }
}

fn table_cell_span(src: &str, abs_s: usize, abs_e: usize) -> Option<SourceSpan> {
    let bytes = src.as_bytes();
    if abs_s > abs_e || abs_e > bytes.len() || !src.is_char_boundary(abs_s) || !src.is_char_boundary(abs_e) {
        return None;
    }
    if abs_s == abs_e {
        if bytes.get(abs_s.wrapping_sub(1)) != Some(&b'|') || bytes.get(abs_e) != Some(&b'|') {
            return None;
        }
        return Some(SourceSpan {
            outer_start: abs_s,
            outer_end: abs_e,
            inner_start: abs_s,
            inner_end: abs_e,
            kind: EditBlockKind::TableCell,
        });
    }
    let mut outer_e = abs_e;
    while outer_e > abs_s && matches!(bytes[outer_e - 1], b'\n' | b'\r') {
        outer_e -= 1;
    }
    let mut inner_s = abs_s;
    while inner_s < outer_e && matches!(bytes[inner_s], b' ' | b'\t') {
        inner_s += 1;
    }
    let mut inner_e = outer_e;
    while inner_e > inner_s && matches!(bytes[inner_e - 1], b' ' | b'\t') {
        inner_e -= 1;
    }
    if inner_s == inner_e {
        if outer_e - abs_s >= 2 {
            inner_s = abs_s + 1;
            inner_e = abs_s + 1;
        } else {
            inner_s = abs_s;
            inner_e = outer_e;
        }
    }
    Some(SourceSpan {
        outer_start: abs_s,
        outer_end: outer_e,
        inner_start: inner_s,
        inner_end: inner_e,
        kind: EditBlockKind::TableCell,
    })
}

fn line_start_of(src: &str, pos: usize) -> usize {
    let pos = pos.min(src.len());
    memchr::memrchr(b'\n', &src.as_bytes()[..pos]).map_or(0, |i| i + 1)
}

fn find_task_bracket(src: &str, abs_s: usize, abs_e: usize) -> Option<(usize, usize)> {
    let slice = src.get(abs_s..abs_e)?;
    let rel = slice.find('[')?;
    let s = abs_s + rel;
    let e = s + 3;
    let tok = src.get(s..e)?;
    (tok.starts_with('[') && tok.ends_with(']')).then_some((s, e))
}

fn extract_list_marker(src: &str, abs_s: usize, abs_e: usize) -> String {
    let Some(slice) = src.get(abs_s..abs_e) else {
        return "- ".to_string();
    };
    let line = slice.split('\n').next().unwrap_or("");
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i] == b' ' {
        i += 1;
    }
    let start = i;
    if i < b.len() && matches!(b[i], b'-' | b'*' | b'+') {
        i += 1;
    } else {
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i < b.len() && matches!(b[i], b'.' | b')') {
            i += 1;
        }
    }
    while i < b.len() && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    if i > start {
        line[start..i].to_string()
    } else {
        "- ".to_string()
    }
}

/// Like [`parse_with`], using an explicit character [`Budget`] and `show_all` flag.
pub fn parse_with_budget(
    text: &str,
    links: &Arc<Check>,
    pal: &Palette,
    md_filter_ai: bool,
    budget: Budget,
    show_all: bool,
) -> Flowed {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH;
    let mut b = Builder {
        src: text,
        base_offset: 0,
        checks: Some(links.clone()),
        pal: *pal,
        budget,
        out: vec![Container::default()],
        ..Builder::default()
    };
    for seg in split_ai_segments(text) {
        if b.budget.spent() {
            break;
        }
        match seg {
            Segment::Markdown { text: md, base_offset } => {
                b.base_offset = base_offset;
                for (ev, range) in Parser::new_ext(md, opts).into_offset_iter() {
                    if b.budget.spent() {
                        break;
                    }
                    b.event(ev, range);
                }
                b.flush();
            }
            Segment::DisplayMath { content: math, outer_start, outer_end, inner_start, inner_end } => {
                b.flush();
                let raw = b.budget.text(math.trim()).to_string();
                if !raw.is_empty() {
                    b.blocks().push(Block::Diagram(DiagramBlock {
                        kind: DiagramKind::Math,
                        title: "LaTeX 公式".to_string(),
                        raw,
                        show_source: false,
                        source_span: Some(SourceSpan {
                            outer_start,
                            outer_end,
                            inner_start,
                            inner_end,
                            kind: EditBlockKind::MathBlock,
                        }),
                    }));
                }
            }
            Segment::AiBlock { kind, content, outer_start, outer_end, inner_start, inner_end } => {
                b.flush();
                let trimmed = content.trim();
                let summary = match kind {
                    AiBlockKind::Think => {
                        let chars = trimmed.chars().count();
                        if chars > 0 { format!("思考过程（{chars} 字）") } else { "思考过程".to_string() }
                    }
                    AiBlockKind::UpdateVariable => {
                        let lines = trimmed.lines().count();
                        if lines > 0 { format!("状态变量更新（{lines} 行）") } else { "状态变量更新".to_string() }
                    }
                };
                let body = match kind {
                    AiBlockKind::Think => {
                        let base_tables = b.tables.len();
                        let prev_base = b.base_offset;
                        b.out.push(Container::default());
                        let think_out = b.out.len();
                        let prev = std::mem::replace(&mut b.in_think, true);
                        for (ev, range) in Parser::new_ext(trimmed, opts).into_offset_iter() {
                            if b.budget.spent() {
                                break;
                            }
                            b.event(ev, range);
                        }
                        b.unwind_to(think_out, base_tables);
                        b.in_think = prev;
                        b.base_offset = prev_base;
                        b.out.pop().map(|c| c.blocks).unwrap_or_default()
                    }
                    AiBlockKind::UpdateVariable => {
                        let style = RunStyle {
                            family: Some(Family::Mono),
                            size_pt: Some(CODE_PT),
                            color: Some(b.pal.muted),
                            ..RunStyle::default()
                        };
                        let mut inlines = Vec::new();
                        for (i, line) in trimmed.split('\n').enumerate() {
                            if b.budget.spent() {
                                break;
                            }
                            if i > 0 {
                                inlines.push(Inline::Break);
                            }
                            let line = b.budget.text(line.trim_end_matches('\r')).replace('\t', "    ");
                            if !line.is_empty() {
                                inlines.push(Inline::Text(line, style));
                            }
                        }
                        if inlines.is_empty() {
                            Vec::new()
                        } else {
                            vec![Block::Para(Para { inlines, mark: style, ..Para::default() })]
                        }
                    }
                };
                b.blocks().push(Block::ThinkBox {
                    summary,
                    body,
                    expanded: !md_filter_ai,
                    source_span: Some(SourceSpan {
                        outer_start,
                        outer_end,
                        inner_start,
                        inner_end,
                        kind: EditBlockKind::AiBlock,
                    }),
                });
            }
        }
    }
    b.unwind_to(1, 0);
    let blocks = b.out.into_iter().next().map(|c| c.blocks).unwrap_or_default();
    let used = b.budget.used();
    let mut flowed = b.budget.finish_in(blocks, pal);
    if flowed.capped && !show_all {
        let more = text.chars().count().saturating_sub(used) as u64;
        flowed.offer = Some(budget::cost(used, Some(more), budget::CHAR_BYTES));
    }
    flowed
}

/// A list being built: ordered lists count from their start.
struct List {
    next: Option<u64>,
}

/// Metadata for an open Markdown list item so its first paragraph carries its marker and outer span.
struct ItemMeta {
    outer_start: usize,
    marker: String,
    task: Option<bool>,
    first_para: bool,
}

/// Blocks being collected: the document, a table cell, or an AI think container.
#[derive(Default)]
struct Container {
    blocks: Vec<Block>,
}

struct TableBuild {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Cell>>,
    head: bool,
    in_cell: bool,
    cell_range: Option<(usize, usize)>,
}

#[derive(Default)]
struct Builder<'a> {
    /// Full normalized Markdown source (for byte-exact `SourceSpan` slicing).
    src: &'a str,
    /// Byte offset of the current `Segment::Markdown` inside `src`.
    base_offset: usize,
    /// Judges picture links.
    checks: Option<Arc<Check>>,
    pal: Palette,
    budget: Budget,
    out: Vec<Container>,
    /// The paragraph being filled.
    cur: Option<Para>,
    lists: Vec<List>,
    item_stack: Vec<ItemMeta>,
    quote: i32,
    /// A list item's label, waiting for the item's first paragraph.
    label: Option<String>,
    /// Pending task-list checkbox byte span `(start, end, checked)` for the next paragraph.
    pending_task_span: Option<(usize, usize, bool)>,
    /// Active `Tag::Paragraph` absolute byte span.
    para_range: Option<(usize, usize)>,
    /// Accumulated inline event byte span for the open paragraph (tight list items & split paras).
    cur_inline_span: Option<(usize, usize)>,
    /// Item paragraphs in a tight list sit closer together.
    tight: bool,
    bold: u32,
    italic: u32,
    strike: u32,
    /// Active nested link stack; `Some(url)` for clickable `http://` / `https://` links.
    link_urls: Vec<Option<String>>,
    heading: Option<HeadingLevel>,
    heading_range: Option<(usize, usize)>,
    /// Inside a picture: its text is the description, kept here.
    image: Option<(String, String)>,
    /// Inside a code block: `(lang, raw_content, abs_range, fenced)`.
    code: Option<(String, String, Option<(usize, usize)>, bool)>,
    tables: Vec<TableBuild>,
    /// Alignment of the cell being filled.
    cell_align: Align,
    /// True while parsing inside a `<think>` block (skips outline and inner span recording).
    in_think: bool,
}

impl Builder<'_> {
    fn abs_range(&self, r: std::ops::Range<usize>) -> (usize, usize) {
        (self.base_offset + r.start, self.base_offset + r.end)
    }

    fn record_inline_range(&mut self, r: &std::ops::Range<usize>) {
        if self.in_think || r.start > r.end {
            return;
        }
        let (s, e) = self.abs_range(r.clone());
        self.cur_inline_span = Some(match self.cur_inline_span {
            Some((cs, ce)) => (cs.min(s), ce.max(e)),
            None => (s, e),
        });
    }

    fn blocks(&mut self) -> &mut Vec<Block> {
        if self.out.is_empty() {
            self.out.push(Container::default());
        }
        &mut self.out.last_mut().expect("pushed").blocks
    }

    fn run(&self) -> RunStyle {
        let mut r = RunStyle { size_pt: Some(BODY_PT), ..RunStyle::default() };
        if let Some(h) = self.heading {
            r.bold = Some(true);
            r.size_pt = Some(match h {
                HeadingLevel::H1 => 20.0,
                HeadingLevel::H2 => 16.0,
                HeadingLevel::H3 => 13.5,
                HeadingLevel::H4 => 12.0,
                HeadingLevel::H5 => 11.0,
                HeadingLevel::H6 => 10.0,
            });
            if h == HeadingLevel::H6 {
                r.color = Some(self.pal.muted);
            }
        }
        if self.bold > 0 || self.tables.last().is_some_and(|t| t.head) {
            r.bold = Some(true);
        }
        if self.italic > 0 {
            r.italic = Some(true);
        }
        if self.strike > 0 {
            r.strike = Some(true);
            r.color = Some(self.pal.muted);
        } else if self.quote > 0 {
            r.color = Some(self.pal.muted);
        }
        if !self.link_urls.is_empty() {
            r.color = Some(self.pal.link);
            r.underline = Some(true);
        }
        r
    }

    /// The paragraph to add inline content to, opened if there is none (a tight list item's
    /// text comes without a paragraph).
    fn para(&mut self) -> &mut Para {
        if self.cur.is_none() {
            let depth = if self.quote > 0 {
                self.lists.len() as i32 + (self.quote - 1)
            } else {
                self.lists.len() as i32
            };
            let after = if self.heading.is_some() {
                120
            } else if self.tight && !self.lists.is_empty() {
                40
            } else if self.quote > 0 {
                120
            } else {
                160
            };
            let mut p = Para {
                indent: depth * STEP,
                after,
                before: if self.heading.is_some() { 240 } else { 0 },
                mark: self.run(),
                align: self.cell_align,
                quote_bar: (self.quote > 0).then_some(if self.pal.dark { self.pal.freeze } else { self.pal.accent }),
                bg: (self.quote > 0).then_some(self.pal.panel),
                task_span: self.pending_task_span.take(),
                ..Para::default()
            };
            if let Some(label) = self.label.take() {
                p.hanging = STEP;
                p.label = Some((label, RunStyle { size_pt: Some(BODY_PT), ..RunStyle::default() }));
            }
            self.cur = Some(p);
        }
        self.cur.as_mut().expect("set above")
    }

    fn text(&mut self, s: &str, style: RunStyle) {
        let s = self.budget.text(s);
        if s.is_empty() {
            return;
        }
        let cur_url = self.link_urls.iter().rev().flatten().next().cloned();
        let p = self.para();
        let same_url = p
            .inlines
            .len()
            .checked_sub(1)
            .and_then(|idx| p.links.last().filter(|(i, _)| *i == idx).map(|(_, u)| u.as_str()))
            == cur_url.as_deref();
        match p.inlines.last_mut() {
            Some(Inline::Text(t, st)) if *st == style && same_url => t.push_str(s),
            _ => {
                let idx = p.inlines.len();
                p.inlines.push(Inline::Text(s.to_string(), style));
                if let Some(url) = cur_url {
                    p.links.push((idx, url));
                }
            }
        }
    }

    fn flush(&mut self) {
        self.flush_inner(true);
    }

    fn flush_partial(&mut self) {
        self.flush_inner(false);
    }

    fn flush_inner(&mut self, use_para_range: bool) {
        let para_range = self.para_range.take();
        let inline_span = self.cur_inline_span.take();
        if let Some(mut p) = self.cur.take() {
            let in_table_cell = self.tables.last().is_some_and(|t| t.in_cell);
            if !self.in_think && !in_table_cell && p.source_span.is_none() {
                let span_bounds = if use_para_range {
                    para_range.or(inline_span)
                } else {
                    inline_span
                };
                if let Some((is, mut ie)) = span_bounds {
                    if is <= ie
                        && ie <= self.src.len()
                        && self.src.is_char_boundary(is)
                        && self.src.is_char_boundary(ie)
                    {
                        while ie > is && matches!(self.src.as_bytes()[ie - 1], b'\n' | b'\r') {
                            ie -= 1;
                        }
                        let (outer_s, inner_s, outer_e, kind) =
                            if self.item_stack.last().is_some_and(|it| it.first_para) {
                                let item = self.item_stack.last_mut().expect("checked");
                                item.first_para = false;
                                let s = item.outer_start.min(is);
                                let s = if self.src.is_char_boundary(s) { s } else { is };
                                (
                                    s,
                                    s,
                                    ie,
                                    EditBlockKind::ListItem { marker: item.marker.clone(), task: item.task },
                                )
                            } else if self.quote > 0 {
                                let qs = line_start_of(self.src, is).min(is);
                                let s = if self.src.is_char_boundary(qs) { qs } else { is };
                                (s, s, ie, EditBlockKind::Quote)
                            } else {
                                (is, is, ie, EditBlockKind::Paragraph)
                            };
                        p.source_span = Some(SourceSpan {
                            outer_start: outer_s,
                            outer_end: outer_e,
                            inner_start: inner_s,
                            inner_end: ie,
                            kind,
                        });
                    }
                }
            }
            self.blocks().push(Block::Para(p));
        }
    }

    /// Cleanly closes any open heading, paragraph, fenced code block, table cell, table,
    /// or nested container down to `(target_out_len, target_tables_len)` so mid-container
    /// budget truncation never drops the root document.
    fn unwind_to(&mut self, target_out_len: usize, target_tables_len: usize) {
        if let Some(level) = self.heading {
            self.end(TagEnd::Heading(level), 0..0);
        }
        self.flush();
        if self.code.is_some() {
            self.end_code();
        }
        self.image = None;
        while self.tables.len() > target_tables_len {
            if self.tables.last().is_some_and(|t| t.in_cell) {
                self.end(TagEnd::TableCell, 0..0);
            }
            if self.tables.last().is_some_and(|t| t.head) {
                self.end(TagEnd::TableHead, 0..0);
            }
            self.end(TagEnd::Table, 0..0);
        }
        while self.out.len() > target_out_len {
            if let Some(c) = self.out.pop() {
                self.blocks().extend(c.blocks);
            }
        }
        if target_out_len == 1 && target_tables_len == 0 {
            self.item_stack.clear();
            self.pending_task_span = None;
            self.para_range = None;
            self.cur_inline_span = None;
            self.heading_range = None;
        }
    }

    fn event(&mut self, ev: Event, range: std::ops::Range<usize>) {
        if let Some((_, alt)) = self.image.as_mut() {
            match ev {
                Event::End(TagEnd::Image) => {
                    self.record_inline_range(&range);
                    self.end_image();
                }
                Event::Text(t) | Event::Code(t) | Event::InlineMath(t) | Event::DisplayMath(t) => alt.push_str(&t),
                _ => {}
            }
            return;
        }
        if let Some((_, code, _, _)) = self.code.as_mut() {
            match ev {
                Event::End(TagEnd::CodeBlock) => self.end_code(),
                Event::Text(t) => code.push_str(&t),
                _ => {}
            }
            return;
        }
        match ev {
            Event::Start(tag) => self.start(tag, range),
            Event::End(tag) => self.end(tag, range),
            Event::Text(t) => {
                self.record_inline_range(&range);
                self.text(&t, self.run());
            }
            Event::Code(t) => {
                self.record_inline_range(&range);
                let style = RunStyle {
                    family: Some(Family::Mono),
                    size_pt: Some(CODE_PT),
                    color: Some(self.pal.code),
                    bg: Some(self.pal.code_bg),
                    ..self.run()
                };
                self.text(&t, style);
            }
            Event::InlineMath(t) => {
                self.record_inline_range(&range);
                let formatted = math_render::format_inline_latex(&t);
                if !formatted.is_empty() {
                    let ui = flow::ui_for(&self.pal);
                    let tint = mix(self.pal.paper, ui.accent, if self.pal.dark { 0.14 } else { 0.06 });
                    let style = RunStyle {
                        family: Some(Family::Serif),
                        italic: Some(true),
                        bg: Some(tint),
                        ..self.run()
                    };
                    self.text(&formatted, style);
                }
            }
            Event::DisplayMath(t) => {
                if self.heading.is_some() {
                    self.record_inline_range(&range);
                    let formatted = math_render::format_inline_latex(&t);
                    if !formatted.is_empty() {
                        let style = RunStyle { family: Some(Family::Serif), italic: Some(true), ..self.run() };
                        self.text(&formatted, style);
                    }
                } else {
                    let raw = self.budget.text(t.trim()).to_string();
                    if !raw.is_empty() {
                        self.flush_partial();
                        let source_span = (!self.in_think).then(|| {
                            let (s, e) = self.abs_range(range);
                            display_math_span(self.src, s, e)
                        }).flatten();
                        self.blocks().push(Block::Diagram(DiagramBlock {
                            kind: DiagramKind::Math,
                            title: "LaTeX 公式".to_string(),
                            raw,
                            show_source: false,
                            source_span,
                        }));
                    }
                }
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                self.record_inline_range(&range);
                self.html(&h);
            }
            Event::FootnoteReference(r) => {
                self.record_inline_range(&range);
                self.text(&format!("[{r}]"), self.run());
            }
            Event::SoftBreak => {
                self.record_inline_range(&range);
                self.text(" ", self.run());
            }
            Event::HardBreak => {
                self.record_inline_range(&range);
                self.para().inlines.push(Inline::Break);
            }
            Event::Rule => {
                self.flush();
                self.blocks().push(Block::Rule);
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "\u{2611}" } else { "\u{2610}" };
                let task_span = (!self.in_think)
                    .then(|| {
                        let (s, e) = self.abs_range(range);
                        find_task_bracket(self.src, s, e).map(|(bs, be)| (bs, be, done))
                    })
                    .flatten();
                if let Some(item) = self.item_stack.last_mut() {
                    item.task = Some(done);
                }
                match self.cur.as_mut() {
                    Some(p) => {
                        match p.label.as_mut() {
                            Some((l, _)) => *l = mark.to_string(),
                            None => {
                                p.hanging = STEP;
                                p.label = Some((mark.to_string(), RunStyle { size_pt: Some(BODY_PT), ..RunStyle::default() }));
                            }
                        }
                        if task_span.is_some() {
                            p.task_span = task_span;
                        }
                    }
                    None => {
                        self.label = Some(mark.to_string());
                        self.pending_task_span = task_span;
                    }
                }
            }
        }
    }

    fn start(&mut self, tag: Tag, range: std::ops::Range<usize>) {
        match tag {
            Tag::Paragraph => {
                self.flush();
                if !self.in_think {
                    self.para_range = Some(self.abs_range(range));
                }
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.heading = Some(level);
                if !self.in_think {
                    self.heading_range = Some(self.abs_range(range));
                }
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let (lang, fenced) = match kind {
                    CodeBlockKind::Fenced(info) => (
                        info.split(|c: char| c.is_whitespace() || c == ',' || c == '{')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        true,
                    ),
                    CodeBlockKind::Indented => (String::new(), false),
                };
                let abs = (!self.in_think).then(|| self.abs_range(range));
                self.code = Some((lang, String::new(), abs, fenced));
            }
            Tag::HtmlBlock => self.flush(),
            Tag::List(start) => {
                self.flush_partial();
                self.lists.push(List { next: start });
            }
            Tag::Item => {
                self.flush();
                let label = match self.lists.last_mut() {
                    Some(List { next: Some(n) }) => {
                        let l = format!("{n}.");
                        *n += 1;
                        l
                    }
                    _ => labels::depth_bullet(self.lists.len()).to_string(),
                };
                self.label = Some(label);
                self.tight = true;
                let (abs_s, abs_e) = self.abs_range(range);
                let marker = if self.in_think {
                    "- ".to_string()
                } else {
                    extract_list_marker(self.src, abs_s, abs_e)
                };
                self.item_stack.push(ItemMeta {
                    outer_start: abs_s,
                    marker,
                    task: None,
                    first_para: true,
                });
            }
            Tag::Table(aligns) => {
                self.flush();
                self.tables.push(TableBuild {
                    aligns,
                    rows: Vec::new(),
                    head: false,
                    in_cell: false,
                    cell_range: None,
                });
            }
            Tag::TableHead => {
                if let Some(t) = self.tables.last_mut() {
                    t.head = true;
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableRow => {
                if let Some(t) = self.tables.last_mut() {
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableCell => {
                let cell_abs = (!self.in_think).then(|| self.abs_range(range));
                if let Some(t) = self.tables.last_mut() {
                    let col = t.rows.last().map_or(0, Vec::len);
                    self.cell_align = match t.aligns.get(col) {
                        Some(Alignment::Center) => Align::Center,
                        Some(Alignment::Right) => Align::Right,
                        _ => Align::Left,
                    };
                    t.in_cell = true;
                    t.cell_range = cell_abs;
                    self.out.push(Container::default());
                }
            }
            Tag::Emphasis => {
                self.record_inline_range(&range);
                self.italic += 1;
            }
            Tag::Strong => {
                self.record_inline_range(&range);
                self.bold += 1;
            }
            Tag::Strikethrough => {
                self.record_inline_range(&range);
                self.strike += 1;
            }
            Tag::Link { dest_url, .. } => {
                self.record_inline_range(&range);
                self.link_urls.push(external_http_url(&dest_url));
            }
            Tag::Image { dest_url, .. } => {
                self.record_inline_range(&range);
                self.image = Some((dest_url.to_string(), String::new()));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd, range: std::ops::Range<usize>) {
        match tag {
            TagEnd::Paragraph => {
                // A paragraph in a list item means a loose list: full spacing.
                if let Some(p) = self.cur.as_mut().filter(|_| !self.lists.is_empty()) {
                    p.after = 160;
                }
                self.flush();
            }
            TagEnd::Heading(level) => {
                if let Some(mut p) = self.cur.take() {
                    let title: String = p
                        .inlines
                        .iter()
                        .filter_map(|inl| match inl {
                            Inline::Text(t, _) => Some(t.as_str()),
                            _ => None,
                        })
                        .collect::<String>()
                        .trim()
                        .to_string();
                    if !self.in_think && !title.is_empty() {
                        p.heading = Some((heading_level_num(level), title));
                    }
                    if level == HeadingLevel::H1 {
                        p.rule_below = Some(self.pal.rule);
                    }
                    if !self.in_think {
                        if let Some((os, oe)) = self.heading_range.take() {
                            if os <= oe && oe <= self.src.len() && self.src.is_char_boundary(os) && self.src.is_char_boundary(oe) {
                                p.source_span = Some(heading_span(self.src, os, oe, heading_level_num(level)));
                            }
                        }
                    }
                    self.blocks().push(Block::Para(p));
                } else {
                    self.heading_range = None;
                }
                self.heading = None;
                self.para_range = None;
                self.cur_inline_span = None;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote -= 1;
            }
            TagEnd::HtmlBlock => self.flush(),
            TagEnd::Item => {
                self.flush();
                self.item_stack.pop();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.tight = false;
                    // A whole list's space after, below its last (tight) item.
                    if let Some(Block::Para(p)) = self.blocks().last_mut() {
                        p.after = p.after.max(160);
                    }
                }
            }
            TagEnd::TableCell => {
                self.flush();
                let end_abs = (!self.in_think && !(range.start == 0 && range.end == 0))
                    .then(|| self.abs_range(range));
                let align = self.cell_align;
                let cell_run = self.run();
                if let Some(t) = self.tables.last_mut() {
                    if t.in_cell {
                        t.in_cell = false;
                        let cell_abs = t.cell_range.take().or(end_abs);
                        let mut blocks = self.out.pop().unwrap_or_default().blocks;
                        self.cell_align = Align::Left;
                        let cell_span = if !self.in_think && self.quote == 0 {
                            cell_abs.and_then(|(s, e)| table_cell_span(self.src, s, e))
                        } else {
                            None
                        };
                        if let Some(span) = cell_span {
                            if let Some(Block::Para(p)) = blocks.first_mut() {
                                p.source_span = Some(span);
                            } else if blocks.is_empty() {
                                blocks.push(Block::Para(Para {
                                    align,
                                    mark: cell_run,
                                    source_span: Some(span),
                                    ..Para::default()
                                }));
                            }
                        }
                        if let Some(row) = t.rows.last_mut() {
                            row.push(Cell { span: 1, shade: None, blocks });
                        }
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = self.tables.last_mut() {
                    t.head = false;
                    if let Some(head) = t.rows.last_mut() {
                        for c in head.iter_mut() {
                            c.shade = Some(self.pal.code_bg);
                        }
                    }
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.tables.pop() {
                    let rows: Vec<Vec<Cell>> = t.rows.into_iter().filter(|r| !r.is_empty()).collect();
                    if !rows.is_empty() {
                        self.blocks().push(Block::Table(Table { grid: Vec::new(), rows, borders: false, three_line: true }));
                    }
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => {
                self.link_urls.pop();
            }
            _ => {}
        }
    }

    /// A code block: syntax-coloured card with header language tag and copy button.
    fn end_code(&mut self) {
        let (lang, code, code_range, fenced) = self.code.take().unwrap_or_default();
        let source_span = if fenced && !self.in_think && self.quote == 0 {
            code_range.and_then(|(s, e)| code_fence_span(self.src, s, e, &lang))
        } else {
            None
        };
        let raw = code.trim_end_matches('\n').to_string();
        if lang.eq_ignore_ascii_case("mermaid") && !raw.trim().is_empty() {
            let raw = self.budget.text(&raw).to_string();
            let title = mermaid_render::detect_title(&raw).to_string();
            self.blocks().push(Block::Diagram(DiagramBlock {
                kind: DiagramKind::Mermaid,
                title,
                raw,
                show_source: false,
                source_span,
            }));
            return;
        }
        if lang.eq_ignore_ascii_case("math") && !raw.trim().is_empty() {
            let raw = self.budget.text(&raw).to_string();
            self.blocks().push(Block::Diagram(DiagramBlock {
                kind: DiagramKind::Math,
                title: "LaTeX 公式".to_string(),
                raw,
                show_source: false,
                source_span,
            }));
            return;
        }
        let syntax = syntax_for_lang(&lang);
        let mut lines = Vec::new();
        let mut state = syntax::State::Text;
        for raw_line in raw.split('\n') {
            if self.budget.spent() {
                break;
            }
            let line = self.budget.text(raw_line.trim_end_matches('\r')).replace('\t', "    ");
            let mut segs = Vec::new();
            let mut at = 0;
            for (r, c) in syntax::spans(syntax, &line, &mut state) {
                if r.start > at {
                    segs.push((line[at..r.start].to_string(), self.pal.text));
                }
                let c = if self.pal.dark { syntax::dark(syntax, c) } else { c };
                segs.push((line[r.clone()].to_string(), c));
                at = r.end;
            }
            if at < line.len() {
                segs.push((line[at..].to_string(), self.pal.text));
            }
            lines.push(segs);
        }
        let ui = flow::ui_for(&self.pal);
        self.blocks().push(Block::CodeBox {
            lang,
            raw,
            lines,
            bg: ui.code_bg,
            border: ui.border_strong,
            header_bg: ui.surface,
            muted: ui.text_muted,
            source_span,
        });
    }

    fn end_image(&mut self) {
        let Some((url, alt)) = self.image.take() else { return };
        let target = self.checks.as_ref().map_or(Target::Never, |l| l.resolve(&url));
        let shown = if alt.is_empty() { "picture".to_string() } else { alt };
        let note = match target {
            Target::Open(path) => {
                let (w, h) = self.checks.as_ref().and_then(|l| picture_size(l, &path)).unwrap_or(DEFAULT_BOX);
                self.para().inlines.push(Inline::Picture { key: Some(path.to_string_lossy().into_owned()), w, h });
                return;
            }
            Target::Skipped(server) => format!("[{shown} on {server}, not loaded]"),
            Target::Never => format!("[{shown}]"),
        };
        let style = RunStyle { italic: Some(true), color: Some(self.pal.muted), ..self.run() };
        self.text(&note, style);
    }

    /// Raw HTML: its text without the tags; `<br>` breaks the line.
    fn html(&mut self, h: &str) {
        let mut rest = h;
        while let Some(lt) = rest.find('<') {
            self.html_text(&rest[..lt]);
            let Some(gt) = rest[lt..].find('>') else {
                rest = "";
                break;
            };
            let tag = rest[lt + 1..lt + gt].trim().to_ascii_lowercase();
            if tag.starts_with("br") {
                self.para().inlines.push(Inline::Break);
            }
            rest = &rest[lt + gt + 1..];
        }
        self.html_text(rest);
    }

    fn html_text(&mut self, s: &str) {
        let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return;
        }
        let lead = if s.starts_with(char::is_whitespace) && self.cur.is_some() { " " } else { "" };
        let tail = if s.ends_with(char::is_whitespace) { " " } else { "" };
        self.text(&format!("{lead}{collapsed}{tail}"), self.run());
    }
}

/// Keeps only `http://` and `https://` links for safe external browser opening.
fn external_http_url(raw: &str) -> Option<String> {
    let url = raw.trim();
    let is_http = url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    (is_http && url.len() > 8).then(|| url.to_string())
}

/// A picture's size in pixels from its header (PNG, GIF, JPEG, BMP, WebP), without decoding.
fn picture_size(links: &Check, path: &Path) -> Option<(i32, i32)> {
    use std::io::Read;
    let mut head = Vec::new();
    links.open_picture(path).ok()?.take(256 * 1024).read_to_end(&mut head).ok()?;
    let (w, h) = crate::documents::codec::picture::header_size(&head)?;
    Some((w.clamp(1, 20_000) as i32, h.clamp(1, 20_000) as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{
        flow::NoPictures,
        linked::Trusted,
        FixedMeasure, Host, Item, Viewport,
    };

    fn dummy_check() -> Arc<Check> {
        Arc::new(Check::new(Path::new("/nowhere"), Trusted::default()))
    }

    fn doc_from(md: &str, filter_ai: bool) -> FlowDocument<NoPictures> {
        let pal = Palette::LIGHT;
        let flowed = parse_with(md, &dummy_check(), &pal, filter_ai);
        FlowDocument::new("markdown", flowed, NoPictures, Host::INLINE)
            .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT)
            .with_md_filter_ai(filter_ai)
    }

    #[test]
    fn think_outside_fence_collapses_while_inside_fence_stays_literal() {
        let md = "\
# 示例

<think>
这里是内部推理内容
</think>

```xml
<think>
这段在代码块里必须原样保留
</think>
```

~~~html
<UpdateVariable>hp = 100</UpdateVariable>
~~~

行内反引号 `<think>` 也不应拆分。
";
        let flowed = parse_with(md, &dummy_check(), &Palette::LIGHT, true);
        let think_boxes: Vec<_> = flowed
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ThinkBox { summary, body, expanded, .. } => Some((summary.as_str(), body.len(), *expanded)),
                _ => None,
            })
            .collect();
        assert_eq!(think_boxes.len(), 1, "only top-level <think> outside fences becomes ThinkBox");
        assert!(think_boxes[0].0.contains("思考过程"));
        assert_eq!(think_boxes[0].1, 1);
        assert!(!think_boxes[0].2, "collapsed by default when md_filter_ai is true");

        let code_boxes: Vec<_> = flowed
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::CodeBox { lang, raw, .. } => Some((lang.as_str(), raw.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(code_boxes.len(), 2);
        assert_eq!(code_boxes[0].0, "xml");
        assert!(code_boxes[0].1.contains("<think>") && code_boxes[0].1.contains("原样保留"));
        assert_eq!(code_boxes[1].0, "html");
        assert!(code_boxes[1].1.contains("<UpdateVariable>"));
    }

    #[test]
    fn outline_extraction_returns_headings_in_order() {
        let md = "\
# 第一章 概述

正文段落

## 1.1 背景介绍

### 1.1.1 技术细节

<think>
# 推理草稿标题不应进入大纲
</think>

## 1.2 总结
";
        let mut doc = doc_from(md, true);
        // Before first view, fallback scan still finds all headings in order.
        let pre = doc.outline();
        let pre_pairs: Vec<(u8, &str)> = pre.iter().map(|o| (o.level, o.title.as_str())).collect();
        assert_eq!(
            pre_pairs,
            vec![(1, "第一章 概述"), (2, "1.1 背景介绍"), (3, "1.1.1 技术细节"), (2, "1.2 总结")]
        );

        // After view, laid-out target_y coordinates strictly increase.
        let vp = Viewport::new(1000, 1200);
        let _ = doc.view(&vp, &FixedMeasure);
        let post = doc.outline();
        let post_pairs: Vec<(u8, &str)> = post.iter().map(|o| (o.level, o.title.as_str())).collect();
        assert_eq!(post_pairs, pre_pairs);
        for w in post.windows(2) {
            assert!(w[1].target_y > w[0].target_y, "headings must have increasing target_y: {post:?}");
        }
    }

    #[test]
    fn strikethrough_inline_code_and_rust_syntax_highlight() {
        let md = "~~已删除~~ 与 `inline_fn()`\n\n```rust\nfn main() {\n    let x = 42;\n}\n```\n";
        let pal = Palette::LIGHT;
        let flowed = parse_with(md, &dummy_check(), &pal, true);

        // Check RunStyle::strike and RunStyle::bg on the first paragraph.
        let Block::Para(p) = &flowed.blocks[0] else { panic!("expected paragraph") };
        let strike_run = p.inlines.iter().find_map(|i| match i {
            Inline::Text(t, s) if t.contains("已删除") => Some(*s),
            _ => None,
        });
        assert_eq!(strike_run.and_then(|s| s.strike), Some(true));
        let code_run = p.inlines.iter().find_map(|i| match i {
            Inline::Text(t, s) if t == "inline_fn()" => Some(*s),
            _ => None,
        });
        assert_eq!(code_run.and_then(|s| s.bg), Some(pal.code_bg));

        // Check fenced Rust code block produces colored tokens.
        let code_box = flowed.blocks.iter().find_map(|b| match b {
            Block::CodeBox { lang, lines, .. } => Some((lang.as_str(), lines)),
            _ => None,
        });
        let (lang, lines) = code_box.expect("expected CodeBox");
        assert_eq!(lang, "rust");
        let has_keyword_color = lines.iter().flatten().any(|(tok, col)| tok == "fn" && *col == syntax::LITERAL);
        let has_number_color = lines.iter().flatten().any(|(tok, col)| tok == "42" && *col == syntax::NUMBER);
        assert!(has_keyword_color, "expected colored `fn` keyword in {lines:?}");
        assert!(has_number_color, "expected colored `42` number in {lines:?}");

        // Check rendered frame carries TextStyle::strike and inline code pill fill.
        let mut doc = doc_from(md, true);
        let f = doc.view(&Viewport::new(900, 800), &FixedMeasure);
        let struck = f.items.iter().any(|i| matches!(i, Item::Text { text, style, .. } if text.contains("已删除") && style.strike));
        assert!(struck, "rendered text must have strike=true");
        assert!(f.texts().contains(&"复制"), "code card renders copy button");
    }

    #[test]
    fn clicking_think_box_toggles_expanded_state() {
        let md = "# 问答\n\n<think>\n隐藏的深度推理文本\n</think>\n\n最终结论。\n";
        let mut doc = doc_from(md, true);
        let vp = Viewport::new(900, 800);

        // Initially collapsed: summary is shown, body text is hidden.
        let f1 = doc.view(&vp, &FixedMeasure);
        let texts1 = f1.texts().join(" ");
        assert!(texts1.contains("思考过程"), "{texts1}");
        assert!(!texts1.contains("隐藏的深度推理文本"), "body must be hidden when collapsed: {texts1}");

        // Locate header text rect and click it.
        let header_rect = f1
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text.contains("思考过程") => Some(*rect),
                _ => None,
            })
            .expect("think box header text");
        let (cx, cy) = (header_rect.x + header_rect.w / 2, header_rect.y + header_rect.h / 2);
        assert!(doc.clickable_at(&vp, &FixedMeasure, cx, cy));
        assert!(doc.click(&vp, &FixedMeasure, cx, cy).is_some());

        // Now expanded: body text is rendered.
        let f2 = doc.view(&vp, &FixedMeasure);
        assert!(f2.texts().join(" ").contains("隐藏的深度推理文本"), "body must show after click");

        // Clicking again collapses it back.
        assert!(doc.click(&vp, &FixedMeasure, cx, cy).is_some());
        let f3 = doc.view(&vp, &FixedMeasure);
        assert!(!f3.texts().join(" ").contains("隐藏的深度推理文本"), "body must hide after second click");

        // Toggling md_filter_ai from toolbar controls all ThinkBoxes.
        assert_eq!(doc.md_filter_ai(), Some(true));
        assert!(doc.set_md_filter_ai(false));
        assert_eq!(doc.md_filter_ai(), Some(false));
        let f4 = doc.view(&vp, &FixedMeasure);
        assert!(f4.texts().join(" ").contains("隐藏的深度推理文本"), "md_filter_ai=false expands all");
    }

    #[test]
    fn truncation_inside_table_cell_preserves_entire_root_document_and_outline() {
        let md = "\
# 第一章 总览

这是第一章正文内容，必须在表格截断时完整保留。

## 1.1 核心能力

配置说明段落同样绝不能丢失。

## 1.2 性能压测表

| 项目 | 状态 |
|---|---|
| 启动耗时 | 正常 |
| 关窗 2 以及非常非常长的一段超过预算限制的单元格尾部文本内容 | 待测 |
| 后续行 | 不应出现 |
";
        // Budget spends right in the middle of the "关窗 2 ..." table cell.
        let prefix_chars = "第一章 总览这是第一章正文内容，必须在表格截断时完整保留。1.1 核心能力配置说明段落同样绝不能丢失。1.2 性能压测表项目状态启动耗时正常关窗 2"
            .chars()
            .count();
        let flowed = parse_with_budget(md, &dummy_check(), &Palette::LIGHT, true, Budget::new(prefix_chars), false);
        assert!(flowed.capped, "budget should be spent inside the table cell");
        assert!(flowed.offer.is_some(), "capped markdown without show_all must offer Show all");

        let mut doc = FlowDocument::new("markdown", flowed, NoPictures, Host::INLINE)
            .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT)
            .with_md_filter_ai(true);
        let outline: Vec<(u8, String)> = doc.outline().into_iter().map(|o| (o.level, o.title)).collect();
        assert_eq!(
            outline,
            vec![
                (1, "第一章 总览".to_string()),
                (2, "1.1 核心能力".to_string()),
                (2, "1.2 性能压测表".to_string()),
            ],
            "all prior headings must remain intact in the root container"
        );

        let f = doc.view(&Viewport::new(900, 2000), &FixedMeasure);
        let joined = f.texts().join(" ");
        for expected in [
            "第一章 总览",
            "这是第一章正文内容",
            "1.1 核心能力",
            "配置说明段落同样绝不能丢失",
            "1.2 性能压测表",
            "启动耗时",
            "关窗 2",
            "仅显示文档前部内容",
        ] {
            assert!(joined.contains(expected), "missing {expected:?} in {joined:?}");
        }
        assert!(!joined.contains("后续行"), "rows after budget exhaustion must not appear");
    }

    #[test]
    fn truncation_inside_think_table_preserves_root_and_closes_containers() {
        let md = "\
# 顶层标题

顶层正文必须保留。

<think>
| 键 | 值 |
|---|---|
| 项一 | 很长很长的思考表格单元格内容超过字符预算 |
</think>

尾部段落
";
        let cap = "顶层标题顶层正文必须保留。键值项一很长".chars().count();
        let flowed = parse_with_budget(md, &dummy_check(), &Palette::LIGHT, false, Budget::new(cap), false);
        assert!(flowed.capped);
        assert!(flowed.offer.is_some());

        let mut doc = FlowDocument::new("markdown", flowed, NoPictures, Host::INLINE)
            .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT)
            .with_md_filter_ai(false);
        let f = doc.view(&Viewport::new(900, 2000), &FixedMeasure);
        let joined = f.texts().join(" ");
        assert!(joined.contains("顶层标题"), "{joined}");
        assert!(joined.contains("顶层正文必须保留"), "{joined}");
        assert!(joined.contains("思考过程"), "{joined}");
        assert!(joined.contains("项一"), "{joined}");
        assert!(joined.contains("仅显示文档前部内容"), "{joined}");
        assert!(!joined.contains("尾部段落"), "{joined}");
    }

    #[test]
    fn show_all_flag_controls_markdown_budget_and_offer() {
        let md = "# 标题\n\n".to_string() + &"abcd".repeat(50);
        let capped = parse_with_budget(&md, &dummy_check(), &Palette::LIGHT, true, Budget::new(20), false);
        assert!(capped.capped);
        assert!(capped.offer.is_some());

        let all_capped = parse_with_budget(&md, &dummy_check(), &Palette::LIGHT, true, Budget::new(20), true);
        assert!(all_capped.capped);
        assert!(all_capped.offer.is_none(), "no second Show all offer when show_all is already true");

        assert_eq!(budget_for(false).text("ok"), "ok");
        assert_eq!(DEFAULT_MAX_CHARS, 2_500_000);
        assert!(!budget_for(true).spent());
    }

    #[test]
    fn external_links_open_url_and_checkboxes_render_uniform_vectors() {
        use crate::documents::platform::{Platform, PORTABLE};
        use std::sync::Mutex;

        static OPENED: Mutex<Option<String>> = Mutex::new(None);
        fn fake_open(u: &str) {
            *OPENED.lock().unwrap() = Some(u.to_string());
        }
        static LINK_PLATFORM: Platform = Platform { open_url: fake_open, ..PORTABLE };
        const LINK_HOST: Host = Host { platform: &LINK_PLATFORM, ..Host::INLINE };

        let md = "访问 [官网链接](https://example.com/docs) 与 [脚本](javascript:alert(1))\n\n- [x] 已完成\n- [ ] 待处理\n";
        let pal = Palette::LIGHT;
        let flowed = parse_with(md, &dummy_check(), &pal, true);
        let mut doc = FlowDocument::new("markdown", flowed, NoPictures, LINK_HOST)
            .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT);
        let vp = Viewport::new(900, 800);
        let f = doc.view(&vp, &FixedMeasure);

        let link_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "官网链接" => Some(*rect),
                _ => None,
            })
            .expect("link text");
        let (lx, ly) = (link_rect.x + link_rect.w / 2, link_rect.y + link_rect.h / 2);
        assert!(doc.clickable_at(&vp, &FixedMeasure, lx, ly));
        assert!(doc.click(&vp, &FixedMeasure, lx, ly).is_some());
        assert_eq!(OPENED.lock().unwrap().as_deref(), Some("https://example.com/docs"));

        let bad_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "脚本" => Some(*rect),
                _ => None,
            })
            .expect("javascript link text");
        assert!(!doc.clickable_at(&vp, &FixedMeasure, bad_rect.x + 2, bad_rect.y + 2));

        // Checked and unchecked vector checkboxes have identical square sizes.
        let boxes: Vec<crate::documents::Rect> = f
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Text { rect, text, style } if style.hidden && (text == "\u{2611}" || text == "\u{2610}") => Some(*rect),
                _ => None,
            })
            .collect();
        assert_eq!(boxes.len(), 2);
        assert_eq!((boxes[0].w, boxes[0].h), (boxes[1].w, boxes[1].h));
        assert_eq!(boxes[0].w, boxes[0].h);

        // Ctrl+F search finds Chinese text and highlights matches.
        let hits = doc.search("已完成", &vp, &FixedMeasure);
        assert_eq!(hits.len(), 1);
        doc.set_search_highlight("已完成", Some(0));
        let hf = doc.view(&vp, &FixedMeasure);
        assert!(hf.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == crate::documents::Color::hex(0xFFBF47))));
    }

    #[test]
    fn mermaid_fences_and_latex_math_emit_diagram_blocks_and_formatted_inline_spans() {
        let md = "\
# 数学与图表

行内公式 $\\alpha + \\beta \\le \\gamma$，普通价格 $50 与 $100 保持原样。

$$E = mc^2$$

$$
x = \\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}
$$

```Mermaid
flowchart TD
    A[输入] --> B{校验}
    B -->|通过| C[输出]
```

```text
$$not_math$$
```
";
        let pal = Palette::LIGHT;
        let flowed = parse_with(md, &dummy_check(), &pal, true);

        // Verify Diagram blocks (2 Math + 1 Mermaid) and 1 literal CodeBox.
        let diagrams: Vec<_> = flowed
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Diagram(d) => Some((d.kind, d.title.as_str(), d.raw.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(diagrams.len(), 3, "expected 2 math + 1 mermaid diagrams: {diagrams:?}");
        assert_eq!(diagrams[0].0, DiagramKind::Math);
        assert_eq!(diagrams[0].2, "E = mc^2");
        assert_eq!(diagrams[1].0, DiagramKind::Math);
        assert!(diagrams[1].2.contains(r"\frac{-b"));
        assert_eq!(diagrams[2].0, DiagramKind::Mermaid);
        assert_eq!(diagrams[2].1, "Mermaid 流程图");

        // Code block containing `$$not_math$$` stays a literal CodeBox.
        let code_raws: Vec<_> = flowed
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::CodeBox { raw, .. } => Some(raw.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(code_raws, vec!["$$not_math$$"]);

        // Rendered frame contains formatted inline math in italic Serif, currency untouched,
        // display formula fraction bar, and Mermaid node labels + controls.
        let mut doc = doc_from(md, true);
        let vp = Viewport::new(900, 2000);
        let f = doc.view(&vp, &FixedMeasure);
        let all = f.texts().join(" ");
        assert!(all.contains("α + β ≤ γ"), "inline math formatted: {all}");
        assert!(all.contains("$50") && all.contains("$100"), "currency untouched: {all}");
        assert!(all.contains("Mermaid 流程图") && all.contains("源码") && all.contains("校验"), "{all}");
        assert!(
            f.items.iter().any(|i| matches!(
                i,
                Item::Text { text, style, .. } if text.contains("α + β ≤ γ") && style.italic && style.family == Family::Serif
            )),
            "inline math must render in italic serif"
        );
    }

    #[test]
    fn unclosed_display_math_never_matches_dollar_inside_code_fence() {
        let md = "\
$$
x = 1 + 2

```text
$$
literal_inside_fence
```

After fence.
";
        let segs = split_ai_segments(md);
        assert!(
            !segs.iter().any(|s| matches!(s, Segment::DisplayMath { .. })),
            "unclosed $$ must not pair with $$ inside code fence: {segs:?}"
        );
        let pal = Palette::LIGHT;
        let flowed = parse_with(md, &dummy_check(), &pal, true);
        let code_raws: Vec<_> = flowed
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::CodeBox { raw, .. } => Some(raw.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(code_raws, vec!["$$\nliteral_inside_fence"]);

        // Many unclosed `$$` separated by fences stay strictly O(N) without pairing across fences.
        let mut many = String::new();
        for _ in 0..200 {
            many.push_str("$$\nplain\n```\n$$\n```\n");
        }
        let many_segs = split_ai_segments(&many);
        assert!(!many_segs.iter().any(|s| matches!(s, Segment::DisplayMath { .. })));
    }

    fn editable_doc_from(raw_bytes: &[u8], filter_ai: bool) -> FlowDocument<NoPictures> {
        let body = raw_bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw_bytes);
        let text = flow::normalize_newlines(&String::from_utf8_lossy(body));
        let pal = Palette::LIGHT;
        let flowed = parse_with(&text, &dummy_check(), &pal, filter_ai);
        FlowDocument::new("markdown", flowed, NoPictures, Host::INLINE)
            .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT)
            .with_md_filter_ai(filter_ai)
            .with_markdown_edit(raw_bytes, |_, s, p| parse_with(s, &dummy_check(), p, true))
    }

    #[test]
    fn lossless_block_spans_and_splicing_preserve_surrounding_markdown_bytes() {
        let md = "\
# 主标题

第一段含 **加粗** 与 `code`。

> 引用内容

- 列表项一
- 列表项二

```rust
fn main() {
    let x = 1;
}
```

$$
E = mc^2
$$

<think>
内部推理步骤
</think>

| 名称 | 数量 |
|---|---|
| 苹果 | 3 |
| 香蕉 | 5 |
";
        let mut doc = editable_doc_from(md.as_bytes(), false);
        assert!(doc.supports_edit());
        assert!(!doc.edit_dirty());
        let vp = Viewport::new(960, 2400);
        let frame = doc.view(&vp, &FixedMeasure);

        let center_of = |f: &crate::documents::Frame, needle: &str| -> (i32, i32) {
            let rect = f
                .items
                .iter()
                .find_map(|i| match i {
                    Item::Text { rect, text, style } if !style.hidden && text.contains(needle) => Some(*rect),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing text {needle:?} in {:?}", f.texts()));
            (rect.x + rect.w / 2, rect.y + rect.h / 2)
        };

        // 1. Heading edit preserves `# ` prefix and trailing newline.
        let (hx, hy) = center_of(&frame, "主标题");
        let h_target = doc.edit_hit_at(&vp, &FixedMeasure, hx, hy).expect("heading target");
        assert_eq!(h_target.span.kind, EditBlockKind::Heading(1));
        assert_eq!(h_target.text, "主标题");
        assert!(h_target.bold);
        assert!(doc.apply_edit_span(&h_target.span, "新标题"));
        assert!(doc.edit_dirty());
        let s1 = String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap();
        assert!(s1.starts_with("# 新标题\n\n第一段含 **加粗** 与 `code`。"), "{s1}");

        // 2. Paragraph edit preserves surrounding blocks byte-for-byte.
        let f1 = doc.view(&vp, &FixedMeasure);
        let (px, py) = center_of(&f1, "加粗");
        let p_target = doc.edit_hit_at(&vp, &FixedMeasure, px, py).expect("para target");
        assert_eq!(p_target.span.kind, EditBlockKind::Paragraph);
        assert_eq!(p_target.text, "第一段含 **加粗** 与 `code`。");
        assert!(p_target.caret_utf16 >= 5 && p_target.caret_utf16 <= 11, "caret={}", p_target.caret_utf16);
        assert!(doc.apply_edit_span(&p_target.span, "更新后的段落。"));

        // 3. Blockquote edit includes `> ` symmetrically for line-1 smart Enter.
        let f2 = doc.view(&vp, &FixedMeasure);
        let (qx, qy) = center_of(&f2, "引用内容");
        let q_target = doc.edit_hit_at(&vp, &FixedMeasure, qx, qy).expect("quote target");
        assert_eq!(q_target.span.kind, EditBlockKind::Quote);
        assert_eq!(q_target.text, "> 引用内容");
        assert!(doc.apply_edit_span(&q_target.span, "> 新引用"));

        // 4. List item edit includes `- ` symmetrically and preserves sibling item.
        let f3 = doc.view(&vp, &FixedMeasure);
        let (lx, ly) = center_of(&f3, "列表项一");
        let l_target = doc.edit_hit_at(&vp, &FixedMeasure, lx, ly).expect("list target");
        assert!(matches!(l_target.span.kind, EditBlockKind::ListItem { .. }));
        assert_eq!(l_target.text, "- 列表项一");
        assert!(doc.apply_edit_span(&l_target.span, "- 改后列表一"));

        // 5. Fenced code block preserves ```` ```rust ```` opening & closing fences.
        let f4 = doc.view(&vp, &FixedMeasure);
        let (cx, cy) = center_of(&f4, "let");
        let c_target = doc.edit_hit_at(&vp, &FixedMeasure, cx, cy).expect("code target");
        assert_eq!(c_target.span.kind, EditBlockKind::CodeFence { lang: "rust".into() });
        assert!(c_target.mono);
        assert!(c_target.text.contains("let x = 1;"));
        assert!(doc.apply_edit_span(&c_target.span, "fn main() {\n    let x = 42;\n}"));

        // 6. Display math edit preserves `$$` delimiters.
        let f5 = doc.view(&vp, &FixedMeasure);
        let math_rect = f5
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, style } if !style.hidden && text == "E" && style.family == Family::Serif => Some(*rect),
                _ => None,
            })
            .expect("display math E glyph");
        let m_target = doc
            .edit_hit_at(&vp, &FixedMeasure, math_rect.x + math_rect.w / 2, math_rect.y + math_rect.h / 2)
            .expect("math target");
        assert_eq!(m_target.span.kind, EditBlockKind::MathBlock);
        assert!(m_target.mono);
        assert!(doc.apply_edit_span(&m_target.span, "a^2 + b^2 = c^2"));

        // 7. AI `<think>` block edit preserves `<think>` / `</think>` tags.
        let f6 = doc.view(&vp, &FixedMeasure);
        let (tx, ty) = center_of(&f6, "内部推理步骤");
        let t_target = doc.edit_hit_at(&vp, &FixedMeasure, tx, ty).expect("think target");
        assert_eq!(t_target.span.kind, EditBlockKind::AiBlock);
        assert_eq!(t_target.text, "内部推理步骤");
        assert!(doc.apply_edit_span(&t_target.span, "精简后的推理"));

        // 8. Table cell edit touches only that cell and escapes pipes/newlines.
        let f7 = doc.view(&vp, &FixedMeasure);
        let (kx, ky) = center_of(&f7, "苹果");
        let cell_target = doc.edit_hit_at(&vp, &FixedMeasure, kx, ky).expect("cell target");
        assert_eq!(cell_target.span.kind, EditBlockKind::TableCell);
        assert_eq!(cell_target.text, "苹果");
        assert!(doc.apply_edit_span(&cell_target.span, "红富士 | 脆甜\n优质"));

        let final_md = String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap();
        let expected = "\
# 新标题

更新后的段落。

> 新引用

- 改后列表一
- 列表项二

```rust
fn main() {
    let x = 42;
}
```

$$
a^2 + b^2 = c^2
$$

<think>
精简后的推理
</think>

| 名称 | 数量 |
|---|---|
| 红富士 \\| 脆甜 优质 | 3 |
| 香蕉 | 5 |
";
        assert_eq!(final_md, expected);
    }

    #[test]
    fn task_checkbox_one_click_toggle_with_undo_redo_and_first_target() {
        let md = "# 任务\n\n- [ ] 第一项\n- [x] 第二项\n";
        let mut doc = editable_doc_from(md.as_bytes(), true);
        let vp = Viewport::new(900, 800);
        let f1 = doc.view(&vp, &FixedMeasure);

        let first = doc.edit_first_target(&vp, &FixedMeasure).expect("first target");
        assert_eq!(first.span.kind, EditBlockKind::Heading(1));
        assert_eq!(first.text, "任务");

        // Locate unchecked checkbox rect (`\u{2610}`).
        let box_rect = f1
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, style } if style.hidden && text == "\u{2610}" => Some(*rect),
                _ => None,
            })
            .expect("unchecked checkbox");
        let (bx, by) = (box_rect.x + box_rect.w / 2, box_rect.y + box_rect.h / 2);
        assert!(doc.clickable_at(&vp, &FixedMeasure, bx, by));
        assert!(doc.click(&vp, &FixedMeasure, bx, by).is_some());
        assert!(doc.edit_dirty());
        assert_eq!(
            String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap(),
            "# 任务\n\n- [x] 第一项\n- [x] 第二项\n"
        );

        // Clicking again toggles `[x]` back to `[ ]`.
        let f2 = doc.view(&vp, &FixedMeasure);
        let first_checked = f2
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, style } if style.hidden && text == "\u{2611}" => Some(*rect),
                _ => None,
            })
            .expect("checked checkbox");
        assert!(doc.click(&vp, &FixedMeasure, first_checked.x + first_checked.w / 2, first_checked.y + first_checked.h / 2).is_some());
        assert_eq!(
            String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap(),
            "# 任务\n\n- [ ] 第一项\n- [x] 第二项\n"
        );

        // Undo brings back `[x]`, undo again brings back `[ ]`, redo restores `[x]`.
        assert!(doc.edit_undo());
        assert_eq!(
            String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap(),
            "# 任务\n\n- [x] 第一项\n- [x] 第二项\n"
        );
        assert!(doc.edit_undo());
        assert!(!doc.edit_dirty());
        assert!(!doc.edit_undo());
        assert!(doc.edit_redo());
        assert!(doc.edit_dirty());
        assert_eq!(
            String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap(),
            "# 任务\n\n- [x] 第一项\n- [x] 第二项\n"
        );
    }

    #[test]
    fn markdown_edit_preserves_utf8_bom_crlf_and_survives_theme_switch() {
        let raw = b"\xEF\xBB\xBF# Title\r\n\r\nHello world\r\n";
        let mut doc = editable_doc_from(raw, true);
        let vp = Viewport::new(900, 600);
        let f = doc.view(&vp, &FixedMeasure);
        let p_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text.contains("Hello") => Some(*rect),
                _ => None,
            })
            .expect("hello para");
        let target = doc.edit_hit_at(&vp, &FixedMeasure, p_rect.x + 2, p_rect.y + 2).expect("target");
        assert_eq!(target.text, "Hello world");
        assert!(doc.apply_edit_span(&target.span, "Updated line"));

        // Toggling dark mode must re-parse from in-memory edits instead of losing them.
        let prev_dark = theme::is_dark();
        theme::set_dark(!prev_dark);
        let f_themed = doc.view(&vp, &FixedMeasure);
        theme::set_dark(prev_dark);
        assert!(f_themed.texts().join(" ").contains("Updated line"));

        let saved = doc.edit_save_bytes().unwrap();
        assert_eq!(saved, b"\xEF\xBB\xBF# Title\r\n\r\nUpdated line\r\n");

        doc.mark_edit_saved();
        assert!(!doc.edit_dirty());

        let target2 = doc.edit_first_target(&vp, &FixedMeasure).unwrap();
        assert!(doc.apply_edit_span(&target2.span, "Temp Title"));
        assert!(doc.edit_dirty());
        assert!(doc.discard_edits());
        assert!(!doc.edit_dirty());
        assert_eq!(doc.edit_save_bytes().unwrap(), b"\xEF\xBB\xBF# Title\r\n\r\nUpdated line\r\n");
    }

    #[test]
    fn indented_display_math_is_ignored_as_code_block() {
        let md = "Intro\n\n    $$\n    x = 1\n    $$\n\n\t$$\n\ty = 2\n\t$$\n";
        let segs = split_ai_segments(md);
        assert!(
            !segs.iter().any(|s| matches!(s, Segment::DisplayMath { .. })),
            "4-space and tab indented $$ must not parse as DisplayMath: {segs:?}"
        );
        let flowed = parse_with(md, &dummy_check(), &Palette::LIGHT, true);
        assert!(
            !flowed.blocks.iter().any(|b| matches!(b, Block::Diagram(d) if d.kind == DiagramKind::Math)),
            "indented $$ must render as code block, not Math diagram"
        );
    }

    #[test]
    fn ragged_table_row_synthetic_empty_cell_has_no_span_while_real_empty_cell_does() {
        let md = "| A | B | C |\n|---|---|---|\n| 1 | 2 |\n| x || z |\n";
        let flowed = parse_with(md, &dummy_check(), &Palette::LIGHT, true);
        let Block::Table(t) = &flowed.blocks[0] else { panic!("expected table") };
        // Row 1 is ragged (`| 1 | 2 |`): synthetic 3rd cell must have no editable span.
        assert_eq!(t.rows[1].len(), 3);
        let synth_has_span = t.rows[1][2]
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Para(p) if p.source_span.is_some()));
        assert!(!synth_has_span, "synthetic empty cell past trailing `|` must not be editable");
        // Row 2 has a genuine zero-width empty cell (`| x || z |`): must have an editable span.
        assert_eq!(t.rows[2].len(), 3);
        let real_empty_span = t.rows[2][1]
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Para(p) => p.source_span.clone(),
                _ => None,
            });
        assert!(real_empty_span.is_some(), "genuine `||` empty cell must remain editable");
    }

    #[test]
    fn table_cell_trailing_odd_backslash_and_code_fence_auto_widening_preserve_syntax() {
        let md = "| Path | Val |\n|---|---|\n|old|1|\n\n  ```md\nhello\n  ```\n";
        let mut doc = editable_doc_from(md.as_bytes(), true);
        let vp = Viewport::new(900, 1200);
        let f0 = doc.view(&vp, &FixedMeasure);
        let center_of = |f: &crate::documents::Frame, needle: &str| -> (i32, i32) {
            let rect = f
                .items
                .iter()
                .find_map(|i| match i {
                    Item::Text { rect, text, style } if !style.hidden && text.contains(needle) => Some(*rect),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {needle:?} in {:?}", f.texts()));
            (rect.x + rect.w / 2, rect.y + rect.h / 2)
        };

        // 1. Trailing odd backslash in an unpadded cell `|old|1|` must not escape the closing `|`.
        let (tx, ty) = center_of(&f0, "old");
        let cell_target = doc.edit_hit_at(&vp, &FixedMeasure, tx, ty).expect("cell target");
        assert!(doc.apply_edit_span(&cell_target.span, r"C:\dir\"));
        let after_cell = String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap();
        assert!(after_cell.contains("|C:\\dir\\ |1|"), "{after_cell}");
        let reparsed = parse_with(&after_cell, &dummy_check(), &Palette::LIGHT, true);
        let Block::Table(t) = &reparsed.blocks[0] else { panic!("table broke: {after_cell}") };
        assert_eq!(t.rows[1].len(), 2, "table columns must stay intact");

        // 2. Inserting nested triple backticks into a 3-backtick code fence auto-widens to 4 backticks
        //    while preserving leading indentation and info string.
        let f1 = doc.view(&vp, &FixedMeasure);
        let (cx, cy) = center_of(&f1, "hello");
        let code_target = doc.edit_hit_at(&vp, &FixedMeasure, cx, cy).expect("code target");
        assert!(doc.apply_edit_span(&code_target.span, "```python\nprint(1)\n```"));
        let after_code = String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap();
        assert!(
            after_code.contains("  ````md\n```python\nprint(1)\n```\n  ````\n"),
            "fence must widen to 4 backticks with indent and lang preserved: {after_code:?}"
        );
        let reparsed2 = parse_with(&after_code, &dummy_check(), &Palette::LIGHT, true);
        let code_boxes: Vec<_> = reparsed2
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::CodeBox { lang, raw, .. } => Some((lang.as_str(), raw.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(code_boxes, vec![("md", "```python\nprint(1)\n```")]);
    }

    #[test]
    fn quote_and_task_list_symmetric_editing_keeps_multi_para_isolation_and_checkbox_toggle() {
        let md = "> 第一段引用\n>\n> 第二段引用\n\n- [ ] buy milk\n- [x] ship code\n";
        let mut doc = editable_doc_from(md.as_bytes(), true);
        let vp = Viewport::new(900, 1200);
        let f0 = doc.view(&vp, &FixedMeasure);
        let center_of = |f: &crate::documents::Frame, needle: &str| -> (i32, i32) {
            let rect = f
                .items
                .iter()
                .find_map(|i| match i {
                    Item::Text { rect, text, style } if !style.hidden && text.contains(needle) => Some(*rect),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {needle:?} in {:?}", f.texts()));
            (rect.x + rect.w / 2, rect.y + rect.h / 2)
        };

        // 1. Second paragraph of a multi-paragraph blockquote edits ONLY itself with its `> ` prefix,
        //    and non-empty continuation lines lacking `>` automatically get `> ` prefixed.
        let (q2x, q2y) = center_of(&f0, "第二段引用");
        let q2_target = doc.edit_hit_at(&vp, &FixedMeasure, q2x, q2y).expect("quote para 2");
        assert_eq!(q2_target.span.kind, EditBlockKind::Quote);
        assert_eq!(q2_target.text, "> 第二段引用");
        assert!(doc.apply_edit_span(&q2_target.span, "> 改后二段\n续行自动补前缀\n> 显式保留"));
        let s1 = String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap();
        assert!(
            s1.starts_with("> 第一段引用\n>\n> 改后二段\n> 续行自动补前缀\n> 显式保留\n"),
            "{s1:?}"
        );

        // 2. Task list item double-click exposes `- [ ] buy milk` symmetrically for line-1 smart Enter.
        let f1 = doc.view(&vp, &FixedMeasure);
        let (tx, ty) = center_of(&f1, "buy milk");
        let t_target = doc.edit_hit_at(&vp, &FixedMeasure, tx, ty).expect("task item target");
        assert!(matches!(t_target.span.kind, EditBlockKind::ListItem { task: Some(false), .. }));
        assert_eq!(t_target.text, "- [ ] buy milk");

        // 3. Single-click on the vector checkbox STILL toggles `[ ]` -> `[x]` cleanly.
        let box_rect = f1
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, style } if style.hidden && text == "\u{2610}" => Some(*rect),
                _ => None,
            })
            .expect("unchecked task box");
        assert!(doc.click(&vp, &FixedMeasure, box_rect.x + box_rect.w / 2, box_rect.y + box_rect.h / 2).is_some());
        let s2 = String::from_utf8(doc.edit_save_bytes().unwrap()).unwrap();
        assert!(s2.contains("- [x] buy milk\n- [x] ship code\n"), "{s2:?}");
    }
}

