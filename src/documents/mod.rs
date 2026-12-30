//! The document layer: the seam between file formats and the window.
//!
//! Every format loads into a [`Document`] that answers one question: given a [`Viewport`]
//! (window size, scroll position, zoom, DPI scale), what should be drawn? It answers with a
//! [`Frame`]: a display list in window pixels, the content's full extent and its scroll steps.
//! The Win32 window only paints what the frame holds, so everything here except the PDF
//! document (pdfium) is plain Rust and is tested on Linux through this interface.
//!
//! # Adding a format
//!
//! Each format lives in its own module in this directory and exports one [`Format`] constant:
//! its name, the extensions it claims and its `open` function. Implement the module, fill in
//! its `EXTENSIONS`, and add it to the registry below. Its name is also the switch in the
//! settings file: add a row to `settings::SWITCHES` and a line to `settings::DEFAULT_FILE` (a
//! test in `tests/settings.rs` fails until you do). A format that hands a file on to another
//! by its bytes does it through [`hand_off`], which applies that format's switch.
//! A format whose `extensions` is empty is not yet implemented: its files get a File card.
//! Tests go in `tests/<format>_document.rs`, generating their inputs (see `tests/support`).

mod frame;
mod tabs;
mod view;

pub use frame::{Align, Bitmap, Brush, Color, Dash, Family, FixedMeasure, Frame, Item, Measure, Pen, Rect, Seg, TextStyle, Vector, Wrapped};
pub use tabs::{set_hover_tab, view_with_tabs, TabStrip};
pub use select::Selectable;
pub use view::{Nav, Size, Steps, ViewMode, Viewport, MAX_ZOOM, MIN_ZOOM, ZOOM_STEP};
pub use platform::Host;

use std::path::{Path, PathBuf};
use std::cell::Cell;

use crate::settings::Shown;

pub mod archive;
pub mod file_access;
pub mod calendar;
pub mod cards;
pub mod cert;
pub mod codec;
pub mod contact;
pub mod csv;
pub mod doc;
pub mod drawing;
pub mod eps;
pub mod epub;
pub mod ext_pack;
pub mod docx;
pub mod file_card;
pub mod file_icons;
pub mod flow;
pub mod folder;
pub mod font;
pub mod grid;
pub mod hex;
pub mod html_doc;
pub mod icon;
pub mod emf_profiles;
pub mod image;
pub mod json;
pub mod link_strip;
pub mod linked;
pub mod later;
pub mod locale;
pub mod listing;
pub mod mail;
pub mod math_render;
pub mod mermaid_render;
pub mod notebook;
pub mod markdown;
pub mod media;
pub mod odt;
pub mod ooxml;
pub mod outline;
pub mod page_stack;
#[cfg(windows)]
pub mod pdf;
pub mod picture_decoding;
pub mod pictures;
pub mod pin_button;
pub mod platform;
pub mod plugin_doc;
pub mod ppt;
pub mod program;
pub mod pptx;
pub mod psd;
pub mod raw;
pub mod rich;
pub mod rtf;
pub mod row_index;
pub mod select;
pub mod show_all;
pub mod sheet;
pub mod sqlite;
pub mod svg;
pub mod syntax;
pub mod text;
pub mod theme;
pub mod toggle;
pub mod torrent;
pub mod ui_icons;
pub mod vtext;
pub mod webp;
pub mod wrap;

/// The registry: every format, in the order they are tried. One line per format.
static FORMATS: &[Format] = &[
    #[cfg(windows)]
    pdf::FORMAT,
    sheet::FORMAT,
    csv::FORMAT,
    markdown::FORMAT,
    svg::FORMAT,
    eps::FORMAT,
    text::FORMAT,
    image::FORMAT,
    raw::FORMAT,
    psd::FORMAT,
    docx::FORMAT,
    doc::FORMAT,
    rtf::FORMAT,
    odt::FORMAT,
    epub::FORMAT,
    notebook::FORMAT,
    pptx::FORMAT,
    pptx::ODP,
    ppt::FORMAT,
    mail::FORMAT,
    archive::FORMAT,
    calendar::FORMAT,
    contact::FORMAT,
    sqlite::FORMAT,
    font::FORMAT,
    cert::FORMAT,
    torrent::FORMAT,
    program::FORMAT,
    media::AUDIO,
    media::VIDEO,
    folder::FORMAT,
];

/// A loaded file, ready to be viewed.
pub trait Document {
    /// Short stable name of the format ("sheet", "pdf", "file-card"...), for tracing and tests.
    fn kind(&self) -> &'static str;

    /// What is visible in `vp`. Called on every paint, so it should only lay out and decode
    /// what falls inside the viewport (caching is the document's business, hence `&mut`).
    /// `vp` may be scrolled past the end; the window clamps it with the returned extent.
    fn view(&mut self, vp: &Viewport, measure: &dyn Measure) -> Frame;

    /// Tabs to offer above the content (a workbook's sheets). Empty means no tab strip.
    fn tabs(&self) -> Vec<String> {
        Vec::new()
    }

    /// Index into [`tabs`](Self::tabs) of the tab being shown.
    fn active_tab(&self) -> usize {
        0
    }

    /// Switch to another tab. Returns false if the document has no such tab or cannot switch.
    fn select_tab(&mut self, _index: usize) -> bool {
        false
    }

    /// A click at window point (`x`, `y`) in `vp`, outside any tab strip. Returns where to
    /// scroll to if the click was on something that moves the view (an email's attachment name).
    fn click(&mut self, _vp: &Viewport, _measure: &dyn Measure, _x: i32, _y: i32) -> Option<Viewport> {
        None
    }

    /// [`click`](Self::click) with Ctrl and/or Shift held (an archive's listing picks rows with
    /// them). Most documents treat it as a plain click.
    fn click_with(&mut self, vp: &Viewport, measure: &dyn Measure, x: i32, y: i32, _ctrl: bool, _shift: bool) -> Option<Viewport> {
        self.click(vp, measure, x, y)
    }

    /// True if a click at window point (`x`, `y`) in `vp` does something (an archive listing's
    /// rows), so the mouse shows an arrow there rather than the text I-beam.
    fn clickable_at(&mut self, _vp: &Viewport, _measure: &dyn Measure, _x: i32, _y: i32) -> bool {
        false
    }

    /// What the user can select and copy in it: its text (the default), a grid's cells, or
    /// nothing. The Preview holds the selection (see [`select`]); the document only says this.
    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Text
    }

    /// True while the document has more to load near the viewport (an email's attachments):
    /// the window paints again soon, and each paint loads a little more.
    fn busy(&self) -> bool {
        false
    }

    /// True if the document shows only part of the file because of a cap (a sheet past its row
    /// limit), so a container can say so.
    fn capped(&self) -> bool {
        false
    }

    /// For a document that stopped short of the end of its file because of a cap (a sheet's
    /// row cap, a calendar's first events), what reading the rest would cost: the Preview
    /// offers "Show all", which opens the file again with [`OpenContext::show_all`]. `None`
    /// when it shows everything, or already shows all it can.
    fn show_all(&self) -> Option<show_all::AllCost> {
        None
    }

    /// The settings key for this document's Fill/Fit choice ("pdf", "pptx", "tiff", "image"),
    /// or `None` if it has no such choice and the Preview shows no toggle. It honours
    /// [`Viewport::mode`] only when this is `Some`.
    fn view_key(&self) -> Option<&'static str> {
        None
    }

    /// True if the document runs something of the system's (an audio or video player) that is
    /// stopped when the document is let go. The Viewer lets every document go before it ends,
    /// and gives one like this a time limit, in case stopping it hangs.
    fn stop_before_exit(&self) -> bool {
        false
    }

    /// For a stack of pages: the page at the top of the window in `vp` (the last one whose
    /// top is at or above the window's top). `None` for other documents.
    fn page_at(&self, _vp: &Viewport) -> Option<usize> {
        None
    }

    /// For a stack of pages: the scroll position that puts page `page` at the top of the
    /// window in `vp`'s mode and zoom (its margin showing above it). `None` past the last page.
    fn page_scroll(&self, _vp: &Viewport, _page: usize) -> Option<i32> {
        None
    }

    /// Enter, Left or Right while the Preview has the focus, for audio and video. True when
    /// the document took the key (the window repaints); false lets it scroll as usual.
    fn media_key(&mut self, _key: media::PlayKey) -> bool {
        false
    }

    /// The mouse moved to window point (`x`, `y`) in `vp` with the button still down, after
    /// a [`click`](Self::click) the document took (on a media preview's volume slider). True
    /// when the document took the drag (the window repaints); false lets it select as usual.
    fn drag(&mut self, _vp: &Viewport, _x: i32, _y: i32) -> bool {
        false
    }

    /// A volume set on the document (a media preview's slider or speaker) since the last call,
    /// for the window to save once the mouse button is up. `None` when it hasn't changed.
    fn take_volume(&mut self) -> Option<u8> {
        None
    }

    /// While something changes with no input (an audio file's clock while it plays): the
    /// window paints again after this many milliseconds.
    fn repaint_after(&self) -> Option<u32> {
        None
    }

    /// The user answered question `ask` about loading pictures from other computers, asked
    /// for this document in the Helper's own window. True if it was this document's question
    /// (the window paints again).
    fn servers_answered(&mut self, _ask: u32, _yes: bool) -> bool {
        false
    }

    /// Outline / TOC entries for the resizable sidebar (Markdown headings, DOCX headings, PDF bookmarks).
    fn outline(&self) -> Vec<outline::OutlineItem> {
        Vec::new()
    }

    /// Target scroll Y in the current viewport for an outline item.
    fn outline_scroll(&self, vp: &Viewport, item: &outline::OutlineItem) -> i32 {
        if let Some(page) = item.page {
            if let Some(y) = self.page_scroll(vp, page) {
                return y;
            }
        }
        item.target_y
    }

    /// Index of the currently active outline entry for scroll-spy highlight.
    fn active_outline(&self, vp: &Viewport) -> Option<usize> {
        let items = self.outline();
        if items.is_empty() {
            return None;
        }
        if let Some(cur_page) = self.page_at(vp) {
            let mut active = 0;
            for (i, it) in items.iter().enumerate() {
                if it.page.is_some_and(|p| p <= cur_page) {
                    active = i;
                }
            }
            return Some(active);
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

    /// Hybrid DOCX mode state: `Some(true)` = Word exact print page, `Some(false)` = fast native flow, `None` = not a hybrid DOCX.
    fn docx_exact_mode(&self) -> Option<bool> {
        None
    }

    /// True while background clean Word PDF conversion is in flight (shows thin top progress bar).
    fn docx_upgrading(&self) -> bool {
        false
    }

    /// Toggle hybrid DOCX between Word exact print page and fast flow. Returns true if handled.
    fn toggle_docx_mode(&mut self) -> bool {
        false
    }

    /// Hot-swap a converted PDFium document into a hybrid DOCX viewer. Returns true if accepted.
    fn apply_word_pdf(&mut self, _pdf: Box<dyn Document>) -> bool {
        false
    }

    /// Mark background Word PDF conversion finished/failed so the top progress bar clears.
    fn word_pdf_failed(&mut self) {}

    /// Markdown AI `<think>` filter state: `Some(on)` for Markdown documents, `None` otherwise.
    fn md_filter_ai(&self) -> Option<bool> {
        None
    }

    /// Toggle Markdown AI `<think>` default folding state. Returns true if changed.
    fn set_md_filter_ai(&mut self, _on: bool) -> bool {
        false
    }

    /// Rotate an image 90 degrees clockwise (returns true if supported).
    fn rotate_image_cw(&mut self) -> bool {
        false
    }

    /// Current clockwise 90-degree rotation step (`0..=3`) for rotated images.
    fn image_rotate_steps(&self) -> u8 {
        0
    }

    /// Toggle transparent checkerboard backdrop behind images (returns true if supported).
    fn toggle_image_checker(&mut self) -> bool {
        false
    }

    /// Whether transparent checkerboard backdrop is currently enabled on an image document.
    fn image_checker(&self) -> bool {
        false
    }

    /// True while a container listing (folder or archive) is showing a drilled-in child preview.
    fn in_subview(&self) -> bool {
        false
    }

    /// Breadcrumb trail of opened subview item names (outermost first, e.g. `["docs", "说明.md"]`).
    fn subview_trail(&self) -> Vec<String> {
        Vec::new()
    }

    /// Real on-disk path of the innermost drilled-in item (when opened from a folder), for
    /// Open external, Reveal in Explorer, Copy path, and DOCX Word-PDF matching.
    fn subview_path(&self) -> Option<PathBuf> {
        None
    }

    /// Pops one level of drilled-in subview and returns the saved viewport to restore.
    fn go_back(&mut self) -> Option<Viewport> {
        None
    }

    /// Mouse moved to (`x`, `y`) inside `vp` (`(-1, -1)` when leaving). Returns true if
    /// visual hover state changed and the window should repaint.
    fn hover(&mut self, _vp: &Viewport, _measure: &dyn Measure, _x: i32, _y: i32) -> bool {
        false
    }

    /// Updates visual pressed highlight while left mouse button is held down (`(-1, -1)` clears).
    /// Returns true if visual state changed and the window should repaint.
    fn press_visual(&mut self, _vp: &Viewport, _measure: &dyn Measure, _x: i32, _y: i32) -> bool {
        false
    }

    /// True if a plain left-click at (`x`, `y`) should activate on mouse-up (with press feedback)
    /// rather than firing immediately on mouse-down (e.g. folder/archive rows).
    fn click_on_release_at(&mut self, _vp: &Viewport, _measure: &dyn Measure, _x: i32, _y: i32) -> bool {
        false
    }

    /// Keyboard navigation inside interactive list documents: `-1` = up, `+1` = down, `0` = open/Enter.
    /// Returns `Some(next_vp)` when handled.
    fn list_key(&mut self, _vp: &Viewport, _measure: &dyn Measure, _cmd: i32) -> Option<Viewport> {
        None
    }

    /// Total page count for paged documents (O(1), avoids per-frame binary search).
    fn page_count(&self) -> Option<usize> {
        None
    }

    /// Returns the currently displayed image pixels (BGRA) for clipboard bitmap copy (`Ctrl+C`).
    fn copy_image(&mut self) -> Option<Bitmap> {
        None
    }

    /// Toggles line wrapping (e.g. `Alt+Z` in text/code documents). Returns new wrap state if supported.
    fn toggle_wrap(&mut self) -> Option<bool> {
        None
    }

    /// Encoding label for text documents (e.g. `"UTF-8"`, `"GBK"`, `"UTF-16"`).
    fn encoding_label(&self) -> Option<&'static str> {
        None
    }

    /// Jumps back to breadcrumb `depth` (`0` = root listing, `1` = first nested subview, etc.).
    fn go_back_to(&mut self, _depth: usize) -> Option<Viewport> {
        None
    }

    /// In-document text search (`Ctrl+F`). Returns matching hit positions in document order.
    fn search(&mut self, _query: &str, _vp: &Viewport, _measure: &dyn Measure) -> Vec<SearchHit> {
        Vec::new()
    }

    /// Updates active search query/index highlight inside the document (empty query clears).
    fn set_search_highlight(&mut self, _query: &str, _active: Option<usize>) {}

    /// True if this FileCard offers forcing plain-text preview for an unknown non-empty file.
    fn force_text_available(&self) -> bool {
        false
    }

    /// True if this FileCard offers forcing virtualized Hex binary view.
    fn force_hex_available(&self) -> bool {
        false
    }

    /// Dual-mode HTML document state: `Some(true)` = rendered web view, `Some(false)` = source code.
    fn html_rendered_mode(&self) -> Option<bool> {
        None
    }

    /// Toggle HTML document between rendered web view and syntax-highlighted source.
    fn toggle_html_mode(&mut self) -> bool {
        false
    }

    /// True if this document is an active audio/video media player (for Space-to-pause setting).
    fn is_media(&self) -> bool {
        false
    }

    /// Short document-specific badge appended to topbar meta (e.g. `"3840×2160"`, `"24 帧"`, `"44.1 kHz · 320 kbps"`).
    fn meta_badge(&self) -> Option<String> {
        None
    }

    /// Returns the viewport zoom multiplier that renders this image at true `1:1` native pixels.
    fn actual_size_zoom(&self, _vp: &Viewport) -> Option<f32> {
        None
    }

    /// On-demand EXIF / media technical details for the `I` info popover (`(label, value)` pairs).
    fn exif_info(&mut self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// Toggles search-only row filtering (e.g. showing only matching items in folder/archive listings).
    fn toggle_search_filter(&mut self) -> Option<bool> {
        None
    }

    /// True while listing search-only row filtering is active.
    fn search_filter_active(&self) -> bool {
        false
    }

    /// If this document is waiting on an external converter plugin, returns `(plugin_id, plugin_name)`.
    fn plugin_pending(&self) -> Option<(String, String)> {
        None
    }

    /// Hot-swaps a converted plugin output document into a [`plugin_doc::PluginDoc`].
    fn apply_plugin_output(&mut self, _doc: Box<dyn Document>) -> bool {
        false
    }

    /// Records a plugin conversion failure on a [`plugin_doc::PluginDoc`].
    fn plugin_failed(&mut self, _reason: String) {}

    /// Updates an extension preview card after Helper finishes installing the package.
    fn install_extension_done(&mut self, _ok: bool, _msg: &str) -> bool {
        false
    }

    /// SHA-256 hex digest of an inspected `.qview-ext` / `.qview-theme` package (for pinned IPC install).
    fn extension_sha256(&self) -> Option<&str> {
        None
    }

    /// True if this document supports in-place editing (local Markdown or small plain text/config).
    fn supports_edit(&self) -> bool {
        false
    }

    /// True if the document holds unsaved in-memory edits.
    fn edit_dirty(&self) -> bool {
        false
    }

    /// Resolves the editable block & caret index at document-viewport point `(x, y)`.
    fn edit_hit_at(&mut self, _vp: &Viewport, _measure: &dyn Measure, _x: i32, _y: i32) -> Option<EditTarget> {
        None
    }

    /// Resolves the first visible editable block in `vp` (used by the topbar Edit button / `Ctrl+E`).
    fn edit_first_target(&mut self, _vp: &Viewport, _measure: &dyn Measure) -> Option<EditTarget> {
        None
    }

    /// Applies edited inner text for `span`, recording an undo entry and re-parsing immediately.
    /// Returns true if the document content changed.
    fn apply_edit_span(&mut self, _span: &SourceSpan, _new_inner: &str) -> bool {
        false
    }

    /// Document-level undo (`Ctrl+Z` outside an active inline editor). Returns true if undone.
    fn edit_undo(&mut self) -> bool {
        false
    }

    /// Document-level redo (`Ctrl+Y` / `Ctrl+Shift+Z`). Returns true if redone.
    fn edit_redo(&mut self) -> bool {
        false
    }

    /// Full serialized document bytes (preserving original UTF-8 BOM and CRLF/LF) for atomic disk save.
    fn edit_save_bytes(&self) -> Option<Vec<u8>> {
        None
    }

    /// Clears the dirty flag after Helper confirms atomic save to disk.
    fn mark_edit_saved(&mut self) {}

    /// Discards all unsaved edits and restores the last saved state. Returns true if changed.
    fn discard_edits(&mut self) -> bool {
        false
    }

    /// Renders a crisp high-resolution bitmap of the current page (e.g. PDF 2x) for "Copy page as image".
    fn copy_page_image(&mut self, _vp: &Viewport) -> Option<Bitmap> {
        None
    }

    /// True when pointer at `(x, y)` sits on a draggable grid column border (shows `ResizeEW`).
    fn resize_cursor_at(&mut self, _vp: &Viewport, _x: i32, _y: i32) -> bool {
        false
    }

    /// Handles a document-specific double-click (e.g. grid column divider auto-fit).
    /// Returns true if handled (suppresses default word selection).
    fn double_click_special(&mut self, _vp: &Viewport, _measure: &dyn Measure, _x: i32, _y: i32) -> bool {
        false
    }

    /// Ends any active document-internal pointer drag (e.g. grid column width drag).
    fn release_drag(&mut self) {}

    /// True while a document-internal pointer drag (e.g. grid column width drag) is active.
    fn is_dragging(&self) -> bool {
        false
    }
}

/// Kind of editable block inside a document (determines outer syntax wrapping and Enter behavior).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditBlockKind {
    /// Whole-document plain text / config / code editing.
    WholeText,
    /// Markdown paragraph.
    Paragraph,
    /// Markdown heading (`1..=6`).
    Heading(u8),
    /// Markdown blockquote.
    Quote,
    /// Markdown list item (including optional task list checkbox).
    ListItem { marker: String, task: Option<bool> },
    /// Markdown fenced code block (` ```lang ... ``` `).
    CodeFence { lang: String },
    /// Markdown display math block (`$$ ... $$`).
    MathBlock,
    /// Markdown AI collapsible tag block (`<think>...</think>` or `<UpdateVariable>...</UpdateVariable>`).
    AiBlock,
    /// Markdown pipe-delimited table cell.
    TableCell,
}

/// Exact byte offsets of an editable block inside the original UTF-8 buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceSpan {
    /// Full syntactic span including outer markers (`# `, `` ```lang\n...\n``` ``, etc.).
    pub outer_start: usize,
    pub outer_end: usize,
    /// Editable inner text span (excludes code fences / math delimiters / AI tags / table pipes).
    pub inner_start: usize,
    pub inner_end: usize,
    pub kind: EditBlockKind,
}

/// Resolved target when double-clicking a block or entering inline edit mode.
#[derive(Clone, Debug, PartialEq)]
pub struct EditTarget {
    /// Block bounding box in document-viewport client pixels (already scroll-shifted).
    pub rect: Rect,
    /// Byte span to splice back on commit.
    pub span: SourceSpan,
    /// Editable inner text (normalized to `\n` for editor display).
    pub text: String,
    /// Approximate 0-based UTF-16 code unit caret index at the clicked point.
    pub caret_utf16: usize,
    /// Display font size in device pixels (already DPI + zoom scaled).
    pub font_px: i32,
    /// True for monospace blocks (code fences, math, plain text/code).
    pub mono: bool,
    /// True for bold blocks (headings).
    pub bold: bool,
    /// True for whole-document edit mode (fills the document viewport).
    pub whole_doc: bool,
}

/// One search match inside a document for `Ctrl+F` navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    /// Scroll Y coordinate to bring this match into view.
    pub y: i32,
    /// Optional 0-based page index for paged documents.
    pub page: Option<usize>,
    /// Optional short snippet/label for UI feedback.
    pub label: Option<String>,
}

/// Settings a document needs when it opens. Filled from the settings file by the Viewer.
#[derive(Clone, Debug)]
pub struct OpenContext {
    /// Sheet/grid caps.
    pub max_rows: usize,
    pub max_cols: usize,
    /// pdfium.dll to load; `None` = next to the exe.
    pub pdfium: Option<PathBuf>,
    /// The `[types]` switches. [`open`] and every hand-off by header ([`hand_off`]) honour
    /// them: a switched-off type shows as text or as a File card saying it is off.
    pub types: crate::settings::TypeSet,
    /// Read files of up to [`COPY_LIMIT`] into memory instead of mapping them. Set while the
    /// Preview is pinned: a mapped view stops the user's editor from saving the file in place
    /// (Windows refuses to truncate a file with a mapped section open), and a pinned window is
    /// usually on a file being worked on.
    pub copy_files: bool,
    /// Set by [`map_file`] whenever it maps a file rather than copying it. The shown file
    /// clears it before each open and checks it after pinning.
    pub mapped: Cell<bool>,
    /// Set for documents shown inside another (an email's attachments): a CSV shows at most
    /// this many rows, says so through [`Document::capped`], and stops there. Sheets are
    /// capped by `max_rows`, which the outer document lowers to the same number.
    pub embedded_rows: Option<usize>,
    /// Audio and video start playing as soon as they open; off, a video shows its first
    /// frame and waits for a click.
    pub autoplay: bool,
    /// How loud audio and video play, 0 to 100 (`[media] volume`).
    pub volume: u8,
    /// Work out a program's SHA-256 for its card (`[program] hash`, off by default).
    pub program_hash: bool,
    /// Offer "Look up on VirusTotal" next to that hash (`[program] virustotal`, off by default).
    pub virustotal: bool,
    /// Servers a previewed file's links may reach without asking (`[security]
    /// trusted_servers`); see [`linked`].
    pub trusted_servers: Vec<String>,
    /// How a document reaches outside itself (see [`platform`]): threads, the window and
    /// Windows in the Viewer; in tests [`Host::INLINE`] (every job has answered when `open`
    /// returns) with fakes for Windows where a test needs them.
    pub host: Host,
    /// "Show all" was clicked on this file: the caps that keep a preview fast (a sheet's row
    /// cap, a calendar's first events) give way to much higher ceilings. For that preview only.
    pub show_all: bool,
    /// Markdown: fold `<think>` / `<UpdateVariable>` AI blocks by default.
    pub md_filter_ai: bool,
    /// DOCX: automatically request background clean Word exact print-page conversion.
    pub docx_exact_mode: bool,
    /// Active installed converter plugin routes (populated via Helper handover or local scan).
    pub plugin_routes: Vec<crate::extensions::PluginRoute>,
}

impl Default for OpenContext {
    fn default() -> Self {
        OpenContext {
            max_rows: 5_000,
            max_cols: 60,
            pdfium: None,
            types: crate::settings::TypeSet::default(),
            copy_files: false,
            mapped: Cell::new(false),
            embedded_rows: None,
            autoplay: true,
            volume: 100,
            program_hash: false,
            virustotal: false,
            trusted_servers: Vec::new(),
            host: Host::THREADS,
            show_all: false,
            md_filter_ai: true,
            docx_exact_mode: true,
            plugin_routes: Vec::new(),
        }
    }
}

pub type OpenFn = fn(&Path, &OpenContext) -> Result<Box<dyn Document>, String>;

/// Files larger than this are mapped even while pinned: copying them would cost their whole
/// size in RAM.
pub const COPY_LIMIT: u64 = 32 * 1024 * 1024;

/// The bytes of a file a document reads: mapped, or a copy in the process's own memory.
pub enum FileBytes {
    Mapped(memmap2::Mmap),
    /// A copy, or text made from the file (reformatted JSON). Plain heap memory: memmap2's
    /// anonymous maps on Windows are created executable, which the Viewer's sandbox refuses.
    Owned(Box<[u8]>),
}

impl std::ops::Deref for FileBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            FileBytes::Mapped(m) => m,
            FileBytes::Owned(b) => b,
        }
    }
}

impl AsRef<[u8]> for FileBytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

/// A read-only view of the whole file: mapped, or (with [`OpenContext::copy_files`] on, for
/// files up to [`COPY_LIMIT`]) read into memory that holds nothing open on the file.
pub fn map_file(file: &std::fs::File, ctx: &OpenContext) -> std::io::Result<FileBytes> {
    let len = file.metadata()?.len();
    if ctx.copy_files && len > 0 && len <= COPY_LIMIT {
        let mut copy = vec![0u8; len as usize];
        // By offset: the handle may be a copy of one a contained Viewer was given, whose
        // position every copy shares.
        file_access::read_exact_at(file, &mut copy, 0)?;
        return Ok(FileBytes::Owned(copy.into_boxed_slice()));
    }
    ctx.mapped.set(true);
    // SAFETY: as at every call site before: the file may change under the map; the
    // documents only read it and treat the bytes as untrusted.
    unsafe { memmap2::Mmap::map(file) }.map(FileBytes::Mapped)
}

/// Calls `f` with a file's bytes through a map held only for the call, so nothing is copied
/// into the process's own memory and nothing stays open on the file afterwards. For
/// readers that parse a file once and keep only what they made from it.
pub fn with_file_bytes<T>(path: &Path, f: impl FnOnce(&[u8]) -> T) -> std::io::Result<T> {
    let file = file_access::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(f(&[]));
    }
    // SAFETY: the file may change under the map; callers only read it and treat the bytes
    // as untrusted.
    let map = unsafe { memmap2::Mmap::map(file.file()) }?;
    Ok(f(&map))
}

/// One entry in the registry.
pub struct Format {
    pub name: &'static str,
    /// Lower-case extensions without the dot.
    pub extensions: &'static [&'static str],
    /// True for the format that previews folders.
    pub folders: bool,
    /// Loads the file. An `Err` is shown to the user on a File card.
    pub open: OpenFn,
}

pub fn formats() -> &'static [Format] {
    FORMATS
}

pub fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// The format that would preview `path`, if any.
pub fn format_for(path: &Path) -> Option<&'static Format> {
    if file_access::is_dir(path) {
        return FORMATS.iter().find(|f| f.folders);
    }
    let ext = extension(path);
    if ext.is_empty() {
        return None;
    }
    FORMATS.iter().find(|f| f.extensions.contains(&ext.as_str()))
}

/// Bytes of a file's start read to tell text from anything else.
const SNIFF_BYTES: usize = 8 * 1024;

/// Bytes of a file's start read to recognize binary formats when the name has no claimed extension.
const MAGIC_SNIFF_BYTES: usize = 512;

/// Picks a known binary format from the start of an unclaimed file (archives, PDF, common images).
/// Skips cloud-only files and reads at most [`MAGIC_SNIFF_BYTES`] bytes.
fn sniff_magic_format(path: &Path) -> Option<&'static Format> {
    use std::io::Read;
    let Ok(meta) = file_access::metadata(path) else { return None };
    if !meta.is_file() || meta.len() == 0 || cloud_only(&meta) {
        return None;
    }
    let Ok(file) = file_access::open(path) else { return None };
    let mut head = Vec::with_capacity(MAGIC_SNIFF_BYTES);
    if file.take(MAGIC_SNIFF_BYTES as u64).read_to_end(&mut head).is_err() || head.is_empty() {
        return None;
    }
    let fmt = format_by_magic(&head)?;
    // `archive::open` delegates non-ISO `.img` files here: avoid recursing back into it.
    if std::ptr::eq(fmt, &archive::FORMAT) && has_extension(path, "img") {
        return None;
    }
    Some(fmt)
}

/// Pure magic-header matching for archives, PDF and common images.
fn format_by_magic(b: &[u8]) -> Option<&'static Format> {
    // Archives: ZIP (local header, empty EOCD, spanned), CRX, 7z, RAR, GZip, BZip2, XZ.
    if b.starts_with(b"PK\x03\x04")
        || b.starts_with(b"PK\x05\x06")
        || b.starts_with(b"PK\x07\x08")
        || b.starts_with(b"Cr24")
        || b.starts_with(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C])
        || b.starts_with(b"Rar!\x1A\x07")
        || b.starts_with(&[0x1F, 0x8B])
        || (b.len() >= 4 && b.starts_with(b"BZh") && matches!(b[3], b'1'..=b'9'))
        || b.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0x00])
    {
        return Some(&archive::FORMAT);
    }
    #[cfg(windows)]
    if b.starts_with(b"%PDF-") {
        return Some(&pdf::FORMAT);
    }
    // Common raster images: PNG, JPEG, GIF87a/GIF89a, WebP (RIFF....WEBP), BMP (with zero reserved header bytes).
    let is_webp = b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP";
    let is_bmp = b.len() >= 14 && b.starts_with(b"BM") && b[6..10] == [0, 0, 0, 0];
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        || b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(b"GIF87a")
        || b.starts_with(b"GIF89a")
        || is_webp
        || is_bmp
    {
        return Some(&image::FORMAT);
    }
    None
}

/// True if the start of the file at `path` reads as text. A file that is only in the cloud
/// (OneDrive and the like) is not read, since reading it would download it.
fn sniffs_as_text(path: &Path) -> bool {
    use std::io::Read;
    let Ok(meta) = file_access::metadata(path) else { return false };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    if cloud_only(&meta) {
        return false;
    }
    let Ok(file) = file_access::open(path) else { return false };
    let mut head = Vec::with_capacity(SNIFF_BYTES);
    if file.take(SNIFF_BYTES as u64).read_to_end(&mut head).is_err() {
        return false;
    }
    looks_like_text(&head)
}

/// True if the file is only in the cloud (OneDrive and the like) or offline, so that reading
/// it would download it or wait on a network. Always false off Windows.
pub fn cloud_only(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_OFFLINE, _RECALL_ON_OPEN, _RECALL_ON_DATA_ACCESS.
        meta.file_attributes() & (0x1000 | 0x4_0000 | 0x40_0000) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// True if `b`, the start of a file, is text: a Unicode byte order mark, or no NUL bytes and
/// almost no control characters (UTF-8 or a legacy code page alike).
pub fn looks_like_text(b: &[u8]) -> bool {
    if b.is_empty() {
        return false;
    }
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) || b.starts_with(&[0xFF, 0xFE]) || b.starts_with(&[0xFE, 0xFF]) {
        return true;
    }
    if memchr::memchr(0, b).is_some() {
        return false;
    }
    // Tab, line feed, form feed, carriage return and escape (coloured logs) are text.
    let control = b.iter().filter(|&&c| (c < 0x20 && !matches!(c, 0x09 | 0x0A | 0x0C | 0x0D | 0x1B)) || c == 0x7F).count();
    control * 100 <= b.len()
}

/// The type name settings switch on and off: the format's name, or `other` for files
/// that would get a File card.
pub fn type_of(path: &Path) -> &'static str {
    if file_access::is_dir(path) {
        return "folder";
    }
    format_for(path).map_or("other", |f| f.name)
}

/// True if `path` gets a real preview rather than a File card.
pub fn handles(path: &Path) -> bool {
    format_for(path).is_some()
}

/// A file opened to show inside another document (an email's attachment) by [`open_embedded`].
pub enum Embedded {
    /// A picture, and its size to fit its box to.
    Picture { doc: Box<dyn Document>, size: Size },
    /// A workbook of more than one sheet: the first sheet's document, and the book to open the
    /// others from when they are wanted, one document each.
    Workbook { book: sheet::Book, first: Box<dyn Document> },
    Document(Box<dyn Document>),
}

/// Opens `path` to show inside another document, which stacks what comes back: each sheet
/// of a workbook under its own name, a picture fitted to the width. Grids and text stop at
/// [`OpenContext::embedded_rows`] and say so through [`Document::capped`]. `Err` says why the
/// file can't be shown (no preview for its type, or it failed to open).
pub fn open_embedded(path: &Path, ctx: &OpenContext) -> Result<Embedded, String> {
    let format = embeddable(path)?;
    match ctx.types.shown(format.name) {
        Shown::Preview => {}
        Shown::Text => return text::open_text(path, ctx).map(|d| Embedded::Document(Box::new(d))),
        Shown::Off => return Err(switched_off(format.name)),
    }
    if [image::FORMAT.name, raw::FORMAT.name, psd::FORMAT.name, svg::FORMAT.name].contains(&format.name) {
        // The header may pick another picture type's reader (a Photoshop file named .png).
        let picture = picture_decoding::PictureFile::new(path, ctx.host.platform);
        let read_as = picture.reader().type_name();
        match ctx.types.shown(read_as) {
            Shown::Preview => {}
            Shown::Text => return text::open_text(path, ctx).map(|d| Embedded::Document(Box::new(d))),
            Shown::Off => return Err(switched_off(read_as)),
        }
        let src = picture.open(ctx)?;
        let size = src.size();
        return Ok(Embedded::Picture { doc: image::document_on_paper(src), size });
    }
    if format.name == sheet::FORMAT.name {
        let (book, first) = sheet::open_book(path, ctx)?;
        return Ok(if book.names().len() > 1 { Embedded::Workbook { book, first } } else { Embedded::Document(first) });
    }
    (format.open)(path, ctx).map(Embedded::Document)
}

/// The format [`open_embedded`] would open a file named `name` with, or why there is none
/// (asked before the file is written out of its container).
pub fn embeddable(name: &Path) -> Result<&'static Format, String> {
    let ext = extension(name);
    // Audio and video are not played inside another document: they get a card there.
    let media = |f: &Format| f.name == media::AUDIO.name || f.name == media::VIDEO.name;
    FORMATS.iter().find(|f| !f.folders && !media(f) && !ext.is_empty() && f.extensions.contains(&ext.as_str())).ok_or_else(|| {
        match name.extension() {
            Some(e) => format!("No preview for .{} files", e.to_string_lossy()),
            None => "No preview for this file type".to_string(),
        }
    })
}

/// Opens `path` with its format. Never fails: anything that cannot be previewed (unknown
/// type, missing, locked, corrupt) comes back as a File card saying why.
///
/// A type no format claims (or a file with no extension: README, Makefile, .bashrc) is
/// shown as text when the `text` switch is on and its start looks like text. Only
/// this, in the Viewer, reads the file to decide: [`format_for`] and [`type_of`], which the
/// Helper asks, go by the name alone.
pub fn open(path: &Path, ctx: &OpenContext) -> Box<dyn Document> {
    if REFUSE_FILES.load(std::sync::atomic::Ordering::Relaxed) {
        return file_card::not_on_disk(path, SANDBOX_FAILED);
    }
    if !file_access::is_dir(path) && ext_pack::is_ext_pack_path(path) {
        return ext_pack::open(path, ctx).unwrap_or_else(|reason| file_card::open(path, Some(&reason)));
    }
    match format_for(path) {
        Some(f) => {
            if f.name == text::FORMAT.name && html_doc::is_html_path(path) && ctx.types.shown(f.name) == Shown::Preview {
                return html_doc::open(path, ctx).unwrap_or_else(|reason| file_card::open(path, Some(&reason)));
            }
            hand_off(f, path, ctx).unwrap_or_else(|reason| file_card::open(path, Some(&reason)))
        }
        None => unclaimed(path, ctx),
    }
}

/// Forces opening `path` as plain text (used by the FileCard "按纯文本查看" button).
pub fn open_as_text(path: &Path, ctx: &OpenContext) -> Box<dyn Document> {
    if REFUSE_FILES.load(std::sync::atomic::Ordering::Relaxed) {
        return file_card::not_on_disk(path, SANDBOX_FAILED);
    }
    match text::open_text(path, ctx) {
        Ok(doc) => Box::new(doc),
        Err(reason) => file_card::open(path, Some(&reason)),
    }
}

/// Forces opening `path` in the virtualized 3-column Hex + ASCII binary inspector.
pub fn open_as_hex(path: &Path, ctx: &OpenContext) -> Box<dyn Document> {
    if REFUSE_FILES.load(std::sync::atomic::Ordering::Relaxed) {
        return file_card::not_on_disk(path, SANDBOX_FAILED);
    }
    match hex::open(path, ctx) {
        Ok(doc) => doc,
        Err(reason) => file_card::open(path, Some(&reason)),
    }
}

/// Set once the sandbox was asked for and couldn't be put in place: every file this process
/// would open gets a card saying so instead, and none is read.
static REFUSE_FILES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the card says when [`refuse_files`] is on.
pub const SANDBOX_FAILED: &str =
    "Not previewed: qlite's sandbox couldn't start. To preview without it, untick \"Lock each Preview down\" in Settings, Advanced";

/// From now on, [`open`] shows a card instead of opening any file: the sandbox the settings
/// ask for couldn't be put in place, and a file is never read without it.
pub fn refuse_files() {
    REFUSE_FILES.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Opens `path` with `format` if its `[types]` switch is on. Switched off, the file shows as
/// plain text if that is what off means for the type (Markdown, SVG), else as a File card
/// saying the type is off. [`open`] goes through this, and so must a format that finds from
/// a file's bytes that another format should read it (a `.ts` file that is video): the
/// Helper only checked the switch of the type the name says.
pub fn hand_off(format: &Format, path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    switched(format.name, path, ctx).unwrap_or_else(|| (format.open)(path, ctx))
}

/// What `path` shows if type `name`'s switch is off (plain text, or a File card saying the
/// type is off); `None` while it is on. For a format that finds another type's reader by the
/// file's bytes and opens it itself (a Photoshop file named .png).
pub fn switched(name: &str, path: &Path, ctx: &OpenContext) -> Option<Result<Box<dyn Document>, String>> {
    match ctx.types.shown(name) {
        Shown::Preview => None,
        Shown::Text => Some(text::open_text(path, ctx).map(|d| Box::new(d) as Box<dyn Document>)),
        Shown::Off => Some(Ok(file_card::open(path, Some(&switched_off(name))))),
    }
}

/// What a File card says about a file whose type `name` is switched off.
pub fn switched_off(name: &str) -> String {
    match crate::settings::switch(name) {
        Some(t) => format!("{} previews are off in Settings", t.label),
        None => "Previews of this type are off in Settings".to_string(),
    }
}

fn plugin_route_for<'a>(path: &Path, ctx: &'a OpenContext) -> Option<&'a crate::extensions::PluginRoute> {
    if ctx.plugin_routes.is_empty() {
        return None;
    }
    let ext = extension(path);
    if ext.is_empty() {
        return None;
    }
    ctx.plugin_routes.iter().find(|r| r.ext.eq_ignore_ascii_case(&ext))
}

/// What [`open`] shows for a file no format claims: a matching installed converter plugin
/// route first, else a known binary format by its header, else text if its start looks like
/// text, else the File card. Also for a file whose extension a format shares with unrelated
/// files (`.db`, `.img`) when its first bytes aren't that format's.
pub(crate) fn unclaimed(path: &Path, ctx: &OpenContext) -> Box<dyn Document> {
    if let Some(route) = plugin_route_for(path, ctx) {
        if file_access::metadata(path).is_ok_and(|m| m.is_file()) {
            return plugin_doc::PluginDoc::open(path, route, ctx);
        }
    }
    if let Some(format) = sniff_magic_format(path) {
        return hand_off(format, path, ctx).unwrap_or_else(|reason| file_card::open(path, Some(&reason)));
    }
    if ctx.types.is_on("text") && sniffs_as_text(path) {
        (text::FORMAT.open)(path, ctx).unwrap_or_else(|reason| file_card::open(path, Some(&reason)))
    } else {
        file_card::open(path, None)
    }
}

/// Turns an already-opened read-only converted output [`std::fs::File`] handle (duplicated
/// from the Helper's DecoderBroker, AppContainer-safe) into a native QView [`Document`].
/// Supports every [`crate::extensions::PluginOutputKind`] including `Pdf`.
pub fn open_plugin_output_file(
    file: std::fs::File,
    kind: crate::extensions::PluginOutputKind,
    source_path: &Path,
    ctx: &OpenContext,
) -> Result<Box<dyn Document>, String> {
    let len = file.metadata().map_err(|e| format!("无法读取插件输出文件：{e}"))?.len();
    if len > crate::extensions::MAX_PLUGIN_OUTPUT_BYTES as u64 {
        return Err("插件输出超过 32 MB 体积上限".to_string());
    }
    if kind == crate::extensions::PluginOutputKind::Pdf {
        if len == 0 {
            return Err("插件输出的 PDF 为空".to_string());
        }
        #[cfg(windows)]
        {
            return pdf::open_from_file(file, ctx);
        }
        #[cfg(not(windows))]
        {
            let _ = (file, ctx);
            return Err("PDF 预览仅支持 Windows".to_string());
        }
    }
    let mut bytes = vec![0u8; len as usize];
    if len > 0 {
        file_access::read_exact_at(&file, &mut bytes, 0)
            .map_err(|e| format!("读取插件输出内容失败：{e}"))?;
    }
    open_plugin_output(bytes, kind, source_path, ctx)
}

/// Turns converted plugin output bytes directly into a native QView [`Document`] without
/// touching disk (AppContainer-safe). For [`crate::extensions::PluginOutputKind::Pdf`], call
/// [`open_plugin_output_file`] with the duplicated read-only broker handle.
pub fn open_plugin_output(
    bytes: Vec<u8>,
    kind: crate::extensions::PluginOutputKind,
    source_path: &Path,
    ctx: &OpenContext,
) -> Result<Box<dyn Document>, String> {
    use crate::extensions::{PluginOutputKind, MAX_PLUGIN_OUTPUT_BYTES};
    use std::sync::Arc;

    if bytes.len() > MAX_PLUGIN_OUTPUT_BYTES {
        return Err("插件输出超过 32 MB 体积上限".to_string());
    }

    match kind {
        PluginOutputKind::Markdown => {
            if bytes.len() as u64 > markdown::MAX_BYTES {
                return Ok(Box::new(text::from_bytes(Some(FileBytes::Owned(bytes.into_boxed_slice())), "md")));
            }
            let raw = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
            let md_text = String::from_utf8_lossy(raw).into_owned();
            let links = Arc::new(linked::Check::for_file(
                source_path,
                linked::Trusted { servers: ctx.trusted_servers.clone(), this_file: Vec::new() },
            ));
            let pal = theme::palette();
            let budget = if ctx.show_all { flow::Budget::for_all(true) } else { flow::Budget::new(2_500_000) };
            let flowed = markdown::parse_with_budget(&md_text, &links, &pal, ctx.md_filter_ai, budget, ctx.show_all);
            let doc = flow::FlowDocument::plain(
                "markdown",
                flowed,
                pal,
                PluginMdSource { text: md_text, links, md_filter_ai: ctx.md_filter_ai, show_all: ctx.show_all },
                reparse_plugin_md,
                ctx.host,
            )
            .with_reading_layout(Some(720), 175)
            .with_md_filter_ai(ctx.md_filter_ai);
            Ok(Box::new(doc))
        }
        PluginOutputKind::Html => {
            if bytes.len() as u64 > html_doc::MAX_BYTES {
                return Ok(Box::new(text::from_bytes(Some(FileBytes::Owned(bytes.into_boxed_slice())), "html")));
            }
            let html_text = decode_plugin_html_bytes(&bytes);
            let links = Arc::new(linked::Check::for_file(
                source_path,
                linked::Trusted { servers: ctx.trusted_servers.clone(), this_file: Vec::new() },
            ));
            let pal = theme::palette();
            let (flowed, data_pictures) = parse_plugin_html(&html_text, &links, &pal, ctx.show_all);
            let doc = flow::FlowDocument::plain(
                "html",
                flowed,
                pal,
                PluginHtmlSource { text: html_text, links, data_pictures, show_all: ctx.show_all },
                reparse_plugin_html,
                ctx.host,
            )
            .with_reading_layout(Some(820), 165);
            Ok(Box::new(doc))
        }
        PluginOutputKind::Text => {
            let map = if bytes.is_empty() { None } else { Some(FileBytes::Owned(bytes.into_boxed_slice())) };
            Ok(Box::new(text::from_bytes(map, "txt")))
        }
        PluginOutputKind::Image => {
            if bytes.is_empty() {
                return Err("插件输出的图片为空".to_string());
            }
            if looks_like_svg(&bytes) {
                let s = svg::Svg::from_bytes(&bytes, None)?;
                return image::open_picture(source_path, Box::new(s));
            }
            if webp::is_webp(&bytes) {
                let (w, h) = codec::picture::size(&bytes)
                    .ok_or_else(|| "无法解析插件输出的 WebP 图片尺寸".to_string())?;
                let src = InMemoryWebpSource { bytes, size: Size { width: w, height: h } };
                return image::open_picture(source_path, Box::new(src));
            }
            let ext_hint = if bytes.starts_with(b"\x89PNG") {
                "png"
            } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
                "jpg"
            } else if bytes.starts_with(b"GIF8") {
                "gif"
            } else if bytes.starts_with(b"BM") {
                "bmp"
            } else {
                "png"
            };
            let virtual_path = source_path.with_extension(ext_hint);
            let src = (ctx.host.platform.open_image_bytes)(&virtual_path, FileBytes::Owned(bytes.into_boxed_slice()))?;
            image::open_picture(source_path, src)
        }
        PluginOutputKind::Pdf => {
            let _ = (bytes, source_path, ctx);
            Err("PDF 插件输出需通过文件句柄 open_plugin_output_file 加载".to_string())
        }
    }
}

struct PluginMdSource {
    text: String,
    links: std::sync::Arc<linked::Check>,
    md_filter_ai: bool,
    show_all: bool,
}

impl flow::PictureSource for PluginMdSource {
    fn load(&mut self, key: &str) -> Option<Vec<u8>> {
        markdown::read_picture(&self.links, Path::new(key))
    }
}

fn reparse_plugin_md(src: &PluginMdSource, pal: &theme::Palette) -> Option<flow::Flowed> {
    let budget = if src.show_all { flow::Budget::for_all(true) } else { flow::Budget::new(2_500_000) };
    Some(markdown::parse_with_budget(&src.text, &src.links, pal, src.md_filter_ai, budget, src.show_all))
}

struct PluginHtmlSource {
    text: String,
    links: std::sync::Arc<linked::Check>,
    data_pictures: Vec<Vec<u8>>,
    show_all: bool,
}

impl flow::PictureSource for PluginHtmlSource {
    fn load(&mut self, key: &str) -> Option<Vec<u8>> {
        if let Some(i) = key.strip_prefix("data:").and_then(|n| n.parse::<usize>().ok()) {
            return self.data_pictures.get(i).cloned();
        }
        self.links.read_picture(Path::new(key), 16 << 20)
    }
}

fn decode_plugin_html_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]));
        return char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units = rest.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]]));
        return char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => (locale::get().ansi_decode)(bytes),
    }
}

fn parse_plugin_html(
    source: &str,
    links: &std::sync::Arc<linked::Check>,
    pal: &theme::Palette,
    show_all: bool,
) -> (flow::Flowed, Vec<Vec<u8>>) {
    use std::io::Read;
    let budget = if show_all { flow::Budget::for_all(true) } else { flow::Budget::new(2_500_000) };
    let mut size_of = |key: &str| {
        let mut head = Vec::new();
        links.open_picture(Path::new(key)).ok()?.take(codec::picture::HEAD as u64).read_to_end(&mut head).ok()?;
        codec::picture::size(&head)
    };
    let mut local = |src: &str| match links.resolve(src) {
        linked::Target::Open(path) => Some(path.to_string_lossy().into_owned()),
        linked::Target::Skipped(_) | linked::Target::Never => None,
    };
    let parsed = mail::html::page_blocks_in(source, budget, pal, &mut size_of, &mut local);
    let used = parsed.budget.used();
    let mut flowed = parsed.budget.finish_in(parsed.blocks, pal);
    if flowed.capped && !show_all {
        let more = source.chars().count().saturating_sub(used) as u64;
        flowed.offer = Some(flow::budget::cost(used, Some(more), flow::budget::CHAR_BYTES));
    }
    (flowed, parsed.data_pictures)
}

fn reparse_plugin_html(src: &PluginHtmlSource, pal: &theme::Palette) -> Option<flow::Flowed> {
    Some(parse_plugin_html(&src.text, &src.links, pal, src.show_all).0)
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let s = String::from_utf8_lossy(&head[..head.len().min(512)]);
    let t = s.trim_start();
    t.starts_with("<svg")
        || t.starts_with("<SVG")
        || (t.starts_with("<?xml") && t.to_ascii_lowercase().contains("<svg"))
}

struct InMemoryWebpSource {
    bytes: Vec<u8>,
    size: Size,
}

impl image::Source for InMemoryWebpSource {
    fn size(&self) -> Size {
        self.size
    }

    fn decode(&mut self, max: Size, bg: Color) -> Result<Bitmap, String> {
        webp::decode_bytes(&self.bytes, max, bg)
    }
}

/// True if `path`'s extension is `ext` (case ignored).
pub(crate) fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

#[cfg(test)]
mod magic_tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "qlite-doc-magic-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn dot_zip_without_stem_opens_as_zip_and_lists_entries() {
        let dir = TempDir::new("dotzip");
        let p = dir.0.join(".zip");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        z.start_file("inner/hello.txt", opts).unwrap();
        z.write_all(b"hello from dotzip").unwrap();
        z.start_file("readme.md", opts).unwrap();
        z.write_all(b"# dotzip").unwrap();
        z.finish().unwrap();

        // Keep `extension()` unchanged for leading-dot names like `.bashrc` / `.zip`.
        assert_eq!(extension(&p), "");

        let ctx = OpenContext { host: Host::INLINE, ..OpenContext::default() };
        let mut doc = open(&p, &ctx);
        assert_eq!(doc.kind(), "zip");
        let frame = doc.view(&Viewport::new(800, 600), &FixedMeasure);
        let texts = frame.texts();
        assert!(texts.contains(&"hello.txt"), "zip entry missing: {texts:?}");
        assert!(texts.contains(&"readme.md"), "zip entry missing: {texts:?}");
    }

    #[test]
    fn format_by_magic_detects_archives_pdf_and_images_without_false_text_hits() {
        assert_eq!(format_by_magic(b"PK\x03\x04rest").map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(b"PK\x05\x06rest").map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(b"PK\x07\x08rest").map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(b"Cr24\x03\x00\x00\x00").map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]).map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(b"Rar!\x1A\x07\x01\x00").map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(&[0x1F, 0x8B, 0x08]).map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(b"BZh91AY&SY").map(|f| f.name), Some("zip"));
        assert_eq!(format_by_magic(&[0xFD, b'7', b'z', b'X', b'Z', 0x00]).map(|f| f.name), Some("zip"));
        #[cfg(windows)]
        assert_eq!(format_by_magic(b"%PDF-1.7\n").map(|f| f.name), Some("pdf"));
        assert_eq!(format_by_magic(b"\x89PNG\r\n\x1A\n\x00").map(|f| f.name), Some("image"));
        assert_eq!(format_by_magic(&[0xFF, 0xD8, 0xFF, 0xE0]).map(|f| f.name), Some("image"));
        assert_eq!(format_by_magic(b"GIF87a").map(|f| f.name), Some("image"));
        assert_eq!(format_by_magic(b"GIF89a").map(|f| f.name), Some("image"));
        assert_eq!(format_by_magic(b"RIFF\x12\x00\x00\x00WEBP").map(|f| f.name), Some("image"));
        assert_eq!(format_by_magic(b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00").map(|f| f.name), Some("image"));
        // Plain text starting with "BM" or "BZh " must not be misidentified.
        assert!(format_by_magic(b"BM25 scoring notes\n").is_none());
        assert!(format_by_magic(b"BZh text line\n").is_none());
        assert!(format_by_magic(b"export PATH=$PATH\n").is_none());
    }

    #[test]
    fn non_iso_img_with_zip_magic_does_not_recurse() {
        let dir = TempDir::new("img-zip");
        let p = dir.0.join("fake.img");
        std::fs::write(&p, b"PK\x03\x04not an iso").unwrap();
        let doc = open(&p, &OpenContext::default());
        assert_eq!(doc.kind(), "file-card");
    }

    #[test]
    fn ext_pack_and_plugin_routes_dispatch_cleanly() {
        use crate::documents::platform::{Platform, PORTABLE};
        use crate::extensions::{PluginOutputKind, PluginRoute};

        let dir = TempDir::new("ext-plugin");
        let theme_path = dir.0.join("nord.qview-theme");
        std::fs::write(
            &theme_path,
            r##"
id = "nord-frost"
name = "北欧冷雾"
version = "1.0.0"
author = "QView"
kind = "theme"

[colors]
dark = true
win_bg = "#2E3440"
bar_bg = "#272C36"
content_bg = "#2E3440"
text = "#ECEFF4"
accent = "#88C0D0"
border = "#3B4252"
"##,
        )
        .unwrap();

        let doc = open(&theme_path, &OpenContext { host: Host::INLINE, ..OpenContext::default() });
        assert_eq!(doc.kind(), "ext-pack");

        // A ZIP-backed .xmind file claimed by an installed plugin must route to PluginDoc, not generic ZIP.
        let xmind_path = dir.0.join("map.xmind");
        std::fs::write(&xmind_path, b"PK\x03\x04fake-xmind").unwrap();
        fn always_ok(_: &str, _: &Path) -> bool {
            true
        }
        static PLUGIN_OK: Platform = Platform { request_plugin_convert: always_ok, ..PORTABLE };
        const PLUGIN_HOST: Host = Host { platform: &PLUGIN_OK, ..Host::INLINE };
        let ctx = OpenContext {
            host: PLUGIN_HOST,
            plugin_routes: vec![PluginRoute {
                ext: "xmind".into(),
                plugin_id: "xmind-outline".into(),
                plugin_name: "XMind".into(),
            }],
            ..OpenContext::default()
        };
        let pdoc = open(&xmind_path, &ctx);
        assert_eq!(pdoc.kind(), "plugin-loading");
        assert_eq!(pdoc.plugin_pending(), Some(("xmind-outline".into(), "XMind".into())));

        // open_plugin_output covers Markdown, HTML, Text, and SVG images purely in memory.
        let md_doc = open_plugin_output("# 标题\n正文".as_bytes().to_vec(), PluginOutputKind::Markdown, &xmind_path, &ctx).unwrap();
        assert_eq!(md_doc.kind(), "markdown");
        let html_doc = open_plugin_output("<h1>页面</h1><p>内容</p>".as_bytes().to_vec(), PluginOutputKind::Html, &xmind_path, &ctx).unwrap();
        assert_eq!(html_doc.kind(), "html");
        let txt_doc = open_plugin_output(b"plain output\n".to_vec(), PluginOutputKind::Text, &xmind_path, &ctx).unwrap();
        assert_eq!(txt_doc.kind(), "text");
        let svg_doc = open_plugin_output(
            b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'><rect width='40' height='40' fill='red'/></svg>".to_vec(),
            PluginOutputKind::Image,
            &xmind_path,
            &ctx,
        )
        .unwrap();
        assert_eq!(svg_doc.kind(), "image");

        // open_plugin_output_file reads directly from an open File handle.
        let out_md = dir.0.join("converted.md");
        std::fs::write(&out_md, "# From Handle\n").unwrap();
        let file = std::fs::File::open(&out_md).unwrap();
        let hdoc = open_plugin_output_file(file, PluginOutputKind::Markdown, &xmind_path, &ctx).unwrap();
        assert_eq!(hdoc.kind(), "markdown");
    }
}
