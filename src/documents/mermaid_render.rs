//! Pure-Rust Mermaid diagram parser and native vector renderer for QView's flow engine.
//!
//! Renders common Mermaid diagram types directly into [`Item::Shape`] and [`Item::Text`]
//! primitives without WebView2 or external crates:
//! - Flowcharts & Graphs (`flowchart TD/TB/LR/RL/BT`, `graph ...`) with node shapes,
//!   labeled/chained/styled edges, cycle-safe topological layering and `subgraph` frames;
//! - State Diagrams (`stateDiagram`, `stateDiagram-v2`) with start/end dots and transitions;
//! - Sequence Diagrams (`sequenceDiagram`) with participants/actors, lifelines, arrows,
//!   self-calls, notes and `loop`/`alt`/`opt` frames;
//! - Pie Charts (`pie [showData] [title ...]`) with vector wedges and percentage legends.

use std::{
    collections::{HashMap, VecDeque},
    f32::consts::{FRAC_PI_2, TAU},
    sync::Arc,
};

use crate::host_frame::mix;

use super::{
    file_icons::rounded_rect_segs,
    theme::{Palette, UiColors},
    Align, Brush, Color, Dash, Family, Item, Measure, Pen, Rect, Seg, TextStyle, Vector,
};

// ---------------------------------------------------------------------------------------------
// Diagram type detection & dispatch

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiagramType {
    Flowchart,
    State,
    Sequence,
    Pie,
    Unknown,
}

/// Strips optional YAML frontmatter (`---\n...\n---`), blank lines and `%%` comments to find
/// the first meaningful Mermaid directive line.
fn first_directive_line(src: &str) -> &str {
    let mut lines = src.lines().peekable();
    // Skip leading blank lines and comments.
    while let Some(&ln) = lines.peek() {
        let t = ln.trim();
        if t.is_empty() || t.starts_with("%%") {
            lines.next();
        } else {
            break;
        }
    }
    // Optional YAML frontmatter block `--- ... ---`.
    if lines.peek().is_some_and(|l| l.trim() == "---") {
        lines.next();
        for ln in lines.by_ref() {
            if ln.trim() == "---" {
                break;
            }
        }
    }
    for ln in lines {
        let t = ln.trim();
        if !t.is_empty() && !t.starts_with("%%") {
            return t;
        }
    }
    ""
}

fn classify(src: &str) -> DiagramType {
    let first = first_directive_line(src).to_ascii_lowercase();
    let tok = first.split_whitespace().next().unwrap_or("");
    if tok == "flowchart" || tok == "graph" {
        DiagramType::Flowchart
    } else if tok == "sequencediagram" {
        DiagramType::Sequence
    } else if tok == "statediagram" || tok == "statediagram-v2" {
        DiagramType::State
    } else if tok == "pie" {
        DiagramType::Pie
    } else {
        DiagramType::Unknown
    }
}

/// Returns a concise Chinese title describing the Mermaid diagram type.
pub fn detect_title(src: &str) -> &'static str {
    match classify(src) {
        DiagramType::Flowchart => "Mermaid 流程图",
        DiagramType::Sequence => "Mermaid 时序图",
        DiagramType::State => "Mermaid 状态图",
        DiagramType::Pie => "Mermaid 饼图",
        DiagramType::Unknown => "Mermaid 图表",
    }
}

/// Renders a supported Mermaid diagram into native vector [`Item`]s fitting inside `max_w`.
/// Returns `None` when empty or unsupported so the caller can fall back to raw source view.
pub fn render(
    src: &str,
    max_w: i32,
    scale: f32,
    ui: &UiColors,
    pal: &Palette,
    m: &dyn Measure,
) -> Option<(i32, Vec<Item>)> {
    let max_w = max_w.max(120);
    match classify(src) {
        DiagramType::Flowchart => render_flowchart(src, false, max_w, scale, ui, pal, m),
        DiagramType::State => render_flowchart(src, true, max_w, scale, ui, pal, m),
        DiagramType::Sequence => render_sequence(src, max_w, scale, ui, pal, m),
        DiagramType::Pie => render_pie(src, max_w, scale, ui, pal, m),
        DiagramType::Unknown => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Shared drawing & text wrapping helpers

fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && i + 1 < bytes.len() && bytes[i] == b'%' && bytes[i + 1] == b'%' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn split_semicolons(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut depth = 0i32;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '[' | '(' | '{' if !in_quotes => depth += 1,
            ']' | ')' | '}' if !in_quotes => depth = (depth - 1).max(0),
            ';' if !in_quotes && depth == 0 => {
                let s = line[start..idx].trim();
                if !s.is_empty() {
                    out.push(s);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn clean_label(raw: &str) -> String {
    let mut s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s = &s[1..s.len() - 1];
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s = &s[1..s.len() - 1];
    }
    s.replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("<BR/>", "\n")
        .replace("<BR>", "\n")
        .replace("\\n", "\n")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn wrap_label(text: &str, max_w: i32, style: &TextStyle, m: &dyn Measure) -> Vec<String> {
    let max_w = max_w.max(24);
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let trimmed = para.trim();
        if trimmed.is_empty() {
            continue;
        }
        if m.text_width(trimmed, style) <= max_w {
            lines.push(trimmed.to_string());
            continue;
        }
        let mut cur = String::new();
        for ch in trimmed.chars() {
            let mut next = cur.clone();
            next.push(ch);
            if !cur.is_empty() && m.text_width(&next, style) > max_w {
                if let Some(sp) = cur.rfind(' ') {
                    if sp > 0 && cur[..sp].chars().count() >= 2 {
                        let left = cur[..sp].trim_end().to_string();
                        let carry = cur[sp + 1..].to_string();
                        lines.push(left);
                        cur = carry;
                        cur.push(ch);
                        continue;
                    }
                }
                lines.push(std::mem::take(&mut cur));
                if ch != ' ' {
                    cur.push(ch);
                }
            } else {
                cur = next;
            }
        }
        if !cur.trim().is_empty() {
            lines.push(cur.trim().to_string());
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn ellipse_segs(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<Seg> {
    let kx = rx * 0.552_284_8;
    let ky = ry * 0.552_284_8;
    vec![
        Seg::Move(cx, cy - ry),
        Seg::Cubic([cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy]),
        Seg::Cubic([cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry]),
        Seg::Cubic([cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy]),
        Seg::Cubic([cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry]),
        Seg::Close,
    ]
}

fn push_shape(items: &mut Vec<Item>, rect: Rect, segs: Vec<Seg>, fill: Option<Color>, pen: Option<Pen>) {
    if rect.w <= 0 || rect.h <= 0 || segs.is_empty() {
        return;
    }
    items.push(Item::Shape {
        rect,
        shape: Arc::new(Vector { segs, fill: fill.map(Brush::Solid), pen }),
    });
}

fn push_arrowhead(items: &mut Vec<Item>, tip: (f32, f32), from: (f32, f32), size: f32, color: Color) {
    let dx = tip.0 - from.0;
    let dy = tip.1 - from.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.001 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let px = -uy;
    let py = ux;
    let back_x = tip.0 - ux * size;
    let back_y = tip.1 - uy * size;
    let half_w = size * 0.44;
    let p1 = (back_x + px * half_w, back_y + py * half_w);
    let p2 = (back_x - px * half_w, back_y - py * half_w);

    let min_x = tip.0.min(p1.0).min(p2.0).floor() - 1.0;
    let min_y = tip.1.min(p1.1).min(p2.1).floor() - 1.0;
    let max_x = tip.0.max(p1.0).max(p2.0).ceil() + 1.0;
    let max_y = tip.1.max(p1.1).max(p2.1).ceil() + 1.0;
    let rect = Rect::new(min_x as i32, min_y as i32, (max_x - min_x).max(2.0) as i32, (max_y - min_y).max(2.0) as i32);
    let segs = vec![
        Seg::Move(tip.0 - min_x, tip.1 - min_y),
        Seg::Line(p1.0 - min_x, p1.1 - min_y),
        Seg::Line(p2.0 - min_x, p2.1 - min_y),
        Seg::Close,
    ];
    push_shape(items, rect, segs, Some(color), None);
}

fn push_cubic_curve(
    items: &mut Vec<Item>,
    p0: (f32, f32),
    c1: (f32, f32),
    c2: (f32, f32),
    p3: (f32, f32),
    pen: Pen,
) {
    let pad = pen.width.ceil() + 2.0;
    let min_x = p0.0.min(c1.0).min(c2.0).min(p3.0).floor() - pad;
    let min_y = p0.1.min(c1.1).min(c2.1).min(p3.1).floor() - pad;
    let max_x = p0.0.max(c1.0).max(c2.0).max(p3.0).ceil() + pad;
    let max_y = p0.1.max(c1.1).max(c2.1).max(p3.1).ceil() + pad;
    let rect = Rect::new(min_x as i32, min_y as i32, (max_x - min_x).max(2.0) as i32, (max_y - min_y).max(2.0) as i32);
    let segs = vec![
        Seg::Move(p0.0 - min_x, p0.1 - min_y),
        Seg::Cubic([c1.0 - min_x, c1.1 - min_y, c2.0 - min_x, c2.1 - min_y, p3.0 - min_x, p3.1 - min_y]),
    ];
    push_shape(items, rect, segs, None, Some(pen));
}

fn cubic_mid(p0: (f32, f32), c1: (f32, f32), c2: (f32, f32), p3: (f32, f32)) -> (f32, f32) {
    (
        0.125 * p0.0 + 0.375 * c1.0 + 0.375 * c2.0 + 0.125 * p3.0,
        0.125 * p0.1 + 0.375 * c1.1 + 0.375 * c2.1 + 0.125 * p3.1,
    )
}

fn push_line(items: &mut Vec<Item>, a: (f32, f32), b: (f32, f32), pen: Pen) {
    let pad = pen.width.ceil() + 2.0;
    let min_x = a.0.min(b.0).floor() - pad;
    let min_y = a.1.min(b.1).floor() - pad;
    let max_x = a.0.max(b.0).ceil() + pad;
    let max_y = a.1.max(b.1).ceil() + pad;
    let rect = Rect::new(min_x as i32, min_y as i32, (max_x - min_x).max(2.0) as i32, (max_y - min_y).max(2.0) as i32);
    push_shape(
        items,
        rect,
        vec![Seg::Move(a.0 - min_x, a.1 - min_y), Seg::Line(b.0 - min_x, b.1 - min_y)],
        None,
        Some(pen),
    );
}

// ---------------------------------------------------------------------------------------------
// Engine 1: Flowchart / Graph / StateDiagram

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    TB,
    BT,
    LR,
    RL,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeShape {
    Rect,
    Rounded,
    Stadium,
    Diamond,
    Circle,
    Database,
    Hexagon,
    StartDot,
    EndDot,
}

#[derive(Clone, Debug)]
struct FlowNode {
    label: String,
    shape: NodeShape,
    subgraph: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeLine {
    Solid,
    Dashed,
    Thick,
}

#[derive(Clone, Debug)]
struct FlowEdge {
    from: usize,
    to: usize,
    label: Option<String>,
    line: EdgeLine,
    arrow_end: bool,
    arrow_start: bool,
}

#[derive(Clone, Debug)]
struct Subgraph {
    title: String,
    members: Vec<usize>,
}

struct FlowGraph {
    dir: Dir,
    nodes: Vec<FlowNode>,
    index: HashMap<String, usize>,
    edges: Vec<FlowEdge>,
    subgraphs: Vec<Subgraph>,
    state_dot_seq: usize,
}

impl FlowGraph {
    fn new(dir: Dir) -> Self {
        FlowGraph {
            dir,
            nodes: Vec::new(),
            index: HashMap::new(),
            edges: Vec::new(),
            subgraphs: Vec::new(),
            state_dot_seq: 0,
        }
    }

    fn ensure_node(
        &mut self,
        id: &str,
        label: Option<String>,
        shape: Option<NodeShape>,
        active_sg: Option<usize>,
    ) -> usize {
        if let Some(&idx) = self.index.get(id) {
            if let Some(sh) = shape {
                self.nodes[idx].shape = sh;
            }
            if let Some(lbl) = label {
                if !lbl.is_empty() {
                    self.nodes[idx].label = lbl;
                }
            }
            if self.nodes[idx].subgraph.is_none() {
                if let Some(sg) = active_sg {
                    self.nodes[idx].subgraph = Some(sg);
                    if !self.subgraphs[sg].members.contains(&idx) {
                        self.subgraphs[sg].members.push(idx);
                    }
                }
            }
            return idx;
        }
        let idx = self.nodes.len();
        let sh = shape.unwrap_or(NodeShape::Rect);
        let lbl = label.filter(|s| !s.is_empty()).unwrap_or_else(|| id.to_string());
        self.nodes.push(FlowNode {
            label: lbl,
            shape: sh,
            subgraph: active_sg,
        });
        self.index.insert(id.to_string(), idx);
        if let Some(sg) = active_sg {
            self.subgraphs[sg].members.push(idx);
        }
        idx
    }

    fn new_state_dot(&mut self, is_end: bool, active_sg: Option<usize>) -> usize {
        self.state_dot_seq += 1;
        let id = format!("__dot_{}", self.state_dot_seq);
        let shape = if is_end { NodeShape::EndDot } else { NodeShape::StartDot };
        self.ensure_node(&id, Some(String::new()), Some(shape), active_sg)
    }
}

fn parse_dir_token(tok: &str) -> Option<Dir> {
    match tok.to_ascii_uppercase().as_str() {
        "TD" | "TB" => Some(Dir::TB),
        "BT" => Some(Dir::BT),
        "LR" => Some(Dir::LR),
        "RL" => Some(Dir::RL),
        _ => None,
    }
}

fn parse_flowchart(src: &str, is_state: bool) -> Option<FlowGraph> {
    let mut graph = FlowGraph::new(Dir::TB);
    let mut sg_stack: Vec<usize> = Vec::new();
    let mut saw_header = false;
    let mut in_frontmatter = false;
    let mut started = false;

    for raw_line in src.lines() {
        let stripped = strip_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if !started && stripped == "---" {
            in_frontmatter = true;
            started = true;
            continue;
        }
        if in_frontmatter {
            if stripped == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        started = true;

        if !saw_header {
            saw_header = true;
            let mut parts = stripped.split_whitespace();
            let head = parts.next().unwrap_or("").to_ascii_lowercase();
            if head == "flowchart" || head == "graph" {
                if let Some(d) = parts.next().and_then(parse_dir_token) {
                    graph.dir = d;
                }
            }
            continue;
        }

        for stmt in split_semicolons(stripped) {
            let s = stmt.trim();
            if s.is_empty() {
                continue;
            }
            let lower = s.to_ascii_lowercase();
            if lower.starts_with("classdef ")
                || lower.starts_with("class ")
                || lower.starts_with("style ")
                || lower.starts_with("linkstyle ")
                || lower.starts_with("click ")
                || lower.starts_with("acctitle")
                || lower.starts_with("accdescr")
                || lower.starts_with("note ")
            {
                continue;
            }
            if let Some(rest) = s.strip_prefix("direction ").or_else(|| s.strip_prefix("Direction ")) {
                if let Some(d) = rest.split_whitespace().next().and_then(parse_dir_token) {
                    if sg_stack.is_empty() {
                        graph.dir = d;
                    }
                }
                continue;
            }
            if lower == "end" || s == "}" {
                sg_stack.pop();
                continue;
            }
            if lower.starts_with("subgraph ") || lower == "subgraph" {
                let rest = s.get(8..).unwrap_or("").trim();
                let title = parse_subgraph_title(rest);
                let sg_id = graph.subgraphs.len();
                graph.subgraphs.push(Subgraph { title, members: Vec::new() });
                sg_stack.push(sg_id);
                continue;
            }
            let active_sg = sg_stack.last().copied();
            if is_state {
                parse_state_stmt(s, &mut graph, &mut sg_stack, active_sg);
            } else {
                parse_flow_stmt(s, &mut graph, active_sg);
            }
        }
    }

    if graph.nodes.is_empty() {
        return None;
    }
    Some(graph)
}

fn parse_subgraph_title(rest: &str) -> String {
    let r = rest.trim();
    if r.is_empty() {
        return "分组".to_string();
    }
    // `subgraph id [Visible Title]`
    if let (Some(lb), Some(rb)) = (r.find('['), r.rfind(']')) {
        if rb > lb {
            let inner = clean_label(&r[lb + 1..rb]);
            if !inner.is_empty() {
                return inner;
            }
        }
    }
    clean_label(r)
}

fn parse_state_stmt(s: &str, graph: &mut FlowGraph, sg_stack: &mut Vec<usize>, active_sg: Option<usize>) {
    // Composite state: `state Name {` or `state "Desc" as Name {`
    if s.ends_with('{') {
        let head = s.trim_end_matches('{').trim();
        let title = head.strip_prefix("state ").unwrap_or(head).trim();
        let sg_id = graph.subgraphs.len();
        graph.subgraphs.push(Subgraph { title: clean_label(title), members: Vec::new() });
        sg_stack.push(sg_id);
        return;
    }
    // `state "Description" as id`
    if let Some(rest) = s.strip_prefix("state ") {
        if let Some(as_pos) = rest.rfind(" as ") {
            let desc = clean_label(&rest[..as_pos]);
            let id = rest[as_pos + 4..].trim();
            if !id.is_empty() {
                graph.ensure_node(id, Some(desc), Some(NodeShape::Rounded), active_sg);
                return;
            }
        }
    }
    // Transition: `A --> B : label` or `A --> B`
    if let Some(arrow_pos) = s.find("-->").or_else(|| s.find("->")) {
        let arrow_len = if s[arrow_pos..].starts_with("-->") { 3 } else { 2 };
        let lhs = s[..arrow_pos].trim();
        let rhs_all = s[arrow_pos + arrow_len..].trim();
        let (rhs, label) = match rhs_all.find(':') {
            Some(c) => {
                let lbl = clean_label(&rhs_all[c + 1..]);
                (rhs_all[..c].trim(), (!lbl.is_empty()).then_some(lbl))
            }
            None => (rhs_all, None),
        };
        if !lhs.is_empty() && !rhs.is_empty() {
            let from = if lhs == "[*]" {
                graph.new_state_dot(false, active_sg)
            } else {
                graph.ensure_node(lhs, None, Some(NodeShape::Rounded), active_sg)
            };
            let to = if rhs == "[*]" {
                graph.new_state_dot(true, active_sg)
            } else {
                graph.ensure_node(rhs, None, Some(NodeShape::Rounded), active_sg)
            };
            graph.edges.push(FlowEdge {
                from,
                to,
                label,
                line: EdgeLine::Solid,
                arrow_end: true,
                arrow_start: false,
            });
            return;
        }
    }
    // State description: `id : Description`
    if let Some((id, desc)) = s.split_once(':') {
        let id = id.trim();
        let desc = clean_label(desc);
        if !id.is_empty() && !id.contains(' ') {
            graph.ensure_node(id, Some(desc), Some(NodeShape::Rounded), active_sg);
        }
    }
}

fn parse_flow_stmt(stmt: &str, graph: &mut FlowGraph, active_sg: Option<usize>) {
    let mut rest = stmt.trim();
    let Some((mut sources, after)) = parse_node_group(rest, graph, active_sg) else {
        return;
    };
    rest = after.trim_start();
    while !rest.is_empty() {
        let Some((edge_spec, after_edge)) = parse_edge_op(rest) else {
            break;
        };
        rest = after_edge.trim_start();
        let Some((targets, after_targets)) = parse_node_group(rest, graph, active_sg) else {
            break;
        };
        for &src in &sources {
            for &dst in &targets {
                graph.edges.push(FlowEdge {
                    from: src,
                    to: dst,
                    label: edge_spec.label.clone(),
                    line: edge_spec.line,
                    arrow_end: edge_spec.arrow_end,
                    arrow_start: edge_spec.arrow_start,
                });
            }
        }
        sources = targets;
        rest = after_targets.trim_start();
    }
}

fn parse_node_group<'a>(
    mut s: &'a str,
    graph: &mut FlowGraph,
    active_sg: Option<usize>,
) -> Option<(Vec<usize>, &'a str)> {
    let mut ids = Vec::new();
    let (first, after) = parse_node_ref(s, graph, active_sg)?;
    ids.push(first);
    s = after.trim_start();
    while let Some(rem) = s.strip_prefix('&') {
        let rem = rem.trim_start();
        let Some((next_id, next_after)) = parse_node_ref(rem, graph, active_sg) else {
            break;
        };
        ids.push(next_id);
        s = next_after.trim_start();
    }
    Some((ids, s))
}

fn parse_node_ref<'a>(
    s: &'a str,
    graph: &mut FlowGraph,
    active_sg: Option<usize>,
) -> Option<(usize, &'a str)> {
    let s = s.trim_start();
    let mut id_end = 0usize;
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    for (pos, &(byte_i, ch)) in chars.iter().enumerate() {
        let ok = if pos == 0 {
            ch.is_alphanumeric() || ch == '_'
        } else if ch.is_alphanumeric() || ch == '_' {
            true
        } else if ch == '-' {
            // Allow single hyphen inside node IDs (e.g. `auth-svc`) unless starting an edge op.
            chars
                .get(pos + 1)
                .is_some_and(|&(_, next)| next.is_alphanumeric() || next == '_')
        } else {
            false
        };
        if ok {
            id_end = byte_i + ch.len_utf8();
        } else {
            break;
        }
    }
    if id_end == 0 {
        return None;
    }
    let id = &s[..id_end];
    let mut rest = &s[id_end..];

    // Optional shape + label delimiter immediately attached to the node ID.
    let shapes: [(&str, &str, NodeShape); 11] = [
        ("([", "])", NodeShape::Stadium),
        ("(((", ")))", NodeShape::Circle),
        ("((", "))", NodeShape::Circle),
        ("[(", ")]", NodeShape::Database),
        ("[[", "]]", NodeShape::Rect),
        ("{{", "}}", NodeShape::Hexagon),
        ("[/", "/]", NodeShape::Rect),
        ("[\\", "\\]", NodeShape::Rect),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Diamond),
    ];

    let mut label = None;
    let mut shape = None;
    for (open, close, sh) in shapes {
        if rest.starts_with(open) {
            if let Some((inner, consumed)) = scan_delimited(rest, open.len(), close) {
                label = Some(clean_label(inner));
                shape = Some(sh);
                rest = &rest[consumed..];
                break;
            }
        }
    }

    // Optional Mermaid class shorthand `:::className`.
    if let Some(after_cls) = rest.strip_prefix(":::") {
        let mut cls_end = 0;
        for (i, c) in after_cls.char_indices() {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                cls_end = i + c.len_utf8();
            } else {
                break;
            }
        }
        rest = &after_cls[cls_end..];
    }

    let node_idx = graph.ensure_node(id, label, shape, active_sg);
    Some((node_idx, rest))
}

fn scan_delimited<'a>(s: &'a str, open_len: usize, close: &str) -> Option<(&'a str, usize)> {
    let body = &s[open_len..];
    let mut in_quotes = false;
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && body[i..].starts_with(close) {
            return Some((&body[..i], open_len + i + close.len()));
        }
        i += body[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

struct EdgeSpec {
    line: EdgeLine,
    arrow_end: bool,
    arrow_start: bool,
    label: Option<String>,
}

fn parse_edge_op(s: &str) -> Option<(EdgeSpec, &str)> {
    let s = s.trim_start();

    // Labeled inline-text forms: `-- text -->`, `-- text ---`, `-. text .->`, `== text ==>`.
    for (prefix, end_toks, line) in [
        ("-- ", &["-->", "---"][..], EdgeLine::Solid),
        ("-. ", &[".->", ".-"][..], EdgeLine::Dashed),
        ("== ", &["==>", "==="][..], EdgeLine::Thick),
    ] {
        if let Some(after_p) = s.strip_prefix(prefix) {
            let mut best: Option<(usize, &str)> = None;
            for &end_tok in end_toks {
                if let Some(pos) = after_p.find(end_tok) {
                    if best.map_or(true, |(b, _)| pos < b) {
                        best = Some((pos, end_tok));
                    }
                }
            }
            if let Some((pos, end_tok)) = best {
                let lbl = clean_label(&after_p[..pos]);
                let rest = &after_p[pos + end_tok.len()..];
                let arrow_end = end_tok.ends_with('>');
                return Some((
                    EdgeSpec {
                        line,
                        arrow_end,
                        arrow_start: false,
                        label: (!lbl.is_empty()).then_some(lbl),
                    },
                    rest,
                ));
            }
        }
    }

    // Direct arrow tokens (longest first).
    let ops: [(&str, EdgeLine, bool, bool); 16] = [
        ("<-.->", EdgeLine::Dashed, true, true),
        ("<-->", EdgeLine::Solid, true, true),
        ("<==>", EdgeLine::Thick, true, true),
        ("-..->", EdgeLine::Dashed, true, false),
        ("-.->", EdgeLine::Dashed, true, false),
        ("-..-", EdgeLine::Dashed, false, false),
        ("-.-", EdgeLine::Dashed, false, false),
        ("===>", EdgeLine::Thick, true, false),
        ("==>", EdgeLine::Thick, true, false),
        ("===", EdgeLine::Thick, false, false),
        ("---->", EdgeLine::Solid, true, false),
        ("--->", EdgeLine::Solid, true, false),
        ("-->", EdgeLine::Solid, true, false),
        ("->", EdgeLine::Solid, true, false),
        ("----", EdgeLine::Solid, false, false),
        ("---", EdgeLine::Solid, false, false),
    ];

    for (tok, line, arrow_end, arrow_start) in ops {
        if let Some(mut rest) = s.strip_prefix(tok) {
            let trimmed = rest.trim_start();
            let mut label = None;
            if let Some(after_bar) = trimmed.strip_prefix('|') {
                if let Some(end_bar) = after_bar.find('|') {
                    let lbl = clean_label(&after_bar[..end_bar]);
                    if !lbl.is_empty() {
                        label = Some(lbl);
                    }
                    rest = &after_bar[end_bar + 1..];
                }
            }
            return Some((EdgeSpec { line, arrow_end, arrow_start, label }, rest));
        }
    }
    None
}

/// Identifies back-edges via 3-color DFS so layered layout never loops on cyclic graphs.
fn find_back_edges(n: usize, edges: &[FlowEdge]) -> Vec<bool> {
    let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    for (ei, e) in edges.iter().enumerate() {
        adj[e.from].push((e.to, ei));
    }
    let mut back = vec![false; edges.len()];
    let mut state = vec![0u8; n]; // 0 = white, 1 = gray, 2 = black

    for start in 0..n {
        if state[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        state[start] = 1;
        while let Some((u, next_i)) = stack.last_mut() {
            let u = *u;
            if *next_i < adj[u].len() {
                let (v, ei) = adj[u][*next_i];
                *next_i += 1;
                if state[v] == 1 {
                    back[ei] = true;
                } else if state[v] == 0 {
                    state[v] = 1;
                    stack.push((v, 0));
                }
            } else {
                state[u] = 2;
                stack.pop();
            }
        }
    }
    back
}

fn assign_layers(n: usize, edges: &[FlowEdge], back: &[bool]) -> Vec<Vec<usize>> {
    let mut in_deg = vec![0usize; n];
    let mut dag_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ei, e) in edges.iter().enumerate() {
        if back[ei] || e.from == e.to {
            continue;
        }
        dag_adj[e.from].push(e.to);
        in_deg[e.to] += 1;
    }
    let mut q = VecDeque::new();
    for (i, &deg) in in_deg.iter().enumerate() {
        if deg == 0 {
            q.push_back(i);
        }
    }
    let mut layer = vec![0usize; n];
    while let Some(u) = q.pop_front() {
        for &v in &dag_adj[u] {
            layer[v] = layer[v].max(layer[u] + 1);
            in_deg[v] -= 1;
            if in_deg[v] == 0 {
                q.push_back(v);
            }
        }
    }
    let max_layer = layer.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_layer + 1];
    for (idx, &l) in layer.iter().enumerate() {
        layers[l].push(idx);
    }

    // 2-pass barycenter ordering to reduce edge crossings.
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ei, e) in edges.iter().enumerate() {
        if !back[ei] && e.from != e.to {
            preds[e.to].push(e.from);
            succs[e.from].push(e.to);
        }
    }
    let mut slot = vec![0usize; n];
    for _ in 0..2 {
        for l in 0..layers.len() {
            for (pos, &u) in layers[l].iter().enumerate() {
                slot[u] = pos;
            }
            if l + 1 < layers.len() {
                layers[l + 1].sort_by(|&a, &b| {
                    let avg = |u: usize| -> f32 {
                        let ps: Vec<usize> = preds[u].iter().copied().filter(|&p| layer[p] == l).collect();
                        if ps.is_empty() {
                            slot[u] as f32
                        } else {
                            ps.iter().map(|&p| slot[p] as f32).sum::<f32>() / ps.len() as f32
                        }
                    };
                    avg(a).total_cmp(&avg(b)).then_with(|| a.cmp(&b))
                });
            }
        }
        for l in (0..layers.len()).rev() {
            for (pos, &u) in layers[l].iter().enumerate() {
                slot[u] = pos;
            }
            if l > 0 {
                layers[l - 1].sort_by(|&a, &b| {
                    let avg = |u: usize| -> f32 {
                        let ss: Vec<usize> = succs[u].iter().copied().filter(|&s| layer[s] == l).collect();
                        if ss.is_empty() {
                            slot[u] as f32
                        } else {
                            ss.iter().map(|&s| slot[s] as f32).sum::<f32>() / ss.len() as f32
                        }
                    };
                    avg(a).total_cmp(&avg(b)).then_with(|| a.cmp(&b))
                });
            }
        }
    }
    layers
}

struct PlacedNode {
    rect: Rect,
    lines: Vec<String>,
}

fn layout_flowchart_pass(
    graph: &FlowGraph,
    layers: &[Vec<usize>],
    s: f32,
    max_w: i32,
    m: &dyn Measure,
) -> (Vec<PlacedNode>, TextStyle, i32, i32) {
    let horizontal = matches!(graph.dir, Dir::LR | Dir::RL);
    let font_px = (12.0 * s).round().max(9.0) as i32;
    let style = TextStyle { size: font_px, family: Family::Sans, align: Align::Center, ..TextStyle::default() };
    let lh = m.line_height(&style).max(font_px);
    let max_label_w = ((if horizontal { 126.0 } else { 164.0 }) * s).round().max(60.0) as i32;
    let pad_x = (14.0 * s).round().max(8.0) as i32;
    let pad_y = (8.0 * s).round().max(5.0) as i32;
    let min_w = (68.0 * s).round().max(42.0) as i32;
    let min_h = (32.0 * s).round().max(24.0) as i32;

    let mut sizes: Vec<(i32, i32, Vec<String>)> = Vec::with_capacity(graph.nodes.len());
    for node in &graph.nodes {
        if matches!(node.shape, NodeShape::StartDot | NodeShape::EndDot) {
            let d = (18.0 * s).round().max(12.0) as i32;
            sizes.push((d, d, Vec::new()));
            continue;
        }
        let lines = wrap_label(&node.label, max_label_w, &style, m);
        let text_w = lines.iter().map(|l| m.text_width(l, &style)).max().unwrap_or(16);
        let text_h = (lines.len() as i32 * lh).max(lh);
        let (w, h) = match node.shape {
            NodeShape::Diamond => (
                ((text_w as f32 * 1.45) + 26.0 * s).round().max(min_w as f32 * 1.15) as i32,
                ((text_h as f32 * 1.55) + 22.0 * s).round().max(min_h as f32 * 1.35) as i32,
            ),
            NodeShape::Circle => {
                let d = (text_w.max(text_h) + (22.0 * s).round() as i32).max(min_h + 10);
                (d, d)
            }
            NodeShape::Database => (
                (text_w + 2 * pad_x).max(min_w),
                (text_h + 2 * pad_y + (12.0 * s).round() as i32).max(min_h + 10),
            ),
            NodeShape::Hexagon => (
                (text_w + 2 * pad_x + (18.0 * s).round() as i32).max(min_w),
                (text_h + 2 * pad_y).max(min_h),
            ),
            _ => ((text_w + 2 * pad_x).max(min_w), (text_h + 2 * pad_y).max(min_h)),
        };
        sizes.push((w, h, lines));
    }

    let gap_main = (if horizontal { 48.0 } else { 42.0 } * s).round().max(24.0) as i32;
    let gap_cross = (24.0 * s).round().max(12.0) as i32;
    let outer_pad = (14.0 * s).round().max(8.0) as i32;

    let mut ordered_layers: Vec<&Vec<usize>> = layers.iter().collect();
    if matches!(graph.dir, Dir::BT | Dir::RL) {
        ordered_layers.reverse();
    }

    let mut placed: Vec<PlacedNode> = (0..graph.nodes.len())
        .map(|i| PlacedNode { rect: Rect::default(), lines: sizes[i].2.clone() })
        .collect();

    let (total_w, total_h) = if !horizontal {
        let mut row_widths = Vec::with_capacity(ordered_layers.len());
        let mut row_heights = Vec::with_capacity(ordered_layers.len());
        for layer in &ordered_layers {
            let rw: i32 = layer.iter().map(|&u| sizes[u].0).sum::<i32>()
                + gap_cross * (layer.len().saturating_sub(1) as i32);
            let rh: i32 = layer.iter().map(|&u| sizes[u].1).max().unwrap_or(min_h);
            row_widths.push(rw);
            row_heights.push(rh);
        }
        let max_row_w = row_widths.iter().copied().max().unwrap_or(0);
        let canvas_w = (max_row_w + 2 * outer_pad).max(max_w);
        let mut y = outer_pad;
        for (li, layer) in ordered_layers.iter().enumerate() {
            let rw = row_widths[li];
            let rh = row_heights[li];
            let mut x = (canvas_w - rw) / 2;
            for &u in *layer {
                let (w, h, _) = &sizes[u];
                placed[u].rect = Rect::new(x, y + (rh - *h) / 2, *w, *h);
                x += *w + gap_cross;
            }
            y += rh + if li + 1 < ordered_layers.len() { gap_main } else { 0 };
        }
        (max_row_w + 2 * outer_pad, y + outer_pad)
    } else {
        let mut col_widths = Vec::with_capacity(ordered_layers.len());
        let mut col_heights = Vec::with_capacity(ordered_layers.len());
        for layer in &ordered_layers {
            let cw: i32 = layer.iter().map(|&u| sizes[u].0).max().unwrap_or(min_w);
            let ch: i32 = layer.iter().map(|&u| sizes[u].1).sum::<i32>()
                + gap_cross * (layer.len().saturating_sub(1) as i32);
            col_widths.push(cw);
            col_heights.push(ch);
        }
        let max_col_h = col_heights.iter().copied().max().unwrap_or(0);
        let content_w: i32 = col_widths.iter().sum::<i32>()
            + gap_main * (ordered_layers.len().saturating_sub(1) as i32);
        let start_x = ((max_w - content_w) / 2).max(outer_pad);
        let mut x = start_x;
        for (li, layer) in ordered_layers.iter().enumerate() {
            let cw = col_widths[li];
            let ch = col_heights[li];
            let mut y = outer_pad + (max_col_h - ch) / 2;
            for &u in *layer {
                let (w, h, _) = &sizes[u];
                placed[u].rect = Rect::new(x + (cw - *w) / 2, y, *w, *h);
                y += *h + gap_cross;
            }
            x += cw + if li + 1 < ordered_layers.len() { gap_main } else { 0 };
        }
        (content_w + 2 * outer_pad, max_col_h + 2 * outer_pad)
    };

    (placed, style, total_w, total_h)
}

fn render_flowchart(
    src: &str,
    is_state: bool,
    max_w: i32,
    scale: f32,
    ui: &UiColors,
    pal: &Palette,
    m: &dyn Measure,
) -> Option<(i32, Vec<Item>)> {
    let graph = parse_flowchart(src, is_state)?;
    let back = find_back_edges(graph.nodes.len(), &graph.edges);
    let layers = assign_layers(graph.nodes.len(), &graph.edges, &back);

    let mut eff_scale = scale;
    let (mut placed, mut node_style, raw_w, mut total_h) =
        layout_flowchart_pass(&graph, &layers, eff_scale, max_w, m);
    if raw_w > max_w {
        let ratio = (max_w as f32 / raw_w as f32).clamp(0.58, 1.0);
        eff_scale = scale * ratio;
        let res = layout_flowchart_pass(&graph, &layers, eff_scale, max_w, m);
        placed = res.0;
        node_style = res.1;
        total_h = res.3;
    }

    // Compute subgraph frames and shift graph if any frame extends above y=4 or left of x=4.
    let sg_pad_x = (12.0 * eff_scale).round().max(6.0) as i32;
    let sg_pad_top = (26.0 * eff_scale).round().max(18.0) as i32;
    let sg_pad_bot = (12.0 * eff_scale).round().max(6.0) as i32;
    let mut sg_rects: Vec<Option<Rect>> = Vec::with_capacity(graph.subgraphs.len());
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    for pn in &placed {
        min_x = min_x.min(pn.rect.x);
        min_y = min_y.min(pn.rect.y);
        max_x = max_x.max(pn.rect.right());
        max_y = max_y.max(pn.rect.bottom());
    }
    for sg in &graph.subgraphs {
        if sg.members.is_empty() {
            sg_rects.push(None);
            continue;
        }
        let mut l = i32::MAX;
        let mut t = i32::MAX;
        let mut r = i32::MIN;
        let mut b = i32::MIN;
        for &u in &sg.members {
            let nr = placed[u].rect;
            l = l.min(nr.x);
            t = t.min(nr.y);
            r = r.max(nr.right());
            b = b.max(nr.bottom());
        }
        let rect = Rect::new(l - sg_pad_x, t - sg_pad_top, (r - l) + 2 * sg_pad_x, (b - t) + sg_pad_top + sg_pad_bot);
        min_x = min_x.min(rect.x);
        min_y = min_y.min(rect.y);
        max_x = max_x.max(rect.right());
        max_y = max_y.max(rect.bottom());
        sg_rects.push(Some(rect));
    }

    let margin = (8.0 * eff_scale).round().max(4.0) as i32;
    let content_w = (max_x - min_x).max(1);
    let shift_x = ((max_w - content_w) / 2).max(margin) - min_x;
    let shift_y = margin - min_y;
    for pn in &mut placed {
        pn.rect.x += shift_x;
        pn.rect.y += shift_y;
    }
    for sr in sg_rects.iter_mut().flatten() {
        sr.x += shift_x;
        sr.y += shift_y;
    }
    total_h = (max_y + shift_y + margin).max(total_h);

    let mut shape_items: Vec<Item> = Vec::new();
    let mut text_items: Vec<Item> = Vec::new();

    // 1. Subgraph containers.
    let sg_fill = mix(ui.code_bg, ui.accent, if ui.dark { 0.08 } else { 0.045 });
    let sg_border = mix(ui.border_strong, ui.accent, 0.25);
    let sg_title_style = TextStyle {
        size: (10.5 * eff_scale).round().max(8.0) as i32,
        family: Family::Sans,
        bold: true,
        color: ui.text_muted,
        align: Align::Left,
        ..TextStyle::default()
    };
    let sg_title_lh = m.line_height(&sg_title_style);
    let stroke = (1.35 * eff_scale).max(1.0);
    for (sg, rect_opt) in graph.subgraphs.iter().zip(&sg_rects) {
        let Some(rect) = *rect_opt else { continue };
        let inset = stroke * 0.5;
        push_shape(
            &mut shape_items,
            rect,
            rounded_rect_segs(inset, inset, (rect.w as f32 - stroke).max(1.0), (rect.h as f32 - stroke).max(1.0), 8.0 * eff_scale),
            Some(sg_fill),
            Some(Pen { color: sg_border, width: stroke, dash: Dash::Dash }),
        );
        if !sg.title.is_empty() {
            let tw = m.text_width(&sg.title, &sg_title_style).min((rect.w - 12).max(1));
            text_items.push(Item::Text {
                rect: Rect::new(rect.x + (10.0 * eff_scale).round() as i32, rect.y + (5.0 * eff_scale).round() as i32, tw + 2, sg_title_lh),
                text: sg.title.clone(),
                style: sg_title_style,
            });
        }
    }

    // 2. Edges & arrowheads + edge label pill placement.
    let edge_color = ui.text_2;
    let arrow_sz = (8.0 * eff_scale).max(5.5);
    let horizontal = matches!(graph.dir, Dir::LR | Dir::RL);
    let edge_label_style = TextStyle {
        size: (10.5 * eff_scale).round().max(8.0) as i32,
        family: Family::Sans,
        color: ui.text_2,
        align: Align::Center,
        ..TextStyle::default()
    };
    let edge_lh = m.line_height(&edge_label_style);
    let mut edge_pills: Vec<(Rect, String)> = Vec::new();

    for (ei, edge) in graph.edges.iter().enumerate() {
        let sr = placed[edge.from].rect;
        let dr = placed[edge.to].rect;
        let pen = Pen {
            color: edge_color,
            width: match edge.line {
                EdgeLine::Thick => (2.4 * eff_scale).max(2.0),
                _ => (1.45 * eff_scale).max(1.15),
            },
            dash: match edge.line {
                EdgeLine::Dashed => Dash::Dash,
                _ => Dash::Solid,
            },
        };

        let (p0, c1, c2, p3) = if edge.from == edge.to {
            // Self-loop bowing out cleanly to the right.
            let bulge = (32.0 * eff_scale).max(20.0);
            let p0 = (sr.right() as f32, sr.y as f32 + sr.h as f32 * 0.30);
            let p3 = (sr.right() as f32, sr.y as f32 + sr.h as f32 * 0.72);
            (p0, (p0.0 + bulge, p0.1 - bulge * 0.35), (p3.0 + bulge, p3.1 + bulge * 0.35), p3)
        } else if back[ei] {
            // Back-edge curves cleanly around the side without slicing through boxes.
            let offset = (34.0 * eff_scale).max(22.0);
            if !horizontal {
                let p0 = (sr.right() as f32, sr.y as f32 + sr.h as f32 * 0.5);
                let p3 = (dr.right() as f32, dr.y as f32 + dr.h as f32 * 0.5);
                let bow_x = p0.0.max(p3.0) + offset;
                (p0, (bow_x, p0.1), (bow_x, p3.1), p3)
            } else {
                let p0 = (sr.x as f32 + sr.w as f32 * 0.5, sr.bottom() as f32);
                let p3 = (dr.x as f32 + dr.w as f32 * 0.5, dr.bottom() as f32);
                let bow_y = p0.1.max(p3.1) + offset;
                (p0, (p0.0, bow_y), (p3.0, bow_y), p3)
            }
        } else if !horizontal {
            let going_down = dr.y + dr.h / 2 >= sr.y + sr.h / 2;
            let p0 = (sr.x as f32 + sr.w as f32 * 0.5, if going_down { sr.bottom() as f32 } else { sr.y as f32 });
            let p3 = (dr.x as f32 + dr.w as f32 * 0.5, if going_down { dr.y as f32 } else { dr.bottom() as f32 });
            let mid_y = (p0.1 + p3.1) * 0.5;
            (p0, (p0.0, mid_y), (p3.0, mid_y), p3)
        } else {
            let going_right = dr.x + dr.w / 2 >= sr.x + sr.w / 2;
            let p0 = (if going_right { sr.right() as f32 } else { sr.x as f32 }, sr.y as f32 + sr.h as f32 * 0.5);
            let p3 = (if going_right { dr.x as f32 } else { dr.right() as f32 }, dr.y as f32 + dr.h as f32 * 0.5);
            let mid_x = (p0.0 + p3.0) * 0.5;
            (p0, (mid_x, p0.1), (mid_x, p3.1), p3)
        };

        push_cubic_curve(&mut shape_items, p0, c1, c2, p3, pen);
        if edge.arrow_end {
            let tangent_from = if (p3.0 - c2.0).hypot(p3.1 - c2.1) > 1.0 { c2 } else { p0 };
            push_arrowhead(&mut shape_items, p3, tangent_from, arrow_sz, edge_color);
        }
        if edge.arrow_start {
            let tangent_from = if (p0.0 - c1.0).hypot(p0.1 - c1.1) > 1.0 { c1 } else { p3 };
            push_arrowhead(&mut shape_items, p0, tangent_from, arrow_sz, edge_color);
        }
        if let Some(lbl) = &edge.label {
            let mid = cubic_mid(p0, c1, c2, p3);
            let tw = m.text_width(lbl, &edge_label_style);
            let pw = tw + (10.0 * eff_scale).round().max(6.0) as i32;
            let ph = edge_lh + (4.0 * eff_scale).round().max(2.0) as i32;
            let pr = Rect::new(
                (mid.0 - pw as f32 * 0.5).round().max(2.0) as i32,
                (mid.1 - ph as f32 * 0.5).round().max(2.0) as i32,
                pw,
                ph,
            );
            edge_pills.push((pr, lbl.clone()));
            total_h = total_h.max(pr.bottom() + margin);
        }
    }

    // 3. Node vector shapes & text labels.
    let node_fill = ui.popover_bg;
    let diamond_fill = mix(ui.popover_bg, ui.accent, if ui.dark { 0.14 } else { 0.07 });
    let node_border = mix(ui.border_strong, ui.accent, 0.32);
    let node_pen = Pen { color: node_border, width: (1.5 * eff_scale).max(1.2), dash: Dash::Solid };
    let text_style = TextStyle { color: pal.text, ..node_style };
    let lh = m.line_height(&text_style).max(text_style.size);

    for (node, pn) in graph.nodes.iter().zip(&placed) {
        let r = pn.rect;
        let wf = r.w as f32;
        let hf = r.h as f32;
        let ins = node_pen.width * 0.5;
        let iw = (wf - node_pen.width).max(1.0);
        let ih = (hf - node_pen.width).max(1.0);

        match node.shape {
            NodeShape::Rect => {
                push_shape(&mut shape_items, r, rounded_rect_segs(ins, ins, iw, ih, 4.0 * eff_scale), Some(node_fill), Some(node_pen));
            }
            NodeShape::Rounded => {
                push_shape(&mut shape_items, r, rounded_rect_segs(ins, ins, iw, ih, 10.0 * eff_scale), Some(node_fill), Some(node_pen));
            }
            NodeShape::Stadium => {
                push_shape(&mut shape_items, r, rounded_rect_segs(ins, ins, iw, ih, ih * 0.5), Some(node_fill), Some(node_pen));
            }
            NodeShape::Diamond => {
                let segs = vec![
                    Seg::Move(wf * 0.5, ins),
                    Seg::Line(wf - ins, hf * 0.5),
                    Seg::Line(wf * 0.5, hf - ins),
                    Seg::Line(ins, hf * 0.5),
                    Seg::Close,
                ];
                push_shape(&mut shape_items, r, segs, Some(diamond_fill), Some(node_pen));
            }
            NodeShape::Hexagon => {
                let notch = (11.0 * eff_scale).min(wf * 0.22);
                let segs = vec![
                    Seg::Move(notch, ins),
                    Seg::Line(wf - notch, ins),
                    Seg::Line(wf - ins, hf * 0.5),
                    Seg::Line(wf - notch, hf - ins),
                    Seg::Line(notch, hf - ins),
                    Seg::Line(ins, hf * 0.5),
                    Seg::Close,
                ];
                push_shape(&mut shape_items, r, segs, Some(diamond_fill), Some(node_pen));
            }
            NodeShape::Circle => {
                let segs = ellipse_segs(wf * 0.5, hf * 0.5, iw * 0.5, ih * 0.5);
                push_shape(&mut shape_items, r, segs, Some(node_fill), Some(node_pen));
            }
            NodeShape::Database => {
                let ry = (5.5 * eff_scale).min(ih * 0.22);
                let rx = iw * 0.5;
                let kx = rx * 0.552_284_8;
                let ky = ry * 0.552_284_8;
                let top_cy = ins + ry;
                let bot_cy = hf - ins - ry;
                let cx = wf * 0.5;
                let body = vec![
                    Seg::Move(ins, top_cy),
                    Seg::Cubic([ins, top_cy - ky, cx - kx, ins, cx, ins]),
                    Seg::Cubic([cx + kx, ins, wf - ins, top_cy - ky, wf - ins, top_cy]),
                    Seg::Line(wf - ins, bot_cy),
                    Seg::Cubic([wf - ins, bot_cy + ky, cx + kx, hf - ins, cx, hf - ins]),
                    Seg::Cubic([cx - kx, hf - ins, ins, bot_cy + ky, ins, bot_cy]),
                    Seg::Close,
                ];
                push_shape(&mut shape_items, r, body, Some(node_fill), Some(node_pen));
                let lid = vec![
                    Seg::Move(ins, top_cy),
                    Seg::Cubic([ins, top_cy + ky, cx - kx, top_cy + ry, cx, top_cy + ry]),
                    Seg::Cubic([cx + kx, top_cy + ry, wf - ins, top_cy + ky, wf - ins, top_cy]),
                ];
                push_shape(&mut shape_items, r, lid, None, Some(node_pen));
            }
            NodeShape::StartDot => {
                let segs = ellipse_segs(wf * 0.5, hf * 0.5, iw * 0.45, ih * 0.45);
                push_shape(&mut shape_items, r, segs, Some(ui.accent), None);
            }
            NodeShape::EndDot => {
                let outer = ellipse_segs(wf * 0.5, hf * 0.5, iw * 0.46, ih * 0.46);
                push_shape(&mut shape_items, r, outer, Some(node_fill), Some(Pen { color: ui.accent, width: node_pen.width, dash: Dash::Solid }));
                let inner = ellipse_segs(wf * 0.5, hf * 0.5, iw * 0.24, ih * 0.24);
                push_shape(&mut shape_items, r, inner, Some(ui.accent), None);
            }
        }

        if !pn.lines.is_empty() {
            let block_h = pn.lines.len() as i32 * lh;
            let mut ty = r.y + ((r.h - block_h) / 2).max(0);
            if node.shape == NodeShape::Database {
                ty += (3.0 * eff_scale).round() as i32;
            }
            for line in &pn.lines {
                if !line.is_empty() {
                    text_items.push(Item::Text {
                        rect: Rect::new(r.x + 2, ty, (r.w - 4).max(1), lh),
                        text: line.clone(),
                        style: text_style,
                    });
                }
                ty += lh;
            }
        }
    }

    // 4. Edge label pills on top of edges.
    let pill_pen = Pen { color: ui.border, width: (1.0 * eff_scale).max(1.0), dash: Dash::Solid };
    for (pr, lbl) in edge_pills {
        let ins = pill_pen.width * 0.5;
        push_shape(
            &mut shape_items,
            pr,
            rounded_rect_segs(ins, ins, (pr.w as f32 - pill_pen.width).max(1.0), (pr.h as f32 - pill_pen.width).max(1.0), pr.h as f32 * 0.42),
            Some(ui.popover_bg),
            Some(pill_pen),
        );
        text_items.push(Item::Text {
            rect: Rect::new(pr.x, pr.y + ((pr.h - edge_lh) / 2).max(0), pr.w, edge_lh),
            text: lbl,
            style: edge_label_style,
        });
    }

    shape_items.extend(text_items);
    Some((total_h.max(40), shape_items))
}

// ---------------------------------------------------------------------------------------------
// Engine 2: Sequence Diagram

struct SeqActor {
    label: String,
    is_actor: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NotePos {
    Over,
    LeftOf,
    RightOf,
}

enum SeqEvent {
    Message {
        from: usize,
        to: usize,
        label: String,
        dashed: bool,
        arrow: bool,
    },
    Note {
        from: usize,
        to: usize,
        pos: NotePos,
        text: String,
    },
    BlockStart {
        kind: String,
        title: String,
    },
    BlockElse {
        title: String,
    },
    BlockEnd,
}

struct SeqDiagram {
    actors: Vec<SeqActor>,
    index: HashMap<String, usize>,
    events: Vec<SeqEvent>,
}

impl SeqDiagram {
    fn new() -> Self {
        SeqDiagram { actors: Vec::new(), index: HashMap::new(), events: Vec::new() }
    }

    fn ensure_actor(&mut self, id: &str, alias: Option<String>, is_actor: bool) -> usize {
        if let Some(&idx) = self.index.get(id) {
            if let Some(a) = alias {
                if !a.is_empty() {
                    self.actors[idx].label = a;
                }
            }
            if is_actor {
                self.actors[idx].is_actor = true;
            }
            return idx;
        }
        let idx = self.actors.len();
        self.actors.push(SeqActor {
            label: alias.filter(|s| !s.is_empty()).unwrap_or_else(|| id.to_string()),
            is_actor,
        });
        self.index.insert(id.to_string(), idx);
        idx
    }
}

fn parse_sequence(src: &str) -> Option<SeqDiagram> {
    let mut diag = SeqDiagram::new();
    let mut saw_header = false;
    let mut in_frontmatter = false;
    let mut started = false;

    for raw_line in src.lines() {
        let stripped = strip_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if !started && stripped == "---" {
            in_frontmatter = true;
            started = true;
            continue;
        }
        if in_frontmatter {
            if stripped == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        started = true;
        if !saw_header {
            saw_header = true;
            continue;
        }

        let lower = stripped.to_ascii_lowercase();
        if lower.starts_with("autonumber") || lower.starts_with("activate ") || lower.starts_with("deactivate ") {
            continue;
        }
        if let Some(rest) = stripped.strip_prefix("participant ").or_else(|| stripped.strip_prefix("Participant ")) {
            parse_seq_actor_decl(rest, false, &mut diag);
            continue;
        }
        if let Some(rest) = stripped.strip_prefix("actor ").or_else(|| stripped.strip_prefix("Actor ")) {
            parse_seq_actor_decl(rest, true, &mut diag);
            continue;
        }
        if lower.starts_with("note ") {
            if let Some(ev) = parse_seq_note(stripped.get(5..).unwrap_or(""), &mut diag) {
                diag.events.push(ev);
            }
            continue;
        }
        let mut started_block = false;
        for kw in ["loop", "alt", "opt", "par", "critical"] {
            if lower == kw || lower.starts_with(&format!("{kw} ")) {
                let title = stripped.get(kw.len()..).unwrap_or("").trim().to_string();
                diag.events.push(SeqEvent::BlockStart { kind: kw.to_string(), title });
                started_block = true;
                break;
            }
        }
        if started_block {
            continue;
        }
        if lower == "else" || lower.starts_with("else ") || lower == "and" || lower.starts_with("and ") {
            let cut = if lower.starts_with("else") { 4 } else { 3 };
            diag.events.push(SeqEvent::BlockElse { title: stripped[cut..].trim().to_string() });
            continue;
        }
        if lower == "end" {
            diag.events.push(SeqEvent::BlockEnd);
            continue;
        }

        if let Some(ev) = parse_seq_message(stripped, &mut diag) {
            diag.events.push(ev);
        }
    }

    if diag.actors.is_empty() {
        return None;
    }
    Some(diag)
}

fn parse_seq_actor_decl(rest: &str, is_actor: bool, diag: &mut SeqDiagram) {
    let r = rest.trim();
    if let Some(pos) = r.find(" as ") {
        let id = r[..pos].trim();
        let alias = clean_label(&r[pos + 4..]);
        if !id.is_empty() {
            diag.ensure_actor(id, Some(alias), is_actor);
        }
    } else if !r.is_empty() {
        diag.ensure_actor(r, None, is_actor);
    }
}

fn parse_seq_note(rest: &str, diag: &mut SeqDiagram) -> Option<SeqEvent> {
    let (head, text) = rest.split_once(':')?;
    let head_l = head.trim().to_ascii_lowercase();
    let (pos, target_str) = if head_l.starts_with("over ") {
        (NotePos::Over, head.trim()[5..].trim())
    } else if head_l.starts_with("right of ") {
        (NotePos::RightOf, head.trim()[9..].trim())
    } else if head_l.starts_with("left of ") {
        (NotePos::LeftOf, head.trim()[8..].trim())
    } else {
        return None;
    };
    let mut parts = target_str.split(',').map(str::trim).filter(|s| !s.is_empty());
    let first = parts.next()?;
    let a = diag.ensure_actor(first, None, false);
    let b = parts.next().map_or(a, |second| diag.ensure_actor(second, None, false));
    Some(SeqEvent::Note { from: a, to: b, pos, text: clean_label(text) })
}

fn parse_seq_message(line: &str, diag: &mut SeqDiagram) -> Option<SeqEvent> {
    let (lhs_rhs, label) = match line.split_once(':') {
        Some((a, b)) => (a.trim(), clean_label(b)),
        None => (line.trim(), String::new()),
    };
    let ops: [(&str, bool, bool); 9] = [
        ("-->>", true, true),
        ("->>", false, true),
        ("-->", true, true),
        ("->", false, true),
        ("--x", true, true),
        ("-x", false, true),
        ("--)", true, true),
        ("-)", false, true),
        ("--", true, false),
    ];
    for (op, dashed, arrow) in ops {
        if let Some(pos) = lhs_rhs.find(op) {
            let from_id = lhs_rhs[..pos].trim();
            let to_raw = lhs_rhs[pos + op.len()..].trim();
            let to_id = to_raw.trim_start_matches(['+', '-']).trim();
            if !from_id.is_empty() && !to_id.is_empty() {
                let from = diag.ensure_actor(from_id, None, false);
                let to = diag.ensure_actor(to_id, None, false);
                return Some(SeqEvent::Message { from, to, label, dashed, arrow });
            }
        }
    }
    None
}

fn render_sequence(
    src: &str,
    max_w: i32,
    scale: f32,
    ui: &UiColors,
    pal: &Palette,
    m: &dyn Measure,
) -> Option<(i32, Vec<Item>)> {
    let diag = parse_sequence(src)?;
    let n = diag.actors.len();
    let pad_x = (14.0 * scale).round().max(8.0) as i32;
    let ideal_col = (130.0 * scale).round() as i32;
    let avail_w = (max_w - 2 * pad_x).max(80);
    let col_w = (avail_w / n as i32).min(ideal_col).max((64.0 * scale).round() as i32);
    let eff_scale = if col_w * n as i32 > avail_w {
        (scale * (avail_w as f32 / (col_w * n as i32) as f32)).max(scale * 0.62)
    } else {
        scale
    };
    let col_step = (avail_w / n as i32).min((150.0 * eff_scale).round() as i32).max(52);
    let total_cols_w = col_step * n as i32;
    let start_x = ((max_w - total_cols_w) / 2).max(pad_x);
    let col_cx: Vec<i32> = (0..n).map(|i| start_x + i as i32 * col_step + col_step / 2).collect();

    let actor_style = TextStyle {
        size: (11.5 * eff_scale).round().max(9.0) as i32,
        family: Family::Sans,
        bold: true,
        color: pal.text,
        align: Align::Center,
        ..TextStyle::default()
    };
    let msg_style = TextStyle {
        size: (11.0 * eff_scale).round().max(8.0) as i32,
        family: Family::Sans,
        color: ui.text_2,
        align: Align::Center,
        ..TextStyle::default()
    };
    let actor_lh = m.line_height(&actor_style).max(actor_style.size);
    let msg_lh = m.line_height(&msg_style).max(msg_style.size);

    let box_pad_x = (10.0 * eff_scale).round().max(6.0) as i32;
    let box_pad_y = (7.0 * eff_scale).round().max(4.0) as i32;
    let box_h = actor_lh + 2 * box_pad_y;
    let top_y = (10.0 * eff_scale).round().max(6.0) as i32;
    let box_widths: Vec<i32> = diag
        .actors
        .iter()
        .map(|a| (m.text_width(&a.label, &actor_style) + 2 * box_pad_x).clamp((52.0 * eff_scale) as i32, (col_step - 8).max(40)))
        .collect();

    let mut frame_shapes: Vec<Item> = Vec::new();
    let mut main_shapes: Vec<Item> = Vec::new();
    let mut text_items: Vec<Item> = Vec::new();

    let stroke = (1.4 * eff_scale).max(1.1);
    let arrow_sz = (8.0 * eff_scale).max(5.5);
    let border_col = mix(ui.border_strong, ui.accent, 0.30);
    let note_bg = mix(ui.popover_bg, ui.accent, if ui.dark { 0.16 } else { 0.08 });
    let frame_bg = mix(ui.code_bg, ui.accent, if ui.dark { 0.06 } else { 0.035 });

    let mut cur_y = top_y + box_h + (22.0 * eff_scale).round() as i32;
    let mut block_stack: Vec<(i32, String, String)> = Vec::new();

    for ev in &diag.events {
        match ev {
            SeqEvent::BlockStart { kind, title } => {
                block_stack.push((cur_y, kind.clone(), title.clone()));
                cur_y += msg_lh + (12.0 * eff_scale).round() as i32;
            }
            SeqEvent::BlockElse { title } => {
                let left_x = start_x + (4.0 * eff_scale).round() as i32;
                let right_x = start_x + total_cols_w - (4.0 * eff_scale).round() as i32;
                push_line(
                    &mut frame_shapes,
                    (left_x as f32, cur_y as f32),
                    (right_x as f32, cur_y as f32),
                    Pen { color: ui.border_strong, width: (1.0 * eff_scale).max(1.0), dash: Dash::Dash },
                );
                if !title.is_empty() {
                    let lbl = format!("[{title}]");
                    let tw = m.text_width(&lbl, &msg_style);
                    text_items.push(Item::Text {
                        rect: Rect::new(left_x + 8, cur_y + 3, tw + 2, msg_lh),
                        text: lbl,
                        style: TextStyle { align: Align::Left, color: ui.text_muted, ..msg_style },
                    });
                    cur_y += msg_lh + (8.0 * eff_scale).round() as i32;
                } else {
                    cur_y += (10.0 * eff_scale).round() as i32;
                }
            }
            SeqEvent::BlockEnd => {
                if let Some((b_top, kind, title)) = block_stack.pop() {
                    let left_x = start_x + (4.0 * eff_scale).round() as i32;
                    let w = (total_cols_w - (8.0 * eff_scale).round() as i32).max(20);
                    let h = (cur_y - b_top + (4.0 * eff_scale).round() as i32).max(20);
                    let rect = Rect::new(left_x, b_top, w, h);
                    push_shape(
                        &mut frame_shapes,
                        rect,
                        rounded_rect_segs(0.5, 0.5, (w as f32 - 1.0).max(1.0), (h as f32 - 1.0).max(1.0), 6.0 * eff_scale),
                        Some(frame_bg),
                        Some(Pen { color: ui.border_strong, width: (1.1 * eff_scale).max(1.0), dash: Dash::Dash }),
                    );
                    let badge = if title.is_empty() { kind } else { format!("{kind}  {title}") };
                    let tw = m.text_width(&badge, &msg_style).min((w - 16).max(1));
                    text_items.push(Item::Text {
                        rect: Rect::new(left_x + 8, b_top + 4, tw + 2, msg_lh),
                        text: badge,
                        style: TextStyle { bold: true, align: Align::Left, color: ui.text_muted, ..msg_style },
                    });
                    cur_y += (12.0 * eff_scale).round() as i32;
                }
            }
            SeqEvent::Message { from, to, label, dashed, arrow } => {
                let x1 = col_cx[*from];
                let x2 = col_cx[*to];
                let pen = Pen {
                    color: ui.text_2,
                    width: stroke,
                    dash: if *dashed { Dash::Dash } else { Dash::Solid },
                };
                if from == to {
                    // Self-call U-loop to the right of the lifeline.
                    let loop_w = (32.0 * eff_scale).round().max(18.0) as i32;
                    let loop_h = (22.0 * eff_scale).round().max(14.0) as i32;
                    let y0 = cur_y + msg_lh / 2;
                    let y1 = y0 + loop_h;
                    let rect = Rect::new(x1 - 2, y0 - 2, loop_w + 6, loop_h + 4);
                    let segs = vec![
                        Seg::Move(2.0, 2.0),
                        Seg::Line(2.0 + loop_w as f32, 2.0),
                        Seg::Line(2.0 + loop_w as f32, 2.0 + loop_h as f32),
                        Seg::Line(2.0, 2.0 + loop_h as f32),
                    ];
                    push_shape(&mut main_shapes, rect, segs, None, Some(pen));
                    if *arrow {
                        push_arrowhead(&mut main_shapes, (x1 as f32, y1 as f32), ((x1 + loop_w) as f32, y1 as f32), arrow_sz, ui.text_2);
                    }
                    if !label.is_empty() {
                        let lx = x1 + loop_w + (6.0 * eff_scale).round() as i32;
                        let tw = m.text_width(label, &msg_style).min((max_w - lx - 4).max(20));
                        text_items.push(Item::Text {
                            rect: Rect::new(lx, y0 + (loop_h - msg_lh) / 2, tw + 2, msg_lh),
                            text: label.clone(),
                            style: TextStyle { align: Align::Left, ..msg_style },
                        });
                    }
                    cur_y = y1 + (18.0 * eff_scale).round() as i32;
                } else {
                    let arrow_y = cur_y + msg_lh + (4.0 * eff_scale).round() as i32;
                    push_line(&mut main_shapes, (x1 as f32, arrow_y as f32), (x2 as f32, arrow_y as f32), pen);
                    if *arrow {
                        push_arrowhead(&mut main_shapes, (x2 as f32, arrow_y as f32), (x1 as f32, arrow_y as f32), arrow_sz, ui.text_2);
                    }
                    if !label.is_empty() {
                        let span_w = (x2 - x1).abs().saturating_sub(8).max(24);
                        let tw = m.text_width(label, &msg_style);
                        let draw_w = tw.max(span_w).min((max_w - 8).max(24));
                        let draw_x = ((x1 + x2) / 2 - draw_w / 2).clamp(4, (max_w - draw_w - 4).max(4));
                        text_items.push(Item::Text {
                            rect: Rect::new(draw_x, cur_y, draw_w + 2, msg_lh),
                            text: label.clone(),
                            style: msg_style,
                        });
                    }
                    cur_y = arrow_y + (20.0 * eff_scale).round() as i32;
                }
            }
            SeqEvent::Note { from, to, pos, text } => {
                let (nx, nw) = match pos {
                    NotePos::Over => {
                        let l = col_cx[*from].min(col_cx[*to]) - col_step / 2 + 6;
                        let r = col_cx[*from].max(col_cx[*to]) + col_step / 2 - 6;
                        (l.max(6), (r - l).max(60).min(max_w - 12))
                    }
                    NotePos::RightOf => {
                        let l = col_cx[*from] + (10.0 * eff_scale).round() as i32;
                        (l, (col_step - 14).max(60).min((max_w - l - 6).max(40)))
                    }
                    NotePos::LeftOf => {
                        let w = (col_step - 14).max(60);
                        ((col_cx[*from] - w - (10.0 * eff_scale).round() as i32).max(6), w)
                    }
                };
                let note_lines = wrap_label(text, (nw - 12).max(24), &msg_style, m);
                let nh = note_lines.len() as i32 * msg_lh + (10.0 * eff_scale).round() as i32;
                let nr = Rect::new(nx, cur_y, nw, nh);
                push_shape(
                    &mut main_shapes,
                    nr,
                    rounded_rect_segs(0.5, 0.5, (nw as f32 - 1.0).max(1.0), (nh as f32 - 1.0).max(1.0), 5.0 * eff_scale),
                    Some(note_bg),
                    Some(Pen { color: border_col, width: (1.1 * eff_scale).max(1.0), dash: Dash::Solid }),
                );
                let mut ty = nr.y + (5.0 * eff_scale).round() as i32;
                for nl in note_lines {
                    text_items.push(Item::Text {
                        rect: Rect::new(nr.x + 4, ty, (nr.w - 8).max(1), msg_lh),
                        text: nl,
                        style: msg_style,
                    });
                    ty += msg_lh;
                }
                cur_y += nh + (14.0 * eff_scale).round() as i32;
            }
        }
    }

    let bot_box_y = cur_y + (4.0 * eff_scale).round() as i32;
    let lifeline_pen = Pen { color: ui.border_strong, width: (1.2 * eff_scale).max(1.0), dash: Dash::Dash };
    let box_pen = Pen { color: border_col, width: stroke, dash: Dash::Solid };

    // Lifelines behind actor boxes & arrows.
    let mut lifelines: Vec<Item> = Vec::with_capacity(n);
    for &cx in &col_cx {
        push_line(&mut lifelines, (cx as f32, (top_y + box_h) as f32), (cx as f32, bot_box_y as f32), lifeline_pen);
    }

    // Top & bottom actor boxes.
    let mut actor_shapes: Vec<Item> = Vec::with_capacity(n * 2);
    for (i, actor) in diag.actors.iter().enumerate() {
        let bw = box_widths[i];
        let bx = col_cx[i] - bw / 2;
        let radius = if actor.is_actor { box_h as f32 * 0.5 } else { 6.0 * eff_scale };
        let fill = if actor.is_actor { note_bg } else { ui.popover_bg };
        for by in [top_y, bot_box_y] {
            let r = Rect::new(bx, by, bw, box_h);
            let ins = stroke * 0.5;
            push_shape(
                &mut actor_shapes,
                r,
                rounded_rect_segs(ins, ins, (bw as f32 - stroke).max(1.0), (box_h as f32 - stroke).max(1.0), radius),
                Some(fill),
                Some(box_pen),
            );
            text_items.push(Item::Text {
                rect: Rect::new(r.x + 2, r.y + ((r.h - actor_lh) / 2).max(0), (r.w - 4).max(1), actor_lh),
                text: actor.label.clone(),
                style: actor_style,
            });
        }
    }

    let mut items = Vec::with_capacity(frame_shapes.len() + lifelines.len() + actor_shapes.len() + main_shapes.len() + text_items.len());
    items.extend(frame_shapes);
    items.extend(lifelines);
    items.extend(actor_shapes);
    items.extend(main_shapes);
    items.extend(text_items);
    Some((bot_box_y + box_h + top_y, items))
}

// ---------------------------------------------------------------------------------------------
// Engine 3: Pie Chart

struct PieData {
    title: Option<String>,
    show_data: bool,
    slices: Vec<(String, f64)>,
}

fn parse_pie(src: &str) -> Option<PieData> {
    let mut title = None;
    let mut show_data = false;
    let mut slices = Vec::new();
    let mut saw_header = false;
    let mut in_frontmatter = false;
    let mut started = false;

    for raw_line in src.lines() {
        let stripped = strip_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if !started && stripped == "---" {
            in_frontmatter = true;
            started = true;
            continue;
        }
        if in_frontmatter {
            if stripped == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        started = true;

        if !saw_header {
            saw_header = true;
            let rest = stripped.get(3..).unwrap_or("").trim();
            let lower = rest.to_ascii_lowercase();
            let after_sd = if lower.starts_with("showdata") {
                show_data = true;
                rest[8..].trim()
            } else {
                rest
            };
            let after_l = after_sd.to_ascii_lowercase();
            if after_l.starts_with("title ") {
                let t = clean_label(&after_sd[6..]);
                if !t.is_empty() {
                    title = Some(t);
                }
            }
            continue;
        }

        let lower = stripped.to_ascii_lowercase();
        if lower.starts_with("title ") {
            let t = clean_label(&stripped[6..]);
            if !t.is_empty() {
                title = Some(t);
            }
            continue;
        }
        if lower == "showdata" {
            show_data = true;
            continue;
        }
        if let Some(colon) = stripped.rfind(':') {
            let lbl = clean_label(&stripped[..colon]);
            let val_s = stripped[colon + 1..].trim();
            if let Ok(v) = val_s.parse::<f64>() {
                if v.is_finite() && v > 0.0 && !lbl.is_empty() {
                    slices.push((lbl, v));
                }
            }
        }
    }

    if slices.is_empty() {
        return None;
    }
    Some(PieData { title, show_data, slices })
}

fn pie_palette(dark: bool) -> [Color; 8] {
    let base = [
        Color::hex(0x4E79A7), // Slate blue
        Color::hex(0x59A14F), // Pine green
        Color::hex(0xE17C46), // Terracotta
        Color::hex(0xEDC948), // Warm ochre
        Color::hex(0x8C6BB1), // Soft plum
        Color::hex(0x499894), // Muted teal
        Color::hex(0xD37295), // Dusty rose
        Color::hex(0x8E9AAF), // Cool grey
    ];
    if !dark {
        return base;
    }
    let soften = |c: Color| mix(c, Color::hex(0x282828), 0.14);
    [
        soften(base[0]),
        soften(base[1]),
        soften(base[2]),
        soften(base[3]),
        soften(base[4]),
        soften(base[5]),
        soften(base[6]),
        soften(base[7]),
    ]
}

fn render_pie(
    src: &str,
    max_w: i32,
    scale: f32,
    ui: &UiColors,
    pal: &Palette,
    m: &dyn Measure,
) -> Option<(i32, Vec<Item>)> {
    let pie = parse_pie(src)?;
    let total: f64 = pie.slices.iter().map(|(_, v)| *v).sum();
    if total <= 0.0 {
        return None;
    }

    let pad = (12.0 * scale).round().max(8.0) as i32;
    let mut y = pad;
    let mut shapes = Vec::new();
    let mut texts = Vec::new();

    if let Some(title) = &pie.title {
        let title_style = TextStyle {
            size: (13.0 * scale).round().max(10.0) as i32,
            family: Family::Sans,
            bold: true,
            color: pal.text,
            align: Align::Center,
            ..TextStyle::default()
        };
        let lh = m.line_height(&title_style);
        texts.push(Item::Text { rect: Rect::new(pad, y, (max_w - 2 * pad).max(40), lh), text: title.clone(), style: title_style });
        y += lh + (12.0 * scale).round() as i32;
    }

    let legend_style = TextStyle {
        size: (11.5 * scale).round().max(9.0) as i32,
        family: Family::Sans,
        color: pal.text,
        align: Align::Left,
        ..TextStyle::default()
    };
    let legend_lh = m.line_height(&legend_style).max(legend_style.size);
    let legend_row_h = legend_lh + (6.0 * scale).round().max(4.0) as i32;
    let swatch = (11.0 * scale).round().max(8.0) as i32;
    let colors = pie_palette(ui.dark);

    let radius = (82.0 * scale).min(max_w as f32 * 0.25).max(44.0);
    let diam = (radius * 2.0).ceil() as i32;
    let side_by_side = max_w >= diam + (170.0 * scale).round() as i32;

    let legend_labels: Vec<String> = pie
        .slices
        .iter()
        .map(|(lbl, val)| {
            let pct = (*val / total) * 100.0;
            if pie.show_data {
                if (val.fract()).abs() < 1e-6 {
                    format!("{lbl} ({:.0}, {pct:.1}%)", val)
                } else {
                    format!("{lbl} ({val:.1}, {pct:.1}%)")
                }
            } else {
                format!("{lbl} ({pct:.1}%)")
            }
        })
        .collect();

    let legend_w = legend_labels
        .iter()
        .map(|s| m.text_width(s, &legend_style) + swatch + (10.0 * scale).round() as i32)
        .max()
        .unwrap_or(100)
        .min((max_w - 2 * pad).max(80));
    let legend_h = pie.slices.len() as i32 * legend_row_h;

    let (pie_x, pie_y, leg_x, leg_y, total_h) = if side_by_side {
        let gap = (28.0 * scale).round() as i32;
        let combined_w = (diam + gap + legend_w).min(max_w - 2 * pad);
        let left = ((max_w - combined_w) / 2).max(pad);
        let block_h = diam.max(legend_h);
        (
            left,
            y + (block_h - diam) / 2,
            left + diam + gap,
            y + (block_h - legend_h) / 2,
            y + block_h + pad,
        )
    } else {
        let px = ((max_w - diam) / 2).max(pad);
        let lx = ((max_w - legend_w) / 2).max(pad);
        let ly = y + diam + (16.0 * scale).round() as i32;
        (px, y, lx, ly, ly + legend_h + pad)
    };

    // Draw vector pie wedges starting at 12 o'clock clockwise.
    let pie_rect = Rect::new(pie_x, pie_y, diam, diam);
    let cx = diam as f32 * 0.5;
    let cy = diam as f32 * 0.5;
    let r_draw = (radius - 1.0).max(10.0);
    let sep_pen = Pen { color: ui.code_bg, width: (1.5 * scale).max(1.0), dash: Dash::Solid };

    if pie.slices.len() == 1 {
        push_shape(&mut shapes, pie_rect, ellipse_segs(cx, cy, r_draw, r_draw), Some(colors[0]), Some(sep_pen));
    } else {
        let mut angle = -FRAC_PI_2;
        for (i, (_, val)) in pie.slices.iter().enumerate() {
            let sweep = ((*val / total) as f32) * TAU;
            let steps = (sweep.to_degrees() / 4.0).ceil().clamp(4.0, 96.0) as usize;
            let mut segs = Vec::with_capacity(steps + 3);
            segs.push(Seg::Move(cx, cy));
            for step in 0..=steps {
                let a = angle + sweep * (step as f32 / steps as f32);
                segs.push(Seg::Line(cx + r_draw * a.cos(), cy + r_draw * a.sin()));
            }
            segs.push(Seg::Close);
            push_shape(&mut shapes, pie_rect, segs, Some(colors[i % colors.len()]), Some(sep_pen));
            angle += sweep;
        }
    }

    // Legend swatches & text.
    let avail_leg_text = (max_w - pad - (leg_x + swatch + (8.0 * scale).round() as i32)).max(40);
    for (i, text) in legend_labels.into_iter().enumerate() {
        let ry = leg_y + i as i32 * legend_row_h;
        let sw_rect = Rect::new(leg_x, ry + ((legend_lh - swatch) / 2).max(0), swatch, swatch);
        push_shape(
            &mut shapes,
            sw_rect,
            rounded_rect_segs(0.0, 0.0, swatch as f32, swatch as f32, (2.5 * scale).max(1.5)),
            Some(colors[i % colors.len()]),
            None,
        );
        texts.push(Item::Text {
            rect: Rect::new(leg_x + swatch + (8.0 * scale).round() as i32, ry, avail_leg_text, legend_lh),
            text,
            style: legend_style,
        });
    }

    shapes.extend(texts);
    Some((total_h, shapes))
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

    fn all_texts(items: &[Item]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn detect_title_identifies_supported_mermaid_types() {
        assert_eq!(detect_title("flowchart TD\n  A --> B"), "Mermaid 流程图");
        assert_eq!(detect_title("%% comment\ngraph LR\n  A --> B"), "Mermaid 流程图");
        assert_eq!(detect_title("sequenceDiagram\n  Alice->>Bob: Hi"), "Mermaid 时序图");
        assert_eq!(detect_title("stateDiagram-v2\n  [*] --> Idle"), "Mermaid 状态图");
        assert_eq!(detect_title("pie title Pets\n  \"Dogs\" : 30"), "Mermaid 饼图");
        assert_eq!(detect_title("gantt\n  title Plan"), "Mermaid 图表");
    }

    #[test]
    fn flowchart_td_handles_shapes_labels_subgraphs_and_cycles() {
        let src = r#"
flowchart TD
    subgraph Core [核心链路]
        A([开始]) --> B{是否命中缓存}
        B -->|是| C[直接返回]
        B -->|否| D[(数据库查询)]
        D -.-> B
    end
    C ==> E((结束))
"#;
        let (ui, pal) = light_ctx();
        let (h, items) = render(src, 640, 1.0, &ui, &pal, &FixedMeasure).expect("renders flowchart");
        assert!(h > 120, "expected multi-layer height, got {h}");
        let texts = all_texts(&items);
        for expected in ["核心链路", "开始", "是否命中缓存", "是", "否", "直接返回", "数据库查询", "结束"] {
            assert!(texts.iter().any(|t| t.contains(expected)), "missing {expected:?} in {texts:?}");
        }
        let shape_count = items.iter().filter(|i| matches!(i, Item::Shape { .. })).count();
        assert!(shape_count >= 12, "expected subgraph + edges + arrowheads + nodes, got {shape_count}");
    }

    #[test]
    fn flowchart_lr_places_nodes_left_to_right() {
        let src = "graph LR\n  A[Input] --> B[Process] --> C[Output]\n";
        let (ui, pal) = light_ctx();
        let (h, items) = render(src, 640, 1.0, &ui, &pal, &FixedMeasure).expect("renders LR");
        assert!(h > 40);
        let x_of = |lbl: &str| {
            items.iter().find_map(|i| match i {
                Item::Text { rect, text, .. } if text == lbl => Some(rect.x),
                _ => None,
            })
        };
        let (xa, xb, xc) = (x_of("Input").unwrap(), x_of("Process").unwrap(), x_of("Output").unwrap());
        assert!(xa < xb && xb < xc, "expected LR order {xa} < {xb} < {xc}");
    }

    #[test]
    fn sequence_diagram_draws_actors_messages_and_notes() {
        let src = r#"
sequenceDiagram
    actor U as 用户
    participant S as 服务端
    U->>S: 发起登录
    Note over U,S: 校验令牌
    S-->>U: 返回成功
"#;
        let (ui, pal) = light_ctx();
        let (h, items) = render(src, 640, 1.0, &ui, &pal, &FixedMeasure).expect("renders sequence");
        assert!(h > 100);
        let texts = all_texts(&items);
        for expected in ["用户", "服务端", "发起登录", "校验令牌", "返回成功"] {
            assert!(texts.iter().any(|t| t.contains(expected)), "missing {expected:?} in {texts:?}");
        }
    }

    #[test]
    fn pie_chart_and_unsupported_fallback() {
        let src = r#"
pie showData
    title 模块占比
    "渲染引擎" : 45
    "解析器" : 35
    "交互层" : 20
"#;
        let (ui, pal) = light_ctx();
        let (h, items) = render(src, 640, 1.0, &ui, &pal, &FixedMeasure).expect("renders pie");
        assert!(h > 120);
        let texts = all_texts(&items);
        assert!(texts.iter().any(|t| t.contains("模块占比")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("45.0%")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("35.0%")), "{texts:?}");

        // Unsupported diagram returns None for clean source fallback.
        assert!(render("gantt\n  title Roadmap\n  Task : a1, 2026-01-01, 5d", 640, 1.0, &ui, &pal, &FixedMeasure).is_none());
    }
}
