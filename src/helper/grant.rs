//! The grant rule for a Viewer in an AppContainer: which file the Helper may open for it
//! (`handover::FILE_REQUEST`), and which of its given files the Viewer names as the anchor.
//!
//! Such a Viewer opens nothing of the user's by name. It names an *anchor*, a handle it was
//! given, and the Helper reads where that file really is from the handle; this module then
//! says what the request may reach from there. Pure: the Helper's broker (`win/container.rs`)
//! reads the anchor's path, opens what is granted and shows the one question, and the Viewer
//! picks its anchor with [`anchor_for`], so both sides follow one rule.
//!
//! Paths are Windows paths written as text (`C:\x\a.txt`, `\\server\share\a.txt`), split on
//! `\` and `/` here, so the rule reads the same on any platform the tests run on.

use std::path::{Path, PathBuf};

use crate::handover::FileKind;

/// The anchor, as the Helper found it from the handle: where it really is, and whether it is a
/// folder.
#[derive(Clone, Copy, Debug)]
pub struct Anchor<'a> {
    pub real: &'a str,
    pub is_dir: bool,
}

/// What the Helper may do for a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    /// Open this file or folder as it is (it was given by this Helper before, or it is the
    /// anchor's own folder).
    Open(PathBuf),
    /// Open this file beside the anchor, refusing a symbolic link or junction there.
    OpenBeside(PathBuf),
    /// Open this subfolder below a folder anchor, refusing symbolic links or junctions along the way.
    OpenDirBeside(PathBuf),
    /// Resolve `link` from the document `from` by the link rules; open it only if the target
    /// still names a picture ([`is_picture`]).
    Picture { from: PathBuf, link: PathBuf },
    /// Ask the user whether the document `from` may load pictures from other computers.
    AskUser { from: PathBuf },
    /// Nothing, and why (for the debug log).
    Refuse(Refusal),
}

/// Why a request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The request named no anchor, or a handle that is no file on a disk.
    NoAnchor,
    /// A file that is neither the anchor, its Mark of the Web nor a checksum file for it.
    NotBeside,
    /// A folder other than the anchor's own.
    OtherFolder,
    /// Pictures asked for by a file that doesn't link pictures by path.
    LinksNoPictures,
    /// A "picture" that isn't one, by its extension.
    NotAPicture,
}

impl Refusal {
    /// A short reason for the debug log.
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::NoAnchor => "no anchor",
            Refusal::NotBeside => "not beside the anchor",
            Refusal::OtherFolder => "not the anchor's folder",
            Refusal::LinksNoPictures => "the anchor links no pictures",
            Refusal::NotAPicture => "not a picture",
        }
    }
}

/// The rule: what request `kind` for `request` (a path, or for
/// [`FileKind::AllowServers`] the computers) may reach from `anchor`. `given_by_us` says the
/// Helper gave the Viewer `request` itself before (a pinned window's file, asked for again by
/// name after an editor replaced it).
pub fn grant(kind: FileKind, request: &str, anchor: Option<Anchor<'_>>, given_by_us: bool) -> Grant {
    use Refusal::*;
    match kind {
        FileKind::File | FileKind::Folder | FileKind::WatchFolder | FileKind::Any if given_by_us => Grant::Open(PathBuf::from(request)),
        // One question where a file and then a folder would be two waits: the file's rule,
        // and where that refuses, the folder's.
        FileKind::Any => match grant(FileKind::File, request, anchor, false) {
            Grant::Refuse(_) => grant(FileKind::Folder, request, anchor, false),
            granted => granted,
        },
        FileKind::File => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            if anchor.is_dir {
                return match child_file_under_dir(anchor.real, request) {
                    Some(joined) => Grant::OpenBeside(PathBuf::from(joined)),
                    None => Grant::Refuse(NotBeside),
                };
            }
            let Some((dir, own)) = split(anchor.real) else { return Grant::Refuse(NoAnchor) };
            // Only the name is taken from the request: the folder is always the anchor's.
            let Some((_, name)) = split(request) else { return Grant::Refuse(NotBeside) };
            if !beside(own, name) {
                return Grant::Refuse(NotBeside);
            }
            Grant::OpenBeside(PathBuf::from(join(dir, name)))
        }
        FileKind::Folder | FileKind::WatchFolder => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            if anchor.is_dir {
                if let Some(joined) = child_under_dir(anchor.real, request) {
                    return Grant::OpenDirBeside(PathBuf::from(joined));
                }
            }
            let folder = match anchor.is_dir {
                true => trim(anchor.real),
                false => match split(anchor.real) {
                    Some((dir, _)) => dir,
                    None => return Grant::Refuse(NoAnchor),
                },
            };
            // Only ever that folder, and only when it is the one asked for, by its name: the
            // Viewer may reach it by another path (a mapped drive, say).
            let name = |p: &str| split(p).map(|(_, n)| n.to_lowercase()).filter(|n| !n.is_empty());
            match name(folder) {
                Some(n) if name(request).as_ref() == Some(&n) => Grant::Open(PathBuf::from(folder)),
                _ => Grant::Refuse(OtherFolder),
            }
        }
        FileKind::Picture => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            if anchor.is_dir {
                if !is_picture(Path::new(request)) {
                    return Grant::Refuse(NotAPicture);
                }
                return match child_under_dir(anchor.real, request) {
                    Some(joined) => Grant::OpenBeside(PathBuf::from(joined)),
                    None => Grant::Refuse(NotBeside),
                };
            }
            if !links_pictures(Path::new(anchor.real)) {
                return Grant::Refuse(LinksNoPictures);
            }
            if !is_picture(Path::new(request)) {
                return Grant::Refuse(NotAPicture);
            }
            Grant::Picture { from: PathBuf::from(anchor.real), link: PathBuf::from(request) }
        }
        FileKind::AllowServers => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            match links_pictures(Path::new(anchor.real)) {
                true => Grant::AskUser { from: PathBuf::from(anchor.real) },
                false => Grant::Refuse(LinksNoPictures),
            }
        }
    }
}

/// Whether `name` is a file the anchor `own` may reach beside it: itself (a pinned window's
/// file, saved again), its Mark of the Web, or a checksum file listing it.
fn beside(own: &str, name: &str) -> bool {
    let zone = format!("{own}{}", crate::copy_out::ZONE_STREAM);
    name.eq_ignore_ascii_case(own) || name.eq_ignore_ascii_case(&zone) || crate::documents::program::hash::is_sums_file(own, name)
}

/// Whether the file at `path` is a document that links pictures by path.
pub fn links_pictures(path: &Path) -> bool {
    let ext = crate::documents::extension(path);
    crate::documents::markdown::EXTENSIONS.contains(&ext.as_str()) || matches!(ext.as_str(), "svg" | "ipynb")
}

/// Whether `path` names a picture, by its extension.
pub fn is_picture(path: &Path) -> bool {
    let ext = crate::documents::extension(path);
    crate::documents::image::EXTENSIONS.contains(&ext.as_str()) || ext == "svg"
}

/// Checks (Windows case- and separator-insensitively) that `request` lies strictly below
/// `anchor_dir` (one or more levels deep), rejecting `..`, `.`, empty segments, NUL bytes, and
/// `:` (drive or alternate-data-stream injection), and returns the normalized path under
/// `anchor_dir`.
pub fn child_under_dir(anchor_dir: &str, request: &str) -> Option<String> {
    let base = trim(anchor_dir);
    if base.is_empty() {
        return None;
    }
    let mut req_chars = request.char_indices();
    for ac in base.chars() {
        let (_, rc) = req_chars.next()?;
        let matched = ac == rc || (is_sep(ac) && is_sep(rc)) || ac.to_lowercase().eq(rc.to_lowercase());
        if !matched {
            return None;
        }
    }
    let rel_start = if base.ends_with(is_sep) {
        req_chars.next()?.0
    } else {
        let (_, sep) = req_chars.next()?;
        if !is_sep(sep) {
            return None;
        }
        req_chars.next()?.0
    };
    let rel = &request[rel_start..];
    let rel = rel.strip_suffix(is_sep).unwrap_or(rel);
    if rel.is_empty() {
        return None;
    }
    let mut out = base.to_string();
    for seg in rel.split(is_sep) {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') || seg.contains('\0') {
            return None;
        }
        out = join(&out, seg);
    }
    Some(out)
}

/// Like [`child_under_dir`], but for read-only file requests under a folder anchor also allows
/// the exact `:Zone.Identifier` Mark-of-the-Web Alternate Data Stream on a child file (when the
/// base path before `:` is strictly inside `anchor_dir` with no other `:` and no trailing slash).
fn child_file_under_dir(anchor_dir: &str, request: &str) -> Option<String> {
    if let Some(base) = request.strip_suffix(crate::copy_out::ZONE_STREAM) {
        if base.ends_with(is_sep) {
            return None;
        }
        let joined = child_under_dir(anchor_dir, base)?;
        return Some(format!("{joined}{}", crate::copy_out::ZONE_STREAM));
    }
    child_under_dir(anchor_dir, request)
}

/// The Viewer's side: which of its given files (`given`, newest last) to name as the anchor
/// for request `kind` of `path`, as an index into `given`. The one the Helper's rule judges
/// from: the file itself; an ancestor folder holding `path`; for a folder, a file directly
/// inside it; for a file, one beside it (for either kind, one beside it, else one inside it);
/// for anything else, or when none fits (the path may reach the file another way, a mapped
/// drive say, which the Helper sees through), the newest.
pub fn anchor_for(given: &[&Path], kind: FileKind, path: &Path) -> Option<usize> {
    let path = path.to_string_lossy();
    let texts: Vec<_> = given.iter().map(|p| p.to_string_lossy()).collect();
    let newest = |f: &dyn Fn(&str) -> bool| texts.iter().rposition(|t| f(t));
    let parent = |p: &str| split(p).map(|(d, _)| d.to_string());
    let itself = newest(&|t| same(t, &path));
    let ancestor = || match kind {
        FileKind::File | FileKind::Any => newest(&|t| child_file_under_dir(t, &path).is_some()),
        FileKind::Folder | FileKind::WatchFolder | FileKind::Picture => newest(&|t| child_under_dir(t, &path).is_some()),
        FileKind::AllowServers => None,
    };
    let inside = || newest(&|t| parent(t).is_some_and(|d| same(&d, &path)));
    let beside = || newest(&|t| parent(t).zip(parent(&path)).is_some_and(|(a, b)| same(&a, &b)));
    let near = match kind {
        FileKind::Folder | FileKind::WatchFolder => inside(),
        FileKind::File => beside(),
        FileKind::Any => beside().or_else(inside),
        _ => None,
    };
    itself.or_else(ancestor).or(near).or(given.len().checked_sub(1))
}

/// Whether two paths name the same file, ignoring case and a trailing separator.
pub fn same(a: &str, b: &str) -> bool {
    let (a, b) = (trim(a), trim(b));
    a.len() == b.len() && a.chars().zip(b.chars()).all(|(x, y)| x == y || (is_sep(x) && is_sep(y)) || x.to_lowercase().eq(y.to_lowercase()))
}

/// The paths a broker remembers giving: at most `cap`, newest last, matched by [`same`].
#[derive(Debug, Default)]
pub struct Given {
    paths: Vec<String>,
}

impl Given {
    pub const CAP: usize = 32;

    pub const fn new() -> Self {
        Given { paths: Vec::new() }
    }

    pub fn note(&mut self, path: &str) {
        self.paths.retain(|p| !same(p, path));
        if self.paths.len() >= Self::CAP {
            self.paths.remove(0);
        }
        self.paths.push(path.to_string());
    }

    pub fn contains(&self, path: &str) -> bool {
        self.paths.iter().any(|p| same(p, path))
    }
}

/// `name` in folder `dir`.
fn join(dir: &str, name: &str) -> String {
    match dir.ends_with(is_sep) {
        true => format!("{dir}{name}"),
        false => format!("{dir}\\{name}"),
    }
}

fn is_sep(c: char) -> bool {
    c == '\\' || c == '/'
}

/// `path` without a trailing separator, unless it is a drive's root (`C:\`).
fn trim(path: &str) -> &str {
    let t = path.trim_end_matches(is_sep);
    if t.len() == 2 && t.ends_with(':') {
        path
    } else {
        t
    }
}

/// The folder and the last name of `path`, or None when it has no folder part.
fn split(path: &str) -> Option<(&str, &str)> {
    let path = trim(path);
    let at = path.rfind(is_sep)?;
    let (dir, name) = (&path[..at], &path[at + 1..]);
    // `C:\a` splits as `C:` + `a`: the folder is the root, `C:\`.
    let dir = if dir.len() == 2 && dir.ends_with(':') { &path[..at + 1] } else { dir };
    (!dir.is_empty() && !name.is_empty()).then_some((dir, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(real: &str) -> Option<Anchor<'_>> {
        Some(Anchor { real, is_dir: true })
    }

    #[test]
    fn child_under_dir_accepts_direct_and_nested_children() {
        assert_eq!(
            child_under_dir(r"C:\Users\u\17_测试子文件夹", r"C:\Users\u\17_测试子文件夹\数据清单.txt"),
            Some(r"C:\Users\u\17_测试子文件夹\数据清单.txt".to_string())
        );
        assert_eq!(
            child_under_dir(r"C:\Users\u\Docs\", r"c:/users/u/docs/sub/deep/说明.md"),
            Some(r"C:\Users\u\Docs\sub\deep\说明.md".to_string())
        );
        assert_eq!(
            child_under_dir(r"C:\Users\u\Docs", r"C:\Users\u\Docs\sub\"),
            Some(r"C:\Users\u\Docs\sub".to_string())
        );
        assert_eq!(
            child_under_dir(r"C:\Users\u\Docs", r"C:\Users\u\Docs\.zip"),
            Some(r"C:\Users\u\Docs\.zip".to_string())
        );
        assert_eq!(
            child_under_dir(r"C:\", r"C:\top.txt"),
            Some(r"C:\top.txt".to_string())
        );
    }

    #[test]
    fn child_under_dir_rejects_traversal_streams_and_sibling_prefixes() {
        let base = r"C:\Users\u\Docs";
        for bad in [
            r"C:\Users\u\Docs",
            r"C:\Users\u\Docs\",
            r"C:\Users\u\Docs2\a.txt",
            r"C:\Users\u\Docs\..\secret.txt",
            r"C:\Users\u\Docs\sub\..\secret.txt",
            r"C:\Users\u\Docs\.\a.txt",
            r"C:\Users\u\Docs\sub\.\a.txt",
            r"C:\Users\u\Docs\\a.txt",
            r"C:\Users\u\Docs\sub\\a.txt",
            r"C:\Users\u\Docs\sub\\",
            r"C:\Users\u\Docs\a.txt:Zone.Identifier",
            r"C:\Users\u\Docs\D:\evil.txt",
            "C:\\Users\\u\\Docs\\a\0b.txt",
        ] {
            assert_eq!(child_under_dir(base, bad), None, "must reject: {bad}");
        }
    }

    #[test]
    fn dir_anchor_grants_child_files_nested_folders_and_pictures() {
        let a = dir(r"C:\Users\u\17_测试子文件夹");
        assert_eq!(
            grant(FileKind::File, r"C:\Users\u\17_测试子文件夹\数据清单.txt", a, false),
            Grant::OpenBeside(PathBuf::from(r"C:\Users\u\17_测试子文件夹\数据清单.txt"))
        );
        assert_eq!(
            grant(FileKind::File, r"c:/users/u/17_测试子文件夹/sub/note.md", a, false),
            Grant::OpenBeside(PathBuf::from(r"C:\Users\u\17_测试子文件夹\sub\note.md"))
        );
        assert_eq!(
            grant(FileKind::Folder, r"C:\Users\u\17_测试子文件夹", a, false),
            Grant::Open(PathBuf::from(r"C:\Users\u\17_测试子文件夹"))
        );
        assert_eq!(
            grant(FileKind::Folder, r"C:\Users\u\17_测试子文件夹\sub\deep", a, false),
            Grant::OpenDirBeside(PathBuf::from(r"C:\Users\u\17_测试子文件夹\sub\deep"))
        );
        assert_eq!(
            grant(FileKind::Picture, r"C:\Users\u\17_测试子文件夹\缩略图表.png", a, false),
            Grant::OpenBeside(PathBuf::from(r"C:\Users\u\17_测试子文件夹\缩略图表.png"))
        );
        assert_eq!(
            grant(FileKind::Picture, r"C:\Users\u\17_测试子文件夹\secret.txt", a, false),
            Grant::Refuse(Refusal::NotAPicture)
        );
        assert_eq!(
            grant(FileKind::File, r"C:\Users\u\17_测试子文件夹\..\secret.txt", a, false),
            Grant::Refuse(Refusal::NotBeside)
        );
        assert_eq!(
            grant(FileKind::Folder, r"C:\Users\u\17_测试子文件夹\..\other", a, false),
            Grant::Refuse(Refusal::OtherFolder)
        );
        assert_eq!(
            grant(FileKind::Picture, r"C:\Users\u\outside.png", a, false),
            Grant::Refuse(Refusal::NotBeside)
        );
    }

    #[test]
    fn anchor_for_prefers_ancestor_folder_for_descendant_requests() {
        let given = [Path::new(r"C:\Users\u\17_测试子文件夹"), Path::new(r"C:\Other\recent.txt")];
        assert_eq!(anchor_for(&given, FileKind::File, Path::new(r"C:\Users\u\17_测试子文件夹\数据清单.txt")), Some(0));
        assert_eq!(anchor_for(&given, FileKind::File, Path::new(r"C:\Users\u\17_测试子文件夹\sub\deep.md")), Some(0));
        assert_eq!(anchor_for(&given, FileKind::Folder, Path::new(r"C:\Users\u\17_测试子文件夹\sub")), Some(0));
        assert_eq!(anchor_for(&given, FileKind::Any, Path::new(r"C:\Users\u\17_测试子文件夹\sub")), Some(0));
        assert_eq!(anchor_for(&given, FileKind::Picture, Path::new(r"C:\Users\u\17_测试子文件夹\说明.md")), Some(0));
        assert_eq!(anchor_for(&given, FileKind::File, Path::new(r"C:\Users\u\17_测试子文件夹\sub\tool.exe:Zone.Identifier")), Some(0));
    }

    #[test]
    fn dir_anchor_allows_exact_zone_identifier_ads_only() {
        let a = dir(r"C:\Users\u\Docs");
        assert_eq!(
            grant(FileKind::File, r"C:\Users\u\Docs\tool.exe:Zone.Identifier", a, false),
            Grant::OpenBeside(PathBuf::from(r"C:\Users\u\Docs\tool.exe:Zone.Identifier"))
        );
        assert_eq!(
            grant(FileKind::File, r"c:/users/u/docs/sub/readme.md:Zone.Identifier", a, false),
            Grant::OpenBeside(PathBuf::from(r"C:\Users\u\Docs\sub\readme.md:Zone.Identifier"))
        );
        for bad in [
            r"C:\Users\u\Docs\tool.exe:zone.identifier",
            r"C:\Users\u\Docs\tool.exe:Zone.Identifier:$DATA",
            r"C:\Users\u\Docs\tool.exe:OtherStream",
            r"C:\Users\u\Docs\tool.exe:foo:Zone.Identifier",
            r"C:\Users\u\Docs\sub\:Zone.Identifier",
            r"C:\Users\u\Docs:Zone.Identifier",
            r"C:\Users\u\Docs\:Zone.Identifier",
            r"C:\Users\u\Docs\..\secret.txt:Zone.Identifier",
        ] {
            assert_eq!(grant(FileKind::File, bad, a, false), Grant::Refuse(Refusal::NotBeside), "must reject: {bad}");
        }
        // Folder and Picture kinds never accept ADS.
        assert_eq!(
            grant(FileKind::Folder, r"C:\Users\u\Docs\sub:Zone.Identifier", a, false),
            Grant::Refuse(Refusal::OtherFolder)
        );
    }
}
