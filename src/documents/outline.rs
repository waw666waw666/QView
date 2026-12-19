//! Unified document outline entry shared by Markdown headings, DOCX headings, and PDF bookmarks.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineItem {
    /// Heading depth (1 = H1 / top-level bookmark, 2 = H2, 3 = H3...).
    pub level: u8,
    /// Display title shown in the resizable outline sidebar.
    pub title: String,
    /// Content Y offset in logical pixels (for flowing documents like Markdown/DOCX flow).
    pub target_y: i32,
    /// Optional 0-based page index (for paged documents like PDF / DOCX exact print page).
    pub page: Option<usize>,
}
