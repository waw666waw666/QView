//! Folders: a [`listing`] of the folder's contents (name, size, date). `open` only opens the
//! directory; the listing reads its first entries when first viewed and counts the rest on a
//! thread, so a network folder with 100,000 files neither stalls the Preview nor fills its
//! memory.

use std::{path::Path, sync::Arc};

use super::{
    listing::{self, Cost, Whole},
    Document, Format, OpenContext,
};

pub use super::listing::{Entry, CAP};

pub const EXTENSIONS: &[&str] = &[];

pub const FORMAT: Format = Format { name: "folder", extensions: EXTENSIONS, folders: true, open };

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let entries = list(path)?;
    let p = path.to_path_buf();
    let again: listing::Again = Arc::new(move || list(&p));
    Ok(listing::new_folder(path.to_path_buf(), entries, "此文件夹为空", ctx, Some(again)))
}

/// The folder's entries, in the order the directory gives them.
fn list(path: &Path) -> Result<Box<dyn listing::Entries>, String> {
    let entries = super::file_access::list_folder(path).map_err(|e| format!("无法读取此文件夹：{e}"))?;
    Ok(Box::new(Whole(entries.map(|e| Entry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.modified, local: None }))))
}

/// A folder listing of `entries`, in the order the directory gives them (no "Show all").
pub fn from_entries(entries: impl Iterator<Item = Entry> + Send + 'static, ctx: &OpenContext) -> Box<dyn Document> {
    listing::new(Whole(entries), Cost::Cheap, "folder", "此文件夹为空", ctx)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::documents::{self, Document, FixedMeasure, Host, Item, OpenContext, Viewport};

    const BACK: &str = "\u{2039}  返回列表";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "qlite-folder-click-{tag}-{}-{}",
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

    fn spot(doc: &mut Box<dyn Document>, vp: &Viewport, label: &str) -> (i32, i32) {
        let f = doc.view(vp, &FixedMeasure);
        f.items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == label => Some((rect.x + 2, rect.y + rect.h / 2)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label:?} not found in {:?}", f.texts()))
    }

    #[test]
    fn clicking_files_and_subfolders_drills_in_and_back_without_deleting_files() {
        let dir = TempDir::new("drill");
        let txt = dir.0.join("数据清单.txt");
        let md = dir.0.join("说明.md");
        let sub = dir.0.join("子目录");
        let deep = sub.join("deep.txt");
        std::fs::write(&txt, "alpha\nbeta\n").unwrap();
        std::fs::write(&md, "# Heading\n\nBody text\n").unwrap();
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(&deep, "deep content\n").unwrap();

        let ctx = OpenContext { host: Host::INLINE, ..OpenContext::default() };
        let vp = Viewport::new(800, 600);
        let mut doc = documents::open(&dir.0, &ctx);
        assert_eq!(doc.kind(), "folder");

        // File rows are clickable.
        let (tx, ty) = spot(&mut doc, &vp, "数据清单.txt");
        assert!(doc.clickable_at(&vp, &FixedMeasure, tx, ty));

        // Click text file -> previews in place, Back returns to folder, disk file untouched.
        assert!(doc.click(&vp, &FixedMeasure, tx, ty).is_some());
        assert_eq!(doc.kind(), "text");
        let (bx, by) = spot(&mut doc, &vp, BACK);
        assert!(doc.clickable_at(&vp, &FixedMeasure, bx, by));
        assert!(doc.click(&vp, &FixedMeasure, bx, by).is_some());
        assert_eq!(doc.kind(), "folder");
        assert!(txt.exists(), "original text file must never be deleted on Back");

        // Click markdown file -> switches to markdown, Back returns to folder.
        let (mx, my) = spot(&mut doc, &vp, "说明.md");
        assert!(doc.click(&vp, &FixedMeasure, mx, my).is_some());
        assert_eq!(doc.kind(), "markdown");
        let (bx, by) = spot(&mut doc, &vp, BACK);
        assert!(doc.click(&vp, &FixedMeasure, bx, by).is_some());
        assert_eq!(doc.kind(), "folder");
        assert!(md.exists(), "original markdown file must never be deleted on Back");

        // Click subfolder -> drills into subfolder, then into deep file, and Back steps up one level at a time.
        let (sx, sy) = spot(&mut doc, &vp, "子目录");
        assert!(doc.click(&vp, &FixedMeasure, sx, sy).is_some());
        assert_eq!(doc.kind(), "folder");
        assert!(doc.in_subview());
        assert_eq!(doc.subview_trail(), vec!["子目录"]);
        assert_eq!(doc.subview_path(), Some(sub.clone()));
        let (dx, dy) = spot(&mut doc, &vp, "deep.txt");
        assert!(doc.clickable_at(&vp, &FixedMeasure, dx, dy));
        assert!(doc.click(&vp, &FixedMeasure, dx, dy).is_some());
        assert_eq!(doc.kind(), "text");
        assert_eq!(doc.subview_trail(), vec!["子目录", "deep.txt"]);
        assert_eq!(doc.subview_path(), Some(deep.clone()));

        // First Back returns to subfolder (not all the way to root).
        let (bx, by) = spot(&mut doc, &vp, BACK);
        assert!(doc.click(&vp, &FixedMeasure, bx, by).is_some());
        assert_eq!(doc.kind(), "folder");
        assert_eq!(doc.subview_trail(), vec!["子目录"]);
        assert_eq!(doc.subview_path(), Some(sub.clone()));
        assert!(doc.view(&vp, &FixedMeasure).texts().contains(&"deep.txt"));

        // Second Back returns to root folder.
        let (bx, by) = spot(&mut doc, &vp, BACK);
        assert!(doc.click(&vp, &FixedMeasure, bx, by).is_some());
        assert_eq!(doc.kind(), "folder");
        assert!(!doc.in_subview());
        assert!(doc.subview_trail().is_empty());
        assert_eq!(doc.subview_path(), None);
        assert!(doc.view(&vp, &FixedMeasure).texts().contains(&"数据清单.txt"));

        // Modern chrome mode: suppresses inline Back button, clicks at top don't intercept, go_back() pops one level.
        let (sx, sy) = spot(&mut doc, &vp, "子目录");
        assert!(doc.click(&vp, &FixedMeasure, sx, sy).is_some());
        let (dx, dy) = spot(&mut doc, &vp, "deep.txt");
        assert!(doc.click(&vp, &FixedMeasure, dx, dy).is_some());
        super::listing::set_show_back_button(false);
        let f = doc.view(&vp, &FixedMeasure);
        assert!(!f.texts().contains(&BACK), "no inline Back pill when modern topbar owns navigation");
        assert!(!doc.clickable_at(&vp, &FixedMeasure, vp.width / 2, 16));
        assert!(doc.click(&vp, &FixedMeasure, vp.width / 2, 16).is_none());
        assert!(doc.go_back().is_some());
        assert_eq!(doc.subview_trail(), vec!["子目录"]);
        assert!(doc.go_back().is_some());
        assert!(!doc.in_subview());
        assert!(doc.go_back().is_none());
        super::listing::set_show_back_button(true);

        // Dropping the document never removes any real disk files.
        drop(doc);
        assert!(txt.exists() && md.exists() && sub.exists() && deep.exists());
    }

    #[test]
    fn breadcrumb_jump_flat_alignment_and_listing_search() {
        let dir = TempDir::new("folder-u10-u12");
        let flat_a = dir.0.join("alpha.txt");
        let flat_b = dir.0.join("Report_2026.txt");
        std::fs::write(&flat_a, "a").unwrap();
        std::fs::write(&flat_b, "b").unwrap();

        let ctx = OpenContext { host: Host::INLINE, ..OpenContext::default() };
        let vp = Viewport::new(800, 600);

        // Flat folder (no subdirs): file icon aligns flush with "名称" header (arrow_w == 0).
        let mut flat_doc = documents::open(&dir.0, &ctx);
        let f = flat_doc.view(&vp, &FixedMeasure);
        let header_x = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "名称" => Some(rect.x),
                _ => None,
            })
            .expect("header");
        let alpha_x = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "alpha.txt" => Some(rect.x),
                _ => None,
            })
            .expect("alpha");
        // icon_w (18) + icon_gap (8) = 26 without any 16px empty arrow gutter.
        assert_eq!(alpha_x - header_x, 26, "flat folder icons must sit flush with header");

        // Case-insensitive Ctrl+F search matches Report_2026.txt and highlights it.
        let hits = flat_doc.search("report", &vp, &FixedMeasure);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].label.as_deref(), Some("Report_2026.txt"));
        flat_doc.set_search_highlight("report", Some(0));
        let fh = flat_doc.view(&vp, &FixedMeasure);
        assert!(fh.items.iter().any(|i| matches!(i, Item::Shape { rect, .. } if rect.w > 200)));

        // Nested breadcrumb go_back_to(depth): depth 2 -> depth 1 -> depth 0.
        let sub1 = dir.0.join("level1");
        let sub2 = sub1.join("level2");
        std::fs::create_dir_all(&sub2).unwrap();
        std::fs::write(sub2.join("leaf.txt"), "leaf").unwrap();
        let mut doc = documents::open(&dir.0, &ctx);
        let (x, y) = spot(&mut doc, &vp, "level1");
        assert!(doc.click(&vp, &FixedMeasure, x, y).is_some());
        let (x, y) = spot(&mut doc, &vp, "level2");
        assert!(doc.click(&vp, &FixedMeasure, x, y).is_some());
        let (x, y) = spot(&mut doc, &vp, "leaf.txt");
        assert!(doc.click(&vp, &FixedMeasure, x, y).is_some());
        assert_eq!(doc.subview_trail(), vec!["level1", "level2", "leaf.txt"]);

        assert!(doc.go_back_to(3).is_none());
        assert!(doc.go_back_to(1).is_some());
        assert_eq!(doc.subview_trail(), vec!["level1"]);
        assert!(doc.go_back_to(0).is_some());
        assert!(!doc.in_subview());
        assert!(doc.go_back_to(0).is_none());
    }
}
