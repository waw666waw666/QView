//! Listings: a folder's contents, or an archive's, as rows of name, size and date, folders
//! first, then by name ignoring case. At most [`CAP`] entries are shown; the rest are counted
//! for "and N more", so a network folder or an archive with 100,000 files neither stalls the
//! Preview nor fills its memory.
//!
//! A listing goes through three phases:
//!
//! - **Reading** the first [`CAP`] entries. Cheap sources (a folder, a zip's directory, a
//!   RAR's headers) are read by the first view, there and then. Slow ones (a tar inside gzip,
//!   which has to be decompressed to reach each header) are read on a thread, and each view
//!   shows what has been read so far, so a big file at the front never holds up the window.
//! - **Counting** what is left, on a thread, as "and N+ more". Not for a slow source: counting
//!   it would mean decompressing all of it (a second of CPU for a 36 MB tar.bz2) only to
//!   say how many more there are, so it ends at "and more" once one entry past [`CAP`] is found.
//!   Nor for a plain tar ([`Cost::Headers`]), whose headers are spread through the whole file.
//!
//! A listing that stopped at [`CAP`] offers "Show all", which reads the source again from the
//! start, on a thread, up to [`ALL_CAP`] entries, and counts the rest. It lasts for that
//! preview only, so the next file opens as fast as ever.
//! - **Done**: "and N more", and a note if the source ended early because it is damaged or
//!   encrypted.
//!
//! The thread wakes the window when it has news (at most every [`NEWS_EVERY`], and at each
//! change of phase), so nothing repaints on a timer. Inside an email nothing would repaint it,
//! so there every phase runs at once, before the first view returns. Threads are started
//! through [`OpenContext::background`], which tests set to run jobs inline so every phase runs
//! to the end without waiting.

use std::{
    cmp::Ordering,
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use std::{
    fs::File,
    io::{BufWriter, Write as _},
    path::{Path, PathBuf},
};

use super::{
    file_card::{self, date_text, display_size},
    locale::CivilTime,
    platform::Host,
    theme, ui_icons, Align, Bitmap, Brush, Color, Dash, Document, Frame, Measure, OpenContext, Pen, Rect, SearchHit, Seg, Selectable, Size, Steps, TextStyle, Vector, Viewport,
};
use crate::handover::CopyOutcome;
use crate::host_frame::mix;

/// Most entries shown; the rest are counted.
pub const CAP: usize = 500;

thread_local! {
    static SHOW_BACK_BUTTON: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Controls whether [`Listing`] draws the legacy floating `#2B2B2B` back button over content.
/// Modern QView chrome disables it and renders native topbar Back + breadcrumb navigation instead.
pub fn set_show_back_button(show: bool) {
    SHOW_BACK_BUTTON.with(|c| c.set(show));
}

/// Most entries shown after "Show all" (about 10 to 15 MB); the rest are counted.
pub const ALL_CAP: usize = 50_000;

/// A listing with up to this many rows opens with every folder open.
pub const OPEN_ALL_UP_TO: usize = 60;

/// One item of a listing.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    /// File size in bytes; ignored for folders.
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    /// A date already in local wall-clock time (a zip entry's), shown when `modified` is `None`.
    pub local: Option<CivilTime>,
}

/// How a source of entries ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Every entry was read.
    Complete,
    /// The source broke off: what came before is listed, the rest is not.
    Damaged,
    /// The rest of the names are encrypted.
    Encrypted,
}

/// The entries of a folder or an archive, read one at a time. Once `next` has returned
/// `None`, `end` says why.
pub trait Entries: Iterator<Item = Entry> + Send {
    fn end(&self) -> End {
        End::Complete
    }
}

/// Entries that always end complete: a folder's, or ones already read into memory.
pub struct Whole<I>(pub I);

impl<I: Iterator<Item = Entry>> Iterator for Whole<I> {
    type Item = Entry;
    fn next(&mut self) -> Option<Entry> {
        self.0.next()
    }
}

impl<I: Iterator<Item = Entry> + Send> Entries for Whole<I> {}

impl Entries for Box<dyn Entries> {
    fn end(&self) -> End {
        (**self).end()
    }
}

/// Reads a listing's source again from the start, for "Show all".
pub type Again = Arc<dyn Fn() -> Result<Box<dyn Entries>, String> + Send + Sync>;

/// What it costs to reach each entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cost {
    /// Headers read straight from the disk or a map: the first view reads the first [`CAP`],
    /// and a thread counts the rest.
    Cheap,
    /// Headers read from a map but spread through the whole file (a plain tar): the first
    /// view reads the first [`CAP`], and the rest isn't counted.
    Headers,
    /// Each entry has to be decompressed to: read on a thread from the start, and only as far
    /// as one entry past [`CAP`] (what is left isn't counted).
    Slow,
}

/// Least time between two wakes while entries come in: about seven paints a second.
pub const NEWS_EVERY: Duration = Duration::from_millis(150);

/// Throttle interval for wakes and full re-sorts while "Show all" streams large directories.
const SHOW_ALL_REBUILD_EVERY: Duration = Duration::from_millis(500);

/// A job that finds the real size of the one file in a [`single`] listing (by decompressing
/// it), giving up with `None` when the flag is set or the data is damaged.
pub type SizeJob = Box<dyn FnOnce(&AtomicBool) -> Result<u64, ()> + Send>;

/// A listing of `entries`. `kind` names the document, and `empty` is the note shown when there
/// are none. Nothing is read until the first view (or, for [`Cost::Slow`], the thread).
pub fn new(entries: impl Entries + 'static, cost: Cost, kind: &'static str, empty: &'static str, ctx: &OpenContext) -> Box<dyn Document> {
    new_with(entries, cost, kind, empty, ctx, None, None)
}

/// [`new`] for an archive whose files can be copied out: a click on a file previews it in
/// the same window (see [`Extract`]). With `again`, a listing that stops at [`CAP`] offers
/// "Show all".
pub fn new_with(
    entries: impl Entries + 'static,
    cost: Cost,
    kind: &'static str,
    empty: &'static str,
    ctx: &OpenContext,
    extract: Option<Extract>,
    again: Option<Again>,
) -> Box<dyn Document> {
    let bg = host(ctx);
    let mut doc = Listing::blank(kind, empty, bg, ctx, extract);
    // Inside an email nothing would repaint the listing as it filled in.
    doc.again = again.filter(|_| ctx.embedded_rows.is_none());
    doc.counts_rest = cost == Cost::Cheap;
    let shared = Arc::clone(&doc.shared);
    match cost {
        Cost::Cheap | Cost::Headers => doc.source = Some(Box::new(entries)),
        Cost::Slow => start(bg, move || read(entries, &shared, &mut News::new(bg.wake), CAP, false)),
    }
    Box::new(doc)
}

/// A folder listing rooted at `root`: clicking a file previews it in place, and clicking a
/// subfolder drills into it, with Back returning one level at a time.
pub fn new_folder(
    root: PathBuf,
    entries: impl Entries + 'static,
    empty: &'static str,
    ctx: &OpenContext,
    again: Option<Again>,
) -> Box<dyn Document> {
    let bg = host(ctx);
    let mut doc = Listing::blank("folder", empty, bg, ctx, None);
    if ctx.embedded_rows.is_none() {
        doc.on_network = (ctx.host.platform.on_network)(&root);
        doc.folder_root = Some(root);
        doc.ctx = Some(ctx.clone());
    }
    doc.again = again.filter(|_| ctx.embedded_rows.is_none());
    doc.counts_rest = true;
    doc.source = Some(Box::new(entries));
    Box::new(doc)
}

/// A listing of one file (what a compressed file that holds no tar holds). With `size`, the
/// size column shows "…" until the job has found it.
pub fn single(entry: Entry, size: Option<SizeJob>, kind: &'static str, ctx: &OpenContext) -> Box<dyn Document> {
    single_with(entry, size, kind, ctx, None)
}

/// [`single`] whose one file can be copied out and previewed.
pub fn single_with(entry: Entry, size: Option<SizeJob>, kind: &'static str, ctx: &OpenContext, extract: Option<Extract>) -> Box<dyn Document> {
    let bg = host(ctx);
    let mut doc = Listing::blank(kind, "", bg, ctx, extract);
    doc.late_size = size.is_some();
    let shared = Arc::clone(&doc.shared);
    shared.first.lock().unwrap_or_else(|p| p.into_inner()).push(entry);
    match size {
        Some(job) => {
            shared.phase.store(COUNTING, Relaxed);
            start(bg, move || {
                match job(&shared.stop) {
                    Ok(n) => shared.size.store(n, Relaxed),
                    Err(()) if shared.stop.load(Relaxed) => return,
                    Err(()) => shared.end.store(End::Damaged as u8, Relaxed),
                }
                shared.phase.store(DONE, Relaxed);
                (bg.wake)();
            });
        }
        None => shared.phase.store(DONE, Relaxed),
    }
    Box::new(doc)
}

/// Where [`Extract`] hands each file it finds: its name, and its data or why it can't be
/// read. An error back stops the extract.
pub type Sink<'a> = &'a mut dyn FnMut(&str, Result<&mut dyn std::io::Read, String>) -> Result<(), String>;

/// Copies files out of an archive: those `wanted` names (as [`Entry::name`] gives them), each
/// handed to the sink as it is reached, in the archive's order. A name not handed over isn't
/// in the archive (any more). An error means the archive itself can't be read. Called on the
/// window's thread for a click on a file, and on a thread of its own for "Copy to...".
/// A file over `limit` bytes is handed over as [`too_large`] rather than read.
pub type Extract = Arc<dyn Fn(&[String], u64, Sink<'_>) -> Result<(), String> + Send + Sync>;

/// Copies the one file `name` out into `out`, no more than [`INSIDE_CAP`].
pub fn extract_one(extract: &Extract, name: &str, out: &mut dyn std::io::Write) -> Result<(), String> {
    let mut found = false;
    extract(&[name.to_string()], INSIDE_CAP, &mut |_, data| {
        found = true;
        let mut out = Capped { out: &mut *out, written: 0, cap: INSIDE_CAP };
        std::io::copy(data?, &mut out).map(|_| ()).map_err(|e| unpack_error(&e))
    })?;
    if found { Ok(()) } else { Err("压缩包中已找不到此文件".to_string()) }
}

/// Largest file copied out of an archive to preview.
pub const INSIDE_CAP: u64 = 256 << 20;

/// Too large to copy out, said the same way by every archive.
pub fn too_large(limit: u64) -> String {
    if limit >= 1 << 30 {
        format!("文件过大，无法从压缩包复制（超过 {} GB）", limit >> 30)
    } else {
        format!("文件过大，无法在压缩包内直接预览（超过 {} MB）", limit >> 20)
    }
}

/// The message for a failed unpack: the cap's own message when [`Capped`] stopped it.
pub fn unpack_error(e: &std::io::Error) -> String {
    let text = e.to_string();
    if text.starts_with("文件过大") || text.starts_with("Too large") {
        text
    } else {
        format!("无法解压此文件：{text}")
    }
}

/// A writer that refuses to go past [`INSIDE_CAP`], so a file that says it is small but
/// decompresses to more (a zip bomb) stops there.
pub struct Capped<'a> {
    pub out: &'a mut dyn std::io::Write,
    pub written: u64,
    pub cap: u64,
}

impl std::io::Write for Capped<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written + buf.len() as u64 > self.cap {
            return Err(std::io::Error::other(too_large(self.cap)));
        }
        let n = self.out.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// Inside another document (an email) nothing repaints the listing as it fills in, so it is
/// read there and then (attachments are small).
fn host(ctx: &OpenContext) -> Host {
    if ctx.embedded_rows.is_some() {
        ctx.host.inline()
    } else {
        ctx.host
    }
}

/// Starts a listing's job. (No thread to be had leaves the listing at "Reading…": the
/// process is out of resources and has worse problems.)
fn start(bg: Host, job: impl FnOnce() + Send + 'static) {
    let _ = (bg.spawn)("listing", Box::new(job));
}

/// Wakes the window when a listing's thread has news, at most once per `interval`.
struct News {
    wake: fn(),
    interval: Duration,
    last: Option<Instant>,
}

impl News {
    fn new(wake: fn()) -> News {
        News { wake, interval: NEWS_EVERY, last: None }
    }

    fn with_interval(wake: fn(), interval: Duration) -> News {
        News { wake, interval, last: None }
    }

    /// Something changed: wake the window unless it was woken very recently.
    fn tell(&mut self) {
        let now = Instant::now();
        if self.last.is_none_or(|t| now.duration_since(t) >= self.interval) {
            self.last = Some(now);
            (self.wake)();
        }
    }

    /// The phase changed: always wake.
    fn now(&mut self) {
        self.last = Some(Instant::now());
        (self.wake)();
    }
}

const READING: u8 = 0;
const COUNTING: u8 = 1;
const DONE: u8 = 2;

/// What the listing's thread and its views share.
struct Shared {
    phase: AtomicU8,
    /// For a [`Cost::Slow`] source: the first entries, as the thread reads them. A
    /// [`single`] listing's one entry.
    first: Mutex<Vec<Entry>>,
    /// Entries beyond [`CAP`].
    more: AtomicUsize,
    /// Of those, the folders, and the bytes of the files whose size is known.
    more_dirs: AtomicUsize,
    more_bytes: AtomicU64,
    /// An [`End`], once done.
    end: AtomicU8,
    /// A [`single`] file's size, once found ([`u64::MAX`] until then).
    size: AtomicU64,
    /// Set when the document goes away, so the thread stops early.
    stop: AtomicBool,
    /// A [`Cost::Slow`] source had more than [`CAP`] entries, and the rest weren't counted.
    uncounted: AtomicBool,
}

impl Default for Shared {
    fn default() -> Self {
        Shared {
            phase: AtomicU8::new(READING),
            first: Mutex::new(Vec::new()),
            more: AtomicUsize::new(0),
            more_dirs: AtomicUsize::new(0),
            more_bytes: AtomicU64::new(0),
            end: AtomicU8::new(End::Complete as u8),
            size: AtomicU64::new(u64::MAX),
            stop: AtomicBool::new(false),
            uncounted: AtomicBool::new(false),
        }
    }
}

impl Shared {
    /// Counts `e`, one of the entries beyond [`CAP`]; returns how many there are now.
    fn tally(&self, e: &Entry) -> usize {
        if e.is_dir {
            self.more_dirs.fetch_add(1, Relaxed);
        } else if let Some(n) = e.size {
            self.more_bytes.fetch_add(n, Relaxed);
        }
        self.more.fetch_add(1, Relaxed) + 1
    }

    fn finish(&self, end: End) {
        self.end.store(end as u8, Relaxed);
        self.phase.store(DONE, Relaxed);
    }

    fn end(&self) -> End {
        match self.end.load(Relaxed) {
            x if x == End::Damaged as u8 => End::Damaged,
            x if x == End::Encrypted as u8 => End::Encrypted,
            _ => End::Complete,
        }
    }
}

/// The thread of a [`Cost::Slow`] listing, and of "Show all": reads the first `cap` entries
/// into `shared`, then counts the rest, or (without `count_rest`) finds only whether there
/// are more.
fn read(mut entries: impl Entries, shared: &Shared, news: &mut News, cap: usize, count_rest: bool) {
    loop {
        if shared.stop.load(Relaxed) {
            return;
        }
        let Some(e) = entries.next() else {
            shared.finish(entries.end());
            news.now();
            return;
        };
        let mut first = shared.first.lock().unwrap_or_else(|p| p.into_inner());
        first.push(e);
        if first.len() == cap {
            break;
        }
        drop(first);
        news.tell();
    }
    if count_rest {
        shared.phase.store(COUNTING, Relaxed);
        news.now();
        count(&mut entries, shared, news);
        return;
    }
    match entries.next() {
        Some(_) => {
            shared.uncounted.store(true, Relaxed);
            shared.finish(End::Complete);
        }
        None => shared.finish(entries.end()),
    }
    news.now();
}

/// Counts what is left of `entries` into `shared`, stopping early if the document goes away.
fn count(entries: &mut dyn Entries, shared: &Shared, news: &mut News) {
    while let Some(e) = entries.next() {
        if shared.stop.load(Relaxed) {
            return;
        }
        // The clock is read once every 256 entries, not for each.
        if shared.tally(&e) % 256 == 0 {
            news.tell();
        }
    }
    shared.finish(entries.end());
    news.now();
}

/// Active sort column for folder and archive listings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SortCol {
    #[default]
    Name,
    Size,
    Modified,
}

/// Shared state for an on-demand background subfolder size calculation.
struct DirSizeState {
    sizes: Mutex<HashMap<PathBuf, u64>>,
    running: AtomicBool,
    done: AtomicBool,
    capped: AtomicBool,
    stop: AtomicBool,
}

/// One line of the listing: a folder or a file, indented under the folders that hold it.
struct Row {
    /// The last part of the entry's path.
    name: String,
    depth: usize,
    is_dir: bool,
    /// A file's size in bytes; for a folder, what the files under it add up to when every entry
    /// was read or calculated on demand (else `None`). Formatted at paint time to match the active chrome units.
    size_bytes: Option<u64>,
    date: String,
    /// Sortable timestamp in seconds since Unix epoch (or monotonic civil seconds for zip local dates).
    modified_key: Option<i64>,
    /// A folder's path inside the archive ("a/b"), which keeps it open or closed when the rows
    /// are rebuilt; a file's name as the archive gives it, to copy it out by.
    path: String,
}

impl Row {
    /// What keeps a row picked while rows are rebuilt.
    fn key(&self) -> (bool, String) {
        (self.is_dir, self.path.clone())
    }
}

/// What the rows add up to: the line above the column names.
#[derive(Clone, Copy, Default)]
struct Tally {
    files: usize,
    dirs: usize,
    /// The sizes of the files that have one.
    bytes: u64,
}

struct Listing {
    /// A [`Cost::Cheap`] source, until the first view reads it.
    source: Option<Box<dyn Entries>>,
    rows: Vec<Row>,
    /// The rows shown: indexes into `rows` not inside a closed folder. Made by [`Listing::shown`].
    shown: Vec<usize>,
    /// Folders the user opened (true) or closed (false) by clicking, by path. The rest follow
    /// [`Listing::open_by_default`].
    toggled: HashMap<String, bool>,
    /// For each row, whether it is an open folder (its arrow points down).
    opens: Vec<bool>,
    tally: Tally,
    /// `rows` were made from every entry, so folders show their sizes.
    whole: bool,
    /// `rows` came from a [`Cost::Cheap`] source, read by the first view.
    cheap: bool,
    /// How many of [`Shared::first`] `rows` were made from (a cheap source's rows are made
    /// from the source itself, and this stays 0).
    read: usize,
    shared: Arc<Shared>,
    kind: &'static str,
    empty: &'static str,
    bg: Host,
    /// A [`single`] listing whose size is still being found.
    late_size: bool,
    /// Copies a file out of the archive; `None` for a folder or an archive that can't.
    extract: Option<Extract>,
    /// Disk directory for a folder listing, so clicking rows opens files/subfolders directly.
    folder_root: Option<PathBuf>,
    /// What a copied-out or folder child file is opened with.
    ctx: Option<OpenContext>,
    /// The file being previewed in the listing's place.
    inside: Option<Inside>,
    /// This preview's folder for copied-out files.
    temp: Option<PathBuf>,
    /// Files copied out so far, for their names.
    copies: usize,
    /// Rows picked with Ctrl or Shift+click for "Copy to...", by [`Row::key`] (row numbers
    /// change as rows are rebuilt).
    selected: std::collections::BTreeSet<(bool, String)>,
    /// Where a Shift+click range starts.
    anchor: Option<(bool, String)>,
    /// The "Copy to..." under way or last done.
    copy: Option<Arc<CopyJob>>,
    /// Reads the source again for "Show all"; `None` where there is no such link.
    again: Option<Again>,
    /// "Show all" was clicked: the source is being (or was) read again, up to [`ALL_CAP`].
    all: bool,
    /// While "Show all" reads, the rows already shown stay until it has read as many.
    floor: usize,
    /// The "Show all" link, as last drawn.
    show_all: Option<Rect>,
    /// A cheap source's rest is counted (not for [`Cost::Headers`]).
    counts_rest: bool,
    /// The rows were made from every entry the thread read, and those entries let go.
    settled: bool,
    /// The bar's buttons as last drawn: Copy to..., Clear, and the whole bar.
    bar: Option<(Rect, Rect, Rect)>,
    /// Row index in `rows` currently under the mouse pointer.
    hover_row: Option<usize>,
    /// Row index in `rows` currently pressed while left mouse button is held down.
    pressed_row: Option<usize>,
    /// Row index in `rows` focused via keyboard ↑/↓ navigation.
    focus_row: Option<usize>,
    /// Whether the mouse pointer is over the "显示全部" pill.
    hover_show_all: bool,
    /// Bottom multi-select bar button under the mouse pointer (`1` = copy, `2` = clear/ok).
    hover_bar: Option<u8>,
    /// Timestamp of the last full `rows()` rebuild (throttles `show_all` streaming re-sorts).
    last_rebuild: Option<Instant>,
    /// Active `Ctrl+F` query (lowercased, trimmed).
    search_query: String,
    /// Row indices (into `self.rows`) matching `search_query` in `self.shown` order.
    search_hits: Vec<usize>,
    /// Active match index into `search_hits`.
    search_active: Option<usize>,
    /// When true (and `search_query` is non-empty), only rows matching `search_query` are shown.
    search_filter_only: bool,
    /// Clickable "显示全部" reset pill in the summary strip while search-only filtering is active.
    reset_filter_rect: Option<Rect>,
    /// Whether the mouse pointer is over the search-filter reset pill.
    hover_reset_filter: bool,
    /// Active column sort and direction (default `(Name, true)` matching original `order()`).
    sort_col: SortCol,
    sort_asc: bool,
    /// Clickable column header hit rects `[Name, Size, Modified]` as last drawn.
    col_headers: Option<[Rect; 3]>,
    /// Column header currently under the mouse pointer.
    hover_col: Option<SortCol>,
    /// True if `folder_root` resides on a network share (suppresses on-demand dir-size walk).
    on_network: bool,
    /// Shared state for on-demand background subfolder size calculation.
    dir_sizes: Option<Arc<DirSizeState>>,
    /// Clickable "计算目录大小" pill on the right of the summary line (modern chrome only).
    dir_size_btn: Option<Rect>,
    /// Whether the mouse pointer is over the "计算目录大小" pill.
    hover_dir_size: bool,
}

/// A "Copy to..." in progress: the files are unpacked into a staging folder on a thread,
/// then copied out by the platform ([`super::platform::Platform::copy_out`]), which says
/// when it is done; the staging folder is deleted then.
struct CopyJob {
    state: Mutex<CopyState>,
    /// What the job made in the staging folder, deleted once the copy is over.
    made: Mutex<Made>,
    /// The listing is gone: the job also removes the listing's own temporary folder.
    gone: AtomicBool,
    temp: PathBuf,
    wake: fn(),
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum CopyState {
    Unpacking(usize),
    /// Unpacked; the folder dialog and the copy are the platform's now.
    Waiting,
    Finished(String),
    /// The selection was cleared after a finished copy, whose message stays up.
    Shown(String),
    Cancelled,
}

impl CopyJob {
    fn set(&self, state: CopyState) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = state;
        (self.wake)();
    }

    fn state(&self) -> CopyState {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The copy is over: deletes what it unpacked, and the listing's folder if it is gone.
    fn finish(&self, state: CopyState) {
        self.made.lock().unwrap_or_else(|p| p.into_inner()).clean();
        if self.gone.load(Relaxed) {
            let _ = std::fs::remove_dir(&self.temp);
        }
        self.set(state);
    }
}

/// Files and folders a "Copy to..." made, all inside its own new staging folder: the only
/// things it deletes, files first, then folders deepest first, and only when empty.
#[derive(Default)]
struct Made {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Made {
    fn clean(&mut self) {
        for f in self.files.drain(..) {
            let _ = std::fs::remove_file(f);
        }
        for d in self.dirs.drain(..).rev() {
            let _ = std::fs::remove_dir(d);
        }
    }
}

/// Bytes unpacked for one "Copy to..." at most.
pub const COPY_CAP: u64 = 4 << 30;

impl Drop for Listing {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        if let Some(ds) = &self.dir_sizes {
            ds.stop.store(true, Relaxed);
        }
        self.close_inside();
        // A copy still under way removes its staging folder (and then this one) when done.
        if let Some(job) = &self.copy {
            job.gone.store(true, Relaxed);
        }
        // Only its own folder, and only once empty: never a recursive delete.
        if let Some(t) = &self.temp {
            let _ = std::fs::remove_dir(t);
        }
    }
}

/// A file or subfolder previewed in the listing's place.
struct Inside {
    doc: Box<dyn Document>,
    /// Display name of the clicked entry (e.g. `"说明.md"` or `"docs"`), for breadcrumb navigation.
    name: String,
    /// Real on-disk path when opened from a disk folder listing; `None` for archive entries.
    disk_path: Option<PathBuf>,
    /// The temporary copy it was opened from, deleted when it closes (empty for disk folders).
    file: PathBuf,
    /// Where the listing was scrolled, to go back to.
    back: Viewport,
    /// The Back button, as last drawn.
    button: Rect,
}

impl Listing {
    fn blank(kind: &'static str, empty: &'static str, bg: Host, ctx: &OpenContext, extract: Option<Extract>) -> Listing {
        // Inside an email a click doesn't reach the listing: nothing is copied out there.
        let extract = extract.filter(|_| ctx.embedded_rows.is_none());
        Listing {
            source: None,
            rows: Vec::new(),
            shown: Vec::new(),
            toggled: HashMap::new(),
            opens: Vec::new(),
            tally: Tally::default(),
            whole: false,
            cheap: false,
            read: 0,
            shared: Arc::new(Shared::default()),
            kind,
            empty,
            bg,
            late_size: false,
            ctx: extract.as_ref().map(|_| ctx.clone()),
            extract,
            folder_root: None,
            inside: None,
            temp: None,
            copies: 0,
            selected: Default::default(),
            anchor: None,
            copy: None,
            bar: None,
            again: None,
            all: false,
            floor: 0,
            show_all: None,
            counts_rest: true,
            settled: false,
            hover_row: None,
            pressed_row: None,
            focus_row: None,
            hover_show_all: false,
            hover_bar: None,
            last_rebuild: None,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_active: None,
            search_filter_only: false,
            reset_filter_rect: None,
            hover_reset_filter: false,
            sort_col: SortCol::Name,
            sort_asc: true,
            col_headers: None,
            hover_col: None,
            on_network: false,
            dir_sizes: None,
            dir_size_btn: None,
            hover_dir_size: false,
        }
    }

    /// Clears transient pointer hover and press visual states.
    fn clear_hover_and_press(&mut self) {
        self.hover_row = None;
        self.pressed_row = None;
        self.hover_show_all = false;
        self.hover_bar = None;
        self.hover_col = None;
        self.hover_reset_filter = false;
        self.hover_dir_size = false;
    }

    /// True if row `at` reacts to a plain click (directory toggle/drill-in or openable file).
    fn row_clickable(&self, at: usize) -> bool {
        self.rows.get(at).is_some_and(|r| r.is_dir || self.opens_files())
    }

    /// Closes the file being previewed, if any, and deletes its temporary copy (never touches
    /// real disk files opened from a folder listing, where `inside.file` is empty).
    fn close_inside(&mut self) {
        self.clear_hover_and_press();
        if let Some(inside) = self.inside.take() {
            // The document (and any map of the file) goes first, then any temporary copy it was opened from.
            drop(inside.doc);
            if !inside.file.as_os_str().is_empty() {
                if std::fs::remove_file(&inside.file).is_ok() {
                    if let Some(folder) = inside.file.parent() {
                        let _ = std::fs::remove_dir(folder);
                    }
                }
            }
        }
    }

    /// The row shown at window height `y`, if any.
    fn row_at(&self, vp: &Viewport, m: &dyn Measure, y: i32) -> Option<usize> {
        let Layout { row_h, top, .. } = self.layout(vp, m);
        let y = y + vp.scroll_y - top;
        if y < 0 {
            return None;
        }
        self.shown.get((y / row_h) as usize).copied()
    }

    /// True if a click on a file row opens it.
    fn opens_files(&self) -> bool {
        (self.extract.is_some() || self.folder_root.is_some()) && !self.late_size
    }

    /// A folder of this preview's own in the temporary folder, made on first use.
    fn temp_dir(&mut self) -> Result<PathBuf, String> {
        if let Some(t) = &self.temp {
            return Ok(t.clone());
        }
        static N: AtomicUsize = AtomicUsize::new(0);
        let mut err = None;
        for _ in 0..16 {
            let dir = std::env::temp_dir().join(format!("qlite-archive-{}-{}", std::process::id(), N.fetch_add(1, Relaxed)));
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    self.temp = Some(dir.clone());
                    return Ok(dir);
                }
                Err(e) => err = Some(e),
            }
        }
        Err(format!("无法复制此文件：{}", err.map(|e| e.to_string()).unwrap_or_default()))
    }

    /// Copies file row `at` out and opens it in the listing's place. A file that can't be
    /// copied opens as its File card, saying why.
    fn open_inside(&mut self, at: usize, vp: &Viewport) {
        let row = &self.rows[at];
        let (name, path) = (row.name.clone(), row.path.clone());
        self.copies += 1;
        let result = self.temp_dir().and_then(|dir| {
            // Each copy in a folder of its own, under (a safe form of) its own name, so a File
            // card or a window title shows the name it has in the archive.
            let folder = dir.join(self.copies.to_string());
            std::fs::create_dir(&folder).map_err(|e| format!("无法复制此文件：{e}"))?;
            let file = folder.join(safe_name(&name));
            // create_new: never write over (or later delete) a file this preview did not make.
            let f = File::options().write(true).create_new(true).open(&file).map_err(|e| format!("无法复制此文件：{e}"))?;
            let mut w = BufWriter::new(f);
            let extract = self.extract.as_ref().ok_or("此压缩包不支持直接打开内部文件")?;
            let copied = extract_one(extract, &path, &mut w).and_then(|()| w.flush().map_err(|e| format!("无法复制此文件：{e}")));
            drop(w);
            match copied {
                Ok(()) => Ok(file),
                Err(e) => {
                    let _ = std::fs::remove_file(&file);
                    let _ = std::fs::remove_dir(&folder);
                    Err(e)
                }
            }
        });
        let ctx = self.ctx.as_ref().expect("a context wherever files can be copied out");
        let (doc, file) = match result {
            Ok(file) => (super::open(&file, ctx), file),
            Err(reason) => (file_card::not_on_disk(Path::new(&name), &reason), PathBuf::new()),
        };
        self.clear_hover_and_press();
        self.inside = Some(Inside { doc, name, disk_path: None, file, back: *vp, button: Rect::new(0, 0, 0, 0) });
    }

    /// Activates row `at`: opens/drills into disk folder items, extracts/opens archive files,
    /// or expands/collapses archive folders.
    fn activate_row(&mut self, at: usize, vp: &Viewport) -> Option<Viewport> {
        let row = self.rows.get(at)?;
        if let Some(root) = &self.folder_root {
            let name = row.name.clone();
            let child = root.join(&row.path);
            let ctx = self.ctx.as_ref().expect("a context wherever folder entries can be opened");
            let doc = super::open(&child, ctx);
            self.clear_hover_and_press();
            self.inside = Some(Inside { doc, name, disk_path: Some(child), file: PathBuf::new(), back: *vp, button: Rect::new(0, 0, 0, 0) });
            return Some(vp.scrolled(0, 0));
        }
        if !row.is_dir {
            if !self.opens_files() {
                return None;
            }
            self.open_inside(at, vp);
            return Some(vp.scrolled(0, 0));
        }
        let open = !self.opens[at];
        let path = row.path.clone();
        self.pressed_row = None;
        self.toggled.insert(path, open);
        self.shown();
        Some(*vp)
    }
}

impl Listing {
    /// Ctrl+click (`range` false) adds or removes row `at`; Shift+click picks the rows shown
    /// from the last one clicked to `at`.
    fn pick(&mut self, at: usize, range: bool) {
        let key = self.rows[at].key();
        if let Some(CopyState::Shown(_) | CopyState::Cancelled) = self.copy.as_ref().map(|j| j.state()) {
            self.copy = None;
        }
        let from = self.anchor.as_ref().and_then(|a| self.shown.iter().position(|&i| self.rows[i].key() == *a));
        match (range, from, self.shown.iter().position(|&i| i == at)) {
            (true, Some(from), Some(to)) => {
                self.selected.clear();
                for &i in &self.shown[from.min(to)..=from.max(to)] {
                    self.selected.insert(self.rows[i].key());
                }
            }
            _ => {
                if !self.selected.remove(&key) {
                    self.selected.insert(key.clone());
                }
                self.anchor = Some(key);
            }
        }
    }

    /// What "Copy to..." unpacks: each picked file under its own name, and every file listed
    /// under each picked folder under its path from that folder (the folder's name first).
    fn copy_plan(&self) -> Vec<(String, Vec<String>)> {
        let mut plan = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (i, r) in self.rows.iter().enumerate() {
            if !self.selected.contains(&r.key()) {
                continue;
            }
            if !r.is_dir {
                if seen.insert(r.path.clone()) {
                    plan.push((r.path.clone(), vec![safe_name(&r.name)]));
                }
                continue;
            }
            // A folder's rows follow it, deeper, up to the next row as shallow as it.
            for c in self.rows[i + 1..].iter().take_while(|c| c.depth > r.depth).filter(|c| !c.is_dir) {
                if seen.insert(c.path.clone()) {
                    let rel: Vec<String> = parts(&c.path).get(r.depth..).unwrap_or_default().iter().map(|p| safe_name(p)).collect();
                    if !rel.is_empty() {
                        plan.push((c.path.clone(), rel));
                    }
                }
            }
        }
        plan
    }

    /// "Copy to...": unpacks the picked files into a new staging folder on a thread, then
    /// hands them to the platform to copy where the user says.
    fn start_copy(&mut self) {
        let Some(extract) = self.extract.clone() else { return };
        let plan = self.copy_plan();
        let items = self.selected.len();
        let staging = self.temp_dir().and_then(|dir| {
            self.copies += 1;
            let staging = dir.join(format!("out-{}", self.copies));
            std::fs::create_dir(&staging).map(|()| (dir, staging)).map_err(|e| format!("无法解压文件：{e}"))
        });
        let (temp, staging) = match staging {
            Ok(s) => s,
            Err(e) => {
                let job = CopyJob::new(PathBuf::new(), self.bg.wake, Made::default());
                job.set(CopyState::Shown(e));
                self.copy = Some(Arc::new(job));
                return;
            }
        };
        let job = Arc::new(CopyJob::new(temp, self.bg.wake, Made { files: Vec::new(), dirs: vec![staging.clone()] }));
        job.set(CopyState::Unpacking(plan.len()));
        self.copy = Some(Arc::clone(&job));
        let platform = self.bg.platform;
        start(self.bg, move || {
            let (files, skipped) = match unpack(&extract, &plan, &staging, &job) {
                Ok(done) => done,
                Err(e) => return job.finish(CopyState::Finished(format!("无法解压文件：{e}"))),
            };
            let note = match skipped.as_slice() {
                [] => String::new(),
                [one] => format!("。未复制：{one}"),
                [first, rest @ ..] => format!("。有 {} 项未复制，例如 {first}", rest.len() + 1),
            };
            if files == 0 {
                return job.finish(CopyState::Finished(format!("未复制任何文件{note}")));
            }
            // The Preview moved on while unpacking: no folder dialog for a file no longer
            // shown (whose Mark-of-the-Web the Helper may no longer know).
            if job.gone.load(Relaxed) {
                return job.finish(CopyState::Cancelled);
            }
            job.set(CopyState::Waiting);
            (platform.copy_out)(&staging, items, Box::new(move |outcome| match outcome {
                CopyOutcome::Done(text) => job.finish(CopyState::Finished(format!("{text}{note}"))),
                CopyOutcome::Failed(text) => job.finish(CopyState::Finished(text)),
                CopyOutcome::Cancelled => job.finish(CopyState::Cancelled),
            }));
        });
    }
}

impl CopyJob {
    fn new(temp: PathBuf, wake: fn(), made: Made) -> CopyJob {
        CopyJob { state: Mutex::new(CopyState::Waiting), made: Mutex::new(made), gone: AtomicBool::new(false), temp, wake }
    }
}

/// Unpacks the files of `plan` into `staging`, each at its path there. Returns how many were
/// unpacked, and the ones that couldn't be, with why.
fn unpack(extract: &Extract, plan: &[(String, Vec<String>)], staging: &Path, job: &CopyJob) -> Result<(usize, Vec<String>), String> {
    let names: Vec<String> = plan.iter().map(|(n, _)| n.clone()).collect();
    let (mut files, mut total, mut skipped) = (0usize, 0u64, Vec::new());
    extract(&names, COPY_CAP, &mut |name, data| {
        let Some((_, rel)) = plan.iter().find(|(n, _)| n == name) else { return Ok(()) };
        let shown = rel.join("/");
        let data = match data {
            Ok(d) => d,
            Err(why) => {
                skipped.push(format!("{shown} ({why})"));
                return Ok(());
            }
        };
        let Some((leaf, folders)) = rel.split_last() else { return Ok(()) };
        let mut dir = staging.to_path_buf();
        for part in folders {
            dir = dir.join(part);
            // The staging folder is new: a folder already there was made by this copy.
            match std::fs::create_dir(&dir) {
                Ok(()) => job.made.lock().unwrap_or_else(|p| p.into_inner()).dirs.push(dir.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        // create_new: never over a file this copy did not make (two files of one name get " (2)").
        let made = (1..100).find_map(|n| {
            let p = dir.join(crate::copy_out::numbered(leaf, n));
            File::options().write(true).create_new(true).open(&p).ok().map(|f| (p, f))
        });
        let Some((path, f)) = made else { return Err(format!("无法解压 {shown}")) };
        job.made.lock().unwrap_or_else(|p| p.into_inner()).files.push(path);
        let mut w = BufWriter::new(f);
        let mut out = Capped { out: &mut w, written: 0, cap: COPY_CAP - total.min(COPY_CAP) };
        let copied = std::io::copy(data, &mut out).and_then(|_| out.flush());
        total += out.written;
        match copied {
            Ok(()) => files += 1,
            Err(e) => skipped.push(format!("{shown} ({})", unpack_error(&e))),
        }
        Ok(())
    })?;
    Ok((files, skipped))
}

/// `name` made safe to create on Windows: letters, digits and a few marks kept, anything
/// else (`:`, `\`, control characters) turned into `_`, no trailing dots or spaces, and no
/// device name (CON, NUL, COM1...).
pub(crate) fn safe_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || " -_.()[],+&'!#$%@~".contains(c) { c } else { '_' })
        .take(120)
        .collect();
    while s.ends_with(['.', ' ']) {
        s.pop();
    }
    let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if s.is_empty() || s.starts_with(' ') || is_device(&stem) {
        s.insert(0, '_');
    }
    s
}

/// Whether `stem` (upper case, before any dot) is a name Windows keeps for a device: CON,
/// PRN, AUX, NUL, CONIN$, CONOUT$, and COM or LPT with one digit, superscript ¹²³ included.
fn is_device(stem: &str) -> bool {
    let numbered = ["COM", "LPT"].iter().any(|p| {
        let mut rest = stem.strip_prefix(p).unwrap_or("").chars();
        matches!((rest.next(), rest.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
    });
    numbered || ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem)
}

/// The parts of an entry's path. Archives made on Windows may use backslashes.
fn parts(name: &str) -> Vec<&str> {
    name.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect()
}

/// Tree order: at each level folders first, then by name ignoring case. A path that is a
/// folder of the other comes first.
fn order(a: &(Vec<&str>, bool), b: &(Vec<&str>, bool)) -> Ordering {
    for i in 0.. {
        match (a.0.get(i), b.0.get(i)) {
            (None, None) => return b.1.cmp(&a.1),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x == y => {}
            (Some(x), Some(y)) => {
                let a_dir = i + 1 < a.0.len() || a.1;
                let b_dir = i + 1 < b.0.len() || b.1;
                return b_dir.cmp(&a_dir).then_with(|| x.to_lowercase().cmp(&y.to_lowercase())).then_with(|| x.cmp(y));
            }
        }
    }
    Ordering::Equal
}

fn date(e: &Entry) -> String {
    match (e.modified, e.local) {
        (Some(t), _) => date_text(t),
        (None, Some(c)) => format!("{:04}-{:02}-{:02} {:02}:{:02}", c.year, c.month, c.day, c.hour, c.minute),
        (None, None) => String::new(),
    }
}

fn civil_secs(c: CivilTime) -> i64 {
    let y = c.year - i64::from(c.month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = c.month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + c.day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + c.hour as i64 * 3600 + c.minute as i64 * 60
}

fn entry_timestamp(e: &Entry) -> Option<i64> {
    match (e.modified, e.local) {
        (Some(t), _) => Some(match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(err) => -(err.duration().as_secs() as i64),
        }),
        (None, Some(c)) => Some(civil_secs(c)),
        (None, None) => None,
    }
}

fn cmp_name(a: &Row, b: &Row) -> Ordering {
    a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name))
}

fn cmp_row(a: &Row, b: &Row, col: SortCol, asc: bool) -> Ordering {
    // Folders always stay above files regardless of sort column or direction.
    b.is_dir.cmp(&a.is_dir).then_with(|| match col {
        SortCol::Name => {
            let o = cmp_name(a, b);
            if asc { o } else { o.reverse() }
        }
        SortCol::Size => match (a.size_bytes, b.size_bytes) {
            (Some(sa), Some(sb)) => {
                let o = sa.cmp(&sb);
                (if asc { o } else { o.reverse() }).then_with(|| cmp_name(a, b))
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => cmp_name(a, b),
        },
        SortCol::Modified => match (a.modified_key, b.modified_key) {
            (Some(ta), Some(tb)) => {
                let o = ta.cmp(&tb);
                (if asc { o } else { o.reverse() }).then_with(|| cmp_name(a, b))
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => cmp_name(a, b),
        },
    })
}

/// Tree-aware sort: keeps every folder's subtree intact underneath it while sorting siblings at
/// each depth (folders always above files). Fast-paths flat listings with zero extra copies.
fn sort_rows_tree(rows: Vec<Row>, col: SortCol, asc: bool) -> Vec<Row> {
    if rows.len() <= 1 {
        return rows;
    }
    let base_depth = rows[0].depth;
    if rows.iter().all(|r| r.depth == base_depth) {
        let mut flat = rows;
        flat.sort_by(|a, b| cmp_row(a, b, col, asc));
        return flat;
    }
    let mut groups: Vec<Vec<Row>> = Vec::new();
    for row in rows {
        if row.depth == base_depth || groups.is_empty() {
            groups.push(vec![row]);
        } else {
            groups.last_mut().unwrap().push(row);
        }
    }
    for g in &mut groups {
        if g.len() > 2 {
            let children = g.split_off(1);
            let sorted_children = sort_rows_tree(children, col, asc);
            g.extend(sorted_children);
        }
    }
    groups.sort_by(|a, b| cmp_row(&a[0], &b[0], col, asc));
    let total: usize = groups.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for g in groups {
        out.extend(g);
    }
    out
}

/// The rows of `entries` as a tree: each folder once, above what it holds, whether or not
/// the archive has an entry of its own for it. `complete` (every entry was read) lets
/// folders show the size of what they hold.
fn rows(entries: &[Entry], complete: bool) -> (Vec<Row>, Tally) {
    let mut keyed: Vec<((Vec<&str>, bool), &Entry)> = entries.iter().map(|e| ((parts(&e.name), e.is_dir), e)).collect();
    keyed.sort_by(|a, b| order(&a.0, &b.0));
    let mut rows: Vec<Row> = Vec::with_capacity(keyed.len());
    let mut sizes: Vec<Option<u64>> = Vec::with_capacity(keyed.len());
    let mut tally = Tally::default();
    // The folders the last row is in: their path parts and row index.
    let mut open: Vec<(&str, usize)> = Vec::new();
    for ((p, is_dir), e) in &keyed {
        if p.is_empty() {
            continue; // "/" or "./": nothing to show
        }
        let folders = if *is_dir { &p[..] } else { &p[..p.len() - 1] };
        let same = open.iter().zip(folders).take_while(|((a, _), b)| a == *b).count();
        open.truncate(same);
        for (k, part) in folders.iter().enumerate().skip(same) {
            let own = *is_dir && k + 1 == folders.len();
            open.push((part, rows.len()));
            tally.dirs += 1;
            sizes.push(Some(0));
            let path = folders[..=k].join("/");
            rows.push(Row {
                name: part.to_string(),
                depth: open.len() - 1,
                is_dir: true,
                size_bytes: None,
                date: if own { date(e) } else { String::new() },
                modified_key: if own { entry_timestamp(e) } else { None },
                path,
            });
        }
        if *is_dir {
            continue;
        }
        tally.files += 1;
        let size = e.size;
        if let Some(n) = size {
            tally.bytes += n;
            for &(_, at) in &open {
                if let Some(total) = &mut sizes[at] {
                    *total += n;
                }
            }
        } else {
            for &(_, at) in &open {
                sizes[at] = None;
            }
        }
        sizes.push(size);
        rows.push(Row {
            name: p[p.len() - 1].to_string(),
            depth: open.len(),
            is_dir: false,
            size_bytes: None,
            date: date(e),
            modified_key: entry_timestamp(e),
            path: e.name.clone(),
        });
    }
    for (row, size) in rows.iter_mut().zip(sizes) {
        row.size_bytes = size.filter(|_| complete || !row.is_dir);
    }
    (rows, tally)
}

impl Listing {
    fn filter_active(&self) -> bool {
        self.search_filter_only && !self.search_query.is_empty()
    }

    fn hit_col_header(&self, x: i32, y: i32) -> Option<SortCol> {
        let [name, size, modified] = self.col_headers?;
        if inside(name, x, y) {
            Some(SortCol::Name)
        } else if inside(size, x, y) {
            Some(SortCol::Size)
        } else if inside(modified, x, y) {
            Some(SortCol::Modified)
        } else {
            None
        }
    }

    fn apply_dir_sizes_to_rows(&mut self) -> bool {
        let (Some(root), Some(ds)) = (&self.folder_root, &self.dir_sizes) else {
            return false;
        };
        let map = ds.sizes.lock().unwrap_or_else(|p| p.into_inner());
        if map.is_empty() {
            return false;
        }
        let mut changed = false;
        for r in &mut self.rows {
            if r.is_dir && r.depth == 0 {
                let p = root.join(&r.path);
                if let Some(&sz) = map.get(&p) {
                    if r.size_bytes != Some(sz) {
                        r.size_bytes = Some(sz);
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    fn sync_dir_sizes(&mut self) {
        if self.apply_dir_sizes_to_rows() && self.sort_col == SortCol::Size {
            self.apply_sort();
        }
    }

    fn apply_sort(&mut self) {
        let rows = std::mem::take(&mut self.rows);
        self.rows = sort_rows_tree(rows, self.sort_col, self.sort_asc);
        self.hover_row = None;
        self.pressed_row = None;
        self.focus_row = None;
        self.shown();
    }

    fn toggle_sort(&mut self, col: SortCol) {
        if self.sort_col == col {
            self.sort_asc = !self.sort_asc;
        } else {
            self.sort_col = col;
            // Name defaults ascending (A->Z); Size and Modified default descending (largest / newest first).
            self.sort_asc = matches!(col, SortCol::Name);
        }
        self.apply_sort();
    }

    fn start_dir_sizes(&mut self) {
        let Some(root) = self.folder_root.clone() else { return };
        if self.on_network {
            return;
        }
        if self.dir_sizes.as_ref().is_some_and(|ds| ds.running.load(Relaxed)) {
            return;
        }
        let dirs: Vec<PathBuf> = self
            .rows
            .iter()
            .filter(|r| r.is_dir && r.depth == 0)
            .map(|r| root.join(&r.path))
            .collect();
        if dirs.is_empty() {
            return;
        }
        let state = Arc::new(DirSizeState {
            sizes: Mutex::new(HashMap::new()),
            running: AtomicBool::new(true),
            done: AtomicBool::new(false),
            capped: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        self.dir_sizes = Some(Arc::clone(&state));
        self.hover_dir_size = false;
        self.dir_size_btn = None;
        let wake = self.bg.wake;
        start(self.bg, move || {
            let capped = super::folder::compute_dir_sizes(dirs, &state.sizes, &state.stop, wake);
            state.capped.store(capped, Relaxed);
            state.running.store(false, Relaxed);
            state.done.store(true, Relaxed);
            wake();
        });
    }

    /// Brings `rows` up to date with the source: the first view reads a cheap one; each view
    /// takes what the thread of a slow one has read since the last.
    fn catch_up(&mut self) {
        if let Some(mut source) = self.source.take() {
            let first: Vec<Entry> = source.by_ref().take(CAP).collect();
            let next = if first.len() < CAP { None } else { source.next() };
            (self.rows, self.tally) = rows(&first, next.is_none() && source.end() == End::Complete);
            self.apply_dir_sizes_to_rows();
            if (self.sort_col, self.sort_asc) != (SortCol::Name, true) {
                let r = std::mem::take(&mut self.rows);
                self.rows = sort_rows_tree(r, self.sort_col, self.sort_asc);
            }
            self.shown();
            self.cheap = true;
            let shared = &self.shared;
            match next {
                None => shared.finish(source.end()),
                Some(_) if !self.counts_rest => {
                    shared.uncounted.store(true, Relaxed);
                    shared.finish(End::Complete);
                }
                Some(e) => {
                    shared.tally(&e);
                    shared.phase.store(COUNTING, Relaxed);
                    let shared = Arc::clone(shared);
                    let wake = self.bg.wake;
                    start(self.bg, move || count(&mut *source, &shared, &mut News::new(wake)));
                }
            }
            return;
        }
        if self.cheap {
            self.sync_dir_sizes();
            return;
        }
        let shared = Arc::clone(&self.shared);
        let mut first = shared.first.lock().unwrap_or_else(|p| p.into_inner());
        // The rows were made from every entry read, after the thread was done with them.
        if self.settled {
            drop(first);
        } else {
            let phase = shared.phase.load(Relaxed);
            let done = phase == DONE;
            let complete = done && shared.more.load(Relaxed) == 0 && !shared.uncounted.load(Relaxed) && shared.end() == End::Complete;
            // Rebuilt when entries came in, and once more at the end, for the folders' sizes.
            // While "Show all" streams large directories, throttle full re-sort/row-rebuilds to at
            // most once every 500ms (plus immediately once streaming finishes).
            let behind = first.len() < self.floor && phase == READING;
            let throttled = self.all
                && phase == READING
                && self.last_rebuild.is_some_and(|t| t.elapsed() < SHOW_ALL_REBUILD_EVERY);
            if !behind && !throttled && (first.len() != self.read || complete != self.whole) {
                self.read = first.len();
                self.whole = complete;
                (self.rows, self.tally) = rows(&first, complete);
                self.apply_dir_sizes_to_rows();
                if (self.sort_col, self.sort_asc) != (SortCol::Name, true) {
                    let r = std::mem::take(&mut self.rows);
                    self.rows = sort_rows_tree(r, self.sort_col, self.sort_asc);
                }
                self.shown();
                self.last_rebuild = Some(Instant::now());
            }
            // Once read (and counted) for good, the entries are only kept as rows. (Not for a
            // single file, whose row gets its size below.)
            if done && !self.late_size {
                self.settled = true;
                *first = Vec::new();
            }
            drop(first);
        }
        if self.late_size && self.shared.phase.load(Relaxed) == DONE {
            self.late_size = false;
            if let (Some(row), n) = (self.rows.iter_mut().find(|r| !r.is_dir), self.shared.size.load(Relaxed)) {
                row.size_bytes = (n != u64::MAX).then_some(n);
                self.tally.bytes = if n == u64::MAX { 0 } else { n };
            }
        }
        self.sync_dir_sizes();
    }

    /// True if the listing stopped short of the source's end and can read it all.
    fn can_show_all(&self) -> bool {
        let shared = &self.shared;
        self.again.is_some() && !self.all && (shared.uncounted.load(Relaxed) || shared.more.load(Relaxed) > 0)
    }

    /// "Show all": reads the source again from the start, on a thread, up to [`ALL_CAP`]
    /// entries, and counts the rest. The rows shown stay until it has read past them.
    fn show_all(&mut self) {
        let Some(again) = self.again.clone() else { return };
        self.shared.stop.store(true, Relaxed);
        let shared = Arc::new(Shared::default());
        self.shared = Arc::clone(&shared);
        self.all = true;
        self.cheap = false;
        self.source = None;
        // The rows shown came from the first CAP entries (a listing that can show all has more).
        self.floor = CAP;
        self.read = 0;
        self.whole = false;
        self.show_all = None;
        self.settled = false;
        self.last_rebuild = None;
        self.clear_hover_and_press();
        let wake = self.bg.wake;
        start(self.bg, move || match again() {
            Ok(entries) => read(entries, &shared, &mut News::with_interval(wake, SHOW_ALL_REBUILD_EVERY), ALL_CAP, true),
            Err(_) => {
                shared.finish(End::Damaged);
                wake();
            }
        });
    }

    /// Whether a folder starts open: every folder of a listing that fits on a screen or two;
    /// in a longer one only the top level (and the one folder at the top, if everything is in
    /// one), so a big archive opens as a short list of folders. For a disk folder listing,
    /// subfolders are entered by clicking, so their arrow points right.
    fn open_by_default(&self, row: &Row, roots: usize) -> bool {
        if self.folder_root.is_some() {
            return false;
        }
        self.rows.len() <= OPEN_ALL_UP_TO || (roots == 1 && row.depth == 0)
    }

    fn is_open(&self, row: &Row, roots: usize) -> bool {
        self.toggled.get(&row.path).copied().unwrap_or_else(|| self.open_by_default(row, roots))
    }

    /// Recomputes [`Listing::shown`] from the rows, which folders are open, and any active
    /// search-only row filter.
    fn shown(&mut self) {
        let roots = self.rows.iter().filter(|r| r.depth == 0).count();
        self.opens = self.rows.iter().map(|r| r.is_dir && self.is_open(r, roots)).collect();
        let shown = if self.filter_active() {
            self.rows
                .iter()
                .enumerate()
                .filter_map(|(i, r)| r.name.to_lowercase().contains(&self.search_query).then_some(i))
                .collect()
        } else {
            let mut v = Vec::with_capacity(self.rows.len());
            // Rows deeper than this are inside a closed folder.
            let mut closed_below = usize::MAX;
            for (i, r) in self.rows.iter().enumerate() {
                if r.depth > closed_below {
                    continue;
                }
                closed_below = usize::MAX;
                v.push(i);
                if r.is_dir && !self.is_open(r, roots) {
                    closed_below = r.depth;
                }
            }
            v
        };
        self.shown = shown;
        if self.hover_row.is_some_and(|at| !self.shown.contains(&at)) {
            self.hover_row = None;
        }
        if self.pressed_row.is_some_and(|at| !self.shown.contains(&at)) {
            self.pressed_row = None;
        }
        if self.focus_row.is_some_and(|at| !self.shown.contains(&at)) {
            self.focus_row = None;
        }
        if !self.search_query.is_empty() {
            self.rebuild_search_hits();
        } else {
            self.search_hits.clear();
        }
    }

    fn rebuild_search_hits(&mut self) {
        self.search_hits.clear();
        if self.search_query.is_empty() {
            return;
        }
        for &at in &self.shown {
            if let Some(r) = self.rows.get(at) {
                if r.name.to_lowercase().contains(&self.search_query) {
                    self.search_hits.push(at);
                }
            }
        }
    }

    /// The line above the column names: how many files and folders, and their size.
    fn summary(&self) -> String {
        let more = self.shared.more.load(Relaxed);
        let more_dirs = self.shared.more_dirs.load(Relaxed).min(more);
        let counting = self.shared.phase.load(Relaxed) != DONE;
        let uncounted = self.shared.uncounted.load(Relaxed);
        let plus = if (counting && more > 0) || uncounted { "+" } else { "" };
        let files = self.tally.files + more - more_dirs;
        let dirs = self.tally.dirs + more_dirs;
        let mut s = match (files, dirs) {
            (0, d) if d > 0 => format!("{d}{plus} 个文件夹"),
            (f, 0) => format!("{f}{plus} 个文件"),
            (f, d) => format!("{f}{plus} 个文件，{d}{plus} 个文件夹"),
        };
        let bytes = self.tally.bytes + self.shared.more_bytes.load(Relaxed);
        if bytes > 0 && !self.late_size {
            s = format!("{s}，{}{plus}", display_size(bytes));
        }
        s
    }

    fn empty_text(&self) -> &str {
        match self.empty {
            "This folder is empty" => "此文件夹为空",
            "This archive is empty" | "This zip file is empty" => "此压缩包为空",
            "This disc image is empty" => "此光盘镜像为空",
            other => other,
        }
    }

    /// The line after the entries, if any.
    fn footer(&self) -> Option<String> {
        if self.filter_active() {
            return self.shown.is_empty().then(|| "没有匹配的项目".to_string());
        }
        let more = self.shared.more.load(Relaxed);
        let some = !self.rows.is_empty();
        match self.shared.phase.load(Relaxed) {
            READING => Some("正在读取\u{2026}".to_string()),
            COUNTING if self.late_size => None,
            COUNTING if more > 0 => Some(format!("另外还有 {more}+ 项")),
            COUNTING => Some("正在读取\u{2026}".to_string()),
            _ => match self.shared.end() {
                End::Damaged if some => Some(format!("{}压缩包剩余部分已损坏", and_more(more))),
                End::Damaged => Some("此压缩包已损坏".to_string()),
                End::Encrypted if some => Some(format!("{}压缩包剩余文件名已加密", and_more(more))),
                End::Encrypted => Some("压缩包文件名已加密，无法列出".to_string()),
                End::Complete if self.shared.uncounted.load(Relaxed) => Some("另外还有更多项".to_string()),
                End::Complete if more > 0 => Some(format!("另外还有 {more} 项")),
                End::Complete if !some => Some(self.empty_text().to_string()),
                End::Complete => None,
            },
        }
    }
}

/// The link at the end of a listing that stopped at [`CAP`].
const SHOW_ALL: &str = "显示全部";

/// "另外还有 N 项，" ahead of a note, when there are more.
fn and_more(more: usize) -> String {
    if more > 0 {
        format!("另外还有 {more} 项，")
    } else {
        String::new()
    }
}

impl Document for Listing {
    fn kind(&self) -> &'static str {
        match &self.inside {
            Some(i) => i.doc.kind(),
            None => self.kind,
        }
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        if let Some(inside) = &mut self.inside {
            let mut f = inside.doc.view(vp, m);
            if inside.doc.in_subview() || !SHOW_BACK_BUTTON.with(std::cell::Cell::get) {
                // Modern QView chrome owns topbar Back + breadcrumbs, or an inner listing drew its own Back button.
                inside.button = Rect::new(0, 0, 0, 0);
            } else if !vp.text_only {
                inside.button = back_button(&mut f, vp, m);
            }
            return f;
        }
        self.catch_up();
        let filter_active = self.filter_active();
        let footer = self.footer();
        let show_all = !filter_active && self.can_show_all();
        self.show_all = None;
        self.col_headers = None;
        self.reset_filter_rect = None;
        self.dir_size_btn = None;
        let pal = theme::palette();
        let ui = theme::ui_colors();
        let colors = theme::surround();
        let bg = pal.paper;
        let style = TextStyle::sized(vp.px(13)).colored(pal.text);
        let dir_style = TextStyle { bold: true, ..style };
        let dim = style.colored(pal.soft);
        let Layout { pad, row_h, top } = self.layout(vp, m);
        let chevron_w = vp.px(18);
        let date_w = m.text_width("0000-00-00 00:00", &dim) + vp.px(4);
        let size_w = m.text_width("000.0 KB", &dim) + vp.px(4);
        let gap = vp.px(16);
        let date_x = (vp.width - pad - chevron_w - date_w).max(pad);
        let size_x = (date_x - gap - size_w).max(pad);
        let name_w = (size_x - gap - pad).max(0);
        let indent = vp.px(20);
        let has_dirs = self.rows.iter().any(|r| r.is_dir);
        let arrow_w = if has_dirs && !filter_active { vp.px(16) } else { 0 };
        let icon_w = vp.px(20);
        let icon_gap = vp.px(8);
        let dark = theme::is_dark();
        let rule = ui.border;
        let divider = mix(bg, ui.border, 0.35);
        let stroke_w = vp.px(1).max(1) as f32;

        // A finished copy clears the picks; its message stays in the bar until the next click.
        let state = self.copy.as_ref().map(|j| j.state());
        if let (Some(CopyState::Finished(text)), Some(job)) = (&state, &self.copy) {
            self.selected.clear();
            self.anchor = None;
            *job.state.lock().unwrap_or_else(|p| p.into_inner()) = CopyState::Shown(text.clone());
        }
        let state = self.copy.as_ref().map(|j| j.state());
        let bar_text = match &state {
            Some(CopyState::Unpacking(n)) => Some(format!("正在解压 {n} 个文件\u{2026}")),
            Some(CopyState::Waiting) => Some("请选择目标文件夹\u{2026}".to_string()),
            Some(CopyState::Shown(text)) if self.selected.is_empty() => Some(text.clone()),
            _ if !self.selected.is_empty() => Some(format!("已选 {} 项", self.selected.len())),
            _ => None,
        };
        let bar_h = if bar_text.is_some() && !vp.text_only { (row_h + vp.px(18)).max(vp.px(46)) } else { 0 };

        let count = self.shown.len() + usize::from(footer.is_some());
        let extent = Size { width: vp.width, height: top + pad + count as i32 * row_h + bar_h };
        let line = row_h;
        let steps = Steps { line_x: line, line_y: line, page_y: (vp.height - line).max(line), wheel_y: 3 * line };
        let mut f = Frame::new(bg, extent, steps);

        let text_lh = m.line_height(&style);
        let text_off = ((row_h - text_lh) / 2).max(0);

        // A summary line and the clickable sortable column names above the rows, once there are rows.
        if !self.rows.is_empty() && vp.scroll_y < top {
            let y = pad - vp.scroll_y;
            let mut summary_right = vp.width - pad;
            if !super::page_stack::legacy_chrome()
                && !vp.text_only
                && self.folder_root.is_some()
                && !self.on_network
                && has_dirs
                && vp.width >= vp.px(320)
            {
                let dir_btn = match &self.dir_sizes {
                    None => Some(("计算目录大小", true)),
                    Some(ds) if ds.running.load(Relaxed) => Some(("计算中\u{2026}", false)),
                    Some(ds) if ds.done.load(Relaxed) && ds.capped.load(Relaxed) => Some(("已计算（部分）", false)),
                    Some(_) => None,
                };
                if let Some((label, clickable)) = dir_btn {
                    let pill_st = TextStyle {
                        align: Align::Center,
                        ..TextStyle::sized(vp.px(11)).colored(if clickable { ui.text } else { ui.text_muted })
                    };
                    let pill_lh = m.line_height(&pill_st);
                    let pill_h = (pill_lh + vp.px(6)).max(vp.px(22)).min(row_h);
                    let pill_w = m.text_width(label, &pill_st) + vp.px(16);
                    let pill_x = (vp.width - pad - pill_w).max(pad);
                    let pill = Rect::new(pill_x, y + (row_h - pill_h) / 2, pill_w, pill_h);
                    let hot = clickable && self.hover_dir_size;
                    let fill = if hot { ui.surface_hover } else { ui.surface };
                    let border = if hot { ui.text_muted } else { ui.border_strong };
                    ui_icons::rounded_box(
                        &mut f,
                        pill,
                        (pill_h as f32) * 0.5,
                        Some(fill),
                        Some((border, stroke_w, Dash::Solid)),
                    );
                    f.text(Rect::new(pill.x, pill.y + (pill.h - pill_lh) / 2, pill.w, pill_lh), label, pill_st);
                    if clickable {
                        self.dir_size_btn = Some(pill);
                    }
                    summary_right = (pill.x - vp.px(10)).max(pad);
                }
            }
            if filter_active {
                let sum_text = format!("筛选结果：{} / {} 项", self.shown.len(), self.rows.len());
                let sum_style = style.colored(colors.soft);
                let sum_w = m.text_width(&sum_text, &sum_style);
                let max_sum_w = (summary_right - pad).max(0);
                f.text(Rect::new(pad, y + text_off, sum_w.min(max_sum_w), text_lh), sum_text, sum_style);
                if !vp.text_only {
                    let pill_st = TextStyle { align: Align::Center, ..TextStyle::sized(vp.px(11)).colored(ui.text) };
                    let pill_lh = m.line_height(&pill_st);
                    let pill_h = (pill_lh + vp.px(6)).max(vp.px(22)).min(row_h);
                    let pill_w = m.text_width(SHOW_ALL, &pill_st) + vp.px(16);
                    let pill_x = pad + sum_w + vp.px(10);
                    if pill_x + pill_w <= summary_right {
                        let pill = Rect::new(pill_x, y + (row_h - pill_h) / 2, pill_w, pill_h);
                        let pill_fill = if self.hover_reset_filter { ui.surface_hover } else { ui.surface };
                        let pill_border = if self.hover_reset_filter { ui.text_muted } else { ui.border_strong };
                        ui_icons::rounded_box(
                            &mut f,
                            pill,
                            (pill_h as f32) * 0.5,
                            Some(pill_fill),
                            Some((pill_border, stroke_w, Dash::Solid)),
                        );
                        f.text(Rect::new(pill.x, pill.y + (pill.h - pill_lh) / 2, pill.w, pill_lh), SHOW_ALL, pill_st);
                        self.reset_filter_rect = Some(pill);
                    }
                }
            } else {
                f.text(Rect::new(pad, y + text_off, (summary_right - pad).max(0), text_lh), self.summary(), style.colored(colors.soft));
            }
            let hy = y + row_h;
            let hdr_pill_h = (row_h - vp.px(6)).max(1);
            let hdr_pill_y = hy + (row_h - hdr_pill_h) / 2;
            let tri_half = vp.px(3).max(3);
            let tri_w = tri_half * 2 + 2;
            let tri_gap = vp.px(5);
            let name_tw = m.text_width("名称", &dim);
            let size_tw = m.text_width("大小", &dim);
            let date_tw = m.text_width("修改时间", &dim);
            let name_hdr_x = (pad - vp.px(6)).max(0);
            let name_hdr_w = (name_tw + tri_gap + tri_w + vp.px(14)).min((size_x - vp.px(4) - name_hdr_x).max(0));
            let name_rect = Rect::new(name_hdr_x, hdr_pill_y, name_hdr_w, hdr_pill_h);
            let size_hdr_right = size_x + size_w + vp.px(6);
            let size_hdr_x = (size_x - vp.px(6)).max(name_rect.right() + vp.px(2));
            let size_rect = Rect::new(size_hdr_x, hdr_pill_y, (size_hdr_right - size_hdr_x).max(0), hdr_pill_h);
            let date_hdr_x = (date_x - vp.px(6)).max(size_rect.right() + vp.px(2));
            let date_hdr_w = (date_tw + tri_gap + tri_w + vp.px(14)).min((vp.width - (pad / 2) - date_hdr_x).max(0));
            let date_rect = Rect::new(date_hdr_x, hdr_pill_y, date_hdr_w, hdr_pill_h);
            self.col_headers = Some([name_rect, size_rect, date_rect]);

            if !vp.text_only {
                if let Some(hc) = self.hover_col {
                    let hr = match hc {
                        SortCol::Name => name_rect,
                        SortCol::Size => size_rect,
                        SortCol::Modified => date_rect,
                    };
                    ui_icons::rounded_box(&mut f, hr, vp.px(5) as f32, Some(ui.surface_hover), None);
                }
            }
            let hdr_style = |col: SortCol| {
                let color = if self.hover_col == Some(col) {
                    ui.text
                } else if self.sort_col == col {
                    ui.text_2
                } else {
                    pal.soft
                };
                style.colored(color)
            };
            f.text(Rect::new(pad, hy + text_off, name_w, text_lh), "名称", hdr_style(SortCol::Name));
            f.text(Rect::new(size_x, hy + text_off, size_w, text_lh), "大小", TextStyle { align: Align::Right, ..hdr_style(SortCol::Size) });
            f.text(Rect::new(date_x, hy + text_off, date_w, text_lh), "修改时间", hdr_style(SortCol::Modified));
            if !vp.text_only {
                let tri_col = if self.hover_col == Some(self.sort_col) { ui.accent } else { ui.text_muted };
                let tri_cy = hy + row_h / 2;
                let tri_cx = match self.sort_col {
                    SortCol::Name => pad + name_tw + tri_gap + tri_half,
                    SortCol::Size => (size_x + size_w - size_tw - tri_gap - tri_half).max(size_rect.x + tri_half + 1),
                    SortCol::Modified => date_x + date_tw + tri_gap + tri_half,
                };
                if tri_cx + tri_half < vp.width - vp.px(2) {
                    sort_triangle(&mut f, tri_cx, tri_cy, tri_half, self.sort_asc, tri_col);
                }
            }
            f.fill(Rect::new(pad, hy + row_h + vp.px(2), (vp.width - 2 * pad).max(0), vp.px(1).max(1)), rule);
        }

        let row_radius = vp.px(7) as f32;
        let row_inset = (pad / 2).max(vp.px(6));
        let row_w = (vp.width - 2 * row_inset).max(0);
        let first = ((vp.scroll_y - top).max(0) / row_h) as usize;
        let last = ((vp.scroll_y + vp.height - top).max(0) / row_h) as usize + 1;
        let active_hit_row = self.search_active.and_then(|idx| self.search_hits.get(idx)).copied();
        let is_search_hit = |at: usize| !self.search_hits.is_empty() && self.search_hits.binary_search(&at).is_ok();
        let is_highlighted = |at: usize| -> bool {
            self.pressed_row == Some(at)
                || self.hover_row == Some(at)
                || self.focus_row == Some(at)
                || self.selected.contains(&self.rows[at].key())
                || is_search_hit(at)
        };
        for i in first..last.min(count) {
            let y = top + i as i32 * row_h - vp.scroll_y;
            match self.shown.get(i).map(|&at| (at, &self.rows[at])) {
                Some((at, r)) => {
                    let pressed = self.pressed_row == Some(at);
                    let hovered = self.hover_row == Some(at);
                    let focused = self.focus_row == Some(at);
                    let selected = self.selected.contains(&r.key());
                    let active_hit = active_hit_row == Some(at);
                    let search_hit = active_hit || is_search_hit(at);
                    let row_rect = Rect::new(row_inset, y + vp.px(1), row_w, (row_h - vp.px(2)).max(1));
                    if !vp.text_only {
                        if pressed {
                            ui_icons::rounded_box(
                                &mut f,
                                row_rect,
                                row_radius,
                                Some(ui.surface_press),
                                Some((ui.border_strong, stroke_w, Dash::Solid)),
                            );
                        } else if selected {
                            ui_icons::rounded_box(
                                &mut f,
                                row_rect,
                                row_radius,
                                Some(ui.accent_soft),
                                Some((ui.accent, stroke_w, Dash::Solid)),
                            );
                        } else if active_hit {
                            ui_icons::rounded_box(
                                &mut f,
                                row_rect,
                                row_radius,
                                Some(ui.flash_bg),
                                Some((ui.accent, stroke_w, Dash::Solid)),
                            );
                        } else if focused {
                            ui_icons::rounded_box(&mut f, row_rect, row_radius, Some(ui.accent_soft), None);
                        } else if hovered {
                            ui_icons::rounded_box(&mut f, row_rect, row_radius, Some(ui.surface_hover), None);
                        } else if search_hit {
                            ui_icons::rounded_box(
                                &mut f,
                                row_rect,
                                row_radius,
                                Some(mix(bg, ui.flash_bg, 0.72)),
                                None,
                            );
                        }
                        if focused || active_hit {
                            let bar_w = vp.px(3).max(2);
                            let bar_pad_y = vp.px(6);
                            let bar_h = (row_rect.h - 2 * bar_pad_y).max(vp.px(12));
                            let bar_rect = Rect::new(
                                row_rect.x + vp.px(3),
                                row_rect.y + (row_rect.h - bar_h) / 2,
                                bar_w,
                                bar_h,
                            );
                            ui_icons::rounded_box(&mut f, bar_rect, bar_w as f32 * 0.5, Some(ui.accent), None);
                        }
                        let highlighted = pressed || selected || focused || hovered || search_hit;
                        if !highlighted && self.shown.get(i + 1).is_some_and(|&next_at| !is_highlighted(next_at)) {
                            let div_h = vp.px(1).max(1);
                            f.fill(Rect::new(pad, y + row_h - div_h, (vp.width - 2 * pad).max(0), div_h), divider);
                        }
                    }
                    let depth = if filter_active { 0 } else { r.depth.min(32) };
                    let x = pad + depth as i32 * indent;
                    if r.is_dir && arrow_w > 0 {
                        arrow(&mut f, x + arrow_w / 2, y + row_h / 2, vp.px(4), self.opens[at], ui.text_muted);
                    }
                    let x = x + arrow_w;
                    super::file_icons::draw_entry(
                        &mut f,
                        Rect::new(x, y + (row_h - icon_w) / 2, icon_w, icon_w),
                        &r.name,
                        r.is_dir,
                        dark,
                    );
                    let text_x = x + icon_w + icon_gap;
                    let s = if r.is_dir { dir_style } else { style };
                    f.text(Rect::new(text_x, y + text_off, (pad + name_w - text_x).max(0), text_lh), r.name.clone(), s);
                    if self.late_size && !r.is_dir {
                        f.text(Rect::new(size_x, y + text_off, size_w, text_lh), "\u{2026}", TextStyle { align: Align::Right, ..dim });
                    } else if let Some(n) = r.size_bytes {
                        f.text(Rect::new(size_x, y + text_off, size_w, text_lh), display_size(n), TextStyle { align: Align::Right, ..dim });
                    }
                    if !r.date.is_empty() {
                        f.text(Rect::new(date_x, y + text_off, date_w, text_lh), r.date.clone(), dim);
                    }
                    if !vp.text_only && (hovered || pressed) && self.row_clickable(at) {
                        let chevron_cx = vp.width - pad - chevron_w / 2 + vp.px(2);
                        if chevron_cx - vp.px(5) > date_x + date_w {
                            arrow(&mut f, chevron_cx, y + row_h / 2, vp.px(4), false, ui.text_muted);
                        }
                    }
                }
                None => {
                    if let Some(text) = &footer {
                        f.text(Rect::new(pad, y + text_off, (vp.width - 2 * pad).max(0), text_lh), text.clone(), dim);
                        if show_all && !vp.text_only {
                            let pill_st = TextStyle { align: Align::Center, ..TextStyle::sized(vp.px(12)).colored(ui.text) };
                            let pill_lh = m.line_height(&pill_st);
                            let pill_h = (pill_lh + vp.px(6)).max(vp.px(22)).min(row_h);
                            let pill_w = m.text_width(SHOW_ALL, &pill_st) + vp.px(18);
                            let pill_x = pad + m.text_width(text, &dim) + vp.px(10);
                            let pill = Rect::new(pill_x, y + (row_h - pill_h) / 2, pill_w, pill_h);
                            let pill_fill = if self.hover_show_all { ui.surface_hover } else { ui.surface };
                            let pill_border = if self.hover_show_all { ui.text_muted } else { ui.border_strong };
                            ui_icons::rounded_box(
                                &mut f,
                                pill,
                                (pill_h as f32) * 0.5,
                                Some(pill_fill),
                                Some((pill_border, stroke_w, Dash::Solid)),
                            );
                            f.text(Rect::new(pill.x, pill.y + (pill.h - pill_lh) / 2, pill.w, pill_lh), SHOW_ALL, pill_st);
                            self.show_all = Some(pill);
                        }
                    }
                }
            }
        }
        if self.show_all.is_none() {
            self.hover_show_all = false;
        }
        if self.reset_filter_rect.is_none() {
            self.hover_reset_filter = false;
        }
        if self.dir_size_btn.is_none() {
            self.hover_dir_size = false;
        }
        if self.col_headers.is_none() {
            self.hover_col = None;
        }
        self.bar = None;
        if let (Some(text), true) = (bar_text, bar_h > 0) {
            let y = vp.height - bar_h;
            f.fill(Rect::new(0, y, vp.width, bar_h), ui.bar_bg);
            f.fill(Rect::new(0, y, vp.width, vp.px(1).max(1)), ui.border);
            let busy = matches!(state, Some(CopyState::Unpacking(_) | CopyState::Waiting));
            let btn_style = TextStyle::sized(vp.px(12));
            let btn_lh = m.line_height(&btn_style);
            let btn_h = (btn_lh + vp.px(10)).max(vp.px(28));
            let btn_r = (btn_h as f32 * 0.5).min(vp.px(14) as f32);
            let button = |f: &mut Frame, right: i32, label: &str, primary: bool, hovered: bool| -> Rect {
                let st = TextStyle {
                    align: Align::Center,
                    color: if primary { ui.accent_fg } else { ui.text },
                    ..btn_style
                };
                let w = m.text_width(label, &st) + vp.px(28);
                let r = Rect::new(right - w, y + (bar_h - btn_h) / 2, w, btn_h);
                if primary {
                    let fill = if hovered {
                        mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.16)
                    } else {
                        ui.accent
                    };
                    ui_icons::rounded_box(f, r, btn_r, Some(fill), None);
                } else {
                    let fill = if hovered { ui.surface_hover } else { ui.surface };
                    let border = if hovered { ui.text_muted } else { ui.border_strong };
                    ui_icons::rounded_box(f, r, btn_r, Some(fill), Some((border, stroke_w, Dash::Solid)));
                }
                f.text(Rect::new(r.x, r.y + (r.h - btn_lh) / 2, r.w, btn_lh), label.to_string(), st);
                r
            };
            let none = Rect::new(0, 0, 0, 0);
            let (copy, clear) = if busy {
                (none, none)
            } else if self.selected.is_empty() {
                (none, button(&mut f, vp.width - pad, "确定", false, self.hover_bar == Some(2)))
            } else {
                let clear = button(&mut f, vp.width - pad, "清除", false, self.hover_bar == Some(2));
                (button(&mut f, clear.x - vp.px(8), "复制到\u{2026}", true, self.hover_bar == Some(1)), clear)
            };
            let text_right = if copy.w > 0 { copy.x } else if clear.w > 0 { clear.x } else { vp.width - pad };
            f.text(Rect::new(pad, y + (bar_h - text_lh) / 2, (text_right - pad - vp.px(8)).max(0), text_lh), text, style.colored(ui.text));
            self.bar = Some((copy, clear, Rect::new(0, y, vp.width, bar_h)));
        } else {
            self.hover_bar = None;
        }
        f
    }

    /// A click on a folder's row opens or closes it; on a file's, previews it in the
    /// listing's place, where the Back button returns to the listing as it was.
    fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        if let Some(inside_view) = &mut self.inside {
            if inside(inside_view.button, x, y) {
                let back = inside_view.back;
                self.close_inside();
                return Some(back);
            }
            return inside_view.doc.click(vp, m, x, y);
        }
        if self.bar.is_some_and(|(_, _, bar)| inside(bar, x, y)) {
            return None;
        }
        if self.reset_filter_rect.is_some_and(|r| inside(r, x, y)) {
            self.search_filter_only = false;
            self.hover_reset_filter = false;
            self.shown();
            return Some(vp.scrolled(vp.scroll_x, 0));
        }
        if self.dir_size_btn.is_some_and(|r| inside(r, x, y)) {
            self.start_dir_sizes();
            return Some(*vp);
        }
        if let Some(col) = self.hit_col_header(x, y) {
            self.toggle_sort(col);
            return Some(*vp);
        }
        if self.show_all.is_some_and(|r| inside(r, x, y)) {
            self.show_all();
            return Some(*vp);
        }
        let at = self.row_at(vp, m, y)?;
        self.activate_row(at, vp)
    }

    /// Ctrl+click picks a row (or drops it), Shift+click picks a run of rows; the bar at the
    /// bottom then offers "复制到…".
    fn click_with(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        if let Some(inside_view) = &mut self.inside {
            if inside(inside_view.button, x, y) {
                let back = inside_view.back;
                self.close_inside();
                return Some(back);
            }
            return inside_view.doc.click_with(vp, m, x, y, ctrl, shift);
        }
        if self.extract.is_none() || self.late_size {
            return self.click(vp, m, x, y);
        }
        if let Some((copy, clear, bar)) = self.bar {
            if inside(bar, x, y) {
                let state = self.copy.as_ref().map(|j| j.state());
                let busy = matches!(state, Some(CopyState::Unpacking(_) | CopyState::Waiting));
                if inside(copy, x, y) && !busy && !self.selected.is_empty() {
                    self.hover_bar = None;
                    self.start_copy();
                } else if inside(clear, x, y) && !busy {
                    self.hover_bar = None;
                    self.selected.clear();
                    self.anchor = None;
                    self.copy = None;
                }
                return Some(*vp);
            }
        }
        if !(ctrl || shift) {
            return self.click(vp, m, x, y);
        }
        let at = self.row_at(vp, m, y)?;
        self.pressed_row = None;
        self.pick(at, shift);
        Some(*vp)
    }

    fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        if let Some(inside_view) = &mut self.inside {
            return inside(inside_view.button, x, y) || inside_view.doc.clickable_at(vp, m, x, y);
        }
        if let Some((copy, clear, bar)) = self.bar {
            if inside(bar, x, y) {
                return inside(copy, x, y) || inside(clear, x, y);
            }
        }
        if self.reset_filter_rect.is_some_and(|r| inside(r, x, y))
            || self.dir_size_btn.is_some_and(|r| inside(r, x, y))
            || self.hit_col_header(x, y).is_some()
            || self.show_all.is_some_and(|r| inside(r, x, y))
        {
            return true;
        }
        self.row_at(vp, m, y).is_some_and(|at| self.row_clickable(at))
    }

    fn hover(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        if let Some(inside_view) = &mut self.inside {
            return inside_view.doc.hover(vp, m, x, y);
        }
        let (new_row, new_show_all, new_bar, new_col, new_reset_filter, new_dir_size) = if x < 0 || y < 0 {
            (None, false, None, None, false, false)
        } else if let Some((copy, clear, _)) = self.bar.filter(|&(_, _, b)| inside(b, x, y)) {
            let state = self.copy.as_ref().map(|j| j.state());
            let busy = matches!(state, Some(CopyState::Unpacking(_) | CopyState::Waiting));
            let which = if busy {
                None
            } else if inside(copy, x, y) {
                Some(1)
            } else if inside(clear, x, y) {
                Some(2)
            } else {
                None
            };
            (None, false, which, None, false, false)
        } else if self.reset_filter_rect.is_some_and(|r| inside(r, x, y)) {
            (None, false, None, None, true, false)
        } else if self.dir_size_btn.is_some_and(|r| inside(r, x, y)) {
            (None, false, None, None, false, true)
        } else if let Some(col) = self.hit_col_header(x, y) {
            (None, false, None, Some(col), false, false)
        } else if self.show_all.is_some_and(|r| inside(r, x, y)) {
            (None, true, None, None, false, false)
        } else {
            let row = self.row_at(vp, m, y).filter(|&at| self.row_clickable(at));
            (row, false, None, None, false, false)
        };
        let changed = self.hover_row != new_row
            || self.hover_show_all != new_show_all
            || self.hover_bar != new_bar
            || self.hover_col != new_col
            || self.hover_reset_filter != new_reset_filter
            || self.hover_dir_size != new_dir_size;
        self.hover_row = new_row;
        self.hover_show_all = new_show_all;
        self.hover_bar = new_bar;
        self.hover_col = new_col;
        self.hover_reset_filter = new_reset_filter;
        self.hover_dir_size = new_dir_size;
        changed
    }

    fn press_visual(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        if let Some(inside_view) = &mut self.inside {
            return inside_view.doc.press_visual(vp, m, x, y);
        }
        let next = if x < 0
            || y < 0
            || self.bar.is_some_and(|(_, _, bar)| inside(bar, x, y))
            || self.reset_filter_rect.is_some_and(|r| inside(r, x, y))
            || self.dir_size_btn.is_some_and(|r| inside(r, x, y))
            || self.hit_col_header(x, y).is_some()
            || self.show_all.is_some_and(|r| inside(r, x, y))
        {
            None
        } else {
            self.row_at(vp, m, y).filter(|&at| self.row_clickable(at))
        };
        std::mem::replace(&mut self.pressed_row, next) != next
    }

    fn click_on_release_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        if let Some(inside_view) = &mut self.inside {
            return inside_view.doc.click_on_release_at(vp, m, x, y);
        }
        if x < 0
            || y < 0
            || self.bar.is_some_and(|(_, _, bar)| inside(bar, x, y))
            || self.reset_filter_rect.is_some_and(|r| inside(r, x, y))
            || self.dir_size_btn.is_some_and(|r| inside(r, x, y))
            || self.hit_col_header(x, y).is_some()
            || self.show_all.is_some_and(|r| inside(r, x, y))
        {
            return false;
        }
        self.row_at(vp, m, y).is_some_and(|at| self.row_clickable(at))
    }

    fn list_key(&mut self, vp: &Viewport, m: &dyn Measure, cmd: i32) -> Option<Viewport> {
        if let Some(inside_view) = &mut self.inside {
            return inside_view.doc.list_key(vp, m, cmd);
        }
        self.catch_up();
        match cmd {
            -1 | 1 => {
                if self.shown.is_empty() {
                    return None;
                }
                let cur_pos = self.focus_row.and_then(|at| self.shown.iter().position(|&r| r == at));
                let next_pos = match (cur_pos, cmd) {
                    (None, 1) => 0,
                    (None, -1) => self.shown.len() - 1,
                    (Some(pos), 1) => (pos + 1).min(self.shown.len() - 1),
                    (Some(pos), -1) => pos.saturating_sub(1),
                    _ => return None,
                };
                self.focus_row = Some(self.shown[next_pos]);
                let Layout { pad, row_h, top } = self.layout(vp, m);
                let row_top = top + next_pos as i32 * row_h;
                let row_bottom = row_top + row_h;
                let bar_h = self.bar.map_or(0, |(_, _, bar)| bar.h);
                let visible_h = (vp.height - bar_h).max(row_h);
                let margin = (pad / 2).min((visible_h - row_h).max(0) / 2);
                let mut scroll_y = vp.scroll_y;
                if next_pos == 0 && row_top < scroll_y + top {
                    scroll_y = 0;
                } else if row_top < scroll_y + margin {
                    scroll_y = (row_top - margin).max(0);
                } else if row_bottom > scroll_y + visible_h - margin {
                    scroll_y = (row_bottom - visible_h + margin).max(0);
                }
                Some(vp.scrolled(vp.scroll_x, scroll_y))
            }
            0 => {
                let at = self.focus_row?;
                if at >= self.rows.len() {
                    return None;
                }
                self.activate_row(at, vp)
            }
            _ => None,
        }
    }

    fn tabs(&self) -> Vec<String> {
        self.inside.as_ref().map_or_else(Vec::new, |i| i.doc.tabs())
    }

    fn active_tab(&self) -> usize {
        self.inside.as_ref().map_or(0, |i| i.doc.active_tab())
    }

    fn select_tab(&mut self, index: usize) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.select_tab(index))
    }

    fn selectable(&mut self) -> Selectable<'_> {
        match &mut self.inside {
            Some(i) => i.doc.selectable(),
            None => Selectable::Nothing,
        }
    }

    fn busy(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.busy())
    }

    fn capped(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.capped())
    }

    fn view_key(&self) -> Option<&'static str> {
        self.inside.as_ref().and_then(|i| i.doc.view_key())
    }

    fn stop_before_exit(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.stop_before_exit())
    }

    fn page_at(&self, vp: &Viewport) -> Option<usize> {
        self.inside.as_ref().and_then(|i| i.doc.page_at(vp))
    }

    fn page_scroll(&self, vp: &Viewport, page: usize) -> Option<i32> {
        self.inside.as_ref().and_then(|i| i.doc.page_scroll(vp, page))
    }

    fn media_key(&mut self, key: super::media::PlayKey) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.media_key(key))
    }

    fn drag(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.drag(vp, x, y))
    }

    fn take_volume(&mut self) -> Option<u8> {
        self.inside.as_mut().and_then(|i| i.doc.take_volume())
    }

    fn repaint_after(&self) -> Option<u32> {
        self.inside.as_ref().and_then(|i| i.doc.repaint_after())
    }

    fn servers_answered(&mut self, ask: u32, yes: bool) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.servers_answered(ask, yes))
    }

    fn outline(&self) -> Vec<super::outline::OutlineItem> {
        self.inside.as_ref().map_or_else(Vec::new, |i| i.doc.outline())
    }

    fn outline_scroll(&self, vp: &Viewport, item: &super::outline::OutlineItem) -> i32 {
        self.inside.as_ref().map_or(item.target_y, |i| i.doc.outline_scroll(vp, item))
    }

    fn active_outline(&self, vp: &Viewport) -> Option<usize> {
        self.inside.as_ref().and_then(|i| i.doc.active_outline(vp))
    }

    fn docx_exact_mode(&self) -> Option<bool> {
        self.inside.as_ref().and_then(|i| i.doc.docx_exact_mode())
    }

    fn docx_upgrading(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.docx_upgrading())
    }

    fn toggle_docx_mode(&mut self) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.toggle_docx_mode())
    }

    fn apply_word_pdf(&mut self, pdf: Box<dyn Document>) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.apply_word_pdf(pdf))
    }

    fn word_pdf_failed(&mut self) {
        if let Some(i) = self.inside.as_mut() {
            i.doc.word_pdf_failed();
        }
    }

    fn md_filter_ai(&self) -> Option<bool> {
        self.inside.as_ref().and_then(|i| i.doc.md_filter_ai())
    }

    fn set_md_filter_ai(&mut self, on: bool) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.set_md_filter_ai(on))
    }

    fn rotate_image_cw(&mut self) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.rotate_image_cw())
    }

    fn image_rotate_steps(&self) -> u8 {
        self.inside.as_ref().map_or(0, |i| i.doc.image_rotate_steps())
    }

    fn toggle_image_checker(&mut self) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.toggle_image_checker())
    }

    fn image_checker(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.image_checker())
    }

    fn in_subview(&self) -> bool {
        self.inside.is_some()
    }

    fn subview_trail(&self) -> Vec<String> {
        let Some(inside) = &self.inside else {
            return Vec::new();
        };
        let mut trail = vec![inside.name.clone()];
        trail.extend(inside.doc.subview_trail());
        trail
    }

    fn subview_path(&self) -> Option<PathBuf> {
        let inside = self.inside.as_ref()?;
        inside.doc.subview_path().or_else(|| inside.disk_path.clone())
    }

    fn go_back(&mut self) -> Option<Viewport> {
        let inside = self.inside.as_mut()?;
        if let Some(vp) = inside.doc.go_back() {
            return Some(vp);
        }
        let back = inside.back;
        self.close_inside();
        Some(back)
    }

    fn go_back_to(&mut self, depth: usize) -> Option<Viewport> {
        let inside = self.inside.as_mut()?;
        if depth == 0 {
            let back = inside.back;
            self.close_inside();
            Some(back)
        } else {
            inside.doc.go_back_to(depth - 1)
        }
    }

    fn page_count(&self) -> Option<usize> {
        self.inside.as_ref().and_then(|i| i.doc.page_count())
    }

    fn copy_image(&mut self) -> Option<Bitmap> {
        self.inside.as_mut().and_then(|i| i.doc.copy_image())
    }

    fn toggle_wrap(&mut self) -> Option<bool> {
        self.inside.as_mut().and_then(|i| i.doc.toggle_wrap())
    }

    fn encoding_label(&self) -> Option<&'static str> {
        self.inside.as_ref().and_then(|i| i.doc.encoding_label())
    }

    fn force_text_available(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.force_text_available())
    }

    fn force_hex_available(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.force_hex_available())
    }

    fn html_rendered_mode(&self) -> Option<bool> {
        self.inside.as_ref().and_then(|i| i.doc.html_rendered_mode())
    }

    fn toggle_html_mode(&mut self) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.toggle_html_mode())
    }

    fn is_media(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.is_media())
    }

    fn meta_badge(&self) -> Option<String> {
        self.inside.as_ref().and_then(|i| i.doc.meta_badge())
    }

    fn actual_size_zoom(&self, vp: &Viewport) -> Option<f32> {
        self.inside.as_ref().and_then(|i| i.doc.actual_size_zoom(vp))
    }

    fn exif_info(&mut self) -> Vec<(&'static str, String)> {
        self.inside.as_mut().map_or_else(Vec::new, |i| i.doc.exif_info())
    }

    fn supports_edit(&self) -> bool {
        // Only real on-disk folder subviews may be edited; archive extracted temp copies stay read-only.
        self.inside.as_ref().is_some_and(|i| i.disk_path.is_some() && i.doc.supports_edit())
    }

    fn edit_dirty(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.disk_path.is_some() && i.doc.edit_dirty())
    }

    fn edit_hit_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<super::EditTarget> {
        let i = self.inside.as_mut()?;
        i.disk_path.as_ref()?;
        i.doc.edit_hit_at(vp, m, x, y)
    }

    fn edit_first_target(&mut self, vp: &Viewport, m: &dyn Measure) -> Option<super::EditTarget> {
        let i = self.inside.as_mut()?;
        i.disk_path.as_ref()?;
        i.doc.edit_first_target(vp, m)
    }

    fn apply_edit_span(&mut self, span: &super::SourceSpan, new_inner: &str) -> bool {
        self.inside.as_mut().is_some_and(|i| i.disk_path.is_some() && i.doc.apply_edit_span(span, new_inner))
    }

    fn edit_undo(&mut self) -> bool {
        self.inside.as_mut().is_some_and(|i| i.disk_path.is_some() && i.doc.edit_undo())
    }

    fn edit_redo(&mut self) -> bool {
        self.inside.as_mut().is_some_and(|i| i.disk_path.is_some() && i.doc.edit_redo())
    }

    fn edit_save_bytes(&self) -> Option<Vec<u8>> {
        let i = self.inside.as_ref()?;
        i.disk_path.as_ref()?;
        i.doc.edit_save_bytes()
    }

    fn mark_edit_saved(&mut self) {
        if let Some(i) = self.inside.as_mut() {
            if i.disk_path.is_some() {
                i.doc.mark_edit_saved();
            }
        }
    }

    fn discard_edits(&mut self) -> bool {
        self.inside.as_mut().is_some_and(|i| i.disk_path.is_some() && i.doc.discard_edits())
    }

    fn copy_page_image(&mut self, vp: &Viewport) -> Option<Bitmap> {
        self.inside.as_mut().and_then(|i| i.doc.copy_page_image(vp))
    }

    fn resize_cursor_at(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.resize_cursor_at(vp, x, y))
    }

    fn double_click_special(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.double_click_special(vp, m, x, y))
    }

    fn release_drag(&mut self) {
        if let Some(i) = self.inside.as_mut() {
            i.doc.release_drag();
        }
    }

    fn is_dragging(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.is_dragging())
    }

    fn toggle_search_filter(&mut self) -> Option<bool> {
        if let Some(i) = self.inside.as_mut() {
            return i.doc.toggle_search_filter();
        }
        self.search_filter_only = !self.search_filter_only;
        self.shown();
        Some(self.search_filter_only)
    }

    fn search_filter_active(&self) -> bool {
        if let Some(i) = self.inside.as_ref() {
            return i.doc.search_filter_active();
        }
        self.search_filter_only
    }

    fn search(&mut self, query: &str, vp: &Viewport, m: &dyn Measure) -> Vec<SearchHit> {
        if let Some(i) = self.inside.as_mut() {
            return i.doc.search(query, vp, m);
        }
        self.catch_up();
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            let was_filtered = self.search_filter_only;
            self.search_query.clear();
            self.search_hits.clear();
            self.search_active = None;
            self.search_filter_only = false;
            if was_filtered {
                self.shown();
            }
            return Vec::new();
        }
        if needle != self.search_query {
            self.search_query = needle;
            if self.search_filter_only {
                self.shown();
            } else {
                self.rebuild_search_hits();
            }
        }
        let Layout { row_h, top, .. } = self.layout(vp, m);
        let mut out = Vec::with_capacity(self.search_hits.len());
        for (shown_idx, &at) in self.shown.iter().enumerate() {
            if self.search_hits.binary_search(&at).is_ok() {
                let row_y = top + shown_idx as i32 * row_h;
                let scroll_y = (row_y - (vp.height / 3).max(row_h)).max(0);
                out.push(SearchHit {
                    y: scroll_y,
                    page: None,
                    label: Some(self.rows[at].name.clone()),
                });
            }
        }
        out
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        if let Some(i) = self.inside.as_mut() {
            i.doc.set_search_highlight(query, active);
            return;
        }
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            let was_filtered = self.search_filter_only;
            self.search_query.clear();
            self.search_hits.clear();
            self.search_active = None;
            self.search_filter_only = false;
            if was_filtered {
                self.shown();
            }
        } else {
            if needle != self.search_query {
                self.search_query = needle;
                if self.search_filter_only {
                    self.shown();
                } else {
                    self.rebuild_search_hits();
                }
            }
            self.search_active = active;
        }
    }
}

/// The rounded capsule "Back" pill over a drilled-in child preview (drawn only in legacy /
/// hosted mode and direct unit tests; QView's native topbar replaces it on desktop).
fn back_button(f: &mut Frame, vp: &Viewport, m: &dyn Measure) -> Rect {
    let u = vp.zoomed(1.0);
    let ui = theme::ui_colors();
    let style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(12)).colored(ui.text) };
    let text = "\u{2039}  返回列表";
    let lh = m.line_height(&style);
    let w = m.text_width(text, &style) + u.px(24);
    let h = (lh + u.px(10)).max(u.px(26));
    let r = Rect::new((vp.width - w) / 2, u.px(8), w, h);
    let radius = (h as f32 * 0.5).min(u.px(14) as f32);
    ui_icons::rounded_box(f, Rect::new(r.x, r.y + u.px(1).max(1), r.w, r.h), radius, Some(ui.paper_shadow), None);
    ui_icons::rounded_box(f, r, radius, Some(ui.popover_bg), Some((ui.border_strong, u.px(1).max(1) as f32, Dash::Solid)));
    f.text(Rect::new(r.x, r.y + (r.h - lh) / 2, r.w, lh), text, style);
    r
}

fn inside(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

/// Where the rows go in a viewport.
struct Layout {
    pad: i32,
    row_h: i32,
    /// The top of the first row, below the summary line and the column names.
    top: i32,
}

impl Listing {
    fn layout(&self, vp: &Viewport, m: &dyn Measure) -> Layout {
        let style = TextStyle::sized(vp.px(13));
        let pad = vp.px(20);
        let row_h = (m.line_height(&style) + vp.px(14)).max(vp.px(34));
        let head_h = if self.rows.is_empty() { 0 } else { 2 * row_h + vp.px(4) };
        Layout { pad, row_h, top: pad + head_h }
    }
}

/// A crisp anti-aliased chevron centred on (`cx`, `cy`), pointing down (`v`) for an open
/// folder or right (`>`) for a closed one.
fn arrow(f: &mut Frame, cx: i32, cy: i32, s: i32, open: bool, color: Color) {
    let box_sz = (s * 2 + 4).max(10);
    let rect = Rect::new(cx - box_sz / 2, cy - box_sz / 2, box_sz, box_sz);
    let m = box_sz as f32 * 0.5;
    let d = (s as f32).max(2.5);
    let segs = if open {
        vec![
            Seg::Move(m - d * 0.85, m - d * 0.35),
            Seg::Line(m, m + d * 0.50),
            Seg::Line(m + d * 0.85, m - d * 0.35),
        ]
    } else {
        vec![
            Seg::Move(m - d * 0.35, m - d * 0.85),
            Seg::Line(m + d * 0.50, m),
            Seg::Line(m - d * 0.35, m + d * 0.85),
        ]
    };
    let pen = Pen { color, width: (d * 0.36).clamp(1.25, 2.0), dash: Dash::Solid };
    f.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// A subtle filled triangle (`▲` when `asc`, `▼` when `!asc`) beside the active column header.
fn sort_triangle(f: &mut Frame, cx: i32, cy: i32, half: i32, asc: bool, color: Color) {
    let half = half.max(3);
    let box_sz = half * 2 + 2;
    let rect = Rect::new(cx - box_sz / 2, cy - box_sz / 2, box_sz, box_sz);
    let m = box_sz as f32 * 0.5;
    let w = (half as f32 * 0.95).max(2.5);
    let h = (half as f32 * 0.65).max(2.0);
    let segs = if asc {
        vec![
            Seg::Move(m, m - h),
            Seg::Line(m + w, m + h),
            Seg::Line(m - w, m + h),
            Seg::Close,
        ]
    } else {
        vec![
            Seg::Move(m - w, m - h),
            Seg::Line(m + w, m - h),
            Seg::Line(m, m + h),
            Seg::Close,
        ]
    };
    f.shape(rect, Arc::new(Vector { segs, fill: Some(Brush::Solid(color)), pen: None }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{FixedMeasure, Item};

    #[test]
    fn device_names_get_a_prefix() {
        for name in ["con", "NUL.txt", "CONIN$", "conout$.log", "COM1", "lpt9.zip", "COM¹", "LPT³.txt", "COM0"] {
            assert!(safe_name(name).starts_with('_'), "{name} -> {}", safe_name(name));
        }
        for name in ["CONSOLE", "COM10", "COMa", "LPT", "config.txt", "COM¹x"] {
            assert_eq!(safe_name(name), name);
        }
    }

    fn sample_listing() -> Box<dyn Document> {
        let entries = vec![
            Entry { name: "docs/note.txt".into(), is_dir: false, size: Some(128), modified: None, local: Some(CivilTime { year: 2025, month: 5, day: 1, hour: 10, minute: 30 }) },
            Entry { name: "alpha.txt".into(), is_dir: false, size: Some(64), modified: None, local: Some(CivilTime { year: 2025, month: 5, day: 2, hour: 11, minute: 15 }) },
            Entry { name: "beta.txt".into(), is_dir: false, size: Some(256), modified: None, local: Some(CivilTime { year: 2025, month: 5, day: 3, hour: 12, minute: 45 }) },
        ];
        let extract: Extract = Arc::new(|_, _, _| Ok(()));
        let ctx = OpenContext { host: Host::INLINE, ..OpenContext::default() };
        new_with(Whole(entries.into_iter()), Cost::Cheap, "zip", "", &ctx, Some(extract), None)
    }

    fn row_y(f: &Frame, label: &str) -> (i32, i32) {
        f.items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == label => Some((rect.x + 2, rect.y + rect.h / 2)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {label:?} in {:?}", f.texts()))
    }

    #[test]
    fn no_zebra_stripes_and_selectable_nothing_at_root() {
        let mut doc = sample_listing();
        assert!(matches!(doc.selectable(), Selectable::Nothing));
        let vp = Viewport::new(700, 500);
        let f = doc.view(&vp, &FixedMeasure);
        // No untouched row should have a wide rounded background capsule (no fake zebra stripe).
        let wide_capsules = f
            .items
            .iter()
            .filter(|i| matches!(i, Item::Shape { rect, shape } if rect.w > 200 && shape.fill.is_some()))
            .count();
        assert_eq!(wide_capsules, 0, "untouched listing must have no zebra stripe capsules");
        // Subtle 1px dividers appear between the 4 visible rows (docs, note.txt, alpha.txt, beta.txt -> 3 dividers).
        let pal = theme::palette();
        let ui = theme::ui_colors();
        let divider = mix(pal.paper, ui.border, 0.35);
        let dividers = f
            .items
            .iter()
            .filter(|i| matches!(i, Item::Fill { rect, color } if rect.h == 1 && *color == divider))
            .count();
        assert_eq!(dividers, 3);
    }

    #[test]
    fn hover_press_focus_and_keyboard_navigation() {
        let mut doc = sample_listing();
        let vp = Viewport::new(700, 500);
        let f = doc.view(&vp, &FixedMeasure);
        let ui = theme::ui_colors();
        let (ax, ay) = row_y(&f, "alpha.txt");

        // Header is not click-on-release; clickable rows are.
        assert!(!doc.click_on_release_at(&vp, &FixedMeasure, 100, 12));
        assert!(doc.click_on_release_at(&vp, &FixedMeasure, ax, ay));

        // Hover highlights the row with ui.surface_hover and draws right chevron past date column.
        assert!(doc.hover(&vp, &FixedMeasure, ax, ay));
        assert!(!doc.hover(&vp, &FixedMeasure, ax + 20, ay));
        let fh = doc.view(&vp, &FixedMeasure);
        assert!(fh.items.iter().any(|i| matches!(
            i,
            Item::Shape { rect, shape } if rect.w > 200 && shape.fill == Some(Brush::Solid(ui.surface_hover))
        )));
        let date_right = fh
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "2025-05-02 11:15" => Some(rect.right()),
                _ => None,
            })
            .expect("date text");
        assert!(
            fh.items.iter().any(|i| matches!(
                i,
                Item::Shape { rect, shape } if rect.x >= date_right && shape.pen.is_some()
            )),
            "hover chevron must sit cleanly to the right of the date column"
        );

        // Press visual highlights with ui.surface_press + ui.border_strong.
        assert!(doc.press_visual(&vp, &FixedMeasure, ax, ay));
        let fp = doc.view(&vp, &FixedMeasure);
        assert!(fp.items.iter().any(|i| matches!(
            i,
            Item::Shape { rect, shape }
                if rect.w > 200
                    && shape.fill == Some(Brush::Solid(ui.surface_press))
                    && shape.pen.is_some_and(|p| p.color == ui.border_strong)
        )));
        assert!(doc.press_visual(&vp, &FixedMeasure, -1, -1));
        assert!(doc.hover(&vp, &FixedMeasure, -1, -1));

        // Keyboard Down focuses row 0 ("docs") with accent_soft capsule + left accent bar; Enter folds it.
        let vp1 = doc.list_key(&vp, &FixedMeasure, 1).expect("down selects first row");
        let fk = doc.view(&vp1, &FixedMeasure);
        assert!(fk.items.iter().any(|i| matches!(
            i,
            Item::Shape { rect, shape } if rect.w > 200 && shape.fill == Some(Brush::Solid(ui.accent_soft))
        )));
        assert!(fk.items.iter().any(|i| matches!(
            i,
            Item::Shape { rect, shape } if rect.w <= 4 && shape.fill == Some(Brush::Solid(ui.accent))
        )));
        assert!(fk.texts().contains(&"note.txt"));
        let vp2 = doc.list_key(&vp1, &FixedMeasure, 0).expect("enter toggles docs folder");
        let f_closed = doc.view(&vp2, &FixedMeasure);
        assert!(!f_closed.texts().contains(&"note.txt"), "docs folder collapsed via Enter");
    }

    #[test]
    fn list_key_up_from_none_scrolls_last_row_into_view() {
        let entries: Vec<Entry> = (0..40)
            .map(|i| Entry { name: format!("item-{i:02}.txt"), is_dir: false, size: Some(10), modified: None, local: None })
            .collect();
        let ctx = OpenContext { host: Host::INLINE, ..OpenContext::default() };
        let mut doc = new(Whole(entries.into_iter()), Cost::Cheap, "zip", "", &ctx);
        let vp = Viewport::new(600, 300);
        let _ = doc.view(&vp, &FixedMeasure);
        let next = doc.list_key(&vp, &FixedMeasure, -1).expect("up focuses last row");
        assert!(next.scroll_y > 0, "viewport must scroll down to reveal last row");
        let f = doc.view(&next, &FixedMeasure);
        assert!(f.texts().contains(&"item-39.txt"), "last row must be visible: {:?}", f.texts());
    }

    #[test]
    fn column_header_sorting_keeps_folders_first_and_toggles_direction() {
        let mut doc = sample_listing();
        let vp = Viewport::new(700, 500);
        let f0 = doc.view(&vp, &FixedMeasure);
        let pos = |f: &Frame, name: &str| {
            f.texts().iter().position(|&s| s == name).unwrap_or_else(|| panic!("missing {name} in {:?}", f.texts()))
        };
        assert!(pos(&f0, "docs") < pos(&f0, "alpha.txt"));
        assert!(pos(&f0, "alpha.txt") < pos(&f0, "beta.txt"));

        // Click "大小" header: largest first (beta 256 > alpha 64), folder "docs" stays above files.
        let (sx, sy) = row_y(&f0, "大小");
        assert!(doc.clickable_at(&vp, &FixedMeasure, sx, sy));
        assert!(doc.hover(&vp, &FixedMeasure, sx, sy));
        assert!(!doc.click_on_release_at(&vp, &FixedMeasure, sx, sy));
        assert!(doc.click(&vp, &FixedMeasure, sx, sy).is_some());
        let f1 = doc.view(&vp, &FixedMeasure);
        assert!(pos(&f1, "docs") < pos(&f1, "beta.txt"), "folders always first: {:?}", f1.texts());
        assert!(pos(&f1, "beta.txt") < pos(&f1, "alpha.txt"), "size desc: {:?}", f1.texts());

        // Click "大小" again: toggles to ascending (alpha 64 < beta 256).
        assert!(doc.click(&vp, &FixedMeasure, sx, sy).is_some());
        let f2 = doc.view(&vp, &FixedMeasure);
        assert!(pos(&f2, "docs") < pos(&f2, "alpha.txt"));
        assert!(pos(&f2, "alpha.txt") < pos(&f2, "beta.txt"), "size asc: {:?}", f2.texts());

        // Click "修改时间": newest first (beta May 3 > alpha May 2), then toggle to oldest first.
        let (dx, dy) = row_y(&f2, "修改时间");
        assert!(doc.click(&vp, &FixedMeasure, dx, dy).is_some());
        let f3 = doc.view(&vp, &FixedMeasure);
        assert!(pos(&f3, "docs") < pos(&f3, "beta.txt"));
        assert!(pos(&f3, "beta.txt") < pos(&f3, "alpha.txt"), "modified desc: {:?}", f3.texts());
        assert!(doc.click(&vp, &FixedMeasure, dx, dy).is_some());
        let f4 = doc.view(&vp, &FixedMeasure);
        assert!(pos(&f4, "alpha.txt") < pos(&f4, "beta.txt"), "modified asc: {:?}", f4.texts());

        // Click "名称" twice: asc then desc, keeping folder above files.
        let (nx, ny) = row_y(&f4, "名称");
        assert!(doc.click(&vp, &FixedMeasure, nx, ny).is_some());
        let f5 = doc.view(&vp, &FixedMeasure);
        assert!(pos(&f5, "alpha.txt") < pos(&f5, "beta.txt"));
        assert!(doc.click(&vp, &FixedMeasure, nx, ny).is_some());
        let f6 = doc.view(&vp, &FixedMeasure);
        assert!(pos(&f6, "docs") < pos(&f6, "beta.txt"));
        assert!(pos(&f6, "beta.txt") < pos(&f6, "alpha.txt"));
    }

    #[test]
    fn search_filter_only_filters_rows_and_resets_via_pill_or_empty_query() {
        let mut doc = sample_listing();
        let vp = Viewport::new(700, 500);
        let _ = doc.view(&vp, &FixedMeasure);
        assert!(!doc.search_filter_active());

        let hits = doc.search("beta", &vp, &FixedMeasure);
        assert_eq!(hits.len(), 1);
        assert_eq!(doc.toggle_search_filter(), Some(true));
        assert!(doc.search_filter_active());

        let ff = doc.view(&vp, &FixedMeasure);
        let t = ff.texts();
        assert!(t.contains(&"筛选结果：1 / 4 项"), "{t:?}");
        assert!(t.contains(&"显示全部"), "{t:?}");
        assert!(t.contains(&"beta.txt"), "{t:?}");
        assert!(!t.contains(&"alpha.txt"), "{t:?}");

        // Clicking the "显示全部" reset pill restores all rows.
        let (rx, ry) = row_y(&ff, "显示全部");
        assert!(doc.clickable_at(&vp, &FixedMeasure, rx, ry));
        assert!(doc.click(&vp, &FixedMeasure, rx, ry).is_some());
        assert!(!doc.search_filter_active());
        let fr = doc.view(&vp, &FixedMeasure);
        assert!(fr.texts().contains(&"alpha.txt"));

        // Clearing search query automatically clears search_filter_only.
        assert_eq!(doc.toggle_search_filter(), Some(true));
        assert!(doc.search_filter_active());
        doc.set_search_highlight("", None);
        assert!(!doc.search_filter_active());
        let fc = doc.view(&vp, &FixedMeasure);
        assert!(fc.texts().contains(&"alpha.txt"));
    }
}
