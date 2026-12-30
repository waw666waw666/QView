//! Win32 native borderless `RICHEDIT50W` inline block and whole-text editor.
//!
//! Creates a zero-border child `RICHEDIT50W` control themed seamlessly to QView's active
//! `UiColors` and `Palette`, handles keyboard shortcuts (`Ctrl+S`, `Ctrl+Enter`, `Esc`,
//! `Tab`/`Shift+Tab`, smart Markdown `Enter`, and `Ctrl+B`/`Ctrl+I`/`Ctrl+\``/`Ctrl+K`),
//! auto-resizes inline blocks via `EN_REQUESTRESIZE`, and posts [`WM_APP_EDITOR_EVENT`]
//! to the parent preview window.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
};

use qlite::documents::{
    theme::{Palette, UiColors},
    Color, EditBlockKind, EditTarget, Rect, SourceSpan,
};
use windows::{
    core::{w, PWSTR},
    Win32::{
        Foundation::{BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::DEFAULT_CHARSET,
        System::LibraryLoader::{GetModuleHandleW, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        UI::{
            Controls::{
                RichEdit::{
                    CHARFORMAT2W, CHARRANGE, CFE_BOLD, CFE_EFFECTS, CFM_BOLD, CFM_CHARSET, CFM_COLOR, CFM_FACE,
                    CFM_SIZE, EM_EXGETSEL, EM_EXLIMITTEXT, EM_EXLINEFROMCHAR, EM_EXSETSEL, EM_GETTEXTRANGE,
                    EM_REQUESTRESIZE, EM_SETBKGNDCOLOR, EM_SETCHARFORMAT, EM_SETEVENTMASK, EM_SETTEXTEX,
                    EM_SETTEXTMODE, ENM_CHANGE, ENM_REQUESTRESIZE, EN_REQUESTRESIZE, MSFTEDIT_CLASS, REQRESIZE,
                    SCF_ALL, SCF_DEFAULT, SETTEXTEX, ST_DEFAULT, ST_UNICODE, TEXTRANGEW, TM_MULTILEVELUNDO,
                    TM_PLAINTEXT,
                },
                SetWindowTheme, ShowScrollBar, EM_EMPTYUNDOBUFFER, EM_LINEINDEX, EM_LINELENGTH, EM_REPLACESEL,
                EM_SETMARGINS, NMHDR,
            },
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                GetKeyState, SetFocus, VIRTUAL_KEY, VK_B, VK_CONTROL, VK_ESCAPE, VK_I, VK_K, VK_MENU, VK_OEM_3,
                VK_PROCESSKEY, VK_RETURN, VK_S, VK_SHIFT, VK_TAB,
            },
            WindowsAndMessaging::{
                CallWindowProcW, CreateWindowExW, DestroyWindow, GetWindowLongW, MoveWindow, PostMessageW,
                SendMessageW, SetWindowLongPtrW, SetWindowLongW, SetWindowPos, ShowWindow, EC_LEFTMARGIN,
                EC_RIGHTMARGIN, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_NOHIDESEL, ES_WANTRETURN,
                GWLP_WNDPROC, GWL_STYLE, SB_VERT, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                SWP_NOZORDER, SW_HIDE, SW_SHOWNA, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CHAR, WM_GETTEXT,
                WM_GETTEXTLENGTH, WM_KEYDOWN, WM_KILLFOCUS, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_NCDESTROY, WNDPROC,
                WS_CHILD, WS_CLIPSIBLINGS, WS_VISIBLE, WS_VSCROLL,
            },
        },
    },
};

/// Posted to the parent Preview window whenever one or more [`EditorEvent`]s are queued.
pub const WM_APP_EDITOR_EVENT: u32 = WM_APP + 21;

/// Maximum editable buffer length in characters (4 MiB).
const MAX_EDITOR_CHARS: isize = 4 * 1024 * 1024;
/// Horizontal padding between outer painted accent frame and the borderless RichEdit HWND.
const FRAME_PAD_X: i32 = 6;
/// Vertical padding between outer painted accent frame and the borderless RichEdit HWND.
const FRAME_PAD_Y: i32 = 4;
/// Outer margin for whole-document editor inside `doc_rect`.
const WHOLE_DOC_MARGIN_X: i32 = 8;
const WHOLE_DOC_MARGIN_Y: i32 = 6;
/// UTF-16 LE codepage constant for `SETTEXTEX`.
const CP_UTF16_LE: u32 = 1200;

/// Events emitted asynchronously from the active [`InlineEditor`] to the Preview window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorEvent {
    /// User pressed Ctrl+Enter, Esc (whole-doc), or editor lost focus: commit text for `span`.
    Commit { session_id: u64, span: SourceSpan, text: String },
    /// User pressed Esc in an inline block: cancel active block edit without closing the Preview window.
    Cancel { session_id: u64 },
    /// User pressed Ctrl+S inside editor: commit text AND immediately save to disk.
    SaveRequested { session_id: u64, span: SourceSpan, text: String },
}

impl EditorEvent {
    /// Monotonic session identifier of the [`InlineEditor`] instance that emitted this event.
    pub fn session_id(&self) -> u64 {
        match self {
            EditorEvent::Commit { session_id, .. }
            | EditorEvent::Cancel { session_id }
            | EditorEvent::SaveRequested { session_id, .. } => *session_id,
        }
    }
}

/// Outcome of inspecting the text before the caret when `Enter` is pressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmartEnter {
    /// Let RichEdit perform a normal newline without any prefix injection.
    Default,
    /// Insert a newline followed by `prefix` (e.g. `"  - "`, `"2. "`, `"> "`, or code indent).
    Continue(String),
    /// Current line consists solely of an empty list/task/quote marker; clear the marker.
    ClearMarker,
}

static MSFTEDIT_LOADED: OnceLock<bool> = OnceLock::new();
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static EVENTS: Mutex<Vec<EditorEvent>> = Mutex::new(Vec::new());

struct SubclassData {
    orig_proc: WNDPROC,
    parent: HWND,
    span: SourceSpan,
    session_id: u64,
    closing: bool,
    suppress_killfocus: bool,
    suppress_next_char: bool,
}

thread_local! {
    static SUBCLASS_MAP: RefCell<HashMap<isize, SubclassData>> = RefCell::new(HashMap::new());
}

fn push_event(parent: HWND, event: EditorEvent) {
    {
        let mut q = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
        q.push(event);
    }
    if !parent.is_invalid() {
        unsafe {
            let _ = PostMessageW(parent, WM_APP_EDITOR_EVENT, WPARAM(0), LPARAM(0));
        }
    }
}

/// Drains and returns all queued [`EditorEvent`]s in FIFO order.
pub fn take_events() -> Vec<EditorEvent> {
    let mut guard = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

/// Drops all pending [`EditorEvent`]s so stale events from a closed or superseded session
/// can never be applied after a layout/document change.
pub fn purge_events() {
    let mut guard = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    guard.clear();
}

fn ensure_richedit_loaded() -> bool {
    *MSFTEDIT_LOADED.get_or_init(|| unsafe {
        LoadLibraryExW(w!("msftedit.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).is_ok()
    })
}

#[inline]
const fn colorref(c: Color) -> COLORREF {
    COLORREF((c.r as u32) | ((c.g as u32) << 8) | ((c.b as u32) << 16))
}

#[inline]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Normalizes `\r\n` and standalone `\r` line breaks to `\n`.
pub fn normalize_newlines(s: &str) -> String {
    if !s.as_bytes().contains(&b'\r') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Converts any line breaks (`\r\n`, `\r`, `\n`) into Windows `\r\n` for RichEdit input.
pub fn to_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push_str("\r\n");
        } else if c == '\n' {
            out.push_str("\r\n");
        } else {
            out.push(c);
        }
    }
    out
}

/// Clamps a 0-based UTF-16 code-unit caret index to a valid character boundary in `s`
/// so the caret never lands in the middle of a UTF-16 surrogate pair.
pub fn clamp_utf16_index(s: &str, utf16_idx: usize) -> usize {
    let mut acc = 0usize;
    for ch in s.chars() {
        let len = ch.len_utf16();
        if acc + len > utf16_idx {
            return acc;
        }
        acc += len;
        if acc == utf16_idx {
            return acc;
        }
    }
    acc
}

/// Computes smart `Enter` continuation behavior from `line_before_caret` and the active block kind.
pub fn smart_enter_continuation(line_before_caret: &str, kind: &EditBlockKind) -> SmartEnter {
    match kind {
        EditBlockKind::CodeFence { .. }
        | EditBlockKind::WholeText
        | EditBlockKind::MathBlock
        | EditBlockKind::AiBlock => {
            let indent: String = line_before_caret
                .chars()
                .take_while(|&c| c == ' ' || c == '\t')
                .collect();
            if indent.is_empty() {
                SmartEnter::Default
            } else {
                SmartEnter::Continue(indent)
            }
        }
        EditBlockKind::ListItem { .. } | EditBlockKind::Paragraph | EditBlockKind::Quote => {
            let indent_bytes = line_before_caret
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            let indent = &line_before_caret[..indent_bytes];
            let rest = &line_before_caret[indent_bytes..];

            // 1. Blockquote (`> `, `>> `, `> > `)
            if rest.starts_with('>') {
                let mut pos = 0usize;
                let bytes = rest.as_bytes();
                let mut prefix = String::new();
                while pos < bytes.len() && bytes[pos] == b'>' {
                    prefix.push('>');
                    pos += 1;
                    if pos < bytes.len() && bytes[pos] == b' ' {
                        prefix.push(' ');
                        pos += 1;
                    }
                }
                let after = &rest[pos..];
                if after.trim().is_empty() {
                    return SmartEnter::ClearMarker;
                }
                if !prefix.ends_with(' ') {
                    prefix.push(' ');
                }
                return SmartEnter::Continue(format!("{indent}{prefix}"));
            }

            // 2. Task list (`- [ ] `, `- [x] `, `* [X] `, `+ [ ] `)
            if let Some(first) = rest.as_bytes().first().copied() {
                if matches!(first, b'-' | b'*' | b'+') && rest.as_bytes().get(1) == Some(&b' ') {
                    let after_bullet = &rest[2..];
                    if let Some(task_rest) = after_bullet
                        .strip_prefix("[ ]")
                        .or_else(|| after_bullet.strip_prefix("[x]"))
                        .or_else(|| after_bullet.strip_prefix("[X]"))
                    {
                        if task_rest.is_empty() || task_rest.starts_with(' ') {
                            if task_rest.trim().is_empty() {
                                return SmartEnter::ClearMarker;
                            }
                            let bullet = first as char;
                            return SmartEnter::Continue(format!("{indent}{bullet} [ ] "));
                        }
                    }

                    // 3. Unordered bullet (`- `, `* `, `+ `)
                    if after_bullet.trim().is_empty() {
                        return SmartEnter::ClearMarker;
                    }
                    let bullet = first as char;
                    return SmartEnter::Continue(format!("{indent}{bullet} "));
                }
            }

            // 4. Ordered list (`1. `, `2) `)
            let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digit_len > 0 && digit_len <= 9 {
                let bytes = rest.as_bytes();
                if let Some(&delim) = bytes.get(digit_len) {
                    if matches!(delim, b'.' | b')') && bytes.get(digit_len + 1) == Some(&b' ') {
                        let after = &rest[digit_len + 2..];
                        if after.trim().is_empty() {
                            return SmartEnter::ClearMarker;
                        }
                        if let Ok(num) = rest[..digit_len].parse::<u64>() {
                            let next = num.saturating_add(1);
                            let d = delim as char;
                            return SmartEnter::Continue(format!("{indent}{next}{d} "));
                        }
                    }
                }
            }

            SmartEnter::Default
        }
        EditBlockKind::Heading(_) | EditBlockKind::TableCell => SmartEnter::Default,
    }
}

/// Toggles inline Markdown wrapping (`**`, `*`, `` ` ``) around `selected`.
///
/// Returns `(replacement_text, sel_start_utf16, sel_end_utf16)` relative to the start of the
/// replaced span:
/// - Empty selection inserts `marker + marker` with caret placed in the middle.
/// - Already wrapped selection strips both outer markers and keeps inner text selected.
/// - Unwrapped selection wraps with `marker` and keeps the wrapped text selected so pressing
///   the same shortcut again cleanly toggles it back off.
pub fn toggle_inline_wrap(selected: &str, marker: &str) -> (String, usize, usize) {
    let m_u16 = marker.encode_utf16().count();
    if selected.is_empty() {
        return (format!("{marker}{marker}"), m_u16, m_u16);
    }
    if !marker.is_empty()
        && selected.len() >= marker.len() * 2
        && selected.starts_with(marker)
        && selected.ends_with(marker)
    {
        let inner = &selected[marker.len()..selected.len() - marker.len()];
        let inner_u16 = inner.encode_utf16().count();
        return (inner.to_string(), 0, inner_u16);
    }
    let wrapped = format!("{marker}{selected}{marker}");
    let total_u16 = wrapped.encode_utf16().count();
    (wrapped, 0, total_u16)
}

/// Wraps `selected` as a Markdown link `[selected](url)` and returns `(text, sel_start_utf16, sel_end_utf16)`
/// selecting `"url"` for immediate overwrite.
pub fn wrap_markdown_link(selected: &str) -> (String, usize, usize) {
    let sel_u16 = selected.encode_utf16().count();
    let wrapped = format!("[{selected}](url)");
    let url_start = 1 + sel_u16 + 2; // `[` + selected + `](`
    let url_end = url_start + 3; // `url`
    (wrapped, url_start, url_end)
}

/// Indents (`outdent = false`) or outdents (`outdent = true`) each `\r`- or `\n`-delimited line
/// by 2 spaces (removing up to 2 leading spaces or 1 leading tab when outdenting).
/// Returns `(transformed_text, first_line_delta_chars)` where `first_line_delta_chars` is the
/// signed UTF-16 code unit delta applied to the first line.
fn indent_or_outdent_block(block: &str, outdent: bool) -> (String, i32) {
    let sep = if block.contains("\r\n") {
        "\r\n"
    } else if block.contains('\r') {
        "\r"
    } else {
        "\n"
    };
    let mut out = String::with_capacity(block.len() + 16);
    let mut first_delta = 0i32;
    for (idx, line) in block.split(sep).enumerate() {
        if idx > 0 {
            out.push_str(sep);
        }
        if !outdent {
            out.push_str("  ");
            out.push_str(line);
            if idx == 0 {
                first_delta = 2;
            }
        } else if let Some(rest) = line.strip_prefix("  ") {
            out.push_str(rest);
            if idx == 0 {
                first_delta = -2;
            }
        } else if let Some(rest) = line.strip_prefix(' ') {
            out.push_str(rest);
            if idx == 0 {
                first_delta = -1;
            }
        } else if let Some(rest) = line.strip_prefix('\t') {
            out.push_str(rest);
            if idx == 0 {
                first_delta = -1;
            }
        } else {
            out.push_str(line);
        }
    }
    (out, first_delta)
}

fn editor_bg_for(kind: &EditBlockKind, ui: &UiColors, pal: &Palette) -> Color {
    match kind {
        EditBlockKind::CodeFence { .. } | EditBlockKind::MathBlock => pal.code_bg,
        EditBlockKind::Quote => ui.quote_bg,
        _ => pal.paper,
    }
}

fn compute_whole_doc_rects(doc_rect: Rect) -> (Rect, Rect) {
    let fx = doc_rect.x + WHOLE_DOC_MARGIN_X;
    let fy = doc_rect.y + WHOLE_DOC_MARGIN_Y;
    let fw = (doc_rect.w - WHOLE_DOC_MARGIN_X * 2).max(40);
    let fh = (doc_rect.h - WHOLE_DOC_MARGIN_Y * 2).max(40);
    let frame = Rect::new(fx, fy, fw, fh);
    let inner = Rect::new(
        fx + FRAME_PAD_X,
        fy + FRAME_PAD_Y,
        (fw - FRAME_PAD_X * 2).max(24),
        (fh - FRAME_PAD_Y * 2).max(24),
    );
    (frame, inner)
}

fn compute_inline_frame(inner: Rect, doc_rect: Rect) -> Rect {
    let left = (inner.x - FRAME_PAD_X).max(doc_rect.x + 2);
    let top = (inner.y - FRAME_PAD_Y).max(doc_rect.y + 2);
    let right = (inner.right() + FRAME_PAD_X).min(doc_rect.right() - 2);
    let bottom = (inner.bottom() + FRAME_PAD_Y).min(doc_rect.bottom() - 2);
    Rect::new(left, top, (right - left).max(16), (bottom - top).max(16))
}

fn clip_inline_inner(logical: Rect, doc_rect: Rect) -> Option<Rect> {
    let min_x = doc_rect.x + FRAME_PAD_X + 2;
    let max_r = doc_rect.right() - FRAME_PAD_X - 2;
    let min_y = doc_rect.y + FRAME_PAD_Y + 2;
    let max_b = doc_rect.bottom() - FRAME_PAD_Y - 2;

    let left = logical.x.max(min_x);
    let top = logical.y.max(min_y);
    let right = logical.right().min(max_r);
    let bottom = logical.bottom().min(max_b);
    let w = right - left;
    let h = bottom - top;
    if w < 40 || h < 20 {
        None
    } else {
        Some(Rect::new(left, top, w, h))
    }
}

/// Manages the lifecycle, styling, layout, and subclassing of an active `RICHEDIT50W` editor.
pub struct InlineEditor {
    hwnd: HWND,
    parent: HWND,
    span: Option<SourceSpan>,
    whole_doc: bool,
    mono: bool,
    bold: bool,
    font_px: i32,
    min_h: i32,
    /// Unclamped inline editor rectangle in parent client coords (tracks scroll shifts).
    logical_rect: Rect,
    /// Currently applied child HWND rectangle in parent client coords.
    inner_rect: Rect,
    /// Outer frame rectangle in parent client coords for parent accent-border painting.
    frame_rect: Option<Rect>,
    /// True while vertical scrollbar is currently active on an inline block editor.
    has_vscroll: bool,
    /// Monotonic session identifier of the currently open editor (`0` when closed).
    session_id: u64,
    /// Re-entrancy guard preventing nested `EN_REQUESTRESIZE` notifications during `MoveWindow`.
    resizing: bool,
}

impl Default for InlineEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for InlineEditor {
    fn drop(&mut self) {
        self.close();
    }
}

impl InlineEditor {
    /// Creates a closed, idle [`InlineEditor`].
    pub fn new() -> Self {
        Self {
            hwnd: HWND::default(),
            parent: HWND::default(),
            span: None,
            whole_doc: false,
            mono: false,
            bold: false,
            font_px: 15,
            min_h: 28,
            logical_rect: Rect::default(),
            inner_rect: Rect::default(),
            frame_rect: None,
            has_vscroll: false,
            session_id: 0,
            resizing: false,
        }
    }

    /// True while a native `RICHEDIT50W` editor window is active.
    pub fn is_open(&self) -> bool {
        !self.hwnd.is_invalid()
    }

    /// Monotonic session ID of the active editor, or `0` when closed.
    pub fn active_session_id(&self) -> u64 {
        self.session_id
    }

    /// True when editing the whole document rather than an inline Markdown block.
    pub fn is_whole_doc(&self) -> bool {
        self.is_open() && self.whole_doc
    }

    /// Source byte span of the currently edited block, if open.
    pub fn active_span(&self) -> Option<&SourceSpan> {
        self.span.as_ref()
    }

    /// Outer frame rectangle in parent client coordinates so `viewer.rs` can paint
    /// a subtle rounded accent border around the editor.
    pub fn current_frame_rect(&self) -> Option<Rect> {
        if self.is_open() {
            self.frame_rect
        } else {
            None
        }
    }

    /// Convenience alias matching module-level [`take_events`].
    pub fn take_events() -> Vec<EditorEvent> {
        take_events()
    }

    /// Opens a borderless `RICHEDIT50W` editor for `target` inside `parent`.
    ///
    /// `target.rect` is interpreted in document-viewport coordinates (origin at `doc_rect.x, doc_rect.y`).
    pub fn open(
        &mut self,
        parent: HWND,
        target: &EditTarget,
        doc_rect: Rect,
        ui: &UiColors,
        pal: &Palette,
        wrap_enabled: bool,
    ) -> bool {
        self.close();
        if parent.is_invalid() || !ensure_richedit_loaded() {
            return false;
        }

        let min_h = (target.font_px.max(14) + 14).max(28);
        let max_h = (doc_rect.h - 24).max(80);
        let (frame_rect, inner_rect, logical_rect) = if target.whole_doc {
            let (f, i) = compute_whole_doc_rects(doc_rect);
            (Some(f), i, i)
        } else {
            let min_x = doc_rect.x + FRAME_PAD_X + 4;
            let max_r = (doc_rect.right() - FRAME_PAD_X - 4).max(min_x + 120);
            let x = (doc_rect.x + target.rect.x).clamp(min_x, (max_r - 120).max(min_x));
            let w = target.rect.w.max(180).min((max_r - x).max(120));
            let h = target.rect.h.clamp(min_h, max_h);
            let min_y = doc_rect.y + FRAME_PAD_Y + 4;
            let max_y = (doc_rect.bottom() - h - FRAME_PAD_Y - 4).max(min_y);
            let y = (doc_rect.y + target.rect.y).clamp(min_y, max_y);
            let inner = Rect::new(x, y, w, h);
            let frame = compute_inline_frame(inner, doc_rect);
            (Some(frame), inner, inner)
        };

        let mut style_bits = WS_CHILD.0
            | WS_VISIBLE.0
            | WS_CLIPSIBLINGS.0
            | (ES_MULTILINE as u32)
            | (ES_WANTRETURN as u32)
            | (ES_AUTOVSCROLL as u32)
            | (ES_NOHIDESEL as u32);
        if target.whole_doc {
            style_bits |= WS_VSCROLL.0;
        }
        if matches!(target.span.kind, EditBlockKind::CodeFence { .. } | EditBlockKind::MathBlock)
            || (matches!(target.span.kind, EditBlockKind::WholeText) && !wrap_enabled)
        {
            style_bits |= ES_AUTOHSCROLL as u32;
        }

        let hinst = unsafe { HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0) };
        let hwnd = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                MSFTEDIT_CLASS,
                w!(""),
                WINDOW_STYLE(style_bits),
                inner_rect.x,
                inner_rect.y,
                inner_rect.w,
                inner_rect.h,
                parent,
                None,
                hinst,
                None,
            )
        } {
            Ok(h) if !h.is_invalid() => h,
            _ => return false,
        };

        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        self.hwnd = hwnd;
        self.parent = parent;
        self.span = Some(target.span.clone());
        self.whole_doc = target.whole_doc;
        self.mono = target.mono;
        self.bold = target.bold;
        self.font_px = target.font_px.max(11);
        self.min_h = min_h;
        self.logical_rect = logical_rect;
        self.inner_rect = inner_rect;
        self.frame_rect = frame_rect;
        self.has_vscroll = target.whole_doc;
        self.session_id = session_id;
        self.resizing = false;

        unsafe {
            // Configure plain-text + multi-level undo BEFORE populating text.
            // Event mask is intentionally deferred until after text/format/subclass setup so
            // RichEdit never fires synchronous EN_REQUESTRESIZE/EN_CHANGE during initialization.
            let text_mode = (TM_PLAINTEXT.0 | TM_MULTILEVELUNDO.0) as usize;
            let _ = SendMessageW(hwnd, EM_SETTEXTMODE, WPARAM(text_mode), LPARAM(0));
            let _ = SendMessageW(hwnd, EM_EXLIMITTEXT, WPARAM(0), LPARAM(MAX_EDITOR_CHARS));
            let margins = ((4u32) << 16) | 4u32;
            let _ = SendMessageW(
                hwnd,
                EM_SETMARGINS,
                WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize),
                LPARAM(margins as isize),
            );
        }

        self.apply_theme(ui, pal);

        unsafe {
            let crlf = to_crlf(&target.text);
            let wide = to_wide_null(&crlf);
            let st = SETTEXTEX { flags: ST_DEFAULT | ST_UNICODE, codepage: CP_UTF16_LE };
            let _ = SendMessageW(
                hwnd,
                EM_SETTEXTEX,
                WPARAM(&st as *const SETTEXTEX as usize),
                LPARAM(wide.as_ptr() as isize),
            );
        }

        // Re-apply character formatting across the newly inserted text.
        self.apply_char_format(pal);

        unsafe {
            let _ = SendMessageW(hwnd, EM_EMPTYUNDOBUFFER, WPARAM(0), LPARAM(0));

            let caret = clamp_utf16_index(&target.text, target.caret_utf16) as i32;
            let cr = CHARRANGE { cpMin: caret, cpMax: caret };
            let _ = SendMessageW(hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&cr as *const CHARRANGE as isize));

            let new_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT = editor_subclass_proc;
            let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, new_proc as usize as isize);
            let orig_proc: WNDPROC = if prev != 0 {
                Some(std::mem::transmute::<
                    usize,
                    unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
                >(prev as usize))
            } else {
                None
            };
            SUBCLASS_MAP.with(|map| {
                map.borrow_mut().insert(
                    hwnd.0 as isize,
                    SubclassData {
                        orig_proc,
                        parent,
                        span: target.span.clone(),
                        session_id,
                        closing: false,
                        suppress_killfocus: false,
                        suppress_next_char: false,
                    },
                );
            });

            // Enable EN_REQUESTRESIZE / EN_CHANGE notifications strictly AFTER initialization.
            let _ = SendMessageW(
                hwnd,
                EM_SETEVENTMASK,
                WPARAM(0),
                LPARAM((ENM_REQUESTRESIZE | ENM_CHANGE) as isize),
            );

            if !target.whole_doc {
                let _ = PostMessageW(hwnd, EM_REQUESTRESIZE, WPARAM(0), LPARAM(0));
            }
            let _ = SetFocus(hwnd);
        }

        true
    }

    /// Handles `WM_NOTIFY` from the parent window for `EN_REQUESTRESIZE` on inline blocks.
    /// Returns `true` when the editor resized so the parent should repaint its accent frame.
    pub fn handle_notify(&mut self, lparam: LPARAM, doc_rect: Rect) -> bool {
        if !self.is_open() || self.whole_doc || self.resizing || lparam.0 == 0 {
            return false;
        }
        let hdr = unsafe { std::ptr::read_unaligned(lparam.0 as *const NMHDR) };
        if hdr.hwndFrom != self.hwnd || hdr.code != EN_REQUESTRESIZE {
            return false;
        }
        self.resizing = true;
        let changed = self.apply_request_resize(lparam, doc_rect);
        self.resizing = false;
        changed
    }

    fn apply_request_resize(&mut self, lparam: LPARAM, doc_rect: Rect) -> bool {
        let req = unsafe { std::ptr::read_unaligned(lparam.0 as *const REQRESIZE) };
        let req_rc = req.rc;

        let content_h = (req_rc.bottom - req_rc.top).max(0) + 8;
        let max_h = (doc_rect.h - 24).max(80);
        let new_h = content_h.clamp(self.min_h, max_h);
        let needs_vscroll = content_h > max_h;

        let mut changed = false;
        if needs_vscroll != self.has_vscroll {
            self.has_vscroll = needs_vscroll;
            unsafe {
                let cur = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
                let updated = if needs_vscroll {
                    cur | WS_VSCROLL.0
                } else {
                    cur & !WS_VSCROLL.0
                };
                if updated != cur {
                    let _ = SetWindowLongW(self.hwnd, GWL_STYLE, updated as i32);
                    let _ = ShowScrollBar(self.hwnd, SB_VERT, BOOL::from(needs_vscroll));
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                }
            }
            changed = true;
        }

        if new_h != self.logical_rect.h {
            self.logical_rect.h = new_h;
            let max_y = (doc_rect.bottom() - new_h - FRAME_PAD_Y - 4).max(doc_rect.y + FRAME_PAD_Y + 4);
            if self.logical_rect.y > max_y {
                self.logical_rect.y = max_y;
            }
            if let Some(vis) = clip_inline_inner(self.logical_rect, doc_rect) {
                self.inner_rect = vis;
                self.frame_rect = Some(compute_inline_frame(vis, doc_rect));
                unsafe {
                    let _ = MoveWindow(self.hwnd, vis.x, vis.y, vis.w, vis.h, BOOL::from(true));
                }
            }
            changed = true;
        }

        changed
    }

    /// Applies QView theme colors and typography to the active editor window.
    pub fn apply_theme(&self, ui: &UiColors, pal: &Palette) {
        if !self.is_open() {
            return;
        }
        let kind = self.span.as_ref().map(|s| &s.kind).unwrap_or(&EditBlockKind::Paragraph);
        let bg = editor_bg_for(kind, ui, pal);
        unsafe {
            let theme_name = if ui.dark { w!("DarkMode_Explorer") } else { w!("Explorer") };
            let _ = SetWindowTheme(self.hwnd, theme_name, None);
            let _ = SendMessageW(self.hwnd, EM_SETBKGNDCOLOR, WPARAM(0), LPARAM(colorref(bg).0 as isize));
        }
        self.apply_char_format(pal);
    }

    fn apply_char_format(&self, pal: &Palette) {
        if !self.is_open() {
            return;
        }
        let dpi = unsafe {
            let d = GetDpiForWindow(self.hwnd);
            if d == 0 { 96 } else { d }
        };
        let twips = ((self.font_px as i64 * 1440) / dpi as i64).clamp(140, 1440) as i32;
        let face = if self.mono { "Consolas" } else { "Microsoft YaHei UI" };

        let mut cf = CHARFORMAT2W::default();
        cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
        cf.Base.dwMask = CFM_FACE | CFM_SIZE | CFM_COLOR | CFM_BOLD | CFM_CHARSET;
        cf.Base.dwEffects = if self.bold { CFE_BOLD } else { CFE_EFFECTS(0) };
        cf.Base.yHeight = twips;
        cf.Base.crTextColor = colorref(pal.text);
        cf.Base.bCharSet = DEFAULT_CHARSET;
        for (dst, unit) in cf.Base.szFaceName.iter_mut().zip(face.encode_utf16().chain(Some(0))) {
            *dst = unit;
        }

        unsafe {
            let ptr = &cf as *const CHARFORMAT2W as isize;
            let _ = SendMessageW(self.hwnd, EM_SETCHARFORMAT, WPARAM(SCF_DEFAULT as usize), LPARAM(ptr));
            let _ = SendMessageW(self.hwnd, EM_SETCHARFORMAT, WPARAM(SCF_ALL as usize), LPARAM(ptr));
        }
    }

    /// Repositions the active editor when the parent scrolls or resizes.
    ///
    /// `scroll_dx` and `scroll_dy` represent the delta in document scroll offsets
    /// (`new_scroll - old_scroll`), so positive `scroll_dy` moves an inline editor upward.
    /// Whole-document editors always fill `doc_rect` with subtle padding.
    pub fn reposition(&mut self, doc_rect: Rect, scroll_dx: i32, scroll_dy: i32) {
        if !self.is_open() {
            return;
        }
        if self.whole_doc {
            let (frame, inner) = compute_whole_doc_rects(doc_rect);
            self.logical_rect = inner;
            self.inner_rect = inner;
            self.frame_rect = Some(frame);
            unsafe {
                let _ = MoveWindow(self.hwnd, inner.x, inner.y, inner.w, inner.h, BOOL::from(true));
            }
            return;
        }

        self.logical_rect.x -= scroll_dx;
        self.logical_rect.y -= scroll_dy;
        let max_w = (doc_rect.w - (FRAME_PAD_X + 4) * 2).max(120);
        if self.logical_rect.w > max_w {
            self.logical_rect.w = max_w;
        }

        if let Some(vis) = clip_inline_inner(self.logical_rect, doc_rect) {
            self.inner_rect = vis;
            self.frame_rect = Some(compute_inline_frame(vis, doc_rect));
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNA);
                let _ = MoveWindow(self.hwnd, vis.x, vis.y, vis.w, vis.h, BOOL::from(true));
            }
        } else {
            self.frame_rect = None;
            let key = self.hwnd.0 as isize;
            SUBCLASS_MAP.with(|map| {
                if let Some(d) = map.borrow_mut().get_mut(&key) {
                    d.suppress_killfocus = true;
                }
            });
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            SUBCLASS_MAP.with(|map| {
                if let Some(d) = map.borrow_mut().get_mut(&key) {
                    d.suppress_killfocus = false;
                }
            });
        }
    }

    /// Reads the current editor text normalized to `\n` line endings.
    pub fn current_text(&self) -> Option<String> {
        if !self.is_open() {
            return None;
        }
        Some(unsafe { read_all_text(self.hwnd) })
    }

    /// Closes and destroys the active editor cleanly without triggering a spurious
    /// `WM_KILLFOCUS` commit event, purging any stale queued events.
    pub fn close(&mut self) {
        let old_sid = self.session_id;
        self.session_id = 0;
        self.resizing = false;
        if old_sid != 0 {
            purge_events();
        }
        if self.hwnd.is_invalid() {
            self.span = None;
            self.frame_rect = None;
            self.whole_doc = false;
            self.has_vscroll = false;
            return;
        }
        let hwnd = self.hwnd;
        let key = hwnd.0 as isize;
        SUBCLASS_MAP.with(|map| {
            if let Some(data) = map.borrow_mut().get_mut(&key) {
                data.closing = true;
            }
        });
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        SUBCLASS_MAP.with(|map| {
            map.borrow_mut().remove(&key);
        });
        purge_events();
        self.hwnd = HWND::default();
        self.parent = HWND::default();
        self.span = None;
        self.frame_rect = None;
        self.whole_doc = false;
        self.has_vscroll = false;
    }
}

/// Reads the entire RichEdit buffer via `WM_GETTEXTLENGTH` + `WM_GETTEXT` and normalizes to `\n`.
unsafe fn read_all_text(hwnd: HWND) -> String {
    let len = SendMessageW(hwnd, WM_GETTEXTLENGTH, WPARAM(0), LPARAM(0)).0;
    if len <= 0 {
        return String::new();
    }
    let cap = (len as usize).saturating_add(2);
    let mut buf = vec![0u16; cap];
    let copied = SendMessageW(hwnd, WM_GETTEXT, WPARAM(cap), LPARAM(buf.as_mut_ptr() as isize)).0;
    let count = (copied.max(0) as usize).min(buf.len());
    let raw = String::from_utf16_lossy(&buf[..count]);
    normalize_newlines(&raw)
}

/// Reads RichEdit internal UTF-16 characters in `[start..end)` via `EM_GETTEXTRANGE`.
unsafe fn read_range_text(hwnd: HWND, start: i32, end: i32) -> String {
    if end <= start {
        return String::new();
    }
    let len = (end - start) as usize;
    let mut buf = vec![0u16; len + 1];
    let mut tr = TEXTRANGEW {
        chrg: CHARRANGE { cpMin: start, cpMax: end },
        lpstrText: PWSTR(buf.as_mut_ptr()),
    };
    let copied = SendMessageW(
        hwnd,
        EM_GETTEXTRANGE,
        WPARAM(0),
        LPARAM(&mut tr as *mut TEXTRANGEW as isize),
    )
    .0;
    let count = (copied.max(0) as usize).min(len);
    String::from_utf16_lossy(&buf[..count])
}

unsafe fn get_selection(hwnd: HWND) -> CHARRANGE {
    let mut cr = CHARRANGE::default();
    let _ = SendMessageW(hwnd, EM_EXGETSEL, WPARAM(0), LPARAM(&mut cr as *mut CHARRANGE as isize));
    cr
}

unsafe fn set_selection(hwnd: HWND, min: i32, max: i32) {
    let cr = CHARRANGE { cpMin: min, cpMax: max };
    let _ = SendMessageW(hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&cr as *const CHARRANGE as isize));
}

unsafe fn replace_selection(hwnd: HWND, text: &str) {
    let wide = to_wide_null(text);
    let _ = SendMessageW(hwnd, EM_REPLACESEL, WPARAM(1), LPARAM(wide.as_ptr() as isize));
}

unsafe fn handle_tab_key(hwnd: HWND, shift: bool) {
    let cr = get_selection(hwnd);
    if !shift && cr.cpMin == cr.cpMax {
        replace_selection(hwnd, "  ");
        return;
    }

    let first_line = SendMessageW(hwnd, EM_EXLINEFROMCHAR, WPARAM(0), LPARAM(cr.cpMin as isize)).0;
    let end_probe = if cr.cpMax > cr.cpMin { cr.cpMax - 1 } else { cr.cpMax };
    let last_line = SendMessageW(hwnd, EM_EXLINEFROMCHAR, WPARAM(0), LPARAM(end_probe as isize)).0;

    if !shift && first_line == last_line {
        replace_selection(hwnd, "  ");
        return;
    }

    let block_start = SendMessageW(hwnd, EM_LINEINDEX, WPARAM(first_line as usize), LPARAM(0)).0 as i32;
    let last_line_start = SendMessageW(hwnd, EM_LINEINDEX, WPARAM(last_line as usize), LPARAM(0)).0 as i32;
    if block_start < 0 || last_line_start < 0 {
        return;
    }
    let last_line_len = SendMessageW(hwnd, EM_LINELENGTH, WPARAM(last_line_start as usize), LPARAM(0)).0 as i32;
    let block_end = last_line_start.saturating_add(last_line_len.max(0));

    let block = read_range_text(hwnd, block_start, block_end);
    let (updated, first_delta) = indent_or_outdent_block(&block, shift);
    if updated == block {
        return;
    }

    set_selection(hwnd, block_start, block_end);
    replace_selection(hwnd, &updated);

    if cr.cpMin == cr.cpMax {
        let new_caret = (cr.cpMin + first_delta).max(block_start);
        set_selection(hwnd, new_caret, new_caret);
    } else {
        let new_len_u16 = updated.encode_utf16().count() as i32;
        set_selection(hwnd, block_start, block_start + new_len_u16);
    }
}

unsafe fn handle_smart_enter(hwnd: HWND, kind: &EditBlockKind) -> bool {
    let cr = get_selection(hwnd);
    let line_idx = SendMessageW(hwnd, EM_EXLINEFROMCHAR, WPARAM(0), LPARAM(cr.cpMin as isize)).0;
    let line_start = SendMessageW(hwnd, EM_LINEINDEX, WPARAM(line_idx as usize), LPARAM(0)).0 as i32;
    if line_start < 0 || cr.cpMin < line_start {
        return false;
    }
    let before = read_range_text(hwnd, line_start, cr.cpMin);
    match smart_enter_continuation(&before, kind) {
        SmartEnter::Default => false,
        SmartEnter::Continue(prefix) => {
            let insert = format!("\r\n{prefix}");
            replace_selection(hwnd, &insert);
            true
        }
        SmartEnter::ClearMarker => {
            set_selection(hwnd, line_start, cr.cpMax);
            replace_selection(hwnd, "");
            true
        }
    }
}

unsafe fn handle_inline_wrap(hwnd: HWND, marker: &str) {
    let cr = get_selection(hwnd);
    let selected = read_range_text(hwnd, cr.cpMin, cr.cpMax);
    let m_u16 = marker.encode_utf16().count() as i32;

    // If user selected only the inner word inside existing surrounding markers, unwrap seamlessly.
    if !selected.is_empty()
        && !(selected.len() >= marker.len() * 2 && selected.starts_with(marker) && selected.ends_with(marker))
        && cr.cpMin >= m_u16
    {
        let before = read_range_text(hwnd, cr.cpMin - m_u16, cr.cpMin);
        let after = read_range_text(hwnd, cr.cpMax, cr.cpMax + m_u16);
        if before == marker && after == marker {
            set_selection(hwnd, cr.cpMin - m_u16, cr.cpMax + m_u16);
            replace_selection(hwnd, &selected);
            let inner_u16 = selected.encode_utf16().count() as i32;
            let start = cr.cpMin - m_u16;
            set_selection(hwnd, start, start + inner_u16);
            return;
        }
    }

    let (replacement, rel_start, rel_end) = toggle_inline_wrap(&selected, marker);
    replace_selection(hwnd, &replacement);
    set_selection(hwnd, cr.cpMin + rel_start as i32, cr.cpMin + rel_end as i32);
}

unsafe fn handle_link_wrap(hwnd: HWND) {
    let cr = get_selection(hwnd);
    let selected = read_range_text(hwnd, cr.cpMin, cr.cpMax);
    let (replacement, rel_start, rel_end) = wrap_markdown_link(&selected);
    replace_selection(hwnd, &replacement);
    set_selection(hwnd, cr.cpMin + rel_start as i32, cr.cpMin + rel_end as i32);
}

unsafe extern "system" fn editor_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let key = hwnd.0 as isize;
    let orig_proc = SUBCLASS_MAP.with(|map| map.borrow().get(&key).and_then(|d| d.orig_proc));

    match msg {
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            // Inline blocks without a vertical scrollbar forward wheel scrolling straight to the
            // parent preview window so scrolling past an open block stays seamless.
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            if (style & WS_VSCROLL.0) == 0 {
                let parent = SUBCLASS_MAP.with(|map| map.borrow().get(&key).map(|d| d.parent));
                if let Some(parent) = parent {
                    if !parent.is_invalid() {
                        let _ = SendMessageW(parent, msg, wparam, lparam);
                        return LRESULT(0);
                    }
                }
            }
        }
        WM_CHAR => {
            let suppress = SUBCLASS_MAP.with(|map| {
                let mut m = map.borrow_mut();
                if let Some(d) = m.get_mut(&key) {
                    if d.suppress_next_char {
                        d.suppress_next_char = false;
                        return true;
                    }
                }
                false
            });
            if suppress {
                return LRESULT(0);
            }
            // Swallow stray control characters for shortcuts so RichEdit does not beep.
            let ch = wparam.0 as u32;
            let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
            if ch == 0x1B || (ctrl && matches!(ch, 0x02 | 0x09 | 0x0A | 0x0B | 0x13)) {
                return LRESULT(0);
            }
        }
        WM_KEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            if vk != VK_PROCESSKEY {
                let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                let alt = (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;

                let info = SUBCLASS_MAP.with(|map| {
                    map.borrow()
                        .get(&key)
                        .map(|d| (d.parent, d.span.clone(), d.session_id))
                });

                if let Some((parent, span, session_id)) = info {
                    // Ctrl+S: save immediately; inline blocks mark closing so focus loss before
                    // WM_APP_EDITOR_EVENT cannot double-emit Commit.
                    if ctrl && !shift && !alt && vk == VK_S {
                        let is_whole = matches!(span.kind, EditBlockKind::WholeText);
                        SUBCLASS_MAP.with(|map| {
                            if let Some(d) = map.borrow_mut().get_mut(&key) {
                                d.suppress_next_char = true;
                                if !is_whole {
                                    d.closing = true;
                                }
                            }
                        });
                        let text = read_all_text(hwnd);
                        push_event(parent, EditorEvent::SaveRequested { session_id, span, text });
                        return LRESULT(0);
                    }

                    // Ctrl+Enter: commit edit.
                    if ctrl && !alt && vk == VK_RETURN {
                        SUBCLASS_MAP.with(|map| {
                            if let Some(d) = map.borrow_mut().get_mut(&key) {
                                d.suppress_next_char = true;
                                d.closing = true;
                            }
                        });
                        let text = read_all_text(hwnd);
                        push_event(parent, EditorEvent::Commit { session_id, span, text });
                        return LRESULT(0);
                    }

                    // Esc: whole-doc commits edits ("Esc 完成") so Ctrl+Z/Ctrl+S/guard_unsaved
                    // preserve the user's changes; inline Markdown blocks cancel just this block.
                    if !ctrl && !alt && vk == VK_ESCAPE {
                        let is_whole = matches!(span.kind, EditBlockKind::WholeText);
                        SUBCLASS_MAP.with(|map| {
                            if let Some(d) = map.borrow_mut().get_mut(&key) {
                                d.suppress_next_char = true;
                                d.closing = true;
                            }
                        });
                        if is_whole {
                            let text = read_all_text(hwnd);
                            push_event(parent, EditorEvent::Commit { session_id, span, text });
                        } else {
                            push_event(parent, EditorEvent::Cancel { session_id });
                        }
                        return LRESULT(0);
                    }

                    // Tab / Shift+Tab indentation in code, math, whole-text, and list blocks.
                    if !ctrl && !alt && vk == VK_TAB {
                        if matches!(
                            span.kind,
                            EditBlockKind::CodeFence { .. }
                                | EditBlockKind::MathBlock
                                | EditBlockKind::WholeText
                                | EditBlockKind::ListItem { .. }
                        ) {
                            SUBCLASS_MAP.with(|map| {
                                if let Some(d) = map.borrow_mut().get_mut(&key) {
                                    d.suppress_next_char = true;
                                }
                            });
                            handle_tab_key(hwnd, shift);
                            return LRESULT(0);
                        }
                    }

                    // Smart Enter (plain Enter without modifiers).
                    if !ctrl && !shift && !alt && vk == VK_RETURN {
                        if handle_smart_enter(hwnd, &span.kind) {
                            SUBCLASS_MAP.with(|map| {
                                if let Some(d) = map.borrow_mut().get_mut(&key) {
                                    d.suppress_next_char = true;
                                }
                            });
                            return LRESULT(0);
                        }
                    }

                    // Inline Markdown formatting shortcuts for non-code blocks.
                    let is_markdown_inline = !matches!(
                        span.kind,
                        EditBlockKind::CodeFence { .. }
                            | EditBlockKind::MathBlock
                            | EditBlockKind::WholeText
                    );
                    if is_markdown_inline && ctrl && !shift && !alt {
                        match vk {
                            VK_B => {
                                SUBCLASS_MAP.with(|map| {
                                    if let Some(d) = map.borrow_mut().get_mut(&key) {
                                        d.suppress_next_char = true;
                                    }
                                });
                                handle_inline_wrap(hwnd, "**");
                                return LRESULT(0);
                            }
                            VK_I => {
                                SUBCLASS_MAP.with(|map| {
                                    if let Some(d) = map.borrow_mut().get_mut(&key) {
                                        d.suppress_next_char = true;
                                    }
                                });
                                handle_inline_wrap(hwnd, "*");
                                return LRESULT(0);
                            }
                            VK_OEM_3 => {
                                SUBCLASS_MAP.with(|map| {
                                    if let Some(d) = map.borrow_mut().get_mut(&key) {
                                        d.suppress_next_char = true;
                                    }
                                });
                                handle_inline_wrap(hwnd, "`");
                                return LRESULT(0);
                            }
                            VK_K => {
                                SUBCLASS_MAP.with(|map| {
                                    if let Some(d) = map.borrow_mut().get_mut(&key) {
                                        d.suppress_next_char = true;
                                    }
                                });
                                handle_link_wrap(hwnd);
                                return LRESULT(0);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        WM_KILLFOCUS => {
            let res = CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam);
            let commit_target = SUBCLASS_MAP.with(|map| {
                let mut m = map.borrow_mut();
                let d = m.get_mut(&key)?;
                if d.closing || d.suppress_killfocus {
                    return None;
                }
                d.closing = true;
                Some((d.parent, d.span.clone(), d.session_id))
            });
            if let Some((parent, span, session_id)) = commit_target {
                let text = read_all_text(hwnd);
                push_event(parent, EditorEvent::Commit { session_id, span, text });
            }
            return res;
        }
        WM_NCDESTROY => {
            SUBCLASS_MAP.with(|map| {
                map.borrow_mut().remove(&key);
            });
        }
        _ => {}
    }

    CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_enter_bullets_and_clear() {
        let list_kind = EditBlockKind::ListItem { marker: "-".into(), task: None };
        assert_eq!(
            smart_enter_continuation("- item one", &list_kind),
            SmartEnter::Continue("- ".into())
        );
        assert_eq!(
            smart_enter_continuation("  * nested", &EditBlockKind::Paragraph),
            SmartEnter::Continue("  * ".into())
        );
        assert_eq!(
            smart_enter_continuation("+ plus item", &EditBlockKind::Paragraph),
            SmartEnter::Continue("+ ".into())
        );
        assert_eq!(
            smart_enter_continuation("- ", &list_kind),
            SmartEnter::ClearMarker
        );
        assert_eq!(
            smart_enter_continuation("   *   ", &list_kind),
            SmartEnter::ClearMarker
        );
        // Thematic breaks must not trigger list continuation.
        assert_eq!(
            smart_enter_continuation("---", &EditBlockKind::Paragraph),
            SmartEnter::Default
        );
    }

    #[test]
    fn smart_enter_task_lists() {
        let kind = EditBlockKind::ListItem { marker: "-".into(), task: Some(false) };
        assert_eq!(
            smart_enter_continuation("- [ ] buy milk", &kind),
            SmartEnter::Continue("- [ ] ".into())
        );
        assert_eq!(
            smart_enter_continuation("  - [x] finished task", &kind),
            SmartEnter::Continue("  - [ ] ".into())
        );
        assert_eq!(
            smart_enter_continuation("* [X] done", &EditBlockKind::Paragraph),
            SmartEnter::Continue("* [ ] ".into())
        );
        assert_eq!(
            smart_enter_continuation("- [ ] ", &kind),
            SmartEnter::ClearMarker
        );
        assert_eq!(
            smart_enter_continuation("  - [x]", &kind),
            SmartEnter::ClearMarker
        );
    }

    #[test]
    fn smart_enter_ordered_lists_and_quotes() {
        assert_eq!(
            smart_enter_continuation("1. first", &EditBlockKind::Paragraph),
            SmartEnter::Continue("2. ".into())
        );
        assert_eq!(
            smart_enter_continuation("  9) ninth", &EditBlockKind::Paragraph),
            SmartEnter::Continue("  10) ".into())
        );
        assert_eq!(
            smart_enter_continuation("3. ", &EditBlockKind::Paragraph),
            SmartEnter::ClearMarker
        );
        assert_eq!(
            smart_enter_continuation("> quoted line", &EditBlockKind::Quote),
            SmartEnter::Continue("> ".into())
        );
        assert_eq!(
            smart_enter_continuation("> > nested", &EditBlockKind::Quote),
            SmartEnter::Continue("> > ".into())
        );
        assert_eq!(
            smart_enter_continuation("> ", &EditBlockKind::Quote),
            SmartEnter::ClearMarker
        );
    }

    #[test]
    fn smart_enter_code_and_whole_text_indent() {
        let code = EditBlockKind::CodeFence { lang: "rust".into() };
        assert_eq!(
            smart_enter_continuation("    let x = 1;", &code),
            SmartEnter::Continue("    ".into())
        );
        assert_eq!(
            smart_enter_continuation("\t\tfn main()", &EditBlockKind::WholeText),
            SmartEnter::Continue("\t\t".into())
        );
        assert_eq!(
            smart_enter_continuation("plain line", &code),
            SmartEnter::Default
        );
    }

    #[test]
    fn toggle_inline_wrap_cases() {
        // Empty selection places caret between markers.
        assert_eq!(toggle_inline_wrap("", "**"), ("****".into(), 2, 2));
        assert_eq!(toggle_inline_wrap("", "`"), ("``".into(), 1, 1));

        // Wrap and unwrap roundtrip (ASCII & CJK).
        let (wrapped, s, e) = toggle_inline_wrap("hello", "**");
        assert_eq!(wrapped, "**hello**");
        assert_eq!((s, e), (0, 9));
        assert_eq!(toggle_inline_wrap(&wrapped, "**"), ("hello".into(), 0, 5));

        let (cjk, s2, e2) = toggle_inline_wrap("中文", "*");
        assert_eq!(cjk, "*中文*");
        assert_eq!((s2, e2), (0, 4));
        assert_eq!(toggle_inline_wrap(&cjk, "*"), ("中文".into(), 0, 2));

        // Link wrapping selects `url`.
        assert_eq!(wrap_markdown_link("QView"), ("[QView](url)".into(), 8, 11));
        assert_eq!(wrap_markdown_link(""), ("[](url)".into(), 3, 6));
    }

    #[test]
    fn newline_and_utf16_caret_normalization() {
        assert_eq!(normalize_newlines("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(to_crlf("a\nb\r\nc\rd"), "a\r\nb\r\nc\r\nd");

        // Surrogate pair (4-byte UTF-8 / 2 UTF-16 code units) must not be split.
        let s = "a😀b"; // UTF-16: 'a'(1) + '😀'(2) + 'b'(1) = 4
        assert_eq!(clamp_utf16_index(s, 0), 0);
        assert_eq!(clamp_utf16_index(s, 1), 1);
        assert_eq!(clamp_utf16_index(s, 2), 1); // Inside surrogate pair -> snaps to boundary 1
        assert_eq!(clamp_utf16_index(s, 3), 3);
        assert_eq!(clamp_utf16_index(s, 99), 4);
    }

    #[test]
    fn indent_and_outdent_lines() {
        let (indented, d1) = indent_or_outdent_block("a\r  b", false);
        assert_eq!(indented, "  a\r    b");
        assert_eq!(d1, 2);

        let (outdented, d2) = indent_or_outdent_block("  a\r b\r\tc\rd", true);
        assert_eq!(outdented, "a\rb\rc\rd");
        assert_eq!(d2, -2);
    }

    #[test]
    fn event_queue_session_id_ordering_filtering_and_purge() {
        purge_events();
        assert!(take_events().is_empty());

        let span = SourceSpan {
            outer_start: 0,
            outer_end: 5,
            inner_start: 0,
            inner_end: 5,
            kind: EditBlockKind::Paragraph,
        };
        let sid1 = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let sid2 = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        assert!(sid2 > sid1);

        push_event(
            HWND::default(),
            EditorEvent::Commit { session_id: sid1, span: span.clone(), text: "stale".into() },
        );
        push_event(HWND::default(), EditorEvent::Cancel { session_id: sid1 });
        push_event(
            HWND::default(),
            EditorEvent::SaveRequested { session_id: sid2, span: span.clone(), text: "fresh".into() },
        );

        let drained = take_events();
        assert_eq!(drained.len(), 3);
        assert_eq!(drained[0].session_id(), sid1);
        assert_eq!(drained[1].session_id(), sid1);
        assert_eq!(drained[2].session_id(), sid2);

        // Filtering by active session id discards stale session events and retains only active ones.
        let kept: Vec<_> = drained.into_iter().filter(|ev| ev.session_id() == sid2).collect();
        assert_eq!(
            kept,
            vec![EditorEvent::SaveRequested { session_id: sid2, span: span.clone(), text: "fresh".into() }]
        );

        // `purge_events()` clears any remaining queued events completely.
        push_event(
            HWND::default(),
            EditorEvent::Commit { session_id: sid2, span, text: "pending".into() },
        );
        purge_events();
        assert!(take_events().is_empty());
    }
}
