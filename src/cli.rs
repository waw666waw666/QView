//! Command line: one exe, two roles.
//!
//!   qlite.exe                     run the Helper (tray, Space hook)
//!   qlite.exe --helper            same
//!   qlite.exe <path> [--bench] [--trace] [--pdfium <dll>]   run a Viewer for <path>
//!   qlite.exe [flags] -- <path>   the same; after `--` nothing is a flag (how the Helper starts Viewers)
//!   qlite.exe <path> --bench-scroll   as --bench, then time End and Page Up (qlite-bench-scroll.csv)
//!   qlite.exe --settings          the settings window (the tray's "Settings" opens it)
//!   qlite.exe --settings --updated-from <version>   the same, right after an update from <version>
//!   qlite.exe --admin-update [zip]   install a release over this copy (an administrator's, from a
//!                                 zip with its SHA256SUMS.txt beside it, else from GitHub)
//!   qlite.exe --admin-update --rollback   swap the previous version back in
//!   qlite.exe --admin-update --test-copy [--rollback]   the same for the test copy beside this
//!                                 one (made from this copy first if need be; see `test_copy`)
//!   qlite.exe --admin-window      the administrator's "Update qlite for everyone" window (the
//!                                 About tab starts it elevated; so does an elevated plain start
//!                                 of a shared copy)
//!   qlite.exe --admin-settings    the settings window over the administrator's file
//!                                 (`%ProgramData%\qlite\settings.toml`): settings for every user,
//!                                 opened elevated from the administrator's window
//!   qlite.exe --helper --restart <pid>   the Helper started by the one it replaces, which has process
//!                                 id <pid> (see `qlite::cli::restart_flag`); a bare --restart still works
//!   qlite.exe --toggle <path>     as `qlite.exe <path>`, but closes the Preview if it already
//!                                 shows <path> (for other file managers' custom commands)
//!   qlite.exe --switch <path>     move the open Preview to <path>; nothing if none is open
//!   qlite.exe --close             close the open Preview, if any (pinned windows stay)
//!   ... --host "<spec>"           with --toggle, --switch or a path: show the Preview inside
//!                                 another program's frame (see `qlite::host_frame`)
//!   qlite.exe <path> --failed     a Viewer showing a File card: the last Viewer died on <path>
//!   qlite.exe --decode-photo <path>   a Viewer's short-lived photo decoder (see `qlite::photo_pipe`)
//!   qlite.exe --decode-photo-stdin    the same for a photo the Viewer sends on stdin
//!   qlite.exe --copy-out <window> <items> -- <staging> <reply> [archive...]   the Helper's
//!                                 short-lived "Copy to..." process: the folder dialog and the
//!                                 copy, then it exits, so the shell dialog's memory goes with it
//!                                 (see `copy_out_args`)
//!   qlite.exe --word-worker       dedicated background worker for clean Word COM -> PDF conversion
//!   --debug (either role)         log every event and metric to qlite-debug.log (see `qlite::debug`)

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::photo_pipe::PhotoInput;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Role {
    Helper,
    Viewer(ViewerArgs),
    /// Decode one photo for a Viewer over stdin/stdout, then exit.
    DecodePhoto(PhotoInput),
    /// An administrator updating (or rolling back) the copy this exe is in; no window.
    AdminUpdate(AdminUpdate),
    /// `--switch <path>` or `--close`: a message to the open Preview, from an app that can't use
    /// QuickLook's pipe (another program holds it). Opens no window of its own.
    Remote(Remote),
    /// The administrator's update window: the same update as `--admin-update`, with buttons.
    AdminWindow,
    /// The settings window over the administrator's file: settings for every user.
    AdminSettings,
    /// The Helper's short-lived "Copy to..." process: asks for a folder over a Preview and
    /// copies its staging folder there, then exits.
    CopyOut(CopyOutArgs),
    /// The settings window: edits the settings file, then asks the Helper to read it again.
    Settings {
        /// `--updated-from <version>`: the window of an update opens on the About tab.
        updated_from: Option<String>,
        /// `--tab <name>`: opens the settings window directly on a named tab (e.g. `"extensions"`).
        tab: Option<String>,
    },
    /// Dedicated background worker for clean Word COM -> PDF conversion.
    WordWorker,
}

/// What `--switch` and `--close` ask of the open Preview. With none open, both do nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remote {
    /// Show this file instead (QuickLook's pipe Switch), so the Preview follows a selection.
    /// With `--host`, also take that frame and styling.
    Switch(PathBuf, Option<String>),
    /// Close it (QuickLook's pipe Close).
    Close,
    /// `--switch` with no path: nothing to do.
    Nothing,
}

/// What the Helper hands its "Copy to..." process ([`copy_out_args`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOutArgs {
    /// The Preview window that asked: owns the dialog, hears the outcome.
    pub window: isize,
    /// How many files and folders were picked, for the dialog's title.
    pub items: usize,
    /// The staging folder by its real path (the Helper holds it open meanwhile).
    pub staging: PathBuf,
    /// The staging folder as the Preview named it, to answer with.
    pub reply: PathBuf,
    /// The files the Helper handed that Preview: the archive whose zone mark the copies get.
    pub archives: Vec<PathBuf>,
}

/// The arguments of a [`Role::CopyOut`] process; every path after `--`, so none is a flag.
pub fn copy_out_args(a: &CopyOutArgs) -> Vec<OsString> {
    let mut v: Vec<OsString> = vec!["--copy-out".into(), a.window.to_string().into(), a.items.to_string().into(), "--".into()];
    v.push(a.staging.clone().into());
    v.push(a.reply.clone().into());
    v.extend(a.archives.iter().map(|p| p.clone().into_os_string()));
    v
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminUpdate {
    /// The release zip, local or on a share. None: the newest release on GitHub.
    pub zip: Option<PathBuf>,
    /// `--rollback`: go back to the previous version instead of installing one.
    pub rollback: bool,
    /// `--test-copy`: the test copy beside this one (see `crate::test_copy`), on the channel
    /// the administrator's file names for it; made from this copy first if it isn't there.
    pub test: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerArgs {
    pub file: PathBuf,
    /// Render the first view, append timings to qlite-bench.csv (in AppData\LocalLow\qlite), exit.
    pub bench: bool,
    /// After the `bench` row, time End and Page Up through the document and append them to
    /// qlite-bench-scroll.csv (see `qlite::bench::scroll_script`). Implies `bench`.
    pub bench_scroll: bool,
    /// Append timestamps to qlite-trace.log (implied by `bench`).
    pub trace: bool,
    pub pdfium: Option<PathBuf>,
    /// The last Viewer died on `file`: show a "couldn't be previewed" File card instead of
    /// opening it again.
    pub failed: bool,
    /// `--toggle`: if the open Preview already shows `file`, close it instead.
    pub toggle: bool,
    /// `--host <spec>`: inside another program's frame ([`crate::host_frame::HostSpec`]).
    pub host: Option<String>,
}

/// `args` without the program name.
pub fn parse(args: Vec<String>) -> Role {
    let (mut file, mut bench, mut trace, mut pdfium, mut helper) = (None, false, false, None, false);
    let (mut failed, mut bench_scroll, mut toggle) = (false, false, false);
    let (mut switch, mut close) = (false, false);
    let mut host = None;
    let mut decode = None;
    let mut settings = false;
    let mut updated_from = None;
    let mut tab = None;
    let mut word_worker = false;
    let (mut admin, mut rollback, mut admin_window, mut admin_settings, mut test_copy) = (false, false, false, false, false);
    let mut copy_out: Option<(Option<isize>, Option<usize>)> = None;
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            // The end of the flags: what follows is the file, whatever it looks like. The
            // Helper always starts a Viewer this way ([`viewer_args`]).
            "--" => {
                if let Some((Some(window), Some(items))) = copy_out {
                    let mut paths = it.map(PathBuf::from);
                    return match (paths.next(), paths.next()) {
                        (Some(staging), Some(reply)) if window != 0 => Role::CopyOut(CopyOutArgs { window, items, staging, reply, archives: paths.collect() }),
                        _ => Role::Remote(Remote::Nothing),
                    };
                }
                file = it.next().map(|s| normalize_file_arg(&s));
                break;
            }
            "--copy-out" => copy_out = Some((it.next().and_then(|n| n.parse().ok()), it.next().and_then(|n| n.parse().ok()))),
            "--helper" => helper = true,
            "--settings" => settings = true,
            "--word-worker" => word_worker = true,
            "--bench" => bench = true,
            "--bench-scroll" => bench_scroll = true,
            "--trace" => trace = true,
            "--failed" => failed = true,
            "--toggle" => toggle = true,
            "--switch" => switch = true,
            "--close" => close = true,
            "--host" => {
                // A missing value is no spec; the next flag stays a flag.
                if it.peek().is_some_and(|v| !v.starts_with("--")) {
                    host = it.next();
                }
            }
            "--debug" => {}
            // Followed by the old Helper's process id (a bare `--restart` is the older form).
            "--restart" => {
                if it.peek().is_some_and(|n| n.parse::<u32>().is_ok()) {
                    it.next();
                }
            }
            "--admin-update" => admin = true,
            "--admin-window" => admin_window = true,
            "--admin-settings" => admin_settings = true,
            "--rollback" => rollback = true,
            "--test-copy" => test_copy = true,
            "--updated-from" => updated_from = it.next(),
            "--tab" => {
                if it.peek().is_some_and(|v| !v.starts_with("--")) {
                    tab = it.next();
                }
            }
            "--pdfium" => pdfium = it.next().map(PathBuf::from),
            "--decode-photo" => decode = it.next().map(|p| PhotoInput::File(PathBuf::from(p))),
            "--decode-photo-stdin" => decode = Some(PhotoInput::Stdin),
            // A flag this version doesn't know (one a newer qlite.exe passes, such as an
            // About tab starting `--admin-window` just after an update put an older
            // version in place) is skipped, never previewed as a file. Paths from a file
            // manager are absolute, so none starts with `--`.
            _ if a.starts_with("--") => {}
            _ => file = Some(normalize_file_arg(&a)),
        }
    }
    if let Some(input) = decode {
        return Role::DecodePhoto(input);
    }
    // A malformed "Copy to..." start does nothing: never a Viewer or a second Helper.
    if copy_out.is_some() {
        return Role::Remote(Remote::Nothing);
    }
    if word_worker {
        return Role::WordWorker;
    }
    if admin_settings {
        return Role::AdminSettings;
    }
    if admin_window {
        return Role::AdminWindow;
    }
    if admin {
        return Role::AdminUpdate(AdminUpdate { zip: file, rollback, test: test_copy });
    }
    if settings {
        return Role::Settings { updated_from, tab };
    }
    // Never a Viewer or a second Helper: with no file, `--switch` has nothing to show.
    if close {
        return Role::Remote(Remote::Close);
    }
    if switch {
        return Role::Remote(file.map_or(Remote::Nothing, |f| Remote::Switch(f, host)));
    }
    match file {
        Some(file) if !helper => {
            let bench = bench || bench_scroll;
            Role::Viewer(ViewerArgs { file, bench, bench_scroll, trace: trace || bench, pdfium, failed, toggle, host })
        }
        _ => Role::Helper,
    }
}

/// The arguments the Helper starts a Viewer for `file` with: the flags, then `--`, then the
/// file, so no path can be read as a flag (a path a sandboxed Viewer reported, say).
pub fn viewer_args(file: &Path, failed: bool, debug: bool) -> Vec<OsString> {
    let mut args = Vec::new();
    if failed {
        args.push(OsString::from("--failed"));
    }
    if debug {
        args.push(OsString::from("--debug"));
    }
    args.push(OsString::from("--"));
    args.push(file.as_os_str().to_owned());
    args
}

/// The flags in `args`: those before a `--`.
fn flags(args: &[String]) -> &[String] {
    &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())]
}

/// Whether `--debug` is among `args` (either role; see `qlite::debug`).
pub fn debug_flag(args: &[String]) -> bool {
    flags(args).iter().any(|a| a == "--debug")
}

/// Whether `--restart` is among `args`: this Helper was started by the one it replaces, after
/// qlite.exe in its folder changed, so the old one may still hold the single-instance lock
/// for a moment.
pub fn restart_flag(args: &[String]) -> bool {
    flags(args).iter().any(|a| a == "--restart")
}

/// The process id after `--restart`: the Helper being replaced, for the new one to wait for.
/// None for a bare `--restart` (started by an older qlite.exe) or a value that isn't a number.
pub fn restart_pid(args: &[String]) -> Option<u32> {
    let args = flags(args);
    let at = args.iter().position(|a| a == "--restart")?;
    args.get(at + 1)?.parse().ok()
}

/// Decodes a single ASCII hex digit.
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes RFC 3986 `%XX` percent-encoded UTF-8 byte sequences, preserving literal UTF-8
/// characters and malformed `%` sequences as-is.
fn percent_decode_utf8(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(hi), Some(lo)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(valid) => valid,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

/// Normalizes a CLI file path argument.
///
/// If `raw` is a `file://` URI (case-insensitive, e.g. clicked from Windows Terminal or an IDE
/// link like `file:///D:/path/%E4%B8%AD%E6%96%87.md#L10-L20`), strips any `#fragment` / `?query`,
/// percent-decodes UTF-8 bytes, and converts local drive (`file:///C:/...`, `file://localhost/C:/...`)
/// and UNC (`file://server/share/...`) forms into Windows paths.
///
/// Normal local paths (`D:\foo\bar.md`, `C:\docs\C#Guide.md`, `\\server\share\a.txt`, `\\?\...`,
/// relative paths) are returned untouched.
pub fn normalize_file_arg(raw: &str) -> PathBuf {
    if raw.len() < 7 || !raw.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
        return PathBuf::from(raw);
    }
    let after_scheme = &raw[7..];
    // Strip URI fragment (`#...`) and query (`?...`) before percent-decoding so `%23` / `%3F`
    // in filenames decode back to literal `#` / `?`.
    let no_frag = after_scheme.split('#').next().unwrap_or(after_scheme);
    let body = no_frag.split('?').next().unwrap_or(no_frag);
    if body.is_empty() {
        return PathBuf::from(raw);
    }

    // `file:////server/share/...` (4-slash UNC form).
    if let Some(unc_raw) = body.strip_prefix("//") {
        if !unc_raw.is_empty() && !unc_raw.starts_with('/') {
            let decoded = percent_decode_utf8(unc_raw);
            return PathBuf::from(format!(r"\\{}", decoded.replace('/', "\\")));
        }
    }

    // `file:///C:/...`, `file:///C:\...`, `file:///d%3A/...`, or POSIX `file:///tmp/...`.
    if let Some(rest) = body.strip_prefix('/').or_else(|| body.strip_prefix('\\')) {
        let decoded = percent_decode_utf8(rest);
        if has_drive_prefix(&decoded) {
            return PathBuf::from(decoded.replace('/', "\\"));
        }
        return PathBuf::from(format!("/{decoded}"));
    }

    // `file://localhost/C:/...` (case-insensitive `localhost`).
    if body.len() >= 10
        && body.as_bytes()[..9].eq_ignore_ascii_case(b"localhost")
        && matches!(body.as_bytes()[9], b'/' | b'\\')
    {
        let decoded = percent_decode_utf8(&body[10..]);
        if has_drive_prefix(&decoded) {
            return PathBuf::from(decoded.replace('/', "\\"));
        }
        return PathBuf::from(format!("/{decoded}"));
    }

    // Non-standard 2-slash drive URI (`file://D:/foo/bar.md` or `file://D%3A/foo/bar.md`).
    let decoded = percent_decode_utf8(body);
    if has_drive_prefix(&decoded) {
        return PathBuf::from(decoded.replace('/', "\\"));
    }

    // Remote authority (`file://server/share/...`) -> UNC `\\server\share\...`.
    if decoded.contains('/') || decoded.contains('\\') {
        return PathBuf::from(format!(r"\\{}", decoded.replace('/', "\\")));
    }

    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn word_worker_role_parses_cleanly() {
        assert_eq!(parse(args(&["--word-worker"])), Role::WordWorker);
        assert_eq!(parse(args(&["--word-worker", "--debug"])), Role::WordWorker);
        assert!(matches!(parse(args(&["--", "--word-worker"])), Role::Viewer(v) if v.file == PathBuf::from("--word-worker")));
    }

    #[test]
    fn normalize_file_arg_decodes_local_and_unc_file_uris() {
        assert_eq!(normalize_file_arg("file:///D:/a/b.md"), PathBuf::from(r"D:\a\b.md"));
        assert_eq!(
            normalize_file_arg("file:///C:/Docs/QView/README.md#L10-L20"),
            PathBuf::from(r"C:\Docs\QView\README.md")
        );
        assert_eq!(
            normalize_file_arg("FILE:///C:/Users/foo/hello%20world/%E4%B8%AD%E6%96%87.md"),
            PathBuf::from(r"C:\Users\foo\hello world\中文.md")
        );
        assert_eq!(
            normalize_file_arg("file:///D:/dir/%E6%B5%8B%E8%AF%95/notes%201.md?plain=1#L12-L34"),
            PathBuf::from(r"D:\dir\测试\notes 1.md")
        );
        assert_eq!(
            normalize_file_arg("file:///C:/docs/C%23Guide.md#L10-L20"),
            PathBuf::from(r"C:\docs\C#Guide.md")
        );
        assert_eq!(
            normalize_file_arg("file:///d%3A/work/a%20b.txt#L3"),
            PathBuf::from(r"d:\work\a b.txt")
        );
        assert_eq!(
            normalize_file_arg("file://localhost/C:/Users/u/hello%20world.pdf#page=2"),
            PathBuf::from(r"C:\Users\u\hello world.pdf")
        );
        assert_eq!(
            normalize_file_arg("file://LOCALHOST/D:/%E6%B5%8B%E8%AF%95.md"),
            PathBuf::from(r"D:\测试.md")
        );
        assert_eq!(
            normalize_file_arg("file://server/share/doc.pdf"),
            PathBuf::from(r"\\server\share\doc.pdf")
        );
        assert_eq!(
            normalize_file_arg("file://server/share/%E6%B5%8B%E8%AF%95/my%20doc.pdf#L5"),
            PathBuf::from(r"\\server\share\测试\my doc.pdf")
        );
        assert_eq!(
            normalize_file_arg("file:////server/share/doc.pdf"),
            PathBuf::from(r"\\server\share\doc.pdf")
        );
        assert_eq!(
            normalize_file_arg("file://D:/a/b.md"),
            PathBuf::from(r"D:\a\b.md")
        );
    }

    #[test]
    fn normalize_file_arg_preserves_plain_local_and_hash_paths() {
        for raw in [
            r"D:\foo\bar.md",
            r"C:\docs\C#Guide.md",
            r"C:\docs\100%20literal.txt",
            r"\\server\share\a.txt",
            r"\\?\C:\foo\bar.txt",
            "relative/path/file.md",
            "C#Guide.md",
        ] {
            assert_eq!(normalize_file_arg(raw), PathBuf::from(raw), "must not alter {raw}");
        }
    }

    #[test]
    fn parse_normalizes_file_uris_for_viewer_toggle_and_switch() {
        let uri = "file:///C:/Docs/QView/%E6%B5%8B%E8%AF%95.md#L10-L20";
        let expected = PathBuf::from(r"C:\Docs\QView\测试.md");
        assert!(matches!(parse(args(&[uri])), Role::Viewer(v) if v.file == expected && !v.toggle));
        assert!(matches!(parse(args(&["--", uri])), Role::Viewer(v) if v.file == expected));
        assert!(matches!(parse(args(&["--toggle", uri])), Role::Viewer(v) if v.file == expected && v.toggle));
        assert_eq!(parse(args(&["--switch", uri])), Role::Remote(Remote::Switch(expected, None)));
    }
}
