//! Word documents (docx/docm/dotx/dotm), rendered natively as one continuous flow
//! wrapped to the window width: paragraph styles and headings, runs with bold/italic/
//! underline/size/colour, bulleted and numbered lists, tables and inline pictures. Charts,
//! SmartArt, shapes and embedded objects are labelled placeholder boxes. Legacy .doc is not
//! claimed, so it gets a File card.
//!
//! The package is parsed once into blocks (paragraphs and tables); the flow is laid out again
//! only when the width or zoom changes, and pictures are decoded when they first scroll into
//! view. Package reading, run styles, line layout and placeholders are shared with pptx
//! ([`ooxml`](super::ooxml), [`rich`](super::rich)).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use super::flow::{budget, family_for, hex_color, labels, Budget, FlowDocument, RunStyle, DEFAULT_PT};
use super::flow::{Block, Cell, Inline, Para, Table};
use super::media;
use super::ooxml::{self, emu_px, on_off, Node, Package, PartError, Rel};
use super::outline::OutlineItem;
use super::show_all;
use super::{Align, Bitmap, Color, Document, Format, Frame, Host, Measure, OpenContext, SearchHit, Selectable, Viewport};

pub const EXTENSIONS: &[&str] = &["docx", "docm", "dotx", "dotm"];

pub const FORMAT: Format = Format { name: "docx", extensions: EXTENSIONS, folders: false, open };

/// Space after a paragraph when no style says (twips; 120 = 6 pt).
const DEFAULT_AFTER: i32 = 120;
/// Size of a placeholder whose part gives none, at 96 dpi.
const DEFAULT_BOX: (i32, i32) = (240, 140);
/// Cap on extracted DOCX outline headings.
const MAX_OUTLINE_ITEMS: usize = 200;
/// Cap on displayed heading title characters.
const MAX_HEADING_CHARS: usize = 120;
/// Initial Y offset matching FlowDocument's top margin (at 96 dpi, zoom 1).
const FLOW_MARGIN_Y: i32 = 20;

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let mut pkg = Package::open(path)?;
    let main = pkg.main_part().unwrap_or_else(|| "word/document.xml".to_string());
    let cap = if ctx.show_all { ooxml::ALL_XML_PART } else { ooxml::MAX_XML_PART };
    let root = match pkg.xml_part_up_to(&main, cap) {
        Ok(root) => root,
        Err(PartError::TooLarge) if !ctx.show_all => {
            let cost = pkg.main_xml_cost(&main);
            let upgrading = ctx.docx_exact_mode && (ctx.host.platform.request_word_pdf)(path);
            let reason = if upgrading {
                "文档体积较大，正在后台生成 Word 精确打印页..."
            } else {
                "This document is too large to preview quickly"
            };
            let card = super::file_card::open(path, Some(reason));
            let fast = show_all::offering(card, cost);
            return Ok(Box::new(WordHybridDoc {
                fast,
                pdf: None,
                use_exact: upgrading,
                upgrading,
                path: path.to_path_buf(),
                docx_outline: Vec::new(),
                host: ctx.host,
                pending_scroll_ratio: None,
                heading_est_y: Vec::new(),
                est_total_h: 1,
                last_extent_h: 1,
                last_scroll_y: 0,
                fallback_too_large_cost: Some(cost),
            }));
        }
        Err(e) => return Err(e.reason().to_string()),
    };
    let body = root.child("body").ok_or("The document has no body")?;
    let rels = pkg.rels(&main);
    let by_kind = |k: &str| rels.values().find(|r| r.kind == k && !r.external).map(|r| r.target.clone());
    let styles = by_kind("styles").and_then(|p| pkg.xml(&p)).map(|n| Styles::parse(&n)).unwrap_or_default();
    let numbering = by_kind("numbering").and_then(|p| pkg.xml(&p)).map(|n| Numbering::parse(&n)).unwrap_or_default();
    let mut parser = Parser {
        styles: &styles,
        numbering,
        rels: &rels,
        budget: Budget::for_all(ctx.show_all),
        headings: Vec::new(),
        est_y: FLOW_MARGIN_Y,
        prev_after: 0,
    };
    let blocks = parser.blocks(body, true);
    let used = parser.budget.used();
    let est_total_h = (parser.est_y + FLOW_MARGIN_Y).max(1);
    let headings = std::mem::take(&mut parser.headings);
    let mut flowed = parser.budget.finish(blocks);
    if flowed.capped && !ctx.show_all {
        flowed.offer = Some(budget::cost(used, Some(body.text_chars().saturating_sub(used) as u64), budget::CHAR_BYTES));
    }
    drop(root);
    let fast = FlowDocument::boxed("docx", flowed, pkg, ctx.host);

    let mut upgrading = false;
    let mut use_exact = false;
    if ctx.docx_exact_mode && (ctx.host.platform.request_word_pdf)(path) {
        upgrading = true;
        use_exact = true;
    }

    let docx_outline: Vec<OutlineItem> = headings
        .iter()
        .map(|h| OutlineItem { level: h.level, title: h.title.clone(), target_y: h.est_y, page: None })
        .collect();
    let heading_est_y: Vec<i32> = headings.iter().map(|h| h.est_y).collect();

    Ok(Box::new(WordHybridDoc {
        fast,
        pdf: None,
        use_exact,
        upgrading,
        path: path.to_path_buf(),
        docx_outline,
        host: ctx.host,
        pending_scroll_ratio: None,
        heading_est_y,
        est_total_h,
        last_extent_h: est_total_h,
        last_scroll_y: 0,
        fallback_too_large_cost: None,
    }))
}

/// Hybrid DOCX document: opens immediately in fast native flow (~30 ms) and seamlessly
/// hot-swaps to a clean background Word-exported PDFium print view when ready.
pub struct WordHybridDoc {
    fast: Box<dyn Document>,
    pdf: Option<Box<dyn Document>>,
    use_exact: bool,
    upgrading: bool,
    path: PathBuf,
    docx_outline: Vec<OutlineItem>,
    host: Host,
    pending_scroll_ratio: Option<f64>,
    heading_est_y: Vec<i32>,
    est_total_h: i32,
    last_extent_h: i32,
    last_scroll_y: i32,
    /// Present when `document.xml` exceeded [`ooxml::MAX_XML_PART`] and `fast` is a fallback card.
    fallback_too_large_cost: Option<show_all::AllCost>,
}

impl WordHybridDoc {
    /// Returns and clears the scroll ratio captured just before hot-swapping to exact PDF mode.
    pub fn take_pending_scroll_ratio(&mut self) -> Option<f64> {
        self.pending_scroll_ratio.take()
    }

    /// Source `.docx` path associated with this document.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn using_pdf(&self) -> bool {
        self.use_exact && self.pdf.is_some()
    }

    fn active(&self) -> &dyn Document {
        if self.use_exact {
            if let Some(pdf) = &self.pdf {
                return pdf.as_ref();
            }
        }
        self.fast.as_ref()
    }

    fn active_mut(&mut self) -> &mut dyn Document {
        if self.use_exact {
            if let Some(pdf) = &mut self.pdf {
                return pdf.as_mut();
            }
        }
        self.fast.as_mut()
    }

    /// Scales estimated DOCX heading Y offsets proportionally when viewing a Word-exported PDF
    /// that lacks native PDF bookmarks (fast flow mode uses `FlowDocument`'s exact heading Ys).
    fn update_pdf_outline_targets(&mut self, frame: &Frame, is_pdf: bool) {
        if !is_pdf || self.docx_outline.is_empty() || frame.extent.height <= 0 {
            return;
        }
        let extent_h = frame.extent.height;
        for (item, &est_y) in self.docx_outline.iter_mut().zip(&self.heading_est_y) {
            item.target_y = scale_y(est_y, self.est_total_h, extent_h);
        }
    }
}

fn scale_y(est_y: i32, est_total: i32, extent_h: i32) -> i32 {
    if est_total <= 0 || extent_h <= 0 {
        return est_y.max(0);
    }
    ((est_y as i64 * extent_h as i64) / est_total as i64).clamp(0, extent_h as i64) as i32
}

fn is_generic_page_outline(items: &[OutlineItem]) -> bool {
    !items.is_empty()
        && items.iter().enumerate().all(|(i, it)| {
            it.level == 1 && it.page == Some(i) && it.title == format!("第 {} 页", i + 1)
        })
}

impl Document for WordHybridDoc {
    fn kind(&self) -> &'static str {
        if self.using_pdf() || self.upgrading || self.fallback_too_large_cost.is_none() {
            "docx"
        } else {
            self.fast.kind()
        }
    }

    fn view(&mut self, vp: &Viewport, measure: &dyn Measure) -> Frame {
        let is_pdf = self.using_pdf();
        if is_pdf {
            self.pending_scroll_ratio = None;
        }
        let frame = self.active_mut().view(vp, measure);
        if !vp.text_only {
            self.last_extent_h = frame.extent.height;
            self.last_scroll_y = vp.scroll_y;
            self.update_pdf_outline_targets(&frame, is_pdf);
        }
        frame
    }

    fn tabs(&self) -> Vec<String> {
        self.active().tabs()
    }

    fn active_tab(&self) -> usize {
        self.active().active_tab()
    }

    fn select_tab(&mut self, index: usize) -> bool {
        self.active_mut().select_tab(index)
    }

    fn click(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        self.active_mut().click(vp, measure, x, y)
    }

    fn click_with(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        self.active_mut().click_with(vp, measure, x, y, ctrl, shift)
    }

    fn clickable_at(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().clickable_at(vp, measure, x, y)
    }

    fn hover(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().hover(vp, measure, x, y)
    }

    fn press_visual(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().press_visual(vp, measure, x, y)
    }

    fn click_on_release_at(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32) -> bool {
        self.active_mut().click_on_release_at(vp, measure, x, y)
    }

    fn list_key(&mut self, vp: &Viewport, measure: &dyn Measure, cmd: i32) -> Option<Viewport> {
        self.active_mut().list_key(vp, measure, cmd)
    }

    fn selectable(&mut self) -> Selectable<'_> {
        self.active_mut().selectable()
    }

    fn busy(&self) -> bool {
        self.active().busy()
    }

    fn capped(&self) -> bool {
        self.active().capped()
    }

    fn show_all(&self) -> Option<show_all::AllCost> {
        self.active().show_all()
    }

    fn view_key(&self) -> Option<&'static str> {
        self.active().view_key()
    }

    fn stop_before_exit(&self) -> bool {
        self.active().stop_before_exit()
    }

    fn page_at(&self, vp: &Viewport) -> Option<usize> {
        self.active().page_at(vp)
    }

    fn page_count(&self) -> Option<usize> {
        self.active().page_count()
    }

    fn page_scroll(&self, vp: &Viewport, page: usize) -> Option<i32> {
        self.active().page_scroll(vp, page)
    }

    fn copy_page_image(&mut self, vp: &Viewport) -> Option<Bitmap> {
        self.active_mut().copy_page_image(vp)
    }

    fn search(&mut self, query: &str, vp: &Viewport, measure: &dyn Measure) -> Vec<SearchHit> {
        self.active_mut().search(query, vp, measure)
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        if query.is_empty() {
            self.fast.set_search_highlight("", None);
            if let Some(pdf) = &mut self.pdf {
                pdf.set_search_highlight("", None);
            }
            return;
        }
        self.active_mut().set_search_highlight(query, active);
    }

    fn media_key(&mut self, key: media::PlayKey) -> bool {
        self.active_mut().media_key(key)
    }

    fn drag(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        self.active_mut().drag(vp, x, y)
    }

    fn take_volume(&mut self) -> Option<u8> {
        self.active_mut().take_volume()
    }

    fn repaint_after(&self) -> Option<u32> {
        self.active().repaint_after()
    }

    fn servers_answered(&mut self, ask: u32, yes: bool) -> bool {
        self.active_mut().servers_answered(ask, yes)
    }

    fn outline(&self) -> Vec<OutlineItem> {
        if self.use_exact {
            if let Some(pdf) = &self.pdf {
                let pdf_items = pdf.outline();
                if pdf_items.len() >= 2 && !is_generic_page_outline(&pdf_items) {
                    return pdf_items;
                }
                if !self.docx_outline.is_empty() {
                    return self.docx_outline.clone();
                }
                return pdf_items;
            }
        }
        let fast_items = self.fast.outline();
        if !fast_items.is_empty() {
            if fast_items.len() >= self.docx_outline.len() {
                return fast_items;
            }
            let mut merged = self.docx_outline.clone();
            for (dst, src) in merged.iter_mut().zip(fast_items.iter()) {
                if dst.title == src.title && dst.level == src.level {
                    dst.target_y = src.target_y;
                }
            }
            return merged;
        }
        self.docx_outline.clone()
    }

    fn outline_scroll(&self, vp: &Viewport, item: &OutlineItem) -> i32 {
        if let Some(page) = item.page {
            if let Some(y) = self.page_scroll(vp, page) {
                return y;
            }
        }
        item.target_y
    }

    fn active_outline(&self, vp: &Viewport) -> Option<usize> {
        let items = self.outline();
        if items.is_empty() {
            return None;
        }
        if let Some(cur_page) = self.page_at(vp) {
            if items.iter().any(|it| it.page.is_some()) {
                let mut active = 0;
                for (i, it) in items.iter().enumerate() {
                    if it.page.is_some_and(|p| p <= cur_page) {
                        active = i;
                    }
                }
                return Some(active);
            }
        }
        let y = vp.scroll_y + 48;
        let mut active = 0;
        for (i, it) in items.iter().enumerate() {
            if it.target_y <= y {
                active = i;
            }
        }
        Some(active)
    }

    fn docx_exact_mode(&self) -> Option<bool> {
        Some(self.use_exact && self.pdf.is_some())
    }

    fn docx_upgrading(&self) -> bool {
        self.upgrading
    }

    fn toggle_docx_mode(&mut self) -> bool {
        if self.pdf.is_some() {
            self.use_exact = !self.use_exact;
            return true;
        }
        if !self.upgrading && (self.host.platform.request_word_pdf)(&self.path) {
            self.upgrading = true;
            self.use_exact = true;
            return true;
        }
        false
    }

    fn apply_word_pdf(&mut self, pdf: Box<dyn Document>) -> bool {
        if self.last_extent_h > 0 && self.last_scroll_y > 0 {
            self.pending_scroll_ratio = Some((self.last_scroll_y as f64 / self.last_extent_h as f64).clamp(0.0, 1.0));
        }
        self.pdf = Some(pdf);
        self.upgrading = false;
        self.use_exact = true;
        true
    }

    fn word_pdf_failed(&mut self) {
        self.upgrading = false;
        if self.pdf.is_none() {
            self.use_exact = false;
            if let Some(cost) = self.fallback_too_large_cost {
                let card = super::file_card::open(&self.path, Some("文档体积较大，暂无法快速预览（未能生成 Word 精确打印页）"));
                self.fast = show_all::offering(card, cost);
            }
        }
    }
}

struct HeadingEntry {
    level: u8,
    title: String,
    est_y: i32,
}

// ---------------------------------------------------------------------------------------------
// The parsed document.

// ---------------------------------------------------------------------------------------------
// Styles and numbering.

#[derive(Clone, Copy, Default)]
struct ParaProps {
    align: Option<Align>,
    indent: Option<i32>,
    hanging: Option<i32>,
    before: Option<i32>,
    after: Option<i32>,
    /// numId and level; numId "0" switches numbering off.
    num: Option<(u32, usize)>,
    /// Word outline level (`w:outlineLvl`, 0 = Heading 1 .. 8 = Heading 9, 9 = body text).
    outline_lvl: Option<u8>,
}

impl ParaProps {
    fn over(self, base: ParaProps) -> ParaProps {
        ParaProps {
            align: self.align.or(base.align),
            indent: self.indent.or(base.indent),
            hanging: self.hanging.or(base.hanging),
            before: self.before.or(base.before),
            after: self.after.or(base.after),
            num: self.num.or(base.num),
            outline_lvl: self.outline_lvl.or(base.outline_lvl),
        }
    }

    fn parse(ppr: &Node) -> ParaProps {
        let mut p = ParaProps::default();
        if let Some(jc) = ppr.child("jc").and_then(|n| n.attr("val")) {
            p.align = Some(match jc {
                "center" => Align::Center,
                "right" | "end" => Align::Right,
                _ => Align::Left,
            });
        }
        if let Some(ind) = ppr.child("ind") {
            p.indent = ind.int("left").or_else(|| ind.int("start")).map(|v| v as i32);
            p.hanging = ind.int("hanging").map(|v| v as i32).or_else(|| ind.int("firstLine").map(|_| 0));
        }
        if let Some(sp) = ppr.child("spacing") {
            p.before = sp.int("before").map(|v| v as i32);
            p.after = sp.int("after").map(|v| v as i32);
        }
        if let Some(num) = ppr.child("numPr") {
            let id = num.child("numId").and_then(|n| n.int("val")).unwrap_or(0) as u32;
            let lvl = num.child("ilvl").and_then(|n| n.int("val")).unwrap_or(0).clamp(0, 8) as usize;
            p.num = Some((id, lvl));
        }
        if let Some(lvl) = ppr.child("outlineLvl").and_then(|n| n.int("val")) {
            p.outline_lvl = Some(lvl.clamp(0, 9) as u8);
        }
        p
    }
}

/// WordprocessingML run properties (`w:rPr`).
fn run_style(rpr: &Node) -> RunStyle {
    let toggle = |name: &str| rpr.child(name).map(|n| on_off(n.attr("val")));
    RunStyle {
        bold: toggle("b"),
        italic: toggle("i"),
        underline: rpr.child("u").map(|n| on_off(n.attr("val"))),
        strike: toggle("strike"),
        size_pt: rpr.child("sz").and_then(|n| n.int("val")).map(|half| half as f32 / 2.0),
        color: rpr.child("color").and_then(|n| n.attr("val")).and_then(hex_color),
        family: rpr.child("rFonts").and_then(|n| n.attr("ascii").or_else(|| n.attr("hAnsi"))).map(family_for),
        ..RunStyle::default()
    }
}

struct StyleDef {
    name: String,
    based_on: Option<String>,
    para: ParaProps,
    run: RunStyle,
}

#[derive(Default)]
struct Styles {
    para_defaults: ParaProps,
    run_defaults: RunStyle,
    defs: HashMap<String, StyleDef>,
    /// The paragraph style used when a paragraph names none.
    default_para: Option<String>,
}

impl Styles {
    fn parse(root: &Node) -> Styles {
        let mut s = Styles::default();
        if let Some(d) = root.child("docDefaults") {
            if let Some(r) = d.path(&["rPrDefault", "rPr"]) {
                s.run_defaults = run_style(r);
            }
            if let Some(p) = d.path(&["pPrDefault", "pPr"]) {
                s.para_defaults = ParaProps::parse(p);
            }
        }
        for st in root.elems().filter(|n| n.name == "style") {
            let Some(id) = st.attr("styleId") else { continue };
            if st.attr("type") == Some("paragraph") && on_off(st.attr("default")) && st.attr("default").is_some() {
                s.default_para = Some(id.to_string());
            }
            s.defs.insert(
                id.to_string(),
                StyleDef {
                    name: st.child("name").and_then(|n| n.attr("val")).unwrap_or("").to_string(),
                    based_on: st.child("basedOn").and_then(|n| n.attr("val")).map(String::from),
                    para: st.child("pPr").map(ParaProps::parse).unwrap_or_default(),
                    run: st.child("rPr").map(run_style).unwrap_or_default(),
                },
            );
        }
        s
    }

    /// A style's properties with everything it inherits, document defaults excluded.
    fn resolve(&self, id: &str) -> (ParaProps, RunStyle) {
        let mut para = ParaProps::default();
        let mut run = RunStyle::default();
        let mut cur = Some(id.to_string());
        for _ in 0..16 {
            let Some(c) = cur else { break };
            let Some(def) = self.defs.get(&c) else {
                // Unknown to styles.xml (or no styles part): built-in heading looks by id.
                let (bp, br) = builtin(&c);
                return (para.over(bp), run.over(br));
            };
            para = para.over(def.para);
            run = run.over(def.run);
            let (bp, br) = builtin(&def.name);
            para = para.over(bp);
            run = run.over(br);
            cur = def.based_on.clone();
        }
        (para, run)
    }

    /// A paragraph style (or the default one) resolved over the document defaults.
    fn paragraph(&self, id: Option<&str>) -> (ParaProps, RunStyle) {
        let id = id.or(self.default_para.as_deref());
        let (p, r) = id.map(|i| self.resolve(i)).unwrap_or_default();
        let after = ParaProps { after: Some(DEFAULT_AFTER), before: Some(0), ..ParaProps::default() };
        (p.over(self.para_defaults).over(after), r.over(self.run_defaults))
    }

    /// Outline heading level (1..=3) for a paragraph, from direct `w:outlineLvl` or its style chain.
    fn heading_level(&self, style_id: Option<&str>, direct_outline_lvl: Option<u8>) -> Option<u8> {
        if let Some(v) = direct_outline_lvl {
            return (v <= 2).then_some(v + 1);
        }
        let mut cur = style_id.map(str::to_string);
        for _ in 0..16 {
            let Some(c) = cur else { break };
            if let Some(lvl) = heading_level_from_name(&c) {
                return Some(lvl);
            }
            let Some(def) = self.defs.get(&c) else { break };
            if let Some(v) = def.para.outline_lvl {
                return (v <= 2).then_some(v + 1);
            }
            if let Some(lvl) = heading_level_from_name(&def.name) {
                return Some(lvl);
            }
            cur = def.based_on.clone();
        }
        None
    }
}

/// Maps English and Chinese Word heading/title style ids and names to outline level 1..=3.
fn heading_level_from_name(name: &str) -> Option<u8> {
    let compact: String = name.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    let lower = compact.to_ascii_lowercase();
    match lower.as_str() {
        "title" | "heading1" | "1" | "标题" | "标题1" => Some(1),
        "heading2" | "2" | "标题2" => Some(2),
        "heading3" | "3" | "标题3" => Some(3),
        _ => None,
    }
}

/// Word's built-in Title and Heading looks, for documents whose styles part leaves them out.
/// `name` is a style id ("Heading1") or name ("heading 1").
fn builtin(name: &str) -> (ParaProps, RunStyle) {
    let n: String = name.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    let blue = Some(Color::hex(0x2F5496));
    let head = |pt: f32, before: i32, italic: bool| {
        (
            ParaProps { before: Some(before), after: Some(80), ..ParaProps::default() },
            RunStyle { bold: Some(true), italic: Some(italic), size_pt: Some(pt), color: blue, ..RunStyle::default() },
        )
    };
    match n.as_str() {
        "title" | "标题" => (ParaProps { after: Some(160), ..ParaProps::default() }, RunStyle { size_pt: Some(26.0), ..RunStyle::default() }),
        "subtitle" => (
            ParaProps { after: Some(160), ..ParaProps::default() },
            RunStyle { size_pt: Some(15.0), color: Some(Color::hex(0x5A5A5A)), ..RunStyle::default() },
        ),
        "heading1" | "标题1" => head(16.0, 240, false),
        "heading2" | "标题2" => head(13.0, 160, false),
        "heading3" | "标题3" => head(12.0, 160, false),
        "heading4" | "heading5" | "heading6" | "heading7" | "heading8" | "heading9" => head(11.0, 120, true),
        _ => Default::default(),
    }
}

#[derive(Clone)]
struct Level {
    fmt: String,
    text: String,
    start: i64,
    indent: Option<i32>,
    hanging: Option<i32>,
}

#[derive(Default)]
struct Numbering {
    abstracts: HashMap<String, Vec<Option<Level>>>,
    nums: HashMap<u32, String>,
    /// Counters per list (numId) and level.
    counters: HashMap<u32, [i64; 9]>,
}

impl Numbering {
    fn parse(root: &Node) -> Numbering {
        let mut n = Numbering::default();
        for a in root.elems().filter(|e| e.name == "abstractNum") {
            let Some(id) = a.attr("abstractNumId") else { continue };
            let mut levels = vec![None; 9];
            for l in a.elems().filter(|e| e.name == "lvl") {
                let i = l.int("ilvl").unwrap_or(0).clamp(0, 8) as usize;
                let ind = l.path(&["pPr", "ind"]);
                levels[i] = Some(Level {
                    fmt: l.child("numFmt").and_then(|e| e.attr("val")).unwrap_or("decimal").to_string(),
                    text: l.child("lvlText").and_then(|e| e.attr("val")).unwrap_or("").to_string(),
                    start: l.child("start").and_then(|e| e.int("val")).unwrap_or(1),
                    indent: ind.and_then(|e| e.int("left").or_else(|| e.int("start"))).map(|v| v as i32),
                    hanging: ind.and_then(|e| e.int("hanging")).map(|v| v as i32),
                });
            }
            n.abstracts.insert(id.to_string(), levels);
        }
        for num in root.elems().filter(|e| e.name == "num") {
            let (Some(id), Some(a)) = (num.int("numId"), num.child("abstractNumId").and_then(|e| e.attr("val"))) else { continue };
            n.nums.insert(id as u32, a.to_string());
        }
        n
    }

    /// Advances list `num` at `lvl` and returns the label and the level's indents.
    fn next(&mut self, num: u32, lvl: usize) -> Option<(String, Option<i32>, Option<i32>)> {
        let levels: Vec<Option<Level>> = self.abstracts.get(self.nums.get(&num)?)?.clone();
        let this = levels.get(lvl)?.clone()?;
        let starts: Vec<i64> = levels.iter().map(|l| l.as_ref().map_or(1, |l| l.start)).collect();
        let c = self.counters.entry(num).or_insert_with(|| {
            let mut c = [0; 9];
            for (i, v) in c.iter_mut().enumerate() {
                *v = starts[i] - 1;
            }
            c
        });
        c[lvl] += 1;
        for (i, v) in c.iter_mut().enumerate().skip(lvl + 1) {
            *v = starts[i] - 1;
        }
        let label = if this.fmt == "bullet" {
            bullet(&this.text)
        } else {
            let mut out = this.text.clone();
            for i in (0..=lvl).rev() {
                let fmt = levels[i].as_ref().map_or("decimal", |l| l.fmt.as_str());
                out = out.replace(&format!("%{}", i + 1), &format_number(c[i].max(starts[i]), fmt));
            }
            out
        };
        Some((label, this.indent, this.hanging))
    }
}

/// A bullet's character, Symbol/Wingdings ones shown as the bullet they usually are.
pub(super) fn bullet(text: &str) -> String {
    let mut c = text.chars();
    match c.next() {
        None => String::new(),
        Some(first) => std::iter::once(labels::symbol_bullet(first)).chain(c).collect(),
    }
}

fn format_number(n: i64, fmt: &str) -> String {
    match fmt {
        "none" => String::new(),
        "lowerLetter" => labels::letters(n).to_ascii_lowercase(),
        "upperLetter" => labels::letters(n),
        "lowerRoman" => labels::roman(n).to_ascii_lowercase(),
        "upperRoman" => labels::roman(n),
        "decimalZero" if (0..10).contains(&n) => format!("0{n}"),
        _ => n.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Parsing the body.

struct Parser<'a> {
    styles: &'a Styles,
    numbering: Numbering,
    rels: &'a HashMap<String, Rel>,
    budget: Budget,
    headings: Vec<HeadingEntry>,
    /// Running logical-pixel Y estimate across top-level blocks (96 dpi, zoom 1).
    est_y: i32,
    prev_after: i32,
}

impl Parser<'_> {
    fn blocks(&mut self, parent: &Node, top_level: bool) -> Vec<Block> {
        let mut out = Vec::new();
        for n in parent.elems() {
            if self.budget.spent() {
                break;
            }
            match n.name.as_str() {
                "p" => {
                    let (para, heading_lvl) = self.para(n, top_level);
                    if top_level {
                        let before = (para.before / 15).max(0);
                        self.est_y = self.est_y.saturating_add(before.max(self.prev_after) - self.prev_after);
                        if let Some(level) = heading_lvl {
                            if self.headings.len() < MAX_OUTLINE_ITEMS {
                                let title = extract_para_title(&para);
                                if !title.is_empty() {
                                    self.headings.push(HeadingEntry { level, title, est_y: self.est_y });
                                }
                            }
                        }
                        let after = (para.after / 15).max(0);
                        self.est_y = self.est_y.saturating_add(estimate_para_height(&para)).saturating_add(after);
                        self.prev_after = after;
                    }
                    out.push(Block::Para(para));
                }
                "tbl" => {
                    let tbl = self.table(n);
                    if top_level {
                        let est = (tbl.rows.len() as i32 * 28 + 6).max(24);
                        self.est_y = self.est_y.saturating_add(est);
                        self.prev_after = 0;
                    }
                    out.push(Block::Table(tbl));
                }
                "sdt" => {
                    if let Some(c) = n.child("sdtContent") {
                        out.extend(self.blocks(c, top_level));
                    }
                }
                "AlternateContent" => {
                    if let Some(c) = n.child("Choice") {
                        out.extend(self.blocks(c, top_level));
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn para(&mut self, p: &Node, top_level: bool) -> (Para, Option<u8>) {
        let ppr = p.child("pPr");
        let style_id = ppr.and_then(|n| n.child("pStyle")).and_then(|n| n.attr("val"));
        let (style_para, style_run) = self.styles.paragraph(style_id);
        let direct_props = ppr.map(ParaProps::parse).unwrap_or_default();
        let heading_lvl = if top_level {
            self.styles.heading_level(style_id, direct_props.outline_lvl)
        } else {
            None
        };
        let props = direct_props.over(style_para);
        let mark = ppr.and_then(|n| n.child("rPr")).map(run_style).unwrap_or_default().over(style_run);

        let mut indent = props.indent;
        let mut hanging = props.hanging;
        let mut label = None;
        if let Some((num, lvl)) = props.num.filter(|(n, _)| *n != 0) {
            if let Some((text, li, lh)) = self.numbering.next(num, lvl) {
                indent = indent.or(li).or(Some(720 * (lvl as i32 + 1)));
                hanging = hanging.or(lh).or(Some(360));
                label = (!text.is_empty()).then_some((text, style_run));
            }
        }

        let mut inlines = Vec::new();
        self.inlines(p, style_run, &mut inlines);
        let heading = heading_lvl.and_then(|lvl| {
            let title = extract_inlines_title(&inlines);
            (!title.is_empty()).then_some((lvl, title))
        });
        let para = Para {
            inlines,
            align: props.align.unwrap_or_default(),
            indent: indent.unwrap_or(0).max(0),
            hanging: hanging.unwrap_or(0),
            before: props.before.unwrap_or(0),
            after: props.after.unwrap_or(0),
            label,
            mark,
            heading,
            ..Para::default()
        };
        (para, heading_lvl)
    }

    /// Runs and what sits between them (hyperlinks, fields, content controls, insertions).
    fn inlines(&self, parent: &Node, para_run: RunStyle, out: &mut Vec<Inline>) {
        for n in parent.elems() {
            match n.name.as_str() {
                "r" => self.run(n, para_run, out),
                "hyperlink" | "smartTag" | "ins" | "fldSimple" | "customXml" | "moveTo" => self.inlines(n, para_run, out),
                "sdt" => {
                    if let Some(c) = n.child("sdtContent") {
                        self.inlines(c, para_run, out);
                    }
                }
                "AlternateContent" => {
                    if let Some(c) = n.child("Choice") {
                        self.inlines(c, para_run, out);
                    }
                }
                _ => {}
            }
        }
    }

    fn run(&self, r: &Node, para_run: RunStyle, out: &mut Vec<Inline>) {
        let rpr = r.child("rPr");
        let char_style = rpr
            .and_then(|n| n.child("rStyle"))
            .and_then(|n| n.attr("val"))
            .map(|id| self.styles.resolve(id).1)
            .unwrap_or_default();
        let style = rpr.map(run_style).unwrap_or_default().over(char_style).over(para_run);
        self.run_content(r, style, out);
    }

    fn run_content(&self, r: &Node, style: RunStyle, out: &mut Vec<Inline>) {
        let push_text = |out: &mut Vec<Inline>, s: &str| match out.last_mut() {
            _ if s.is_empty() => {}
            Some(Inline::Text(t, st)) if *st == style => t.push_str(s),
            _ => out.push(Inline::Text(s.to_string(), style)),
        };
        for n in r.elems() {
            match n.name.as_str() {
                "t" => push_text(out, self.budget.text(&n.text())),
                "tab" => push_text(out, self.budget.text("    ")),
                "noBreakHyphen" | "softHyphen" => push_text(out, self.budget.text("-")),
                "br" if n.attr("type") == Some("page") || n.attr("type") == Some("column") => {}
                "br" | "cr" => out.push(Inline::Break),
                "drawing" => out.push(self.drawing(n)),
                "pict" => out.push(self.vml(n, "Shape")),
                "object" => out.push(self.vml(n, "Embedded object")),
                "AlternateContent" => {
                    if let Some(c) = n.child("Choice") {
                        self.run_content(c, style, out);
                    }
                }
                _ => {}
            }
        }
    }

    /// A DrawingML object: a picture, or a placeholder naming what it is.
    fn drawing(&self, d: &Node) -> Inline {
        let Some(frame) = d.child("inline").or_else(|| d.child("anchor")) else {
            return Inline::Placeholder { label: "Drawing", w: DEFAULT_BOX.0, h: DEFAULT_BOX.1 };
        };
        let (w, h) = frame
            .child("extent")
            .map(|e| (emu_px(e.int("cx").unwrap_or(0)), emu_px(e.int("cy").unwrap_or(0))))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .unwrap_or(DEFAULT_BOX);
        let data = frame.path(&["graphic", "graphicData"]);
        let uri = data.and_then(|g| g.attr("uri")).unwrap_or("");
        if uri.ends_with("/picture") || data.and_then(|g| g.child("pic")).is_some() {
            let part = data
                .and_then(|g| g.find("blip"))
                .and_then(|b| b.attr("embed"))
                .and_then(|id| self.rels.get(id))
                .filter(|r| !r.external)
                .map(|r| r.target.clone());
            return Inline::Picture { key: part, w, h };
        }
        let label = if uri.ends_with("/chart") {
            "Chart"
        } else if uri.ends_with("/diagram") {
            "SmartArt"
        } else if uri.contains("wordprocessingShape") {
            "Shape"
        } else if uri.contains("wordprocessingGroup") || uri.contains("wordprocessingCanvas") {
            "Drawing"
        } else {
            "Embedded object"
        };
        Inline::Placeholder { label, w, h }
    }

    /// A legacy VML object (`w:pict`, `w:object`): its picture if it has one, sized from the
    /// shape's style, else a placeholder.
    fn vml(&self, n: &Node, label: &'static str) -> Inline {
        let shape = n.find("shape").or_else(|| n.find("rect"));
        let (w, h) = shape.and_then(|s| s.attr("style")).and_then(vml_size).unwrap_or(DEFAULT_BOX);
        if label != "Embedded object" {
            if let Some(id) = n.find("imagedata").and_then(|i| i.attr("id")) {
                let part = self.rels.get(id).filter(|r| !r.external).map(|r| r.target.clone());
                return Inline::Picture { key: part, w, h };
            }
        }
        Inline::Placeholder { label, w, h }
    }

    fn table(&mut self, t: &Node) -> Table {
        let grid = t
            .child("tblGrid")
            .map(|g| g.elems().filter(|c| c.name == "gridCol").map(|c| c.int("w").unwrap_or(0) as i32).collect())
            .unwrap_or_default();
        let mut rows = Vec::new();
        for tr in t.elems().filter(|e| e.name == "tr") {
            let mut cells = Vec::new();
            for tc in tr.elems().filter(|e| e.name == "tc") {
                let pr = tc.child("tcPr");
                let span = pr.and_then(|p| p.child("gridSpan")).and_then(|g| g.int("val")).unwrap_or(1).clamp(1, 64) as usize;
                let shade = pr.and_then(|p| p.child("shd")).and_then(|s| s.attr("fill")).and_then(hex_color);
                cells.push(Cell { span, shade, blocks: self.blocks(tc, false) });
            }
            rows.push(cells);
        }
        Table { grid, rows, borders: true, ..Table::default() }
    }
}

/// Concatenates text runs of a heading paragraph into a clean single-line outline title.
fn extract_para_title(para: &Para) -> String {
    extract_inlines_title(&para.inlines)
}

fn extract_inlines_title(inlines: &[Inline]) -> String {
    let mut raw = String::new();
    for inl in inlines {
        match inl {
            Inline::Text(t, _) => raw.push_str(t),
            Inline::Break => raw.push(' '),
            _ => {}
        }
    }
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let clipped: String = chars.by_ref().take(MAX_HEADING_CHARS).collect();
    if chars.next().is_some() {
        format!("{clipped}...")
    } else {
        clipped
    }
}

/// Rough height of a paragraph in 96-dpi pixels (zoom 1) for initial outline Y estimates.
fn estimate_para_height(para: &Para) -> i32 {
    let mut chars = 0usize;
    let mut max_pt = para.mark.size_pt.unwrap_or(DEFAULT_PT);
    let mut extra_h = 0i32;
    for inl in &para.inlines {
        match inl {
            Inline::Text(t, st) => {
                chars += t.chars().count();
                if let Some(pt) = st.size_pt {
                    max_pt = max_pt.max(pt);
                }
            }
            Inline::Break => chars += 48,
            Inline::Picture { h, .. } | Inline::Placeholder { h, .. } => {
                extra_h = extra_h.max(*h);
            }
        }
    }
    let line_h = ((max_pt * 1.35 * 96.0 / 72.0).round() as i32).max(16);
    let lines = ((chars / 48) + 1) as i32;
    (lines * line_h).max(extra_h)
}

/// "width:120pt;height:1in" in a VML style, as 96-dpi pixels.
fn vml_size(style: &str) -> Option<(i32, i32)> {
    let mut w = None;
    let mut h = None;
    for decl in style.split(';') {
        let Some((k, v)) = decl.split_once(':') else { continue };
        let v = v.trim();
        let num = |unit: &str| v.strip_suffix(unit).and_then(|n| n.trim().parse::<f32>().ok());
        let px = num("pt").map(|n| n * 96.0 / 72.0).or_else(|| num("in").map(|n| n * 96.0)).or_else(|| num("px"));
        match k.trim() {
            "width" => w = px,
            "height" => h = px,
            _ => {}
        }
    }
    Some((w? as i32, h? as i32)).filter(|(w, h)| *w > 0 && *h > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{platform::Platform, FixedMeasure, Size, Steps};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeDoc {
        kind: &'static str,
        outline: Vec<OutlineItem>,
        pages: usize,
        extent_h: i32,
    }

    impl Document for FakeDoc {
        fn kind(&self) -> &'static str {
            self.kind
        }
        fn view(&mut self, vp: &Viewport, _m: &dyn Measure) -> Frame {
            Frame::new(Color::WHITE, Size { width: vp.width, height: self.extent_h }, Steps::for_viewport(vp))
        }
        fn view_key(&self) -> Option<&'static str> {
            (self.pages > 0).then_some("pdf")
        }
        fn page_at(&self, vp: &Viewport) -> Option<usize> {
            (self.pages > 0).then(|| (vp.scroll_y.max(0) as usize / 800).min(self.pages - 1))
        }
        fn page_count(&self) -> Option<usize> {
            (self.pages > 0).then_some(self.pages)
        }
        fn page_scroll(&self, _vp: &Viewport, page: usize) -> Option<i32> {
            (page < self.pages).then_some(page as i32 * 800)
        }
        fn outline(&self) -> Vec<OutlineItem> {
            self.outline.clone()
        }
        fn search(&mut self, query: &str, _vp: &Viewport, _m: &dyn Measure) -> Vec<SearchHit> {
            if query.is_empty() {
                Vec::new()
            } else {
                vec![SearchHit { y: 120, page: (self.pages > 0).then_some(0), label: Some(self.kind.to_string()) }]
            }
        }
    }

    fn make_hybrid(docx_outline: Vec<OutlineItem>, host: Host) -> WordHybridDoc {
        let heading_est_y = docx_outline.iter().map(|i| i.target_y).collect();
        WordHybridDoc {
            fast: Box::new(FakeDoc { kind: "docx", outline: Vec::new(), pages: 0, extent_h: 2000 }),
            pdf: None,
            use_exact: false,
            upgrading: false,
            path: PathBuf::from("demo.docx"),
            docx_outline,
            host,
            pending_scroll_ratio: None,
            heading_est_y,
            est_total_h: 2000,
            last_extent_h: 2000,
            last_scroll_y: 0,
            fallback_too_large_cost: None,
        }
    }

    #[test]
    fn heading_names_cover_english_and_chinese_word_styles() {
        assert_eq!(heading_level_from_name("Title"), Some(1));
        assert_eq!(heading_level_from_name("Heading1"), Some(1));
        assert_eq!(heading_level_from_name("heading 2"), Some(2));
        assert_eq!(heading_level_from_name("Heading3"), Some(3));
        assert_eq!(heading_level_from_name("标题 1"), Some(1));
        assert_eq!(heading_level_from_name("标题 2"), Some(2));
        assert_eq!(heading_level_from_name("标题 3"), Some(3));
        assert_eq!(heading_level_from_name("1"), Some(1));
        assert_eq!(heading_level_from_name("2"), Some(2));
        assert_eq!(heading_level_from_name("3"), Some(3));
        assert_eq!(heading_level_from_name("Normal"), None);
        assert_eq!(heading_level_from_name("Heading4"), None);
    }

    #[test]
    fn hybrid_doc_transitions_and_outline_preference() {
        static REQUESTS: AtomicUsize = AtomicUsize::new(0);
        fn fake_request(_p: &Path) -> bool {
            REQUESTS.fetch_add(1, Ordering::Relaxed);
            true
        }
        static TEST_PLATFORM: Platform = Platform {
            request_word_pdf: fake_request,
            ..crate::documents::platform::PORTABLE
        };
        let host = Host { platform: &TEST_PLATFORM, ..Host::INLINE };
        let headings = vec![
            OutlineItem { level: 1, title: "第一章 概述".into(), target_y: 20, page: None },
            OutlineItem { level: 2, title: "1.1 背景".into(), target_y: 600, page: None },
        ];
        let mut doc = make_hybrid(headings.clone(), host);
        assert_eq!(doc.kind(), "docx");
        assert_eq!(doc.docx_exact_mode(), Some(false));
        assert!(!doc.docx_upgrading());
        assert_eq!(doc.outline(), headings);

        // Request exact conversion via toggle when no PDF is loaded yet.
        assert!(doc.toggle_docx_mode());
        assert!(doc.docx_upgrading());
        assert_eq!(doc.docx_exact_mode(), Some(false));
        assert!(REQUESTS.load(Ordering::Relaxed) >= 1);

        // Failure resets upgrading and stays in fast flow.
        doc.word_pdf_failed();
        assert!(!doc.docx_upgrading());
        assert_eq!(doc.docx_exact_mode(), Some(false));

        // Scroll partway down in fast mode, then apply PDF with real Word bookmarks.
        let vp = Viewport::new(800, 600).scrolled(0, 500);
        let _ = doc.view(&vp, &FixedMeasure);
        let pdf_bookmarks = vec![
            OutlineItem { level: 1, title: "第一章 概述".into(), target_y: 0, page: Some(0) },
            OutlineItem { level: 2, title: "1.1 背景".into(), target_y: 0, page: Some(2) },
        ];
        assert!(doc.apply_word_pdf(Box::new(FakeDoc {
            kind: "pdf",
            outline: pdf_bookmarks.clone(),
            pages: 4,
            extent_h: 3200,
        })));
        assert_eq!(doc.docx_exact_mode(), Some(true));
        assert!(!doc.docx_upgrading());
        assert_eq!(doc.view_key(), Some("pdf"));
        assert_eq!(doc.outline(), pdf_bookmarks);
        assert_eq!(doc.outline_scroll(&vp, &pdf_bookmarks[1]), 1600);
        assert!((doc.take_pending_scroll_ratio().unwrap() - 0.25).abs() < 1e-6);

        // Toggle back to fast flow and then back to exact PDF.
        assert!(doc.toggle_docx_mode());
        assert_eq!(doc.docx_exact_mode(), Some(false));
        assert_eq!(doc.view_key(), None);
        assert_eq!(doc.outline(), headings);
        assert!(doc.toggle_docx_mode());
        assert_eq!(doc.docx_exact_mode(), Some(true));
    }

    #[test]
    fn hybrid_doc_prefers_real_docx_headings_over_generic_pdf_pages() {
        let headings = vec![
            OutlineItem { level: 1, title: "项目方案".into(), target_y: 20, page: None },
            OutlineItem { level: 2, title: "架构设计".into(), target_y: 400, page: None },
        ];
        let mut doc = make_hybrid(headings.clone(), Host::INLINE);
        let generic_pages = vec![
            OutlineItem { level: 1, title: "第 1 页".into(), target_y: 0, page: Some(0) },
            OutlineItem { level: 1, title: "第 2 页".into(), target_y: 0, page: Some(1) },
        ];
        assert!(doc.apply_word_pdf(Box::new(FakeDoc {
            kind: "pdf",
            outline: generic_pages.clone(),
            pages: 2,
            extent_h: 1600,
        })));
        assert_eq!(doc.outline(), headings);

        // When DOCX has no headings, generic page outline from PDF is shown.
        let mut plain = make_hybrid(Vec::new(), Host::INLINE);
        assert!(plain.apply_word_pdf(Box::new(FakeDoc {
            kind: "pdf",
            outline: generic_pages.clone(),
            pages: 2,
            extent_h: 1600,
        })));
        assert_eq!(plain.outline(), generic_pages);
        assert_eq!(plain.page_count(), Some(2));
        let hits = plain.search("test", &Viewport::new(800, 600), &FixedMeasure);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].label.as_deref(), Some("pdf"));
    }

    #[test]
    fn large_docx_still_wraps_in_hybrid_doc_when_word_pdf_available() {
        use std::io::Write;
        static REQ: AtomicUsize = AtomicUsize::new(0);
        fn accept_word(_p: &Path) -> bool {
            REQ.fetch_add(1, Ordering::Relaxed);
            true
        }
        static WORD_PLATFORM: Platform = Platform {
            request_word_pdf: accept_word,
            ..crate::documents::platform::PORTABLE
        };
        let host = Host { platform: &WORD_PLATFORM, ..Host::INLINE };
        let dir = std::env::temp_dir().join(format!("qview-big-docx-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("big.docx");
        {
            let f = std::fs::File::create(&p).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("_rels/.rels", opts).unwrap();
            z.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).unwrap();
            z.start_file("word/document.xml", opts).unwrap();
            z.write_all(b"<w:document><w:body>").unwrap();
            let para = b"<w:p><w:r><w:t>Large Word document paragraph text.</w:t></w:r></w:p>";
            for _ in 0..((ooxml::MAX_XML_PART as usize) / para.len() + 10) {
                z.write_all(para).unwrap();
            }
            z.write_all(b"</w:body></w:document>").unwrap();
            z.finish().unwrap();
        }
        let ctx = OpenContext { host, docx_exact_mode: true, ..OpenContext::default() };
        let mut doc = open(&p, &ctx).unwrap();
        assert_eq!(doc.kind(), "docx");
        assert!(doc.docx_upgrading());
        assert!(REQ.load(Ordering::Relaxed) >= 1);
        let t = doc.view(&Viewport::new(800, 600), &FixedMeasure).texts().join(" ");
        assert!(t.contains("文档体积较大，正在后台生成 Word 精确打印页"), "{t}");
        assert!(doc.apply_word_pdf(Box::new(FakeDoc { kind: "pdf", outline: Vec::new(), pages: 12, extent_h: 9600 })));
        assert_eq!(doc.docx_exact_mode(), Some(true));
        assert_eq!(doc.page_count(), Some(12));
        drop(doc);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

