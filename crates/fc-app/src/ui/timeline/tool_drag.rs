//! Dragging a row of the Toolbox onto the timeline: a transition onto a cut, a title or a
//! solid color onto a video track or the strip above them, which stands for a new one.
//!
//! The lanes draw what the drop would leave, as for every drag of a clip, and the status bar
//! says why it can't be. Next to the pointer the tool is named until it is over a place that
//! takes it. A drop does what the row's command does, for the place under the pointer.

use fc_core::{ClipId, Rounding, Time, TrackId};
use fc_timeline::{Sequence, Track, TrackKind};
use gpui::{
    AnyElement, Context, CursorStyle, Div, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Window, canvas, div, prelude::*, px,
};

use super::{DRAG_START_PX, RULER_H, TimelineDrag};
use crate::theme::Theme;
use crate::timescale::{TimeScale, snap_range, snap_to_frame};
use crate::titles::{Onto, whole_frames};
use crate::toolbox::{Makes, Tool};
use crate::transitions::plan_add;
use crate::ui::{TEXT_SMALL, TEXT_TINY, TEXT_XS, icon};
use crate::workspace::{Page, Workspace};

/// How near the pointer has to be to a cut, in pixels.
const CUT_PX: f64 = 12.0;
/// The strip above the lanes that takes a drop on a new track.
pub(super) const STRIP_H: f32 = 16.0;
/// Where the held tool's name is from the pointer, and the room kept for it at the edges of
/// the window.
const NAME_AT: (f32, f32) = (14.0, 12.0);
const NAME_ROOM: (f32, f32) = (190.0, 48.0);

/// A tool held by the mouse.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDrag {
    pub(super) tool: Tool,
    start: Point<Pixels>,
    /// The pointer.
    at: Point<Pixels>,
    /// It has moved far enough to be a drag.
    active: bool,
    /// What was in view when `over` was worked out.
    view: View,
    pub(super) over: Over,
}

/// The page, the timeline's zoom and horizontal scroll, and its vertical scroll.
type View = (Page, TimeScale, f32);

/// What a tool is held over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Over {
    /// Not the timeline: a drop there does nothing.
    Away,
    /// The timeline, but nothing that takes it: a drop there says what does.
    Astray,
    /// A cut, by the clip before it.
    Cut(ClipId),
    Track(TrackId, Time),
    NewTrack(Time),
}

/// Where the pointer is on the timeline panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Above the lanes: the strip for a new track and the ruler over it.
    Above,
    Lane(TrackId),
    /// Under the last lane.
    Below,
}

impl ToolDrag {
    /// A title or a solid color, which can also go on a new track.
    fn takes_new_track(&self) -> bool {
        matches!(self.tool.makes(), Makes::Graphic(_))
    }
}

/// The cut of `track` nearest to `x`, by the clip before it, if it is within reach.
fn cut_near(track: &Track, scale: &TimeScale, x: f64) -> Option<ClipId> {
    let cuts = track.clips().windows(2);
    let cuts = cuts.filter(|c| c[0].timeline_end() == c[1].timeline_start);
    cuts.map(|c| (c[0].id, (scale.x_of(c[1].timeline_start) - x).abs()))
        .filter(|(_, away)| *away <= CUT_PX)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(clip, _)| clip)
}

/// What `tool`, held at `x` over `place`, would be dropped on, and what its start or its end
/// snaps to there. Over the headers `x` is negative: a title goes to the lanes' left edge, and
/// a cut there is as far away as it looks. `snap`: the times to snap to and from how far.
fn over(
    tool: Tool,
    seq: &Sequence,
    scale: &TimeScale,
    (place, x): (Place, f64),
    snap: Option<(&[Time], Time)>,
) -> (Over, Option<Time>) {
    let graphic = match tool.makes() {
        Makes::Transition(_) => {
            let cut = match place {
                Place::Lane(track) => seq.track(track).and_then(|t| cut_near(t, scale, x)),
                Place::Above | Place::Below => None,
            };
            let over = match (cut, place) {
                (Some(cut), _) => Over::Cut(cut),
                // The ruler is for the playhead.
                (None, Place::Above) => Over::Away,
                (None, _) => Over::Astray,
            };
            return (over, None);
        }
        Makes::Graphic(graphic) => graphic,
    };
    let track = match place {
        Place::Above => None,
        Place::Lane(id) if seq.track(id).is_some_and(|t| t.kind() == TrackKind::Video) => Some(id),
        Place::Lane(_) | Place::Below => return (Over::Astray, None),
    };
    let rate = seq.frame_rate();
    let mut at = scale.time_at_x(x.max(0.0), Rounding::Nearest);
    let mut met = None;
    if let Some((targets, threshold)) = snap {
        let length = whole_frames(rate, graphic.seconds());
        let (to, hit) = snap_range(at, length, targets, threshold);
        // Its end may meet a target only with its start before zero.
        if to >= Time::ZERO {
            (at, met) = (snap_to_frame(to, rate, Rounding::Nearest), hit);
        }
    }
    (
        track.map_or(Over::NewTrack(at), |t| Over::Track(t, at)),
        met,
    )
}

impl Workspace {
    /// A press on the Toolbox's row of `tool`: it is held, and follows the pointer.
    pub(crate) fn hold_tool(&mut self, tool: Tool, e: &MouseDownEvent, cx: &mut Context<Self>) {
        self.tl.edit.targets = self.snap_targets(&[]);
        self.tl.drag = Some(TimelineDrag::Tool(ToolDrag {
            tool,
            start: e.position,
            at: e.position,
            active: false,
            view: self.timeline_view(),
            over: Over::Away,
        }));
        cx.notify();
    }

    fn timeline_view(&self) -> View {
        (self.page, self.tl.scale, self.tl.scroll_y)
    }

    /// The timeline moved under a tool held still (the wheel, a zoom, playback) or another page
    /// was opened: it is over another place now. Called once per drawn frame.
    pub(crate) fn follow_held_tool(&mut self, window: &Window, cx: &mut Context<Self>) {
        let view = self.timeline_view();
        let moved = self.held_tool().filter(|drag| drag.view != view);
        if let Some(at) = moved.map(|drag| drag.at) {
            self.tool_drag_move(at, window.modifiers(), cx);
        }
    }

    /// The tool on its way to the timeline.
    pub(super) fn held_tool(&self) -> Option<&ToolDrag> {
        match &self.tl.drag {
            Some(TimelineDrag::Tool(drag)) if drag.active => Some(drag),
            _ => None,
        }
    }

    /// How high the strip for a new track is now: it is there only for what can go on it.
    pub(super) fn new_track_strip_height(&self) -> f32 {
        let shown = self.held_tool().is_some_and(ToolDrag::takes_new_track);
        if shown { STRIP_H } else { 0.0 }
    }

    /// Where `pos` is on the timeline, and how far from the lanes' left edge.
    fn place_at(&self, pos: Point<Pixels>) -> Option<(Place, f64)> {
        let lanes = self.tl.lanes.get();
        let left = lanes.left() - px(self.track_header_width() + 1.0);
        // The lanes' recorded bounds move with the vertical scroll.
        let top = lanes.top() + px(self.tl.scroll_y);
        let above = top - px(self.new_track_strip_height() + 1.0 + RULER_H);
        let inside = pos.x >= left
            && pos.x < lanes.right()
            && pos.y >= above
            && pos.y < top + px(self.tl.view_h);
        if !inside {
            return None;
        }
        let place = if pos.y < top {
            Place::Above
        } else {
            self.row_at_y(pos.y)
                .map_or(Place::Below, |(track, _)| Place::Lane(track))
        };
        Some((place, self.lanes_x(pos.x)))
    }

    pub(super) fn tool_drag_move(
        &mut self,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let view = self.timeline_view();
        let Some(TimelineDrag::Tool(drag)) = &mut self.tl.drag else {
            return;
        };
        let d = pos - drag.start;
        let first = !drag.active;
        if first && f32::from(d.x).abs() < DRAG_START_PX && f32::from(d.y).abs() < DRAG_START_PX {
            return;
        }
        (drag.at, drag.active, drag.view) = (pos, true, view);
        let (tool, was) = (drag.tool, drag.over);
        // Alt flips snapping while it is held.
        let snap = self.tl.snapping != modifiers.alt;
        let snap = snap.then(|| (self.tl.edit.targets.as_slice(), self.snap_threshold()));
        let place = self.place_at(pos).filter(|_| self.page == Page::Edit);
        let (now, met) = place.map_or((Over::Away, None), |place| {
            over(tool, self.sequence(), &self.tl.scale, place, snap)
        });
        if let Some(TimelineDrag::Tool(drag)) = &mut self.tl.drag {
            drag.over = now;
        }
        if first || now != was || met != self.tl.edit.snapped {
            self.preview_tool(tool, now, cx);
            self.tl.edit.snapped = met;
        } else if !self.tool_lands() {
            // Its name follows the pointer.
            cx.notify();
        }
    }

    /// Draws the lanes as a drop of `tool` would leave them, or says why it is refused.
    fn preview_tool(&mut self, tool: Tool, over: Over, cx: &mut Context<Self>) {
        match (tool.makes(), over) {
            (Makes::Transition(kind), Over::Cut(cut)) => {
                let linked = self.tl.linked;
                match self.with_names(cx, |names| plan_add(names, &[cut], &kind, linked)) {
                    Ok(plan) => {
                        self.preview_edit(Some(&plan.edit), cx);
                        // What it can't be as asked is known before it is dropped.
                        if self.tl.edit.limit().is_none() {
                            self.tl.edit.set_limit(plan.notice);
                        }
                    }
                    Err(refusal) => {
                        self.preview_edit(None, cx);
                        self.tl.edit.set_limit(Some(refusal.text().to_string()));
                    }
                }
            }
            (Makes::Graphic(graphic), Over::Track(track, at)) => {
                let edit = self.graphic_edit(&graphic, Onto::Track(track), at);
                self.preview_edit(edit.as_ref().map(|(edit, _)| edit), cx);
            }
            // A new track is drawn on its strip: another row would move the ones there are.
            _ => self.preview_edit(None, cx),
        }
    }

    /// Whether a drop would do something, which then shows where it goes.
    fn tool_lands(&self) -> bool {
        match self.held_tool().map(|drag| drag.over) {
            Some(Over::NewTrack(_)) => true,
            Some(Over::Cut(_) | Over::Track(..)) => self.tl.edit.shown.is_some(),
            Some(Over::Away | Over::Astray) | None => false,
        }
    }

    /// The button that held the tool was let go: where that was counts, not the last place it
    /// was seen over. Outside the window that is nowhere.
    fn tool_released(&mut self, e: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.timeline_drag_move(e.position, e.modifiers, cx);
        self.root_mouse_up(e, window, cx);
    }

    /// The tool was let go.
    pub(super) fn drop_tool(&mut self, drag: ToolDrag, cx: &mut Context<Self>) {
        // A click, or another page was opened meanwhile.
        if !drag.active || self.page != Page::Edit {
            return;
        }
        match (drag.tool.makes(), drag.over) {
            (Makes::Transition(kind), Over::Cut(cut)) => self.add_transition_to(&[cut], kind, cx),
            (Makes::Graphic(graphic), Over::Track(track, at)) => {
                self.add_graphic(&graphic, Onto::Track(track), at, cx);
            }
            (Makes::Graphic(graphic), Over::NewTrack(at)) => {
                self.add_graphic(&graphic, Onto::NewTrack, at, cx);
            }
            (Makes::Transition(_), Over::Astray) => {
                self.show_message("Drop a transition on a cut between two clips.", true, cx)
            }
            (Makes::Graphic(_), Over::Astray) => {
                self.show_message("Drop titles and colors on a video track.", true, cx)
            }
            _ => {}
        }
    }

    /// The strip above the lanes that stands for a new track, while something that can go on
    /// one is held.
    pub(super) fn new_track_strip(&self, theme: &Theme) -> Option<Div> {
        let drag = self.held_tool().filter(|drag| drag.takes_new_track())?;
        let at = match drag.over {
            Over::NewTrack(at) => Some(at),
            _ => None,
        };
        let clip = at.map(|at| {
            let seconds = match drag.tool.makes() {
                Makes::Graphic(graphic) => graphic.seconds(),
                Makes::Transition(_) => 0,
            };
            let left = self.tl.scale.x_of(at).round() as f32;
            let width = self.tl.scale.width_of(whole_frames(self.rate(), seconds));
            div()
                .absolute()
                .top(px(1.))
                .bottom(px(1.))
                .left(px(left))
                .w(px((width as f32 - 1.0).max(2.0)))
                .rounded(px(2.))
                .bg(theme.clip_title)
        });
        let strip = div()
            .flex_none()
            .h(px(STRIP_H))
            .flex()
            .border_b_1()
            .border_color(theme.border)
            .bg(if at.is_some() {
                theme.accent_soft
            } else {
                theme.bar
            })
            .child(
                div()
                    .w(px(self.track_header_width()))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_size(px(TEXT_TINY))
                    .text_color(if at.is_some() {
                        theme.accent_text
                    } else {
                        theme.text_muted
                    })
                    .child("New video track"),
            )
            .child(div().w(px(1.)).h_full().flex_none().bg(theme.border))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .overflow_hidden()
                    .children(clip),
            );
        Some(strip)
    }

    /// Over the whole window while a tool is held: the pointer says whether a drop there does
    /// something, and nothing else lights up under it. The wheel still scrolls the timeline.
    pub(crate) fn render_held_tool(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let drag = self.held_tool()?;
        let lands = self.tool_lands();
        let cursor = match drag.over {
            Over::Away => CursorStyle::ClosedHand,
            _ if lands => CursorStyle::DragCopy,
            _ => CursorStyle::OperationNotAllowed,
        };
        let name = (!lands).then(|| {
            let goes = match drag.over {
                // It is on one: the status bar says why it can't go there.
                Over::Cut(_) | Over::Track(..) | Over::NewTrack(_) => None,
                _ if drag.takes_new_track() => Some("Drop on a video track"),
                _ => Some("Drop on a cut"),
            };
            let size = window.viewport_size();
            let left = (drag.at.x + px(NAME_AT.0)).min(size.width - px(NAME_ROOM.0));
            let top = (drag.at.y + px(NAME_AT.1)).min(size.height - px(NAME_ROOM.1));
            div()
                .absolute()
                .left(left)
                .top(top)
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded(px(4.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.bar)
                .shadow_md()
                .whitespace_nowrap()
                .child(icon(drag.tool.icon(), 14., theme.text_muted))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(div().text_size(px(TEXT_SMALL)).child(drag.tool.label()))
                        .children(goes.map(|goes| {
                            div()
                                .text_size(px(TEXT_XS))
                                .text_color(theme.text_dim)
                                .child(goes)
                        })),
                )
        });
        // The window's own events: an element hears of none while the pointer is outside the
        // window, nor of the button after a key until the pointer moves.
        let moved = cx.listener(Self::root_mouse_move);
        let released = cx.listener(Self::tool_released);
        let pointer = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if phase.capture() {
                        moved(e, window, cx);
                    }
                });
                window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                    if phase.capture() && e.button == MouseButton::Left {
                        released(e, window, cx);
                    }
                });
            },
        );
        Some(
            div()
                .id("held-tool")
                .absolute()
                .inset_0()
                .block_mouse_except_scroll()
                .cursor(cursor)
                .child(pointer.absolute().size_0())
                .children(name)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{FrameRate, MediaId};
    use fc_timeline::{Edit, NewClip, Project};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn frames(n: i64) -> Time {
        RATE.time_of_frame(n)
    }

    /// A video track with clips that meet at frames 100, 150 and 152, a gap from 172 to 200 and
    /// one more clip, and an audio track: 1 px is a frame, and the view starts at frame 20.
    fn timeline() -> (Project, [TrackId; 2], Vec<ClipId>, TimeScale) {
        let mut p = Project::new();
        let media: MediaId = p.add_media("A001.MOV");
        p.add_sequence("Main", RATE);
        let mut apply = |edit| p.apply(0, edit).unwrap();
        let [v, a] = [TrackKind::Video, TrackKind::Audio]
            .map(|kind| apply(Edit::AddTrack { kind, index: None }).track.unwrap());
        let clips = [(0, 100), (100, 50), (150, 2), (152, 20), (200, 100)].map(|(at, length)| {
            let clip = NewClip::new(media, Time::ZERO, frames(length));
            let edit = Edit::Overwrite {
                tracks: vec![v],
                at: frames(at),
                clip,
            };
            apply(edit).clips[0]
        });
        let scale = TimeScale {
            px_per_frame: 1.0,
            scroll_frames: 20.0,
            ..TimeScale::new(RATE)
        };
        (p, [v, a], clips.to_vec(), scale)
    }

    #[test]
    fn a_transition_goes_on_the_nearest_cut_within_reach() {
        let (p, [v, a], clips, scale) = timeline();
        let seq = p.sequence(0).unwrap();
        let at = |place, x| over(Tool::DipToBlack, seq, &scale, (place, x), None).0;
        // The cut at frame 100 is at x 80.
        for x in [68.0, 80.0, 92.0] {
            assert_eq!(at(Place::Lane(v), x), Over::Cut(clips[0]), "{x}");
        }
        for x in [67.9, 92.1, 105.0] {
            assert_eq!(at(Place::Lane(v), x), Over::Astray, "{x}");
        }
        // Of the cuts at x 130 and 132 the nearer.
        assert_eq!(at(Place::Lane(v), 130.4), Over::Cut(clips[1]));
        assert_eq!(at(Place::Lane(v), 131.6), Over::Cut(clips[2]));
        // Over the headers, near a cut that is at the lanes' left edge.
        let scrolled = TimeScale {
            scroll_frames: 95.0,
            ..scale
        };
        let near = |x| over(Tool::DipToBlack, seq, &scrolled, (Place::Lane(v), x), None).0;
        assert_eq!(near(-7.0), Over::Cut(clips[0]));
        assert_eq!(near(-60.0), Over::Astray);
        // Clips with a gap between them have no cut, nor has the end of the last clip.
        assert_eq!(at(Place::Lane(v), 152.0), Over::Astray);
        assert_eq!(at(Place::Lane(v), 180.0), Over::Astray);
        assert_eq!(at(Place::Lane(v), 280.0), Over::Astray);
        assert_eq!(at(Place::Lane(a), 80.0), Over::Astray);
        assert_eq!(at(Place::Below, 80.0), Over::Astray);
        // Not a mistake: on the way to the lanes.
        assert_eq!(at(Place::Above, 80.0), Over::Away);
    }

    #[test]
    fn a_title_goes_on_a_video_track_or_a_new_one() {
        let (p, [v, a], _, scale) = timeline();
        let seq = p.sequence(0).unwrap();
        let at = |place, x| over(Tool::LowerThird, seq, &scale, (place, x), None).0;
        assert_eq!(at(Place::Lane(v), 10.4), Over::Track(v, frames(30)));
        assert_eq!(at(Place::Above, 10.4), Over::NewTrack(frames(30)));
        // Over the headers: at the lanes' left edge.
        assert_eq!(at(Place::Lane(v), -60.0), Over::Track(v, frames(20)));
        assert_eq!(at(Place::Lane(a), 10.0), Over::Astray);
        assert_eq!(at(Place::Below, 10.0), Over::Astray);
    }

    #[test]
    fn a_title_snaps_by_its_start_or_its_end() {
        let (p, [v, _], _, scale) = timeline();
        let seq = p.sequence(0).unwrap();
        let targets = [frames(0), frames(100)];
        let snap = Some((&targets[..], frames(8)));
        let at = |x| over(Tool::Title, seq, &scale, (Place::Lane(v), x), snap);
        assert_eq!(at(85.0), (Over::Track(v, frames(100)), Some(frames(100))));
        assert_eq!(at(89.0), (Over::Track(v, frames(109)), None));
        // A title lasts 96 frames: from 7 to 103 its end is the nearer to a target, its start
        // is the nearer from 3.
        let scale = TimeScale {
            scroll_frames: 0.0,
            ..scale
        };
        let at = |x| over(Tool::Title, seq, &scale, (Place::Above, x), snap);
        assert_eq!(at(7.0), (Over::NewTrack(frames(4)), Some(frames(100))));
        assert_eq!(at(1.0), (Over::NewTrack(frames(0)), Some(frames(0))));
        // Never before the start of the timeline to meet something with its end.
        let targets = [frames(94)];
        let at = |x| {
            let snap = Some((&targets[..], frames(8)));
            over(Tool::Title, seq, &scale, (Place::Above, x), snap)
        };
        assert_eq!(at(1.0), (Over::NewTrack(frames(1)), None));
    }
}
