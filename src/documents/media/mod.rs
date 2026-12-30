//! Audio and video: played by Windows' own Media Foundation, with the decoders Windows has.
//!
//! Nothing is bundled: a file Windows has no decoder for says so. Video frames come back in
//! ordinary memory and are painted like any picture, so playback never needs a GPU. The
//! player lives on the Windows side (`src/win/media.rs`) and reaches this module through
//! [`platform`](super::platform); the layout, the controls and the cover art found in the
//! file's tags are plain Rust, tested on Linux through an [`Engine`] stand-in. The rules for
//! playing, pausing and seeking are the [`Transport`]'s (see `transport.rs`).
//!
//! The window under a preview keeps Explorer's keyboard focus, so the controls are the
//! mouse's: a click on the picture or the button plays and pauses, a click on the bar seeks.
//! A file with sound has a speaker and a volume slider beside the time: a click or drag on
//! the slider sets the volume, a click on the speaker mutes and unmutes. The Viewer saves the
//! volume once the button goes up ([`Document::take_volume`]), so the next file plays as loud.
//! With the Preview focused, Enter plays and pauses and Left/Right jump [`JUMP`].

mod transport;

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

pub use transport::{Caps, Event, PlayState, Speed, Step, Transport, FULL_VOLUME, RATE_PRESETS, STEP_LIMIT};

use super::{
    page_stack, platform::Platform, theme, ui_icons, wrap, Align, Bitmap, Brush, Color, Dash, Document, Format, Frame, Item, Measure, OpenContext, Pen, Rect,
    Selectable, Seg, Size, Steps, TextStyle, Vector, Viewport,
};
use crate::host_frame::mix;

pub const AUDIO_EXTENSIONS: &[&str] = &["mp3", "m4a", "aac", "wav", "wma", "flac", "ogg", "oga", "opus", "aiff", "aif", "aifc"];
/// `.ts` is TypeScript to the text format, which hands a file that is really an MPEG
/// transport stream on to [`VIDEO`] through `documents::hand_off`, so the video switch holds.
pub const VIDEO_EXTENSIONS: &[&str] =
    &["mp4", "m4v", "mov", "wmv", "avi", "mkv", "webm", "3gp", "ogv", "mpg", "mpeg", "m2ts", "mts", "m2t", "flv"];

pub const AUDIO: Format = Format { name: "audio", extensions: AUDIO_EXTENSIONS, folders: false, open: open_audio };
pub const VIDEO: Format = Format { name: "video", extensions: VIDEO_EXTENSIONS, folders: false, open: open_video };

/// How far Left and Right move the playback position.
pub const JUMP: Duration = Duration::from_secs(5);

/// How often an audio preview repaints its time and bar while playing. Video repaints with
/// each frame.
const TICK_MS: u32 = 500;

/// How often a preview looks again while a step waits for the player (its event normally
/// wakes the window first).
const STEP_POLL_MS: u32 = 250;

/// What the file says about itself, as far as Windows can tell.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    pub duration: Option<Duration>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u32>,
    pub bitrate_bps: Option<u32>,
    pub video_size: Option<(i32, i32)>,
}

/// A file open for playing: Media Foundation on Windows, a stand-in in tests. It takes
/// single [`Step`]s and reports [`Event`]s; the rules for which step comes next are the
/// [`Transport`]'s. Every call is cheap and never waits for the player.
pub trait Engine {
    fn info(&self) -> MediaInfo;
    fn caps(&self) -> Caps;
    /// The engine's own clock: how far playback has got.
    fn clock(&self) -> Duration;
    /// The latest video frame, upright; `None` for audio, or before the first frame.
    fn frame(&self) -> Option<Arc<Bitmap>>;
    /// What has happened since the last call, oldest first.
    fn events(&mut self) -> Vec<Event>;
    /// Asks for one step. An error says why it was refused at once (no event follows).
    fn run(&mut self, step: Step) -> Result<(), String>;
}

/// The keys a media preview takes while the Preview has the focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayKey {
    /// Enter / K / Space (when enabled): play or pause.
    Toggle,
    /// Left: back [`JUMP`] (or previous frame on paused animated images).
    Back,
    /// Right: forward [`JUMP`] (or next frame on paused animated images).
    Forward,
    /// M: toggle mute / unmute.
    Mute,
    /// S: cycle playback speed preset (`1.0x -> 1.25x -> 1.5x -> 2.0x -> 0.5x -> 1.0x`).
    CycleSpeed,
    /// `]` / `>`: step playback speed up one preset.
    SpeedUp,
    /// `[` / `<`: step playback speed down one preset.
    SpeedDown,
    /// Up: increase volume by 10%.
    VolumeUp,
    /// Down: decrease volume by 10%.
    VolumeDown,
}

/// Where Windows gets the decoder for a type it doesn't play out of the box, to add to the
/// reason a file of that type won't play.
fn decoder_hint(path: &Path) -> Option<&'static str> {
    let ext = super::extension(path);
    Some(match ext.as_str() {
        // The Web Media Extensions handler is registered for Store apps only; desktop apps never see it.
        "ogg" | "oga" | "ogv" | "opus" => "Windows plays Ogg and Opus only in Store apps, not in desktop programs like qlite",
        "mpg" | "mpeg" | "m2ts" | "mts" | "m2t" | "ts" => "MPEG-2 video plays once the MPEG-2 Video Extension from the Microsoft Store is installed",
        "flv" => "Windows has no player for Flash video",
        _ => return None,
    })
}

/// Opens `path` with Windows' player, adding where to get a missing decoder to a failure.
fn open_engine(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Engine>, String> {
    (ctx.host.platform.open_media)(path).map_err(|reason| match decoder_hint(path) {
        Some(hint) => format!("{reason}. {hint}."),
        None => reason,
    })
}

/// True if `b`, a file's start, is an MPEG transport stream: a sync byte every 188 bytes
/// (or every 192, for the timecoded packets of .m2ts).
pub fn is_transport_stream(b: &[u8]) -> bool {
    [(188usize, 0usize), (192, 4)].iter().any(|&(step, at)| b.len() >= at + step * 4 && (0..4).all(|i| b[at + i * step] == 0x47))
}

fn open_audio(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let engine = open_engine(path, ctx)?;
    // Tags hold the cover; they are at the start of an MP3 or FLAC and anywhere in an M4A.
    let cover = crate::documents::file_access::open(path)
        .ok()
        .and_then(|f| super::map_file(f.file(), &OpenContext::default()).ok())
        .and_then(|bytes| cover_art(&bytes).map(|c| c.to_vec()));
    Ok(document(engine, file_name(path), false, cover, ctx.autoplay, ctx.volume, ctx.host.platform))
}

fn open_video(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let engine = open_engine(path, ctx)?;
    Ok(document(engine, file_name(path), true, None, ctx.autoplay, ctx.volume, ctx.host.platform))
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

/// A preview of `engine`: a video's picture, or an audio file's name, tags and `cover` (an
/// encoded picture, decoded with `platform`'s decoders), with the controls along the bottom.
/// Playing at once if `autoplay`, at `volume` (0 to [`FULL_VOLUME`]).
pub fn document(
    engine: Box<dyn Engine>,
    name: String,
    video: bool,
    cover: Option<Vec<u8>>,
    autoplay: bool,
    volume: u8,
    platform: &'static Platform,
) -> Box<dyn Document> {
    let info = engine.info();
    let caps = engine.caps();
    let mut transport = Transport::new(caps, info.duration, autoplay);
    transport.set_volume(volume);
    let mut doc = MediaDoc {
        engine,
        transport,
        info,
        name,
        video,
        sound: caps.sound,
        cover: cover.map(Cover::Encoded).unwrap_or(Cover::None),
        platform,
        unmuted: if volume > 0 { volume.min(FULL_VOLUME) } else { UNMUTE_VOLUME },
        dragging: None,
        hovered: None,
        volume_changed: false,
    };
    doc.sync();
    Box::new(doc)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaControl {
    Play,
    Seek,
    Mute,
    Volume,
    Speed,
    Snapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragTarget {
    Seek,
    Volume,
}

enum Cover {
    None,
    Encoded(Vec<u8>),
    /// Decoded to fit a box `side` pixels square, see-through parts over `bg`. The file's
    /// `bytes` are kept only if the picture can have see-through parts (anything but a JPEG),
    /// to decode it again on another theme's surround.
    Decoded { bitmap: Arc<Bitmap>, side: i32, bg: Color, bytes: Option<Vec<u8>> },
    Failed,
}

pub struct MediaDoc {
    engine: Box<dyn Engine>,
    transport: Transport,
    info: MediaInfo,
    name: String,
    video: bool,
    /// Has sound: shows the speaker and the volume slider.
    sound: bool,
    cover: Cover,
    platform: &'static Platform,
    /// The volume a click on the speaker goes back to once muted.
    unmuted: u8,
    /// Active drag target when the user pressed on the seek bar or volume slider.
    dragging: Option<DragTarget>,
    /// Bottom control currently under the mouse pointer.
    hovered: Option<MediaControl>,
    /// The volume was changed and not yet taken for saving.
    volume_changed: bool,
}

/// What a click on the speaker turns the sound back up to when the file opened muted.
const UNMUTE_VOLUME: u8 = 50;

/// Where everything goes in a viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Above the controls: the video, or the cover and tags.
    pub content: Rect,
    /// The strip along the bottom.
    pub controls: Rect,
    pub button: Rect,
    /// What a click seeks along: the bar and the space above and below it.
    pub track: Rect,
    /// The speaker: a click mutes and unmutes. Empty for a file with no sound.
    pub speaker: Rect,
    /// What a click or drag sets the volume along. Empty for a file with no sound.
    pub volume: Rect,
    /// The elapsed and total time, right-aligned.
    pub time: Rect,
    /// Clickable playback speed pill (`"1.0x"`..`"2.0x"`). Empty on narrow windows.
    pub speed: Rect,
    /// Video-only frame snapshot button (`"截帧"`). Empty on narrow windows.
    pub snapshot: Rect,
}

/// Where everything goes in `vp`; the speaker and volume slider only if the file has `sound`.
pub fn layout(vp: &Viewport, sound: bool) -> Layout {
    let (w, h) = (vp.width.max(0), vp.height.max(0));
    let strip = vp.px(40).min(h);
    let controls = Rect::new(0, h - strip, w, strip);
    let button = Rect::new(0, controls.y, strip, strip);
    let pad_r = vp.px(10);
    let gap = vp.px(6);
    let mut right_edge = w - pad_r;
    let mut snapshot = Rect::new(right_edge, controls.y, 0, strip);
    let mut speed = Rect::new(right_edge, controls.y, 0, strip);
    if w >= vp.px(520) {
        let snap_w = vp.px(42);
        snapshot = Rect::new(right_edge - snap_w, controls.y, snap_w, strip);
        right_edge = snapshot.x - gap;
    }
    if w >= vp.px(380) {
        let speed_w = vp.px(44);
        speed = Rect::new(right_edge - speed_w, controls.y, speed_w, strip);
        right_edge = speed.x - gap;
    }
    let time_w = vp.px(102).min((right_edge - strip).max(0));
    let time = Rect::new(right_edge - time_w, controls.y, time_w, strip);
    let track_x = button.right() + vp.px(4);
    let (mut speaker, mut volume) = (Rect::new(time.x, controls.y, 0, strip), Rect::new(time.x, controls.y, 0, strip));
    let mut track_end = time.x;
    // The slider only when the window is wide enough to leave the bar most of the strip.
    if sound && time.x - track_x >= vp.px(260) {
        volume = Rect::new(time.x - vp.px(8) - vp.px(72), controls.y, vp.px(72), strip);
        speaker = Rect::new(volume.x - vp.px(32), controls.y, vp.px(28), strip);
        track_end = speaker.x;
    }
    let track = Rect::new(track_x, controls.y, (track_end - vp.px(12) - track_x).max(0), strip);
    Layout { content: Rect::new(0, 0, w, h - strip), controls, button, track, speaker, volume, time, speed, snapshot }
}

/// Formats a playback speed percentage (e.g. `100` -> `"1.0x"`, `125` -> `"1.25x"`).
pub fn rate_label(pct: u16) -> String {
    if pct % 10 == 0 {
        format!("{}.{}x", pct / 100, (pct % 100) / 10)
    } else {
        format!("{}.{:02}x", pct / 100, pct % 100)
    }
}

fn next_cycle_rate(cur: u16) -> u16 {
    match cur {
        100 => 125,
        125 => 150,
        150 => 200,
        200 => 50,
        _ => 100,
    }
}

fn step_rate(cur: u16, up: bool) -> u16 {
    if up {
        RATE_PRESETS.iter().copied().find(|&r| r > cur).unwrap_or(RATE_PRESETS[RATE_PRESETS.len() - 1])
    } else {
        RATE_PRESETS.iter().rev().copied().find(|&r| r < cur).unwrap_or(RATE_PRESETS[0])
    }
}

/// The volume at window x `x` on the slider `r`: 0 at its left end, [`FULL_VOLUME`] at its right.
pub fn volume_at(r: Rect, x: i32) -> u8 {
    let at = ((x - r.x) as f64 / r.w.max(1) as f64).clamp(0.0, 1.0);
    (at * FULL_VOLUME as f64).round() as u8
}

/// The amplitude Windows is given for `volume` (0 to [`FULL_VOLUME`]): the cube of the share,
/// so equal steps on the slider sound like equal steps (half way is about -18 dB).
pub fn gain(volume: u8) -> f32 {
    (volume.min(FULL_VOLUME) as f32 / FULL_VOLUME as f32).powi(3)
}

/// "m:ss", or "h:mm:ss" from an hour.
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// `inner` scaled to fit inside `outer`, centred, aspect kept.
fn fit(inner: Size, outer: Rect) -> Rect {
    if inner.width <= 0 || inner.height <= 0 || outer.w <= 0 || outer.h <= 0 {
        return Rect::new(outer.x, outer.y, 0, 0);
    }
    let s = (outer.w as f64 / inner.width as f64).min(outer.h as f64 / inner.height as f64);
    let (w, h) = ((inner.width as f64 * s).round() as i32, (inner.height as f64 * s).round() as i32);
    Rect::new(outer.x + (outer.w - w) / 2, outer.y + (outer.h - h) / 2, w, h)
}

impl MediaDoc {
    /// Hands the player's news to the transport and the transport's next steps to the player.
    fn sync(&mut self) {
        self.transport.sync(self.engine.as_mut(), Instant::now());
    }

    fn position(&self) -> Duration {
        self.transport.position(self.engine.clock())
    }

    /// Left/Right: moves [`JUMP`] forward or back, kept inside the file.
    fn jump(&mut self, forward: bool) {
        let at = self.position();
        self.transport.seek(if forward { at + JUMP } else { at.saturating_sub(JUMP) });
    }

    /// Sets the volume (the next sync hands it to the player) and notes it for saving.
    fn set_volume(&mut self, volume: u8) {
        if volume != self.transport.volume() {
            self.transport.set_volume(volume);
            self.volume_changed = true;
        }
        if volume > 0 {
            self.unmuted = volume;
        }
    }

    /// The speaker: mutes, or turns the sound back up to where it was.
    fn toggle_mute(&mut self) {
        let v = if self.transport.volume() > 0 { 0 } else { self.unmuted };
        self.set_volume(v);
    }

    /// Control layout for this document: audio drops the video-only snapshot button and
    /// shifts the speed pill flush right while keeping track, speaker and volume identical.
    fn controls_layout(&self, vp: &Viewport) -> Layout {
        let mut l = layout(vp, self.sound);
        if !self.video && l.snapshot.w > 0 {
            let right = l.snapshot.right();
            l.speed.x = right - l.speed.w;
            l.time.w = (l.speed.x - vp.px(6) - l.time.x).max(0);
            l.snapshot = Rect::new(right, l.controls.y, 0, l.controls.h);
        }
        l
    }

    fn apply_rate(&mut self, target: u16) {
        self.transport.set_rate(target);
        self.sync();
        let actual = self.transport.rate_pct();
        if actual == target {
            (self.platform.trigger_action)(&format!("toast:播放速度 {}", rate_label(actual)));
        } else {
            (self.platform.trigger_action)("toast:当前格式不支持变速播放");
        }
    }

    /// A key while the Preview has the focus. True when it was a media key.
    pub fn key(&mut self, key: PlayKey) -> bool {
        self.sync();
        match key {
            PlayKey::Toggle => self.transport.toggle(),
            PlayKey::Back => self.jump(false),
            PlayKey::Forward => self.jump(true),
            PlayKey::Mute => {
                if self.sound {
                    self.toggle_mute();
                    let msg = if self.transport.volume() == 0 { "toast:已静音" } else { "toast:已取消静音" };
                    (self.platform.trigger_action)(msg);
                } else {
                    (self.platform.trigger_action)("toast:当前媒体无音轨");
                }
            }
            PlayKey::CycleSpeed => {
                let next = next_cycle_rate(self.transport.rate_pct());
                self.apply_rate(next);
                return true;
            }
            PlayKey::SpeedUp => {
                let next = step_rate(self.transport.rate_pct(), true);
                self.apply_rate(next);
                return true;
            }
            PlayKey::SpeedDown => {
                let next = step_rate(self.transport.rate_pct(), false);
                self.apply_rate(next);
                return true;
            }
            PlayKey::VolumeUp => {
                if self.sound {
                    let next = self.transport.volume().saturating_add(10).min(FULL_VOLUME);
                    self.set_volume(next);
                    (self.platform.trigger_action)(&format!("toast:音量 {}%", next));
                }
            }
            PlayKey::VolumeDown => {
                if self.sound {
                    let next = self.transport.volume().saturating_sub(10);
                    self.set_volume(next);
                    (self.platform.trigger_action)(&format!("toast:音量 {}%", next));
                }
            }
        }
        self.sync();
        true
    }

    fn colors(&self) -> Colors {
        let ui = theme::ui_colors();
        if self.video {
            Colors {
                bg: Color::BLACK,
                strip: Color::hex(0x1E1F22),
                strip_border: Color::hex(0x32343A),
                hover: Color::hex(0x2F3238),
                text: Color::hex(0xF0F2F5),
                soft: Color::hex(0xA6ADB8),
                track: Color::hex(0x454952),
                played: theme::accent().color(true),
            }
        } else {
            let s = theme::surround();
            Colors {
                bg: s.bg,
                strip: ui.bar_bg,
                strip_border: ui.border,
                hover: ui.surface_hover,
                text: ui.text,
                soft: ui.text_2,
                track: ui.border_strong,
                played: ui.accent,
            }
        }
    }

    fn draw_controls(&self, f: &mut Frame, vp: &Viewport, l: &Layout, c: &Colors, m: &dyn Measure) {
        let pad_x = vp.px(4);
        let pad_y = vp.px(3);
        let bar_rect = Rect::new(
            l.controls.x + pad_x,
            l.controls.y + pad_y,
            (l.controls.w - 2 * pad_x).max(0),
            (l.controls.h - 2 * pad_y).max(1),
        );
        let stroke_w = vp.px(1).max(1) as f32;
        ui_icons::rounded_box(
            f,
            bar_rect,
            vp.px(10) as f32,
            Some(c.strip),
            Some((c.strip_border, stroke_w, Dash::Solid)),
        );

        if self.hovered == Some(MediaControl::Play) {
            let sz = vp.px(28).min(l.button.w).min((bar_rect.h - vp.px(4)).max(1)).max(vp.px(16));
            let pill = Rect::new(
                l.button.x + (l.button.w - sz) / 2,
                l.button.y + (l.button.h - sz) / 2,
                sz,
                sz,
            );
            ui_icons::rounded_box(f, pill, vp.px(7) as f32, Some(c.hover), None);
        }

        let state = self.transport.state();
        // The button shows what a click does: pause while playing, play otherwise.
        let g = vp.px(14);
        let gx = l.button.x + (l.button.w - g) / 2;
        let gy = l.button.y + (l.button.h - g) / 2;
        if state == PlayState::Playing {
            let bar = (g / 3).max(2);
            let r = (bar as f32 * 0.4).max(1.0);
            ui_icons::rounded_box(f, Rect::new(gx, gy, bar, g), r, Some(c.text), None);
            ui_icons::rounded_box(f, Rect::new(gx + g - bar, gy, bar, g), r, Some(c.text), None);
        } else {
            let tri = Vector {
                segs: vec![Seg::Move(0.0, 0.0), Seg::Line(g as f32, g as f32 / 2.0), Seg::Line(0.0, g as f32), Seg::Close],
                fill: Some(Brush::Solid(c.text)),
                pen: None,
            };
            f.items.push(Item::Shape { rect: Rect::new(gx + g / 8, gy, g, g), shape: Arc::new(tri) });
        }

        let duration = self.info.duration;
        let at = self.position();
        let seek_hot = self.hovered == Some(MediaControl::Seek) || self.dragging == Some(DragTarget::Seek);
        let bar_h = if seek_hot { vp.px(6) } else { vp.px(4) }.max(2);
        let bar = Rect::new(l.track.x, l.track.y + (l.track.h - bar_h) / 2, l.track.w, bar_h);
        let track_r = bar.h as f32 * 0.5;
        ui_icons::rounded_box(f, bar, track_r, Some(c.track), None);
        if let Some(d) = duration.filter(|d| !d.is_zero()) {
            let done = (at.as_secs_f64() / d.as_secs_f64()).clamp(0.0, 1.0);
            let filled = (bar.w as f64 * done).round() as i32;
            if filled > 0 {
                ui_icons::rounded_box(f, Rect::new(bar.x, bar.y, filled, bar.h), track_r, Some(c.played), None);
            }
            if bar.w > 0 {
                let thumb_d = if seek_hot { vp.px(12) } else { vp.px(8) }.max(6);
                let tx = (bar.x + filled - thumb_d / 2).clamp(bar.x - thumb_d / 2, bar.right() - thumb_d / 2);
                let ty = l.track.y + (l.track.h - thumb_d) / 2;
                f.items.push(Item::Shape {
                    rect: Rect::new(tx, ty, thumb_d, thumb_d),
                    shape: Arc::new(circle(thumb_d as f32, c.played)),
                });
            }
        }

        if l.volume.w > 0 {
            self.draw_volume(f, vp, l, c);
        }
        let style = TextStyle { align: super::Align::Right, ..TextStyle::sized(vp.px(12)) }.colored(c.soft);
        let text = match duration {
            Some(d) => format!("{} / {}", clock(at), clock(d)),
            None => clock(at),
        };
        let lh = m.line_height(&style);
        f.text(Rect::new(l.time.x, l.time.y + (l.time.h - lh) / 2, l.time.w, lh), text, style);

        if l.speed.w > 0 {
            let pill_h = vp.px(24).min((bar_rect.h - vp.px(6)).max(1)).max(vp.px(16));
            let pill = Rect::new(l.speed.x, l.speed.y + (l.speed.h - pill_h) / 2, l.speed.w, pill_h);
            let pct = self.transport.rate_pct();
            let active = pct != 100;
            let hot = self.hovered == Some(MediaControl::Speed);
            let fill = if hot { Some(c.hover) } else { None };
            let border_col = if active { c.played } else { c.strip_border };
            ui_icons::rounded_box(f, pill, vp.px(6) as f32, fill, Some((border_col, stroke_w, Dash::Solid)));
            let fg = if active { c.played } else if hot { c.text } else { c.soft };
            let st = TextStyle { align: super::Align::Center, bold: active, ..TextStyle::sized(vp.px(11)) }.colored(fg);
            let plh = m.line_height(&st);
            f.text(Rect::new(pill.x, pill.y + (pill.h - plh) / 2, pill.w, plh), rate_label(pct), st);
        }

        if l.snapshot.w > 0 {
            let pill_h = vp.px(24).min((bar_rect.h - vp.px(6)).max(1)).max(vp.px(16));
            let pill = Rect::new(l.snapshot.x, l.snapshot.y + (l.snapshot.h - pill_h) / 2, l.snapshot.w, pill_h);
            let hot = self.hovered == Some(MediaControl::Snapshot);
            let fill = if hot { Some(c.hover) } else { None };
            ui_icons::rounded_box(f, pill, vp.px(6) as f32, fill, Some((c.strip_border, stroke_w, Dash::Solid)));
            let fg = if hot { c.text } else { c.soft };
            let st = TextStyle { align: super::Align::Center, ..TextStyle::sized(vp.px(11)) }.colored(fg);
            let plh = m.line_height(&st);
            f.text(Rect::new(pill.x, pill.y + (pill.h - plh) / 2, pill.w, plh), "截帧", st);
        }
    }

    /// The speaker (with waves for the volume, or a cross when muted) and the slider.
    fn draw_volume(&self, f: &mut Frame, vp: &Viewport, l: &Layout, c: &Colors) {
        if self.hovered == Some(MediaControl::Mute) {
            let sz = vp.px(26).min(l.speaker.w).min((l.speaker.h - vp.px(8)).max(1)).max(vp.px(16));
            let pill = Rect::new(
                l.speaker.x + (l.speaker.w - sz) / 2,
                l.speaker.y + (l.speaker.h - sz) / 2,
                sz,
                sz,
            );
            ui_icons::rounded_box(f, pill, vp.px(6) as f32, Some(c.hover), None);
        }
        let volume = self.transport.volume();
        let g = vp.px(14) as f32;
        let (sx, sy) = (l.speaker.x + (l.speaker.w - vp.px(14)) / 2, l.speaker.y + (l.speaker.h - vp.px(14)) / 2);
        let box_ = Rect::new(sx, sy, vp.px(14), vp.px(14));
        let body = Vector {
            segs: vec![
                Seg::Move(0.0, g * 0.34),
                Seg::Line(g * 0.26, g * 0.34),
                Seg::Line(g * 0.56, g * 0.08),
                Seg::Line(g * 0.56, g * 0.92),
                Seg::Line(g * 0.26, g * 0.66),
                Seg::Line(0.0, g * 0.66),
                Seg::Close,
            ],
            fill: Some(Brush::Solid(c.text)),
            pen: None,
        };
        f.items.push(Item::Shape { rect: box_, shape: Arc::new(body) });
        let pen = Some(super::Pen { color: c.text, width: (g / 10.0).max(1.0), dash: Default::default() });
        let marks = if volume == 0 {
            vec![Seg::Move(g * 0.70, g * 0.34), Seg::Line(g, g * 0.66), Seg::Move(g, g * 0.34), Seg::Line(g * 0.70, g * 0.66)]
        } else {
            // One wave for a quiet volume, two from half way.
            let wave = |r: f32| [Seg::Move(g * 0.56 + r * 0.55, g * 0.5 - r), Seg::Cubic([g * 0.56 + r * 1.1, g * 0.5 - r * 0.55, g * 0.56 + r * 1.1, g * 0.5 + r * 0.55, g * 0.56 + r * 0.55, g * 0.5 + r])];
            let mut m = wave(g * 0.2).to_vec();
            if volume >= FULL_VOLUME / 2 {
                m.extend(wave(g * 0.38));
            }
            m
        };
        f.items.push(Item::Shape { rect: box_, shape: Arc::new(Vector { segs: marks, fill: None, pen }) });

        let r = l.volume;
        let vol_hot = self.hovered == Some(MediaControl::Volume) || self.dragging == Some(DragTarget::Volume);
        let bar_h = if vol_hot { vp.px(5) } else { vp.px(4) }.max(2);
        let bar = Rect::new(r.x, r.y + (r.h - bar_h) / 2, r.w, bar_h);
        let track_r = bar.h as f32 * 0.5;
        ui_icons::rounded_box(f, bar, track_r, Some(c.track), None);
        let filled = (bar.w as f64 * volume as f64 / FULL_VOLUME as f64).round() as i32;
        if filled > 0 {
            ui_icons::rounded_box(f, Rect::new(bar.x, bar.y, filled, bar.h), track_r, Some(c.played), None);
        }
        let thumb_d = if vol_hot { vp.px(12) } else { vp.px(10) }.max(6);
        let (kx, ky) = (bar.x + filled - thumb_d / 2, r.y + (r.h - thumb_d) / 2);
        f.items.push(Item::Shape {
            rect: Rect::new(kx, ky, thumb_d, thumb_d),
            shape: Arc::new(circle(thumb_d as f32, c.played)),
        });
    }

    /// An audio file's cover, decoded once for a box `side` pixels square. A cover that can
    /// have see-through parts is decoded again when the theme's surround changes or the box
    /// grows; a JPEG keeps its first decode.
    fn cover(&mut self, side: i32) -> Option<Arc<Bitmap>> {
        if side <= 0 {
            return None;
        }
        let bg = theme::surround().bg;
        let (bytes, before) = match std::mem::replace(&mut self.cover, Cover::Failed) {
            Cover::Encoded(bytes) => (bytes, None),
            Cover::Decoded { bitmap, side: at, bg: was, bytes: Some(bytes) } if was != bg || at < side => {
                (bytes, Some((bitmap, at, was)))
            }
            Cover::Decoded { bitmap, side: at, bg: was, bytes } => {
                self.cover = Cover::Decoded { bitmap: bitmap.clone(), side: at, bg: was, bytes };
                return Some(bitmap);
            }
            other => {
                self.cover = other;
                return None;
            }
        };
        match super::picture_decoding::decode_bytes(&bytes, None, Size { width: side, height: side }, bg, self.platform) {
            Ok(b) => {
                let bitmap = Arc::new(b);
                // A JPEG has no see-through parts: its bytes are never needed again.
                let bytes = (!bytes.starts_with(&[0xFF, 0xD8])).then_some(bytes);
                self.cover = Cover::Decoded { bitmap: bitmap.clone(), side, bg, bytes };
                Some(bitmap)
            }
            // Keep the cover already decoded, and don't try again on every paint.
            Err(_) => before.map(|(bitmap, at, was)| {
                self.cover = Cover::Decoded { bitmap: bitmap.clone(), side: at, bg: was, bytes: None };
                bitmap
            }),
        }
    }

    /// Concise audio technical specification (e.g. `"44.1 kHz · 立体声 · 320 kbps"`),
    /// omitting any unavailable fields.
    fn audio_spec(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(hz) = self.info.sample_rate_hz.filter(|&v| v > 0) {
            if hz < 1000 {
                parts.push(format!("{hz} Hz"));
            } else {
                let tenths = (hz + 50) / 100;
                if tenths % 10 == 0 {
                    parts.push(format!("{} kHz", tenths / 10));
                } else {
                    parts.push(format!("{}.{} kHz", tenths / 10, tenths % 10));
                }
            }
        }
        if let Some(ch) = self.info.channels.filter(|&v| v > 0) {
            parts.push(match ch {
                1 => "单声道".to_string(),
                2 => "立体声".to_string(),
                6 => "5.1 声道".to_string(),
                8 => "7.1 声道".to_string(),
                n => format!("{n} 声道"),
            });
        }
        if let Some(bps) = self.info.bitrate_bps.filter(|&v| v > 0) {
            let kbps = (bps + 500) / 1000;
            if kbps > 0 {
                parts.push(format!("{kbps} kbps"));
            }
        }
        (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
    }

    fn format_pill_label(&self) -> String {
        Path::new(&self.name)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_uppercase())
            .filter(|s| !s.is_empty() && s.len() <= 6)
            .unwrap_or_else(|| "AUDIO".to_string())
    }

    fn draw_audio(&mut self, f: &mut Frame, vp: &Viewport, area: Rect, c: &Colors, m: &dyn Measure) {
        if !page_stack::legacy_chrome() {
            self.draw_audio_card(f, vp, area, m);
            return;
        }
        let pad = vp.px(24);
        let inner = Rect::new(area.x + pad, area.y + pad, (area.w - 2 * pad).max(0), (area.h - 2 * pad).max(0));
        let side = inner.h.min(vp.px(240)).min(inner.w / 2);
        let cover = self.cover(side);
        let mut text_x = inner.x;
        if let Some(b) = &cover {
            let r = fit(Size { width: b.width, height: b.height }, Rect::new(inner.x, inner.y + (inner.h - side) / 2, side, side));
            f.items.push(Item::Bitmap { rect: r, bitmap: b.clone() });
            text_x = inner.x + side + pad;
        }
        let info = &self.info;
        let title = TextStyle { bold: true, ..TextStyle::sized(vp.px(18)) }.colored(c.text);
        let body = TextStyle::sized(vp.px(13)).colored(c.soft);
        let mut lines: Vec<(String, TextStyle)> = vec![(info.title.clone().unwrap_or_else(|| self.name.clone()), title)];
        lines.extend([info.artist.clone(), info.album.clone()].into_iter().flatten().map(|t| (t, body)));
        if info.title.is_some() {
            lines.push((self.name.clone(), body));
        }
        if let PlayState::Failed(why) = self.transport.state() {
            lines.push((why, body));
        }
        let gap = vp.px(4);
        let total: i32 = lines.iter().map(|(_, s)| m.line_height(s) + gap).sum();
        let mut y = inner.y + ((inner.h - total) / 2).max(0);
        let w = (inner.right() - text_x).max(0);
        for (text, style) in lines {
            let lh = m.line_height(&style);
            f.text(Rect::new(text_x, y, w, lh), text, style);
            y += lh + gap;
        }
    }

    /// Centered modern QView audio card: cover art (or minimalist vector vinyl-disc + format pill),
    /// centered title, muted artist/album subtitle, and a compact technical-spec badge underneath.
    fn draw_audio_card(&mut self, f: &mut Frame, vp: &Viewport, area: Rect, m: &dyn Measure) {
        if area.w <= 0 || area.h <= 0 {
            return;
        }
        let ui = theme::ui_colors();
        let stroke_w = vp.px(1).max(1) as f32;
        let margin = vp.px(20);
        let avail_w = (area.w - 2 * margin).max(0);
        let avail_h = (area.h - 2 * margin).max(0);
        let card_w = avail_w.clamp(vp.px(240), vp.px(440)).min(area.w.max(vp.px(120)));
        let pad_x = vp.px(28).min(card_w / 8);
        let pad_top = vp.px(28);
        let pad_bot = vp.px(24);
        let inner_w = (card_w - 2 * pad_x).max(vp.px(80));
        let art_sz = vp.px(168).min((avail_h - vp.px(124)).max(vp.px(88))).min(inner_w).max(vp.px(64));

        // Decode cover before borrowing immutable fields of `self`.
        let cover = self.cover(art_sz);

        let title_st = TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(vp.px(17)) }.colored(ui.text);
        let sub_st = TextStyle { align: Align::Center, ..TextStyle::sized(vp.px(13)) }.colored(ui.text_2);
        let file_st = TextStyle { align: Align::Center, ..TextStyle::sized(vp.px(11)) }.colored(ui.text_muted);
        let spec_st = TextStyle { align: Align::Center, ..TextStyle::sized(vp.px(11)) }.colored(ui.text_2);

        let wrap_centered = |text: &str, max_lines: usize, st: &TextStyle| -> Vec<String> {
            let mut out: Vec<String> = wrap::wrap(text, inner_w.max(vp.px(40)), st, m)
                .into_iter()
                .map(|r| text[r].trim().to_string())
                .filter(|s| !s.is_empty())
                .take(max_lines)
                .collect();
            if out.is_empty() && !text.is_empty() {
                out.push(text.to_string());
            }
            out
        };

        let title_raw = self.info.title.as_deref().unwrap_or(&self.name);
        let title_lines = wrap_centered(title_raw, 2, &title_st);

        let subtitle_parts: Vec<&str> = [self.info.artist.as_deref(), self.info.album.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect();
        let sub_lines = if subtitle_parts.is_empty() {
            Vec::new()
        } else {
            wrap_centered(&subtitle_parts.join(" \u{b7} "), 2, &sub_st)
        };

        let file_line = (self.info.title.is_some() && self.info.title.as_deref() != Some(self.name.as_str()))
            .then(|| self.name.clone());

        let spec_text = self.audio_spec();
        let failed_lines = match self.transport.state() {
            PlayState::Failed(why) => wrap_centered(&why, 2, &sub_st),
            _ => Vec::new(),
        };

        let title_lh = m.line_height(&title_st);
        let sub_lh = m.line_height(&sub_st);
        let file_lh = m.line_height(&file_st);
        let spec_lh = m.line_height(&spec_st);
        let line_gap = vp.px(3);
        let gap_art = vp.px(20);
        let gap_sub = vp.px(6);
        let gap_file = vp.px(5);
        let gap_spec = vp.px(14);
        let gap_fail = vp.px(10);

        let block_h = |n: usize, lh: i32| -> i32 {
            if n == 0 {
                0
            } else {
                n as i32 * lh + (n as i32 - 1) * line_gap
            }
        };
        let title_h = block_h(title_lines.len(), title_lh);
        let sub_h = block_h(sub_lines.len(), sub_lh);
        let file_h = if file_line.is_some() { file_lh } else { 0 };
        let spec_pad_x = vp.px(12);
        let spec_pad_y = vp.px(4);
        let spec_pill_h = if spec_text.is_some() { (spec_lh + 2 * spec_pad_y).max(vp.px(22)) } else { 0 };
        let fail_h = block_h(failed_lines.len(), sub_lh);

        let card_h = pad_top
            + art_sz
            + gap_art
            + title_h
            + if sub_h > 0 { gap_sub + sub_h } else { 0 }
            + if file_h > 0 { gap_file + file_h } else { 0 }
            + if spec_pill_h > 0 { gap_spec + spec_pill_h } else { 0 }
            + if fail_h > 0 { gap_fail + fail_h } else { 0 }
            + pad_bot;

        let card_x = area.x + (area.w - card_w) / 2;
        let card_y = area.y + (((area.h - card_h) * 46) / 100).max(vp.px(10));
        let card_rect = Rect::new(card_x, card_y, card_w, card_h);
        let card_r = vp.px(16) as f32;

        // Soft card elevation shadow + clean rounded card container.
        ui_icons::rounded_box(
            f,
            Rect::new(card_rect.x, card_rect.y + vp.px(3).max(2), card_rect.w, card_rect.h),
            card_r,
            Some(ui.paper_shadow),
            None,
        );
        ui_icons::rounded_box(
            f,
            card_rect,
            card_r,
            Some(ui.win_bg),
            Some((ui.border, stroke_w, Dash::Solid)),
        );

        let mut y = card_y + pad_top;
        let art_x = card_x + (card_w - art_sz) / 2;
        let art_rect = Rect::new(art_x, y, art_sz, art_sz);
        let art_r = vp.px(14) as f32;

        // Artwork soft shadow + rounded frame.
        ui_icons::rounded_box(
            f,
            Rect::new(art_rect.x, art_rect.y + vp.px(3).max(2), art_rect.w, art_rect.h),
            art_r,
            Some(ui.paper_shadow),
            None,
        );
        ui_icons::rounded_box(
            f,
            art_rect,
            art_r,
            Some(ui.surface),
            Some((ui.border, stroke_w, Dash::Solid)),
        );

        if let Some(b) = &cover {
            let inset = vp.px(2);
            let inner_art = Rect::new(
                art_rect.x + inset,
                art_rect.y + inset,
                (art_rect.w - 2 * inset).max(1),
                (art_rect.h - 2 * inset).max(1),
            );
            let r = fit(Size { width: b.width, height: b.height }, inner_art);
            f.items.push(Item::Bitmap { rect: r, bitmap: b.clone() });
        } else {
            // Minimalist concentric vector vinyl-disc artwork + audio format pill.
            let s = art_sz as f32;
            let cx = s * 0.5;
            let cy = s * 0.43;
            let r_outer = (s * 0.32).max(18.0);
            let vinyl_bg = if ui.dark { Color::hex(0x141518) } else { Color::hex(0x22252A) };
            let groove_col = if ui.dark { Color::hex(0x2A2D34) } else { Color::hex(0x373B43) };
            let rim_col = mix(vinyl_bg, ui.border_strong, 0.35);

            f.items.push(Item::Shape {
                rect: art_rect,
                shape: Arc::new(Vector {
                    segs: circle_segs_at(cx, cy, r_outer),
                    fill: Some(Brush::Solid(vinyl_bg)),
                    pen: Some(Pen { color: rim_col, width: stroke_w, dash: Dash::Solid }),
                }),
            });
            let mut grooves = circle_segs_at(cx, cy, r_outer * 0.80);
            grooves.extend(circle_segs_at(cx, cy, r_outer * 0.60));
            f.items.push(Item::Shape {
                rect: art_rect,
                shape: Arc::new(Vector {
                    segs: grooves,
                    fill: None,
                    pen: Some(Pen { color: groove_col, width: stroke_w, dash: Dash::Solid }),
                }),
            });
            let label_col = mix(ui.accent, ui.surface, if ui.dark { 0.14 } else { 0.08 });
            f.items.push(Item::Shape {
                rect: art_rect,
                shape: Arc::new(Vector {
                    segs: circle_segs_at(cx, cy, r_outer * 0.35),
                    fill: Some(Brush::Solid(label_col)),
                    pen: None,
                }),
            });
            f.items.push(Item::Shape {
                rect: art_rect,
                shape: Arc::new(Vector {
                    segs: circle_segs_at(cx, cy, (r_outer * 0.11).max(2.5)),
                    fill: Some(Brush::Solid(ui.surface)),
                    pen: None,
                }),
            });

            let fmt_label = self.format_pill_label();
            let fmt_st = TextStyle { bold: true, align: Align::Center, ..TextStyle::sized(vp.px(10)) }.colored(ui.text_2);
            let fmt_lh = m.line_height(&fmt_st);
            let fmt_h = (fmt_lh + vp.px(4)).max(vp.px(18));
            let fmt_w = (m.text_width(&fmt_label, &fmt_st) + vp.px(14)).min((art_sz - vp.px(16)).max(vp.px(24)));
            let fmt_rect = Rect::new(
                art_rect.x + (art_sz - fmt_w) / 2,
                art_rect.bottom() - fmt_h - vp.px(10),
                fmt_w,
                fmt_h,
            );
            ui_icons::rounded_box(
                f,
                fmt_rect,
                fmt_h as f32 * 0.5,
                Some(ui.popover_bg),
                Some((ui.border_strong, stroke_w, Dash::Solid)),
            );
            f.text(
                Rect::new(fmt_rect.x, fmt_rect.y + (fmt_rect.h - fmt_lh) / 2, fmt_rect.w, fmt_lh),
                fmt_label,
                fmt_st,
            );
        }

        y += art_sz + gap_art;
        let text_x = card_x + pad_x;
        for (i, line) in title_lines.iter().enumerate() {
            f.text(Rect::new(text_x, y, inner_w, title_lh), line.clone(), title_st);
            y += title_lh + if i + 1 < title_lines.len() { line_gap } else { 0 };
        }
        if !sub_lines.is_empty() {
            y += gap_sub;
            for (i, line) in sub_lines.iter().enumerate() {
                f.text(Rect::new(text_x, y, inner_w, sub_lh), line.clone(), sub_st);
                y += sub_lh + if i + 1 < sub_lines.len() { line_gap } else { 0 };
            }
        }
        if let Some(fname) = file_line {
            y += gap_file;
            f.text(Rect::new(text_x, y, inner_w, file_lh), fname, file_st);
            y += file_lh;
        }
        if let Some(spec) = spec_text {
            y += gap_spec;
            let pill_w = (m.text_width(&spec, &spec_st) + 2 * spec_pad_x).min(inner_w).max(vp.px(40).min(inner_w));
            let pill_rect = Rect::new(card_x + (card_w - pill_w) / 2, y, pill_w, spec_pill_h);
            ui_icons::rounded_box(
                f,
                pill_rect,
                spec_pill_h as f32 * 0.5,
                Some(ui.surface),
                Some((ui.border, stroke_w, Dash::Solid)),
            );
            f.text(
                Rect::new(pill_rect.x + spec_pad_x, pill_rect.y + (pill_rect.h - spec_lh) / 2, (pill_rect.w - 2 * spec_pad_x).max(0), spec_lh),
                spec,
                spec_st,
            );
            y += spec_pill_h;
        }
        if !failed_lines.is_empty() {
            y += gap_fail;
            for (i, line) in failed_lines.iter().enumerate() {
                f.text(Rect::new(text_x, y, inner_w, sub_lh), line.clone(), sub_st);
                y += sub_lh + if i + 1 < failed_lines.len() { line_gap } else { 0 };
            }
        }
    }

    fn draw_video(&self, f: &mut Frame, vp: &Viewport, area: Rect, c: &Colors, m: &dyn Measure) {
        if let Some(b) = self.engine.frame() {
            let r = fit(Size { width: b.width, height: b.height }, area);
            f.items.push(Item::Bitmap { rect: r, bitmap: b });
        } else if let PlayState::Failed(why) = self.transport.state() {
            let style = TextStyle { align: super::Align::Center, ..TextStyle::sized(vp.px(13)) }.colored(c.text);
            let lh = m.line_height(&style);
            f.text(Rect::new(area.x, area.y + (area.h - lh) / 2, area.w, lh), why, style);
        }
    }
}

/// Circle segments centred at `(cx, cy)` with radius `r`.
fn circle_segs_at(cx: f32, cy: f32, r: f32) -> Vec<Seg> {
    let k = r * 0.552_284_8;
    vec![
        Seg::Move(cx, cy - r),
        Seg::Cubic([cx + k, cy - r, cx + r, cy - k, cx + r, cy]),
        Seg::Cubic([cx + r, cy + k, cx + k, cy + r, cx, cy + r]),
        Seg::Cubic([cx - k, cy + r, cx - r, cy + k, cx - r, cy]),
        Seg::Cubic([cx - r, cy - k, cx - k, cy - r, cx, cy - r]),
        Seg::Close,
    ]
}

/// A filled circle `d` pixels across, in a box of that size.
fn circle(d: f32, color: Color) -> Vector {
    let r = d / 2.0;
    // Four Bézier quarters; 0.5523 puts their middles on the circle.
    let k = r * 0.5523;
    Vector {
        segs: vec![
            Seg::Move(d, r),
            Seg::Cubic([d, r + k, r + k, d, r, d]),
            Seg::Cubic([r - k, d, 0.0, r + k, 0.0, r]),
            Seg::Cubic([0.0, r - k, r - k, 0.0, r, 0.0]),
            Seg::Cubic([r + k, 0.0, d, r - k, d, r]),
            Seg::Close,
        ],
        fill: Some(Brush::Solid(color)),
        pen: None,
    }
}

struct Colors {
    bg: Color,
    strip: Color,
    strip_border: Color,
    hover: Color,
    text: Color,
    soft: Color,
    track: Color,
    played: Color,
}

fn hit_rect(r: Rect, x: i32, y: i32) -> bool {
    r.w > 0 && r.h > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

fn hit_control(l: &Layout, x: i32, y: i32) -> Option<MediaControl> {
    if hit_rect(l.button, x, y) {
        Some(MediaControl::Play)
    } else if hit_rect(l.track, x, y) {
        Some(MediaControl::Seek)
    } else if hit_rect(l.speaker, x, y) {
        Some(MediaControl::Mute)
    } else if hit_rect(l.volume, x, y) {
        Some(MediaControl::Volume)
    } else if hit_rect(l.speed, x, y) {
        Some(MediaControl::Speed)
    } else if hit_rect(l.snapshot, x, y) {
        Some(MediaControl::Snapshot)
    } else {
        None
    }
}

impl Document for MediaDoc {
    fn kind(&self) -> &'static str {
        if self.video {
            "video"
        } else {
            "audio"
        }
    }

    fn stop_before_exit(&self) -> bool {
        true
    }

    fn is_media(&self) -> bool {
        true
    }

    fn meta_badge(&self) -> Option<String> {
        if self.video {
            self.info
                .video_size
                .or_else(|| self.engine.frame().map(|b| (b.width, b.height)))
                .filter(|&(w, h)| w > 0 && h > 0)
                .map(|(w, h)| format!("{w}\u{00d7}{h}"))
        } else {
            self.audio_spec()
        }
    }

    fn copy_image(&mut self) -> Option<Bitmap> {
        if !self.video {
            return None;
        }
        self.engine.frame().map(|b| Bitmap {
            alpha: false,
            width: b.width,
            height: b.height,
            bgrx: b.bgrx.clone(),
        })
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        self.sync();
        let c = self.colors();
        let mut f = Frame::new(c.bg, Size { width: vp.width, height: vp.height }, Steps::for_viewport(vp));
        let l = self.controls_layout(vp);
        if self.video {
            self.draw_video(&mut f, vp, l.content, &c, m);
        } else {
            self.draw_audio(&mut f, vp, l.content, &c, m);
        }
        self.draw_controls(&mut f, vp, &l, &c, m);
        f
    }

    fn clickable_at(&mut self, vp: &Viewport, _m: &dyn Measure, x: i32, y: i32) -> bool {
        let l = self.controls_layout(vp);
        hit_control(&l, x, y).is_some()
    }

    fn hover(&mut self, vp: &Viewport, _m: &dyn Measure, x: i32, y: i32) -> bool {
        let next = if x < 0 || y < 0 {
            None
        } else {
            let l = self.controls_layout(vp);
            hit_control(&l, x, y)
        };
        std::mem::replace(&mut self.hovered, next) != next
    }

    fn click(&mut self, vp: &Viewport, _m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        let l = self.controls_layout(vp);
        self.sync();
        self.dragging = None;
        if hit_rect(l.speed, x, y) {
            let next = next_cycle_rate(self.transport.rate_pct());
            self.apply_rate(next);
            return Some(vp.clone());
        } else if hit_rect(l.snapshot, x, y) {
            if self.engine.frame().is_some() {
                (self.platform.trigger_action)("copy_image");
            } else {
                (self.platform.trigger_action)("toast:暂无可截取的视频帧");
            }
            return Some(vp.clone());
        } else if hit_rect(l.volume, x, y) {
            self.dragging = Some(DragTarget::Volume);
            self.set_volume(volume_at(l.volume, x));
        } else if hit_rect(l.speaker, x, y) {
            self.toggle_mute();
        } else if hit_rect(l.track, x, y) {
            let d = self.info.duration?;
            self.dragging = Some(DragTarget::Seek);
            let at = ((x - l.track.x) as f64 / l.track.w.max(1) as f64).clamp(0.0, 1.0);
            self.transport.seek(Duration::from_secs_f64(d.as_secs_f64() * at));
        } else if hit_rect(l.button, x, y) || (self.video && hit_rect(l.content, x, y)) {
            self.transport.toggle();
        } else {
            return None;
        }
        self.sync();
        Some(vp.clone())
    }

    fn selectable(&mut self) -> Selectable<'_> {
        Selectable::Nothing
    }

    fn media_key(&mut self, key: PlayKey) -> bool {
        self.key(key)
    }

    fn drag(&mut self, vp: &Viewport, x: i32, _y: i32) -> bool {
        match self.dragging {
            Some(DragTarget::Volume) => {
                let l = layout(vp, self.sound);
                let before = self.transport.volume();
                self.set_volume(volume_at(l.volume, x));
                self.sync();
                self.transport.volume() != before
            }
            Some(DragTarget::Seek) => {
                let Some(d) = self.info.duration.filter(|d| !d.is_zero()) else { return false };
                let l = layout(vp, self.sound);
                if l.track.w <= 0 {
                    return false;
                }
                let at = ((x - l.track.x) as f64 / l.track.w.max(1) as f64).clamp(0.0, 1.0);
                let target = Duration::from_secs_f64(d.as_secs_f64() * at);
                if target == self.position() {
                    return false;
                }
                self.transport.seek(target);
                self.sync();
                true
            }
            None => false,
        }
    }

    fn take_volume(&mut self) -> Option<u8> {
        std::mem::take(&mut self.volume_changed).then(|| self.transport.volume())
    }

    fn repaint_after(&self) -> Option<u32> {
        // Video repaints as frames arrive; audio has only the clock to show. A step waiting
        // for the player is looked at again in case its event never comes.
        if self.transport.busy() {
            Some(STEP_POLL_MS)
        } else {
            (!self.video && self.transport.state() == PlayState::Playing).then_some(TICK_MS)
        }
    }
}

/// The front cover in an audio file's tags: an ID3v2 APIC or PIC frame (MP3, and the ID3 tag
/// some FLAC and WAV files start with), a FLAC PICTURE block, or an MP4 `covr` atom (M4A).
/// The encoded picture, or `None`.
pub fn cover_art(mut bytes: &[u8]) -> Option<&[u8]> {
    // Some files carry more than one ID3 tag; the cover may be in any of them.
    while bytes.starts_with(b"ID3") {
        if let Some(c) = id3_cover(bytes) {
            return Some(c);
        }
        let footer = if *bytes.get(5)? & 0x10 != 0 { 10 } else { 0 };
        bytes = bytes.get(10 + syncsafe(bytes.get(6..10)?) as usize + footer..)?;
    }
    if bytes.starts_with(b"fLaC") {
        return flac_cover(&bytes[4..]);
    }
    if bytes.get(4..8) == Some(b"ftyp") {
        return mp4_cover(bytes);
    }
    None
}

fn syncsafe(b: &[u8]) -> u32 {
    b.iter().fold(0u32, |n, &x| (n << 7) | (x & 0x7F) as u32)
}

fn be(b: &[u8]) -> usize {
    b.iter().fold(0usize, |n, &x| (n << 8) | x as usize)
}

/// Skips a NUL-terminated string in text `encoding` (0 and 3: one byte, 1 and 2: two).
fn skip_text(b: &[u8], encoding: u8) -> Option<&[u8]> {
    if encoding == 1 || encoding == 2 {
        let mut i = 0;
        while i + 1 < b.len() {
            if b[i] == 0 && b[i + 1] == 0 {
                return b.get(i + 2..);
            }
            i += 2;
        }
        None
    } else {
        let i = b.iter().position(|&x| x == 0)?;
        b.get(i + 1..)
    }
}

fn id3_cover(bytes: &[u8]) -> Option<&[u8]> {
    let version = *bytes.get(3)?;
    let flags = *bytes.get(5)?;
    let size = syncsafe(bytes.get(6..10)?) as usize;
    let tag = bytes.get(10..(10 + size).min(bytes.len()))?;
    let mut pos = 0;
    if flags & 0x40 != 0 && version >= 3 {
        // Extended header: v2.4 counts its own size field, v2.3 doesn't.
        let ext = tag.get(0..4)?;
        pos = if version == 4 { syncsafe(ext) as usize } else { be(ext) + 4 };
    }
    let (id_len, header) = if version == 2 { (3, 6) } else { (4, 10) };
    let mut first = None;
    while pos + header <= tag.len() {
        let id = &tag[pos..pos + id_len];
        if id[0] == 0 {
            break;
        }
        let len = match version {
            2 => be(&tag[pos + 3..pos + 6]),
            3 => be(&tag[pos + 4..pos + 8]),
            _ => syncsafe(&tag[pos + 4..pos + 8]) as usize,
        };
        let body = tag.get(pos + header..pos + header + len)?;
        pos += header + len;
        let picture = match id {
            b"APIC" => (|| {
                let enc = *body.first()?;
                let rest = skip_text(body.get(1..)?, 0)?; // MIME type, always Latin-1
                let kind = *rest.first()?;
                Some((kind, skip_text(rest.get(1..)?, enc)?))
            })(),
            b"PIC" => (|| {
                let enc = *body.first()?;
                let kind = *body.get(4)?;
                Some((kind, skip_text(body.get(5..)?, enc)?))
            })(),
            _ => None,
        };
        match picture {
            Some((3, data)) if !data.is_empty() => return Some(data),
            Some((_, data)) if !data.is_empty() && first.is_none() => first = Some(data),
            _ => {}
        }
    }
    first
}

fn flac_cover(mut b: &[u8]) -> Option<&[u8]> {
    let mut first = None;
    loop {
        let head = b.get(0..4)?;
        let (last, kind, len) = (head[0] & 0x80 != 0, head[0] & 0x7F, be(&head[1..4]));
        let block = b.get(4..4 + len)?;
        if kind == 6 {
            let picture = (|| {
                let kind = be(block.get(0..4)?);
                let mime = be(block.get(4..8)?);
                let mut p = 8 + mime;
                let desc = be(block.get(p..p + 4)?);
                p += 4 + desc + 16;
                let len = be(block.get(p..p + 4)?);
                Some((kind, block.get(p + 4..p + 4 + len)?))
            })();
            match picture {
                Some((3, data)) => return Some(data),
                Some((_, data)) if first.is_none() => first = Some(data),
                _ => {}
            }
        }
        if last {
            return first;
        }
        b = &b[4 + len..];
    }
}

/// The child boxes of an MP4 box's body.
fn mp4_boxes(mut b: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || {
        let size = be(b.get(0..4)?);
        let kind = b.get(4..8)?;
        let (header, size) = match size {
            0 => (8, b.len()),
            1 => (16, be(b.get(8..16)?)),
            n => (8, n),
        };
        if size < header || size > b.len() {
            return None;
        }
        let body = &b[header..size];
        b = &b[size..];
        Some((kind, body))
    })
}

fn mp4_child<'a>(b: &'a [u8], kind: &[u8]) -> Option<&'a [u8]> {
    mp4_boxes(b).find(|(k, _)| *k == kind).map(|(_, body)| body)
}

fn mp4_cover(bytes: &[u8]) -> Option<&[u8]> {
    let udta = mp4_child(mp4_child(bytes, b"moov")?, b"udta")?;
    // `meta` is a full box: version and flags come before its children.
    let meta = mp4_child(udta, b"meta")?.get(4..)?;
    let covr = mp4_child(mp4_child(meta, b"ilst")?, b"covr")?;
    let data = mp4_child(covr, b"data")?;
    data.get(8..).filter(|d| !d.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{platform::PORTABLE, FixedMeasure};

    struct StubEngine {
        clock: Duration,
        duration: Duration,
        events: Vec<Event>,
    }

    impl Engine for StubEngine {
        fn info(&self) -> MediaInfo {
            MediaInfo { duration: Some(self.duration), ..MediaInfo::default() }
        }
        fn caps(&self) -> Caps {
            Caps { scrub: false, mute_first: false, sound: true }
        }
        fn clock(&self) -> Duration {
            self.clock
        }
        fn frame(&self) -> Option<Arc<Bitmap>> {
            None
        }
        fn events(&mut self) -> Vec<Event> {
            std::mem::take(&mut self.events)
        }
        fn run(&mut self, step: Step) -> Result<(), String> {
            match step {
                Step::Start(Some(at)) => {
                    self.clock = at;
                    self.events.push(Event::Started);
                }
                Step::Start(None) => self.events.push(Event::Started),
                Step::Pause => self.events.push(Event::Paused),
                Step::Speed(s) => self.events.push(Event::SpeedChanged(s)),
                Step::Mute | Step::Volume(_) => {}
            }
            Ok(())
        }
    }

    #[test]
    fn controls_are_clickable_hoverable_and_progress_bar_scrubs_on_drag() {
        let eng = StubEngine {
            clock: Duration::ZERO,
            duration: Duration::from_secs(100),
            events: vec![Event::Ready],
        };
        let mut doc = document(Box::new(eng), "track.mp3".into(), false, None, true, 80, &PORTABLE);
        let vp = Viewport::new(800, 600);
        let _ = doc.view(&vp, &FixedMeasure);
        let l = layout(&vp, true);

        for r in [l.button, l.track, l.speaker, l.volume] {
            let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
            assert!(doc.clickable_at(&vp, &FixedMeasure, cx, cy), "clickable: {r:?}");
            assert!(doc.hover(&vp, &FixedMeasure, cx, cy), "hover enter: {r:?}");
            assert!(!doc.hover(&vp, &FixedMeasure, cx, cy), "hover steady: {r:?}");
        }
        assert!(!doc.clickable_at(&vp, &FixedMeasure, 400, 100));
        assert!(doc.hover(&vp, &FixedMeasure, -1, -1));

        // Click on progress bar at 25%, then drag scrub to 75%.
        let ty = l.track.y + l.track.h / 2;
        assert!(doc.click(&vp, &FixedMeasure, l.track.x + l.track.w / 4, ty).is_some());
        assert!(doc.drag(&vp, l.track.x + l.track.w * 3 / 4, ty));
        let f = doc.view(&vp, &FixedMeasure);
        assert!(
            f.texts().iter().any(|t| t.starts_with("1:14 / 1:40") || t.starts_with("1:15 / 1:40")),
            "scrubbed time: {:?}",
            f.texts()
        );
    }

    struct VideoStub {
        clock: Duration,
        duration: Duration,
        events: Vec<Event>,
        frame: Option<Arc<Bitmap>>,
    }

    impl Engine for VideoStub {
        fn info(&self) -> MediaInfo {
            MediaInfo { duration: Some(self.duration), ..MediaInfo::default() }
        }
        fn caps(&self) -> Caps {
            Caps { scrub: true, mute_first: false, sound: true }
        }
        fn clock(&self) -> Duration {
            self.clock
        }
        fn frame(&self) -> Option<Arc<Bitmap>> {
            self.frame.clone()
        }
        fn events(&mut self) -> Vec<Event> {
            std::mem::take(&mut self.events)
        }
        fn run(&mut self, step: Step) -> Result<(), String> {
            match step {
                Step::Start(Some(at)) => {
                    self.clock = at;
                    self.events.push(Event::Started);
                }
                Step::Start(None) => self.events.push(Event::Started),
                Step::Pause => self.events.push(Event::Paused),
                Step::Speed(s) => self.events.push(Event::SpeedChanged(s)),
                Step::Mute | Step::Volume(_) => {}
            }
            Ok(())
        }
    }

    #[test]
    fn speed_mute_volume_keys_and_video_frame_snapshot() {
        let bmp = Arc::new(Bitmap { alpha: false, width: 4, height: 2, bgrx: vec![42; 32] });
        let eng = VideoStub {
            clock: Duration::ZERO,
            duration: Duration::from_secs(60),
            events: vec![Event::Ready],
            frame: Some(bmp),
        };
        let mut doc = document(Box::new(eng), "clip.mp4".into(), true, None, true, 80, &PORTABLE);
        assert!(doc.is_media());
        let vp = Viewport::new(800, 600);
        let f0 = doc.view(&vp, &FixedMeasure);
        assert!(f0.texts().contains(&"1.0x"), "{:?}", f0.texts());
        assert!(f0.texts().contains(&"截帧"), "{:?}", f0.texts());

        // Cycle speed via S key: 1.0x -> 1.25x -> 1.5x -> 2.0x -> 0.5x -> 1.0x.
        for expect in ["1.25x", "1.5x", "2.0x", "0.5x", "1.0x"] {
            assert!(doc.media_key(PlayKey::CycleSpeed));
            let f = doc.view(&vp, &FixedMeasure);
            assert!(f.texts().contains(&expect), "expected {expect} in {:?}", f.texts());
        }
        assert!(doc.media_key(PlayKey::SpeedUp));
        assert!(doc.view(&vp, &FixedMeasure).texts().contains(&"1.25x"));
        assert!(doc.media_key(PlayKey::SpeedDown));
        assert!(doc.view(&vp, &FixedMeasure).texts().contains(&"1.0x"));

        // Mute and volume step keys.
        assert!(doc.media_key(PlayKey::VolumeDown));
        assert_eq!(doc.take_volume(), Some(70));
        assert!(doc.media_key(PlayKey::VolumeUp));
        assert_eq!(doc.take_volume(), Some(80));
        assert!(doc.media_key(PlayKey::Mute));
        assert_eq!(doc.take_volume(), Some(0));
        assert!(doc.media_key(PlayKey::Mute));
        assert_eq!(doc.take_volume(), Some(80));

        // Video snapshot copy returns upright opaque BGRA bitmap, and speed/snapshot pills are clickable.
        let snap = doc.copy_image().expect("video frame snapshot");
        assert!(!snap.alpha);
        assert_eq!((snap.width, snap.height), (4, 2));
        assert_eq!(snap.bgrx[0], 42);

        let l = layout(&vp, true);
        assert!(doc.clickable_at(&vp, &FixedMeasure, l.speed.x + l.speed.w / 2, l.speed.y + l.speed.h / 2));
        assert!(doc.clickable_at(&vp, &FixedMeasure, l.snapshot.x + l.snapshot.w / 2, l.snapshot.y + l.snapshot.h / 2));
        assert!(doc.click(&vp, &FixedMeasure, l.speed.x + l.speed.w / 2, l.speed.y + l.speed.h / 2).is_some());
        assert!(doc.view(&vp, &FixedMeasure).texts().contains(&"1.25x"));
    }

    struct TechEngine {
        info: MediaInfo,
        frame: Option<Arc<Bitmap>>,
    }

    impl Engine for TechEngine {
        fn info(&self) -> MediaInfo {
            self.info.clone()
        }
        fn caps(&self) -> Caps {
            Caps { scrub: false, mute_first: false, sound: true }
        }
        fn clock(&self) -> Duration {
            Duration::ZERO
        }
        fn frame(&self) -> Option<Arc<Bitmap>> {
            self.frame.clone()
        }
        fn events(&mut self) -> Vec<Event> {
            Vec::new()
        }
        fn run(&mut self, _: Step) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn meta_badge_and_modern_audio_vinyl_card() {
        struct ChromeGuard;
        impl Drop for ChromeGuard {
            fn drop(&mut self) {
                page_stack::set_show_label(true);
            }
        }

        let eng = TechEngine {
            info: MediaInfo {
                duration: Some(Duration::from_secs(210)),
                title: Some("Nocturne".into()),
                artist: Some("Chopin".into()),
                album: Some("Works".into()),
                sample_rate_hz: Some(44_100),
                channels: Some(2),
                bitrate_bps: Some(320_000),
                video_size: None,
            },
            frame: None,
        };
        let mut doc = document(Box::new(eng), "track.flac".into(), false, None, false, 80, &PORTABLE);
        assert_eq!(doc.meta_badge().as_deref(), Some("44.1 kHz \u{b7} 立体声 \u{b7} 320 kbps"));

        let _guard = ChromeGuard;
        page_stack::set_show_label(false);
        let vp = Viewport::new(800, 600);
        let f = doc.view(&vp, &FixedMeasure);
        let t = f.texts();
        assert!(t.contains(&"FLAC"), "{t:?}");
        assert!(t.contains(&"Nocturne"), "{t:?}");
        assert!(t.contains(&"Chopin \u{b7} Works"), "{t:?}");
        assert!(t.contains(&"track.flac"), "{t:?}");
        assert!(t.contains(&"44.1 kHz \u{b7} 立体声 \u{b7} 320 kbps"), "{t:?}");
        let content_h = layout(&vp, true).content.h;
        let vinyl_shapes = f
            .items
            .iter()
            .filter(|i| matches!(i, Item::Shape { rect, .. } if rect.bottom() <= content_h))
            .count();
        assert!(vinyl_shapes >= 6, "expected card + vinyl disc vector shapes, got {vinyl_shapes}");

        // Partial audio specs omit missing fields cleanly.
        let mono = TechEngine {
            info: MediaInfo {
                sample_rate_hz: Some(22_050),
                channels: Some(1),
                ..MediaInfo::default()
            },
            frame: None,
        };
        let mono_doc = document(Box::new(mono), "voice.wav".into(), false, None, false, 80, &PORTABLE);
        assert_eq!(mono_doc.meta_badge().as_deref(), Some("22.1 kHz \u{b7} 单声道"));

        // Video meta_badge uses video_size, falling back to decoded frame dimensions.
        let vid = TechEngine {
            info: MediaInfo { video_size: Some((1920, 1080)), ..MediaInfo::default() },
            frame: None,
        };
        let vid_doc = document(Box::new(vid), "movie.mp4".into(), true, None, false, 80, &PORTABLE);
        assert_eq!(vid_doc.meta_badge().as_deref(), Some("1920\u{00d7}1080"));

        let bmp = Arc::new(Bitmap { alpha: false, width: 640, height: 360, bgrx: vec![0; 640 * 360 * 4] });
        let vid_fb = TechEngine { info: MediaInfo::default(), frame: Some(bmp) };
        let vid_fb_doc = document(Box::new(vid_fb), "clip.mp4".into(), true, None, false, 80, &PORTABLE);
        assert_eq!(vid_fb_doc.meta_badge().as_deref(), Some("640\u{00d7}360"));
    }
}
