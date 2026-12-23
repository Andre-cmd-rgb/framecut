//! Dragging clips from the media browser, or the picture of the source viewer, onto the
//! timeline. A video track takes the picture there and its sound where the commands put it, an
//! audio track the sound alone, and the strips above and below the lanes stand for a new track.
//! It goes over what is there; with Ctrl (Cmd on macOS) it is inserted and later clips move.
//!
//! The lanes draw what the drop would leave, as for every drag, and what is dropped is what
//! `append.rs` plans for its commands too: the marked range, the timeline's rate from the
//! first shot, one undo step. Why something can't go there is said next to the pointer.

use fc_core::{MediaId, Time};
use fc_timeline::TrackKind;
use gpui::{Context, CursorStyle, Div, Modifiers, MouseDownEvent, Pixels, Point, Window};

use super::held::{Place, View, drop_cursor, name_at, start_at};
use super::{DRAG_START_PX, TimelineDrag};
use crate::append::{self, Onto, Placing, Refused};
use crate::icons::Icon;
use crate::selection::TimelineSelection;
use crate::theme::Theme;
use crate::timescale::TimeScale;
use crate::workspace::{Page, Workspace};

/// Clips held by the mouse on their way to the timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaDrag {
    /// In the browser's order: one after another on the timeline.
    items: Vec<MediaId>,
    /// The clip that was pressed, one of several selected: let go without a drag, it is the
    /// only one selected.
    pressed: Option<MediaId>,
    start: Point<Pixels>,
    /// The pointer.
    pub(super) at: Point<Pixels>,
    /// It has moved far enough to be a drag.
    active: bool,
    /// What was in view, and known of the media, when `over` was worked out.
    pub(super) view: View,
    holds: Holds,
    over: Over,
    /// Later clips make room.
    insert: bool,
    /// Why they can't go there, to read under their name.
    refused: Option<String>,
    /// The track their sound would go on, when it isn't beside the picture.
    sound: Option<String>,
}

/// What is held, as far as it decides where it can go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Holds {
    picture: bool,
    sound: bool,
    /// Of all of it, one after another; zero while something can't be placed.
    length: Time,
}

/// What the clips are held over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    /// Not the timeline: a drop there does nothing.
    Away,
    /// The timeline, but nothing that takes them: a drop there says what does.
    Astray,
    On(Onto, Time),
}

impl MediaDrag {
    /// Whether it can go on a new video track, and on a new audio track.
    pub(super) fn takes(&self) -> (bool, bool) {
        (self.holds.picture, self.holds.sound)
    }
}

/// What `holds`, held at `x` over `place`, would be dropped on, and what its start or its end
/// snaps to there. `snap`: the times to snap to and from how far.
fn over(
    scale: &TimeScale,
    (place, x): (Place, f64),
    holds: Holds,
    snap: Option<(&[Time], Time)>,
) -> (Over, Option<Time>) {
    let onto = match place {
        Place::Lane(track) => Onto::Track(track),
        Place::Above if holds.picture => Onto::NewTrack(TrackKind::Video),
        // The ruler is for the playhead.
        Place::Above => return (Over::Away, None),
        // While nothing is known of a clip yet, that is what is said.
        Place::Below if holds.sound || !holds.picture => Onto::NewTrack(TrackKind::Audio),
        Place::Below => return (Over::Astray, None),
    };
    let (at, met) = start_at(scale, x, holds.length, scale.rate, snap);
    (Over::On(onto, at), met)
}

/// Why clips can't be placed, in a line under their name: that of one clip isn't said again.
fn under_name(refused: &Refused, clips: usize) -> String {
    if clips > 1 {
        return refused.to_string();
    }
    let mut why = refused.why.chars();
    let first = why.next().map(char::to_uppercase);
    first.into_iter().flatten().chain(why).collect()
}

impl Workspace {
    /// A press on a clip in the media browser: it is selected as ever, and held if the page
    /// has a timeline. Pressed as one of several selected, all of them are.
    pub(crate) fn press_media(&mut self, id: MediaId, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let chosen = self.chosen_media();
        let several = chosen.len() > 1 && chosen.contains(&id);
        // With these keys a press changes what is selected.
        let picks = e.modifiers.shift || e.modifiers.secondary(cx);
        if self.page != Page::Edit || picks {
            self.click_media(id, e.modifiers, cx);
        } else if several {
            self.hold_media(chosen, Some(id), e, cx);
        } else {
            self.click_media(id, e.modifiers, cx);
            self.hold_media(vec![id], None, e, cx);
        }
    }

    /// Takes hold of clips: they follow the pointer.
    pub(crate) fn hold_media(
        &mut self,
        items: Vec<MediaId>,
        pressed: Option<MediaId>,
        e: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        // Something still held: its release never came.
        self.lost_drag(cx);
        self.tl.drag = Some(TimelineDrag::Media(MediaDrag {
            items,
            pressed,
            start: e.position,
            at: e.position,
            active: false,
            view: self.timeline_view(),
            holds: Holds::default(),
            over: Over::Away,
            insert: false,
            refused: None,
            sound: None,
        }));
    }

    /// The clips on their way to the timeline.
    pub(super) fn held_media(&self) -> Option<&MediaDrag> {
        match &self.tl.drag {
            Some(TimelineDrag::Media(drag)) if drag.active => Some(drag),
            _ => None,
        }
    }

    fn holds(&self, items: &[MediaId]) -> Holds {
        let items = self.media_items(items);
        Holds {
            picture: items.iter().any(|m| m.has_video),
            sound: items.iter().any(|m| m.has_audio),
            length: self.placed_length(&items),
        }
    }

    pub(super) fn media_drag_move(
        &mut self,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let view = self.timeline_view();
        let Some(TimelineDrag::Media(drag)) = &self.tl.drag else {
            return;
        };
        let d = pos - drag.start;
        let first = !drag.active;
        if first && f32::from(d.x).abs() < DRAG_START_PX && f32::from(d.y).abs() < DRAG_START_PX {
            return;
        }
        // A file was read, relinked or removed: what was worked out of it may not be so now.
        let read = first || drag.view.3 != view.3;
        let was = (drag.over, drag.insert);
        let items = read.then(|| drag.items.clone());
        let mut holds = drag.holds;
        if let Some(mut items) = items {
            items.retain(|id| self.media_item(*id).is_some());
            if items.is_empty() {
                self.cancel_drag(cx);
                return;
            }
            holds = self.holds(&items);
            if let Some(TimelineDrag::Media(drag)) = &mut self.tl.drag {
                drag.items = items;
            }
        }
        if first {
            self.tl.edit.targets = self.snap_targets(&[]);
        }
        // The strips for new tracks are there from the first move on.
        if let Some(TimelineDrag::Media(drag)) = &mut self.tl.drag {
            (drag.at, drag.active, drag.view, drag.holds) = (pos, true, view, holds);
        }
        // Alt flips snapping while it is held.
        let snap = self.tl.snapping != modifiers.alt;
        let snap = snap.then(|| (self.tl.edit.targets.as_slice(), self.snap_threshold()));
        let place = self.place_at(pos);
        let (over, met) = place.map_or((Over::Away, None), |place| {
            over(&self.tl.scale, place, holds, snap)
        });
        let now = (over, modifiers.secondary(cx));
        if let Some(TimelineDrag::Media(drag)) = &mut self.tl.drag {
            (drag.over, drag.insert) = now;
        }
        self.scroll_at_edges(place.map(|(_, x)| x), cx);
        if read || now != was || met != self.tl.edit.snapped {
            self.preview_media(cx);
            self.tl.edit.snapped = met;
        } else if !self.media_lands() || self.held_media().is_some_and(|d| d.sound.is_some()) {
            // What is said next to the pointer follows it.
            cx.notify();
        }
    }

    /// What a drop now would do; `None` where it does nothing.
    fn plan_held(&self, drag: &MediaDrag) -> Option<Result<Placing, Refused>> {
        let Over::On(onto, at) = drag.over else {
            return None;
        };
        let place = if drag.insert {
            append::Place::Insert(at)
        } else {
            append::Place::Overwrite(at)
        };
        Some(self.plan_media(&self.media_items(&drag.items), place, onto))
    }

    /// Draws the lanes as a drop would leave them, or says why it is refused.
    fn preview_media(&mut self, cx: &mut Context<Self>) {
        let plan = self.held_media().and_then(|drag| self.plan_held(drag));
        if let Some(TimelineDrag::Media(drag)) = &mut self.tl.drag {
            (drag.refused, drag.sound) = match &plan {
                Some(Ok(placing)) => (None, placing.sound.clone()),
                Some(Err(refused)) => (Some(under_name(refused, drag.items.len())), None),
                None => (None, None),
            };
        }
        match plan {
            None => self.preview_edit(None, cx),
            Some(Ok(placing)) => self.preview_edit(Some(&placing.edit), cx),
            Some(Err(refused)) => {
                self.preview_edit(None, cx);
                self.tl.edit.set_limit(Some(refused.to_string()));
            }
        }
    }

    /// Whether a drop would do something, which then shows where it goes.
    fn media_lands(&self) -> bool {
        self.tl.edit.shown.is_some()
    }

    /// The clips were let go: placed in one undo step, and selected. The playhead and the
    /// viewer stay where they are.
    pub(super) fn drop_media(&mut self, drag: MediaDrag, cx: &mut Context<Self>) {
        if !drag.active {
            if let Some(id) = drag.pressed {
                self.select_media(id, cx);
            }
            return;
        }
        // Another page was opened meanwhile.
        if self.page != Page::Edit {
            return;
        }
        match self.plan_held(&drag) {
            Some(Ok(placing)) => {
                let items = self.media_items(&drag.items);
                if let Some(clips) = self.place_planned(&items, placing, cx) {
                    self.selection = TimelineSelection::clips_from(clips);
                }
            }
            Some(Err(refused)) => self.show_message(refused.to_string(), true, cx),
            None if drag.over == Over::Astray => {
                self.show_message("Drop a clip without sound on a video track.", true, cx)
            }
            None => {}
        }
    }

    /// The strips above and below the lanes for a new video and a new audio track, with the
    /// clips that would go on them: those of tracks that aren't there yet.
    pub(super) fn media_strips(
        &self,
        drag: &MediaDrag,
        theme: &Theme,
    ) -> (Option<Div>, Option<Div>) {
        let (scale, width) = (&self.tl.scale, self.lanes_width());
        let there = self.sequence();
        let strip = |kind, color| {
            let shown = self.tl.edit.shown.iter();
            let tracks = shown.flat_map(|s| s.seq.tracks_of(kind));
            let clips = tracks
                .filter(|t| there.track(t.id()).is_none())
                .flat_map(|t| t.clips())
                .map(|c| (scale.x_of(c.timeline_start), scale.width_of(c.duration)))
                .filter(|(x, w)| x + w > 0.0 && *x < width);
            self.track_strip(kind, clips.collect(), color, theme)
        };
        let (picture, sound) = drag.takes();
        (
            picture.then(|| strip(TrackKind::Video, theme.clip_video_selected)),
            sound.then(|| strip(TrackKind::Audio, theme.clip_audio_selected)),
        )
    }

    /// The pointer while clips are held, and their name until they are over a place that takes
    /// them, with the reason where one doesn't. There, the lanes show them; the track their
    /// sound goes on is named if it isn't the one beside the picture, as it may be out of view.
    pub(super) fn render_held_media(
        &self,
        theme: &Theme,
        window: &Window,
    ) -> Option<(CursorStyle, Option<Div>)> {
        let drag = self.held_media()?;
        let lands = self.media_lands();
        if lands {
            let name = drag.sound.as_ref().map(|track| {
                let text = format!("Sound on {track}");
                name_at(drag.at, Icon::Music, text, None, false, theme, window)
            });
            return Some((drop_cursor(false, true), name));
        }
        let why = drag.refused.as_deref().or(self.tl.edit.limit());
        let note = match why {
            Some(why) => why.to_string(),
            _ if drag.holds.picture && !drag.holds.sound => "Drop on a video track".to_string(),
            _ if drag.holds.sound && !drag.holds.picture => "Drop on an audio track".to_string(),
            _ => "Drop on a track".to_string(),
        };
        let name = {
            let label = match drag.items.as_slice() {
                [one] => self.media_item(*one).map(|m| m.name.clone()),
                many => Some(format!("{} clips", many.len())),
            };
            let glyph = if drag.holds.sound && !drag.holds.picture {
                Icon::Music
            } else {
                Icon::Film
            };
            let label = label.unwrap_or_default();
            name_at(
                drag.at,
                glyph,
                label,
                Some(note.into()),
                true,
                theme,
                window,
            )
        };
        Some((drop_cursor(drag.over == Over::Away, false), Some(name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{FrameRate, TrackId};
    use fc_timeline::{Edit, Project};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn frames(n: i64) -> Time {
        RATE.time_of_frame(n)
    }

    /// 2 px a frame, the view from frame 100.
    fn scale() -> TimeScale {
        TimeScale {
            px_per_frame: 2.0,
            scroll_frames: 100.0,
            ..TimeScale::new(RATE)
        }
    }

    fn tracks() -> [TrackId; 2] {
        let mut p = Project::new();
        p.add_sequence("Main", RATE);
        [TrackKind::Video, TrackKind::Audio].map(|kind| {
            let edit = Edit::AddTrack { kind, index: None };
            p.apply(0, edit).unwrap().track.unwrap()
        })
    }

    const SHOT: Holds = Holds {
        picture: true,
        sound: true,
        length: Time::ZERO,
    };
    const MUSIC: Holds = Holds {
        picture: false,
        ..SHOT
    };
    const SILENT: Holds = Holds {
        sound: false,
        ..SHOT
    };

    #[test]
    fn a_track_takes_every_clip_and_a_strip_what_it_is_for() {
        let [v, a] = tracks();
        let on = |place, holds| over(&scale(), (place, 40.0), holds, None).0;
        let at = frames(120);
        for holds in [SHOT, MUSIC, SILENT] {
            for track in [v, a] {
                let there = Over::On(Onto::Track(track), at);
                assert_eq!(on(Place::Lane(track), holds), there);
            }
        }
        let new = |kind| Over::On(Onto::NewTrack(kind), at);
        assert_eq!(on(Place::Above, SHOT), new(TrackKind::Video));
        assert_eq!(on(Place::Above, SILENT), new(TrackKind::Video));
        assert_eq!(on(Place::Above, MUSIC), Over::Away, "no strip, the ruler");
        assert_eq!(on(Place::Below, SHOT), new(TrackKind::Audio));
        assert_eq!(on(Place::Below, MUSIC), new(TrackKind::Audio));
        assert_eq!(on(Place::Below, SILENT), Over::Astray);
        // Not read yet, or missing: why is said, not that it has no sound.
        let unknown = Holds::default();
        assert_eq!(on(Place::Below, unknown), new(TrackKind::Audio));
        assert_eq!(on(Place::Above, unknown), Over::Away);
    }

    #[test]
    fn the_start_or_the_end_snaps_whichever_is_nearer() {
        let [v, _] = tracks();
        let holds = Holds {
            length: frames(30),
            ..SHOT
        };
        let targets = [frames(120), frames(200)];
        let held = |x, snap| over(&scale(), (Place::Lane(v), x), holds, snap);
        let on = |n| Over::On(Onto::Track(v), frames(n));
        let snap = Some((&targets[..], frames(4)));
        assert_eq!(held(46.0, snap), (on(120), Some(frames(120))));
        assert_eq!(held(46.0, None), (on(123), None));
        // Its end, 30 frames on, meets frame 200.
        assert_eq!(held(144.0, snap), (on(170), Some(frames(200))));
        assert_eq!(held(100.0, snap), (on(150), None));
        // Over the track headers: at the lanes' left edge.
        assert_eq!(held(-60.0, None), (on(100), None));
    }

    #[test]
    fn the_reason_under_a_name_does_not_say_it_again() {
        let refused = Refused {
            clip: "Walk".to_string(),
            why: "it is missing; relink it first".to_string(),
            place: append::Place::Overwrite(Time::ZERO),
        };
        assert_eq!(under_name(&refused, 1), "It is missing; relink it first");
        assert_eq!(
            under_name(&refused, 3),
            "Cannot place Walk: it is missing; relink it first"
        );
    }
}
