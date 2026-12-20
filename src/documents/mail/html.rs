//! HTML bodies and standalone HTML pages to [`flow`](crate::documents::flow) blocks.
//! Supports paragraphs, headings (wired into the document outline), line breaks,
//! bold/italic/underline/strikethrough, colours, sizes and font families (from tags and
//! inline `style`), clickable external HTTP(S) links, lists, block quotes, rules, tables
//! and pictures. Style sheets, CSS layout and scripts are ignored, and remote pictures are
//! never fetched.

use std::collections::HashSet;

use crate::documents::flow::{Block, Cell, Inline, Para, Table};
use crate::documents::flow::{family_for, labels, Budget, Flowed, RunStyle};
use crate::documents::theme::Palette;
use crate::documents::{codec::picture, Align, Color};

const LINK: Color = Color::hex(0x0563C1);
/// Space after a paragraph that names no margin (twips; 120 = 6 pt).
const PARA_AFTER: i32 = 120;
/// Indent per list level and per block quote (twips).
const LIST_INDENT: i32 = 360;
const QUOTE_INDENT: i32 = 720;
/// Size of a picture whose size is unknown, at 96 dpi.
const UNKNOWN_PICTURE: (i32, i32) = (160, 100);

/// A parsed body: its blocks, and the pictures carried in `data:` URIs (keys `data:<index>`).
pub struct Parsed {
    pub blocks: Vec<Block>,
    pub data_pictures: Vec<Vec<u8>>,
}

/// A parsed standalone HTML page: blocks, `data:` URI pictures, and remaining character budget.
pub struct PageParsed {
    pub blocks: Vec<Block>,
    pub data_pictures: Vec<Vec<u8>>,
    pub budget: Budget,
}

/// Every `cid:` the HTML refers to, lower case.
pub fn cids(html: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let b = html.as_bytes();
    let finder = memchr::memmem::Finder::new(b"cid:");
    let lower: Vec<u8>;
    // Mixed case "CID:" is rare; search a lowered copy only when the plain search finds none.
    let hay: &[u8] = if finder.find(b).is_some() {
        b
    } else {
        lower = b.to_ascii_lowercase();
        &lower
    };
    for at in finder.find_iter(hay) {
        let rest = &hay[at + 4..];
        let end = rest.iter().position(|c| matches!(c, b'"' | b'\'' | b' ' | b'>' | b')' | b'\r' | b'\n')).unwrap_or(rest.len());
        let id = String::from_utf8_lossy(&rest[..end]).to_ascii_lowercase();
        if !id.is_empty() {
            out.insert(id);
        }
    }
    out
}

/// Plain text to blocks: one paragraph per line, within one body's budget.
pub fn text_blocks(text: &str) -> Vec<Block> {
    let budget = Budget::default();
    let mut blocks = Vec::new();
    for line in text.split('\n') {
        if budget.spent() {
            break;
        }
        let line = budget.text(line.trim_end_matches('\r')).replace('\t', "    ");
        blocks.push(Block::Para(Para {
            inlines: if line.is_empty() { Vec::new() } else { vec![Inline::Text(line, RunStyle::default())] },
            ..Para::default()
        }));
    }
    budget.finish(blocks).blocks
}

/// HTML to blocks. `size_of` gives the natural size of a `cid:` picture (key "cid:<id>")
/// when the HTML does not say how big to draw it.
pub fn blocks(html: &str, size_of: &mut dyn FnMut(&str) -> Option<(i32, i32)>) -> Parsed {
    let mut b = Builder::new(size_of);
    b.feed(html);
    b.finish()
}

/// A page of a book (or a notebook's HTML): like [`blocks`], but charged to `budget`, which
/// the caller shares between pages and finishes itself, and with `local` naming the picture a
/// relative `src` points at (a part of the book), or `None`. Remote pictures are never fetched.
pub fn page_blocks(
    html: &str,
    budget: Budget,
    size_of: &mut dyn FnMut(&str) -> Option<(i32, i32)>,
    local: &mut dyn FnMut(&str) -> Option<String>,
) -> (Vec<Block>, Budget) {
    let mut b = Builder::new(size_of);
    b.budget = budget;
    b.local = Some(local);
    b.feed(html);
    b.end_all();
    (b.blocks, b.budget)
}

/// Like [`page_blocks`], styled with `pal` for theme-responsive standalone HTML previews
/// (themed link, code, blockquote and header-table styling, plus `data:` URI pictures).
pub fn page_blocks_in(
    html: &str,
    budget: Budget,
    pal: &Palette,
    size_of: &mut dyn FnMut(&str) -> Option<(i32, i32)>,
    local: &mut dyn FnMut(&str) -> Option<String>,
) -> PageParsed {
    let mut b = Builder::new(size_of);
    b.budget = budget;
    b.local = Some(local);
    b.pal = Some(*pal);
    b.feed(html);
    b.end_all();
    PageParsed { blocks: b.blocks, data_pictures: b.data_pictures, budget: b.budget }
}

impl Builder<'_> {
    fn feed(&mut self, html: &str) {
        for tok in Tokens::new(html) {
            if self.budget.spent() {
                break;
            }
            match tok {
                Token::Text(t) => self.text(&t),
                Token::Start { name, attrs, closed } => {
                    let is_void = VOID.contains(&name.as_str());
                    self.start(&name, &attrs);
                    if closed && !is_void {
                        self.end(&name, false);
                    } else if is_void {
                        self.end(&name, true);
                    }
                }
                Token::End(name) => self.end(&name, false),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tokens.

enum Token {
    Text(String),
    Start { name: String, attrs: Vec<(String, String)>, closed: bool },
    End(String),
}

const VOID: &[&str] = &["br", "img", "hr", "meta", "link", "input", "col", "area", "base", "wbr", "source", "param"];
/// Elements whose content is never shown.
const RAW: &[&str] = &["script", "style", "title", "xml", "textarea", "noscript", "svg", "template"];

struct Tokens<'a> {
    s: &'a str,
    i: usize,
    /// Inside a raw-text element: skip to its end tag.
    raw: Option<String>,
}

impl<'a> Tokens<'a> {
    fn new(s: &'a str) -> Self {
        Tokens { s, i: 0, raw: None }
    }
}

impl Iterator for Tokens<'_> {
    type Item = Token;
    fn next(&mut self) -> Option<Token> {
        let s = self.s;
        let b = s.as_bytes();
        loop {
            if self.i >= b.len() {
                return None;
            }
            if let Some(raw) = self.raw.take() {
                let rest = &s[self.i..];
                let at = find_raw_close(rest, &raw).unwrap_or(rest.len());
                self.i += at;
                continue;
            }
            if b[self.i] != b'<' {
                let end = memchr::memchr(b'<', &b[self.i..]).map_or(b.len(), |p| self.i + p);
                let t = decode_entities(&s[self.i..end]);
                self.i = end;
                return Some(Token::Text(t));
            }
            let rest = &s[self.i..];
            if rest.starts_with("<!--") {
                self.i += rest.find("-->").map_or(rest.len(), |p| p + 3);
                continue;
            }
            if rest.starts_with("<!") || rest.starts_with("<?") {
                self.i += rest.find('>').map_or(rest.len(), |p| p + 1);
                continue;
            }
            let closing = rest.starts_with("</");
            let name_start = if closing { 2 } else { 1 };
            let name_len = rest[name_start..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '-'))
                .unwrap_or(rest.len() - name_start);
            if name_len == 0 {
                // A lone "<": text.
                self.i += 1;
                return Some(Token::Text("<".to_string()));
            }
            let name = rest[name_start..name_start + name_len].to_ascii_lowercase();
            let (attrs, closed, len) = attributes(&rest[name_start + name_len..]);
            self.i += name_start + name_len + len;
            if closing {
                return Some(Token::End(name));
            }
            if !closed && RAW.contains(&name.as_str()) {
                self.raw = Some(name.clone());
            }
            return Some(Token::Start { name, attrs, closed });
        }
    }
}

fn is_raw_close_at(b: &[u8], pos: usize, raw: &[u8]) -> bool {
    let end = pos + 2 + raw.len();
    b.get(pos) == Some(&b'<')
        && b.get(pos + 1) == Some(&b'/')
        && b.len() >= end
        && b[pos + 2..end].eq_ignore_ascii_case(raw)
        && b.get(end).is_none_or(|&c| c == b'>' || c == b'/' || c.is_ascii_whitespace())
}

fn is_raw_open_at(b: &[u8], pos: usize, raw: &[u8]) -> Option<(usize, bool)> {
    let end = pos + 1 + raw.len();
    if b.get(pos) != Some(&b'<')
        || b.len() < end
        || !b[pos + 1..end].eq_ignore_ascii_case(raw)
        || !b.get(end).is_some_and(|&c| c == b'>' || c == b'/' || c.is_ascii_whitespace())
    {
        return None;
    }
    let mut i = end;
    let mut q = 0u8;
    let mut last_non_ws = 0u8;
    while i < b.len() {
        let c = b[i];
        if q != 0 {
            if c == q {
                q = 0;
            }
        } else if c == b'"' || c == b'\'' {
            q = c;
            last_non_ws = c;
        } else if c == b'>' {
            return Some((i + 1, last_non_ws == b'/'));
        } else if !c.is_ascii_whitespace() {
            last_non_ws = c;
        }
        i += 1;
    }
    Some((b.len(), false))
}

/// Finds the matching closing `</raw>` tag in `rest`, verifying tag-name boundary (`>`, `/` or
/// whitespace), tracking nested `<svg>`/`<template>`, and skipping JS/CSS string literals or
/// comments like `"</script>"` when a valid unquoted closing tag exists later.
fn find_raw_close(rest: &str, raw: &str) -> Option<usize> {
    let b = rest.as_bytes();
    let raw_b = raw.as_bytes();
    if raw == "svg" || raw == "template" {
        let mut depth = 1usize;
        let mut i = 0usize;
        while let Some(rel) = memchr::memchr(b'<', &b[i..]) {
            let p = i + rel;
            if b[p..].starts_with(b"<!--") {
                match b[p + 4..].windows(3).position(|w| w == b"-->") {
                    Some(end) => i = p + 4 + end + 3,
                    None => return None,
                }
            } else if is_raw_close_at(b, p, raw_b) {
                depth -= 1;
                if depth == 0 {
                    return Some(p);
                }
                i = p + 2 + raw_b.len();
            } else if let Some((next_i, self_closed)) = is_raw_open_at(b, p, raw_b) {
                if !self_closed {
                    depth += 1;
                }
                i = next_i;
            } else {
                i = p + 1;
            }
        }
        return None;
    }
    if raw == "script" || raw == "style" {
        let is_script = raw == "script";
        let mut i = 0usize;
        let mut quote = 0u8;
        let mut in_line_comment = false;
        let mut in_block_comment = false;
        let mut first_valid: Option<usize> = None;
        while i < b.len() {
            if b[i] == b'<' && is_raw_close_at(b, i, raw_b) {
                if first_valid.is_none() {
                    first_valid = Some(i);
                }
                if quote == 0 && !in_line_comment && !in_block_comment {
                    return Some(i);
                }
            }
            if in_line_comment {
                if b[i] == b'\n' {
                    in_line_comment = false;
                }
                i += 1;
            } else if in_block_comment {
                if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
            } else if quote != 0 {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 2;
                } else if b[i] == quote || (quote != b'`' && b[i] == b'\n') {
                    quote = 0;
                    i += 1;
                } else {
                    i += 1;
                }
            } else if is_script && b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
                in_line_comment = true;
                i += 2;
            } else if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                in_block_comment = true;
                i += 2;
            } else if b[i] == b'"' || b[i] == b'\'' || (is_script && b[i] == b'`') {
                quote = b[i];
                i += 1;
            } else {
                i += 1;
            }
        }
        return first_valid;
    }
    let mut i = 0usize;
    while let Some(rel) = memchr::memchr(b'<', &b[i..]) {
        let p = i + rel;
        if is_raw_close_at(b, p, raw_b) {
            return Some(p);
        }
        i = p + 1;
    }
    None
}

/// Attributes after a tag name, up to and including '>'. Returns them, whether the tag
/// closed itself ("/>") and the bytes consumed.
fn attributes(s: &str) -> (Vec<(String, String)>, bool, usize) {
    let b = s.as_bytes();
    let mut i = 0;
    let mut attrs = Vec::new();
    let mut closed = false;
    while i < b.len() {
        match b[i] {
            b'>' => return (attrs, closed, i + 1),
            b'/' => {
                closed = true;
                i += 1;
            }
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                closed = false;
                let start = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
                    i += 1;
                }
                let key = s[start..i].to_ascii_lowercase();
                while i < b.len() && b[i].is_ascii_whitespace() {
                    i += 1;
                }
                let mut value = String::new();
                if i < b.len() && b[i] == b'=' {
                    i += 1;
                    while i < b.len() && b[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                        let q = b[i];
                        let vs = i + 1;
                        let ve = memchr::memchr(q, &b[vs..]).map_or(b.len(), |p| vs + p);
                        value = decode_entities(&s[vs..ve]);
                        i = (ve + 1).min(b.len());
                    } else {
                        let vs = i;
                        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                            i += 1;
                        }
                        value = decode_entities(&s[vs..i]);
                    }
                }
                attrs.push((key, value));
            }
        }
    }
    (attrs, closed, b.len())
}

/// `&amp;`, `&#233;`, `&#xE9;` and the named entities emails use.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest[1..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '#')).map(|p| p + 1);
        let (name, consumed) = match end {
            Some(e) => (&rest[1..e], if rest[e..].starts_with(';') { e + 1 } else { e }),
            None => (&rest[1..], rest.len()),
        };
        let c = if let Some(num) = name.strip_prefix('#') {
            let v = match num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => num.parse().ok(),
            };
            v.map(|v| match v {
                // Windows-1252 code points written as numbers.
                0x80..=0x9F => crate::documents::locale::cp1252(v as u8),
                _ => char::from_u32(v).unwrap_or('\u{FFFD}'),
            })
        } else {
            entity(name)
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[consumed..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => '\u{A0}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "lsquo" => '‘',
        "rsquo" => '’',
        "sbquo" => '‚',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "bull" => '•',
        "middot" => '·',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "sect" => '§',
        "para" => '¶',
        "deg" => '°',
        "plusmn" => '±',
        "times" => '×',
        "divide" => '÷',
        "laquo" => '«',
        "raquo" => '»',
        "iexcl" => '¡',
        "iquest" => '¿',
        "shy" => '\u{AD}',
        "zwnj" => '\u{200C}',
        "zwj" => '\u{200D}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "thinsp" => '\u{2009}',
        "rarr" => '→',
        "larr" => '←',
        "uarr" => '↑',
        "darr" => '↓',
        "auml" => 'ä',
        "ouml" => 'ö',
        "uuml" => 'ü',
        "Auml" => 'Ä',
        "Ouml" => 'Ö',
        "Uuml" => 'Ü',
        "szlig" => 'ß',
        "eacute" => 'é',
        "egrave" => 'è',
        "ecirc" => 'ê',
        "Eacute" => 'É',
        "aacute" => 'á',
        "agrave" => 'à',
        "acirc" => 'â',
        "iacute" => 'í',
        "oacute" => 'ó',
        "uacute" => 'ú',
        "ntilde" => 'ñ',
        "ccedil" => 'ç',
        "aring" => 'å',
        "oslash" => 'ø',
        "aelig" => 'æ',
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Styles.

/// Block properties an element sets for what it contains.
#[derive(Clone, Copy, Default)]
struct BlockStyle {
    align: Option<Align>,
    /// Extra left indent, twips.
    indent: i32,
    pre: bool,
    quote: bool,
}

/// Most open elements kept track of. Every piece of text looks at each of them for its
/// style, so a crafted body nested tens of thousands deep would take minutes; elements
/// opened past this are read for their text only.
const MAX_DEPTH: usize = 256;
/// Most tables kept inside one another. A table opened deeper has its rows and cells added
/// to the one around it.
const MAX_TABLE_DEPTH: usize = 32;

struct Frame {
    tag: String,
    run: RunStyle,
    block: BlockStyle,
    hidden: bool,
    link: Option<String>,
    anchor_id: Option<usize>,
    heading_emitted: bool,
}

/// A CSS length in twips.
fn css_twips(v: &str) -> Option<i32> {
    let v = v.trim().to_ascii_lowercase();
    let num = |unit: &str| v.strip_suffix(unit).and_then(|n| n.trim().parse::<f32>().ok());
    let tw = num("pt")
        .map(|n| n * 20.0)
        .or_else(|| num("px").map(|n| n * 15.0))
        .or_else(|| num("in").map(|n| n * 1440.0))
        .or_else(|| num("cm").map(|n| n * 567.0))
        .or_else(|| num("mm").map(|n| n * 56.7))
        .or_else(|| num("em").map(|n| n * 220.0))
        .or_else(|| v.parse::<f32>().ok().filter(|n| *n == 0.0))?;
    Some(tw.round() as i32)
}

/// A colour as CSS or old HTML writes it.
pub fn color(v: &str) -> Option<Color> {
    let v = v.trim().to_ascii_lowercase();
    if let Some(h) = v.strip_prefix('#') {
        return match h.len() {
            6 => u32::from_str_radix(h, 16).ok().map(Color::hex),
            3 => {
                let n = u32::from_str_radix(h, 16).ok()?;
                let (r, g, b) = ((n >> 8) & 0xF, (n >> 4) & 0xF, n & 0xF);
                Some(Color::hex((r * 17) << 16 | (g * 17) << 8 | (b * 17)))
            }
            _ => None,
        };
    }
    if let Some(args) = v.strip_prefix("rgb(").or_else(|| v.strip_prefix("rgba(")) {
        let n: Vec<u8> = args.trim_end_matches(')').split(',').take(3).filter_map(|p| p.trim().parse::<f32>().ok()).map(|f| f.clamp(0.0, 255.0) as u8).collect();
        return (n.len() == 3).then(|| Color { r: n[0], g: n[1], b: n[2] });
    }
    Some(Color::hex(match v.as_str() {
        "black" | "windowtext" => 0x000000,
        "white" => 0xFFFFFF,
        "red" => 0xFF0000,
        "green" => 0x008000,
        "blue" => 0x0000FF,
        "navy" => 0x000080,
        "maroon" => 0x800000,
        "purple" => 0x800080,
        "teal" => 0x008080,
        "olive" => 0x808000,
        "gray" | "grey" => 0x808080,
        "silver" => 0xC0C0C0,
        "orange" => 0xFFA500,
        "yellow" => 0xFFFF00,
        "lime" => 0x00FF00,
        "aqua" | "cyan" => 0x00FFFF,
        "fuchsia" | "magenta" => 0xFF00FF,
        "darkblue" => 0x00008B,
        "darkred" => 0x8B0000,
        "darkgreen" => 0x006400,
        "darkgray" | "darkgrey" => 0xA9A9A9,
        "lightgray" | "lightgrey" => 0xD3D3D3,
        _ => return None,
    }))
}

fn declarations(style: &str) -> impl Iterator<Item = (String, &str)> {
    style.split(';').filter_map(|d| {
        let (k, v) = d.split_once(':')?;
        Some((k.trim().to_ascii_lowercase(), v.trim().trim_end_matches("!important").trim()))
    })
}

fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// A pixel size from an attribute ("120", "120px"); percentages are not sizes.
fn px_attr(v: Option<&str>) -> Option<i32> {
    let v = v?.trim().trim_end_matches("px");
    v.parse::<f32>().ok().filter(|n| *n > 0.0).map(|n| n.round() as i32)
}

// ---------------------------------------------------------------------------------------------
// The builder.

struct ListState {
    ordered: bool,
    next: i64,
    kind: char,
}

struct TableBuild {
    rows: Vec<Vec<Cell>>,
    /// Widths from the cells, per row: px (`Some(px)`), percent (`Some(-pct)`), or unknown.
    widths: Vec<Vec<(usize, Option<i32>)>>,
    borders: bool,
    has_header: bool,
    /// The frame depth where the table started.
    depth: usize,
    cell: Option<CellBuild>,
    in_row: bool,
}

struct CellBuild {
    span: usize,
    shade: Option<Color>,
    width: Option<i32>,
    /// Blocks of the enclosing container while this cell collects its own.
    outer: Vec<Block>,
    depth: usize,
    bold: bool,
}

struct Builder<'a> {
    size_of: &'a mut dyn FnMut(&str) -> Option<(i32, i32)>,
    /// This body's characters: each email body has its own.
    budget: Budget,
    /// Blocks of the current container (the body, or the open cell).
    blocks: Vec<Block>,
    frames: Vec<Frame>,
    lists: Vec<ListState>,
    tables: Vec<TableBuild>,
    /// Tables open past [`MAX_TABLE_DEPTH`], so their end tags close nothing.
    tables_skipped: usize,
    para: Para,
    /// Paragraph margins from the element that opened it.
    para_open: bool,
    space: bool,
    data_pictures: Vec<Vec<u8>>,
    /// Names the picture a relative `src` points at (see [`page_blocks`]); email has none.
    local: Option<&'a mut dyn FnMut(&str) -> Option<String>>,
    /// Optional theme palette for standalone HTML pages (`None` for emails and EPUBs).
    pal: Option<Palette>,
    /// Monotonic id for `<a href=...>` elements so leading whitespace before a link stays outside it.
    anchor_seq: usize,
    last_inline_anchor: Option<usize>,
}

impl<'a> Builder<'a> {
    fn new(size_of: &'a mut dyn FnMut(&str) -> Option<(i32, i32)>) -> Self {
        Builder {
            size_of,
            budget: Budget::default(),
            blocks: Vec::new(),
            frames: Vec::new(),
            lists: Vec::new(),
            tables: Vec::new(),
            tables_skipped: 0,
            para: Para::default(),
            para_open: false,
            space: false,
            data_pictures: Vec::new(),
            local: None,
            pal: None,
            anchor_seq: 0,
            last_inline_anchor: None,
        }
    }

    fn push_frame(&mut self, frame: Frame) {
        if self.frames.len() < MAX_DEPTH {
            self.frames.push(frame);
        }
    }

    fn run(&self) -> RunStyle {
        self.frames.iter().rev().fold(RunStyle::default(), |acc, f| acc.over(f.run))
    }

    fn run_without_anchor(&self) -> RunStyle {
        self.frames
            .iter()
            .rev()
            .filter(|f| f.tag != "a")
            .fold(RunStyle::default(), |acc, f| acc.over(f.run))
    }

    fn active_link(&self) -> Option<&str> {
        self.frames.iter().rev().find(|f| f.tag == "a").and_then(|f| f.link.as_deref())
    }

    fn active_anchor_id(&self) -> Option<usize> {
        self.frames.iter().rev().find(|f| f.tag == "a").and_then(|f| f.anchor_id)
    }

    fn prev_link(&self) -> Option<&str> {
        let last_idx = self.para.inlines.len().checked_sub(1)?;
        self.para.links.last().filter(|(i, _)| *i == last_idx).map(|(_, u)| u.as_str())
    }

    fn block(&self) -> BlockStyle {
        let mut b = BlockStyle::default();
        for f in &self.frames {
            b.indent += f.block.indent;
            if f.block.align.is_some() {
                b.align = f.block.align;
            }
            b.pre |= f.block.pre;
            b.quote |= f.block.quote;
        }
        b
    }

    fn apply_para_theme(&self, para: &mut Para, b: BlockStyle) {
        if let Some(pal) = self.pal {
            if b.pre {
                para.bg = Some(pal.code_bg);
            } else if b.quote {
                para.quote_bar = Some(if pal.dark { pal.freeze } else { pal.accent });
                para.bg = Some(pal.panel);
            }
        }
    }

    fn hidden(&self) -> bool {
        self.frames.iter().any(|f| f.hidden)
    }

    fn has_content(&self) -> bool {
        !self.para.inlines.is_empty()
    }

    /// Ends the paragraph being filled, if it has anything in it.
    fn flush(&mut self) {
        let para = std::mem::take(&mut self.para);
        self.space = false;
        self.para_open = false;
        self.last_inline_anchor = None;
        if para.inlines.is_empty() && para.label.is_none() {
            return;
        }
        // Trailing spaces and breaks add nothing.
        let mut para = para;
        while matches!(para.inlines.last(), Some(Inline::Break)) && para.inlines.len() > 1 {
            para.inlines.pop();
        }
        if para.heading.is_none() {
            if let Some(frame) = self.frames.iter_mut().rev().find(|f| heading_tag_level(&f.tag).is_some()) {
                if !frame.heading_emitted {
                    if let Some(level) = heading_tag_level(&frame.tag) {
                        let title = para_plain_text(&para);
                        if !title.is_empty() {
                            frame.heading_emitted = true;
                            para.heading = Some((level, title));
                            if level == 1 {
                                if let Some(pal) = self.pal {
                                    para.rule_below = Some(pal.rule);
                                }
                            }
                        }
                    }
                }
            }
        }
        self.blocks.push(Block::Para(para));
    }

    /// Starts a paragraph with these margins (twips) for the next content.
    fn open_para(&mut self, before: i32, after: i32) {
        self.flush();
        let b = self.block();
        let mut para = Para { before, after, indent: b.indent, align: b.align.unwrap_or_default(), mark: self.run(), ..Para::default() };
        self.apply_para_theme(&mut para, b);
        self.para = para;
        self.para_open = true;
    }

    fn ensure_para(&mut self) {
        if !self.para_open && self.para.inlines.is_empty() {
            let b = self.block();
            let mut para = Para { indent: b.indent, align: b.align.unwrap_or_default(), mark: self.run(), ..Para::default() };
            self.apply_para_theme(&mut para, b);
            self.para = para;
            self.para_open = true;
        }
    }

    fn push_text_styled(&mut self, t: &str, style: RunStyle, cur_url: Option<String>, anchor_id: Option<usize>) {
        let t = self.budget.text(t);
        if t.is_empty() {
            return;
        }
        let same_url = self.prev_link() == cur_url.as_deref();
        match self.para.inlines.last_mut() {
            Some(Inline::Text(s, st)) if *st == style && same_url => s.push_str(t),
            _ => {
                let idx = self.para.inlines.len();
                self.para.inlines.push(Inline::Text(t.to_string(), style));
                if let Some(url) = cur_url {
                    self.para.links.push((idx, url));
                }
            }
        }
        self.last_inline_anchor = anchor_id;
    }

    fn push_text(&mut self, t: &str) {
        let style = self.run();
        let cur_url = self.active_link().map(str::to_string);
        let anchor_id = self.active_anchor_id();
        self.push_text_styled(t, style, cur_url, anchor_id);
    }

    fn text(&mut self, t: &str) {
        if self.hidden() {
            return;
        }
        // Whitespace between table cells is not content.
        if self.tables.last().is_some_and(|tb| tb.cell.is_none()) && t.trim().is_empty() {
            return;
        }
        if self.block().pre {
            self.ensure_para();
            for (i, line) in t.split('\n').enumerate() {
                if i > 0 {
                    self.para.inlines.push(Inline::Break);
                }
                let line = line.trim_end_matches('\r').replace('\t', "    ");
                if !line.is_empty() {
                    self.push_text(&line);
                }
            }
            return;
        }
        let mut out = String::new();
        for c in t.chars() {
            if c.is_whitespace() && c != '\u{A0}' {
                self.space = true;
                continue;
            }
            if self.space {
                let after_break = out.is_empty() && matches!(self.para.inlines.last(), Some(Inline::Break));
                if (self.has_content() || !out.is_empty()) && !after_break {
                    let active_anchor = self.active_anchor_id();
                    if out.is_empty() && active_anchor.is_some() && self.last_inline_anchor != active_anchor {
                        self.ensure_para();
                        let outer_style = self.run_without_anchor();
                        self.push_text_styled(" ", outer_style, None, None);
                    } else {
                        out.push(' ');
                    }
                }
                self.space = false;
            }
            out.push(c);
        }
        if !out.is_empty() {
            self.ensure_para();
            self.push_text(&out);
        }
    }

    fn start(&mut self, name: &str, attrs: &[(String, String)]) {
        let style = attr(attrs, "style").unwrap_or("");
        let mut run = RunStyle::default();
        let mut block = BlockStyle::default();
        let mut hidden = RAW.contains(&name);
        let mut link: Option<String> = None;
        let mut anchor_id: Option<usize> = None;
        let mut margins: (Option<i32>, Option<i32>, Option<i32>) = (None, None, None); // top, bottom, left
        let mut shade = None;
        let mut border = false;
        let mut width_css = None;

        for (k, v) in declarations(style) {
            match k.as_str() {
                "color" => run.color = color(v),
                "font-weight" => run.bold = Some(v == "bold" || v == "bolder" || v.parse::<u32>().is_ok_and(|n| n >= 600)),
                "font-style" => run.italic = Some(v == "italic" || v == "oblique"),
                "text-decoration" | "text-decoration-line" => {
                    run.underline = Some(v.contains("underline"));
                    if v.contains("line-through") {
                        run.strike = Some(true);
                    }
                }
                "font-size" => run.size_pt = font_size(v, self.run().size_pt),
                "font-family" => run.family = Some(family_for(v.split(',').next().unwrap_or(v).trim_matches(['"', '\'', ' ']))),
                "text-align" => block.align = align(v),
                "display" if v == "none" => hidden = true,
                "mso-hide" if v == "all" => hidden = true,
                "visibility" if v == "hidden" => hidden = true,
                "background" | "background-color" => shade = v.split_whitespace().find_map(color),
                "margin" => {
                    let parts: Vec<Option<i32>> = v.split_whitespace().map(css_twips).collect();
                    let (t, r_, b, l) = match parts.len() {
                        1 => (parts[0], parts[0], parts[0], parts[0]),
                        2 => (parts[0], parts[1], parts[0], parts[1]),
                        3 => (parts[0], parts[1], parts[2], parts[1]),
                        4 => (parts[0], parts[1], parts[2], parts[3]),
                        _ => (None, None, None, None),
                    };
                    let _ = r_;
                    margins = (t, b, l);
                }
                "margin-top" => margins.0 = css_twips(v),
                "margin-bottom" => margins.1 = css_twips(v),
                "margin-left" => margins.2 = css_twips(v),
                "width" => width_css = Some(v.to_string()),
                k if k.starts_with("border") && v.contains("solid") && !v.contains("none") => border = true,
                _ => {}
            }
        }
        if let Some(a) = attr(attrs, "align").and_then(align) {
            if matches!(name, "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "td" | "th" | "center") {
                block.align = Some(a);
            }
        }
        if attr(attrs, "hidden").is_some() {
            hidden = true;
        }
        let mso = attr(attrs, "class").is_some_and(|c| c.to_ascii_lowercase().starts_with("mso"));

        match name {
            "b" | "strong" => run.bold = run.bold.or(Some(true)),
            "i" | "em" | "cite" | "dfn" | "var" => run.italic = run.italic.or(Some(true)),
            "u" | "ins" => run.underline = run.underline.or(Some(true)),
            "s" | "del" | "strike" => run.strike = run.strike.or(Some(true)),
            "code" | "tt" | "kbd" | "samp" => {
                run.family = run.family.or(Some(crate::documents::Family::Mono));
                if let Some(pal) = self.pal {
                    if !self.block().pre {
                        run.bg = run.bg.or(Some(pal.code_bg));
                        run.color = run.color.or(Some(pal.code));
                        run.size_pt = run.size_pt.or(Some(10.0));
                    }
                }
            }
            "pre" => {
                run.family = run.family.or(Some(crate::documents::Family::Mono));
                block.pre = true;
                if self.pal.is_some() {
                    run.size_pt = run.size_pt.or(Some(10.0));
                }
            }
            "small" | "sub" | "sup" => run.size_pt = run.size_pt.or(Some(self.run().size_pt.unwrap_or(11.0) * 0.83)),
            "big" => run.size_pt = run.size_pt.or(Some(self.run().size_pt.unwrap_or(11.0) * 1.2)),
            "a" if attr(attrs, "href").is_some() => {
                link = attr(attrs, "href").and_then(external_http_url);
                if link.is_some() {
                    let link_col = self.pal.map_or(LINK, |p| p.link);
                    run.color = run.color.or(Some(link_col));
                    run.underline = run.underline.or(Some(true));
                    self.anchor_seq += 1;
                    anchor_id = Some(self.anchor_seq);
                }
            }
            "font" => {
                if let Some(c) = attr(attrs, "color").and_then(color) {
                    run.color = Some(c);
                }
                if let Some(f) = attr(attrs, "face") {
                    run.family = Some(family_for(f.split(',').next().unwrap_or(f)));
                }
                if let Some(n) = attr(attrs, "size").and_then(|s| s.trim().parse::<i32>().ok()) {
                    const PT: [f32; 7] = [7.5, 10.0, 12.0, 13.5, 18.0, 24.0, 36.0];
                    run.size_pt = Some(PT[(n.clamp(1, 7) - 1) as usize]);
                }
            }
            "center" => block.align = Some(Align::Center),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                const PT: [f32; 6] = [18.0, 15.0, 13.0, 12.0, 11.0, 10.0];
                let level = (name.as_bytes()[1] - b'1') as usize;
                run.bold = run.bold.or(Some(true));
                run.size_pt = run.size_pt.or(Some(PT[level]));
            }
            "th" => run.bold = run.bold.or(Some(true)),
            "blockquote" => {
                block.quote = true;
                if self.pal.is_none() {
                    block.indent += QUOTE_INDENT;
                } else if self.block().quote {
                    block.indent += LIST_INDENT;
                }
            }
            "body" => {}
            _ => {}
        }
        // Precompute cell shade (only `<td>`/`<th>` inside a table actually paint `shade`).
        let cell_shade = if matches!(name, "td" | "th") && !self.tables.is_empty() {
            let mut cs = shade.or_else(|| attr(attrs, "bgcolor").and_then(color));
            if self.pal.is_some_and(|p| p.dark) && cs.is_some_and(|c| color_luma(c) > 0.70) {
                cs = None;
            }
            if name == "th" {
                if let Some(pal) = self.pal {
                    cs = cs.or(Some(pal.code_bg));
                }
            }
            cs
        } else {
            None
        };
        // Guard text contrast against the ACTUAL painted surface (cell shade if inside a shaded
        // table cell, otherwise the document paper) in both light and dark modes so discarded
        // non-cell dark backgrounds never leave invisible white-on-white text.
        if let Some(fg) = run.color {
            let actual_bg = if matches!(name, "td" | "th") {
                cell_shade
            } else {
                self.tables.last().and_then(|t| t.cell.as_ref()).and_then(|c| c.shade)
            }
            .unwrap_or_else(|| self.pal.map_or(Color::WHITE, |p| p.paper));
            let bg_luma = color_luma(actual_bg);
            let fg_luma = color_luma(fg);
            if (bg_luma > 0.65 && fg_luma > 0.82) || (bg_luma < 0.35 && fg_luma < 0.30) {
                run.color = None;
            }
        }
        if let (Some(l), true) = (margins.2, matches!(name, "p" | "div" | "blockquote" | "ul" | "ol")) {
            if name != "blockquote" {
                block.indent += l.max(0);
            } else {
                block.indent = l.max(0);
            }
        }

        // Structure before the frame is pushed, so the new paragraph takes the outer style
        // only where it should.
        match name {
            "br" => {
                if !self.hidden() {
                    self.ensure_para();
                    self.para.inlines.push(Inline::Break);
                    self.space = false;
                }
            }
            "hr" => {
                if !self.hidden() {
                    self.flush();
                    self.blocks.push(Block::Rule);
                }
            }
            "img" => {
                if !self.hidden() && !hidden {
                    self.image(attrs, style);
                }
            }
            "table" if self.tables.len() >= MAX_TABLE_DEPTH => self.tables_skipped += 1,
            "table" => {
                self.flush();
                let b = attr(attrs, "border").and_then(|b| b.trim().parse::<i32>().ok()).unwrap_or(0) > 0;
                self.tables.push(TableBuild {
                    rows: Vec::new(),
                    widths: Vec::new(),
                    borders: b || border,
                    has_header: false,
                    depth: self.frames.len(),
                    cell: None,
                    in_row: false,
                });
            }
            "tr" => {
                self.close_cell();
                if let Some(t) = self.tables.last_mut() {
                    if t.in_row {
                        t.in_row = false;
                    }
                    t.rows.push(Vec::new());
                    t.widths.push(Vec::new());
                    t.in_row = true;
                }
            }
            "td" | "th" => {
                self.close_cell();
                if self.tables.is_empty() {
                    // A stray cell: treat as a paragraph break.
                    self.flush();
                } else {
                    self.flush();
                    let span = attr(attrs, "colspan").and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(1).clamp(1, 64);
                    let width = width_of(attr(attrs, "width")).or_else(|| width_css.as_deref().and_then(|w| width_of(Some(w))));
                    let outer = std::mem::take(&mut self.blocks);
                    let depth = self.frames.len();
                    if let Some(t) = self.tables.last_mut() {
                        if !t.in_row {
                            t.rows.push(Vec::new());
                            t.widths.push(Vec::new());
                            t.in_row = true;
                        }
                        t.borders |= border;
                        t.has_header |= name == "th";
                        t.cell = Some(CellBuild { span, shade: cell_shade, width, outer, depth, bold: name == "th" });
                    }
                }
            }
            "ul" | "ol" => {
                self.flush();
                let kind = attr(attrs, "type").and_then(|t| t.chars().next()).unwrap_or('1');
                let start = attr(attrs, "start").and_then(|s| s.trim().parse().ok()).unwrap_or(1);
                self.lists.push(ListState { ordered: name == "ol", next: start, kind });
                block.indent += LIST_INDENT;
            }
            "li" => {
                self.flush();
            }
            "p" => {
                let default_after = if mso { 0 } else { PARA_AFTER };
                let (t, b, _) = margins;
                // Opened after the frame, below.
                self.flush();
                self.push_frame(Frame { tag: name.to_string(), run, block, hidden, link, anchor_id, heading_emitted: false });
                self.open_para(t.unwrap_or(0).max(0), b.unwrap_or(default_after).max(0));
                return;
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush();
                self.push_frame(Frame { tag: name.to_string(), run, block, hidden, link, anchor_id, heading_emitted: false });
                self.open_para(margins.0.unwrap_or(180), margins.1.unwrap_or(80));
                return;
            }
            "div" | "blockquote" | "center" | "address" | "section" | "article" | "header" | "footer" | "main" | "nav"
            | "aside" | "figure" | "figcaption" | "dl" | "dt" | "dd" | "form" | "fieldset" | "pre" | "caption" => {
                self.flush();
                if name == "dd" {
                    block.indent += QUOTE_INDENT;
                }
                if name == "blockquote" || name == "pre" {
                    self.push_frame(Frame { tag: name.to_string(), run, block, hidden, link, anchor_id, heading_emitted: false });
                    self.open_para(margins.0.unwrap_or(60), margins.1.unwrap_or(60));
                    if name == "blockquote" {
                        // Blockquote content starts its own paragraphs; this one only sets spacing.
                        self.para_open = false;
                    }
                    return;
                }
            }
            _ => {}
        }
        if VOID.contains(&name) {
            return;
        }
        self.push_frame(Frame { tag: name.to_string(), run, block, hidden, link, anchor_id, heading_emitted: false });
        if name == "li" {
            let label = self.list_label();
            let b = self.block();
            let mut para = Para {
                indent: b.indent,
                hanging: LIST_INDENT,
                align: b.align.unwrap_or_default(),
                mark: self.run(),
                label: label.map(|l| (l, self.run())),
                ..Para::default()
            };
            self.apply_para_theme(&mut para, b);
            self.para = para;
            self.para_open = true;
        }
        if let Some(c) = self.tables.last_mut().and_then(|t| t.cell.as_mut()) {
            if c.bold && name == "th" {
                c.bold = false;
            }
        }
    }

    fn list_label(&mut self) -> Option<String> {
        let depth = self.lists.len();
        let l = self.lists.last_mut()?;
        if !l.ordered {
            return Some(labels::depth_bullet(depth).to_string());
        }
        let n = l.next;
        l.next += 1;
        Some(match l.kind {
            'a' => format!("{}.", labels::alpha(n).to_ascii_lowercase()),
            'A' => format!("{}.", labels::alpha(n)),
            'i' => format!("{}.", labels::roman(n).to_ascii_lowercase()),
            'I' => format!("{}.", labels::roman(n)),
            _ => format!("{n}."),
        })
    }

    fn image(&mut self, attrs: &[(String, String)], style: &str) {
        let src = attr(attrs, "src").unwrap_or("").trim();
        let mut w = px_attr(attr(attrs, "width"));
        let mut h = px_attr(attr(attrs, "height"));
        for (k, v) in declarations(style) {
            match k.as_str() {
                "width" => w = css_twips(v).map(|t| t / 15).filter(|n| *n > 0).or(w),
                "height" => h = css_twips(v).map(|t| t / 15).filter(|n| *n > 0).or(h),
                _ => {}
            }
        }
        // `get`: a name in another script may not have a character boundary where a scheme would end.
        let scheme = |s: &str| src.len() > s.len() && src.get(..s.len()).is_some_and(|p| p.eq_ignore_ascii_case(s));
        let key = if scheme("cid:") {
            Some(format!("cid:{}", src[4..].to_ascii_lowercase()))
        } else if scheme("data:") {
            src.find(',').filter(|_| src[..src.find(',').unwrap()].contains("base64")).map(|comma| {
                let mut b = crate::documents::codec::transfer::Base64::default();
                let mut v = Vec::new();
                b.feed(&src.as_bytes()[comma + 1..], &mut v);
                self.data_pictures.push(v);
                format!("data:{}", self.data_pictures.len() - 1)
            })
        } else if scheme("file:") {
            self.local.as_mut().and_then(|f| f(src))
        } else if src.contains("://") || src.starts_with("//") {
            None
        } else {
            self.local.as_mut().and_then(|f| f(src))
        };
        let Some(key) = key else {
            // A remote picture: never fetched. Keep its space when it has a real size, else its alt text.
            match (w, h) {
                (Some(w), Some(h)) if w > 2 && h > 2 => {
                    self.ensure_para();
                    self.para.inlines.push(Inline::Placeholder { label: "Picture not downloaded", w, h });
                }
                _ => {
                    if let Some(alt) = attr(attrs, "alt").filter(|a| !a.trim().is_empty()) {
                        self.ensure_para();
                        let alt = format!("[{}]", alt.trim());
                        self.push_text(&alt);
                    }
                }
            }
            return;
        };
        let natural = if w.is_none() || h.is_none() {
            if let Some(i) = key.strip_prefix("data:").and_then(|n| n.parse::<usize>().ok()) {
                self.data_pictures.get(i).and_then(|b| picture::size(b))
            } else {
                (self.size_of)(&key)
            }
        } else {
            None
        };
        let (w, h) = match (w, h, natural) {
            (Some(w), Some(h), _) => (w, h),
            (Some(w), None, Some((nw, nh))) => (w, (w as i64 * nh as i64 / nw.max(1) as i64) as i32),
            (None, Some(h), Some((nw, nh))) => ((h as i64 * nw as i64 / nh.max(1) as i64) as i32, h),
            (None, None, Some(n)) => n,
            (Some(w), None, None) => (w, w * 2 / 3),
            (None, Some(h), None) => (h * 3 / 2, h),
            (None, None, None) => UNKNOWN_PICTURE,
        };
        if w <= 2 && h <= 2 {
            return; // a tracking pixel
        }
        self.ensure_para();
        self.para.inlines.push(Inline::Picture { key: Some(key), w: w.max(1), h: h.max(1) });
        self.space = false;
    }

    /// Ends the open cell of the innermost table, if any.
    fn close_cell(&mut self) {
        let Some(t) = self.tables.last() else { return };
        if t.cell.is_none() {
            return;
        }
        self.flush();
        let t = self.tables.last_mut().expect("checked above");
        let c = t.cell.take().expect("checked above");
        let blocks = std::mem::replace(&mut self.blocks, c.outer);
        if self.frames.len() > c.depth {
            self.frames.truncate(c.depth);
        }
        if t.rows.is_empty() {
            t.rows.push(Vec::new());
            t.widths.push(Vec::new());
        }
        t.rows.last_mut().expect("pushed above").push(Cell { span: c.span, shade: c.shade, blocks });
        t.widths.last_mut().expect("pushed above").push((c.span, c.width));
    }

    fn close_table(&mut self) {
        self.close_cell();
        let Some(t) = self.tables.pop() else { return };
        if self.frames.len() > t.depth {
            self.frames.truncate(t.depth);
        }
        let rows: Vec<Vec<Cell>> = t.rows.into_iter().filter(|r| !r.is_empty()).collect();
        if rows.is_empty() {
            return;
        }
        let grid = grid(&t.widths);
        // A layout table with one cell is just its content.
        if rows.len() == 1 && rows[0].len() == 1 && !t.borders && rows[0][0].shade.is_none() {
            let cell = rows.into_iter().next().and_then(|r| r.into_iter().next()).expect("one cell");
            self.blocks.extend(cell.blocks);
            return;
        }
        let three_line = self.pal.is_some() && !t.borders && t.has_header;
        self.blocks.push(Block::Table(Table { grid, rows, borders: t.borders, three_line }));
    }

    fn end(&mut self, name: &str, void: bool) {
        if void {
            return;
        }
        match name {
            "table" if self.tables_skipped > 0 => {
                self.tables_skipped -= 1;
                return;
            }
            "table" => {
                self.close_table();
                return;
            }
            "td" | "th" => {
                self.close_cell();
                return;
            }
            "tr" => {
                self.close_cell();
                if let Some(t) = self.tables.last_mut() {
                    t.in_row = false;
                }
                return;
            }
            _ => {}
        }
        // Pop back to the matching element, but never out of the open cell.
        let floor = self.tables.last().map_or(0, |t| t.cell.as_ref().map_or(t.depth, |c| c.depth));
        let Some(pos) = self.frames.iter().rposition(|f| f.tag == name) else { return };
        if pos < floor {
            return;
        }
        let block_level = matches!(
            name,
            "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "blockquote" | "pre" | "center" | "address"
                | "section" | "article" | "header" | "footer" | "main" | "nav" | "aside" | "figure" | "figcaption"
                | "dl" | "dt" | "dd" | "form" | "fieldset" | "caption"
        );
        if block_level {
            self.flush();
        }
        self.frames.truncate(pos);
        if name == "ul" || name == "ol" {
            self.flush();
            self.lists.pop();
        }
    }

    fn end_all(&mut self) {
        while !self.tables.is_empty() {
            self.close_table();
        }
        self.flush();
    }

    fn finish(mut self) -> Parsed {
        self.end_all();
        let Flowed { blocks, .. } = self.budget.finish(self.blocks);
        Parsed { blocks, data_pictures: self.data_pictures }
    }
}

fn heading_tag_level(tag: &str) -> Option<u8> {
    match tag {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn para_plain_text(para: &Para) -> String {
    let mut out = String::new();
    for inl in &para.inlines {
        match inl {
            Inline::Text(t, _) => out.push_str(t),
            Inline::Break => {
                if !out.ends_with(' ') && !out.is_empty() {
                    out.push(' ');
                }
            }
            Inline::Picture { .. } | Inline::Placeholder { .. } => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keeps only `http://` and `https://` links for safe external browser opening, normalizing
/// the scheme to lowercase.
fn external_http_url(raw: &str) -> Option<String> {
    let url = raw.trim();
    if url.len() <= 8 {
        return None;
    }
    if url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
        Some(format!("http://{}", &url[7..]))
    } else if url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
        Some(format!("https://{}", &url[8..]))
    } else {
        None
    }
}

fn color_luma(c: Color) -> f32 {
    (0.299 * c.r as f32 + 0.587 * c.g as f32 + 0.114 * c.b as f32) / 255.0
}

fn align(v: &str) -> Option<Align> {
    match v.trim().to_ascii_lowercase().as_str() {
        "center" | "middle" => Some(Align::Center),
        "right" | "end" => Some(Align::Right),
        "left" | "start" | "justify" => Some(Align::Left),
        _ => None,
    }
}

fn font_size(v: &str, current: Option<f32>) -> Option<f32> {
    let v = v.trim().to_ascii_lowercase();
    let cur = current.unwrap_or(11.0);
    if let Some(n) = v.strip_suffix('%').and_then(|n| n.parse::<f32>().ok()) {
        return Some(cur * n / 100.0);
    }
    if let Some(n) = v.strip_suffix("em").and_then(|n| n.parse::<f32>().ok()) {
        return Some(cur * n);
    }
    let named = match v.as_str() {
        "xx-small" => Some(7.0),
        "x-small" => Some(7.5),
        "small" => Some(10.0),
        "medium" => Some(12.0),
        "large" => Some(13.5),
        "x-large" => Some(18.0),
        "xx-large" => Some(24.0),
        "smaller" => Some(cur * 0.83),
        "larger" => Some(cur * 1.2),
        _ => None,
    };
    named.or_else(|| css_twips(&v).map(|tw| tw as f32 / 20.0)).filter(|pt| *pt >= 1.0).map(|pt| pt.min(72.0))
}

/// A cell width: `Some(px)`, or `Some(-percent)`.
fn width_of(v: Option<&str>) -> Option<i32> {
    let v = v?.trim();
    if let Some(p) = v.strip_suffix('%') {
        return p.trim().parse::<f32>().ok().filter(|p| *p > 0.0).map(|p| -(p.round() as i32));
    }
    if let Some(tw) = css_twips(v) {
        return Some(tw / 15).filter(|n| *n > 0);
    }
    px_attr(Some(v))
}

/// Column widths in twips from the first row whose cells all say how wide they are, in one
/// unit. Percentages become shares of a width wider than any window, so they stretch to fit.
fn grid(widths: &[Vec<(usize, Option<i32>)>]) -> Vec<i32> {
    for row in widths {
        if row.is_empty() || row.iter().any(|(_, w)| w.is_none()) {
            continue;
        }
        let pct = row.iter().all(|(_, w)| w.is_some_and(|w| w < 0));
        let px = row.iter().all(|(_, w)| w.is_some_and(|w| w > 0));
        if !(pct || px) {
            continue;
        }
        let mut g = Vec::new();
        for (span, w) in row {
            let w = w.expect("checked above");
            let tw = if pct { -w * 1000 } else { w * 15 };
            for _ in 0..*span {
                g.push(tw / *span as i32);
            }
        }
        return g;
    }
    Vec::new()
}


#[cfg(test)]
mod tests {
    use super::*;

    fn texts(blocks: &[Block]) -> Vec<String> {
        let mut out = Vec::new();
        for b in blocks {
            match b {
                Block::Para(p) => out.push(
                    p.inlines
                        .iter()
                        .map(|i| match i {
                            Inline::Text(t, _) => t.clone(),
                            Inline::Break => "\n".to_string(),
                            Inline::Picture { .. } => "[pic]".to_string(),
                            Inline::Placeholder { label, .. } => format!("[{label}]"),
                        })
                        .collect(),
                ),
                Block::Table(t) => {
                    for r in &t.rows {
                        for c in r {
                            out.extend(texts(&c.blocks).into_iter().map(|t| format!("|{t}")));
                        }
                    }
                }
                Block::Rule => out.push("---".to_string()),
                Block::CodeBox { raw, .. } => out.push(raw.clone()),
                Block::ThinkBox { body, .. } => out.extend(texts(body)),
                Block::Diagram(d) => out.push(d.raw.clone()),
            }
        }
        out
    }

    fn parse(h: &str) -> Vec<String> {
        texts(&blocks(h, &mut |_| None).blocks)
    }

    fn table_depth(blocks: &[Block]) -> usize {
        blocks
            .iter()
            .map(|b| match b {
                Block::Table(t) => 1 + t.rows.iter().flatten().map(|c| table_depth(&c.blocks)).max().unwrap_or(0),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn very_deep_nesting_is_read_quickly_and_flattened_past_a_limit() {
        // Every piece of text looks at each element around it, so 20,000 levels with a word
        // at each would be 200 million looks; past the limit the levels are not kept.
        let html = "<div><blockquote><table><tr><td>word ".repeat(5_000) + "end";
        let started = std::time::Instant::now();
        let parsed = blocks(&html, &mut |_| None).blocks;
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
        assert!(table_depth(&parsed) <= MAX_TABLE_DEPTH, "{}", table_depth(&parsed));
        let all = texts(&parsed).concat();
        assert_eq!(all.matches("word").count(), 5_000);
        assert!(all.contains("end"));
    }

    #[test]
    fn paragraphs_and_whitespace() {
        assert_eq!(parse("<html><head><title>x</title><style>p{}</style></head><body><p>Hello   <b>big</b>\n world</p><p>Two</p></body></html>"), vec!["Hello big world", "Two"]);
        assert_eq!(parse("a<br>b"), vec!["a\nb"]);
        assert_eq!(parse("<div>one</div><div>two</div>"), vec!["one", "two"]);
    }

    #[test]
    fn hidden_and_comments_are_dropped() {
        assert_eq!(parse("<!--[if mso]>x<![endif]--><span style='display:none'>pre</span>shown<script>bad()</script>"), vec!["shown"]);
    }

    #[test]
    fn styles_from_tags_and_css() {
        let p = blocks(
            "<p><b>bold</b> <span style='color:#ff0000;font-size:14pt'>red</span> <a href='https://example.com'>link</a> <a href='x'>inert</a></p>",
            &mut |_| None,
        );
        let Block::Para(para) = &p.blocks[0] else { panic!() };
        let styles: Vec<(&str, &RunStyle)> = para
            .inlines
            .iter()
            .filter_map(|i| if let Inline::Text(t, s) = i { Some((t.as_str(), s)) } else { None })
            .collect();
        assert_eq!(styles[0].1.bold, Some(true));
        assert!(styles.iter().any(|(_, s)| s.color == Some(Color::hex(0xFF0000)) && s.size_pt == Some(14.0)));
        assert!(styles.iter().any(|(t, s)| t.contains("link") && s.color == Some(LINK) && s.underline == Some(true)));
        assert!(styles.iter().any(|(t, s)| t.contains("inert") && s.color.is_none() && s.underline.is_none()));
    }

    #[test]
    fn lists_get_labels() {
        let p = blocks("<ol><li>one</li><li>two</li></ol><ul><li>dot</li></ul>", &mut |_| None);
        let labels: Vec<String> =
            p.blocks.iter().filter_map(|b| if let Block::Para(p) = b { p.label.as_ref().map(|l| l.0.clone()) } else { None }).collect();
        assert_eq!(labels, vec!["1.", "2.", "\u{2022}"]);
    }

    #[test]
    fn tables_and_cells() {
        let h = "<table border=1><tr><td>a</td><td>b</td></tr><tr><td colspan=2>c</td></tr></table>after";
        assert_eq!(parse(h), vec!["|a", "|b", "|c", "after"]);
        let p = blocks(h, &mut |_| None);
        let Block::Table(t) = &p.blocks[0] else { panic!() };
        assert!(t.borders);
        assert_eq!(t.rows[1][0].span, 2);
        // A one-cell layout table is unwrapped; unclosed cells are closed.
        assert_eq!(parse("<table><tr><td>only"), vec!["only"]);
    }

    #[test]
    fn pictures_inline_remote_and_tracking() {
        let mut asked = Vec::new();
        let p = blocks(
            "<img src='cid:Logo@X' width=100 height=50><img src='CID:sig'><img src='http://t/x.gif' width=1 height=1><img src='http://t/b.png' width=200 height=80><img src='http://t/c.png' alt='Chart'>",
            &mut |k| {
                asked.push(k.to_string());
                Some((30, 20))
            },
        );
        assert_eq!(asked, vec!["cid:sig"]);
        let Block::Para(para) = &p.blocks[0] else { panic!() };
        assert!(matches!(&para.inlines[0], Inline::Picture { key: Some(k), w: 100, h: 50 } if k == "cid:logo@x"));
        assert!(matches!(&para.inlines[1], Inline::Picture { w: 30, h: 20, .. }));
        assert!(matches!(&para.inlines[2], Inline::Placeholder { w: 200, h: 80, .. }));
        assert!(matches!(&para.inlines[3], Inline::Text(t, _) if t == "[Chart]"));
    }

    #[test]
    fn cid_references() {
        let c = cids("<img src=\"cid:image001.png@01D9\"> url(cid:bg)");
        assert!(c.contains("image001.png@01d9") && c.contains("bg"));
    }

    #[test]
    fn entities() {
        assert_eq!(decode_entities("a &amp; b &lt;&gt; &#233;&#x20AC;&nbsp;&bogus; &#150;"), "a & b <> é€\u{a0}&bogus; –");
    }

    #[test]
    fn headings_populate_para_heading_levels() {
        let p = blocks(
            "<h1>Main <em>Title</em></h1><h2>Sub<br>Heading</h2><h3>Section 3</h3><h6>Tiny</h6><h2>   </h2>",
            &mut |_| None,
        );
        let headings: Vec<(u8, String)> = p
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Para(para) => para.heading.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(
            headings,
            vec![
                (1, "Main Title".to_string()),
                (2, "Sub Heading".to_string()),
                (3, "Section 3".to_string()),
                (6, "Tiny".to_string()),
            ]
        );
    }

    #[test]
    fn external_http_links_populate_para_links_and_non_http_do_not() {
        let p = blocks(
            "<p>Visit <a href=\"https://example.com/docs\">Docs <b>Home</b></a> and <a href=\"HTTP://EXAMPLE.ORG/a\">Org</a> or <a href=\"javascript:alert(1)\">JS</a></p>",
            &mut |_| None,
        );
        let Block::Para(para) = &p.blocks[0] else { panic!("expected paragraph") };
        let linked: Vec<(&str, &str)> = para
            .links
            .iter()
            .filter_map(|(idx, url)| match para.inlines.get(*idx) {
                Some(Inline::Text(t, _)) => Some((t.as_str(), url.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            linked,
            vec![
                ("Docs", "https://example.com/docs"),
                (" Home", "https://example.com/docs"),
                ("Org", "http://EXAMPLE.ORG/a"),
            ]
        );
        assert!(para.links.windows(2).all(|w| w[0].0 < w[1].0), "links must be sorted ascending");
    }

    #[test]
    fn title_style_script_and_self_closing_raw_tags_are_skipped() {
        let html = "<html><head><title>Page Title</title><script src=\"a.js\"/><style>p{color:red}</style></head><body><p>Body Text</p></body></html>";
        assert_eq!(parse(html), vec!["Body Text"]);
        let html2 = "<title/><h1>Visible</h1><a href=\"https://example.com\"/>Plain";
        assert_eq!(parse(html2), vec!["Visible", "Plain"]);
    }

    #[test]
    fn raw_script_strings_svg_template_contrast_headings_and_file_images() {
        // Script containing `"</script>"` and `</script_fake>` must not leak JS; svg/template hidden.
        let html = "<script>const a = \"</script>\"; const b = \"</script_fake>\";</script>\
                    <svg><text>SVG_NOISE</text><svg><text>NESTED</text></svg></svg>\
                    <template><p>TPL_NOISE</p></template>\
                    <p>Clean Body</p>";
        assert_eq!(parse(html), vec!["Clean Body"]);

        // Light-mode contrast guard strips white text on non-cell dark div (whose shade is discarded),
        // while keeping white text inside a dark-shaded table cell.
        let p = blocks(
            "<div style='background:#111;color:#fff'>Readable</div>\
             <table><tr><td style='background:#111;color:#fff'>DarkCell</td></tr></table>",
            &mut |_| None,
        );
        let Block::Para(div_p) = &p.blocks[0] else { panic!("div para") };
        let Inline::Text(_, div_st) = &div_p.inlines[0] else { panic!("div text") };
        assert_eq!(div_st.color, None, "white text on light paper must be stripped");
        let Block::Table(tbl) = &p.blocks[1] else { panic!("table") };
        let Block::Para(cell_p) = &tbl.rows[0][0].blocks[0] else { panic!("cell para") };
        let Inline::Text(_, cell_st) = &cell_p.inlines[0] else { panic!("cell text") };
        assert_eq!(cell_st.color, Some(Color::WHITE), "white text on dark cell shade must stay white");

        // At most one outline entry per <h1..h6> frame even with inner block tags.
        let hp = blocks("<h1><div>Main</div><div>Sub</div></h1>", &mut |_| None);
        let headings: Vec<_> = hp
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Para(para) => para.heading.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(headings, vec![(1, "Main".to_string())]);

        // `file://` image URLs pass through the `local` resolver.
        let mut seen = Vec::new();
        let (blks, _) = page_blocks(
            "<img src='file:///C:/docs/pic.png' width=40 height=30>",
            Budget::default(),
            &mut |_| None,
            &mut |src| {
                seen.push(src.to_string());
                Some("resolved:pic.png".to_string())
            },
        );
        assert_eq!(seen, vec!["file:///C:/docs/pic.png"]);
        let Block::Para(img_p) = &blks[0] else { panic!("img para") };
        assert!(matches!(&img_p.inlines[0], Inline::Picture { key: Some(k), .. } if k == "resolved:pic.png"));
    }
}
