//! Shared crisp anti-aliased vector UI icons and rounded box primitives for QView chrome
//! and the zero-scroll Visual Layout Customizer window. Drawn through `Frame::shape` (GDI+).

use std::sync::Arc;

use super::{file_icons::rounded_rect_segs, Brush, Color, Dash, Frame, Pen, Rect, Seg, Vector};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiIcon {
    Toc,
    Pin,
    PinOn,
    OpenDoc,
    DocMode,
    Clean,
    Fit,
    Folder,
    Copy,
    Theme,
    Reload,
    Rotate,
    More,
    Gear,
    Back,
    Minimize,
    Maximize,
    Close,
    GripV,
    GripH,
    Layout,
    Edit,
    Save,
    Check,
    Ocr,
}

impl UiIcon {
    pub fn for_brick(id: &str, pinned: bool, is_back: bool, is_docmode: bool) -> Self {
        match id {
            "toc" => if is_back { Self::Back } else { Self::Toc },
            "pin" => if pinned { Self::PinOn } else { Self::Pin },
            "open" => Self::OpenDoc,
            "context" => if is_docmode { Self::DocMode } else { Self::Fit },
            "clean" => Self::Clean,
            "folder" => Self::Folder,
            "copy" => Self::Copy,
            "reload" => Self::Reload,
            "theme" => Self::Theme,
            "img_rotate" => Self::Rotate,
            "img_checker" => Self::Fit,
            _ => Self::More,
        }
    }
}

/// Draw an anti-aliased rounded rectangle (filled, stroked, or both) into `frame`.
pub fn rounded_box(
    frame: &mut Frame,
    rect: Rect,
    radius: f32,
    fill: Option<Color>,
    border: Option<(Color, f32, Dash)>,
) {
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let inset = border.map_or(0.0, |(_, w, _)| w * 0.5);
    let w = (rect.w as f32 - inset * 2.0).max(1.0);
    let h = (rect.h as f32 - inset * 2.0).max(1.0);
    let vec = Vector {
        segs: rounded_rect_segs(inset, inset, w, h, radius),
        fill: fill.map(Brush::Solid),
        pen: border.map(|(color, width, dash)| Pen { color, width, dash }),
    };
    frame.shape(rect, Arc::new(vec));
}

/// Draw a small filled circle centered at `(cx, cy)` relative to `rect`.
fn circle_segs(cx: f32, cy: f32, r: f32) -> Vec<Seg> {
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

/// Build a modern minimalist 8-tooth mechanical gear path (smooth rounded teeth + circular
/// valley arcs in a single closed contour, plus a crisp 2.5*s inner ring).
fn gear_segs(cx: f32, cy: f32, s: f32) -> Vec<Seg> {
    use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

    let r_valley = 5.15 * s;
    let r_shoulder = 6.60 * s;
    let r_ctrl = 7.48 * s;
    let a_root = 9.8_f32.to_radians();
    let a_shoulder = 7.6_f32.to_radians();
    let a_ctrl = 6.4_f32.to_radians();
    let valley_span = FRAC_PI_4 - 2.0 * a_root;
    let valley_h = r_valley * (4.0 / 3.0) * (valley_span * 0.25).tan();

    let polar = |r: f32, a: f32| (cx + r * a.cos(), cy + r * a.sin());

    let mut segs = Vec::with_capacity(40);
    let start = polar(r_valley, -FRAC_PI_2 - a_root);
    segs.push(Seg::Move(start.0, start.1));

    for i in 0..8 {
        let theta = i as f32 * FRAC_PI_4 - FRAC_PI_2;
        let next_theta = (i + 1) as f32 * FRAC_PI_4 - FRAC_PI_2;

        let s1 = polar(r_shoulder, theta - a_shoulder);
        let c1 = polar(r_ctrl, theta - a_ctrl);
        let c2 = polar(r_ctrl, theta + a_ctrl);
        let s2 = polar(r_shoulder, theta + a_shoulder);
        let p3 = polar(r_valley, theta + a_root);

        let a0 = theta + a_root;
        let a1 = next_theta - a_root;
        let next_p0 = polar(r_valley, a1);
        let v1 = (p3.0 - valley_h * a0.sin(), p3.1 + valley_h * a0.cos());
        let v2 = (next_p0.0 + valley_h * a1.sin(), next_p0.1 - valley_h * a1.cos());

        segs.push(Seg::Line(s1.0, s1.1));
        segs.push(Seg::Cubic([c1.0, c1.1, c2.0, c2.1, s2.0, s2.1]));
        segs.push(Seg::Line(p3.0, p3.1));
        segs.push(Seg::Cubic([v1.0, v1.1, v2.0, v2.1, next_p0.0, next_p0.1]));
    }
    segs.push(Seg::Close);
    segs.extend(circle_segs(cx, cy, 2.5 * s));
    segs
}

fn push_stroke(frame: &mut Frame, rect: Rect, segs: Vec<Seg>, pen: Pen) {
    frame.shape(rect, Arc::new(Vector { segs, fill: None, pen: Some(pen) }));
}

/// Draw a crisp 18x18-normalized vector UI icon inside `rect`.
pub fn draw(frame: &mut Frame, rect: Rect, icon: UiIcon, color: Color, stroke_px: f32) {
    let side = rect.w.min(rect.h).max(8) as f32;
    let s = side / 18.0;
    let ox = (rect.w as f32 - side) * 0.5;
    let oy = (rect.h as f32 - side) * 0.5;
    let px = |x: f32| ox + x * s;
    let py = |y: f32| oy + y * s;
    let pen = Pen { color, width: stroke_px.max(1.1), dash: Dash::Solid };

    match icon {
        UiIcon::Toc => {
            let mut segs = rounded_rect_segs(px(2.2), py(3.0), 13.6 * s, 12.0 * s, 2.0 * s);
            segs.extend([
                Seg::Move(px(6.8), py(3.0)), Seg::Line(px(6.8), py(15.0)),
                Seg::Move(px(9.2), py(6.4)), Seg::Line(px(13.2), py(6.4)),
                Seg::Move(px(9.2), py(9.0)), Seg::Line(px(13.2), py(9.0)),
                Seg::Move(px(9.2), py(11.6)), Seg::Line(px(12.0), py(11.6)),
            ]);
            push_stroke(frame, rect, segs, pen);
        }
        UiIcon::Layout => {
            let mut segs = rounded_rect_segs(px(2.4), py(2.8), 13.2 * s, 12.4 * s, 2.0 * s);
            segs.extend([
                Seg::Move(px(2.4), py(6.8)), Seg::Line(px(15.6), py(6.8)),
                Seg::Move(px(7.2), py(6.8)), Seg::Line(px(7.2), py(15.2)),
            ]);
            push_stroke(frame, rect, segs, pen);
        }
        UiIcon::Pin | UiIcon::PinOn => {
            let body = vec![
                Seg::Move(px(11.0), py(2.8)),
                Seg::Line(px(15.2), py(7.0)),
                Seg::Line(px(13.1), py(9.1)),
                Seg::Line(px(12.3), py(8.3)),
                Seg::Line(px(9.2), py(11.4)),
                Seg::Line(px(9.9), py(13.2)),
                Seg::Line(px(8.3), py(14.8)),
                Seg::Line(px(5.75), py(12.25)),
                Seg::Line(px(3.2), py(9.7)),
                Seg::Line(px(4.8), py(8.1)),
                Seg::Line(px(6.6), py(8.8)),
                Seg::Line(px(9.7), py(5.7)),
                Seg::Line(px(8.9), py(4.9)),
                Seg::Close,
            ];
            let fill = if icon == UiIcon::PinOn { Some(Brush::Solid(color)) } else { None };
            frame.shape(rect, Arc::new(Vector { segs: body, fill, pen: Some(pen) }));
            push_stroke(frame, rect, vec![Seg::Move(px(5.75), py(12.25)), Seg::Line(px(2.7), py(15.3))], pen);
        }
        UiIcon::OpenDoc => {
            let r = 1.8 * s;
            let k = r * 0.552_284_8;
            let (l, t, ri, b) = (px(2.8), py(4.4), px(13.6), py(15.2));
            push_stroke(frame, rect, vec![
                Seg::Move(px(10.4), py(2.8)), Seg::Line(px(15.2), py(2.8)), Seg::Line(px(15.2), py(7.6)),
                Seg::Move(px(14.9), py(3.1)), Seg::Line(px(8.4), py(9.6)),
                Seg::Move(ri, py(10.2)),
                Seg::Line(ri, b - r),
                Seg::Cubic([ri, b - r + k, ri - r + k, b, ri - r, b]),
                Seg::Line(l + r, b),
                Seg::Cubic([l + r - k, b, l, b - r + k, l, b - r]),
                Seg::Line(l, t + r),
                Seg::Cubic([l, t + r - k, l + r - k, t, l + r, t]),
                Seg::Line(px(7.8), t),
            ], pen);
        }
        UiIcon::DocMode => {
            let mut segs = rounded_rect_segs(px(3.0), py(2.2), 12.0 * s, 13.6 * s, 1.8 * s);
            segs.extend([
                Seg::Move(px(6.0), py(6.0)), Seg::Line(px(12.0), py(6.0)),
                Seg::Move(px(6.0), py(9.0)), Seg::Line(px(12.0), py(9.0)),
                Seg::Move(px(6.0), py(12.0)), Seg::Line(px(9.8), py(12.0)),
            ]);
            push_stroke(frame, rect, segs, pen);
        }
        UiIcon::Clean => {
            push_stroke(frame, rect, vec![
                Seg::Move(px(3.0), py(4.2)),
                Seg::Line(px(15.0), py(4.2)),
                Seg::Line(px(10.5), py(9.4)),
                Seg::Line(px(10.5), py(14.2)),
                Seg::Line(px(7.5), py(12.6)),
                Seg::Line(px(7.5), py(9.4)),
                Seg::Close,
            ], pen);
        }
        UiIcon::Fit => {
            push_stroke(frame, rect, vec![
                Seg::Move(px(6.0), py(3.0)), Seg::Line(px(3.0), py(3.0)), Seg::Line(px(3.0), py(6.0)),
                Seg::Move(px(12.0), py(3.0)), Seg::Line(px(15.0), py(3.0)), Seg::Line(px(15.0), py(6.0)),
                Seg::Move(px(15.0), py(12.0)), Seg::Line(px(15.0), py(15.0)), Seg::Line(px(12.0), py(15.0)),
                Seg::Move(px(3.0), py(12.0)), Seg::Line(px(3.0), py(15.0)), Seg::Line(px(6.0), py(15.0)),
            ], pen);
        }
        UiIcon::Folder => {
            push_stroke(frame, rect, vec![
                Seg::Move(px(2.5), py(5.0)),
                Seg::Line(px(2.5), py(13.6)),
                Seg::Line(px(3.5), py(14.6)),
                Seg::Line(px(14.5), py(14.6)),
                Seg::Line(px(15.5), py(13.6)),
                Seg::Line(px(15.5), py(6.2)),
                Seg::Line(px(14.5), py(5.2)),
                Seg::Line(px(8.6), py(5.2)),
                Seg::Line(px(7.0), py(3.6)),
                Seg::Line(px(3.5), py(3.6)),
                Seg::Close,
            ], pen);
        }
        UiIcon::Copy => {
            let mut segs = rounded_rect_segs(px(6.2), py(6.2), 8.8 * s, 8.8 * s, 1.5 * s);
            segs.extend([
                Seg::Move(px(11.8), py(6.2)),
                Seg::Line(px(11.8), py(3.6)),
                Seg::Line(px(11.0), py(3.0)),
                Seg::Line(px(3.8), py(3.0)),
                Seg::Line(px(3.0), py(3.8)),
                Seg::Line(px(3.0), py(11.0)),
                Seg::Line(px(3.8), py(11.8)),
                Seg::Line(px(6.2), py(11.8)),
            ]);
            push_stroke(frame, rect, segs, pen);
        }
        UiIcon::Theme => {
            push_stroke(frame, rect, circle_segs(px(9.0), py(9.0), 5.8 * s), pen);
            let r = 5.8 * s;
            let k = r * 0.552_284_8;
            let half = vec![
                Seg::Move(px(9.0), py(9.0) - r),
                Seg::Cubic([px(9.0) + k, py(9.0) - r, px(9.0) + r, py(9.0) - k, px(9.0) + r, py(9.0)]),
                Seg::Cubic([px(9.0) + r, py(9.0) + k, px(9.0) + k, py(9.0) + r, px(9.0), py(9.0) + r]),
                Seg::Close,
            ];
            frame.shape(rect, Arc::new(Vector { segs: half, fill: Some(Brush::Solid(color)), pen: None }));
        }
        UiIcon::Reload | UiIcon::Rotate => {
            let r = 5.2 * s;
            let k = r * 0.552_284_8;
            let cx = px(9.0);
            let cy = py(9.0);
            push_stroke(frame, rect, vec![
                Seg::Move(cx + r, cy),
                Seg::Cubic([cx + r, cy + k, cx + k, cy + r, cx, cy + r]),
                Seg::Cubic([cx - k, cy + r, cx - r, cy + k, cx - r, cy]),
                Seg::Cubic([cx - r, cy - k, cx - k, cy - r, cx, cy - r]),
                Seg::Cubic([cx + k * 0.7, cy - r, cx + r * 0.78, cy - r * 0.78, cx + r * 0.8, cy - r * 0.65]),
                Seg::Move(px(13.2), py(2.6)), Seg::Line(px(13.5), py(5.8)), Seg::Line(px(10.3), py(5.5)),
            ], pen);
        }
        UiIcon::More => {
            let mut segs = circle_segs(px(4.0), py(9.0), 1.25 * s);
            segs.extend(circle_segs(px(9.0), py(9.0), 1.25 * s));
            segs.extend(circle_segs(px(14.0), py(9.0), 1.25 * s));
            frame.shape(rect, Arc::new(Vector { segs, fill: Some(Brush::Solid(color)), pen: None }));
        }
        UiIcon::Gear => {
            let segs = gear_segs(px(9.0), py(9.0), s);
            push_stroke(frame, rect, segs, pen);
        }
        UiIcon::Back => {
            push_stroke(frame, rect, vec![
                Seg::Move(px(10.5), py(4.0)), Seg::Line(px(5.2), py(9.0)), Seg::Line(px(10.5), py(14.0)),
                Seg::Move(px(5.8), py(9.0)), Seg::Line(px(14.5), py(9.0)),
            ], pen);
        }
        UiIcon::Minimize => {
            push_stroke(frame, rect, vec![Seg::Move(px(4.0), py(9.0)), Seg::Line(px(14.0), py(9.0))], pen);
        }
        UiIcon::Maximize => {
            push_stroke(frame, rect, rounded_rect_segs(px(4.0), py(4.0), 10.0 * s, 10.0 * s, 1.5 * s), pen);
        }
        UiIcon::Close => {
            push_stroke(frame, rect, vec![
                Seg::Move(px(4.2), py(4.2)), Seg::Line(px(13.8), py(13.8)),
                Seg::Move(px(13.8), py(4.2)), Seg::Line(px(4.2), py(13.8)),
            ], pen);
        }
        UiIcon::GripV => {
            let mut segs = Vec::new();
            for &x in &[6.4f32, 11.6] {
                for &y in &[4.5f32, 9.0, 13.5] {
                    segs.extend(circle_segs(px(x), py(y), 1.15 * s));
                }
            }
            frame.shape(rect, Arc::new(Vector { segs, fill: Some(Brush::Solid(color)), pen: None }));
        }
        UiIcon::GripH => {
            let mut segs = Vec::new();
            for &x in &[4.5f32, 9.0, 13.5] {
                for &y in &[6.4f32, 11.6] {
                    segs.extend(circle_segs(px(x), py(y), 1.15 * s));
                }
            }
            frame.shape(rect, Arc::new(Vector { segs, fill: Some(Brush::Solid(color)), pen: None }));
        }
        UiIcon::Edit => {
            push_stroke(frame, rect, vec![
                Seg::Move(px(3.2), py(14.8)),
                Seg::Line(px(4.1), py(11.0)),
                Seg::Line(px(11.9), py(3.2)),
                Seg::Line(px(14.8), py(6.1)),
                Seg::Line(px(7.0), py(13.9)),
                Seg::Close,
                Seg::Move(px(10.1), py(5.0)),
                Seg::Line(px(13.0), py(7.9)),
            ], pen);
        }
        UiIcon::Save => {
            let mut segs = rounded_rect_segs(px(3.0), py(3.0), 12.0 * s, 12.0 * s, 1.8 * s);
            segs.extend([
                Seg::Move(px(6.0), py(3.0)),
                Seg::Line(px(6.0), py(7.2)),
                Seg::Line(px(11.6), py(7.2)),
                Seg::Line(px(11.6), py(3.0)),
                Seg::Move(px(5.6), py(15.0)),
                Seg::Line(px(5.6), py(10.4)),
                Seg::Line(px(12.4), py(10.4)),
                Seg::Line(px(12.4), py(15.0)),
            ]);
            push_stroke(frame, rect, segs, pen);
        }
        UiIcon::Check => {
            push_stroke(frame, rect, vec![
                Seg::Move(px(3.8), py(9.4)),
                Seg::Line(px(7.4), py(13.0)),
                Seg::Line(px(14.4), py(5.4)),
            ], pen);
        }
        UiIcon::Ocr => {
            push_stroke(frame, rect, vec![
                // Corner scan brackets
                Seg::Move(px(3.0), py(6.2)), Seg::Line(px(3.0), py(3.4)), Seg::Line(px(6.2), py(3.4)),
                Seg::Move(px(11.8), py(3.4)), Seg::Line(px(15.0), py(3.4)), Seg::Line(px(15.0), py(6.2)),
                Seg::Move(px(15.0), py(11.8)), Seg::Line(px(15.0), py(14.6)), Seg::Line(px(11.8), py(14.6)),
                Seg::Move(px(6.2), py(14.6)), Seg::Line(px(3.0), py(14.6)), Seg::Line(px(3.0), py(11.8)),
                // Inner recognized text lines
                Seg::Move(px(5.6), py(7.6)), Seg::Line(px(12.4), py(7.6)),
                Seg::Move(px(5.6), py(10.6)), Seg::Line(px(10.6), py(10.6)),
            ], pen);
        }
    }
}
