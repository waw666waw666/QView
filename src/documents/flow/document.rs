//! The Document for every format that reads as one scrolling column (a **Flow document**):
//! Word, RTF, ODT, Markdown, contact and calendar cards.
//!
//! A format parses its file into [`Flowed`] blocks within a [`Budget`](super::Budget) and
//! hands them over with a [`PictureSource`] that knows how its picture keys name bytes in the
//! file. Everything else (layout, drawing, text selection, `busy`, `capped`) lives here.

use super::{Flowed, FlowView};
use crate::documents::{ooxml::Package, page_stack, theme::{self, Palette}, Color, Document, Frame, Host, Measure, SearchHit, Viewport};

/// Margins at 96 dpi, zoom 1.
const MARGIN_X: i32 = 28;
const MARGIN_Y: i32 = 20;
/// Soft dimmed paper colour for authored flow pages in dark mode (matches `pdf::DARK_PAPER`).
const DARK_PAPER: Color = Color::hex(0xEDEDED);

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
}

impl<P: PictureSource> FlowDocument<P> {
    /// An authored page (Word, RTF, ODT): drawn in the light palette, using soft dimmed paper
    /// (`#EDEDED`) in dark mode so DOCX fast-flow matches PDF dark paper with zero flash. `bg`
    /// wakes the window as pictures finish decoding.
    pub fn new(kind: &'static str, flowed: Flowed, pictures: P, bg: Host) -> Self {
        let pal = authored_palette(kind);
        let flow = FlowView::new(flowed.blocks, pal, MARGIN_X, MARGIN_Y, bg);
        FlowDocument { kind, flow, capped: flowed.capped, offer: flowed.offer, pictures, reparse: None, md_filter_ai: None }
    }

    /// Plain content (Markdown, cards): `flowed` was parsed in `pal`, this thread's palette.
    /// Its colours are fixed when it is parsed, so when the theme changes the next view
    /// parses the file again with `reparse` (or, if that fails, keeps the old blocks and
    /// changes only the paper, text and rules).
    pub fn plain(kind: &'static str, flowed: Flowed, pal: Palette, pictures: P, reparse: Reparse<P>, bg: Host) -> Self {
        let flow = FlowView::new(flowed.blocks, pal, MARGIN_X, MARGIN_Y, bg);
        FlowDocument { kind, flow, capped: flowed.capped, offer: flowed.offer, pictures, reparse: Some(reparse), md_filter_ai: None }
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

    /// Parses again if this thread's palette is not the one the blocks were made in, or updates
    /// authored paper tint (`#FFFFFF` <-> `#EDEDED`) when dark mode toggles.
    fn follow_theme(&mut self) {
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
        self.flow.click(vp, m, x, y)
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
}
