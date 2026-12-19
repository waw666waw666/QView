//! Where the Preview window opens, as plain logic. The Viewer gathers the facts (the saved
//! placement, Explorer's window, the monitors) and moves its window to the answer.
//!
//! All rectangles are outer window rectangles in physical screen pixels, as a
//! per-monitor-DPI-aware process sees them.

use crate::settings::{UiSettings, WindowRect};

/// The Preview's first-run size at 100% scaling; multiplied by the monitor's scale.
pub const DEFAULT_SIZE: (i32, i32) = (1100, 800);

/// How much of a saved window's title bar must be on some monitor for the window to be
/// reopened there (so a window can always be grabbed and moved).
const GRAB_WIDTH: i32 = 100;
const GRAB_HEIGHT: i32 = 30;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Monitor {
    /// The whole monitor.
    pub area: WindowRect,
    /// The monitor without the taskbar and docked bars.
    pub work: WindowRect,
    /// Monitor DPI / 96.
    pub scale: f32,
}

/// Picks the monitor holding the most of `explorer`, falling back to the primary monitor.
fn target_monitor(explorer: Option<WindowRect>, monitors: &[Monitor]) -> Option<&Monitor> {
    let primary = monitors.first()?;
    let chosen = explorer
        .and_then(|e| {
            monitors
                .iter()
                .map(|m| (overlap(e, m.area), m))
                .filter(|(a, _)| *a > 0)
                .max_by_key(|(a, _)| *a)
                .map(|(_, m)| m)
        })
        .unwrap_or(primary);
    Some(chosen)
}

/// Where the Preview opens in QuickLook-style centered mode.
///
/// - `saved`: where the last Preview was left. Used as is while it is still grabbable on a monitor.
/// - Otherwise (first run, or that monitor is gone) it ALWAYS opens centred on the monitor that
///   holds most of `explorer` (or the primary monitor), sized to `preset_size * monitor.scale`
///   clamped to that monitor's work area.
pub fn place_centered(
    saved: Option<WindowRect>,
    preset_size: (i32, i32),
    explorer: Option<WindowRect>,
    monitors: &[Monitor],
) -> WindowRect {
    if let Some(saved) = saved {
        if monitors.iter().any(|m| grabbable(saved, m.work)) {
            return saved;
        }
    }
    let Some(monitor) = target_monitor(explorer, monitors) else {
        return WindowRect { x: 0, y: 0, width: preset_size.0.max(1), height: preset_size.1.max(1) };
    };
    let work = monitor.work;
    let width = ((preset_size.0 as f32 * monitor.scale).round() as i32).clamp(1, work.width.max(1));
    let height = ((preset_size.1 as f32 * monitor.scale).round() as i32).clamp(1, work.height.max(1));
    WindowRect {
        x: work.x + (work.width - width) / 2,
        y: work.y + (work.height - height) / 2,
        width,
        height,
    }
}

/// Where the Preview opens for `ui` settings: restores `saved` when `ui.remember_window_size`
/// is true and `saved` is still grabbable on screen, otherwise centers on the target monitor
/// at `ui.effective_dimensions()`.
pub fn place_for_ui(
    saved: Option<WindowRect>,
    ui: &UiSettings,
    explorer: Option<WindowRect>,
    monitors: &[Monitor],
) -> WindowRect {
    let saved = if ui.remember_window_size { saved } else { None };
    place_centered(saved, ui.effective_dimensions(), explorer, monitors)
}

/// Resizes an open window `current` to logical `size` (scaled for the monitor holding most
/// of `current`) while keeping its center point unchanged and clamping strictly inside that
/// monitor's work area.
pub fn resize_centered(
    current: WindowRect,
    size: (i32, i32),
    monitors: &[Monitor],
) -> WindowRect {
    let cx = current.x + current.width / 2;
    let cy = current.y + current.height / 2;
    let Some(monitor) = target_monitor(Some(current), monitors) else {
        let width = size.0.max(1);
        let height = size.1.max(1);
        return WindowRect { x: cx - width / 2, y: cy - height / 2, width, height };
    };
    let work = monitor.work;
    let width = ((size.0 as f32 * monitor.scale).round() as i32).clamp(1, work.width.max(1));
    let height = ((size.1 as f32 * monitor.scale).round() as i32).clamp(1, work.height.max(1));
    let max_x = work.x + (work.width - width).max(0);
    let max_y = work.y + (work.height - height).max(0);
    WindowRect {
        x: (cx - width / 2).clamp(work.x, max_x),
        y: (cy - height / 2).clamp(work.y, max_y),
        width,
        height,
    }
}

/// Where the Preview opens.
///
/// - `saved`: where the last Preview was left. Used as is while it is still on a monitor.
/// - Otherwise (first run, or that monitor is gone) it opens on the monitor that holds most
///   of `explorer` (the Explorer window the user pressed Space in), to the right of Explorer
///   if there is room, else to its left, else centred on that monitor.
/// - With no Explorer window (the desktop) it is centred on the primary monitor.
///
/// `monitors` lists the primary monitor first, and is never empty in practice; with none, a
/// default-sized window at the origin is returned.
pub fn place(saved: Option<WindowRect>, explorer: Option<WindowRect>, monitors: &[Monitor]) -> WindowRect {
    if let Some(saved) = saved {
        if monitors.iter().any(|m| grabbable(saved, m.work)) {
            return saved;
        }
    }
    let Some(monitor) = target_monitor(explorer, monitors) else {
        return WindowRect { x: 0, y: 0, width: DEFAULT_SIZE.0, height: DEFAULT_SIZE.1 };
    };
    let work = monitor.work;
    let width = ((DEFAULT_SIZE.0 as f32 * monitor.scale).round() as i32).min(work.width);
    let height = ((DEFAULT_SIZE.1 as f32 * monitor.scale).round() as i32).min(work.height);

    let centred = WindowRect {
        x: work.x + (work.width - width) / 2,
        y: work.y + (work.height - height) / 2,
        width,
        height,
    };
    let Some(e) = explorer else { return centred };
    let y = e.y.clamp(work.y, work.y + work.height - height);
    let right_room = work.x + work.width - (e.x + e.width);
    let left_room = e.x - work.x;
    if right_room >= width {
        WindowRect { x: e.x + e.width, y, width, height }
    } else if left_room >= width {
        WindowRect { x: e.x - width, y, width, height }
    } else {
        centred
    }
}

/// How far a new Preview steps down and right off a pinned window, at 100% scaling.
pub const CASCADE_STEP: i32 = 30;

/// Moves a new Preview's rectangle `at` off any pinned window sitting on the same spot, so
/// it doesn't cover it completely: `step` pixels down and right, as many times as it takes.
/// "The same spot" is a top-left corner within half a step, which covers a pinned window
/// nudged by a pixel or two.
pub fn cascade(mut at: WindowRect, pinned: &[WindowRect], step: i32) -> WindowRect {
    let near = (step / 2).max(1);
    // Each step can only clear one pinned window, so this always ends.
    for _ in 0..=pinned.len() {
        if !pinned.iter().any(|p| (p.x - at.x).abs() < near && (p.y - at.y).abs() < near) {
            break;
        }
        at.x += step;
        at.y += step;
    }
    at
}

/// Whether enough of `w`'s title bar lies inside `work` to grab it.
fn grabbable(w: WindowRect, work: WindowRect) -> bool {
    let (x0, x1) = (w.x.max(work.x), (w.x + w.width).min(work.x + work.width));
    let bar_bottom = w.y + GRAB_HEIGHT.min(w.height);
    let (y0, y1) = (w.y.max(work.y), bar_bottom.min(work.y + work.height));
    x1 - x0 >= GRAB_WIDTH && y1 - y0 >= GRAB_HEIGHT.min(w.height)
}

/// Area shared by two rectangles, 0 if they don't meet.
fn overlap(a: WindowRect, b: WindowRect) -> i64 {
    let w = (a.x + a.width).min(b.x + b.width) - a.x.max(b.x);
    let h = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
    if w > 0 && h > 0 {
        w as i64 * h as i64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, width: i32, height: i32) -> WindowRect {
        WindowRect { x, y, width, height }
    }

    fn primary() -> Monitor {
        Monitor { area: r(0, 0, 1920, 1080), work: r(0, 0, 1920, 1040), scale: 1.0 }
    }

    fn second() -> Monitor {
        Monitor { area: r(1920, 0, 2560, 1440), work: r(1920, 0, 2560, 1400), scale: 1.5 }
    }

    #[test]
    fn place_centered_keeps_grabbable_saved_rect() {
        let saved = r(120, 80, 900, 620);
        let explorer = r(0, 0, 700, 900);
        assert_eq!(place_centered(Some(saved), (980, 680), Some(explorer), &[primary(), second()]), saved);
    }

    #[test]
    fn place_centered_always_centers_even_when_room_beside_explorer() {
        let explorer = r(0, 100, 500, 800);
        assert_eq!(
            place_centered(None, (980, 680), Some(explorer), &[primary()]),
            r((1920 - 980) / 2, (1040 - 680) / 2, 980, 680)
        );
    }

    #[test]
    fn place_centered_uses_explorer_monitor_scale_and_clamps() {
        // Explorer on 150% secondary monitor: 980x680 * 1.5 = 1470x1020.
        let explorer = r(2000, 100, 600, 800);
        assert_eq!(
            place_centered(None, (980, 680), Some(explorer), &[primary(), second()]),
            r(1920 + (2560 - 1470) / 2, (1400 - 1020) / 2, 1470, 1020)
        );

        // Off-screen saved placement falls back to centered on primary.
        let off = r(9000, 9000, 800, 600);
        assert_eq!(
            place_centered(Some(off), (740, 560), None, &[primary()]),
            r((1920 - 740) / 2, (1040 - 560) / 2, 740, 560)
        );

        // Small monitor clamps to work area.
        let small = Monitor { area: r(0, 0, 800, 600), work: r(0, 0, 800, 560), scale: 1.0 };
        assert_eq!(place_centered(None, (1180, 740), None, &[small]), r(0, 0, 800, 560));

        // Empty monitor list returns preset size at origin.
        assert_eq!(place_centered(None, (980, 680), None, &[]), r(0, 0, 980, 680));
    }

    #[test]
    fn place_for_ui_honors_remember_window_size_and_custom_dimensions() {
        use crate::settings::WinSize;

        let saved = r(120, 80, 900, 620);
        let mut ui = UiSettings::default();
        ui.win_size = WinSize::Custom;
        ui.custom_width = 1280;
        ui.custom_height = 820;

        // remember_window_size = true keeps grabbable saved rect.
        ui.remember_window_size = true;
        assert_eq!(place_for_ui(Some(saved), &ui, None, &[primary()]), saved);

        // No saved rect uses custom dimensions centered on work area.
        assert_eq!(
            place_for_ui(None, &ui, None, &[primary()]),
            r((1920 - 1280) / 2, (1040 - 820) / 2, 1280, 820)
        );

        // remember_window_size = false ignores saved rect and centers custom dimensions.
        ui.remember_window_size = false;
        assert_eq!(
            place_for_ui(Some(saved), &ui, None, &[primary()]),
            r((1920 - 1280) / 2, (1040 - 820) / 2, 1280, 820)
        );
    }

    #[test]
    fn resize_centered_preserves_center_scales_and_clamps_to_work_area() {
        // Center (600, 500) preserved when resized from 800x600 to 1000x700.
        let cur = r(200, 200, 800, 600);
        assert_eq!(resize_centered(cur, (1000, 700), &[primary()]), r(100, 150, 1000, 700));

        // Near top-left corner: growing clamps into work area instead of going negative.
        let corner = r(20, 20, 500, 400);
        assert_eq!(resize_centered(corner, (980, 680), &[primary()]), r(0, 0, 980, 680));

        // Near bottom-right corner: growing clamps inside work area above taskbar.
        let br = r(1400, 600, 500, 400);
        assert_eq!(resize_centered(br, (1000, 700), &[primary()]), r(920, 340, 1000, 700));

        // On 150% secondary monitor: logical 1000x600 -> physical 1500x900 around center (3200, 700).
        let on_second = r(2800, 400, 800, 600);
        assert_eq!(
            resize_centered(on_second, (1000, 600), &[primary(), second()]),
            r(3200 - 750, 700 - 450, 1500, 900)
        );
    }
}
