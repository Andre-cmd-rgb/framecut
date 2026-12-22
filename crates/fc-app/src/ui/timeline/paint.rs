//! Painting the timeline's lanes and ruler, and what a press on them lands on.
//!
//! The lanes are one painted element: [`LanesPaint`] is worked out when the lanes' cached
//! panel is rebuilt and painted as it is after that, with a hitbox per clip and clip edge.

use std::rc::Rc;

use fc_core::{ClipId, Time};
use fc_timeline::{Edge, TrackKind};
use gpui::{
    App, BorderStyle, Bounds, ContentMask, CursorStyle, DispatchPhase, FontWeight, Hitbox,
    HitboxBehavior, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, SharedString,
    TextAlign, TextRun, TruncateFrom, WeakEntity, Window, fill, point, px, quad, size,
    transparent_black,
};

use super::{EDGE_GRAB, Head, LABEL_H};
use crate::library::HeadKey;
use crate::theme::{Theme, mono_font};
use crate::timecode::ruler_label;
use crate::timescale::TimeScale;
use crate::ui::{TEXT_TINY, TEXT_XS};
use crate::workspace::Workspace;

/// A clip's box in its lane, in whole pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ClipBox {
    pub left: f32,
    pub width: f32,
    pub height: f32,
    /// The picture at the clip's head, when there is room for one: width and height.
    pub thumb: Option<(f32, f32)>,
    /// The clip starts (ends) off screen: the box was cut at the lanes' edge, and that side
    /// of it is not the clip's edge.
    pub cut_left: bool,
    pub cut_right: bool,
}

/// The box of a clip from `start` lasting `duration` in a lane `lanes_w` pixels wide with rows
/// `row_h` tall, or `None` when it is off screen. One pixel of lane shows between clips that
/// touch, so every cut is visible.
pub(super) fn clip_box(
    scale: &TimeScale,
    start: Time,
    duration: Time,
    kind: TrackKind,
    lanes_w: f64,
    row_h: f32,
) -> Option<ClipBox> {
    let x = scale.x_of(start);
    let w = scale.width_of(duration);
    if x + w < -2.0 || x > lanes_w + 2.0 {
        return None;
    }
    let left = x.max(-4.0).round();
    let right = (x + w).min(lanes_w + 4.0).round() - 1.0;
    let width = (right - left).max(1.0) as f32;
    let height = row_h - 6.0;
    let thumb_h = height - LABEL_H - 3.0;
    let thumb_w = (thumb_h * 16.0 / 9.0).round();
    let thumb = (kind == TrackKind::Video && thumb_h >= 26.0 && width > thumb_w + 12.0)
        .then_some((thumb_w, thumb_h));
    Some(ClipBox {
        left: left as f32,
        width,
        height,
        thumb,
        cut_left: x < -4.0,
        cut_right: x + w > lanes_w + 4.0,
    })
}

/// Where a press trims a clip drawn in `b`: the grab zones at its head and tail. An edge that
/// is off screen (`edges`: head, tail on screen) has none, so the lanes' own edge never trims a
/// clip that only passes through it. A zone stays inside the clip's box: a clip narrower than
/// a zone is all zone (the tail's, which lies over the head's), and never reaches over the
/// clips next to it.
pub(super) fn edge_zones(
    b: Bounds<Pixels>,
    edges: (bool, bool),
) -> (Option<Bounds<Pixels>>, Option<Bounds<Pixels>>) {
    let grab = px(EDGE_GRAB).min(b.size.width);
    let zone = |x| Bounds::new(point(x, b.origin.y), size(grab, b.size.height));
    (
        edges.0.then(|| zone(b.origin.x)),
        edges.1.then(|| zone(b.right() - grab)),
    )
}

/// One clip as the lanes paint it, worked out when the lanes are rebuilt.
pub(super) struct ClipPaint {
    pub id: ClipId,
    /// In the lanes' coordinates.
    pub bounds: Bounds<Pixels>,
    pub color: Hsla,
    pub selected: bool,
    pub label: Option<SharedString>,
    /// Where the frame at its head goes, and what shows there.
    pub thumb: Option<(Bounds<Pixels>, Head)>,
    /// An audio clip's center line.
    pub wave: bool,
    /// Below 1 for a muted track or a moved clip's ghost.
    pub opacity: f32,
    /// Takes presses: not on a locked track, not a ghost or a drag's preview.
    pub interactive: bool,
    /// Whether its head and its tail are on screen, to be trimmed there.
    pub edges: (bool, bool),
}

/// One lane, top to bottom, in the lanes' coordinates.
pub(super) struct RowPaint {
    pub top: f32,
    pub height: f32,
    pub locked: bool,
}

#[derive(Clone, Copy)]
pub(super) struct LaneColors {
    lane: Hsla,
    lane_border: Hsla,
    veil: Hsla,
    accent: Hsla,
    hover: Hsla,
    text: Hsla,
    wave: Hsla,
}

impl LaneColors {
    pub fn new(theme: &Theme) -> LaneColors {
        LaneColors {
            lane: theme.sunken,
            lane_border: theme.border_soft,
            veil: theme.track_off,
            accent: theme.accent,
            hover: theme.overlay_line,
            text: theme.clip_text,
            wave: theme.clip_audio_wave.opacity(0.55),
        }
    }
}

/// Everything the lanes paint, built once per rebuild and painted as it is.
pub(super) struct LanesPaint {
    pub rows: Vec<RowPaint>,
    pub clips: Vec<ClipPaint>,
    pub colors: LaneColors,
    /// Clips outline under the pointer (not during a drag).
    pub hover: bool,
}

/// What a press lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Body,
    Edge(Edge),
}

struct ClipHits {
    /// Index in [`LanesPaint::clips`].
    index: usize,
    body: Hitbox,
    /// The grab zones of the edges that are on screen (see [`edge_zones`]).
    head: Option<Hitbox>,
    tail: Option<Hitbox>,
}

pub(super) struct LaneHits {
    area: Hitbox,
    clips: Vec<ClipHits>,
}

impl LaneHits {
    /// The clip and zone under the pointer. Edges lie over the body, the tail over the head
    /// (on clips narrower than two grab zones).
    fn target(&self, painted: &LanesPaint, window: &Window) -> Option<(ClipId, Zone)> {
        let over = |zone: &Option<Hitbox>| zone.as_ref().is_some_and(|z| z.is_hovered(window));
        self.clips.iter().rev().find_map(|h| {
            let zone = if over(&h.tail) {
                Zone::Edge(Edge::Out)
            } else if over(&h.head) {
                Zone::Edge(Edge::In)
            } else if h.body.is_hovered(window) {
                Zone::Body
            } else {
                return None;
            };
            Some((painted.clips[h.index].id, zone))
        })
    }

    /// The clip whose body is under the pointer, by index.
    fn hovered(&self, window: &Window) -> Option<usize> {
        self.clips
            .iter()
            .rev()
            .find(|h| h.body.is_hovered(window))
            .map(|h| h.index)
    }
}

/// Asks for the frames of pending clip heads once they are on screen.
pub(super) struct Promote {
    pub heads: crate::library::ThumbnailQueue<HeadKey>,
    pub posters: crate::library::ThumbnailQueue,
}

fn offset(b: Bounds<Pixels>, by: Point<Pixels>) -> Bounds<Pixels> {
    Bounds::new(b.origin + by, b.size)
}

pub(super) fn prepaint_lanes(
    painted: &LanesPaint,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) -> LaneHits {
    let area = window.insert_hitbox(bounds, HitboxBehavior::Normal);
    let clips = painted
        .clips
        .iter()
        .enumerate()
        .filter(|(_, c)| c.interactive)
        .map(|(index, c)| {
            let b = offset(c.bounds, bounds.origin);
            let (head, tail) = edge_zones(b, c.edges);
            ClipHits {
                index,
                body: window.insert_hitbox(b, HitboxBehavior::Normal),
                head: head.map(|z| window.insert_hitbox(z, HitboxBehavior::Normal)),
                tail: tail.map(|z| window.insert_hitbox(z, HitboxBehavior::Normal)),
            }
        })
        .collect();
    LaneHits { area, clips }
}

pub(super) fn paint_lanes(
    painted: &Rc<LanesPaint>,
    bounds: Bounds<Pixels>,
    hits: LaneHits,
    ws: &WeakEntity<Workspace>,
    promote: &Promote,
    window: &mut Window,
    cx: &mut App,
) {
    let o = bounds.origin;
    let colors = painted.colors;
    let row_bounds = |row: &RowPaint| {
        Bounds::new(
            point(o.x, o.y + px(row.top)),
            size(bounds.size.width, px(row.height)),
        )
    };
    for row in &painted.rows {
        let r = row_bounds(row);
        window.paint_quad(fill(r, colors.lane));
        window.paint_quad(fill(
            Bounds::new(
                point(r.origin.x, r.bottom() - px(1.)),
                size(r.size.width, px(1.)),
            ),
            colors.lane_border,
        ));
    }

    let hovered = if painted.hover {
        hits.hovered(window)
    } else {
        None
    };
    let mut font = window.text_style().font();
    font.weight = FontWeight::MEDIUM;
    let visible = window.content_mask().bounds;
    for (i, clip) in painted.clips.iter().enumerate() {
        let b = offset(clip.bounds, o);
        let border = if clip.selected {
            colors.accent
        } else if hovered == Some(i) {
            colors.hover
        } else {
            clip.color
        };
        window.paint_quad(quad(
            b,
            px(3.),
            clip.color,
            px(1.),
            border,
            BorderStyle::Solid,
        ));
        let inner = Bounds::new(
            b.origin + point(px(1.), px(1.)),
            size(b.size.width - px(2.), b.size.height - px(2.)),
        );
        window.with_content_mask(Some(ContentMask { bounds: inner }), |window| {
            if let Some(label) = &clip.label {
                let room = inner.size.width - px(12.);
                paint_label(
                    label,
                    point(inner.origin.x + px(6.), inner.origin.y),
                    room,
                    &font,
                    colors.text,
                    window,
                    cx,
                );
            }
            if let Some((tb, head)) = &clip.thumb {
                let tb = offset(*tb, o);
                match head {
                    Head::Image(image) => {
                        let _ = window.paint_image(tb, tb, px(2.).into(), image.clone(), 0, false);
                    }
                    // On its way: asked for first once the slot is on screen.
                    Head::Pending(key) if tb.intersects(&visible) => promote.heads.on_screen(*key),
                    Head::PendingPoster(media) if tb.intersects(&visible) => {
                        promote.posters.on_screen(*media)
                    }
                    _ => {}
                }
            }
            if clip.wave {
                // A quiet center line until waveforms arrive from the audio crate.
                let y = inner.origin.y + px(LABEL_H) + (inner.size.height - px(LABEL_H)) * 0.5;
                window.paint_quad(fill(
                    Bounds::new(
                        point(inner.origin.x, y - px(1.)),
                        size(inner.size.width, px(1.)),
                    ),
                    colors.wave,
                ));
            }
        });
        if clip.opacity < 1.0 {
            // Seen through: the lane shows through the clip.
            window.paint_quad(quad(
                b,
                px(3.),
                colors.lane.opacity(1.0 - clip.opacity),
                px(0.),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
    }
    for row in painted.rows.iter().filter(|r| r.locked) {
        window.paint_quad(fill(row_bounds(row), colors.veil));
    }

    for h in &hits.clips {
        window.set_cursor_style(CursorStyle::PointingHand, &h.body);
        for edge in [&h.head, &h.tail].into_iter().flatten() {
            window.set_cursor_style(CursorStyle::ResizeLeftRight, edge);
        }
    }

    let hits = Rc::new(hits);
    // One handler for every press: an edge trims, a clip moves (Right: its menu), empty lane
    // space scrubs like the ruler.
    {
        let hits = Rc::clone(&hits);
        let painted = Rc::clone(painted);
        let ws = ws.clone();
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hits.area.is_hovered(window) {
                return;
            }
            let target = hits.target(&painted, window);
            let handled = ws
                .update(cx, |this, cx| match (e.button, target) {
                    (MouseButton::Left, Some((id, Zone::Edge(edge)))) => {
                        this.start_trim(id, edge, e, cx);
                        true
                    }
                    (MouseButton::Left, Some((id, Zone::Body))) => {
                        this.start_clip_drag(id, e, cx);
                        true
                    }
                    (MouseButton::Right, Some((id, _))) => {
                        this.clip_menu(id, e.position, window, cx);
                        true
                    }
                    (MouseButton::Left, None) => {
                        this.selection.clear();
                        this.start_scrub(e, cx);
                        true
                    }
                    _ => false,
                })
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });
    }
    // The outline follows the pointer: redraw the lanes when it moves onto another clip.
    if painted.hover {
        let view = window.current_view();
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture
                && e.pressed_button.is_none()
                && hits.hovered(window) != hovered
            {
                cx.notify(view);
            }
        });
    }
}

/// A clip's label at `origin`, cut with an ellipsis to `room`.
fn paint_label(
    text: &SharedString,
    origin: Point<Pixels>,
    room: Pixels,
    font: &gpui::Font,
    color: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    if room <= px(0.) {
        return;
    }
    let run = |len| TextRun {
        len,
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let size = px(TEXT_XS);
    let mut line = window
        .text_system()
        .shape_line(text.clone(), size, &[run(text.len())], None);
    if line.width > room {
        let mut wrapper = cx.text_system().line_wrapper(font.clone(), size);
        let (cut, _) = wrapper.truncate_line(
            text.clone(),
            room,
            "\u{2026}",
            &[run(text.len())],
            TruncateFrom::End,
        );
        let len = cut.len();
        line = window
            .text_system()
            .shape_line(cut, size, &[run(len)], None);
    }
    let _ = line.paint(origin, px(LABEL_H), TextAlign::Left, None, window, cx);
}

pub(super) fn paint_ruler(
    bounds: Bounds<Pixels>,
    scale: TimeScale,
    (minor_color, label_color, _border): (Hsla, Hsla, Hsla),
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let width = f64::from(f32::from(bounds.size.width));
    let (major, minor) = scale.ruler_steps(84.0);
    let first = (scale.scroll_frames / minor as f64).floor() as i64 * minor;
    let last = (scale.scroll_frames + width / scale.px_per_frame).ceil() as i64;
    let bottom = bounds.origin.y + bounds.size.height;
    let font = mono_font();
    let mut f = first.max(0);
    while f <= last {
        let x = ((f as f64 - scale.scroll_frames) * scale.px_per_frame).round();
        if x >= -1.0 {
            let is_major = f % major == 0;
            let h = if is_major { 8.0 } else { 4.0 };
            let origin = point(bounds.origin.x + px(x as f32), bottom - px(h));
            window.paint_quad(fill(
                Bounds {
                    origin,
                    size: size(px(1.), px(h)),
                },
                if is_major { label_color } else { minor_color },
            ));
            if is_major {
                let text: SharedString = ruler_label(f, scale.rate).into();
                let run = TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color: label_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = window
                    .text_system()
                    .shape_line(text, px(TEXT_TINY), &[run], None);
                let _ = line.paint(
                    point(
                        bounds.origin.x + px(x as f32 + 4.0),
                        bounds.origin.y + px(4.),
                    ),
                    px(12.),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        }
        f += minor;
    }
}

#[cfg(test)]
mod tests {
    use super::super::VIDEO_ROW;
    use super::*;
    use fc_core::FrameRate;

    #[test]
    fn touching_clips_show_their_cut_and_heads_need_room() {
        let mut scale = TimeScale::new(FrameRate::FPS_24);
        scale.px_per_frame = 10.0; // one second is 240 px
        let s = Time::from_secs_int;
        let row = VIDEO_ROW * 1.8;
        let a = clip_box(&scale, s(0), s(1), TrackKind::Video, 2000.0, row).unwrap();
        let b = clip_box(&scale, s(1), s(1), TrackKind::Video, 2000.0, row).unwrap();
        // One pixel of lane between the two.
        assert_eq!(b.left - (a.left + a.width), 1.0);
        assert_eq!((a.left, a.width), (0.0, 239.0));
        // A tall video row has room for the frame at the head; audio and short rows do not.
        let (w, h) = a.thumb.unwrap();
        assert!(h >= 26.0 && w > h);
        assert!(
            clip_box(&scale, s(0), s(1), TrackKind::Audio, 2000.0, row)
                .unwrap()
                .thumb
                .is_none()
        );
        assert!(
            clip_box(&scale, s(0), s(1), TrackKind::Video, 2000.0, VIDEO_ROW)
                .unwrap()
                .thumb
                .is_none()
        );
        // Too narrow for its frame: the label alone.
        let narrow = FrameRate::FPS_24.time_of_frame(3);
        assert!(
            clip_box(&scale, s(0), narrow, TrackKind::Video, 2000.0, row)
                .unwrap()
                .thumb
                .is_none()
        );
        // Off screen to the right: nothing to draw.
        assert!(clip_box(&scale, s(10), s(1), TrackKind::Video, 2000.0, row).is_none());
    }

    /// A press trims at a clip's edge only where that edge is: not where a clip that starts or
    /// ends off screen is cut at the lanes' edge, and never outside the clip's own box.
    #[test]
    fn trim_zones_are_at_real_edges_and_inside_the_clip() {
        let mut scale = TimeScale::new(FrameRate::FPS_24);
        scale.px_per_frame = 10.0; // one second is 240 px
        let s = Time::from_secs_int;
        let (lanes_w, row) = (1000.0, VIDEO_ROW);
        let inside = clip_box(&scale, s(1), s(1), TrackKind::Video, lanes_w, row).unwrap();
        assert!(!inside.cut_left && !inside.cut_right);
        // Scrolled 1.5 s in, a ten-second clip from 1 s passes through both edges: its box is
        // the lanes' width (and 4 px more each side), and neither side of it is an edge.
        scale.scroll_frames = 36.0;
        let passing = clip_box(&scale, s(1), s(10), TrackKind::Video, lanes_w, row).unwrap();
        assert_eq!((passing.left, passing.width), (-4.0, 1007.0));
        assert!(passing.cut_left && passing.cut_right);
        // Its end in view: the tail is real.
        let ending = clip_box(&scale, s(1), s(2), TrackKind::Video, lanes_w, row).unwrap();
        assert!(ending.cut_left && !ending.cut_right);
        // An edge a few pixels outside the lanes still shows part of its zone.
        scale.scroll_frames = 24.3;
        let near = clip_box(&scale, s(1), s(1), TrackKind::Video, lanes_w, row).unwrap();
        assert_eq!(near.left, -3.0);
        assert!(!near.cut_left);

        let at =
            |left: f32, width: f32| Bounds::new(point(px(left), px(3.)), size(px(width), px(38.)));
        let span = |zone: Option<Bounds<Pixels>>| zone.map(|z| (z.origin.x, z.size.width));
        let (head, tail) = edge_zones(at(100., 200.), (true, true));
        assert_eq!(head, Some(at(100., EDGE_GRAB)));
        assert_eq!(tail, Some(at(294., EDGE_GRAB)));
        // No zone at an edge that is off screen.
        let (head, tail) = edge_zones(at(-4., 1007.), (false, false));
        assert_eq!((head, tail), (None, None));
        let (head, tail) = edge_zones(at(-4., 500.), (false, true));
        assert_eq!((head, span(tail)), (None, Some((px(490.), px(EDGE_GRAB)))));
        // A clip 2 px wide is all zone, and its zones don't reach over the clips beside it.
        let (head, tail) = edge_zones(at(100., 2.), (true, true));
        assert_eq!(span(head), Some((px(100.), px(2.))));
        assert_eq!(head, tail);
    }
}
