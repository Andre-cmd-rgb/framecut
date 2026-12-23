//! Many moves one after the other in one pass: a selection dragged or nudged, in time and to
//! other tracks.
//!
//! Each track is kept as the starts of its clips, in order, so that a clip is taken out and put
//! in without moving the others in memory. The tracks get their clips when the run ends.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use fc_core::ClipId;

use super::batch::Run;
use super::ripple::Ticks;
use super::{Edit, check_time};
use crate::model::{Clip, LinkGroup, Sequence, Track};
use crate::transition::TransitionId;
use crate::validate::{MAX_TIME, check_range};

/// [`Edit::Move`] as `apply` and its checks do it.
pub(super) struct MoveRun {
    seq: Sequence,
    ticks: Ticks,
    /// All clips, track by track as the run began; the rest of it counts in them.
    clips: Vec<Moved>,
    ids: HashMap<ClipId, usize>,
    /// The clips of each link group, in order. Empty if no edit asks for linked ones.
    groups: HashMap<LinkGroup, Vec<usize>>,
    cuts: Vec<Cut>,
    /// The clips of each track by their start.
    lines: Vec<BTreeMap<i64, usize>>,
    changed: Vec<bool>,
}

/// Where a clip is by now, in ticks.
struct Moved {
    track: usize,
    start: i64,
    length: i64,
    /// Where it was: its track and its place there.
    from: (usize, usize),
    link: Option<LinkGroup>,
    /// The transitions at its in point and its out point.
    cuts: [Option<usize>; 2],
}

/// A transition.
struct Cut {
    id: TransitionId,
    track: usize,
    from: usize,
    to: usize,
    gone: bool,
}

impl MoveRun {
    /// For `edits`; `None` for times too fine to count in whole ticks.
    pub(super) fn new(seq: &Sequence, edits: &[Edit]) -> Option<MoveRun> {
        let to = edits.iter().filter_map(|e| match e {
            Edit::Move { to, .. } => Some(*to),
            _ => None,
        });
        let ticks = Ticks::of(seq, to)?;
        let all = seq.tracks.iter().map(|t| t.clips.len()).sum();
        let mut clips = Vec::with_capacity(all);
        let mut ids = HashMap::with_capacity(all);
        let mut lines = Vec::with_capacity(seq.tracks.len());
        for (ti, track) in seq.tracks.iter().enumerate() {
            let first = clips.len();
            for (ci, c) in track.clips.iter().enumerate() {
                ids.insert(c.id, first + ci);
                clips.push(Moved {
                    track: ti,
                    start: ticks.count(c.timeline_start),
                    length: ticks.count(c.duration),
                    from: (ti, ci),
                    link: c.link,
                    cuts: [None; 2],
                });
            }
            let starts = (first..clips.len()).map(|i| (clips[i].start, i));
            lines.push(starts.collect());
        }
        let mut cuts = Vec::new();
        for (ti, track) in seq.tracks.iter().enumerate() {
            for tr in &track.transitions {
                let (from, to) = (*ids.get(&tr.from)?, *ids.get(&tr.to)?);
                clips[from].cuts[1] = Some(cuts.len());
                clips[to].cuts[0] = Some(cuts.len());
                cuts.push(Cut {
                    id: tr.id,
                    track: ti,
                    from,
                    to,
                    gone: false,
                });
            }
        }
        let linked = |e: &Edit| matches!(e, Edit::Move { with_linked, .. } if *with_linked);
        let mut groups: HashMap<_, Vec<_>> = HashMap::new();
        if edits.iter().any(linked) {
            for (i, clip) in clips.iter().enumerate() {
                if let Some(group) = clip.link {
                    groups.entry(group).or_default().push(i);
                }
            }
        }
        Some(MoveRun {
            seq: seq.clone(),
            ticks,
            clips,
            ids,
            groups,
            cuts,
            changed: vec![false; lines.len()],
            lines,
        })
    }

    /// Takes the clip at `i` off its track.
    fn take(&mut self, i: usize) {
        let Moved { track, start, .. } = self.clips[i];
        self.lines[track].remove(&start);
    }

    /// Puts the clip at `i`, which is on none, on `track` at `start`, if there is room.
    fn put(&mut self, i: usize, track: usize, start: i64) -> bool {
        let end = start + self.clips[i].length;
        let line = &self.lines[track];
        let before = line.range(..=start).next_back();
        let after = line.range(start..).next();
        let fits = start >= 0
            && end <= self.ticks.count(MAX_TIME)
            && before.is_none_or(|(at, &b)| at + self.clips[b].length <= start)
            && after.is_none_or(|(at, _)| end <= *at);
        if fits {
            self.lines[track].insert(start, i);
            (self.clips[i].track, self.clips[i].start) = (track, start);
        }
        fits
    }

    /// Whether the clips of a transition still meet.
    fn joined(&self, cut: &Cut) -> bool {
        let (from, to) = (&self.clips[cut.from], &self.clips[cut.to]);
        from.track == to.track && from.start + from.length == to.start
    }
}

impl Run for MoveRun {
    fn step(&mut self, edit: &Edit, removed: &mut Vec<TransitionId>) -> Option<()> {
        let Edit::Move {
            clip,
            to,
            track,
            with_linked,
        } = edit
        else {
            return None;
        };
        // Within reach, so that no sum of ticks is too large.
        check_time(*to).and(check_range(*to)).ok()?;
        let named = *self.ids.get(clip)?;
        let from = self.clips[named].track;
        let dest = match track {
            Some(id) => self.seq.tracks.iter().position(|t| t.id == *id)?,
            None => from,
        };
        if self.seq.tracks[dest].kind != self.seq.tracks[from].kind {
            return None;
        }
        let group = self.clips[named].link.filter(|_| *with_linked);
        let members = match group.and_then(|g| self.groups.get(&g)) {
            Some(members) => members.clone(),
            None => vec![named],
        };
        let locked = |ti: usize| self.seq.tracks[ti].locked;
        if locked(dest) || members.iter().any(|&i| locked(self.clips[i].track)) {
            return None;
        }
        let by = self.ticks.count(*to) - self.clips[named].start;
        if by == 0 && dest == from {
            return Some(());
        }
        // The transitions at their ends, in the order they are in on their tracks.
        let mut cuts: Vec<usize> = members
            .iter()
            .flat_map(|&i| self.clips[i].cuts.into_iter().flatten())
            .filter(|&cut| !self.cuts[cut].gone)
            .collect();
        cuts.sort_by_key(|&cut| (self.cuts[cut].track, self.clips[self.cuts[cut].from].start));
        cuts.dedup();
        let place = |i: &usize| (self.clips[*i].track, self.clips[*i].start);
        let was: Vec<(usize, i64)> = members.iter().map(place).collect();
        members.iter().for_each(|&i| self.take(i));
        for (n, &i) in members.iter().enumerate() {
            let track = if i == named { dest } else { was[n].0 };
            if self.put(i, track, was[n].1 + by) {
                continue;
            }
            // The run ends here, with everything where it was before.
            members[..n].iter().for_each(|&i| self.take(i));
            for (&i, (track, start)) in members.iter().zip(was) {
                self.lines[track].insert(start, i);
                (self.clips[i].track, self.clips[i].start) = (track, start);
            }
            return None;
        }
        self.changed[dest] = true;
        was.iter()
            .for_each(|(track, _)| self.changed[*track] = true);
        for cut in cuts {
            if !self.joined(&self.cuts[cut]) {
                self.cuts[cut].gone = true;
                removed.push(self.cuts[cut].id);
            }
        }
        Some(())
    }

    fn finish(self: Box<Self>) -> Sequence {
        let old = &self.seq.tracks;
        let clip = |(&start, &i): (&i64, &usize)| -> Clip {
            let (ti, ci) = self.clips[i].from;
            let mut clip = old[ti].clips[ci].clone();
            if self.ticks.count(clip.timeline_start) != start {
                clip.timeline_start = self.ticks.time(start);
            }
            clip
        };
        let mut cuts = self.cuts.iter();
        let tracks = old.iter().enumerate().map(|(ti, was)| {
            // Its transitions, in the order they are in there.
            let cuts = cuts.by_ref().take(was.transitions.len());
            let left = cuts.zip(&was.transitions).filter(|(cut, _)| !cut.gone);
            let mut left: Vec<_> = left.collect();
            if !self.changed[ti] {
                return Arc::clone(was);
            }
            // Clips may have gone past others with the transition between them.
            left.sort_by_key(|(cut, _)| self.clips[cut.from].start);
            Arc::new(Track {
                id: was.id,
                kind: was.kind,
                name: was.name.clone(),
                muted: was.muted,
                solo: was.solo,
                locked: was.locked,
                clips: self.lines[ti].iter().map(clip).collect(),
                transitions: left.into_iter().map(|(_, tr)| tr.clone()).collect(),
                extra: was.extra.clone(),
            })
        });
        let tracks = tracks.collect();
        Sequence {
            tracks,
            ..self.seq.clone()
        }
    }
}
