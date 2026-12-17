//! Shared test fixtures.
#![allow(dead_code)]

use std::collections::HashMap;

use fc_core::{ClipId, FrameRate, MediaId, Rational, Time, TrackId};
use fc_timeline::{Clip, Created, Edit, EditError, NewClip, Project, Sequence, TrackKind};

pub fn secs(n: i64) -> Time {
    Time::from_secs_int(n)
}

pub fn t(num: i64, den: i64) -> Time {
    Time::from_seconds(Rational::new(num, den))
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
