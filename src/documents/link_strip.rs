//! The strip along the bottom of a preview whose file links to pictures on another computer
//! that weren't opened ([`super::linked`]). It names the computers and why, and offers to load
//! them for this file only, after a second click on a plain warning. For a file with a Mark of
//! the Web from the Internet (downloaded, or saved from an email) it only says why: that is the
//! file Microsoft turned the preview pane off for. Hide puts it away for this file.
//!
//! The strip wraps the document: the document gets the window less the strip, and every call
//! outside the strip goes to it unchanged.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::host_frame::mix;

use super::{
    file_access::Allow,
    linked::{self, Check, Trusted},
    media::PlayKey,
    theme, ui_icons, Align, Color, Dash, Document, Frame, Item, Measure, OpenContext, Rect, Selectable, Size, TextStyle, Viewport,
};

/// Opens a file with its links judged by the given [`Check`].
pub type OpenChecked = fn(&Path, &OpenContext, Arc<Check>) -> Result<Box<dyn Document>, String>;

/// Opens the document again with these servers loaded too (a Viewer in an AppContainer asks
/// the Helper first, which asks the user: see `file_access::allow_servers`).
pub type Reopen = Box<dyn FnMut(&[String]) -> Result<Reopened, String>>;

/// What a [`Reopen`] did.
pub enum Reopened {
    /// The document again, and the servers its links still skip.
    Loaded(Box<dyn Document>, Vec<String>),
    /// The user said no where they were asked again.
    Refused,
    /// The user is being asked, under this number; [`Document::servers_answered`] says when
    /// they have answered.
    Asking(u32),
}

// Metrics at 96 dpi (the strip does not zoom with the content).
const H: i32 = 56;
const PAD: i32 = 14;
const FONT: i32 = 12;
const BUTTON_H: i32 = 28;
const BUTTON_PAD: i32 = 14;
const GAP: i32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Says what was skipped, with Load (unless from the Internet) and Hide.
    Note,
    /// The warning, with Load anyway and Cancel.
    Asking,
    /// The Helper is asking the user this question (by number), in a window of its own.
    Waiting(u32),
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Load,
    LoadAnyway,
    Cancel,
    Hide,
}

pub struct LinkStrip {
    inner: Box<dyn Document>,
    servers: Vec<String>,
    allowed: Vec<String>,
    from_internet: bool,
    reopen: Reopen,
    state: State,
    /// Why loading failed, shown in the note.
    failed: Option<String>,
    /// Where the buttons were drawn, for clicks.
    buttons: Vec<(Rect, Button)>,
    /// Index into `buttons` currently hovered by the mouse pointer.
    hover_btn: Option<usize>,
}

/// Opens a document whose file links to others by path, through `open` with a [`Check`] for
/// its folder, and adds the strip if any link named a computer that wasn't opened. Files with no
/// such links cost nothing more: the Mark of the Web is read only when there is a strip.
pub fn open(path: &Path, ctx: &OpenContext, open: OpenChecked) -> Result<Box<dyn Document>, String> {
    let servers = ctx.trusted_servers.clone();
    let links = Arc::new(Check::for_file(path, Trusted { servers: servers.clone(), this_file: Vec::new() }));
    let doc = open(path, ctx, links.clone())?;
    let skipped = links.skipped();
    if skipped.is_empty() {
        return Ok(doc);
    }
    let (file, host, show_all) = (path.to_path_buf(), ctx.host, ctx.show_all);
    let reopen: Reopen = Box::new(move |allowed| {
        match super::file_access::allow_servers(&file, allowed) {
            Allow::Yes => {}
            Allow::No => return Ok(Reopened::Refused),
            Allow::Asking(ask) => return Ok(Reopened::Asking(ask)),
        }
        // Copied rather than mapped: the first document still holds the file.
        let ctx = OpenContext { copy_files: true, trusted_servers: servers.clone(), host, show_all, ..OpenContext::default() };
        let links = Arc::new(Check::for_file(&file, Trusted { servers: servers.clone(), this_file: allowed.to_vec() }));
        let doc = open(&file, &ctx, links.clone())?;
        Ok(Reopened::Loaded(doc, links.skipped()))
    });
    Ok(wrap(doc, skipped, linked::from_internet(path), reopen))
}

/// `inner`, with the strip when `servers` (as `\\host`) is not empty.
pub fn wrap(inner: Box<dyn Document>, servers: Vec<String>, from_internet: bool, reopen: Reopen) -> Box<dyn Document> {
    if servers.is_empty() {
        return inner;
    }
    Box::new(LinkStrip { inner, servers, allowed: Vec::new(), from_internet, reopen, state: State::Note, buttons: Vec::new(), hover_btn: None, failed: None })
}

/// The most characters of a computer's name the strip shows.
const NAME_MAX: usize = 40;

/// `name`, or the end of it after `…` when it is long: the end is the domain that says whose
/// computer it is.
fn short(name: &str) -> String {
    let n = name.chars().count();
    if n <= NAME_MAX {
        return name.to_string();
    }
    let tail: String = name.chars().skip(n - (NAME_MAX - 1)).collect();
    format!("…{tail}")
}

impl LinkStrip {
    fn showing(&self) -> bool {
        self.state != State::Hidden && !self.servers.is_empty()
    }

    /// The strip's height in `vp`, 0 when there is none or the window is too small for it.
    fn height(&self, vp: &Viewport) -> i32 {
        let h = vp.zoomed(1.0).px(H);
        if self.showing() && !vp.text_only && vp.height > 3 * h {
            h
        } else {
            0
        }
    }

    /// `vp` less the strip.
    fn above(&self, vp: &Viewport) -> Viewport {
        Viewport { height: vp.height - self.height(vp), ..*vp }
    }

    fn names(&self) -> String {
        match self.servers.as_slice() {
            [one] => short(one),
            [a, b] => format!("{} 和 {}", short(a), short(b)),
            [first, rest @ ..] => format!("{} 及另外 {} 台主机", short(first), rest.len()),
            [] => String::new(),
        }
    }

    fn lines(&self) -> (String, String) {
        let names = self.names();
        match self.state {
            State::Asking => (
                format!("仅在信任 {names} 及文件发送方时才加载外部图片"),
                "继续加载将通过 Windows 凭据向该主机发起访问。".to_string(),
            ),
            State::Waiting(_) => (
                format!("请在弹出的确认窗口中响应是否加载 {names} 上的图片"),
                "确认窗口已独立打开。".to_string(),
            ),
            _ if self.failed.is_some() => (format!("无法加载 {names} 上的外部图片"), self.failed.clone().unwrap_or_default()),
            _ if self.from_internet => (
                format!("已阻止加载来自 {names} 的外部图片"),
                "此文件来自互联网，加载外部图片可能会向该主机发送您的 Windows 凭据。".to_string(),
            ),
            _ => (
                format!("未加载来自 {names} 的外部图片"),
                "加载外部图片可能会向该主机发送您的 Windows 凭据。".to_string(),
            ),
        }
    }

    fn button_set(&self) -> &'static [(Button, &'static str)] {
        match self.state {
            State::Asking => &[(Button::LoadAnyway, "仍要加载"), (Button::Cancel, "取消")],
            State::Waiting(_) => &[(Button::Hide, "隐藏")],
            _ if self.from_internet || self.failed.is_some() => &[(Button::Hide, "隐藏")],
            _ => &[(Button::Load, "加载图片"), (Button::Hide, "隐藏")],
        }
    }

    fn draw(&mut self, f: &mut Frame, vp: &Viewport, m: &dyn Measure) {
        self.buttons.clear();
        let h = self.height(vp);
        if h == 0 {
            return;
        }
        let u = vp.zoomed(1.0);
        let ui = theme::ui_colors();
        let bg = mix(ui.bar_bg, ui.flash_bg, if ui.dark { 0.42 } else { 0.48 });
        let edge = mix(ui.border_strong, Color::hex(0xB89340), if ui.dark { 0.35 } else { 0.28 });
        let warn_accent = if ui.dark { Color::hex(0xD4A84F) } else { Color::hex(0xB5842A) };
        let top = vp.height - h;
        let stroke_w = u.px(1).max(1) as f32;

        f.fill(Rect::new(0, top, vp.width, h), bg);
        f.fill(Rect::new(0, top, vp.width, u.px(1).max(1)), edge);

        // Subtle left amber indicator bar.
        let bar_w = u.px(3).max(2);
        let bar_pad_y = u.px(10);
        ui_icons::rounded_box(
            f,
            Rect::new(u.px(6), top + bar_pad_y, bar_w, (h - 2 * bar_pad_y).max(u.px(12))),
            bar_w as f32 * 0.5,
            Some(warn_accent),
            None,
        );

        let (pad, gap) = (u.px(PAD), u.px(GAP));
        let left_text_x = u.px(6) + bar_w + u.px(10);

        // Rounded capsule buttons from the right.
        let style = TextStyle { align: Align::Center, ..TextStyle::sized(u.px(FONT)) };
        let lh_btn = m.line_height(&style);
        let bh = u.px(BUTTON_H).max(lh_btn + u.px(8));
        let by = top + (h - bh) / 2;
        let radius = (bh as f32 * 0.5).min(u.px(14) as f32);
        let mut right = vp.width - pad;
        for &(button, label) in self.button_set().iter().rev() {
            let idx = self.buttons.len();
            let hovered = self.hover_btn == Some(idx);
            let bw = m.text_width(label, &style) + 2 * u.px(BUTTON_PAD);
            let r = Rect::new(right - bw, by, bw, bh);
            let primary = matches!(button, Button::Load | Button::LoadAnyway);
            if primary {
                let fill = if hovered {
                    mix(ui.accent, if ui.dark { Color::BLACK } else { Color::WHITE }, 0.16)
                } else {
                    ui.accent
                };
                ui_icons::rounded_box(f, r, radius, Some(fill), None);
                f.text(Rect::new(r.x, r.y + (r.h - lh_btn) / 2, r.w, lh_btn), label, style.colored(ui.accent_fg));
            } else {
                let fill = if hovered { ui.surface_hover } else { ui.surface };
                let border = if hovered { ui.text_muted } else { ui.border_strong };
                ui_icons::rounded_box(f, r, radius, Some(fill), Some((border, stroke_w, Dash::Solid)));
                f.text(Rect::new(r.x, r.y + (r.h - lh_btn) / 2, r.w, lh_btn), label, style.colored(ui.text));
            }
            self.buttons.push((r, button));
            right = r.x - gap;
        }

        // Two lines of text on the left.
        let (first, second) = self.lines();
        let bold = TextStyle { bold: true, ..TextStyle::sized(u.px(FONT)) }.colored(ui.text);
        let plain = TextStyle::sized(u.px(FONT)).colored(ui.text_2);
        let lh = m.line_height(&plain);
        let line_gap = u.px(2);
        let w = (right - left_text_x).max(0);
        let y = top + ((h - 2 * lh - line_gap) / 2).max(0);
        f.text(Rect::new(left_text_x, y, w, lh), first, bold);
        f.text(Rect::new(left_text_x, y + lh + line_gap, w, lh), second, plain);
    }

    fn press(&mut self, button: Button) {
        self.hover_btn = None;
        match button {
            // Where the file access asks the user itself (a contained Viewer's Helper, in a
            // window of its own: a Viewer there could draw any answer it liked in this strip).
            Button::Load if super::file_access::asks_user() => self.load(),
            Button::Load => self.state = State::Asking,
            Button::Cancel => self.state = State::Note,
            Button::Hide => self.state = State::Hidden,
            Button::LoadAnyway => self.load(),
        }
    }

    fn load(&mut self) {
        let mut allowed = self.allowed.clone();
        allowed.extend(self.servers.iter().cloned());
        self.state = State::Note;
        match (self.reopen)(&allowed) {
            Ok(Reopened::Loaded(doc, still)) => {
                self.inner = doc;
                self.allowed = allowed;
                self.servers = still;
            }
            Ok(Reopened::Refused) => {}
            Ok(Reopened::Asking(ask)) => self.state = State::Waiting(ask),
            Err(why) => self.failed = Some(why),
        }
    }

    fn button_index_at(&self, x: i32, y: i32) -> Option<usize> {
        self.buttons.iter().position(|(r, _)| x >= r.x && x < r.right() && y >= r.y && y < r.bottom())
    }

    fn button_at(&self, x: i32, y: i32) -> Option<Button> {
        self.button_index_at(x, y).map(|i| self.buttons[i].1)
    }
}

impl Document for LinkStrip {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        let h = self.height(vp);
        let mut f = self.inner.view(&self.above(vp), m);
        if h > 0 {
            // The last of the content can still be scrolled up from under the strip.
            if f.extent.height > vp.height - h {
                f.extent = Size { width: f.extent.width, height: f.extent.height + h };
            }
            // Nothing of the document is drawn under the strip.
            f.items.retain(|i| !matches!(i, Item::Text { rect, .. } if rect.y >= vp.height - h));
            self.draw(&mut f, vp, m);
        } else {
            self.buttons.clear();
            self.hover_btn = None;
        }
        f
    }

    fn tabs(&self) -> Vec<String> {
        self.inner.tabs()
    }

    fn active_tab(&self) -> usize {
        self.inner.active_tab()
    }

    fn select_tab(&mut self, index: usize) -> bool {
        self.inner.select_tab(index)
    }

    fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        self.click_with(vp, m, x, y, false, false)
    }

    fn click_with(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        let h = self.height(vp);
        if h > 0 && y >= vp.height - h {
            let button = self.button_at(x, y)?;
            self.press(button);
            return Some(*vp);
        }
        self.inner.click_with(&self.above(vp), m, x, y, ctrl, shift).map(|v| Viewport { height: vp.height, ..v })
    }

    fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        let h = self.height(vp);
        if h > 0 && y >= vp.height - h {
            return self.button_at(x, y).is_some();
        }
        self.inner.clickable_at(&self.above(vp), m, x, y)
    }

    fn hover(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        let h = self.height(vp);
        let above = self.above(vp);
        if x < 0 || y < 0 {
            let strip_changed = self.hover_btn.take().is_some();
            let inner_changed = self.inner.hover(&above, m, -1, -1);
            return strip_changed || inner_changed;
        }
        if h > 0 && y >= vp.height - h {
            let next = self.button_index_at(x, y);
            let strip_changed = std::mem::replace(&mut self.hover_btn, next) != next;
            let inner_changed = self.inner.hover(&above, m, -1, -1);
            return strip_changed || inner_changed;
        }
        let strip_changed = self.hover_btn.take().is_some();
        let inner_changed = self.inner.hover(&above, m, x, y);
        strip_changed || inner_changed
    }

    fn press_visual(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        let h = self.height(vp);
        let above = self.above(vp);
        if x < 0 || y < 0 || (h > 0 && y >= vp.height - h) {
            return self.inner.press_visual(&above, m, -1, -1);
        }
        self.inner.press_visual(&above, m, x, y)
    }

    fn click_on_release_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        let h = self.height(vp);
        if h > 0 && y >= vp.height - h {
            return false;
        }
        self.inner.click_on_release_at(&self.above(vp), m, x, y)
    }

    fn list_key(&mut self, vp: &Viewport, m: &dyn Measure, cmd: i32) -> Option<Viewport> {
        self.inner.list_key(&self.above(vp), m, cmd).map(|v| Viewport { height: vp.height, ..v })
    }

    fn selectable(&mut self) -> Selectable<'_> {
        self.inner.selectable()
    }

    fn busy(&self) -> bool {
        self.inner.busy()
    }

    fn capped(&self) -> bool {
        self.inner.capped()
    }

    fn show_all(&self) -> Option<crate::documents::show_all::AllCost> {
        self.inner.show_all()
    }

    fn view_key(&self) -> Option<&'static str> {
        self.inner.view_key()
    }

    fn stop_before_exit(&self) -> bool {
        self.inner.stop_before_exit()
    }

    fn page_at(&self, vp: &Viewport) -> Option<usize> {
        self.inner.page_at(&self.above(vp))
    }

    fn page_scroll(&self, vp: &Viewport, page: usize) -> Option<i32> {
        self.inner.page_scroll(&self.above(vp), page)
    }

    fn media_key(&mut self, key: PlayKey) -> bool {
        self.inner.media_key(key)
    }

    fn drag(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        let above = self.above(vp);
        self.inner.drag(&above, x, y)
    }

    fn take_volume(&mut self) -> Option<u8> {
        self.inner.take_volume()
    }

    fn repaint_after(&self) -> Option<u32> {
        self.inner.repaint_after()
    }

    fn servers_answered(&mut self, ask: u32, yes: bool) -> bool {
        if self.state != State::Waiting(ask) {
            return self.inner.servers_answered(ask, yes);
        }
        if yes {
            // Asked again: the Helper kept the yes, so this answer comes at once.
            self.load();
        } else {
            self.state = State::Note;
        }
        true
    }

    fn outline(&self) -> Vec<super::outline::OutlineItem> {
        self.inner.outline()
    }

    fn outline_scroll(&self, vp: &Viewport, item: &super::outline::OutlineItem) -> i32 {
        self.inner.outline_scroll(&self.above(vp), item)
    }

    fn active_outline(&self, vp: &Viewport) -> Option<usize> {
        self.inner.active_outline(&self.above(vp))
    }

    fn docx_exact_mode(&self) -> Option<bool> {
        self.inner.docx_exact_mode()
    }

    fn docx_upgrading(&self) -> bool {
        self.inner.docx_upgrading()
    }

    fn toggle_docx_mode(&mut self) -> bool {
        self.inner.toggle_docx_mode()
    }

    fn apply_word_pdf(&mut self, pdf: Box<dyn Document>) -> bool {
        self.inner.apply_word_pdf(pdf)
    }

    fn word_pdf_failed(&mut self) {
        self.inner.word_pdf_failed();
    }

    fn md_filter_ai(&self) -> Option<bool> {
        self.inner.md_filter_ai()
    }

    fn set_md_filter_ai(&mut self, on: bool) -> bool {
        self.inner.set_md_filter_ai(on)
    }

    fn rotate_image_cw(&mut self) -> bool {
        self.inner.rotate_image_cw()
    }

    fn image_rotate_steps(&self) -> u8 {
        self.inner.image_rotate_steps()
    }

    fn toggle_image_checker(&mut self) -> bool {
        self.inner.toggle_image_checker()
    }

    fn image_checker(&self) -> bool {
        self.inner.image_checker()
    }

    fn in_subview(&self) -> bool {
        self.inner.in_subview()
    }

    fn subview_trail(&self) -> Vec<String> {
        self.inner.subview_trail()
    }

    fn subview_path(&self) -> Option<PathBuf> {
        self.inner.subview_path()
    }

    fn go_back(&mut self) -> Option<Viewport> {
        self.inner.go_back()
    }

    fn search(&mut self, query: &str, vp: &Viewport, m: &dyn Measure) -> Vec<super::SearchHit> {
        self.inner.search(query, &self.above(vp), m)
    }

    fn set_search_highlight(&mut self, query: &str, active: Option<usize>) {
        self.inner.set_search_highlight(query, active);
    }

    fn supports_edit(&self) -> bool {
        self.inner.supports_edit()
    }

    fn edit_dirty(&self) -> bool {
        self.inner.edit_dirty()
    }

    fn edit_hit_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<super::EditTarget> {
        let h = self.height(vp);
        if h > 0 && y >= vp.height - h {
            return None;
        }
        self.inner.edit_hit_at(&self.above(vp), m, x, y)
    }

    fn edit_first_target(&mut self, vp: &Viewport, m: &dyn Measure) -> Option<super::EditTarget> {
        self.inner.edit_first_target(&self.above(vp), m)
    }

    fn apply_edit_span(&mut self, span: &super::SourceSpan, new_inner: &str) -> bool {
        self.inner.apply_edit_span(span, new_inner)
    }

    fn edit_undo(&mut self) -> bool {
        self.inner.edit_undo()
    }

    fn edit_redo(&mut self) -> bool {
        self.inner.edit_redo()
    }

    fn edit_save_bytes(&self) -> Option<Vec<u8>> {
        self.inner.edit_save_bytes()
    }

    fn mark_edit_saved(&mut self) {
        self.inner.mark_edit_saved();
    }

    fn discard_edits(&mut self) -> bool {
        self.inner.discard_edits()
    }

    fn copy_page_image(&mut self, vp: &Viewport) -> Option<super::Bitmap> {
        self.inner.copy_page_image(&self.above(vp))
    }

    fn resize_cursor_at(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        self.inner.resize_cursor_at(&self.above(vp), x, y)
    }

    fn double_click_special(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        self.inner.double_click_special(&self.above(vp), m, x, y)
    }

    fn release_drag(&mut self) {
        self.inner.release_drag();
    }

    fn is_dragging(&self) -> bool {
        self.inner.is_dragging()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{FixedMeasure, Steps};
    use std::{cell::RefCell, rc::Rc};

    /// A document that draws one line of text and counts clicks.
    struct Plain(Rc<RefCell<u32>>, &'static str);

    impl Document for Plain {
        fn kind(&self) -> &'static str {
            "plain"
        }
        fn view(&mut self, vp: &Viewport, _m: &dyn Measure) -> Frame {
            let mut f = Frame::new(Color::WHITE, Size { width: vp.width, height: vp.height }, Steps::for_viewport(vp));
            f.text(Rect::new(0, 0, 100, 20), self.1, TextStyle::default());
            f
        }
        fn click(&mut self, vp: &Viewport, _m: &dyn Measure, _x: i32, _y: i32) -> Option<Viewport> {
            *self.0.borrow_mut() += 1;
            Some(*vp)
        }
    }

    type Asked = Rc<RefCell<Vec<Vec<String>>>>;

    fn strip(from_internet: bool) -> (Box<dyn Document>, Asked, Rc<RefCell<u32>>) {
        let clicks = Rc::new(RefCell::new(0));
        let asked = Rc::new(RefCell::new(Vec::new()));
        let seen = asked.clone();
        let reopen: Reopen = Box::new(move |allowed| {
            seen.borrow_mut().push(allowed.to_vec());
            Ok(Reopened::Loaded(Box::new(Plain(Rc::new(RefCell::new(0)), "loaded")), Vec::new()))
        });
        let doc = wrap(Box::new(Plain(clicks.clone(), "first")), vec![r"\\fs09".into()], from_internet, reopen);
        (doc, asked, clicks)
    }

    fn click_label(doc: &mut Box<dyn Document>, vp: &Viewport, label: &str) {
        let f = doc.view(vp, &FixedMeasure);
        let rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == label => Some(*rect),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {label:?} in {:?}", f.texts()));
        doc.click(vp, &FixedMeasure, rect.x + rect.w / 2, rect.y + rect.h / 2);
    }

    #[test]
    fn long_names_keep_their_end() {
        let long = format!(r"\\{}.corp.example.com", "a".repeat(60));
        let shown = short(&long);
        assert_eq!(shown.chars().count(), NAME_MAX);
        assert!(shown.starts_with('…') && shown.ends_with(".corp.example.com"), "{shown}");
        assert_eq!(short(r"\\fs01.corp.local"), r"\\fs01.corp.local");
        let strip = LinkStrip { servers: vec![long.clone(), r"\\fs02".into(), r"\\fs03".into()], ..strip_for_names() };
        assert_eq!(strip.names(), format!("{shown} 及另外 2 台主机"));
    }

    fn strip_for_names() -> LinkStrip {
        LinkStrip {
            inner: Box::new(Plain(Rc::new(RefCell::new(0)), "x")),
            servers: Vec::new(),
            allowed: Vec::new(),
            from_internet: false,
            reopen: Box::new(|_| Err(String::new())),
            state: State::Note,
            failed: None,
            buttons: Vec::new(),
            hover_btn: None,
        }
    }

    #[test]
    fn a_webdav_name_is_loaded_as_that_form() {
        use std::path::Path;
        let first = Check::new(Path::new("/nowhere"), Trusted::default());
        first.resolve(r"\\fs01@ssl@443\x\a.png");
        let asked = first.skipped();
        assert_eq!(asked, vec![r"\\fs01@ssl@443".to_string()]);
        let again = Check::new(Path::new("/nowhere"), Trusted { servers: Vec::new(), this_file: asked });
        assert!(again.resolve(r"\\fs01@ssl@443\x\a.png") == linked::Target::Never);
        assert!(again.skipped().is_empty());
        assert_eq!(again.resolve(r"\\fs01\x\a.png"), linked::Target::Skipped(r"\\fs01".into()));
    }

    #[test]
    fn no_servers_no_strip() {
        let doc = wrap(Box::new(Plain(Rc::new(RefCell::new(0)), "x")), Vec::new(), false, Box::new(|_| Err(String::new())));
        assert_eq!(doc.kind(), "plain");
        let mut doc = doc;
        assert_eq!(doc.view(&Viewport::new(800, 600), &FixedMeasure).texts(), vec!["x"]);
    }

    #[test]
    fn load_asks_once_more_then_reopens_with_the_server() {
        let (mut doc, asked, clicks) = strip(false);
        let vp = Viewport::new(900, 600);
        let texts = doc.view(&vp, &FixedMeasure).texts().join(" | ");
        assert!(texts.contains(r"未加载来自 \\fs09 的外部图片"), "{texts}");
        click_label(&mut doc, &vp, "加载图片");
        assert!(asked.borrow().is_empty(), "the first click only asks");
        let texts = doc.view(&vp, &FixedMeasure).texts().join(" | ");
        assert!(texts.contains("仅在信任"), "{texts}");
        click_label(&mut doc, &vp, "仍要加载");
        assert_eq!(*asked.borrow(), vec![vec![r"\\fs09".to_string()]]);
        assert_eq!(doc.view(&vp, &FixedMeasure).texts(), vec!["loaded"], "the strip goes once nothing is skipped");
        assert_eq!(*clicks.borrow(), 0, "clicks on the strip never reach the document");
    }

    #[test]
    fn cancel_and_hide() {
        let (mut doc, asked, _) = strip(false);
        let vp = Viewport::new(900, 600);
        click_label(&mut doc, &vp, "加载图片");
        click_label(&mut doc, &vp, "取消");
        click_label(&mut doc, &vp, "隐藏");
        assert_eq!(doc.view(&vp, &FixedMeasure).texts(), vec!["first"]);
        assert!(asked.borrow().is_empty());
    }

    #[test]
    fn a_file_from_the_internet_has_no_load_button() {
        let (mut doc, _, _) = strip(true);
        let vp = Viewport::new(900, 600);
        let f = doc.view(&vp, &FixedMeasure);
        let texts = f.texts();
        assert!(texts.iter().any(|t| t.contains("此文件来自互联网")), "{texts:?}");
        assert!(!texts.contains(&"加载图片"));
        assert!(texts.contains(&"隐藏"));
    }

    #[test]
    fn clicks_above_the_strip_reach_the_document() {
        let (mut doc, _, clicks) = strip(false);
        let vp = Viewport::new(900, 600);
        doc.view(&vp, &FixedMeasure);
        doc.click(&vp, &FixedMeasure, 10, 10);
        assert_eq!(*clicks.borrow(), 1);
    }

    #[test]
    fn copying_text_leaves_the_strip_out() {
        let (mut doc, _, _) = strip(false);
        let vp = Viewport { text_only: true, ..Viewport::new(900, 600) };
        assert_eq!(doc.view(&vp, &FixedMeasure).texts(), vec!["first"]);
    }

    /// A strip whose reopen answers as a Viewer in an AppContainer does: the Helper is asking
    /// (question 5), then, asked again after a yes, it loads.
    fn waiting_strip() -> (Box<dyn Document>, Rc<RefCell<u32>>) {
        let calls = Rc::new(RefCell::new(0u32));
        let seen = calls.clone();
        let reopen: Reopen = Box::new(move |_| {
            *seen.borrow_mut() += 1;
            Ok(if *seen.borrow() == 1 { Reopened::Asking(5) } else { Reopened::Loaded(Box::new(Plain(Rc::new(RefCell::new(0)), "loaded")), Vec::new()) })
        });
        (wrap(Box::new(Plain(Rc::new(RefCell::new(0)), "first")), vec![r"\\fs09".into()], false, reopen), calls)
    }

    #[test]
    fn waits_for_the_helper_without_blocking_then_loads_on_yes() {
        let (mut doc, calls) = waiting_strip();
        let vp = Viewport::new(900, 600);
        click_label(&mut doc, &vp, "加载图片");
        click_label(&mut doc, &vp, "仍要加载");
        let texts = doc.view(&vp, &FixedMeasure).texts().join(" | ");
        assert!(texts.contains("请在弹出的确认窗口中响应"), "{texts}");
        assert!(!doc.servers_answered(4, true), "another question's answer is not this strip's");
        assert_eq!(*calls.borrow(), 1);
        assert!(doc.servers_answered(5, true));
        assert_eq!(*calls.borrow(), 2, "a yes asks again, and the Helper's kept yes loads it");
        assert_eq!(doc.view(&vp, &FixedMeasure).texts(), vec!["loaded"]);
        assert!(!doc.servers_answered(5, true), "answered once only");
    }

    #[test]
    fn a_no_from_the_helper_puts_the_note_back() {
        let (mut doc, calls) = waiting_strip();
        let vp = Viewport::new(900, 600);
        click_label(&mut doc, &vp, "加载图片");
        click_label(&mut doc, &vp, "仍要加载");
        assert!(doc.servers_answered(5, false));
        assert_eq!(*calls.borrow(), 1, "a no doesn't ask again");
        let texts = doc.view(&vp, &FixedMeasure).texts().join(" | ");
        assert!(texts.contains("未加载来自") && texts.contains("加载图片"), "{texts}");
    }

    #[test]
    fn hover_highlights_strip_button_and_clears_on_leave() {
        let (mut doc, _, _) = strip(false);
        let vp = Viewport::new(900, 600);
        let f = doc.view(&vp, &FixedMeasure);
        let hide_rect = f
            .items
            .iter()
            .find_map(|i| match i {
                Item::Text { rect, text, .. } if text == "隐藏" => Some(*rect),
                _ => None,
            })
            .expect("hide button");
        let (hx, hy) = (hide_rect.x + hide_rect.w / 2, hide_rect.y + hide_rect.h / 2);
        assert!(doc.hover(&vp, &FixedMeasure, hx, hy));
        assert!(!doc.hover(&vp, &FixedMeasure, hx, hy));
        let fh = doc.view(&vp, &FixedMeasure);
        let ui = theme::ui_colors();
        assert!(fh.items.iter().any(|i| matches!(
            i,
            Item::Shape { shape, .. } if shape.fill == Some(super::super::Brush::Solid(ui.surface_hover))
        )));
        // Leaving to content above clears button hover.
        assert!(doc.hover(&vp, &FixedMeasure, 10, 10));
        assert!(!doc.hover(&vp, &FixedMeasure, -1, -1));
    }
}
