//! Fades on the timeline's clips: the ramps drawn over a clip whose picture or sound fades, and
//! the handles that change them.
//!
//! The ramps are painted with the clips. The handles show on the clip under the pointer and on
//! selected ones, as a few elements over the painted lanes; they lie on the label strip, where
//! they take the press from the edge's trim zone. A drag previews like a level's
//! ([`Workspace::show_live`]) and becomes one undo step on release.

use std::cell::Cell;
use std::f32::consts::FRAC_PI_2;

use fc_core::{ClipId, Rounding, Time};
use fc_timeline::{Clip, Edge, Edit, TrackKind};
use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, Hsla, MouseButton, MouseDownEvent,
    MouseMoveEvent, PathBuilder, Pixels, Point, SharedString, Window, div, point, prelude::*, px,
};

use super::TEXT_TINY;
use super::timeline::LABEL_H;
use super::tooltip;
use crate::levels;
use crate::theme::{Theme, mono_font};
use crate::timecode::copy_time;
use crate::timescale::{TimeScale, snap_to};
use crate::workspace::Workspace;

/// Narrower clips have no handles.
const MIN_CLIP: f64 = 48.0;
const HANDLE: f32 = 7.0;
/// What takes the press: wider than the handle, as high as the label strip.
const HIT_W: f32 = 11.0;
/// A handle's middle stays this far inside its clip.
const INSET: f64 = 4.0;
/// Steps of the curve a sound's fade is drawn with.
const CURVE: usize = 8;

/// A clip's fades as they play. `None` at an edge with a transition, which replaces its fade.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ClipFades {
    pub fade_in: Option<Time>,
    pub fade_out: Option<Time>,
}

impl ClipFades {
    /// Of `clip` on a track of `kind`, with transitions at the edges `joined` says (see
    /// `Track::joined`); `None` for a title this build can't read.
    pub fn of(clip: &Clip, kind: TrackKind, joined: (bool, bool)) -> Option<ClipFades> {
        let (fade_in, fade_out) = levels::fades(clip, kind)?;
        Some(ClipFades {
            fade_in: (!joined.0).then_some(fade_in),
            fade_out: (!joined.1).then_some(fade_out),
        })
    }
}

/// One edge's fade in the lanes.
#[derive(Debug, Clone, Copy, PartialEq)]
struct EdgeFade {
    length: Time,
    /// Where the fade is over (in) or begins (out).
    x: f64,
    /// The middle of the handle; `None` on a clip too narrow for one.
    handle: Option<f32>,
}

/// A clip's fades, placed for one rebuild of the lanes. In the lanes' logical pixels.
#[derive(Debug, Clone)]
pub(crate) struct FadePaint {
    clip: ClipId,
    /// The clip's own edges, on screen or not.
    start: f64,
    end: f64,
    fade_in: Option<EdgeFade>,
    fade_out: Option<EdgeFade>,
    /// Sound fades along a quarter sine, pictures in a straight line.
    curved: bool,
    line: Hsla,
    shade: Hsla,
}

impl FadePaint {
    /// For a clip from `start` lasting `duration`.
    pub fn new(
        clip: ClipId,
        fades: &ClipFades,
        kind: TrackKind,
        (start, duration): (Time, Time),
        scale: &TimeScale,
        theme: &Theme,
    ) -> FadePaint {
        let (from, width) = (scale.x_of(start), scale.width_of(duration));
        let to = from + width;
        let edge = |length: Time, x: f64| EdgeFade {
            length,
            x,
            handle: (width >= MIN_CLIP).then(|| x.clamp(from + INSET, to - INSET) as f32),
        };
        FadePaint {
            clip,
            start: from,
            end: to,
            fade_in: fades.fade_in.map(|f| edge(f, from + scale.width_of(f))),
            fade_out: fades.fade_out.map(|f| edge(f, to - scale.width_of(f))),
            curved: kind == TrackKind::Audio,
            line: theme.overlay_line,
            shade: theme.sunken.opacity(0.5),
        }
    }

    /// Whether there is room for a handle: not on the thousands of clips of a long film in view.
    pub fn has_handles(&self) -> bool {
        self.edges()
            .iter()
            .any(|(_, fade)| fade.is_some_and(|f| f.handle.is_some()))
    }

    /// The right side of the fade in's handle.
    pub fn first_handle(&self) -> Option<f32> {
        self.fade_in?.handle.map(|x| x + HANDLE / 2.0)
    }

    /// The fades with their edges, in the order their handles are drawn. Where the two handles
    /// meet, the longer fade's is on top: it has room to move, the other may have none.
    fn edges(&self) -> [(Edge, Option<EdgeFade>); 2] {
        let mut edges = [(Edge::In, self.fade_in), (Edge::Out, self.fade_out)];
        edges.sort_by_key(|(_, fade)| fade.map(|f| f.length));
        edges
    }

    /// The ramps to draw: from the silent (or clear) end to the full one.
    fn ramps(&self) -> impl Iterator<Item = (f64, f64)> {
        let ramp = |fade: Option<EdgeFade>, edge: f64| {
            fade.filter(|f| f.length > Time::ZERO).map(|f| (edge, f.x))
        };
        [
            ramp(self.fade_in, self.start),
            ramp(self.fade_out, self.end),
        ]
        .into_iter()
        .flatten()
    }

    /// Points of a ramp: how far along it, and the level there.
    fn curve(&self) -> Vec<(f32, f32)> {
        if !self.curved {
            return vec![(0.0, 0.0), (1.0, 1.0)];
        }
        (0..=CURVE)
            .map(|i| i as f32 / CURVE as f32)
            .map(|t| (t, (t * FRAC_PI_2).sin()))
            .collect()
    }

    /// Paints the ramps into `inner`, the clip inside its border, of lanes that start at
    /// `lanes_x`: a line, and a shade over what it takes away. The name above stays clear.
    pub fn paint(&self, inner: Bounds<Pixels>, lanes_x: Pixels, window: &mut Window) {
        let top = inner.top() + px(LABEL_H);
        let height = inner.bottom() - top;
        let seen = |x: f64| lanes_x + px(x as f32);
        for (from, to) in self.ramps() {
            let (left, right) = (seen(from.min(to)), seen(from.max(to)));
            if height <= px(0.) || right < inner.left() || left > inner.right() {
                continue;
            }
            let at = |(t, level): (f32, f32)| {
                let x = from + (to - from) * f64::from(t);
                point(seen(x), inner.bottom() - height * level)
            };
            let points: Vec<Point<Pixels>> = self.curve().into_iter().map(at).collect();
            let mut shade = PathBuilder::fill();
            shade.move_to(point(seen(from), top));
            for p in &points {
                shade.line_to(*p);
            }
            shade.close();
            let mut line = PathBuilder::stroke(px(1.));
            line.move_to(points[0]);
            for p in &points[1..] {
                line.line_to(*p);
            }
            for (path, color) in [(shade, self.shade), (line, self.line)] {
                // Nothing to fill: a ramp squeezed to less than a pixel.
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            }
        }
    }
}

/// How long the fade at `edge` of a clip is with its handle at `at`; below zero outside it.
fn length_at(clip: &Clip, edge: Edge, at: Time) -> Time {
    match edge {
        Edge::In => at - clip.timeline_start,
        Edge::Out => clip.timeline_end() - at,
    }
}

/// The edit that makes the fade at `edge` of `clip` `length` long, inside the clip and up to
/// the other one.
fn set_fade(clip: &Clip, kind: TrackKind, edge: Edge, length: Time) -> Option<Edit> {
    let now = levels::fades(clip, kind)?;
    let (fade_in, fade_out) = levels::with_fade(now, edge, length, clip.duration);
    levels::set_fades(clip, kind, fade_in, fade_out)
}

/// A handle being dragged.
#[derive(Debug, Clone)]
pub struct FadeDrag {
    clip: ClipId,
    edge: Edge,
    /// From the handle's place to the pointer when it was pressed.
    grab: f64,
    edit: Option<Edit>,
}

/// The handles between frames.
#[derive(Debug, Default)]
pub struct FadeHandles {
    /// Whether the pointer is over the lanes, and the clip that was under it when they were
    /// last rebuilt: a scroll moves the clips under a pointer at rest.
    inside: Cell<bool>,
    hovered: Cell<Option<ClipId>>,
    pub(crate) drag: Option<FadeDrag>,
}

/// The clip whose box is at `at`, in the lanes' coordinates.
fn clip_at(clips: &[(Bounds<Pixels>, FadePaint)], at: Point<Pixels>) -> Option<ClipId> {
    let (_, fades) = clips.iter().find(|(b, _)| b.contains(&at))?;
    Some(fades.clip)
}

impl FadeHandles {
    /// A handle is being dragged.
    pub fn is_held(&self) -> bool {
        self.drag.is_some()
    }

    /// What the lanes show of a drag. The pointer going from clip to clip redraws them itself.
    pub fn key(&self) -> Option<(ClipId, bool)> {
        self.drag.as_ref().map(|d| (d.clip, d.edge == Edge::In))
    }
}

impl Workspace {
    /// The handles over the painted lanes: `clips` are those that take presses and have room for
    /// handles, with their boxes and fades.
    pub(crate) fn fade_handles(
        &self,
        clips: Vec<(Bounds<Pixels>, FadePaint)>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.global::<Theme>().clone();
        let state = &self.levels.handles;
        let lanes = self.tl.lanes.get();
        let hovered = state
            .inside
            .get()
            .then(|| clip_at(&clips, window.mouse_position() - lanes.origin))
            .flatten();
        state.hovered.set(hovered);
        let dragged = state.drag.as_ref().map(|d| (d.clip, d.edge));
        let mut handles = Vec::new();
        for (bounds, fades) in &clips {
            let shown = match dragged {
                Some((clip, _)) => clip == fades.clip,
                None => {
                    self.tl.drag.is_none()
                        && (hovered == Some(fades.clip) || self.selection.contains_clip(fades.clip))
                }
            };
            if !shown {
                continue;
            }
            for (edge, fade) in fades.edges() {
                let Some((fade, x)) = fade.and_then(|f| Some((f, f.handle?))) else {
                    continue;
                };
                if px(x) < bounds.left() || px(x) > bounds.right() {
                    continue; // off screen
                }
                let held = dragged == Some((fades.clip, edge));
                let hit = (x - HIT_W / 2.0).clamp(fades.start as f32, fades.end as f32 - HIT_W);
                handles.push(self.fade_handle(
                    fades.clip,
                    edge,
                    fade.length,
                    point(px(hit), bounds.top()),
                    px(x - hit),
                    held,
                    &theme,
                    cx,
                ));
            }
        }
        // The pointer going from clip to clip redraws only the lanes.
        let view = window.current_view();
        let lanes = self.tl.lanes.clone();
        let origin = lanes.get().origin;
        div()
            .id("fade-handles")
            .absolute()
            .inset_0()
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _, cx| {
                let state = &this.levels.handles;
                state.inside.set(true);
                let over = clip_at(&clips, e.position - origin);
                if e.pressed_button.is_none() && over != state.hovered.get() {
                    App::notify(cx, view);
                }
            }))
            .on_hover(cx.listener(move |this, inside: &bool, window, cx| {
                // Onto a handle is not off the clip.
                if *inside || lanes.get().contains(&window.mouse_position()) {
                    return;
                }
                let state = &this.levels.handles;
                state.inside.set(false);
                if state.hovered.get().is_some() {
                    App::notify(cx, view);
                }
            }))
            .children(handles)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn fade_handle(
        &self,
        clip: ClipId,
        edge: Edge,
        length: Time,
        at: Point<Pixels>,
        middle: Pixels,
        held: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = match edge {
            Edge::In => "Fade in",
            Edge::Out => "Fade out",
        };
        let length = copy_time(length, self.rate());
        let readout = held.then(|| {
            div()
                .absolute()
                .top(px(1.))
                // Toward the middle of the clip, where there is room.
                .map(|d| match edge {
                    Edge::In => d.left(px(HIT_W + 2.)),
                    Edge::Out => d.right(px(HIT_W + 2.)),
                })
                .h(px(LABEL_H - 2.))
                .px(px(4.))
                .flex()
                .items_center()
                .rounded(px(3.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.bar)
                .font(mono_font())
                .text_size(px(TEXT_TINY))
                .text_color(theme.text)
                .whitespace_nowrap()
                .child(length.clone())
        });
        let side = match edge {
            Edge::In => "in",
            Edge::Out => "out",
        };
        div()
            .id(SharedString::from(format!("fade-{side}-{clip}")))
            .absolute()
            .left(at.x)
            .top(at.y)
            .w(px(HIT_W))
            .h(px(LABEL_H))
            // The clip's own trim zone and body are under it; the wheel still scrolls the lanes.
            // Held, it follows the pointer and must not keep the window from seeing it move.
            .when(!held, |d| d.block_mouse_except_scroll())
            .cursor(CursorStyle::ResizeLeftRight)
            .child(
                div()
                    .absolute()
                    .left(middle - px(HANDLE / 2.))
                    .top(px((LABEL_H - HANDLE) / 2.))
                    .size(px(HANDLE))
                    .rounded(px(2.))
                    .border_1()
                    .border_color(theme.sunken)
                    .bg(if held { theme.accent } else { theme.clip_text }),
            )
            .children(readout)
            .when(!held, |d| {
                d.tooltip(tooltip(
                    format!("{name} {length} \u{b7} drag to change, double-click to remove"),
                    None,
                ))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.press_fade(clip, edge, e, cx);
                    cx.stop_propagation();
                }),
            )
            // A click that ends before the handle was drawn as held.
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.end_fade(true, cx);
                }),
            )
            .into_any_element()
    }

    /// `x` in the window as a position in the lanes.
    fn fade_x(&self, x: Pixels) -> f64 {
        f64::from(f32::from(x - self.tl.lanes.get().left()))
    }

    fn press_fade(&mut self, id: ClipId, edge: Edge, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let seq = self.sequence();
        let Some((clip, track)) = seq.clip(id).zip(seq.track_of(id)) else {
            return;
        };
        let Some((fade_in, fade_out)) = levels::fades(clip, track.kind()) else {
            return;
        };
        if e.click_count == 2 {
            if let Some(edit) = set_fade(clip, track.kind(), edge, Time::ZERO) {
                self.apply_edit(edit, cx);
            }
            return;
        }
        let end = match edge {
            Edge::In => clip.timeline_start + fade_in,
            Edge::Out => clip.timeline_end() - fade_out,
        };
        let grab = self.fade_x(e.position.x) - self.tl.scale.x_of(end);
        self.select_clip(id, false, cx);
        self.levels.handles.drag = Some(FadeDrag {
            clip: id,
            edge,
            grab,
            edit: None,
        });
        cx.notify();
    }

    /// The pointer moved to `x` (in the window) with a handle held; `alt` turns snapping off.
    pub(crate) fn drag_fade(&mut self, x: Pixels, alt: bool, cx: &mut Context<Self>) {
        let Some(d) = self.levels.handles.drag.clone() else {
            return;
        };
        let seq = self.sequence();
        let Some((clip, track)) = seq.clip(d.clip).zip(seq.track_of(d.clip)) else {
            self.end_fade(false, cx);
            return;
        };
        let mut at = self
            .tl
            .scale
            .time_at_x(self.fade_x(x) - d.grab, Rounding::Nearest);
        if self.tl.snapping && !alt {
            at = snap_to(at, &[self.playhead], self.snap_threshold()).0;
        }
        let edit = set_fade(clip, track.kind(), d.edge, length_at(clip, d.edge, at));
        if let Some(drag) = &mut self.levels.handles.drag {
            drag.edit = edit.clone();
        }
        self.show_live(edit, cx);
    }

    /// Lets go of the handle: one undo step with `apply`, else as if nothing had happened.
    /// Whether one was held.
    pub(crate) fn end_fade(&mut self, apply: bool, cx: &mut Context<Self>) -> bool {
        let Some(d) = self.levels.handles.drag.take() else {
            return false;
        };
        self.finish_live(d.edit.filter(|_| apply), cx);
        true
    }
}

#[cfg(test)]
mod tests {
    use fc_core::FrameRate;
    use fc_timeline::{Gain, NewClip, Opacity, Project, TransitionKind, TransitionSpec};

    use gpui::size;

    use super::*;
    use fc_timeline::Track;

    fn frames(n: i64) -> Time {
        FrameRate::FPS_24.time_of_frame(n)
    }

    /// Two 100-frame clips next to each other on a track of `kind`.
    fn project(kind: TrackKind) -> (Project, [ClipId; 2]) {
        let mut project = Project::new();
        let media = project.add_media("a.mov");
        project.add_sequence("Main", FrameRate::FPS_24);
        let add = Edit::AddTrack { kind, index: None };
        let track = project.apply(0, add).unwrap().track.unwrap();
        let clips = [0, 1].map(|_| {
            let edit = Edit::Append {
                tracks: vec![track],
                clip: NewClip::new(media, frames(50), frames(100)),
            };
            project.apply(0, edit).unwrap().clips[0]
        });
        (project, clips)
    }

    fn of(project: &Project, id: ClipId) -> (&Clip, &Track) {
        let seq = project.sequence(0).unwrap();
        (seq.clip(id).unwrap(), seq.track_of(id).unwrap())
    }

    /// 4 pixels per frame, scrolled 10 frames in.
    fn scale() -> TimeScale {
        TimeScale {
            scroll_frames: 10.0,
            ..TimeScale::new(FrameRate::FPS_24)
        }
    }

    fn paint(fades: &ClipFades, kind: TrackKind, from: i64, len: i64) -> FadePaint {
        let span = (frames(from), frames(len));
        FadePaint::new(ClipId(1), fades, kind, span, &scale(), &Theme::dark())
    }

    #[test]
    fn handles_sit_where_the_fades_end_and_inside_the_clip() {
        let fades = ClipFades {
            fade_in: Some(frames(12)),
            fade_out: Some(Time::ZERO),
        };
        let p = paint(&fades, TrackKind::Video, 20, 100);
        assert_eq!(p.fade_in.unwrap().handle, Some(40.0 + 48.0));
        assert_eq!(p.fade_out.unwrap().handle, Some(440.0 - 4.0));
        assert_eq!(p.ramps().collect::<Vec<_>>(), [(40.0, 88.0)]);
        assert!(p.has_handles());
        // A clip narrower than 48 px has none, but still shows its fade.
        let p = paint(&fades, TrackKind::Video, 20, 11);
        assert_eq!(p.fade_in.unwrap().handle, None);
        assert!(!p.has_handles());
        assert_eq!(p.ramps().count(), 1);
        assert!(
            paint(&fades, TrackKind::Video, 20, 12)
                .fade_in
                .unwrap()
                .handle
                .is_some()
        );
    }

    /// A fade over the whole clip ends where the other edge's handle is: it can still be
    /// taken back.
    #[test]
    fn a_fade_over_the_whole_clip_keeps_its_handle_on_top() {
        for (fade_in, fade_out, top) in [(100, 0, Edge::In), (0, 100, Edge::Out)] {
            let fades = ClipFades {
                fade_in: Some(frames(fade_in)),
                fade_out: Some(frames(fade_out)),
            };
            let p = paint(&fades, TrackKind::Audio, 20, 100);
            assert_eq!(p.fade_in.unwrap().handle, p.fade_out.unwrap().handle);
            assert_eq!(p.edges()[1].0, top);
        }
    }

    #[test]
    fn the_clip_under_the_pointer_is_found_in_the_lanes() {
        let fades = ClipFades {
            fade_in: Some(Time::ZERO),
            fade_out: None,
        };
        let at = |left, top| Bounds::new(point(px(left), px(top)), size(px(100.), px(40.)));
        let clip = |id| FadePaint {
            clip: ClipId(id),
            ..paint(&fades, TrackKind::Video, 20, 25)
        };
        let clips = [(at(0., 3.), clip(1)), (at(101., 3.), clip(2))];
        let over = |x, y| clip_at(&clips, point(px(x), px(y)));
        assert_eq!(over(50., 10.), Some(ClipId(1)));
        assert_eq!(over(150., 10.), Some(ClipId(2)));
        assert_eq!((over(100.5, 10.), over(50., 50.)), (None, None));
    }

    #[test]
    fn a_transition_takes_the_place_of_its_edge() {
        let (mut project, [a, b]) = project(TrackKind::Audio);
        let gain = Gain::new(0.0).with_fades(frames(5), frames(6));
        for clip in [a, b] {
            project.apply(0, Edit::SetGain { clip, gain }).unwrap();
        }
        let fades = |project: &Project, id| {
            let (clip, track) = of(project, id);
            let f = ClipFades::of(clip, track.kind(), track.joined(clip.id)).unwrap();
            (f.fade_in, f.fade_out)
        };
        assert_eq!(fades(&project, a), (Some(frames(5)), Some(frames(6))));
        let edit = Edit::AddTransition {
            clip: a,
            transition: TransitionSpec::new(TransitionKind::CrossDissolve, frames(10)),
            with_linked: false,
        };
        project.apply(0, edit).unwrap();
        assert_eq!(fades(&project, a), (Some(frames(5)), None));
        assert_eq!(fades(&project, b), (None, Some(frames(6))));
    }

    /// The ramp over a sound follows the mixer's curve, over a picture a straight line.
    #[test]
    fn ramps_have_the_shape_of_the_fade() {
        let fades = ClipFades {
            fade_in: Some(frames(8)),
            fade_out: None,
        };
        let straight = paint(&fades, TrackKind::Video, 20, 100).curve();
        assert_eq!(straight, [(0.0, 0.0), (1.0, 1.0)]);
        let curve = paint(&fades, TrackKind::Audio, 20, 100).curve();
        assert_eq!((curve[0], curve[CURVE].0), ((0.0, 0.0), 1.0));
        let middle = curve[CURVE / 2];
        assert_eq!(middle.0, 0.5);
        assert!((middle.1 - 0.707).abs() < 1e-3);
        assert!((curve[CURVE].1 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_handle_stops_at_the_clip_and_at_the_other_fade() {
        let (project, [_, b]) = project(TrackKind::Video);
        let (clip, _) = of(&project, b);
        let at = |edge, n| {
            let fades = (frames(30), frames(30));
            let length = length_at(clip, edge, frames(n));
            let (fade_in, fade_out) = levels::with_fade(fades, edge, length, clip.duration);
            match edge {
                Edge::In => fade_in,
                Edge::Out => fade_out,
            }
        };
        assert_eq!(at(Edge::In, 112), frames(12));
        assert_eq!(at(Edge::In, 90), Time::ZERO);
        assert_eq!(at(Edge::In, 199), frames(70));
        assert_eq!(at(Edge::Out, 188), frames(12));
        assert_eq!(at(Edge::Out, 230), Time::ZERO);
        assert_eq!(at(Edge::Out, 0), frames(70));
    }

    #[test]
    fn a_drag_keeps_the_level_and_the_other_fade() {
        let (mut project, [a, _]) = project(TrackKind::Video);
        let opacity = Opacity::new(0.5).with_fades(frames(5), frames(6));
        project
            .apply(0, Edit::SetOpacity { clip: a, opacity })
            .unwrap();
        let set = |project: &Project, edge, n| {
            let (clip, track) = of(project, a);
            set_fade(clip, track.kind(), edge, frames(n))
        };
        assert!(set(&project, Edge::In, 5).is_none(), "nothing changes");
        for (edge, n, want) in [
            (Edge::In, 20, (20, 6)),
            (Edge::Out, 95, (20, 80)),
            (Edge::In, 0, (0, 80)),
        ] {
            let edit = set(&project, edge, n).unwrap();
            project.apply(0, edit).unwrap();
            let o = of(&project, a).0.opacity();
            let want = (frames(want.0), frames(want.1));
            assert_eq!((o.value, (o.fade_in, o.fade_out)), (0.5, want));
        }
    }
}
