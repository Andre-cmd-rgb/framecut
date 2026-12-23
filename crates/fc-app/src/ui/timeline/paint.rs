//! Painting the timeline's lanes and ruler, and what a press on them lands on.
//!
//! The lanes are one painted element: [`LanesPaint`] is worked out when the lanes' cached
//! panel is rebuilt and painted as it is after that, with a hitbox per clip and clip edge.

use std::rc::Rc;

use fc_core::{ClipId, Time, TrackId};
use fc_timeline::{Edge, TrackKind, TransitionId};
use gpui::{
    App, BorderStyle, Bounds, ContentMask, CursorStyle, DispatchPhase, FontWeight, Hitbox,
    HitboxBehavior, Hsla, MouseDownEvent, MouseMoveEvent, Pixels, Point, SharedString, TextAlign,
    TextRun, TruncateFrom, WeakEntity, Window, fill, point, px, quad, size, transparent_black,
};

use super::chips::{ChipColors, ChipPaint, paint_chip};
use super::marks::Marks;
use super::zones::{self, EdgeZone, Zone};
use super::{Head, LABEL_H};
use crate::library::HeadKey;
use crate::theme::{Theme, mono_font};
use crate::timecode::ruler_label;
use crate::timescale::TimeScale;
use crate::ui::clip_decor::ClipDecor;
use crate::ui::fades::FadePaint;
use crate::ui::wave_tiles::WavePaint;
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

/// The last pixel of a lane that was painted. Zoomed far out, many clips share one: the first
/// of those that look the same stands for all of them, and a selected one is not painted over.
#[derive(Default)]
pub(super) struct LanePixel(Option<(f32, bool, [bool; 3])>);

impl LanePixel {
    /// Whether the clip in `b`, the next of its lane, has nothing to add to a pixel already
    /// painted: a clip with the same `look`, or a selected one, has it.
    pub fn covers(&mut self, b: &ClipBox, selected: bool, look: [bool; 3]) -> bool {
        if b.width > 1.0 {
            self.0 = None;
            return false;
        }
        if let Some((left, by_selected, last)) = self.0
            && left == b.left
            && (by_selected || (!selected && look == last))
        {
            return true;
        }
        self.0 = Some((b.left, selected, look));
        false
    }
}

/// One clip as the lanes paint it, worked out when the lanes are rebuilt.
pub(super) struct ClipPaint {
    pub id: ClipId,
    /// In the lanes' coordinates.
    pub bounds: Bounds<Pixels>,
    pub color: Hsla,
    pub selected: bool,
    pub label: Option<SharedString>,
    pub decor: ClipDecor,
    /// Where the frame at its head goes, and what shows there.
    pub thumb: Option<(Bounds<Pixels>, Head)>,
    /// An audio clip's sound.
    pub wave: Option<WavePaint>,
    pub fades: Option<FadePaint>,
    /// Below 1 for a muted track or a moved clip's ghost.
    pub opacity: f32,
    /// Takes presses: not on a locked track, not a ghost or a drag's preview.
    pub interactive: bool,
    /// Whether its head and its tail are on screen, to be trimmed there.
    pub edges: (bool, bool),
}

/// One lane, top to bottom, in the lanes' coordinates.
pub(super) struct RowPaint {
    pub track: TrackId,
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
        }
    }
}

impl RowPaint {
    /// The top and the height of the clips on it (see `clip_box`).
    pub fn clips(&self) -> (f32, f32) {
        (self.top + 3.0, self.height - 6.0)
    }
}

/// Everything the lanes paint, built once per rebuild and painted as it is.
pub(super) struct LanesPaint {
    pub rows: Vec<RowPaint>,
    pub clips: Vec<ClipPaint>,
    /// Where a press takes hold of a clip's edge.
    pub zones: Vec<EdgeZone>,
    /// Trims ripple there: later clips follow.
    pub ripple: bool,
    /// Drawn for Ctrl (Cmd) held, which decides `ripple`.
    pub swap: bool,
    /// Drawn over the clips.
    pub chips: Vec<ChipPaint>,
    pub colors: LaneColors,
    pub chip_colors: ChipColors,
    /// Drawn over everything else.
    pub marks: Marks,
    /// Things light up under the pointer (not during a drag).
    pub hover: bool,
    /// The pointer while something is held.
    pub holding: Option<CursorStyle>,
}

/// What lies under the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Clip(ClipId, Zone),
    /// A transition, or the end of it that can be dragged there.
    Chip(TransitionId, Option<Edge>),
}

impl LanesPaint {
    /// What lies at `p`, in the lanes' coordinates: a chip before the clips under it, and a
    /// clip's edges before its body. Nothing on a locked track.
    pub fn target(&self, p: Point<Pixels>) -> Option<Target> {
        let at = (f32::from(p.x), f32::from(p.y));
        let chip = self
            .chips
            .iter()
            .filter(|c| c.interactive)
            .find_map(|c| Some(Target::Chip(c.id, c.at.hit(at, c.grabs)?)));
        if chip.is_some() {
            return chip;
        }
        if let Some(zone) = self.zone(p) {
            return Some(Target::Clip(zone.clip, zone.zone));
        }
        let mut clips = self.clips.iter().rev();
        let clip = clips.find(|c| c.interactive && c.bounds.contains(&p))?;
        Some(Target::Clip(clip.id, Zone::Body))
    }

    /// The edge zone at `p`.
    fn zone(&self, p: Point<Pixels>) -> Option<&EdgeZone> {
        self.zones.iter().find(|z| z.area.contains(&p))
    }

    /// The edge zone the pointer is over, unless a chip or another drag has it: what a tooltip
    /// is about.
    pub fn hovered_zone(&self, p: Point<Pixels>) -> Option<&EdgeZone> {
        match self.target(p) {
            Some(Target::Clip(..)) if self.hover => self.zone(p),
            _ => None,
        }
    }
}

/// The lanes' hitbox: presses and hover count only where nothing (a menu, a dialog) covers
/// them. What is under the pointer inside it comes from [`LanesPaint::target`].
pub(super) struct LaneHits {
    area: Hitbox,
}

impl LaneHits {
    fn target(&self, painted: &LanesPaint, window: &Window) -> Option<Target> {
        self.area
            .is_hovered(window)
            .then(|| painted.target(window.mouse_position() - self.area.bounds.origin))
            .flatten()
    }
}

/// Asks for the frames of pending clip heads once they are on screen.
pub(super) struct Promote {
    pub heads: crate::library::ThumbnailQueue<HeadKey>,
    pub posters: crate::library::ThumbnailQueue,
}

pub(super) fn offset(b: Bounds<Pixels>, by: Point<Pixels>) -> Bounds<Pixels> {
    Bounds::new(b.origin + by, b.size)
}

pub(super) fn prepaint_lanes(bounds: Bounds<Pixels>, window: &mut Window) -> LaneHits {
    LaneHits {
        area: window.insert_hitbox(bounds, HitboxBehavior::Normal),
    }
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
        hits.target(painted, window)
    } else {
        None
    };
    let mut font = window.text_style().font();
    font.weight = FontWeight::MEDIUM;
    let visible = window.content_mask().bounds;
    for clip in &painted.clips {
        let b = offset(clip.bounds, o);
        let border = if clip.selected {
            colors.accent
        } else if matches!(hovered, Some(Target::Clip(id, _)) if id == clip.id) {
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
            clip.decor.paint(inner, window, cx);
            if let Some(label) = &clip.label {
                let room = inner.size.width - px(12. + clip.decor.label_inset());
                paint_text(
                    label,
                    point(
                        inner.origin.x + px(6. + clip.decor.before_label()),
                        inner.origin.y,
                    ),
                    room,
                    (px(TEXT_XS), px(LABEL_H)),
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
            if let Some(wave) = &clip.wave {
                wave.paint(inner, o.x, window);
            }
            if let Some(fades) = &clip.fades {
                fades.paint(inner, o.x, window);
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
    for chip in &painted.chips {
        let hovered = matches!(hovered, Some(Target::Chip(id, _)) if id == chip.id);
        paint_chip(chip, hovered, &painted.chip_colors, o, window, cx);
    }
    for row in painted.rows.iter().filter(|r| r.locked) {
        window.paint_quad(fill(row_bounds(row), colors.veil));
    }
    // What a press would move lights up: cursors can't tell a ripple from a trim everywhere.
    if let Some(Target::Clip(id, on)) = hovered
        && let Some(zone) = painted.zones.iter().find(|z| (z.clip, z.zone) == (id, on))
    {
        let ripples = painted.ripple && on != Zone::Roll;
        let color = if ripples { colors.accent } else { colors.text };
        for bar in zone.bars() {
            window.paint_quad(fill(offset(bar, o), color));
        }
    }
    painted.marks.paint(bounds, window, cx);

    if let Some(target) = hovered {
        let cursor = match target {
            Target::Clip(_, zone) => zones::cursor(zone, painted.ripple),
            Target::Chip(_, Some(_)) => CursorStyle::ResizeLeftRight,
            Target::Chip(_, None) => CursorStyle::PointingHand,
        };
        window.set_cursor_style(cursor, &hits.area);
    }

    if let Some(cursor) = painted.holding {
        window.set_cursor_style(cursor, &hits.area);
    }

    let hits = Rc::new(hits);
    // One handler for every press: a chip is selected, an edge trims, a clip moves (Right: its
    // menu), empty lane space scrubs like the ruler.
    {
        let hits = Rc::clone(&hits);
        let painted = Rc::clone(painted);
        let ws = ws.clone();
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hits.area.is_hovered(window) {
                return;
            }
            let target = painted.target(e.position - hits.area.bounds.origin);
            let handled = ws
                .update(cx, |this, cx| this.lane_pressed(target, e, window, cx))
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });
    }
    // The outline follows the pointer: redraw the lanes when it moves onto something else.
    if painted.hover {
        let view = window.current_view();
        let painted = Rc::clone(painted);
        let ws = ws.clone();
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture || e.pressed_button.is_some() {
                return;
            }
            // A key let go while another window had the keyboard was not reported.
            let swap = e.modifiers.secondary(cx);
            let turned = swap != painted.swap && hits.area.is_hovered(window);
            if turned {
                let _ = ws.update(cx, |this, _| this.tl.edit.swap = swap);
            }
            if turned || hits.target(&painted, window) != hovered {
                cx.notify(view);
            }
        });
    }
}

/// `text` at `origin` in a line (font size, line height), cut with an ellipsis to `room`.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_text(
    text: &SharedString,
    origin: Point<Pixels>,
    room: Pixels,
    (size, line_h): (Pixels, Pixels),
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
    let _ = line.paint(origin, line_h, TextAlign::Left, None, window, cx);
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

    /// All of a long film in view: what is painted depends on the pixels, not on the clips.
    #[test]
    fn clips_in_one_pixel_are_painted_once() {
        let rate = FrameRate::FPS_24;
        let mut scale = TimeScale::new(rate);
        let shot = Time::from_secs_int(3);
        let painted = |scale: &TimeScale, clips: i64, special: i64| {
            let mut pixel = LanePixel::default();
            let shown = |i: &i64| {
                let start = Time::from_secs_int(3 * i);
                clip_box(scale, start, shot, TrackKind::Video, 1275.0, VIDEO_ROW)
                    .is_some_and(|b| !pixel.covers(&b, *i == special, [false; 3]))
            };
            (0..clips).filter(shown).collect::<Vec<_>>()
        };
        scale.fit(Time::from_secs_int(3 * 5000), 1275.0);
        let all = painted(&scale, 5000, 2501);
        assert!((1200..=1280).contains(&all.len()), "{}", all.len());
        assert!(all.contains(&2501), "a selected one shows");
        let px = |i: i64| scale.x_of(Time::from_secs_int(3 * i)).round();
        let over = all.iter().find(|i| **i > 2501 && px(**i) == px(2501));
        assert_eq!(over, None, "and is not painted over");
        // Clips with a pixel of their own all show.
        scale.fit(Time::from_secs_int(3 * 300), 1275.0);
        assert_eq!(painted(&scale, 300, 0).len(), 300);
    }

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

    /// A clip that starts or ends off screen is cut at the lanes' edge, and its box says so:
    /// that side is not an edge to trim.
    #[test]
    fn boxes_know_which_edges_are_real() {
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
    }
}
