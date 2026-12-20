//! Pure-Rust LaTeX math parser and native vector renderer for QView's flow engine.
//!
//! - [`format_inline_latex`] converts inline `$...$` expressions into crisp Unicode math
//!   text (Greek letters, mathematical operators, blackboard bold, superscripts/subscripts,
//!   roots and compact fractions) for seamless paragraph flow.
//! - [`render_display`] parses display `$$...$$` equations into a TeX AST, computes exact
//!   2D `(width, ascent, descent)` bounding boxes, and emits native [`Item::Text`],
//!   [`Item::Fill`], and [`Item::Shape`] primitives (fraction bars, vector square roots,
//!   stacked limits on big operators, stretchy delimiters, matrices and multi-line equations).

use std::sync::Arc;

use super::{
    theme::{Palette, UiColors},
    Align, Brush, Color, Dash, Family, Item, Measure, Pen, Rect, Seg, TextStyle, Vector,
};

/// Maximum AST recursion depth to guard against malformed or adversarial input.
const MAX_DEPTH: usize = 32;
/// Maximum AST nodes allocated per equation to prevent DoS on pathological inputs.
const MAX_NODES: usize = 2000;

// ---------------------------------------------------------------------------------------------
// TeX AST

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccentKind {
    Overline,
    Underline,
    Hat,
    Vec,
    Tilde,
    Dot,
    DDot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatrixAlign {
    Center,
    Left,
    Alternating,
}

#[derive(Clone, Debug, PartialEq)]
enum MathNode {
    Seq(Vec<MathNode>),
    Atom {
        text: String,
        italic: bool,
        bold: bool,
        mono: bool,
    },
    Op(String),
    Punct(String),
    Frac {
        num: Box<MathNode>,
        den: Box<MathNode>,
        bar: bool,
    },
    Sqrt {
        index: Option<Box<MathNode>>,
        radicand: Box<MathNode>,
    },
    SupSub {
        base: Box<MathNode>,
        sup: Option<Box<MathNode>>,
        sub: Option<Box<MathNode>>,
    },
    BigOp {
        sym: String,
        limits_above_below: bool,
        sub: Option<Box<MathNode>>,
        sup: Option<Box<MathNode>>,
    },
    Delim {
        left: String,
        inner: Box<MathNode>,
        right: String,
    },
    Accent {
        kind: AccentKind,
        inner: Box<MathNode>,
    },
    Matrix {
        rows: Vec<Vec<MathNode>>,
        left: String,
        right: String,
        align: MatrixAlign,
    },
    Space(f32),
    Newline,
}

impl MathNode {
    fn upright(text: impl Into<String>) -> Self {
        MathNode::Atom { text: text.into(), italic: false, bold: false, mono: false }
    }

    fn italic_var(text: impl Into<String>) -> Self {
        MathNode::Atom { text: text.into(), italic: true, bold: false, mono: false }
    }

    fn empty() -> Self {
        MathNode::Seq(Vec::new())
    }

    fn from_vec(mut nodes: Vec<MathNode>) -> Self {
        if nodes.len() == 1 {
            nodes.pop().expect("len 1")
        } else {
            MathNode::Seq(nodes)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Recursive-descent TeX parser

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Eof,
    Brace,
    Bracket,
    Right,
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
    nodes: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Parser { src, pos: 0, depth: 0, nodes: 0 }
    }

    fn alloc_node(&mut self) -> bool {
        if self.nodes >= MAX_NODES {
            return false;
        }
        self.nodes += 1;
        true
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        loop {
            while let Some(c) = self.peek() {
                if c.is_ascii_whitespace() {
                    self.pos += c.len_utf8();
                } else {
                    break;
                }
            }
            if self.peek() == Some('%') {
                while let Some(c) = self.next_char() {
                    if c == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn starts_with_cmd(&self, cmd: &str) -> bool {
        let rest = self.rest();
        if let Some(after_slash) = rest.strip_prefix('\\') {
            if let Some(after) = after_slash.strip_prefix(cmd) {
                return !after.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
            }
        }
        false
    }

    fn parse_seq(&mut self, stop: Stop) -> MathNode {
        if self.depth >= MAX_DEPTH || self.nodes >= MAX_NODES {
            return MathNode::empty();
        }
        self.depth += 1;
        let mut items: Vec<MathNode> = Vec::new();
        loop {
            if self.nodes >= MAX_NODES {
                break;
            }
            self.skip_ws();
            let Some(ch) = self.peek() else { break };
            match stop {
                Stop::Brace if ch == '}' => {
                    self.next_char();
                    break;
                }
                Stop::Bracket if ch == ']' => {
                    self.next_char();
                    break;
                }
                Stop::Right if self.starts_with_cmd("right") => {
                    break;
                }
                _ => {}
            }
            if stop == Stop::Eof && ch == '}' {
                self.next_char();
                continue;
            }
            if ch == '^' || ch == '_' {
                self.next_char();
                if !self.alloc_node() {
                    break;
                }
                let arg = self.parse_arg();
                let is_sup = ch == '^';
                attach_script(&mut items, is_sup, arg);
                continue;
            }
            if ch == '\'' {
                let mut count = 0usize;
                while self.peek() == Some('\'') {
                    self.next_char();
                    count += 1;
                }
                if !self.alloc_node() {
                    break;
                }
                let primes = match count {
                    1 => "\u{2032}".to_string(),
                    2 => "\u{2033}".to_string(),
                    3 => "\u{2034}".to_string(),
                    n => "\u{2032}".repeat(n.min(8)),
                };
                attach_script(&mut items, true, MathNode::upright(primes));
                continue;
            }
            if self.starts_with_cmd("limits") {
                self.consume_cmd_name();
                if let Some(MathNode::BigOp { limits_above_below, .. }) = items.last_mut() {
                    *limits_above_below = true;
                }
                continue;
            }
            if self.starts_with_cmd("nolimits") {
                self.consume_cmd_name();
                if let Some(MathNode::BigOp { limits_above_below, .. }) = items.last_mut() {
                    *limits_above_below = false;
                }
                continue;
            }
            if let Some(node) = self.parse_atom() {
                items.push(node);
            }
        }
        self.depth -= 1;
        MathNode::from_vec(items)
    }

    fn consume_cmd_name(&mut self) -> &'a str {
        if self.peek() != Some('\\') {
            return "";
        }
        self.pos += 1;
        let start = self.pos;
        if let Some(ch) = self.peek() {
            if ch.is_ascii_alphabetic() {
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphabetic() {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            } else {
                self.pos += ch.len_utf8();
            }
        }
        &self.src[start..self.pos]
    }

    /// Parses a single required TeX argument: either `{ ... }` or one atom.
    fn parse_arg(&mut self) -> MathNode {
        if self.depth >= MAX_DEPTH || self.nodes >= MAX_NODES {
            return MathNode::empty();
        }
        self.depth += 1;
        self.skip_ws();
        let res = if self.peek() == Some('{') {
            self.next_char();
            self.parse_seq(Stop::Brace)
        } else {
            self.parse_atom().unwrap_or_else(MathNode::empty)
        };
        self.depth -= 1;
        res
    }

    /// Parses a raw braced string `{...}` (preserving spaces for `\text`, `\begin`, `\mathbb`),
    /// or falls back to a single character if braces are omitted.
    fn parse_raw_group(&mut self) -> String {
        self.skip_ws();
        if self.peek() != Some('{') {
            return self.next_char().map(|c| c.to_string()).unwrap_or_default();
        }
        self.next_char();
        let mut out = String::new();
        let mut nest = 1usize;
        while let Some(c) = self.next_char() {
            if c == '\\' {
                if let Some(next) = self.next_char() {
                    match next {
                        '{' | '}' | '%' | '$' | '&' | '_' | '#' | ' ' => out.push(next),
                        _ => {
                            out.push('\\');
                            out.push(next);
                        }
                    }
                }
            } else if c == '{' {
                nest += 1;
                out.push(c);
            } else if c == '}' {
                nest -= 1;
                if nest == 0 {
                    break;
                }
                out.push(c);
            } else {
                out.push(c);
            }
        }
        out
    }

    fn parse_delim_token(&mut self) -> String {
        self.skip_ws();
        let Some(c) = self.peek() else { return String::new() };
        if c == '\\' {
            let cmd = self.consume_cmd_name();
            match cmd {
                "{" => "{".into(),
                "}" => "}".into(),
                "|" | "Vert" | "lVert" | "rVert" => "\u{2016}".into(),
                "vert" | "lvert" | "rvert" => "|".into(),
                "langle" => "\u{27E8}".into(),
                "rangle" => "\u{27E9}".into(),
                "lfloor" => "\u{230A}".into(),
                "rfloor" => "\u{230B}".into(),
                "lceil" => "\u{2308}".into(),
                "rceil" => "\u{2309}".into(),
                "backslash" => "\\".into(),
                _ => String::new(),
            }
        } else {
            self.next_char();
            if c == '.' { String::new() } else { c.to_string() }
        }
    }

    fn parse_env_rows(&mut self) -> Vec<Vec<MathNode>> {
        if self.depth >= MAX_DEPTH || self.nodes >= MAX_NODES {
            return Vec::new();
        }
        self.depth += 1;
        let mut rows: Vec<Vec<MathNode>> = Vec::new();
        let mut cur_row: Vec<MathNode> = Vec::new();
        let mut cur_cell: Vec<MathNode> = Vec::new();

        loop {
            if self.nodes >= MAX_NODES {
                break;
            }
            self.skip_ws();
            let Some(ch) = self.peek() else { break };
            if self.starts_with_cmd("end") {
                self.consume_cmd_name();
                let _ = self.parse_raw_group();
                break;
            }
            if ch == '&' {
                self.next_char();
                if !self.alloc_node() {
                    break;
                }
                cur_row.push(MathNode::from_vec(std::mem::take(&mut cur_cell)));
                continue;
            }
            if ch == '\\' && self.rest().starts_with("\\\\") {
                self.pos += 2;
                self.skip_optional_bracket();
                if !self.alloc_node() {
                    break;
                }
                cur_row.push(MathNode::from_vec(std::mem::take(&mut cur_cell)));
                rows.push(std::mem::take(&mut cur_row));
                continue;
            }
            if ch == '^' || ch == '_' {
                self.next_char();
                if !self.alloc_node() {
                    break;
                }
                let arg = self.parse_arg();
                attach_script(&mut cur_cell, ch == '^', arg);
                continue;
            }
            if ch == '\'' {
                let mut count = 0usize;
                while self.peek() == Some('\'') {
                    self.next_char();
                    count += 1;
                }
                if !self.alloc_node() {
                    break;
                }
                let primes = match count {
                    1 => "\u{2032}".to_string(),
                    2 => "\u{2033}".to_string(),
                    _ => "\u{2032}".repeat(count.min(8)),
                };
                attach_script(&mut cur_cell, true, MathNode::upright(primes));
                continue;
            }
            if self.starts_with_cmd("limits") {
                self.consume_cmd_name();
                if let Some(MathNode::BigOp { limits_above_below, .. }) = cur_cell.last_mut() {
                    *limits_above_below = true;
                }
                continue;
            }
            if self.starts_with_cmd("nolimits") {
                self.consume_cmd_name();
                if let Some(MathNode::BigOp { limits_above_below, .. }) = cur_cell.last_mut() {
                    *limits_above_below = false;
                }
                continue;
            }
            if ch == '}' {
                self.next_char();
                continue;
            }
            if let Some(node) = self.parse_atom() {
                cur_cell.push(node);
            }
        }
        if !cur_cell.is_empty() || !cur_row.is_empty() {
            cur_row.push(MathNode::from_vec(cur_cell));
            rows.push(cur_row);
        }
        self.depth -= 1;
        rows
    }

    fn skip_optional_bracket(&mut self) {
        self.skip_ws();
        if self.peek() == Some('[') {
            self.next_char();
            while let Some(c) = self.next_char() {
                if c == ']' {
                    break;
                }
            }
        }
    }

    fn parse_atom(&mut self) -> Option<MathNode> {
        self.skip_ws();
        let ch = self.peek()?;
        if ch == '{' {
            self.next_char();
            return Some(self.parse_seq(Stop::Brace));
        }
        if ch == '\\' {
            return self.parse_command();
        }
        if !self.alloc_node() {
            return None;
        }
        if ch.is_ascii_digit() {
            let mut num = String::new();
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    num.push(c);
                    self.next_char();
                } else if c == '.' && self.rest()[1..].chars().next().is_some_and(|d| d.is_ascii_digit()) {
                    num.push(c);
                    self.next_char();
                } else {
                    break;
                }
            }
            return Some(MathNode::upright(num));
        }
        if ch.is_ascii_alphabetic() {
            self.next_char();
            return Some(MathNode::italic_var(ch.to_string()));
        }
        self.next_char();
        match ch {
            '+' => Some(MathNode::Op("+".into())),
            '-' => Some(MathNode::Op("\u{2212}".into())),
            '=' => Some(MathNode::Op("=".into())),
            '<' => Some(MathNode::Op("<".into())),
            '>' => Some(MathNode::Op(">".into())),
            '*' => Some(MathNode::Op("*".into())),
            ',' => Some(MathNode::Punct(",".into())),
            ';' => Some(MathNode::Punct(";".into())),
            ':' => Some(MathNode::Punct(":".into())),
            '~' => Some(MathNode::Space(0.30)),
            '&' => Some(MathNode::Space(0.45)),
            _ => Some(MathNode::upright(ch.to_string())),
        }
    }

    fn parse_command(&mut self) -> Option<MathNode> {
        let cmd = self.consume_cmd_name();
        if cmd.is_empty() || self.depth >= MAX_DEPTH || !self.alloc_node() {
            return None;
        }
        self.depth += 1;
        let res = self.parse_command_body(cmd);
        self.depth -= 1;
        res
    }

    fn parse_command_body(&mut self, cmd: &str) -> Option<MathNode> {
        match cmd {
            "" => None,
            "\\" => {
                self.skip_optional_bracket();
                Some(MathNode::Newline)
            }
            "," => Some(MathNode::Space(0.18)),
            ":" | ">" => Some(MathNode::Space(0.24)),
            ";" => Some(MathNode::Space(0.30)),
            "!" => Some(MathNode::Space(0.0)),
            " " => Some(MathNode::Space(0.30)),
            "quad" => Some(MathNode::Space(0.85)),
            "qquad" => Some(MathNode::Space(1.60)),
            "{" | "}" | "%" | "$" | "&" | "_" | "#" => Some(MathNode::upright(cmd)),
            "|" | "Vert" | "lVert" | "rVert" => Some(MathNode::upright("\u{2016}")),
            "vert" | "lvert" | "rvert" => Some(MathNode::upright("|")),

            // Ignored style / sizing / label directives.
            "displaystyle" | "textstyle" | "scriptstyle" | "scriptscriptstyle" | "big" | "Big" | "bigg"
            | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr"
            | "notag" | "nonumber" | "rm" | "bf" | "it" | "cal" => None,
            "label" | "color" => {
                let _ = self.parse_raw_group();
                None
            }
            "textcolor" => {
                let _ = self.parse_raw_group();
                Some(self.parse_arg())
            }
            "tag" => {
                let t = self.parse_raw_group();
                Some(MathNode::Seq(vec![MathNode::Space(1.2), MathNode::upright(format!("({t})"))]))
            }

            // Fractions & binomials.
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let num = Box::new(self.parse_arg());
                let den = Box::new(self.parse_arg());
                Some(MathNode::Frac { num, den, bar: true })
            }
            "binom" | "dbinom" | "tbinom" => {
                let num = Box::new(self.parse_arg());
                let den = Box::new(self.parse_arg());
                Some(MathNode::Delim {
                    left: "(".into(),
                    inner: Box::new(MathNode::Frac { num, den, bar: false }),
                    right: ")".into(),
                })
            }

            // Roots.
            "sqrt" => {
                self.skip_ws();
                let index = if self.peek() == Some('[') {
                    self.next_char();
                    Some(Box::new(self.parse_seq(Stop::Bracket)))
                } else {
                    None
                };
                let radicand = Box::new(self.parse_arg());
                Some(MathNode::Sqrt { index, radicand })
            }

            // Text / font styling wrappers.
            "text" | "textrm" | "mbox" | "hbox" | "operatorname" => {
                let raw = self.parse_raw_group();
                Some(MathNode::upright(raw))
            }
            "mathrm" | "mathsf" => {
                let inner = self.parse_arg();
                Some(set_style(inner, Some(false), None, None, 0))
            }
            "mathbf" | "textbf" | "boldsymbol" | "bm" => {
                let inner = self.parse_arg();
                Some(set_style(inner, Some(false), Some(true), None, 0))
            }
            "mathit" | "textit" => {
                let inner = self.parse_arg();
                Some(set_style(inner, Some(true), None, None, 0))
            }
            "mathtt" | "texttt" => {
                let raw = self.parse_raw_group();
                Some(MathNode::Atom { text: raw, italic: false, bold: false, mono: true })
            }
            "mathbb" => {
                let raw = self.parse_raw_group();
                let mut nodes = Vec::new();
                for ch in raw.chars() {
                    if let Some(bb) = blackboard_bmp_char(ch) {
                        nodes.push(MathNode::Atom {
                            text: bb.to_string(),
                            italic: false,
                            bold: false,
                            mono: false,
                        });
                    } else {
                        // Avoid SMP mathematical double-struck glyphs (e.g. U+1D53C/U+1D53D)
                        // that render as tofu boxes in GDI Cambria: map cleanly to bold upright.
                        nodes.push(MathNode::Atom {
                            text: ch.to_string(),
                            italic: false,
                            bold: true,
                            mono: false,
                        });
                    }
                }
                Some(MathNode::from_vec(nodes))
            }
            "mathcal" | "mathscr" => {
                let raw = self.parse_raw_group();
                Some(MathNode::Atom { text: raw, italic: true, bold: false, mono: false })
            }

            // Accents & bars.
            "overline" | "bar" => Some(MathNode::Accent { kind: AccentKind::Overline, inner: Box::new(self.parse_arg()) }),
            "underline" => Some(MathNode::Accent { kind: AccentKind::Underline, inner: Box::new(self.parse_arg()) }),
            "hat" | "widehat" => Some(MathNode::Accent { kind: AccentKind::Hat, inner: Box::new(self.parse_arg()) }),
            "vec" | "overrightarrow" => Some(MathNode::Accent { kind: AccentKind::Vec, inner: Box::new(self.parse_arg()) }),
            "tilde" | "widetilde" => Some(MathNode::Accent { kind: AccentKind::Tilde, inner: Box::new(self.parse_arg()) }),
            "dot" => Some(MathNode::Accent { kind: AccentKind::Dot, inner: Box::new(self.parse_arg()) }),
            "ddot" => Some(MathNode::Accent { kind: AccentKind::DDot, inner: Box::new(self.parse_arg()) }),

            // Stretchy delimiter pairs.
            "left" => {
                let left = self.parse_delim_token();
                let inner = Box::new(self.parse_seq(Stop::Right));
                let right = if self.starts_with_cmd("right") {
                    self.consume_cmd_name();
                    self.parse_delim_token()
                } else {
                    String::new()
                };
                Some(MathNode::Delim { left, inner, right })
            }
            "right" => {
                let d = self.parse_delim_token();
                if d.is_empty() { None } else { Some(MathNode::upright(d)) }
            }

            // Environments (`\begin{...}...\end{...}`).
            "begin" => {
                let env = self.parse_raw_group();
                if env == "array" {
                    let _ = self.parse_raw_group();
                }
                let rows = self.parse_env_rows();
                match env.trim() {
                    "pmatrix" => Some(MathNode::Matrix { rows, left: "(".into(), right: ")".into(), align: MatrixAlign::Center }),
                    "bmatrix" => Some(MathNode::Matrix { rows, left: "[".into(), right: "]".into(), align: MatrixAlign::Center }),
                    "Bmatrix" => Some(MathNode::Matrix { rows, left: "{".into(), right: "}".into(), align: MatrixAlign::Center }),
                    "vmatrix" => Some(MathNode::Matrix { rows, left: "|".into(), right: "|".into(), align: MatrixAlign::Center }),
                    "Vmatrix" => Some(MathNode::Matrix { rows, left: "\u{2016}".into(), right: "\u{2016}".into(), align: MatrixAlign::Center }),
                    "matrix" | "smallmatrix" | "array" => {
                        Some(MathNode::Matrix { rows, left: String::new(), right: String::new(), align: MatrixAlign::Center })
                    }
                    "cases" | "dcases" | "rcases" => {
                        Some(MathNode::Matrix { rows, left: "{".into(), right: String::new(), align: MatrixAlign::Left })
                    }
                    "aligned" | "align" | "align*" | "split" | "eqnarray" | "eqnarray*" => {
                        let has_cols = rows.iter().any(|r| r.len() > 1);
                        if has_cols {
                            Some(MathNode::Matrix { rows, left: String::new(), right: String::new(), align: MatrixAlign::Alternating })
                        } else {
                            Some(rows_to_lines(rows))
                        }
                    }
                    _ => Some(rows_to_lines(rows)),
                }
            }
            "end" => {
                let _ = self.parse_raw_group();
                None
            }

            // Big operators (stacked limits vs side limits).
            "sum" => Some(big_op("\u{2211}", true)),
            "prod" => Some(big_op("\u{220F}", true)),
            "coprod" => Some(big_op("\u{2210}", true)),
            "int" => Some(big_op("\u{222B}", false)),
            "iint" => Some(big_op("\u{222C}", false)),
            "iiint" => Some(big_op("\u{222D}", false)),
            "oint" => Some(big_op("\u{222E}", false)),
            "bigcup" => Some(big_op("\u{22C3}", true)),
            "bigcap" => Some(big_op("\u{22C2}", true)),
            "bigoplus" => Some(big_op("\u{2A01}", true)),
            "bigotimes" => Some(big_op("\u{2A02}", true)),
            "bigvee" => Some(big_op("\u{22C1}", true)),
            "bigwedge" => Some(big_op("\u{22C0}", true)),
            "lim" => Some(big_op("lim", true)),
            "limsup" => Some(big_op("lim sup", true)),
            "liminf" => Some(big_op("lim inf", true)),
            "max" => Some(big_op("max", true)),
            "min" => Some(big_op("min", true)),
            "sup" => Some(big_op("sup", true)),
            "inf" => Some(big_op("inf", true)),
            "argmax" => Some(big_op("arg max", true)),
            "argmin" => Some(big_op("arg min", true)),

            // Standard upright named functions.
            "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan" | "sinh" | "cosh"
            | "tanh" | "coth" | "log" | "ln" | "lg" | "exp" | "det" | "dim" | "ker" | "hom" | "deg" | "gcd"
            | "Pr" | "arg" => Some(MathNode::upright(cmd)),
            "mod" | "bmod" => Some(MathNode::Op("mod".into())),
            "pmod" => {
                let inner = self.parse_arg();
                Some(MathNode::Seq(vec![
                    MathNode::Space(0.45),
                    MathNode::upright("(mod "),
                    inner,
                    MathNode::upright(")"),
                ]))
            }
            "Re" => Some(MathNode::upright("\u{211C}")),
            "Im" => Some(MathNode::upright("\u{2111}")),

            // Greek letters, binary/relational operators, arrows and symbols.
            other => {
                if let Some((sym, italic)) = greek_symbol(other) {
                    Some(MathNode::Atom { text: sym.into(), italic, bold: false, mono: false })
                } else if let Some(op) = operator_symbol(other) {
                    Some(MathNode::Op(op.into()))
                } else if let Some(sym) = misc_symbol(other) {
                    Some(MathNode::upright(sym))
                } else {
                    Some(MathNode::upright(other))
                }
            }
        }
    }
}

fn big_op(sym: &str, limits_above_below: bool) -> MathNode {
    MathNode::BigOp { sym: sym.into(), limits_above_below, sub: None, sup: None }
}

fn rows_to_lines(rows: Vec<Vec<MathNode>>) -> MathNode {
    let mut seq = Vec::new();
    for (r_idx, row) in rows.into_iter().enumerate() {
        if r_idx > 0 {
            seq.push(MathNode::Newline);
        }
        for (c_idx, cell) in row.into_iter().enumerate() {
            if c_idx > 0 {
                seq.push(MathNode::Space(0.6));
            }
            seq.push(cell);
        }
    }
    MathNode::from_vec(seq)
}

fn supsub_depth(mut node: &MathNode) -> usize {
    let mut d = 0;
    while let MathNode::SupSub { base, .. } = node {
        d += 1;
        node = base;
    }
    d
}

fn attach_script(items: &mut Vec<MathNode>, is_sup: bool, arg: MathNode) {
    match items.pop() {
        Some(MathNode::BigOp { sym, limits_above_below, mut sub, mut sup }) => {
            if is_sup {
                sup = Some(Box::new(arg));
            } else {
                sub = Some(Box::new(arg));
            }
            items.push(MathNode::BigOp { sym, limits_above_below, sub, sup });
        }
        Some(MathNode::SupSub { base, mut sup, mut sub }) => {
            if is_sup && sup.is_none() {
                sup = Some(Box::new(arg));
                items.push(MathNode::SupSub { base, sup, sub });
            } else if !is_sup && sub.is_none() {
                sub = Some(Box::new(arg));
                items.push(MathNode::SupSub { base, sup, sub });
            } else {
                let prev = MathNode::SupSub { base, sup, sub };
                if supsub_depth(&prev) >= MAX_DEPTH {
                    items.push(prev);
                    return;
                }
                let (new_sup, new_sub) = if is_sup {
                    (Some(Box::new(arg)), None)
                } else {
                    (None, Some(Box::new(arg)))
                };
                items.push(MathNode::SupSub { base: Box::new(prev), sup: new_sup, sub: new_sub });
            }
        }
        other => {
            let base = other.unwrap_or_else(|| MathNode::upright(""));
            let (sup, sub) = if is_sup {
                (Some(Box::new(arg)), None)
            } else {
                (None, Some(Box::new(arg)))
            };
            items.push(MathNode::SupSub { base: Box::new(base), sup, sub });
        }
    }
}

fn set_style(
    node: MathNode,
    italic: Option<bool>,
    bold: Option<bool>,
    mono: Option<bool>,
    depth: usize,
) -> MathNode {
    if depth >= MAX_DEPTH {
        return node;
    }
    match node {
        MathNode::Atom { text, italic: i, bold: b, mono: m } => MathNode::Atom {
            text,
            italic: italic.unwrap_or(i),
            bold: bold.unwrap_or(b),
            mono: mono.unwrap_or(m),
        },
        MathNode::Seq(v) => MathNode::Seq(
            v.into_iter()
                .map(|n| set_style(n, italic, bold, mono, depth + 1))
                .collect(),
        ),
        other => other,
    }
}

/// Maps letters that have native BMP double-struck glyphs supported by GDI Cambria.
/// Letters requiring SMP codepoints (like `E` -> U+1D53C, `F` -> U+1D53D) return `None`
/// so callers render them as bold upright instead of tofu boxes.
fn blackboard_bmp_char(c: char) -> Option<char> {
    Some(match c {
        'C' => '\u{2102}',
        'H' => '\u{210D}',
        'N' => '\u{2115}',
        'P' => '\u{2119}',
        'Q' => '\u{211A}',
        'R' => '\u{211D}',
        'Z' => '\u{2124}',
        _ => return None,
    })
}

fn greek_symbol(cmd: &str) -> Option<(&'static str, bool)> {
    Some(match cmd {
        // Lowercase Greek (italic in math typography).
        "alpha" => ("\u{03B1}", true),
        "beta" => ("\u{03B2}", true),
        "gamma" => ("\u{03B3}", true),
        "delta" => ("\u{03B4}", true),
        "epsilon" => ("\u{03F5}", true),
        "varepsilon" => ("\u{03B5}", true),
        "zeta" => ("\u{03B6}", true),
        "eta" => ("\u{03B7}", true),
        "theta" => ("\u{03B8}", true),
        "vartheta" => ("\u{03D1}", true),
        "iota" => ("\u{03B9}", true),
        "kappa" => ("\u{03BA}", true),
        "lambda" => ("\u{03BB}", true),
        "mu" => ("\u{03BC}", true),
        "nu" => ("\u{03BD}", true),
        "xi" => ("\u{03BE}", true),
        "omicron" => ("\u{03BF}", true),
        "pi" => ("\u{03C0}", true),
        "varpi" => ("\u{03D6}", true),
        "rho" => ("\u{03C1}", true),
        "varrho" => ("\u{03F1}", true),
        "sigma" => ("\u{03C3}", true),
        "varsigma" => ("\u{03C2}", true),
        "tau" => ("\u{03C4}", true),
        "upsilon" => ("\u{03C5}", true),
        "phi" => ("\u{03D5}", true),
        "varphi" => ("\u{03C6}", true),
        "chi" => ("\u{03C7}", true),
        "psi" => ("\u{03C8}", true),
        "omega" => ("\u{03C9}", true),
        // Uppercase Greek (upright).
        "Alpha" => ("\u{0391}", false),
        "Beta" => ("\u{0392}", false),
        "Gamma" => ("\u{0393}", false),
        "Delta" => ("\u{0394}", false),
        "Epsilon" => ("\u{0395}", false),
        "Zeta" => ("\u{0396}", false),
        "Eta" => ("\u{0397}", false),
        "Theta" => ("\u{0398}", false),
        "Iota" => ("\u{0399}", false),
        "Kappa" => ("\u{039A}", false),
        "Lambda" => ("\u{039B}", false),
        "Mu" => ("\u{039C}", false),
        "Nu" => ("\u{039D}", false),
        "Xi" => ("\u{039E}", false),
        "Omicron" => ("\u{039F}", false),
        "Pi" => ("\u{03A0}", false),
        "Rho" => ("\u{03A1}", false),
        "Sigma" => ("\u{03A3}", false),
        "Tau" => ("\u{03A4}", false),
        "Upsilon" => ("\u{03A5}", false),
        "Phi" => ("\u{03A6}", false),
        "Chi" => ("\u{03A7}", false),
        "Psi" => ("\u{03A8}", false),
        "Omega" => ("\u{03A9}", false),
        _ => return None,
    })
}

fn operator_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "pm" => "\u{00B1}",
        "mp" => "\u{2213}",
        "times" => "\u{00D7}",
        "div" => "\u{00F7}",
        "cdot" => "\u{00B7}",
        "ast" => "\u{2217}",
        "star" => "\u{22C6}",
        "circ" => "\u{2218}",
        "bullet" => "\u{2022}",
        "oplus" => "\u{2295}",
        "ominus" => "\u{2296}",
        "otimes" => "\u{2297}",
        "odot" => "\u{2299}",
        "setminus" => "\u{2216}",
        "wedge" | "land" => "\u{2227}",
        "vee" | "lor" => "\u{2228}",
        "le" | "leq" => "\u{2264}",
        "ge" | "geq" => "\u{2265}",
        "ne" | "neq" => "\u{2260}",
        "approx" => "\u{2248}",
        "equiv" => "\u{2261}",
        "sim" => "\u{223C}",
        "simeq" => "\u{2243}",
        "cong" => "\u{2245}",
        "propto" => "\u{221D}",
        "ll" => "\u{226A}",
        "gg" => "\u{226B}",
        "prec" => "\u{227A}",
        "succ" => "\u{227B}",
        "preceq" => "\u{2AAF}",
        "succeq" => "\u{2AB0}",
        "models" => "\u{22A8}",
        "vdash" => "\u{22A2}",
        "dashv" => "\u{22A3}",
        "doteq" => "\u{2250}",
        "triangleq" => "\u{225C}",
        "coloneqq" => "\u{2254}",
        "in" => "\u{2208}",
        "notin" => "\u{2209}",
        "ni" => "\u{220B}",
        "subset" => "\u{2282}",
        "supset" => "\u{2283}",
        "subseteq" => "\u{2286}",
        "supseteq" => "\u{2287}",
        "nsubseteq" => "\u{2288}",
        "cup" => "\u{222A}",
        "cap" => "\u{2229}",
        "to" | "rightarrow" => "\u{2192}",
        "leftarrow" | "gets" => "\u{2190}",
        "leftrightarrow" => "\u{2194}",
        "Rightarrow" | "implies" => "\u{21D2}",
        "Leftarrow" => "\u{21D0}",
        "Leftrightarrow" | "iff" => "\u{21D4}",
        "mapsto" | "longmapsto" => "\u{21A6}",
        "longrightarrow" => "\u{27F6}",
        "longleftarrow" => "\u{27F5}",
        "longleftrightarrow" => "\u{27F7}",
        "Longrightarrow" => "\u{27F9}",
        "Longleftarrow" => "\u{27F8}",
        "Longleftrightarrow" => "\u{27FA}",
        "uparrow" => "\u{2191}",
        "downarrow" => "\u{2193}",
        "updownarrow" => "\u{2195}",
        "nearrow" => "\u{2197}",
        "searrow" => "\u{2198}",
        "hookrightarrow" => "\u{21AA}",
        "perp" => "\u{22A5}",
        "parallel" => "\u{2225}",
        _ => return None,
    })
}

fn misc_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "infty" => "\u{221E}",
        "partial" => "\u{2202}",
        "nabla" => "\u{2207}",
        "forall" => "\u{2200}",
        "exists" => "\u{2203}",
        "nexists" => "\u{2204}",
        "emptyset" | "varnothing" => "\u{2205}",
        "neg" | "lnot" => "\u{00AC}",
        "therefore" => "\u{2234}",
        "because" => "\u{2235}",
        "hbar" => "\u{210F}",
        "ell" => "\u{2113}",
        "aleph" => "\u{2135}",
        "wp" => "\u{2118}",
        "top" => "\u{22A4}",
        "bot" => "\u{22A5}",
        "angle" => "\u{2220}",
        "triangle" => "\u{25B3}",
        "square" => "\u{25A1}",
        "diamond" => "\u{25C7}",
        "degree" => "\u{00B0}",
        "prime" => "\u{2032}",
        "dagger" => "\u{2020}",
        "ddagger" => "\u{2021}",
        "checkmark" => "\u{2713}",
        "cdots" => "\u{22EF}",
        "ldots" | "dots" => "\u{2026}",
        "vdots" => "\u{22EE}",
        "ddots" => "\u{22F1}",
        "langle" => "\u{27E8}",
        "rangle" => "\u{27E9}",
        "lfloor" => "\u{230A}",
        "rfloor" => "\u{230B}",
        "lceil" => "\u{2308}",
        "rceil" => "\u{2309}",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Inline Unicode math formatter

/// Converts an inline LaTeX math string (`$...$`) into crisp Unicode math text for paragraph flow.
pub fn format_inline_latex(latex: &str) -> String {
    let trimmed = latex.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let ast = Parser::new(trimmed).parse_seq(Stop::Eof);
    let mut out = String::with_capacity(trimmed.len());
    format_node_inline(&ast, &mut out, true, 0);
    collapse_spaces(&out)
}

fn is_simple_inline_token(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && !t.contains(' ') && t.chars().count() <= 4 && !t.chars().any(|c| "+−=±×÷/()".contains(c))
}

fn is_unary_op(sym: &str) -> bool {
    matches!(sym, "+" | "\u{2212}" | "-" | "\u{00B1}" | "\u{2213}")
}

fn format_node_inline(node: &MathNode, out: &mut String, at_start: bool, depth: usize) {
    if depth >= MAX_DEPTH {
        return;
    }
    let next_depth = depth + 1;
    match node {
        MathNode::Seq(nodes) => {
            let mut prev_allows_unary = at_start;
            for n in nodes {
                format_node_inline(n, out, prev_allows_unary, next_depth);
                prev_allows_unary = match n {
                    MathNode::Op(_) | MathNode::Punct(_) | MathNode::Space(_) | MathNode::Newline => true,
                    MathNode::Atom { text, .. } => matches!(text.as_str(), "(" | "[" | "{" | ","),
                    _ => false,
                };
            }
        }
        MathNode::Atom { text, .. } => out.push_str(text),
        MathNode::Op(sym) => {
            if at_start && is_unary_op(sym) {
                out.push_str(sym);
            } else {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(sym);
                out.push(' ');
            }
        }
        MathNode::Punct(p) => {
            out.push_str(p);
            if matches!(p.as_str(), "," | ";") {
                out.push(' ');
            }
        }
        MathNode::Frac { num, den, bar } => {
            let mut ns = String::new();
            let mut ds = String::new();
            format_node_inline(num, &mut ns, true, next_depth);
            format_node_inline(den, &mut ds, true, next_depth);
            let ns = collapse_spaces(&ns);
            let ds = collapse_spaces(&ds);
            if !*bar {
                out.push_str(&ns);
                out.push_str(" / ");
                out.push_str(&ds);
                return;
            }
            if is_simple_inline_token(&ns) {
                out.push_str(&ns);
            } else {
                out.push('(');
                out.push_str(&ns);
                out.push(')');
            }
            out.push('/');
            if is_simple_inline_token(&ds) {
                out.push_str(&ds);
            } else {
                out.push('(');
                out.push_str(&ds);
                out.push(')');
            }
        }
        MathNode::Sqrt { index, radicand } => {
            let mut rad = String::new();
            format_node_inline(radicand, &mut rad, true, next_depth);
            let rad = collapse_spaces(&rad);
            match index {
                None => out.push('\u{221A}'),
                Some(idx) => {
                    let mut is = String::new();
                    format_node_inline(idx, &mut is, true, next_depth);
                    let is = collapse_spaces(&is);
                    if is == "3" {
                        out.push('\u{221B}');
                    } else if is == "4" {
                        out.push('\u{221C}');
                    } else {
                        out.push_str(&to_unicode_sup(&is).unwrap_or(is));
                        out.push('\u{221A}');
                    }
                }
            }
            if rad.chars().count() == 1 && !rad.contains(' ') {
                out.push_str(&rad);
            } else {
                out.push('(');
                out.push_str(&rad);
                out.push(')');
            }
        }
        MathNode::SupSub { base, sup, sub } => {
            format_node_inline(base, out, at_start, next_depth);
            if let Some(sb) = sub {
                let mut s = String::new();
                format_node_inline(sb, &mut s, true, next_depth);
                let s = collapse_spaces(&s);
                if let Some(u) = to_unicode_sub(&s) {
                    out.push_str(&u);
                } else if s.chars().count() == 1 {
                    out.push('_');
                    out.push_str(&s);
                } else {
                    out.push_str("_(");
                    out.push_str(&s);
                    out.push(')');
                }
            }
            if let Some(sp) = sup {
                let mut s = String::new();
                format_node_inline(sp, &mut s, true, next_depth);
                let s = collapse_spaces(&s);
                if let Some(u) = to_unicode_sup(&s) {
                    out.push_str(&u);
                } else if s.chars().count() == 1 {
                    out.push('^');
                    out.push_str(&s);
                } else {
                    out.push_str("^(");
                    out.push_str(&s);
                    out.push(')');
                }
            }
        }
        MathNode::BigOp { sym, sub, sup, .. } => {
            out.push_str(sym);
            if let Some(sb) = sub {
                let mut s = String::new();
                format_node_inline(sb, &mut s, true, next_depth);
                let s = collapse_spaces(&s);
                if let Some(u) = to_unicode_sub(&s) {
                    out.push_str(&u);
                } else {
                    out.push_str("_(");
                    out.push_str(&s);
                    out.push(')');
                }
            }
            if let Some(sp) = sup {
                let mut s = String::new();
                format_node_inline(sp, &mut s, true, next_depth);
                let s = collapse_spaces(&s);
                if let Some(u) = to_unicode_sup(&s) {
                    out.push_str(&u);
                } else {
                    out.push_str("^(");
                    out.push_str(&s);
                    out.push(')');
                }
            }
            out.push(' ');
        }
        MathNode::Delim { left, inner, right } => {
            out.push_str(left);
            format_node_inline(inner, out, true, next_depth);
            out.push_str(right);
        }
        MathNode::Accent { kind, inner } => {
            let mut s = String::new();
            format_node_inline(inner, &mut s, true, next_depth);
            let s = collapse_spaces(&s);
            let comb = match kind {
                AccentKind::Overline => '\u{0304}',
                AccentKind::Underline => '\u{0332}',
                AccentKind::Hat => '\u{0302}',
                AccentKind::Vec => '\u{20D7}',
                AccentKind::Tilde => '\u{0303}',
                AccentKind::Dot => '\u{0307}',
                AccentKind::DDot => '\u{0308}',
            };
            if s.chars().count() == 1 {
                out.push_str(&s);
                out.push(comb);
            } else {
                out.push_str(&s);
            }
        }
        MathNode::Matrix { rows, left, right, .. } => {
            out.push_str(left);
            for (r_idx, row) in rows.iter().enumerate() {
                if r_idx > 0 {
                    out.push_str("; ");
                }
                for (c_idx, cell) in row.iter().enumerate() {
                    if c_idx > 0 {
                        out.push_str(", ");
                    }
                    format_node_inline(cell, out, true, next_depth);
                }
            }
            out.push_str(right);
        }
        MathNode::Space(em) => {
            if *em > 0.05 && !out.ends_with(' ') {
                out.push(' ');
            }
        }
        MathNode::Newline => out.push_str("; "),
    }
}

fn to_unicode_sup(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        let mapped = match c {
            '0' => '\u{2070}',
            '1' => '\u{00B9}',
            '2' => '\u{00B2}',
            '3' => '\u{00B3}',
            '4' => '\u{2074}',
            '5' => '\u{2075}',
            '6' => '\u{2076}',
            '7' => '\u{2077}',
            '8' => '\u{2078}',
            '9' => '\u{2079}',
            '+' => '\u{207A}',
            '-' | '\u{2212}' => '\u{207B}',
            '=' => '\u{207C}',
            '(' => '\u{207D}',
            ')' => '\u{207E}',
            'a' => '\u{1D43}',
            'b' => '\u{1D47}',
            'c' => '\u{1D9C}',
            'd' => '\u{1D48}',
            'e' => '\u{1D49}',
            'f' => '\u{1DA0}',
            'g' => '\u{1D4D}',
            'h' => '\u{02B0}',
            'i' => '\u{2071}',
            'j' => '\u{02B2}',
            'k' => '\u{1D4F}',
            'l' => '\u{02E1}',
            'm' => '\u{1D50}',
            'n' => '\u{207F}',
            'o' => '\u{1D52}',
            'p' => '\u{1D56}',
            'r' => '\u{02B3}',
            's' => '\u{02E2}',
            't' => '\u{1D57}',
            'u' => '\u{1D58}',
            'v' => '\u{1D5B}',
            'w' => '\u{02B7}',
            'x' => '\u{02E3}',
            'y' => '\u{02B8}',
            'z' => '\u{1DBB}',
            'T' => '\u{1D40}',
            '*' => '*',
            '\u{2032}' | '\u{2033}' | '\u{2034}' => c,
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn to_unicode_sub(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        let mapped = match c {
            '0' => '\u{2080}',
            '1' => '\u{2081}',
            '2' => '\u{2082}',
            '3' => '\u{2083}',
            '4' => '\u{2084}',
            '5' => '\u{2085}',
            '6' => '\u{2086}',
            '7' => '\u{2087}',
            '8' => '\u{2088}',
            '9' => '\u{2089}',
            '+' => '\u{208A}',
            '-' | '\u{2212}' => '\u{208B}',
            '=' => '\u{208C}',
            '(' => '\u{208D}',
            ')' => '\u{208E}',
            'a' => '\u{2090}',
            'e' => '\u{2091}',
            'h' => '\u{2095}',
            'i' => '\u{1D62}',
            'j' => '\u{2C7C}',
            'k' => '\u{2096}',
            'l' => '\u{2097}',
            'm' => '\u{2098}',
            'n' => '\u{2099}',
            'o' => '\u{2092}',
            'p' => '\u{209A}',
            'r' => '\u{1D63}',
            's' => '\u{209B}',
            't' => '\u{209C}',
            'u' => '\u{1D64}',
            'v' => '\u{1D65}',
            'x' => '\u{2093}',
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for c in s.chars() {
        if c == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 2D Display Math Vector Box Layout

struct MathBox {
    w: i32,
    /// Baseline distance from the top edge of this box.
    ascent: i32,
    /// Distance from baseline to the bottom edge of this box.
    descent: i32,
    items: Vec<Item>,
}

impl MathBox {
    fn height(&self) -> i32 {
        self.ascent + self.descent
    }

    fn empty(size: i32) -> Self {
        let asc = (size as f32 * 0.78).round() as i32;
        let desc = (size - asc).max(1);
        MathBox { w: 0, ascent: asc, descent: desc, items: Vec::new() }
    }

    fn emit_into(self, dx: i32, dy: i32, out: &mut Vec<Item>) {
        for item in self.items {
            out.push(shift_item(item, dx, dy));
        }
    }
}

fn shift_item(item: Item, dx: i32, dy: i32) -> Item {
    let s = |r: Rect| Rect::new(r.x + dx, r.y + dy, r.w, r.h);
    match item {
        Item::Fill { rect, color } => Item::Fill { rect: s(rect), color },
        Item::Text { rect, text, style } => Item::Text { rect: s(rect), text, style },
        Item::Bitmap { rect, bitmap } => Item::Bitmap { rect: s(rect), bitmap },
        Item::Shape { rect, shape } => Item::Shape { rect: s(rect), shape },
    }
}

#[derive(Clone, Copy)]
struct Layouter<'a> {
    scale: f32,
    base_px: f32,
    rec_depth: usize,
    ui: &'a UiColors,
    pal: &'a Palette,
    m: &'a dyn Measure,
}

impl Layouter<'_> {
    fn font_px(&self, depth: u8) -> i32 {
        let mult = match depth {
            0 => 1.0,
            1 => 0.72,
            _ => 0.56,
        };
        (self.base_px * mult).round().max(6.0) as i32
    }

    fn axis_above_baseline(&self, size: i32) -> i32 {
        (size as f32 * 0.28).round() as i32
    }

    fn make_text_box(&self, text: &str, size: i32, family: Family, italic: bool, bold: bool, color: Color) -> MathBox {
        if text.is_empty() {
            return MathBox::empty(size);
        }
        let style = TextStyle {
            size: size.max(6),
            family,
            bold,
            italic,
            color,
            align: Align::Left,
            ..TextStyle::default()
        };
        let raw_w = self.m.text_width(text, &style).max(1);
        let italic_pad = if italic { (size as f32 * 0.12).ceil().max(1.0) as i32 } else { 0 };
        let lh = self.m.line_height(&style).max(size);
        let ascent = (lh as f32 * 0.78).round() as i32;
        let descent = (lh - ascent).max(1);
        let item = Item::Text {
            rect: Rect::new(0, 0, raw_w + italic_pad, lh),
            text: text.to_string(),
            style,
        };
        MathBox { w: raw_w + (italic_pad / 2), ascent, descent, items: vec![item] }
    }

    fn layout(&self, node: &MathNode, depth: u8, at_start: bool) -> MathBox {
        let size = self.font_px(depth);
        if self.rec_depth >= MAX_DEPTH {
            return MathBox::empty(size);
        }
        let child = Layouter { rec_depth: self.rec_depth + 1, ..*self };
        match node {
            MathNode::Seq(nodes) => child.layout_seq(nodes, depth, at_start),
            MathNode::Atom { text, italic, bold, mono } => {
                let family = if *mono { Family::Mono } else { Family::Serif };
                self.make_text_box(text, size, family, *italic, *bold, self.pal.text)
            }
            MathNode::Op(sym) => {
                let inner = self.make_text_box(sym, size, Family::Serif, false, false, self.ui.text_2);
                if at_start && is_unary_op(sym) {
                    inner
                } else {
                    let pad = ((size as f32 * 0.22).round() as i32).max(2);
                    let w = inner.w + 2 * pad;
                    let ascent = inner.ascent;
                    let descent = inner.descent;
                    let mut items = Vec::with_capacity(inner.items.len());
                    inner.emit_into(pad, 0, &mut items);
                    MathBox { w, ascent, descent, items }
                }
            }
            MathNode::Punct(p) => {
                let inner = self.make_text_box(p, size, Family::Serif, false, false, self.pal.text);
                let trail = if matches!(p.as_str(), "," | ";") {
                    ((size as f32 * 0.20).round() as i32).max(2)
                } else {
                    0
                };
                MathBox { w: inner.w + trail, ..inner }
            }
            MathNode::Space(em) => {
                let mut b = MathBox::empty(size);
                b.w = (size as f32 * *em).round().max(0.0) as i32;
                b
            }
            MathNode::Newline => MathBox::empty(size),
            MathNode::Frac { num, den, bar } => child.layout_frac(num, den, *bar, depth),
            MathNode::Sqrt { index, radicand } => child.layout_sqrt(index.as_deref(), radicand, depth),
            MathNode::SupSub { base, sup, sub } => child.layout_supsub(base, sup.as_deref(), sub.as_deref(), depth, at_start),
            MathNode::BigOp { sym, limits_above_below, sub, sup } => {
                child.layout_big_op(sym, *limits_above_below, sub.as_deref(), sup.as_deref(), depth)
            }
            MathNode::Delim { left, inner, right } => {
                let inner_box = child.layout(inner, depth, true);
                self.wrap_delimiters(left, inner_box, right, size)
            }
            MathNode::Accent { kind, inner } => child.layout_accent(*kind, inner, depth),
            MathNode::Matrix { rows, left, right, align } => child.layout_matrix(rows, left, right, *align, depth),
        }
    }

    fn layout_seq(&self, nodes: &[MathNode], depth: u8, at_start: bool) -> MathBox {
        let size = self.font_px(depth);
        if nodes.is_empty() {
            return MathBox::empty(size);
        }
        let mut boxes = Vec::with_capacity(nodes.len());
        let mut prev_allows_unary = at_start;
        for n in nodes {
            boxes.push(self.layout(n, depth, prev_allows_unary));
            prev_allows_unary = match n {
                MathNode::Op(_) | MathNode::Punct(_) | MathNode::Space(_) | MathNode::Newline => true,
                MathNode::Atom { text, .. } => matches!(text.as_str(), "(" | "[" | "{" | ","),
                _ => false,
            };
        }
        let ascent = boxes.iter().map(|b| b.ascent).max().unwrap_or(size);
        let descent = boxes.iter().map(|b| b.descent).max().unwrap_or(2);
        let mut x = 0;
        let mut items = Vec::new();
        for b in boxes {
            let bw = b.w;
            let dy = ascent - b.ascent;
            b.emit_into(x, dy, &mut items);
            x += bw;
        }
        MathBox { w: x, ascent, descent, items }
    }

    fn layout_frac(&self, num: &MathNode, den: &MathNode, bar: bool, depth: u8) -> MathBox {
        let size = self.font_px(depth);
        let child_depth = if depth == 0 { 0 } else { (depth + 1).min(2) };
        let frac_layouter = if depth == 0 {
            Layouter { base_px: self.base_px * 0.88, ..*self }
        } else {
            Layouter { ..*self }
        };
        let nb = frac_layouter.layout(num, child_depth, true);
        let db = frac_layouter.layout(den, child_depth, true);

        let bar_h = if bar { (1.3 * self.scale).round().max(1.0) as i32 } else { 0 };
        let gap = (3.5 * self.scale).round().max(2.0) as i32;
        let pad_x = (4.0 * self.scale).round().max(2.0) as i32;
        let w = nb.w.max(db.w) + 2 * pad_x;
        let bar_y = nb.height() + gap;
        let den_y = bar_y + bar_h + gap;
        let total_h = den_y + db.height();

        let mut items = Vec::with_capacity(nb.items.len() + db.items.len() + 1);
        let nx = (w - nb.w) / 2;
        let dx = (w - db.w) / 2;
        nb.emit_into(nx, 0, &mut items);
        if bar {
            items.push(Item::Fill { rect: Rect::new(0, bar_y, w, bar_h), color: self.ui.text });
        }
        db.emit_into(dx, den_y, &mut items);

        let axis = self.axis_above_baseline(size);
        let ascent = bar_y + bar_h / 2 + axis;
        let descent = (total_h - ascent).max(1);
        MathBox { w, ascent, descent, items }
    }

    fn layout_sqrt(&self, index: Option<&MathNode>, radicand: &MathNode, depth: u8) -> MathBox {
        let size = self.font_px(depth);
        let rb = self.layout(radicand, depth, true);
        let stroke = (1.35 * self.scale).max(1.1);
        let stroke_i = stroke.ceil() as i32;
        let top_pad = (3.5 * self.scale).round().max(2.0) as i32;
        let inner_pad = (2.0 * self.scale).round().max(1.0) as i32;
        let end_pad = (3.0 * self.scale).round().max(2.0) as i32;

        let rad_h = rb.height() + top_pad + stroke_i;
        let hook_w = ((size as f32 * 0.56).max(9.0) + (rad_h as f32 * 0.08)).round() as i32;

        let idx_box = index.map(|ix| self.layout(ix, (depth + 2).min(2), true));
        let idx_extra_x = idx_box.as_ref().map_or(0, |b| (b.w - hook_w / 2).max(0));

        let rad_x = idx_extra_x + hook_w + inner_pad;
        let rad_y = top_pad + stroke_i;
        let total_w = rad_x + rb.w + end_pad;

        let shape_w = (total_w - idx_extra_x).max(4);
        let sw = shape_w as f32;
        let sh = rad_h as f32;
        let hw = hook_w as f32;
        let top_y = stroke * 0.65;

        let segs = vec![
            Seg::Move(0.0, sh * 0.57),
            Seg::Line(hw * 0.26, sh * 0.49),
            Seg::Line(hw * 0.54, (sh - stroke).max(top_y + 2.0)),
            Seg::Line(hw, top_y),
            Seg::Line((sw - 1.0).max(hw + 1.0), top_y),
        ];

        let mut items = Vec::with_capacity(rb.items.len() + 4);
        items.push(Item::Shape {
            rect: Rect::new(idx_extra_x, 0, shape_w, rad_h),
            shape: Arc::new(Vector {
                segs,
                fill: None,
                pen: Some(Pen { color: self.ui.text, width: stroke, dash: Dash::Solid }),
            }),
        });

        let mut min_y = 0;
        let mut idx_placed: Option<(MathBox, i32, i32)> = None;
        if let Some(ib) = idx_box {
            let ix = (idx_extra_x + hook_w / 2 - ib.w).max(0);
            let iy = ((sh * 0.46) as i32 - ib.height()).min(rad_h / 2 - ib.height());
            min_y = min_y.min(iy);
            idx_placed = Some((ib, ix, iy));
        }

        let shift_y = -min_y;
        if shift_y > 0 {
            items[0] = shift_item(items[0].clone(), 0, shift_y);
        }
        if let Some((ib, ix, iy)) = idx_placed {
            ib.emit_into(ix, iy + shift_y, &mut items);
        }
        let ascent = rad_y + shift_y + rb.ascent;
        let total_h = (rad_h + shift_y).max(rad_y + shift_y + rb.height());
        let descent = (total_h - ascent).max(1);
        rb.emit_into(rad_x, rad_y + shift_y, &mut items);

        MathBox { w: total_w, ascent, descent, items }
    }

    fn layout_supsub(
        &self,
        base: &MathNode,
        sup: Option<&MathNode>,
        sub: Option<&MathNode>,
        depth: u8,
        at_start: bool,
    ) -> MathBox {
        let size = self.font_px(depth);
        let bb = self.layout(base, depth, at_start);
        let s_depth = (depth + 1).min(2);
        let sup_b = sup.map(|n| self.layout(n, s_depth, true));
        let sub_b = sub.map(|n| self.layout(n, s_depth, true));

        let gap_x = (1.0 * self.scale).round().max(1.0) as i32;
        let sx = bb.w + gap_x;

        let mut sup_y = sup_b.as_ref().map(|sb| {
            let target_bottom = bb.ascent - (size as f32 * 0.36).round() as i32;
            let from_bl = target_bottom - sb.height();
            let from_top = (sb.height() / 3).min(bb.ascent / 2);
            from_bl.min(-from_top + (size / 5))
        });
        let mut sub_y = sub_b.as_ref().map(|sb| {
            let from_bl = bb.ascent - (size as f32 * 0.14).round() as i32;
            let from_bot = bb.height() - (sb.height() * 2 / 3);
            from_bl.max(from_bot)
        });

        if let (Some(sy), Some(sb), Some(dy)) = (sup_y.as_mut(), sup_b.as_ref(), sub_y.as_mut()) {
            let min_gap = (2.0 * self.scale).round().max(1.0) as i32;
            let overlap = (*sy + sb.height() + min_gap) - *dy;
            if overlap > 0 {
                let half = (overlap + 1) / 2;
                *sy -= half;
                *dy += overlap - half;
            }
        }

        let mut min_y = 0;
        let mut max_y = bb.height();
        if let (Some(sy), Some(sb)) = (sup_y, sup_b.as_ref()) {
            min_y = min_y.min(sy);
            max_y = max_y.max(sy + sb.height());
        }
        if let (Some(dy), Some(sb)) = (sub_y, sub_b.as_ref()) {
            min_y = min_y.min(dy);
            max_y = max_y.max(dy + sb.height());
        }

        let shift_y = -min_y;
        let scripts_w = sup_b.as_ref().map_or(0, |b| b.w).max(sub_b.as_ref().map_or(0, |b| b.w));
        let total_w = if scripts_w > 0 { sx + scripts_w + gap_x } else { bb.w };
        let ascent = bb.ascent + shift_y;
        let descent = (max_y + shift_y - ascent).max(1);

        let mut items = Vec::with_capacity(bb.items.len() + 8);
        bb.emit_into(0, shift_y, &mut items);
        if let (Some(sb), Some(sy)) = (sup_b, sup_y) {
            sb.emit_into(sx, sy + shift_y, &mut items);
        }
        if let (Some(sb), Some(dy)) = (sub_b, sub_y) {
            sb.emit_into(sx, dy + shift_y, &mut items);
        }
        MathBox { w: total_w, ascent, descent, items }
    }

    fn layout_big_op(
        &self,
        sym: &str,
        limits_above_below: bool,
        sub: Option<&MathNode>,
        sup: Option<&MathNode>,
        depth: u8,
    ) -> MathBox {
        let size = self.font_px(depth);
        let is_glyph = sym.chars().count() == 1;
        let op_size = if is_glyph {
            (size as f32 * 1.58).round() as i32
        } else {
            size
        };
        let op_box = self.make_text_box(sym, op_size, Family::Serif, false, false, self.ui.text);
        let s_depth = (depth + 1).min(2);
        let sub_b = sub.map(|n| self.layout(n, s_depth, true));
        let sup_b = sup.map(|n| self.layout(n, s_depth, true));
        let gap = (2.0 * self.scale).round().max(1.0) as i32;
        let trail = ((size as f32 * 0.22).round() as i32).max(2);

        if limits_above_below {
            let core_w = op_box
                .w
                .max(sup_b.as_ref().map_or(0, |b| b.w))
                .max(sub_b.as_ref().map_or(0, |b| b.w));
            let mut y = 0;
            let mut items = Vec::new();
            if let Some(sp) = sup_b {
                let x = (core_w - sp.w) / 2;
                let sh = sp.height();
                sp.emit_into(x, y, &mut items);
                y += sh + gap;
            }
            let op_y = y;
            let op_h = op_box.height();
            let op_x = (core_w - op_box.w) / 2;
            op_box.emit_into(op_x, op_y, &mut items);
            y += op_h;
            if let Some(sb) = sub_b {
                y += gap;
                let x = (core_w - sb.w) / 2;
                let sh = sb.height();
                sb.emit_into(x, y, &mut items);
                y += sh;
            }
            let axis = self.axis_above_baseline(size);
            let ascent = op_y + op_h / 2 + axis;
            let descent = (y - ascent).max(1);
            MathBox { w: core_w + trail, ascent, descent, items }
        } else {
            let sx = op_box.w + gap;
            let op_h = op_box.height();
            let sup_y = sup_b.as_ref().map(|_| 0i32);
            let sub_y = sub_b.as_ref().map(|sb| (op_h - sb.height()).max(op_h / 2));
            let scripts_w = sup_b.as_ref().map_or(0, |b| b.w).max(sub_b.as_ref().map_or(0, |b| b.w));
            let total_w = if scripts_w > 0 { sx + scripts_w + trail } else { op_box.w + trail };
            let total_h = op_h
                .max(sub_b.as_ref().zip(sub_y).map_or(0, |(b, y)| y + b.height()));
            let mut items = Vec::new();
            op_box.emit_into(0, 0, &mut items);
            if let (Some(sp), Some(sy)) = (sup_b, sup_y) {
                sp.emit_into(sx, sy, &mut items);
            }
            if let (Some(sb), Some(dy)) = (sub_b, sub_y) {
                sb.emit_into(sx, dy, &mut items);
            }
            let axis = self.axis_above_baseline(size);
            let ascent = op_h / 2 + axis;
            let descent = (total_h - ascent).max(1);
            MathBox { w: total_w, ascent, descent, items }
        }
    }

    fn wrap_delimiters(&self, left: &str, inner: MathBox, right: &str, size: i32) -> MathBox {
        let dh = inner.height().max((size as f32 * 1.15).round() as i32);
        let pad = (2.0 * self.scale).round().max(1.0) as i32;
        let stroke = (1.35 * self.scale).max(1.1);
        let mut x = 0;
        let mut items = Vec::with_capacity(inner.items.len() + 2);

        if !left.is_empty() {
            let dw = delim_width(left, dh, self.scale);
            if let Some(segs) = delim_segs(left, dw as f32, dh as f32, stroke) {
                items.push(Item::Shape {
                    rect: Rect::new(x, 0, dw, dh),
                    shape: Arc::new(Vector {
                        segs,
                        fill: None,
                        pen: Some(Pen { color: self.ui.text, width: stroke, dash: Dash::Solid }),
                    }),
                });
                x += dw + pad;
            } else {
                let db = self.make_text_box(left, size, Family::Serif, false, false, self.ui.text);
                let dy = (dh - db.height()) / 2;
                let dw = db.w;
                db.emit_into(x, dy, &mut items);
                x += dw + pad;
            }
        }

        let inner_y = (dh - inner.height()) / 2;
        let inner_w = inner.w;
        let inner_ascent = inner.ascent;
        inner.emit_into(x, inner_y, &mut items);
        x += inner_w;

        if !right.is_empty() {
            x += pad;
            let dw = delim_width(right, dh, self.scale);
            if let Some(segs) = delim_segs(right, dw as f32, dh as f32, stroke) {
                items.push(Item::Shape {
                    rect: Rect::new(x, 0, dw, dh),
                    shape: Arc::new(Vector {
                        segs,
                        fill: None,
                        pen: Some(Pen { color: self.ui.text, width: stroke, dash: Dash::Solid }),
                    }),
                });
                x += dw;
            } else {
                let db = self.make_text_box(right, size, Family::Serif, false, false, self.ui.text);
                let dy = (dh - db.height()) / 2;
                let dw = db.w;
                db.emit_into(x, dy, &mut items);
                x += dw;
            }
        }

        let ascent = inner_y + inner_ascent;
        let descent = (dh - ascent).max(1);
        MathBox { w: x, ascent, descent, items }
    }

    fn layout_accent(&self, kind: AccentKind, inner: &MathNode, depth: u8) -> MathBox {
        let ib = self.layout(inner, depth, true);
        let stroke = (1.25 * self.scale).max(1.0);
        let w = ib.w.max((6.0 * self.scale).round() as i32);
        let gap = (2.0 * self.scale).round().max(1.0) as i32;

        if kind == AccentKind::Underline {
            let line_h = stroke.ceil() as i32;
            let bar_y = ib.height() + gap;
            let mut items = Vec::with_capacity(ib.items.len() + 1);
            let ascent = ib.ascent;
            ib.emit_into(0, 0, &mut items);
            items.push(Item::Fill { rect: Rect::new(0, bar_y, w, line_h), color: self.ui.text });
            return MathBox { w, ascent, descent: (bar_y + line_h - ascent).max(1), items };
        }

        let deco_h = match kind {
            AccentKind::Overline => stroke.ceil().max(2.0) as i32,
            AccentKind::Dot | AccentKind::DDot => (3.5 * self.scale).ceil().max(3.0) as i32,
            AccentKind::Hat | AccentKind::Tilde | AccentKind::Vec => (5.5 * self.scale).ceil().max(4.0) as i32,
            AccentKind::Underline => unreachable!(),
        };
        let wf = w as f32;
        let hf = deco_h as f32;
        let mut items = Vec::with_capacity(ib.items.len() + 2);
        match kind {
            AccentKind::Overline => {
                items.push(Item::Fill { rect: Rect::new(0, 0, w, stroke.ceil() as i32), color: self.ui.text });
            }
            AccentKind::Hat => {
                items.push(Item::Shape {
                    rect: Rect::new(0, 0, w, deco_h),
                    shape: Arc::new(Vector {
                        segs: vec![Seg::Move(1.0, hf - 1.0), Seg::Line(wf * 0.5, 1.0), Seg::Line(wf - 1.0, hf - 1.0)],
                        fill: None,
                        pen: Some(Pen { color: self.ui.text, width: stroke, dash: Dash::Solid }),
                    }),
                });
            }
            AccentKind::Tilde => {
                items.push(Item::Shape {
                    rect: Rect::new(0, 0, w, deco_h),
                    shape: Arc::new(Vector {
                        segs: vec![
                            Seg::Move(1.0, hf * 0.65),
                            Seg::Cubic([wf * 0.30, 0.0, wf * 0.70, hf, wf - 1.0, hf * 0.35]),
                        ],
                        fill: None,
                        pen: Some(Pen { color: self.ui.text, width: stroke, dash: Dash::Solid }),
                    }),
                });
            }
            AccentKind::Vec => {
                let cy = hf * 0.5;
                let head = (3.5 * self.scale).min(wf * 0.35);
                items.push(Item::Shape {
                    rect: Rect::new(0, 0, w, deco_h),
                    shape: Arc::new(Vector {
                        segs: vec![
                            Seg::Move(1.0, cy),
                            Seg::Line(wf - 1.0, cy),
                            Seg::Move(wf - 1.0 - head, 1.0),
                            Seg::Line(wf - 1.0, cy),
                            Seg::Line(wf - 1.0 - head, hf - 1.0),
                        ],
                        fill: None,
                        pen: Some(Pen { color: self.ui.text, width: stroke, dash: Dash::Solid }),
                    }),
                });
            }
            AccentKind::Dot | AccentKind::DDot => {
                let r = (1.35 * self.scale).max(1.1);
                let cy = hf * 0.5;
                let mut segs = Vec::new();
                let mut push_dot = |cx: f32| {
                    let k = r * 0.552_284_8;
                    segs.extend([
                        Seg::Move(cx, cy - r),
                        Seg::Cubic([cx + k, cy - r, cx + r, cy - k, cx + r, cy]),
                        Seg::Cubic([cx + r, cy + k, cx + k, cy + r, cx, cy + r]),
                        Seg::Cubic([cx - k, cy + r, cx - r, cy + k, cx - r, cy]),
                        Seg::Cubic([cx - r, cy - k, cx - k, cy - r, cx, cy - r]),
                        Seg::Close,
                    ]);
                };
                if kind == AccentKind::Dot {
                    push_dot(wf * 0.5);
                } else {
                    let spread = (2.4 * self.scale).max(2.0);
                    push_dot((wf * 0.5 - spread).max(r));
                    push_dot((wf * 0.5 + spread).min(wf - r));
                }
                items.push(Item::Shape {
                    rect: Rect::new(0, 0, w, deco_h),
                    shape: Arc::new(Vector { segs, fill: Some(Brush::Solid(self.ui.text)), pen: None }),
                });
            }
            AccentKind::Underline => unreachable!(),
        }
        let body_y = deco_h + gap;
        let ascent = body_y + ib.ascent;
        let descent = ib.descent;
        ib.emit_into(0, body_y, &mut items);
        MathBox { w, ascent, descent, items }
    }

    fn layout_matrix(
        &self,
        rows: &[Vec<MathNode>],
        left: &str,
        right: &str,
        align: MatrixAlign,
        depth: u8,
    ) -> MathBox {
        let size = self.font_px(depth);
        if rows.is_empty() {
            return MathBox::empty(size);
        }
        let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if ncols == 0 {
            return MathBox::empty(size);
        }

        let mut grid: Vec<Vec<MathBox>> = Vec::with_capacity(rows.len());
        let mut col_w = vec![0i32; ncols];
        let mut row_asc = vec![0i32; rows.len()];
        let mut row_desc = vec![0i32; rows.len()];

        for (r_idx, row) in rows.iter().enumerate() {
            let mut rboxes = Vec::with_capacity(row.len());
            for (c_idx, cell) in row.iter().enumerate() {
                let cell_at_start = !(align == MatrixAlign::Alternating && c_idx % 2 == 1);
                let b = self.layout(cell, depth, cell_at_start);
                col_w[c_idx] = col_w[c_idx].max(b.w);
                row_asc[r_idx] = row_asc[r_idx].max(b.ascent);
                row_desc[r_idx] = row_desc[r_idx].max(b.descent);
                rboxes.push(b);
            }
            grid.push(rboxes);
        }

        let col_gap = match align {
            MatrixAlign::Alternating => (4.0 * self.scale).round().max(2.0) as i32,
            MatrixAlign::Left => (12.0 * self.scale).round().max(6.0) as i32,
            MatrixAlign::Center => (16.0 * self.scale).round().max(8.0) as i32,
        };
        let row_gap = (6.0 * self.scale).round().max(4.0) as i32;

        let mut items = Vec::new();
        let mut y = 0;
        let total_w: i32 = col_w.iter().sum::<i32>() + col_gap * (ncols.saturating_sub(1) as i32);
        for (r_idx, row) in grid.into_iter().enumerate() {
            let mut x = 0;
            for (c_idx, cell) in row.into_iter().enumerate() {
                let cw = col_w[c_idx];
                let cx = match align {
                    MatrixAlign::Center => x + (cw - cell.w) / 2,
                    MatrixAlign::Left => x,
                    MatrixAlign::Alternating => {
                        if c_idx % 2 == 0 { x + cw - cell.w } else { x }
                    }
                };
                let cy = y + (row_asc[r_idx] - cell.ascent);
                cell.emit_into(cx, cy, &mut items);
                x += cw + col_gap;
            }
            y += row_asc[r_idx] + row_desc[r_idx];
            if r_idx + 1 < rows.len() {
                y += row_gap;
            }
        }

        let axis = self.axis_above_baseline(size);
        let ascent = y / 2 + axis;
        let descent = (y - ascent).max(1);
        let inner = MathBox { w: total_w, ascent, descent, items };
        if left.is_empty() && right.is_empty() {
            inner
        } else {
            self.wrap_delimiters(left, inner, right, size)
        }
    }
}

fn delim_width(d: &str, h: i32, scale: f32) -> i32 {
    let base = match d {
        "|" => 5.0 * scale,
        "\u{2016}" => 8.0 * scale,
        "{" | "}" => (8.5 * scale) + (h as f32 * 0.05).min(6.0 * scale),
        _ => (6.5 * scale) + (h as f32 * 0.04).min(5.0 * scale),
    };
    base.round().max(4.0) as i32
}

fn delim_segs(d: &str, w: f32, h: f32, sw: f32) -> Option<Vec<Seg>> {
    let top = sw;
    let bot = (h - sw).max(top + 2.0);
    let mid = h * 0.5;
    Some(match d {
        "(" => vec![
            Seg::Move(w - sw, top),
            Seg::Cubic([sw * 0.6, h * 0.22, sw * 0.6, h * 0.78, w - sw, bot]),
        ],
        ")" => vec![
            Seg::Move(sw, top),
            Seg::Cubic([w - sw * 0.6, h * 0.22, w - sw * 0.6, h * 0.78, sw, bot]),
        ],
        "[" => vec![
            Seg::Move(w - sw, top),
            Seg::Line(sw * 1.2, top),
            Seg::Line(sw * 1.2, bot),
            Seg::Line(w - sw, bot),
        ],
        "]" => vec![
            Seg::Move(sw, top),
            Seg::Line(w - sw * 1.2, top),
            Seg::Line(w - sw * 1.2, bot),
            Seg::Line(sw, bot),
        ],
        "{" => {
            let xr = w - sw;
            let xm = w * 0.54;
            let xl = sw;
            let shoulder = (h * 0.12).min(10.0);
            vec![
                Seg::Move(xr, top),
                Seg::Cubic([xm, top, xm, top + shoulder * 0.5, xm, (mid - shoulder).max(top)]),
                Seg::Cubic([xm, mid - shoulder * 0.15, xm, mid, xl, mid]),
                Seg::Cubic([xm, mid, xm, mid + shoulder * 0.15, xm, (mid + shoulder).min(bot)]),
                Seg::Cubic([xm, bot - shoulder * 0.5, xm, bot, xr, bot]),
            ]
        }
        "}" => {
            let xl = sw;
            let xm = w * 0.46;
            let xr = w - sw;
            let shoulder = (h * 0.12).min(10.0);
            vec![
                Seg::Move(xl, top),
                Seg::Cubic([xm, top, xm, top + shoulder * 0.5, xm, (mid - shoulder).max(top)]),
                Seg::Cubic([xm, mid - shoulder * 0.15, xm, mid, xr, mid]),
                Seg::Cubic([xm, mid, xm, mid + shoulder * 0.15, xm, (mid + shoulder).min(bot)]),
                Seg::Cubic([xm, bot - shoulder * 0.5, xm, bot, xl, bot]),
            ]
        }
        "|" => vec![Seg::Move(w * 0.5, top), Seg::Line(w * 0.5, bot)],
        "\u{2016}" => vec![
            Seg::Move(w * 0.34, top),
            Seg::Line(w * 0.34, bot),
            Seg::Move(w * 0.66, top),
            Seg::Line(w * 0.66, bot),
        ],
        "\u{27E8}" => vec![Seg::Move(w - sw, top), Seg::Line(sw, mid), Seg::Line(w - sw, bot)],
        "\u{27E9}" => vec![Seg::Move(sw, top), Seg::Line(w - sw, mid), Seg::Line(sw, bot)],
        "\u{230A}" => vec![Seg::Move(sw * 1.2, top), Seg::Line(sw * 1.2, bot), Seg::Line(w - sw, bot)],
        "\u{230B}" => vec![Seg::Move(w - sw * 1.2, top), Seg::Line(w - sw * 1.2, bot), Seg::Line(sw, bot)],
        "\u{2308}" => vec![Seg::Move(w - sw, top), Seg::Line(sw * 1.2, top), Seg::Line(sw * 1.2, bot)],
        "\u{2309}" => vec![Seg::Move(sw, top), Seg::Line(w - sw * 1.2, top), Seg::Line(w - sw * 1.2, bot)],
        _ => return None,
    })
}

fn split_top_lines(node: MathNode) -> Vec<MathNode> {
    match node {
        MathNode::Seq(nodes) => {
            let mut lines = Vec::new();
            let mut cur = Vec::new();
            for n in nodes {
                if matches!(n, MathNode::Newline) {
                    if !cur.is_empty() {
                        lines.push(MathNode::from_vec(std::mem::take(&mut cur)));
                    }
                } else {
                    cur.push(n);
                }
            }
            if !cur.is_empty() {
                lines.push(MathNode::from_vec(cur));
            }
            lines
        }
        other => vec![other],
    }
}

/// Renders a display LaTeX equation (`$$...$$`) into native vector [`Item`]s centered
/// horizontally inside `max_w`. Returns `(total_height, items)` relative to `(0, 0)`.
pub fn render_display(
    latex: &str,
    max_w: i32,
    scale: f32,
    ui: &UiColors,
    pal: &Palette,
    m: &dyn Measure,
) -> (i32, Vec<Item>) {
    let trimmed = latex.trim();
    if trimmed.is_empty() {
        return (0, Vec::new());
    }
    let ast = Parser::new(trimmed).parse_seq(Stop::Eof);
    let lines = split_top_lines(ast);
    if lines.is_empty() {
        return (0, Vec::new());
    }

    let max_w = max_w.max(40);
    let base_px = (14.5 * 96.0 / 72.0 * scale).max(11.0);
    let mut layouter = Layouter { scale, base_px, rec_depth: 0, ui, pal, m };
    let mut boxes: Vec<MathBox> = lines.iter().map(|ln| layouter.layout(ln, 0, true)).collect();

    // Gently shrink long equations so they fit cleanly inside the formula card without clipping.
    let widest = boxes.iter().map(|b| b.w).max().unwrap_or(0);
    if widest > max_w {
        let ratio = (max_w as f32 / widest as f32).clamp(0.32, 1.0);
        layouter.scale = scale * ratio;
        layouter.base_px = (base_px * ratio).max(7.0);
        boxes = lines.iter().map(|ln| layouter.layout(ln, 0, true)).collect();
    }

    let line_gap = (10.0 * layouter.scale).round().max(6.0) as i32;
    let mut y = 0;
    let mut items = Vec::new();
    for (idx, b) in boxes.into_iter().enumerate() {
        if idx > 0 {
            y += line_gap;
        }
        let h = b.height();
        let dx = ((max_w - b.w) / 2).max(0);
        b.emit_into(dx, y, &mut items);
        y += h;
    }
    (y.max(1), items)
}

// ---------------------------------------------------------------------------------------------
// Unit tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{theme, FixedMeasure};

    fn light_ctx() -> (UiColors, Palette) {
        (UiColors::for_scheme(theme::Scheme::LightClassic, theme::Accent::Ink), Palette::LIGHT)
    }

    #[test]
    fn inline_latex_formats_greek_operators_scripts_and_fractions() {
        assert_eq!(format_inline_latex(r"\alpha + \beta \le \gamma"), "α + β ≤ γ");
        assert_eq!(format_inline_latex(r"x^2 + y_i \in \mathbb{R}"), "x² + yᵢ ∈ ℝ");
        assert_eq!(format_inline_latex(r"\frac{a}{b}"), "a/b");
        assert_eq!(format_inline_latex(r"\sqrt{b^2 - 4ac}"), "√(b² − 4ac)");
        assert_eq!(format_inline_latex(r"\text{where } n \to \infty"), "where n → ∞");
        assert_eq!(format_inline_latex(r"\left(x_0 + 1\right)^n"), "(x₀ + 1)ⁿ");
    }

    #[test]
    fn display_quadratic_formula_emits_fraction_bar_and_vector_radical() {
        let (ui, pal) = light_ctx();
        let (h, items) = render_display(
            r"x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}",
            640,
            1.0,
            &ui,
            &pal,
            &FixedMeasure,
        );
        assert!(h > 30, "quadratic formula should have 2D height > 30, got {h}");
        // Fraction horizontal bar is an Item::Fill.
        assert!(items.iter().any(|i| matches!(i, Item::Fill { rect, .. } if rect.w > 20 && rect.h <= 3)));
        // Radical √ + overbar is a vector Item::Shape.
        assert!(items.iter().any(|i| matches!(i, Item::Shape { shape, .. } if shape.segs.len() >= 4)));
        let texts: Vec<&str> = items
            .iter()
            .filter_map(|i| match i {
                Item::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"x") && texts.contains(&"±") && texts.contains(&"4"), "{texts:?}");
        // Numerator y must sit above denominator y.
        let b_y = items.iter().find_map(|i| match i { Item::Text { rect, text, .. } if text == "b" => Some(rect.y), _ => None }).unwrap();
        let two_den_y = items.iter().rev().find_map(|i| match i { Item::Text { rect, text, .. } if text == "2" => Some(rect.y), _ => None }).unwrap();
        assert!(b_y < two_den_y, "numerator ({b_y}) must be above denominator ({two_den_y})");
    }

    #[test]
    fn display_summation_stacks_limits_above_and_below() {
        let (ui, pal) = light_ctx();
        let (h, items) = render_display(r"\sum_{i=1}^{n} x_i^2", 600, 1.0, &ui, &pal, &FixedMeasure);
        assert!(h > 35, "summation with stacked limits height={h}");
        let find_y = |needle: &str| {
            items.iter().find_map(|i| match i {
                Item::Text { rect, text, .. } if text == needle => Some(rect.y),
                _ => None,
            })
        };
        let n_y = find_y("n").expect("upper limit n");
        let sum_y = find_y("\u{2211}").expect("sigma");
        let one_y = find_y("1").expect("lower limit 1");
        assert!(n_y < sum_y && sum_y < one_y, "expected n ({n_y}) < ∑ ({sum_y}) < 1 ({one_y})");
    }

    #[test]
    fn display_matrix_and_multiline_equations_lay_out_cleanly() {
        let (ui, pal) = light_ctx();
        let (h_mat, mat_items) = render_display(
            r"A = \begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}",
            600,
            1.0,
            &ui,
            &pal,
            &FixedMeasure,
        );
        assert!(h_mat > 30);
        // Stretchy vector parentheses on left and right.
        let shapes = mat_items.iter().filter(|i| matches!(i, Item::Shape { .. })).count();
        assert!(shapes >= 2, "expected left & right vector parens, got {shapes}");
        let y_of = |t: &str| {
            mat_items.iter().find_map(|i| match i {
                Item::Text { rect, text, .. } if text == t => Some((rect.x, rect.y)),
                _ => None,
            })
        };
        let (x1, y1) = y_of("1").unwrap();
        let (x2, y2) = y_of("2").unwrap();
        let (x3, y3) = y_of("3").unwrap();
        assert_eq!(y1, y2, "matrix row 1 aligned");
        assert!(x2 > x1, "matrix col 2 right of col 1");
        assert!(y3 > y1, "matrix row 2 below row 1");
        assert_eq!(x1, x3, "matrix col 1 aligned");

        // Multi-line equation via `\\` and malformed input safety.
        let (h_ml, _) = render_display(r"a = 1 \\ b = 2", 600, 1.0, &ui, &pal, &FixedMeasure);
        assert!(h_ml > 30);
        let (h_empty, empty_items) = render_display("   ", 600, 1.0, &ui, &pal, &FixedMeasure);
        assert_eq!(h_empty, 0);
        assert!(empty_items.is_empty());
        let _ = render_display(r"\frac{\left({{{{{ \begin{pmatrix} a", 400, 1.0, &ui, &pal, &FixedMeasure);
    }

    #[test]
    fn deep_braceless_commands_and_huge_equations_never_overflow_stack() {
        let (ui, pal) = light_ctx();
        let nested_frac = r"\frac".repeat(400) + "a" + &"b".repeat(400);
        let _ = format_inline_latex(&nested_frac);
        let _ = render_display(&nested_frac, 400, 1.0, &ui, &pal, &FixedMeasure);

        let chained_sup = "x".to_string() + &"^a".repeat(3000);
        let _ = format_inline_latex(&chained_sup);
        let _ = render_display(&chained_sup, 400, 1.0, &ui, &pal, &FixedMeasure);

        let huge_terms = (0..5000).map(|i| format!("x_{i} + ")).collect::<String>() + "1";
        let (_, items) = render_display(&huge_terms, 600, 1.0, &ui, &pal, &FixedMeasure);
        assert!(items.len() <= MAX_NODES * 4);
    }

    #[test]
    fn blackboard_e_f_avoid_smp_tofu_while_preserving_bmp_symbols() {
        let (ui, pal) = light_ctx();
        let inline = format_inline_latex(r"\mathbb{E}[X] + \mathbb{F} + \mathbb{R}");
        assert!(!inline.contains('\u{1D53C}') && !inline.contains('\u{1D53D}'), "{inline}");
        assert!(inline.contains('E') && inline.contains('F') && inline.contains('\u{211D}'), "{inline}");

        let (_, items) = render_display(r"\mathbb{E}[X] \in \mathbb{R}", 400, 1.0, &ui, &pal, &FixedMeasure);
        assert!(items.iter().any(|i| matches!(i, Item::Text { text, style, .. } if text == "E" && style.bold && !style.italic)));
        assert!(items.iter().any(|i| matches!(i, Item::Text { text, .. } if text == "\u{211D}")));
    }

    #[test]
    fn wide_equation_scales_down_below_half_to_fit_card() {
        let (ui, pal) = light_ctx();
        let wide = "a + b + c + d + e + f + g + h + i + j + k + l + m + n + o + p + q + r";
        let (_, items) = render_display(wide, 280, 1.0, &ui, &pal, &FixedMeasure);
        let max_right = items
            .iter()
            .map(|i| match i {
                Item::Fill { rect, .. } | Item::Text { rect, .. } | Item::Bitmap { rect, .. } | Item::Shape { rect, .. } => rect.right(),
            })
            .max()
            .unwrap_or(0);
        assert!(max_right <= 300, "wide equation should scale down cleanly to fit 280px: max_right={max_right}");
    }
}
