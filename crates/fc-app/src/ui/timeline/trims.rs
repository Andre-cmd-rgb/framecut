//! Trimming: the Select and Trim modes, what a press on an edge takes hold of, and the
//! keyboard's trims. Every trim is one edit of the model, so one undo step; what the model
//! refuses is said in the status bar and changes nothing.

use fc_core::{ClipId, Rounding, Time, TrackId};
use fc_timeline::{Edge, Edit, Sequence, TrackKind, TransitionSpec};
use gpui::{
    AnyElement, Context, CursorStyle, IntoElement, ModifiersChangedEvent, MouseDownEvent,
    ParentElement, Styled, Window, div, prelude::*, px,
};

use super::TimelineDrag;
use super::edge::{EdgeKind, duration_step, edge_time, moved};
use super::paint::LanesPaint;
use super::zones::{self, Zone};
use crate::commands::{self, Command, command_for};
use crate::icons::Icon;
use crate::selection::{EditSide, TimelineSelection, next_clip};
use crate::theme::Theme;
use crate::transitions::nearest_cut;
use crate::ui::{icon, segmented, tooltip};
use crate::workspace::{ViewerMode, Workspace, one_per_group, one_step};

/// What dragging a clip and its edges does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EditMode {
    /// Clips move; edges trim and leave the rest where it is.
    #[default]
    Select,
    /// Frames slip inside clips; edges ripple, so later clips follow.
    Trim,
}

/// What a nudge comes to: the edit, and the edge to show in the viewer after it.
#[derive(Debug, Clone, PartialEq)]
struct Nudge {
    edit: Edit,
    kind: Option<EdgeKind>,
}

/// The edit that moves what is selected by `frames` (later when positive). `None`: nothing is
/// selected that a nudge moves.
fn nudge(
    seq: &Sequence,
    selection: &TimelineSelection,
    mode: EditMode,
    frames: i64,
    with_linked: bool,
) -> Option<Nudge> {
    let rate = seq.frame_rate();
    let of_edge = |kind: EdgeKind| {
        let edit = kind.edit(frames, kind.time(seq)?, rate, with_linked)?;
        let kind = Some(kind);
        Some(Nudge { edit, kind })
    };
    match selection {
        TimelineSelection::None => None,
        &TimelineSelection::EditPoint { clip, side } => of_edge(match side {
            EditSide::Both => EdgeKind::Roll { clip },
            EditSide::Out | EditSide::In => EdgeKind::Trim {
                clip,
                edge: if side == EditSide::Out {
                    Edge::Out
                } else {
                    Edge::In
                },
                ripple: mode == EditMode::Trim,
            },
        }),
        TimelineSelection::Clips(clips) => {
            let clips = one_per_group(seq, with_linked, clips.iter().copied());
            if mode == EditMode::Trim {
                if let &[clip] = clips.as_slice() {
                    return of_edge(EdgeKind::Slip { clip });
                }
                let slips = seq.clips_of(&clips).into_iter().filter_map(|(_, c)| {
                    let slip = EdgeKind::Slip { clip: c.id };
                    slip.edit(frames, c.timeline_start, rate, with_linked)
                });
                let edit = one_step(slips.collect())?;
                return Some(Nudge { edit, kind: None });
            }
            // The ones in front first, so that clips that touch don't run into each other.
            let mut clips = seq.clips_of(&clips);
            clips.sort_by_key(|(_, c)| c.timeline_start);
            if frames > 0 {
                clips.reverse();
            }
            let alone = clips.len() == 1;
            let moves = clips.into_iter().map(|(_, c)| Edit::Move {
                clip: c.id,
                // One clip lands on the frame grid; several keep their distances.
                to: if alone {
                    moved(c.timeline_start, frames, rate)
                } else {
                    c.timeline_start + rate.time_of_frame(frames)
                },
                track: None,
                with_linked,
            });
            let edit = one_step(moves.collect())?;
            Some(Nudge { edit, kind: None })
        }
        &TimelineSelection::Transition(id) => {
            let spec = seq.transition(id)?.spec();
            // One nudge is the shortest change that keeps whole frames on each side; the
            // long one is ten frames for every transition.
            let change = match frames.abs() {
                1 => duration_step(spec.alignment),
                _ => LONG_DURATION_NUDGE,
            };
            let edit = Edit::SetTransition {
                transition: id,
                spec: TransitionSpec {
                    duration: spec.duration + rate.time_of_frame(change * frames.signum()),
                    ..spec
                },
                with_linked,
            };
            Some(Nudge { edit, kind: None })
        }
    }
}

/// Frames a clip or an edge moves by with Shift, and those a transition's duration changes by.
const LONG_NUDGE: i64 = 5;
const LONG_DURATION_NUDGE: i64 = 10;

/// The edit point at `at` to select when the playhead lands there: on `track` if it has an
/// edge there, else on the first track from the top that does. The same `side` as before, or
/// the one there is where nothing touches.
fn edit_point_at(
    seq: &Sequence,
    track: Option<TrackId>,
    at: Time,
    side: EditSide,
) -> Option<TimelineSelection> {
    let on = |track: &fc_timeline::Track| {
        let clips = track.clips();
        let before = clips.iter().find(|c| c.timeline_end() == at);
        let after = clips.iter().find(|c| c.timeline_start == at);
        let (clip, side) = match (before, after) {
            (None, None) => return None,
            (Some(a), Some(_)) if side == EditSide::Both => (a, EditSide::Both),
            (_, Some(b)) if side == EditSide::In || before.is_none() => (b, EditSide::In),
            (Some(a), _) => (a, EditSide::Out),
            (None, Some(b)) => (b, EditSide::In),
        };
        Some(TimelineSelection::EditPoint {
            clip: clip.id,
            side,
        })
    };
    let video: Vec<_> = seq.tracks_of(TrackKind::Video).collect();
    track
        .and_then(|t| on(seq.track(t)?))
        .or_else(|| video.into_iter().rev().find_map(on))
        .or_else(|| seq.tracks_of(TrackKind::Audio).find_map(on))
}

/// The clip a trim to `at` means: the one there on track `focus`, unless another clip there is
/// selected and that one isn't.
fn clip_to_trim(
    seq: &Sequence,
    selection: &TimelineSelection,
    focus: Option<TrackId>,
    at: Time,
) -> Option<ClipId> {
    let focused = focus.and_then(|t| seq.track(t)?.clip_at(at)).map(|c| c.id);
    if focused.is_some_and(|c| selection.contains_clip(c)) {
        return focused;
    }
    let mut there = seq.tracks().filter_map(|t| t.clip_at(at)).map(|c| c.id);
    let selected = there.find(|c| selection.contains_clip(*c));
    selected.or(focused)
}

impl Workspace {
    /// The two modes, at the left of the timeline's header.
    pub(super) fn mode_switch(
        &self,
        theme: &Theme,
        mac: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let choice = |id: &'static str,
                      glyph: Icon,
                      mode: EditMode,
                      tip: &'static str,
                      command: Option<&'static Command>| {
            let active = self.tl.edit.mode == mode;
            let hover = theme.hover;
            let color = if active { theme.text } else { theme.text_muted };
            div()
                .id(id)
                .h(px(20.))
                .w(px(26.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(3.))
                .cursor_pointer()
                .map(|d| {
                    if active {
                        d.bg(theme.active)
                    } else {
                        d.hover(move |s| s.bg(hover))
                    }
                })
                .child(icon(glyph, 14., color))
                .tooltip(tooltip(
                    tip,
                    command.and_then(|c| commands::shortcut(c, mac)),
                ))
                .on_click(cx.listener(move |this, _, _, cx| this.set_edit_mode(mode, cx)))
        };
        segmented(theme)
            .child(choice(
                "tl-select",
                Icon::Pointer,
                EditMode::Select,
                "Select mode",
                command_for::<commands::SelectMode>(),
            ))
            .child(choice(
                "tl-trim",
                Icon::Trim,
                EditMode::Trim,
                "Trim mode: edges ripple, clip bodies slip",
                command_for::<commands::TrimMode>(),
            ))
            .into_any_element()
    }

    fn set_edit_mode(&mut self, mode: EditMode, cx: &mut Context<Self>) {
        if self.tl.edit.mode != mode {
            self.tl.edit.mode = mode;
            cx.notify();
        }
    }

    pub fn select_mode(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.set_edit_mode(EditMode::Select, cx);
    }

    pub fn trim_mode(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.set_edit_mode(EditMode::Trim, cx);
    }

    /// Ctrl (Cmd) turns a trim into a ripple trim and back: the edge under the pointer shows
    /// which it would be now. What is held over the timeline shows what Ctrl and Alt change.
    pub fn trim_modifiers_changed(
        &mut self,
        e: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let swap = e.modifiers.secondary(cx);
        let changed = std::mem::replace(&mut self.tl.edit.swap, swap) != swap;
        let over = self.tl.lanes.get().contains(&window.mouse_position());
        if changed && over && self.tl.drag.is_none() {
            cx.notify();
        }
        if self.tl.drag.as_ref().is_some_and(TimelineDrag::is_held) {
            self.timeline_drag_move(window.mouse_position(), e.modifiers, cx);
        }
    }

    /// The pointer while an edge or the frames of a clip are held.
    pub(super) fn held_cursor(&self) -> Option<CursorStyle> {
        let Some(TimelineDrag::Edge(drag)) = &self.tl.drag else {
            return None;
        };
        Some(match drag.kind {
            EdgeKind::Trim { edge, ripple, .. } => zones::cursor(Zone::Edge(edge), ripple),
            EdgeKind::Roll { .. } | EdgeKind::Slip { .. } | EdgeKind::Transition { .. } => {
                CursorStyle::ResizeLeftRight
            }
        })
    }

    /// What a press on the edge under the pointer would do, as a tooltip over its zone.
    pub(super) fn zone_tip(&self, painted: &LanesPaint, window: &Window) -> Option<AnyElement> {
        if self.menu.is_some() || self.palette.is_some() {
            return None;
        }
        let at = window.mouse_position() - self.tl.lanes.get().origin;
        let zone = painted.hovered_zone(at)?;
        let text = match zone.zone {
            Zone::Body => return None,
            Zone::Roll => "Roll the cut \u{b7} keeps its transition",
            Zone::Edge(_) if self.tl.edit.ripples() => "Ripple trim \u{b7} later clips follow",
            Zone::Edge(_) => "Trim",
        };
        // An element of its own for each zone and each thing it does: the tooltip of the last
        // one goes away.
        let id = format!("{:?} {} {text}", zone.zone, zone.clip.0);
        Some(
            div()
                .id(gpui::SharedString::from(id))
                .absolute()
                .left(zone.area.origin.x)
                .top(zone.area.origin.y)
                .w(zone.area.size.width)
                .h(zone.area.size.height)
                .tooltip(tooltip(text, None))
                .into_any_element(),
        )
    }

    /// A press on an edge or a cut selects it and takes hold of it. With Shift it is a press
    /// on the clip, which joins or leaves the selection.
    pub(super) fn edge_pressed(
        &mut self,
        clip: ClipId,
        zone: Zone,
        e: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        if e.modifiers.shift {
            return self.select_clip(clip, true, cx);
        }
        let ripple = (self.tl.edit.mode == EditMode::Trim) != e.modifiers.secondary(cx);
        let trim = |edge| EdgeKind::Trim { clip, edge, ripple };
        let (side, kind) = match zone {
            Zone::Body => return,
            Zone::Edge(Edge::Out) => (EditSide::Out, trim(Edge::Out)),
            Zone::Edge(Edge::In) => (EditSide::In, trim(Edge::In)),
            Zone::Roll => (EditSide::Both, EdgeKind::Roll { clip }),
        };
        self.select_edit_point(TimelineSelection::EditPoint { clip, side }, cx);
        let mut moving = self.group(clip);
        if zone == Zone::Roll
            && let Some(next) = next_clip(self.sequence(), clip).map(|c| c.id)
        {
            moving.extend(self.group(next));
        }
        self.start_edge(kind, moving, e, cx);
    }

    /// Selects an edit point; the keyboard goes to its track.
    fn select_edit_point(&mut self, point: TimelineSelection, cx: &mut Context<Self>) {
        let Some((clip, _)) = point.edit_point() else {
            return;
        };
        self.selection = point;
        self.focus_track_of(clip, cx);
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        cx.notify();
    }

    /// Where the selected edit point is on the timeline.
    fn selected_edit_time(&self) -> Option<Time> {
        let (clip, side) = self.selection.edit_point()?;
        let edge = match side {
            EditSide::In => Edge::In,
            EditSide::Out | EditSide::Both => Edge::Out,
        };
        edge_time(self.sequence(), clip, edge)
    }

    /// V: selects the cut nearest the playhead on the focus track and goes to it.
    pub fn select_nearest_edit_point(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.live_time(ViewerMode::Timeline);
        let track = self.focus_track();
        let Some((clip, _)) = nearest_cut(self.sequence(), track, at) else {
            let track = track.map(|t| self.track_title(t)).unwrap_or_default();
            return self.show_message(format!("There is no cut on {track}."), true, cx);
        };
        let side = EditSide::Both;
        self.select_edit_point(TimelineSelection::EditPoint { clip, side }, cx);
        self.go_to_edit_point(window, cx);
    }

    /// Moves the playhead to the selected edit point.
    pub fn go_to_edit_point(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(at) = self.selected_edit_time() {
            self.timeline_transport.pause();
            self.set_viewer_mode(ViewerMode::Timeline, cx);
            self.seek_viewer(at, cx);
        }
    }

    /// U: the other side of the selected cut, then both.
    pub fn switch_edit_side(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.selection.edit_point().is_none() {
            return self.show_message("Select an edit point to switch its side.", false, cx);
        }
        match self.selection.other_side(self.sequence()) {
            Some(point) => self.select_edit_point(point, cx),
            None => self.show_message("Nothing touches this edge, so it has one side.", false, cx),
        }
    }

    /// After the playhead went to another edit: with an edit point selected, the one there is
    /// selected instead.
    pub(crate) fn follow_edit_point(&mut self, cx: &mut Context<Self>) {
        let Some((_, side)) = self.selection.edit_point() else {
            return;
        };
        let point = edit_point_at(self.sequence(), self.focus_track(), self.playhead, side);
        if let Some(point) = point {
            self.select_edit_point(point, cx);
        }
    }

    fn nudge(&mut self, frames: i64, cx: &mut Context<Self>) {
        if self.tl.drag.is_some() {
            return;
        }
        let (mode, linked) = (self.tl.edit.mode, self.tl.linked);
        let Some(nudge) = nudge(self.sequence(), &self.selection, mode, frames, linked) else {
            return self.show_message("Select a clip or an edit point to nudge.", false, cx);
        };
        self.apply_trim(nudge.edit, nudge.kind, frames, cx);
    }

    /// Applies a keyboard trim and shows the edge it moved in the viewer for a moment.
    fn apply_trim(
        &mut self,
        edit: Edit,
        kind: Option<EdgeKind>,
        frames: i64,
        cx: &mut Context<Self>,
    ) -> bool {
        let was = self.sequence().clone();
        if self.apply_edit(edit, cx).is_none() {
            return false;
        }
        if let Some(kind) = kind {
            self.peek_trim(&kind, frames, &was, cx);
        }
        true
    }

    pub fn nudge_left(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.nudge(-1, cx);
    }

    pub fn nudge_right(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.nudge(1, cx);
    }

    pub fn nudge_left_many(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.nudge(-LONG_NUDGE, cx);
    }

    pub fn nudge_right_many(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.nudge(LONG_NUDGE, cx);
    }

    /// Trims the clip under the playhead to the playhead: the selected one, else the one on
    /// the focus track.
    fn trim_to_playhead(&mut self, edge: Edge, ripple: bool, cx: &mut Context<Self>) {
        if self.tl.drag.is_some() {
            return;
        }
        let at = self.live_time(ViewerMode::Timeline);
        let track = self.focus_track();
        let seq = self.sequence();
        let Some(clip) = clip_to_trim(seq, &self.selection, track, at) else {
            let track = track.map(|t| self.track_title(t)).unwrap_or_default();
            let text = format!("No clip under the playhead on {track}.");
            return self.show_message(text, true, cx);
        };
        let kind = EdgeKind::Trim { clip, edge, ripple };
        let Some(origin) = kind.time(seq) else { return };
        let rate = seq.frame_rate();
        // A rippled in point stays where it is, and so does the first frame it shows: that one
        // becomes the playhead's, also when the clip starts between two frames.
        let first = match (edge, ripple) {
            (Edge::In, true) => Rounding::Up,
            _ => Rounding::Nearest,
        };
        let frames = rate.frame_at(at, Rounding::Nearest) - rate.frame_at(origin, first);
        let Some(edit) = kind.edit(frames, origin, rate, self.tl.linked) else {
            // It starts at the playhead.
            return;
        };
        let applied = self.apply_trim(edit, Some(kind), frames, cx);
        if applied && ripple && edge == Edge::In {
            // The frame under the playhead is the clip's first now: the playhead stays on it.
            self.return_playhead_to(origin);
            // The start may be far to the left of what is in view: the clip would be gone.
            self.reveal_playhead();
        }
    }

    pub fn trim_start_to_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.trim_to_playhead(Edge::In, false, cx);
    }

    pub fn trim_end_to_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.trim_to_playhead(Edge::Out, false, cx);
    }

    pub fn ripple_start_to_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.trim_to_playhead(Edge::In, true, cx);
    }

    pub fn ripple_end_to_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.trim_to_playhead(Edge::Out, true, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_timeline::{Project, TransitionId};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn frames(n: i64) -> Time {
        RATE.time_of_frame(n)
    }

    fn demo() -> (Project, Vec<ClipId>) {
        let p = crate::demo::demo().project;
        let v1 = p.sequence(0).unwrap().tracks_of(TrackKind::Video).next();
        let ids = v1.unwrap().clips().iter().map(|c| c.id).collect();
        (p, ids)
    }

    /// Music that was just appended is selected, on a track the keyboard isn't on.
    #[test]
    fn a_trim_to_the_playhead_takes_the_selected_clip_there() {
        let (p, _) = demo();
        let seq = p.sequence(0).unwrap();
        let track = |kind| seq.tracks_of(kind).next().unwrap();
        let (video, sound) = (track(TrackKind::Video), track(TrackKind::Audio));
        let at = video.clips()[0]
            .timeline_start
            .max(sound.clips()[0].timeline_start);
        let on = |t: &fc_timeline::Track| t.clip_at(at).unwrap().id;
        let trimmed =
            |selection: &TimelineSelection, at| clip_to_trim(seq, selection, Some(video.id()), at);
        let one = |clip| TimelineSelection::Clips(vec![clip]);
        assert_eq!(trimmed(&one(on(sound)), at), Some(on(sound)));
        assert_eq!(trimmed(&TimelineSelection::None, at), Some(on(video)));
        let both = TimelineSelection::Clips(vec![on(sound), on(video)]);
        assert_eq!(
            trimmed(&both, at),
            Some(on(video)),
            "the focus track's first"
        );
        // Selected, but somewhere else.
        let elsewhere = one(video.clips()[1].id);
        assert_eq!(trimmed(&elsewhere, at), Some(on(video)));
        let end = seq.tracks().map(|t| t.end()).max().unwrap();
        assert_eq!(trimmed(&one(on(sound)), end), None);
    }

    /// Thousands of selected clips are gone through once, and moved from the last one on.
    #[test]
    fn many_clips_are_nudged_in_one_pass() {
        for mode in [EditMode::Select, EditMode::Trim] {
            crate::testing::assert_linear(500, |shots| {
                let film = crate::testing::long_film(shots);
                let seq = film.sequence(0).unwrap();
                let pictures = seq.tracks().next().unwrap().clips();
                let selection = TimelineSelection::Clips(pictures.iter().map(|c| c.id).collect());
                let began = std::time::Instant::now();
                let nudge = nudge(seq, &selection, mode, 1, true).unwrap();
                let took = began.elapsed();
                let Edit::Batch { edits } = &nudge.edit else {
                    panic!("{nudge:?}");
                };
                assert_eq!(edits.len(), shots);
                let mut p = film.clone();
                p.apply(0, nudge.edit).unwrap();
                took
            });
        }
    }

    /// Applies the nudge of `selection`: the project after it.
    fn nudged(
        p: &Project,
        selection: TimelineSelection,
        mode: EditMode,
        n: i64,
    ) -> Result<Project, fc_timeline::EditError> {
        let mut p = p.clone();
        let nudge = nudge(p.sequence(0).unwrap(), &selection, mode, n, true).unwrap();
        p.apply(0, nudge.edit)?;
        Ok(p)
    }

    /// Start, end and in point of a clip, in frames.
    fn place(p: &Project, clip: ClipId) -> (i64, i64, i64) {
        let c = p.sequence(0).unwrap().clip(clip).unwrap();
        let f = |t| RATE.frame_at(t, Rounding::Nearest);
        (f(c.timeline_start), f(c.timeline_end()), f(c.source_in))
    }

    /// Every row of the nudge table, each one undo step.
    #[test]
    fn a_nudge_does_what_the_selection_and_the_mode_say() {
        let (p, v1) = demo();
        let (a, b, c) = (v1[0], v1[1], v1[2]);
        let was = [a, b, c].map(|id| place(&p, id));
        let point = |clip, side| TimelineSelection::EditPoint { clip, side };
        let after = |sel: TimelineSelection, mode, n| {
            let mut q = nudged(&p, sel, mode, n).unwrap();
            let now = [a, b, c].map(|id| place(&q, id));
            assert!(q.undo());
            assert_eq!([a, b, c].map(|id| place(&q, id)), was, "one undo step");
            now
        };
        let (sel, trim) = (EditMode::Select, EditMode::Trim);

        // The cut: both clips, nothing else.
        for mode in [sel, trim] {
            let now = after(point(a, EditSide::Both), mode, 1);
            assert_eq!(now[0], (was[0].0, was[0].1 + 1, was[0].2));
            assert_eq!(now[1], (was[1].0 + 1, was[1].1, was[1].2 + 1));
            assert_eq!(now[2], was[2]);
        }
        // An out point: a gap in Select mode, later clips follow in Trim mode.
        let now = after(point(a, EditSide::Out), sel, -5);
        assert_eq!(now[0].1, was[0].1 - 5);
        assert_eq!(now[1..], was[1..]);
        let now = after(point(a, EditSide::Out), trim, -5);
        assert_eq!(now[0].1, was[0].1 - 5);
        assert_eq!((now[1].0, now[2].0), (was[1].0 - 5, was[2].0 - 5));
        // An in point.
        let now = after(point(b, EditSide::In), sel, 1);
        assert_eq!(now[1], (was[1].0 + 1, was[1].1, was[1].2 + 1));
        assert_eq!(now[2], was[2]);
        let now = after(point(b, EditSide::In), trim, 1);
        assert_eq!(now[1], (was[1].0, was[1].1 - 1, was[1].2 + 1));
        assert_eq!(now[2].0, was[2].0 - 1);
        // A clip: moved in Select mode (the last one has room), slipped in Trim mode.
        let last = *v1.last().unwrap();
        let clip = |id| TimelineSelection::Clips(vec![id]);
        let moved = nudged(&p, clip(last), sel, 5).unwrap();
        let (from, to) = (place(&p, last), place(&moved, last));
        assert_eq!(to, (from.0 + 5, from.1 + 5, from.2));
        let now = after(clip(a), trim, -1);
        assert_eq!(now[0], (was[0].0, was[0].1, was[0].2 + 1), "later frames");
        assert_eq!(now[1..], was[1..]);

        assert_eq!(
            nudge(
                p.sequence(0).unwrap(),
                &TimelineSelection::None,
                sel,
                1,
                true
            ),
            None
        );
    }

    /// Clips that touch move together, whichever way.
    #[test]
    fn selected_clips_move_as_one() {
        let (p, v1) = demo();
        // Room on both sides: the first clip is trimmed away from zero.
        let head = TimelineSelection::EditPoint {
            clip: v1[0],
            side: EditSide::In,
        };
        let p = nudged(&p, head, EditMode::Select, 10).unwrap();
        for n in [1, -1, 5, -5] {
            let all = TimelineSelection::Clips(v1.clone());
            let q = nudged(&p, all, EditMode::Select, n).unwrap();
            for id in &v1 {
                let (was, now) = (place(&p, *id), place(&q, *id));
                assert_eq!(now, (was.0 + n, was.1 + n, was.2));
            }
        }
        // Into a clip that stays: refused.
        let one = TimelineSelection::Clips(vec![v1[1]]);
        assert!(nudged(&p, one, EditMode::Select, 1).is_err());
    }

    /// Clips between two frames keep their distances: one alone lands on the grid, several
    /// move by whole frames.
    #[test]
    fn selected_clips_keep_their_distances_off_the_grid() {
        let (mut p, v1) = demo();
        let cents = |n| Time::from_seconds(fc_core::Rational::new(n, 100));
        // The first starts after frame 10, and the cut after it lies before a frame.
        for edit in [
            Edit::Trim {
                clip: v1[0],
                edge: Edge::In,
                delta: frames(10) + cents(1),
                with_linked: true,
            },
            Edit::Roll {
                clip: v1[0],
                delta: -cents(1),
                with_linked: true,
            },
        ] {
            p.apply(0, edit).unwrap();
        }
        let start = |p: &Project, clip| edge_time(p.sequence(0).unwrap(), clip, Edge::In).unwrap();
        for n in [1, -1, 5, -5] {
            let all = TimelineSelection::Clips(v1.clone());
            let q = nudged(&p, all, EditMode::Select, n).unwrap();
            for id in &v1 {
                assert_eq!(start(&q, *id), start(&p, *id) + frames(n), "{n}");
            }
        }
        let head = TimelineSelection::Clips(vec![v1[0]]);
        let q = nudged(&p, head, EditMode::Select, -1).unwrap();
        assert_eq!(start(&q, v1[0]), frames(9));
    }

    #[test]
    fn a_transition_changes_by_whole_frames_on_each_side() {
        let (mut p, v1) = demo();
        let add = |p: &mut Project, clip, spec| -> TransitionId {
            let made = p.apply(
                0,
                Edit::AddTransition {
                    clip,
                    transition: spec,
                    with_linked: true,
                },
            );
            made.unwrap().transitions[0]
        };
        let spec = TransitionSpec::cross_dissolve(frames(12));
        let centered = add(&mut p, v1[0], spec.clone());
        let after = add(
            &mut p,
            v1[1],
            spec.with_alignment(fc_timeline::Alignment::StartAtCut),
        );
        for (id, n, want) in [
            (centered, 1, 14),
            (centered, -1, 10),
            (centered, LONG_NUDGE, 22),
            (centered, -LONG_NUDGE, 2),
            (after, 1, 13),
            (after, -1, 11),
            (after, LONG_NUDGE, 22),
        ] {
            let sel = TimelineSelection::Transition(id);
            let q = nudged(&p, sel, EditMode::Select, n).unwrap();
            let tr = q.sequence(0).unwrap().transition(id).unwrap();
            assert_eq!(tr.duration, frames(want));
        }
        // Down to nothing: refused, and nothing changes.
        let sel = TimelineSelection::Transition(after);
        let q = nudged(&p, sel.clone(), EditMode::Select, -LONG_NUDGE).unwrap();
        assert!(nudged(&q, sel, EditMode::Select, -LONG_NUDGE).is_err());
    }

    #[test]
    fn the_edit_point_follows_the_playhead() {
        let (p, v1) = demo();
        let seq = p.sequence(0).unwrap();
        let track = seq.tracks_of(TrackKind::Video).next().unwrap().id();
        let at = |clip, edge| edge_time(seq, clip, edge).unwrap();
        let point = |clip, side| Some(TimelineSelection::EditPoint { clip, side });
        let find = |t, side| edit_point_at(seq, Some(track), t, side);
        let cut = at(v1[1], Edge::Out);
        assert_eq!(find(cut, EditSide::Both), point(v1[1], EditSide::Both));
        assert_eq!(find(cut, EditSide::Out), point(v1[1], EditSide::Out));
        assert_eq!(find(cut, EditSide::In), point(v1[2], EditSide::In));
        // Free edges have one side.
        let last = *v1.last().unwrap();
        for side in [EditSide::Both, EditSide::Out, EditSide::In] {
            assert_eq!(find(Time::ZERO, side), point(v1[0], EditSide::In));
            let end = at(last, Edge::Out);
            assert_eq!(find(end, side), point(last, EditSide::Out));
        }
        // An edit on another track only: that track's.
        let v2 = seq.tracks_of(TrackKind::Video).nth(1).unwrap();
        let street = &v2.clips()[0];
        assert_eq!(
            find(street.timeline_start, EditSide::Both),
            point(street.id, EditSide::In)
        );
        assert_eq!(find(frames(1), EditSide::Both), None);
    }
}
