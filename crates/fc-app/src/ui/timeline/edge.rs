//! Dragging an edge, frame by frame: a clip's in or out point, the cut between two clips, the
//! frames inside a clip, or one end of a transition.
//!
//! The model decides how far an edge goes. A drag asks it what each frame would do
//! ([`crate::edit_preview`]) and stops at the last one it allows, with its reason.

use fc_core::{ClipId, FrameRate, Rounding, Time};
use fc_timeline::{Alignment, Edge, Edit, Sequence, TransitionId, TransitionSpec};
use gpui::Pixels;

/// What a drag moves.
#[derive(Debug, Clone, PartialEq)]
pub enum EdgeKind {
    /// One edge of a clip. `ripple`: what follows moves along.
    Trim {
        clip: ClipId,
        edge: Edge,
        ripple: bool,
    },
    /// The cut between `clip` and the clip after it.
    Roll { clip: ClipId },
    /// The frames `clip` shows, under its edges. To the right shows earlier ones.
    Slip { clip: ClipId },
    /// One end of a transition that was `spec` when the drag began.
    Transition {
        id: TransitionId,
        spec: TransitionSpec,
        end: Edge,
    },
}

impl EdgeKind {
    /// Whether it snaps to what lies on the timeline: frames slipped inside a clip don't.
    pub fn snaps(&self) -> bool {
        !matches!(self, EdgeKind::Slip { .. })
    }

    /// Where the edge is on the timeline (for a slip, the clip).
    pub fn time(&self, seq: &Sequence) -> Option<Time> {
        match *self {
            EdgeKind::Trim { clip, edge, .. } => edge_time(seq, clip, edge),
            EdgeKind::Roll { clip } => edge_time(seq, clip, Edge::Out),
            EdgeKind::Slip { clip } => edge_time(seq, clip, Edge::In),
            EdgeKind::Transition { id, end, .. } => {
                let tr = seq.transition(id)?;
                let span = seq.track_of(tr.from)?.transition_span(tr)?;
                Some(match end {
                    Edge::In => span.start,
                    Edge::Out => span.end,
                })
            }
        }
    }

    /// The edit that moves the edge by `frames`; `None` when that is nowhere.
    pub fn edit(
        &self,
        frames: i64,
        origin: Time,
        rate: FrameRate,
        with_linked: bool,
    ) -> Option<Edit> {
        if frames == 0 {
            return None;
        }
        let delta = match self {
            // The clip keeps its place on the timeline, on the grid or not, and what follows a
            // ripple is moved by the change: whole frames.
            EdgeKind::Slip { .. }
            | EdgeKind::Trim {
                edge: Edge::In,
                ripple: true,
                ..
            } => rate.time_of_frame(frames),
            // The edge itself lands on the grid.
            _ => moved(origin, frames, rate) - origin,
        };
        Some(match self {
            &EdgeKind::Trim { clip, edge, ripple } => {
                if ripple {
                    Edit::RippleTrim {
                        clip,
                        edge,
                        delta,
                        with_linked,
                    }
                } else {
                    Edit::Trim {
                        clip,
                        edge,
                        delta,
                        with_linked,
                    }
                }
            }
            &EdgeKind::Roll { clip } => Edit::Roll {
                clip,
                delta,
                with_linked,
            },
            &EdgeKind::Slip { clip } => Edit::Slip {
                clip,
                delta: -delta,
                with_linked,
            },
            EdgeKind::Transition { id, spec, end } => Edit::SetTransition {
                transition: *id,
                spec: dragged(spec, *end, frames, rate),
                with_linked,
            },
        })
    }
}

/// Where `clip`'s in or out point is on the timeline.
pub(super) fn edge_time(seq: &Sequence, clip: ClipId, edge: Edge) -> Option<Time> {
    let c = seq.clip(clip)?;
    Some(match edge {
        Edge::In => c.timeline_start,
        Edge::Out => c.timeline_end(),
    })
}

/// `origin` moved by `frames`, onto the frame grid.
pub(super) fn moved(origin: Time, frames: i64, rate: FrameRate) -> Time {
    if frames == 0 {
        return origin;
    }
    rate.time_of_frame(rate.frame_at(origin, Rounding::Nearest) + frames)
}

/// `spec` with its `end` dragged by `frames`. Both ends of a centered transition move, so it
/// changes by two frames for each.
fn dragged(spec: &TransitionSpec, end: Edge, frames: i64, rate: FrameRate) -> TransitionSpec {
    let longer = match end {
        Edge::In => -frames,
        Edge::Out => frames,
    };
    let step = duration_step(spec.alignment);
    TransitionSpec {
        duration: spec.duration + rate.time_of_frame(longer * step),
        ..spec.clone()
    }
}

/// Frames a transition's duration changes by at a time: two when it is centered, so each side
/// of the cut keeps whole frames.
pub fn duration_step(alignment: Alignment) -> i64 {
    match alignment {
        Alignment::Center => 2,
        Alignment::StartAtCut | Alignment::EndAtCut => 1,
    }
}

/// How far an edge may go each way, learned while it is dragged: the first frame that is
/// refused, and why. What lies beyond is never asked for again.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    low: Option<(i64, String)>,
    high: Option<(i64, String)>,
}

impl Limits {
    /// The frames nearest `asked` that `check` allows, and why no further. Frame zero (where
    /// the edge is) always is. A refusal is narrowed down to the exact frame, so an edge
    /// thrown far past its limit stops right at it.
    pub fn reach<E>(
        &mut self,
        asked: i64,
        mut check: impl FnMut(i64) -> Result<(), E>,
        why: impl FnOnce(i64, E) -> String,
    ) -> (i64, Option<&str>) {
        let side = if asked < 0 {
            &mut self.low
        } else {
            &mut self.high
        };
        let toward = asked.signum();
        if let Some((refused, _)) = side
            && asked.abs() < refused.abs()
        {
            return (asked, None);
        }
        if side.is_none() {
            if asked == 0 {
                return (0, None);
            }
            let Err(mut error) = check(asked) else {
                return (asked, None);
            };
            let (mut good, mut refused) = (0, asked.abs());
            while refused - good > 1 {
                let half = good + (refused - good) / 2;
                match check(half * toward) {
                    Ok(()) => good = half,
                    Err(e) => (refused, error) = (half, e),
                }
            }
            let refused = refused * toward;
            *side = Some((refused, why(refused, error)));
        }
        match side {
            Some((refused, why)) => (*refused - toward, Some(why)),
            None => (asked, None),
        }
    }
}

/// An edge held by the mouse.
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeDrag {
    pub kind: EdgeKind,
    pub start_x: Pixels,
    /// Where the edge was.
    pub origin: Time,
    /// The pointer moved far enough to mean a drag, not a click.
    pub active: bool,
    /// Frames the pointer asks for, and those the model allows.
    pub asked: i64,
    pub frames: i64,
    pub limits: Limits,
}

impl EdgeDrag {
    pub fn new(kind: EdgeKind, start_x: Pixels, seq: &Sequence) -> Option<EdgeDrag> {
        Some(EdgeDrag {
            origin: kind.time(seq)?,
            kind,
            start_x,
            active: false,
            asked: 0,
            frames: 0,
            limits: Limits::default(),
        })
    }

    /// The pointer asks for `asked` frames and the model allows `frames`. Returns whether that
    /// is anything new to show: past its limit the edge stays, however far the pointer goes on.
    pub fn reached(&mut self, asked: i64, frames: i64) -> bool {
        let moves = !self.active || frames != self.frames || asked.signum() != self.asked.signum();
        (self.active, self.asked, self.frames) = (true, asked, frames);
        moves
    }

    /// Where the edge is `frames` further.
    pub fn at(&self, frames: i64, rate: FrameRate) -> Time {
        moved(self.origin, frames, rate)
    }

    /// Frames from where the edge was to `time`.
    pub fn frames_to(&self, time: Time, rate: FrameRate) -> i64 {
        rate.frame_at(time, Rounding::Nearest) - rate.frame_at(self.origin, Rounding::Nearest)
    }

    /// What the drag would do if it ended now.
    pub fn edit(&self, rate: FrameRate, with_linked: bool) -> Option<Edit> {
        self.kind.edit(self.frames, self.origin, rate, with_linked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_timeline::{EditError, Project, TrackKind};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn frames(n: i64) -> Time {
        RATE.time_of_frame(n)
    }

    /// The limit is found exactly, however far the first refused frame lies past it, and is
    /// not asked for again.
    #[test]
    fn an_edge_stops_at_the_last_frame_allowed() {
        for bound in [0i64, 1, 7, 100] {
            for asked in [bound + 1, bound + 2, bound + 1000] {
                for toward in [1, -1] {
                    let mut limits = Limits::default();
                    let mut asks = 0;
                    let mut reach = |n: i64| {
                        let (got, why) = limits.reach(
                            n * toward,
                            |n| {
                                asks += 1;
                                if n.abs() > bound { Err(n) } else { Ok(()) }
                            },
                            |n, e| {
                                assert_eq!(n, e, "the reason is the first refused frame's");
                                format!("not {n}")
                            },
                        );
                        (got * toward, why.map(str::to_string), asks)
                    };
                    let (got, why, first) = reach(asked);
                    assert_eq!(got, bound);
                    assert_eq!(why, Some(format!("not {}", (bound + 1) * toward)));
                    assert!(first <= 12, "{first} previews");
                    // Further out, at the edge of it and back inside cost nothing.
                    assert_eq!(reach(asked + 5), (bound, why.clone(), first));
                    assert_eq!(reach(bound + 1), (bound, why, first));
                    assert_eq!(reach(bound), (bound, None, first));
                }
            }
        }
    }

    /// Only another frame is worth a preview: a pointer that goes on past the limit moves
    /// nothing.
    #[test]
    fn an_edge_at_its_limit_stays_there() {
        let p = crate::demo::demo().project;
        let seq = p.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let roll = EdgeKind::Roll {
            clip: v1.clips()[0].id,
        };
        let mut drag = EdgeDrag::new(roll, Pixels::ZERO, seq).unwrap();
        assert!(drag.reached(0, 0), "the drag begins");
        assert!(drag.reached(5, 5));
        assert!(drag.reached(9, 7), "stopped at 7");
        for asked in [10, 500, 8, 7] {
            assert!(!drag.reached(asked, 7), "{asked}");
        }
        assert!(drag.reached(6, 6));
        assert_eq!((drag.asked, drag.frames), (6, 6));
        // Held on both sides: it stops on the other one.
        assert!(drag.reached(3, 0));
        assert!(drag.reached(-3, 0));
        assert!(!drag.reached(-9, 0));
    }

    /// The demo's first cut with a transition of `spec` on it: the project, the transition and
    /// how far it reaches after the cut at most.
    fn with_transition(spec: TransitionSpec) -> (Project, TransitionId) {
        let mut p = crate::demo::demo().project;
        let seq = p.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let clip = v1.clips()[0].id;
        let made = p
            .apply(
                0,
                Edit::AddTransition {
                    clip,
                    transition: spec,
                    with_linked: true,
                },
            )
            .unwrap();
        let id = made.transitions[0];
        (p, id)
    }

    /// Where a drag of a transition's `end` by `asked` frames ends up: its duration in frames
    /// and the reason it stopped.
    fn drag_end(p: &Project, id: TransitionId, end: Edge, asked: i64) -> (i64, Option<EditError>) {
        let seq = p.sequence(0).unwrap();
        let spec = seq.transition(id).unwrap().spec();
        let mut drag =
            EdgeDrag::new(EdgeKind::Transition { id, spec, end }, Pixels::ZERO, seq).unwrap();
        let mut error = None;
        let mut limits = std::mem::take(&mut drag.limits);
        let (got, _) = limits.reach(
            asked,
            |n| match drag.kind.edit(n, drag.origin, RATE, true) {
                Some(e) => p.preview(0, &e).map(|_| ()),
                None => Ok(()),
            },
            |_, e| {
                error = Some(e);
                String::new()
            },
        );
        drag.frames = got;
        let duration = match drag.edit(RATE, true) {
            Some(Edit::SetTransition { spec, .. }) => spec.duration,
            _ => seq.transition(id).unwrap().duration,
        };
        (RATE.frame_at(duration, Rounding::Nearest), error)
    }

    #[test]
    fn a_transitions_end_moves_by_frames_and_stops_at_its_clips_frames() {
        let (p, id) = with_transition(TransitionSpec::cross_dissolve(frames(24)));
        // Centered: both ends move, so two frames for each, out and in from either side.
        assert_eq!(drag_end(&p, id, Edge::Out, 3), (30, None));
        assert_eq!(drag_end(&p, id, Edge::Out, -3), (18, None));
        assert_eq!(drag_end(&p, id, Edge::In, -3), (30, None));
        assert_eq!(drag_end(&p, id, Edge::In, 0), (24, None));
        // It never closes: two frames are left.
        let (n, why) = drag_end(&p, id, Edge::In, 40);
        assert_eq!((n, why), (2, Some(EditError::EmptyTransition)));
        // Thrown far out, it stops where the first clip runs out of frames.
        let seq = p.sequence(0).unwrap();
        let tr = seq.transition(id).unwrap();
        let from = seq.clip(tr.from).unwrap();
        let to = seq.clip(tr.to).unwrap();
        let spare = |clip, edge| {
            let t = crate::transitions::spare_frames(&p, clip, edge).unwrap();
            RATE.frame_at(t, Rounding::Down)
        };
        let most = spare(from, Edge::Out).min(spare(to, Edge::In));
        let (n, why) = drag_end(&p, id, Edge::Out, 5000);
        assert_eq!(n, 2 * most);
        assert!(
            matches!(why, Some(EditError::NotEnoughHandles { .. })),
            "{why:?}"
        );

        // At one side of the cut: one frame for each.
        let spec = TransitionSpec::cross_dissolve(frames(12)).with_alignment(Alignment::EndAtCut);
        let (p, id) = with_transition(spec);
        assert_eq!(drag_end(&p, id, Edge::In, -5), (17, None));
        assert_eq!(
            drag_end(&p, id, Edge::In, 30),
            (1, Some(EditError::EmptyTransition))
        );
    }

    /// A drag to the right moves the cut later, and the frames in a clip later, so that it
    /// shows earlier ones; each stops where its media ends.
    #[test]
    fn rolls_and_slips_follow_the_pointer() {
        let p = crate::demo::demo().project;
        let seq = p.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let (a, b) = (&v1.clips()[0], &v1.clips()[1]);
        let after = |kind: EdgeKind, n| {
            let drag = EdgeDrag::new(kind, Pixels::ZERO, seq).unwrap();
            let edit = drag.kind.edit(n, drag.origin, RATE, true).unwrap();
            p.preview(0, &edit).map(|(seq, _)| seq)
        };
        let roll = EdgeKind::Roll { clip: a.id };
        assert_eq!(roll.time(seq), Some(a.timeline_end()));
        let rolled = after(roll.clone(), 5).unwrap();
        let (ra, rb) = (rolled.clip(a.id).unwrap(), rolled.clip(b.id).unwrap());
        assert_eq!(ra.timeline_end(), a.timeline_end() + frames(5));
        assert_eq!(rb.timeline_start, ra.timeline_end());
        assert_eq!(rb.timeline_end(), b.timeline_end());

        let slip = EdgeKind::Slip { clip: a.id };
        assert!(roll.snaps() && !slip.snaps());
        let slipped = after(slip.clone(), 5).unwrap();
        let sa = slipped.clip(a.id).unwrap();
        assert_eq!(sa.source_in, a.source_in - frames(5));
        assert_eq!(
            (sa.timeline_start, sa.duration),
            (a.timeline_start, a.duration)
        );
        let before = RATE.frame_at(a.source_in, Rounding::Down);
        assert!(after(slip.clone(), before).is_ok());
        assert!(matches!(
            after(slip, before + 1),
            Err(EditError::OutsideMedia { .. })
        ));
    }

    /// Clips that lie between two frames (from a project with another frame rate): what shows
    /// other frames in the same place moves them by whole ones, there and back again, and a
    /// ripple leaves what is on the grid on it.
    #[test]
    fn slips_and_rippled_in_points_change_by_whole_frames() {
        let p = off_grid();
        let seq = p.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let (odd, after) = (&v1.clips()[0], &v1.clips()[1]);
        let edited = |p: &Project, kind: EdgeKind, n| {
            let seq = p.sequence(0).unwrap();
            let edit = kind.edit(n, kind.time(seq).unwrap(), RATE, true).unwrap();
            let mut p = p.clone();
            p.apply(0, edit).unwrap();
            p
        };
        let source_in = |p: &Project| p.sequence(0).unwrap().clip(odd.id).unwrap().source_in;

        let slip = EdgeKind::Slip { clip: odd.id };
        let slipped = edited(&p, slip.clone(), -1);
        assert_eq!(source_in(&slipped), odd.source_in + frames(1));
        assert_eq!(source_in(&edited(&slipped, slip, 1)), odd.source_in);

        let ripple = EdgeKind::Trim {
            clip: odd.id,
            edge: Edge::In,
            ripple: true,
        };
        let rippled = edited(&p, ripple, 5);
        assert_eq!(source_in(&rippled), odd.source_in + frames(5));
        let now = rippled.sequence(0).unwrap().clip(after.id).unwrap();
        assert_eq!(now.timeline_start, after.timeline_start - frames(5));
    }

    /// The demo's first two clips of V1, the first with its in point between two frames.
    fn off_grid() -> Project {
        let mut p = crate::demo::demo().project;
        let v1 = p.sequence(0).unwrap().tracks_of(TrackKind::Video).next();
        let clip = v1.unwrap().clips()[0].id;
        let trim = Edit::Trim {
            clip,
            edge: Edge::In,
            delta: frames(10) + Time::from_seconds(fc_core::Rational::new(1, 100)),
            with_linked: true,
        };
        p.apply(0, trim).unwrap();
        p
    }

    #[test]
    fn an_edge_lands_on_the_frame_grid() {
        // A clip whose end lies between two frames.
        let odd = frames(100) + Time::from_seconds(fc_core::Rational::new(1, 100));
        assert_eq!(moved(odd, 0, RATE), odd);
        assert_eq!(moved(odd, 3, RATE), frames(103));
        assert_eq!(moved(odd, -3, RATE), frames(97));
        let ntsc = FrameRate::new(30000, 1001);
        assert_eq!(
            moved(ntsc.time_of_frame(7), 5, ntsc),
            ntsc.time_of_frame(12)
        );
    }
}
