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

use super::flow::{labels, Block, Budget, Cell, FlowDocument, Flowed, Inline, Para, PictureSource, RunStyle, Table};
use super::syntax::{self, Syntax};
use super::{
    linked::{Check, Target},
    theme::{self, Palette},
    Align, Document, Family, Format, OpenContext,
};

pub const EXTENSIONS: &[&str] = &["md", "markdown", "mdown", "mkd", "mkdn"];

pub const FORMAT: Format = Format { name: "markdown", extensions: EXTENSIONS, folders: false, open };

/// Larger files show as plain text. Raised to 4 MiB so rich Markdown files up to several
/// megabytes still open formatted (protected by the flow character [`Budget`]).
pub const MAX_BYTES: u64 = 4 << 20;
/// A local picture larger than this is not read.
const MAX_PICTURE: u64 = 16 << 20;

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
    let bytes = crate::documents::file_access::read(path).map_err(|e| format!("This file can't be read: {e}"))?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let text = String::from_utf8_lossy(bytes);
    let pal = theme::palette();
    let flowed = parse_with(&text, &links, &pal, ctx.md_filter_ai);
    let doc = FlowDocument::plain(
        "markdown",
        flowed,
        pal,
        LocalPictures { path: path.to_path_buf(), links, md_filter_ai: ctx.md_filter_ai },
        reparse,
        ctx.host,
    )
    .with_reading_layout(Some(READING_MAX_WIDTH), READING_LINE_SPACING_PCT)
    .with_md_filter_ai(ctx.md_filter_ai);
    Ok(Box::new(doc))
}

/// Parses the file again in `pal`'s colours, when the theme changes.
fn reparse(src: &LocalPictures, pal: &Palette) -> Option<Flowed> {
    let bytes = crate::documents::file_access::read(&src.path).ok()?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Some(parse_with(&String::from_utf8_lossy(bytes), &src.links, pal, src.md_filter_ai))
}

/// Pictures named by their path on disk (links judged when parsed), and the file itself, to
/// parse again in the other theme's colours.
struct LocalPictures {
    path: PathBuf,
    links: Arc<Check>,
    md_filter_ai: bool,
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
    Markdown(&'a str),
    AiBlock { kind: AiBlockKind, content: &'a str },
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

/// Splits Markdown text into alternating normal Markdown slices and extracted AI blocks,
/// strictly ignoring any tags inside ```` ``` ```` or `~~~` code fences or inline code spans.
fn split_ai_segments(src: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut active_ai: Option<(AiBlockKind, &'static str, usize)> = None;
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

        let b = line.as_bytes();
        let mut c = 0usize;
        while c < b.len() {
            if let Some((kind, close_tag, content_start)) = active_ai {
                if let Some((rel_s, rel_e)) = find_ai_close(&line[c..], close_tag) {
                    out.push(Segment::AiBlock { kind, content: &src[content_start..pos + c + rel_s] });
                    active_ai = None;
                    md_start = pos + c + rel_e;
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
                        out.push(Segment::Markdown(before));
                    }
                    active_ai = Some((kind, close_tag, pos + c + tag_end));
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

    if let Some((kind, _, content_start)) = active_ai {
        out.push(Segment::AiBlock { kind, content: &src[content_start..] });
    } else if md_start < src.len() {
        let rest = &src[md_start..];
        if !rest.is_empty() {
            out.push(Segment::Markdown(rest));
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
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut b = Builder { checks: Some(links.clone()), pal: *pal, ..Builder::default() };
    for seg in split_ai_segments(text) {
        if b.budget.spent() {
            break;
        }
        match seg {
            Segment::Markdown(md) => {
                for ev in Parser::new_ext(md, opts) {
                    if b.budget.spent() {
                        break;
                    }
                    b.event(ev);
                }
                b.flush();
            }
            Segment::AiBlock { kind, content } => {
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
                        b.out.push(Container::default());
                        let prev = std::mem::replace(&mut b.in_think, true);
                        for ev in Parser::new_ext(trimmed, opts) {
                            if b.budget.spent() {
                                break;
                            }
                            b.event(ev);
                        }
                        b.flush();
                        b.in_think = prev;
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
                b.blocks().push(Block::ThinkBox { summary, body, expanded: !md_filter_ai });
            }
        }
    }
    b.flush();
    let blocks = b.out.pop().map(|c| c.blocks).unwrap_or_default();
    b.budget.finish_in(blocks, pal)
}

/// A list being built: ordered lists count from their start.
struct List {
    next: Option<u64>,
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
}

#[derive(Default)]
struct Builder {
    /// Judges picture links.
    checks: Option<Arc<Check>>,
    pal: Palette,
    budget: Budget,
    out: Vec<Container>,
    /// The paragraph being filled.
    cur: Option<Para>,
    lists: Vec<List>,
    quote: i32,
    /// A list item's label, waiting for the item's first paragraph.
    label: Option<String>,
    /// Item paragraphs in a tight list sit closer together.
    tight: bool,
    bold: u32,
    italic: u32,
    strike: u32,
    links: u32,
    heading: Option<HeadingLevel>,
    /// Inside a picture: its text is the description, kept here.
    image: Option<(String, String)>,
    /// Inside a code block: `(lang, raw_content)`.
    code: Option<(String, String)>,
    tables: Vec<TableBuild>,
    /// Alignment of the cell being filled.
    cell_align: Align,
    /// True while parsing inside a `<think>` block (skips outline recording).
    in_think: bool,
}

impl Builder {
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
        if self.links > 0 {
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
        let p = self.para();
        match p.inlines.last_mut() {
            Some(Inline::Text(t, st)) if *st == style => t.push_str(s),
            _ => p.inlines.push(Inline::Text(s.to_string(), style)),
        }
    }

    fn flush(&mut self) {
        if let Some(p) = self.cur.take() {
            self.blocks().push(Block::Para(p));
        }
    }

    fn event(&mut self, ev: Event) {
        if let Some((_, alt)) = self.image.as_mut() {
            match ev {
                Event::End(TagEnd::Image) => self.end_image(),
                Event::Text(t) | Event::Code(t) => alt.push_str(&t),
                _ => {}
            }
            return;
        }
        if let Some((_, code)) = self.code.as_mut() {
            match ev {
                Event::End(TagEnd::CodeBlock) => self.end_code(),
                Event::Text(t) => code.push_str(&t),
                _ => {}
            }
            return;
        }
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t, self.run()),
            Event::Code(t) => {
                let style = RunStyle {
                    family: Some(Family::Mono),
                    size_pt: Some(CODE_PT),
                    color: Some(self.pal.code),
                    bg: Some(self.pal.code_bg),
                    ..self.run()
                };
                self.text(&t, style);
            }
            Event::InlineMath(t) | Event::DisplayMath(t) => self.text(&t, self.run()),
            Event::Html(h) | Event::InlineHtml(h) => self.html(&h),
            Event::FootnoteReference(r) => self.text(&format!("[{r}]"), self.run()),
            Event::SoftBreak => self.text(" ", self.run()),
            Event::HardBreak => self.para().inlines.push(Inline::Break),
            Event::Rule => {
                self.flush();
                self.blocks().push(Block::Rule);
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "\u{2611}" } else { "\u{2610}" };
                match self.cur.as_mut().and_then(|p| p.label.as_mut()) {
                    Some((l, _)) => *l = mark.to_string(),
                    None => self.label = Some(mark.to_string()),
                }
            }
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.flush(),
            Tag::Heading { level, .. } => {
                self.flush();
                self.heading = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::HtmlBlock => self.flush(),
            Tag::List(start) => {
                self.flush();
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
            }
            Tag::Table(aligns) => {
                self.flush();
                self.tables.push(TableBuild { aligns, rows: Vec::new(), head: false });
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
                let t = self.tables.last().expect("cell inside a table");
                let col = t.rows.last().map_or(0, Vec::len);
                self.cell_align = match t.aligns.get(col) {
                    Some(Alignment::Center) => Align::Center,
                    Some(Alignment::Right) => Align::Right,
                    _ => Align::Left,
                };
                self.out.push(Container::default());
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { .. } => self.links += 1,
            Tag::Image { dest_url, .. } => self.image = Some((dest_url.to_string(), String::new())),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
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
                    self.blocks().push(Block::Para(p));
                }
                self.heading = None;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote -= 1;
            }
            TagEnd::HtmlBlock | TagEnd::Item => self.flush(),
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
                let c = self.out.pop().unwrap_or_default();
                self.cell_align = Align::Left;
                if let Some(row) = self.tables.last_mut().and_then(|t| t.rows.last_mut()) {
                    row.push(Cell { span: 1, shade: None, blocks: c.blocks });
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
                    let rows = t.rows.into_iter().filter(|r| !r.is_empty()).collect();
                    self.blocks().push(Block::Table(Table { grid: Vec::new(), rows, borders: false, three_line: true }));
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => self.links = self.links.saturating_sub(1),
            _ => {}
        }
    }

    /// A code block: syntax-coloured card with header language tag and copy button.
    fn end_code(&mut self) {
        let (lang, code) = self.code.take().unwrap_or_default();
        let syntax = syntax_for_lang(&lang);
        let raw = code.trim_end_matches('\n').to_string();
        let mut lines = Vec::new();
        let mut state = syntax::State::Text;
        for raw_line in raw.split('\n') {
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
        let pal = self.pal;
        let header_bg = if pal.dark { pal.panel } else { pal.header };
        self.blocks().push(Block::CodeBox {
            lang,
            raw,
            lines,
            bg: pal.code_bg,
            border: pal.rule,
            header_bg,
            muted: pal.muted,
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
                Block::ThinkBox { summary, body, expanded } => Some((summary.as_str(), body.len(), *expanded)),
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
}

