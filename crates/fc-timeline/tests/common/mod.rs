//! Shared test fixtures.
#![allow(dead_code)]

pub mod fuzz;

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use fc_core::{ClipId, FrameRate, MediaId, Rational, Time, TrackId};
use fc_timeline::{
    Clip, Created, Edit, EditError, Generator, NewClip, Placement, Project, Sequence, TrackFlags,
    TrackKind, TransitionId, TransitionSpec,
};

pub fn secs(n: i64) -> Time {
    Time::from_secs_int(n)
}

pub fn t(num: i64, den: i64) -> Time {
    Time::from_seconds(Rational::new(num, den))
}

/// Checks that `work`, which says how long it took for a number of items, grows in proportion
/// to them: for four times as many it takes about four times as long, not sixteen. A busy
/// machine gets more tries, most of them with fewer items: there, work of more than a millisecond
/// or two is interrupted every time and never shows how long it takes by itself.
pub fn assert_linear(items: usize, work: impl Fn(usize) -> Duration) {
    let mut seen = Vec::new();
    for (items, tries) in [(items, 3), (items / 4, 20)] {
        let (mut few, mut many) = (Duration::MAX, Duration::MAX);
        for _ in 0..tries {
            few = few.min(work(items));
            many = many.min(work(4 * items));
            if many < few * 7 {
                return;
            }
        }
        seen.push(format!(
            "{items} take {few:?} but {} take {many:?}",
            4 * items
        ));
    }
    panic!("{}", seen.join(", "));
}

/// A project with one sequence, tracks V1, V2, A1, A2, a 60 s shot and a music file of
/// unknown length.
#[derive(Debug)]
pub struct Fx {
    pub p: Project,
    pub shot: MediaId,
    pub music: MediaId,
    pub v1: TrackId,
    pub v2: TrackId,
    pub a1: TrackId,
    pub a2: TrackId,
}

impl Fx {
    pub fn new(rate: FrameRate) -> Fx {
        let mut p = Project::new();
        let shot = p.add_media("shots/A001.mov");
        p.media_mut(shot).unwrap().duration = Some(secs(60));
        let music = p.add_media("audio/music.wav");
        assert_eq!(p.add_sequence("Main", rate), 0);
        let mut track = |kind| {
            p.apply(0, Edit::AddTrack { kind, index: None })
                .unwrap()
                .track
                .unwrap()
        };
        let (v1, v2) = (track(TrackKind::Video), track(TrackKind::Video));
        let (a1, a2) = (track(TrackKind::Audio), track(TrackKind::Audio));
        Fx {
            p,
            shot,
            music,
            v1,
            v2,
            a1,
            a2,
        }
    }

    pub fn seq(&self) -> &Sequence {
        self.p.sequence(0).unwrap()
    }

    pub fn apply(&mut self, edit: Edit) -> Result<Created, EditError> {
        self.p.apply(0, edit)
    }

    /// Applies `edit`, checks the invariants, and checks that undo restores the previous
    /// sequence and redo the new one.
    pub fn edit(&mut self, edit: Edit) -> Created {
        let before = self.seq().clone();
        let created = self
            .apply(edit.clone())
            .unwrap_or_else(|e| panic!("{edit:?} failed: {e}"));
        let after = self.seq().clone();
        assert_invariants(&after);
        assert!(self.p.undo());
        assert_eq!(*self.seq(), before, "undo of {edit:?}");
        assert!(self.p.redo());
        assert_eq!(*self.seq(), after, "redo of {edit:?}");
        created
    }

    /// Applies `edit`, expects `err`, and checks nothing changed.
    pub fn refuse(&mut self, edit: Edit, err: EditError) {
        let before = self.seq().clone();
        let label = self.p.undo_label();
        assert_eq!(self.apply(edit), Err(err));
        assert_eq!(*self.seq(), before);
        assert_eq!(self.p.undo_label(), label);
    }

    /// Applies `edit`, expects an error, checks nothing changed and returns the error.
    pub fn refused(&mut self, edit: Edit) -> EditError {
        let before = self.seq().clone();
        let label = self.p.undo_label();
        let err = self
            .apply(edit.clone())
            .expect_err(&format!("{edit:?} was applied"));
        assert_eq!(*self.seq(), before);
        assert_eq!(self.p.undo_label(), label);
        err
    }

    /// `dur` seconds of the shot starting at source second `src`.
    pub fn shot(&self, src: i64, dur: i64) -> NewClip {
        NewClip::new(self.shot, secs(src), secs(dur))
    }

    /// Appends a linked picture (V1) and sound (A1) pair.
    pub fn append_av(&mut self, src: i64, dur: i64) -> (ClipId, ClipId) {
        let clip = self.shot(src, dur);
        let ids = self
            .edit(Edit::Append {
                tracks: vec![self.v1, self.a1],
                clip,
            })
            .clips;
        (ids[0], ids[1])
    }

    pub fn clip(&self, id: ClipId) -> &Clip {
        self.seq()
            .clip(id)
            .unwrap_or_else(|| panic!("{id} missing"))
    }

    /// (start, end) of every clip on `track`.
    pub fn spans(&self, track: TrackId) -> Vec<(Time, Time)> {
        let track = self.seq().track(track).unwrap();
        track
            .clips()
            .iter()
            .map(|c| (c.timeline_start, c.timeline_end()))
            .collect()
    }

    pub fn ids(&self, track: TrackId) -> Vec<ClipId> {
        self.seq()
            .track(track)
            .unwrap()
            .clips()
            .iter()
            .map(|c| c.id)
            .collect()
    }

    /// Appends `clip` on `track` alone.
    pub fn append_on(&mut self, track: TrackId, clip: NewClip) -> ClipId {
        self.edit(Edit::Append {
            tracks: vec![track],
            clip,
        })
        .clips[0]
    }

    /// Appends a generator clip lasting `duration` on `track`.
    pub fn append_generator(
        &mut self,
        track: TrackId,
        generator: Generator,
        duration: Time,
    ) -> ClipId {
        self.edit(Edit::PlaceGenerator {
            tracks: vec![track],
            placement: Placement::Append,
            generator,
            duration,
        })
        .clips[0]
    }

    /// Adds `spec` at the out point of `clip` and returns the new transitions, the named
    /// cut's first.
    pub fn add_transition(
        &mut self,
        clip: ClipId,
        spec: TransitionSpec,
        with_linked: bool,
    ) -> Vec<TransitionId> {
        self.edit(Edit::AddTransition {
            clip,
            transition: spec,
            with_linked,
        })
        .transitions
    }

    pub fn set_locked(&mut self, track: TrackId, locked: bool) {
        let flags = self.seq().track(track).unwrap().flags();
        self.edit(Edit::SetTrackFlags {
            track,
            flags: TrackFlags { locked, ..flags },
        });
    }

    /// Sets the speed of `clip` alone, moving later clips by the change in length.
    pub fn set_speed(&mut self, clip: ClipId, speed: Rational) {
        self.edit(Edit::SetSpeed {
            clip,
            speed,
            ripple: true,
            with_linked: false,
        });
    }

    /// The source time every drawn clip shows at each frame start in `frames`, transitions
    /// included: (frame, clip, source time).
    pub fn shown(&self, frames: Range<i64>) -> Vec<(i64, ClipId, Time)> {
        let mut out = Vec::new();
        for n in frames {
            for layer in self.seq().composite_at_frame(n).layers {
                for c in layer.clips() {
                    out.push((n, c.clip, c.source_time));
                }
            }
        }
        out
    }
}

/// The source time `clip` (as it was) shows at `time` when it has moved `offset` later on the
/// timeline, extended past its ends into its handles.
pub fn mapped(clip: &Clip, time: Time, offset: Time) -> Time {
    clip.source_in + (time - offset - clip.timeline_start).scale(clip.speed)
}

/// Clips sorted and non-overlapping with positive durations and speeds; every link group has
/// at least two members; transitions join clips that meet, in cut order, and fit in them.
pub fn assert_invariants(seq: &Sequence) {
    let mut groups = HashMap::new();
    for track in seq.tracks() {
        for pair in track.clips().windows(2) {
            assert!(
                pair[0].timeline_end() <= pair[1].timeline_start,
                "overlap on {}: {pair:?}",
                track.id()
            );
        }
        for c in track.clips() {
            assert!(c.duration.seconds().is_positive(), "{c:?}");
            assert!(c.speed.is_positive(), "{c:?}");
            assert!(
                !c.timeline_start.is_negative() && (c.is_generator() || !c.source_in.is_negative()),
                "{c:?}"
            );
            if let Some(g) = c.link {
                *groups.entry(g).or_insert(0) += 1;
            }
        }
        let clips = track.clips();
        let mut last = None;
        let mut used = vec![Time::ZERO; clips.len()];
        for tr in track.transitions() {
            let i = clips
                .iter()
                .position(|c| c.id == tr.from)
                .expect("outgoing clip");
            assert_eq!(clips[i + 1].id, tr.to, "{tr:?}");
            assert_eq!(
                clips[i].timeline_end(),
                clips[i + 1].timeline_start,
                "{tr:?}"
            );
            assert!(last < Some(i), "transitions out of order on {}", track.id());
            last = Some(i);
            let (before, after) = tr.around_cut();
            assert_eq!(before + after, tr.duration);
            used[i] += before;
            used[i + 1] += after;
        }
        for (c, used) in clips.iter().zip(used) {
            assert!(used <= c.duration, "transitions overfill {c:?}");
        }
    }
    assert!(
        groups.values().all(|&n| n >= 2),
        "lonely link group: {groups:?}"
    );
}
