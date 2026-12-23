//! Many ripple deletes one after the other in one pass.
//!
//! Each of them moves all later material, so for thousands of clips the moves alone would take
//! the square of their number. Here a deleted clip leaves the lists it is in and only how far
//! the clips after it moved is noted; the clips get their places when the run ends.

use std::collections::{BTreeMap, HashMap};

use fc_core::{ClipId, Rational, Time, TimeBase};

use super::Edit;
use super::batch::{Place, Run};
use crate::model::Sequence;
use crate::transition::TransitionId;

/// [`Edit::RippleDelete`] as `apply` and its checks do it. Clips keep the index they have in
/// the sequence the run began with.
pub(super) struct RippleRun {
    seq: Sequence,
    ticks: Ticks,
    places: HashMap<ClipId, Place>,
    lines: Vec<Line>,
    /// The clips of each link group, in order.
    groups: Vec<Vec<Place>>,
    /// For each track, those that share link groups with it (itself too): a group has the
    /// index of its first clip on the other track, at that of its last clip on this one. So the
    /// least from an index on tells whether, and from where, the other track has clips linked
    /// to later ones here.
    linked: Vec<BTreeMap<usize, Least>>,
}

/// One track.
struct Line {
    locked: bool,
    /// Where the clips were and how long they are, in ticks.
    starts: Vec<i64>,
    lengths: Vec<i64>,
    group: Vec<Option<usize>>,
    /// The transition at the out point of each clip, into the next one, unless it is gone.
    cuts: Vec<Option<TransitionId>>,
    gone: Vec<bool>,
    /// Ways to the next clip that isn't gone, from each on, and to the last one before it.
    next: Vec<usize>,
    previous: Vec<usize>,
    /// How far clips moved, as a Fenwick tree: each distance counts from an index on.
    moved: Vec<i64>,
}

impl RippleRun {
    /// `None` for times too fine to count in whole ticks.
    pub(super) fn new(seq: &Sequence) -> Option<RippleRun> {
        let ticks = Ticks::of(seq, [])?;
        let links = seq.link_positions();
        let mut groups = Vec::with_capacity(links.len());
        let mut lines: Vec<Line> = Vec::with_capacity(seq.tracks.len());
        for track in &seq.tracks {
            let n = track.clips.len();
            let positions: HashMap<ClipId, usize> = match track.transitions.is_empty() {
                true => HashMap::new(),
                false => track.clip_positions(),
            };
            let mut cuts = vec![None; n];
            for tr in &track.transitions {
                cuts[*positions.get(&tr.from)?] = Some(tr.id);
            }
            lines.push(Line {
                locked: track.locked,
                starts: (track.clips.iter().map(|c| ticks.count(c.timeline_start))).collect(),
                lengths: track
                    .clips
                    .iter()
                    .map(|c| ticks.count(c.duration))
                    .collect(),
                group: vec![None; n],
                cuts,
                gone: vec![false; n],
                next: (0..=n).collect(),
                previous: (0..=n).collect(),
                moved: vec![0; n + 1],
            });
        }
        for members in links.into_values() {
            for &(ti, ci) in &members {
                lines[ti].group[ci] = Some(groups.len());
            }
            groups.push(members);
        }
        let mut run = RippleRun {
            seq: seq.clone(),
            ticks,
            places: seq.places(),
            linked: vec![BTreeMap::new(); lines.len()],
            lines,
            groups,
        };
        for group in 0..run.groups.len() {
            run.link(group, true);
        }
        Some(run)
    }

    /// Notes which tracks `group` links from where on, or forgets it.
    fn link(&mut self, group: usize, there: bool) {
        // Its first and last clip on each track.
        let mut spans: Vec<(usize, usize, usize)> = Vec::new();
        for &(ti, ci) in &self.groups[group] {
            if self.lines[ti].gone[ci] {
                continue;
            }
            match spans.last_mut().filter(|(t, ..)| *t == ti) {
                Some((.., last)) => *last = ci,
                None => spans.push((ti, ci, ci)),
            }
        }
        for &(ti, _, last) in &spans {
            let clips = self.lines[ti].starts.len();
            for &(tj, first, _) in &spans {
                let least = (self.linked[ti].entry(tj)).or_insert_with(|| Least::new(clips));
                least.set(last, there.then_some(first));
            }
        }
    }

    /// The clips that go with the one at `(ti, ci)`, in order.
    fn members(&self, (ti, ci): Place, with_linked: bool) -> Vec<Place> {
        match self.lines[ti].group[ci].filter(|_| with_linked) {
            Some(group) => {
                let there = |&&(ti, ci): &&Place| !self.lines[ti].gone[ci];
                self.groups[group].iter().filter(there).copied().collect()
            }
            None => vec![(ti, ci)],
        }
    }

    /// Takes `members` out of the lists.
    fn remove(&mut self, members: &[Place]) {
        // One link group or none.
        let group = members
            .first()
            .and_then(|&(ti, ci)| self.lines[ti].group[ci]);
        if let Some(group) = group {
            self.link(group, false);
        }
        for &(ti, ci) in members {
            self.lines[ti].remove(ci);
        }
        if let Some(group) = group {
            self.link(group, true);
        }
    }

    /// The first clip on each track that moves when `members` are gone and the time from
    /// `start` to `end` with them. `None` if a clip would move without one linked to it.
    fn moving(
        &mut self,
        members: &[Place],
        (start, end): (i64, i64),
        with_linked: bool,
    ) -> Option<Vec<usize>> {
        // Where removed material began on each track. The others follow from the end of the
        // named clip.
        let mut from: Vec<Option<i64>> = vec![None; self.lines.len()];
        for &(ti, ci) in members {
            let began = self.lines[ti].start(ci);
            from[ti] = Some(from[ti].map_or(began, |f| f.min(began)));
        }
        let own: Vec<bool> = from.iter().map(Option::is_some).collect();
        // As `Sequence::ripple_tracks`: the tracks of clips linked to one that ends later.
        let mut pending: Vec<usize> = (0..own.len()).filter(|&ti| own[ti]).collect();
        while let Some(ti) = pending.pop() {
            let line = &mut self.lines[ti];
            let mut first = line.first_from(start);
            if let Some(ci) = line.before(first)
                && line.end(ci) > start
            {
                first = ci;
            }
            for (&tj, least) in &self.linked[ti] {
                if from[tj].is_none() && least.from(first).is_some() {
                    from[tj] = Some(end);
                    pending.push(tj);
                }
            }
        }
        // As `Sequence::ripple_delete_partners`: from their first clip linked to a moving one.
        if with_linked {
            pending.extend((0..own.len()).filter(|&ti| from[ti].is_some()));
            while let Some(ti) = pending.pop() {
                let Some(at) = from[ti] else { continue };
                let first = self.lines[ti].first_from(at);
                for (&tj, least) in &self.linked[ti] {
                    let Some(partner) = least.from(first).filter(|_| !own[tj]) else {
                        continue;
                    };
                    let partner = self.lines[tj].start(partner);
                    if from[tj].is_none_or(|point| partner < point) {
                        from[tj] = Some(partner.min(from[tj].unwrap_or(end)));
                        pending.push(tj);
                    }
                }
            }
        }
        let first = |(line, from): (&mut Line, Option<i64>)| match from {
            Some(from) => line.first_from(from),
            None => line.starts.len(),
        };
        let first: Vec<usize> = self.lines.iter_mut().zip(from).map(first).collect();
        let behind = |ti: usize| {
            let mut linked = self.linked[ti].iter();
            linked.any(|(&tj, least)| least.from(first[ti]).is_some_and(|ci| ci < first[tj]))
        };
        (!(0..first.len()).any(behind)).then_some(first)
    }
}

impl Run for RippleRun {
    fn step(&mut self, edit: &Edit, removed: &mut Vec<TransitionId>) -> Option<()> {
        let Edit::RippleDelete { clip, with_linked } = edit else {
            return None;
        };
        let &(ti, ci) = self.places.get(clip)?;
        if self.lines[ti].gone[ci] {
            return None;
        }
        let members = self.members((ti, ci), *with_linked);
        if members.iter().any(|&(ti, _)| self.lines[ti].locked) {
            return None;
        }
        let span = (self.lines[ti].start(ci), self.lines[ti].end(ci));
        let gap = self.lines[ti].lengths[ci];
        self.remove(&members);
        let first = self.moving(&members, span, *with_linked).filter(|first| {
            let mut lines = self.lines.iter_mut().zip(first);
            lines.all(|(line, &first)| line.can_close(first, gap))
        });
        let Some(first) = first else {
            // The run ends here: only what `finish` reads has to be right again.
            for (ti, ci) in members {
                self.lines[ti].gone[ci] = false;
            }
            return None;
        };
        for (line, first) in self.lines.iter_mut().zip(first) {
            line.close(first, gap);
        }
        for (ti, ci) in members {
            removed.extend(self.lines[ti].part(ci));
        }
        Some(())
    }

    fn finish(self: Box<Self>) -> Sequence {
        let mut seq = self.seq;
        for (ti, line) in self.lines.iter().enumerate() {
            let changed = line.gone.contains(&true) || line.moved.iter().any(|by| *by != 0);
            if !changed {
                continue;
            }
            let track = seq.track_mut(ti);
            let mut ci = 0;
            track.clips.retain_mut(|c| {
                if line.distance(ci) != 0 {
                    c.timeline_start = self.ticks.time(line.start(ci));
                }
                ci += 1;
                !line.gone[ci - 1]
            });
            // Both are in cut order.
            let mut kept = line.cuts.iter().flatten().peekable();
            track
                .transitions
                .retain(|tr| kept.next_if_eq(&&tr.id).is_some());
        }
        seq.normalize_links();
        seq
    }
}

impl Line {
    fn distance(&self, ci: usize) -> i64 {
        let mut i = ci + 1;
        let mut sum = 0;
        while i > 0 {
            sum += self.moved[i];
            i &= i - 1;
        }
        sum
    }

    fn start(&self, ci: usize) -> i64 {
        self.starts[ci] - self.distance(ci)
    }

    fn end(&self, ci: usize) -> i64 {
        self.start(ci) + self.lengths[ci]
    }

    /// The first clip still there from `ci` on; the number of clips if there is none.
    fn at_or_after(&mut self, ci: usize) -> usize {
        find(&mut self.next, ci)
    }

    /// The last clip still there before `ci`.
    fn before(&mut self, ci: usize) -> Option<usize> {
        find(&mut self.previous, ci).checked_sub(1)
    }

    /// The first clip still there that starts at `at` or later.
    fn first_from(&mut self, at: i64) -> usize {
        let (mut low, mut high) = (0, self.starts.len());
        while low < high {
            let middle = low + (high - low) / 2;
            let ci = self.at_or_after(middle);
            if ci == self.starts.len() || self.start(ci) >= at {
                high = middle;
            } else {
                low = ci + 1;
            }
        }
        self.at_or_after(low)
    }

    fn remove(&mut self, ci: usize) {
        self.gone[ci] = true;
        self.next[ci] = ci + 1;
        // Shifted by one, so that 0 is before the first clip.
        self.previous[ci + 1] = ci;
    }

    /// Whether the clips from `first` on can move `by` to the left.
    fn can_close(&mut self, first: usize, by: i64) -> bool {
        if first == self.starts.len() {
            return true;
        }
        let start = self.start(first) - by;
        let room = self.before(first).map_or(0, |ci| self.end(ci));
        !self.locked && start >= room
    }

    fn close(&mut self, first: usize, by: i64) {
        let mut i = first + 1;
        while i < self.moved.len() {
            self.moved[i] += by;
            i += i.isolate_lowest_one();
        }
    }

    /// Takes out the transitions at both ends of clip `ci`.
    fn part(&mut self, ci: usize) -> impl Iterator<Item = TransitionId> {
        let before = ci.saturating_sub(1);
        self.cuts[before..=ci].iter_mut().filter_map(Option::take)
    }
}

/// Follows `ways` from `i` to where they end, and shortens them for the next time.
fn find(ways: &mut [usize], mut i: usize) -> usize {
    while ways[i] != i {
        ways[i] = ways[ways[i]];
        i = ways[i];
    }
    i
}

/// Numbers at some of the indices of a list, and the least of them from an index on.
#[derive(Clone)]
struct Least {
    /// The numbers in the second half, and in the first the lesser of each two.
    tree: Vec<usize>,
}

const NONE: usize = usize::MAX;

impl Least {
    fn new(len: usize) -> Least {
        Least {
            tree: vec![NONE; 2 * len],
        }
    }

    fn set(&mut self, index: usize, number: Option<usize>) {
        let mut i = self.tree.len() / 2 + index;
        self.tree[i] = number.unwrap_or(NONE);
        while i > 1 {
            i /= 2;
            self.tree[i] = self.tree[2 * i].min(self.tree[2 * i + 1]);
        }
    }

    fn from(&self, index: usize) -> Option<usize> {
        let (mut low, mut high) = (self.tree.len() / 2 + index, self.tree.len());
        let mut least = NONE;
        while low < high {
            if low % 2 == 1 {
                least = least.min(self.tree[low]);
                low += 1;
            }
            if high % 2 == 1 {
                high -= 1;
                least = least.min(self.tree[high]);
            }
            (low, high) = (low / 2, high / 2);
        }
        (least != NONE).then_some(least)
    }
}

/// Ticks of which every clip's start and length are a whole number.
pub(super) struct Ticks {
    per_second: i64,
}

/// With a time up to [`crate::MAX_TIME`] of 2^26 seconds, ticks leave room in an `i64` to add
/// two of them.
const MOST_TICKS: i64 = 1 << 35;

impl Ticks {
    /// For `seq` and `others`; `None` if they would be too fine.
    pub(super) fn of(seq: &Sequence, others: impl IntoIterator<Item = Time>) -> Option<Ticks> {
        let mut per_second = 1;
        let clips = seq.tracks.iter().flat_map(|t| &t.clips);
        let times = clips.flat_map(|c| [c.timeline_start, c.duration]);
        for time in times.chain(others) {
            let den = time.seconds().den();
            if per_second % den != 0 {
                // What the denominator has that the ticks don't.
                let more = Rational::try_new(per_second, den).ok()?.den();
                per_second = i64::checked_mul(per_second, more)?;
                if per_second > MOST_TICKS {
                    return None;
                }
            }
        }
        Some(Ticks { per_second })
    }

    /// A time it is for, or a whole number of seconds, as ticks.
    pub(super) fn count(&self, time: Time) -> i64 {
        time.seconds().num() * (self.per_second / time.seconds().den())
    }

    pub(super) fn time(&self, count: i64) -> Time {
        Time::from_ticks(count, TimeBase::new(1, self.per_second))
    }
}
