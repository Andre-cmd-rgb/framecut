//! [`Edit::Batch`]: edits made one after the other as one step.
//!
//! On its own, each edit copies the sequence and checks the result ([`apply_checked`]). For
//! thousands of clips edited at once that would take the square of their number, so a run of
//! edits of one kind that the app makes of a selection is made in one copy, checked once at the
//! end. While it lasts, a [`Run`] looks at each edit only where the edit changes something,
//! and makes none that it isn't sure would be made alone, with the same result: such an edit
//! is made alone, which also tells why one is refused.

use std::collections::{HashMap, HashSet};

use fc_core::{ClipId, MediaId, Time};

use super::ripple::RippleRun;
use super::{
    Created, Cx, Edit, add_transitions, apply_checked, apply_in_place, check_time, slipped,
};
use crate::model::{Clip, LinkGroup, MediaRef, Sequence, Track};
use crate::transition::{Transition, TransitionId};
use crate::validate::{
    check_clip_shape, check_handles, check_head, check_locks, check_sequence, check_tail,
};
use crate::{EditError, math};

/// Applies `edits` in order; each sees what the ones before it did. On an error `cx.seq` may
/// have changed; the caller discards it.
pub(super) fn apply_all(cx: &mut Cx<'_>, edits: &[Edit]) -> Result<Created, EditError> {
    if edits.is_empty() {
        return Err(EditError::NoTarget);
    }
    let mut created = Created::default();
    let mut left = edits;
    // How many of them can't be made with others.
    let mut alone = 0;
    while let Some((edit, rest)) = left.split_first() {
        if alone == 0 {
            let kind = std::mem::discriminant(edit);
            let same = |e: &&Edit| std::mem::discriminant(*e) == kind;
            let run = &left[..left.iter().take_while(same).count()];
            let made = apply_run(cx, run, &mut created);
            if made > 0 {
                left = &left[made..];
                continue;
            }
            // Transitions are planned all together or not at all; others go on after this one.
            alone = match edit {
                Edit::AddTransition { .. } => run.len(),
                _ => 1,
            };
        }
        alone -= 1;
        let step = match apply_in_place(cx, edit)? {
            Some(step) => step,
            None => {
                let (next, step) = apply_checked(cx.seq, cx.ids, cx.media, edit)?;
                *cx.seq = next;
                step
            }
        };
        created.extend(step);
        left = rest;
    }
    Ok(created)
}

/// Edits of one kind made in one copy of the sequence.
pub(super) trait Run {
    /// Makes `edit` and adds the transitions it removed to `removed`, or returns `None`: the
    /// run ends before it.
    fn step(&mut self, edit: &Edit, removed: &mut Vec<TransitionId>) -> Option<()>;

    /// The sequence after the edits made.
    fn finish(self: Box<Self>) -> Sequence;
}

/// Makes as many of the first `edits`, all of one kind, as can be made at once and returns how
/// many that is.
fn apply_run(cx: &mut Cx<'_>, edits: &[Edit], created: &mut Created) -> usize {
    if edits.len() < 2 {
        return 0;
    }
    let run: Option<Box<dyn Run>> = match edits[0] {
        Edit::AddTransition { .. } => {
            let Some(step) = add_transitions(cx, edits) else {
                return 0;
            };
            created.extend(step);
            return edits.len();
        }
        Edit::RippleDelete { .. } => RippleRun::new(cx.seq).map(|r| Box::new(r) as _),
        Edit::Move { .. } | Edit::Slip { .. } | Edit::RemoveTransition { .. } => {
            Some(Box::new(InPlace::new(cx.seq, cx.media)))
        }
        _ => None,
    };
    let Some(mut run) = run else {
        return 0;
    };
    let mut removed = Vec::new();
    let steps = edits.iter().map_while(|e| run.step(e, &mut removed));
    let made = steps.count();
    if made == 0 {
        return 0;
    }
    let work = run.finish();
    let checked = check_run(cx.seq, &work, cx.media);
    debug_assert!(checked.is_ok(), "{checked:?} after a run of {edits:?}");
    if checked.is_err() {
        return 0;
    }
    *cx.seq = work;
    created.removed_transitions.extend(removed);
    made
}

/// The checks of a single edit, on what a run of them made of `old`.
fn check_run(old: &Sequence, new: &Sequence, media: &[MediaRef]) -> Result<(), EditError> {
    check_locks(old, new)?;
    let known: HashSet<MediaId> = media.iter().map(|m| m.id).collect();
    check_sequence(Some(old), new, |id| known.contains(id))?;
    check_handles(old, new, media)
}

/// A clip as (track index, clip index).
pub(super) type Place = (usize, usize);

/// Edits that keep every clip in its place among the others.
struct InPlace<'a> {
    seq: Sequence,
    media: HashMap<MediaId, &'a MediaRef>,
    clips: HashMap<ClipId, Place>,
    groups: HashMap<LinkGroup, Vec<Place>>,
    /// The transitions, by the clip whose out point they are at, as an index into the track's.
    /// Those the run removed are not in here, and leave the tracks at the end.
    cuts: HashMap<ClipId, usize>,
    /// The clip before the cut of each transition.
    transitions: HashMap<TransitionId, Place>,
    /// The tracks with transitions to take out.
    fewer: HashSet<usize>,
}

impl<'a> InPlace<'a> {
    fn new(seq: &Sequence, media: &'a [MediaRef]) -> InPlace<'a> {
        let clips = seq.places();
        let mut cuts = HashMap::new();
        let mut transitions = HashMap::new();
        for tr in seq
            .tracks
            .iter()
            .flat_map(|t| t.transitions.iter().enumerate())
        {
            cuts.insert(tr.1.from, tr.0);
            transitions.extend(clips.get(&tr.1.from).map(|p| (tr.1.id, *p)));
        }
        InPlace {
            seq: seq.clone(),
            media: media.iter().map(|m| (m.id, m)).collect(),
            groups: seq.link_positions(),
            clips,
            cuts,
            transitions,
            fewer: HashSet::new(),
        }
    }

    fn clip(&self, (ti, ci): Place) -> &Clip {
        &self.seq.tracks[ti].clips[ci]
    }

    /// `clip` and, `with_linked`, those linked to it, in order; `None` if it doesn't exist or
    /// one is on a locked track.
    fn members(&self, clip: ClipId, with_linked: bool) -> Option<Vec<Place>> {
        let place = *self.clips.get(&clip)?;
        let group = self.clip(place).link.filter(|_| with_linked);
        let members = match group.and_then(|g| self.groups.get(&g)) {
            Some(members) => members.clone(),
            None => vec![place],
        };
        let free = |&(ti, _): &Place| !self.seq.tracks[ti].locked;
        members.iter().all(free).then_some(members)
    }

    /// The transition at the out point of the clip at `place`.
    fn cut(&self, place: Place) -> Option<&Transition> {
        let i = self.cuts.get(&self.clip(place).id)?;
        self.seq.tracks[place.0].transitions.get(*i)
    }

    /// Takes the transition at the out point of the clip at `place` out, if there is one.
    fn remove_cut(&mut self, place: Place) -> Option<TransitionId> {
        let &Transition { id, from, .. } = self.cut(place)?;
        self.cuts.remove(&from);
        self.transitions.remove(&id);
        self.fewer.insert(place.0);
        Some(id)
    }

    /// Moves `members` by `delta`. `None`, with nothing changed, if one would leave its place
    /// between its neighbors.
    fn shift(&mut self, members: &[Place], delta: Time) -> Option<()> {
        let mut starts = Vec::with_capacity(members.len());
        for &m in members {
            starts.push(math::add(self.clip(m).timeline_start, delta).ok()?);
        }
        for (&(ti, ci), start) in members.iter().zip(&mut starts) {
            let clip = &mut self.seq.track_mut(ti).clips[ci];
            std::mem::swap(&mut clip.timeline_start, start);
        }
        let fits = |&(ti, ci): &Place| {
            let clips = &self.seq.tracks[ti].clips;
            check_clip_shape(&clips[ci]).is_ok()
                && (ci == 0 || meets(&clips[ci - 1], &clips[ci]).is_some())
                && (clips.get(ci + 1)).is_none_or(|next| meets(&clips[ci], next).is_some())
        };
        if members.iter().all(fits) {
            return Some(());
        }
        for (&(ti, ci), start) in members.iter().zip(starts) {
            self.seq.track_mut(ti).clips[ci].timeline_start = start;
        }
        None
    }

    /// Slips `members` by `delta`. `None`, with nothing changed, if one can't.
    fn slip(&mut self, members: &[Place], delta: Time) -> Option<()> {
        let mut other = Vec::with_capacity(members.len());
        for &m in members {
            let clip = self.clip(m);
            // Generators name none.
            let media = self.media.get(&clip.media).copied();
            let media = media.map_or(&[][..], std::slice::from_ref);
            other.push(slipped(clip, delta, media).ok()?);
        }
        self.swap(members, &mut other);
        let fits = |(&(ti, ci), was): (&Place, &Clip)| {
            let clip = self.clip((ti, ci));
            let before = ci.checked_sub(1).and_then(|ci| self.cut((ti, ci)));
            let head = before.is_none_or(|tr| {
                let around = tr.try_around_cut();
                around.is_ok_and(|(before, _)| check_head(tr, clip, before).is_ok())
            });
            let known = self.media.get(&clip.media).and_then(|m| m.duration);
            let tail = (self.cut((ti, ci)))
                .is_none_or(|tr| check_tail(Some((tr, was)), (tr, clip), known).is_ok());
            head && tail
        };
        if members.iter().zip(&other).all(fits) {
            return Some(());
        }
        self.swap(members, &mut other);
        None
    }

    fn swap(&mut self, places: &[Place], clips: &mut [Clip]) {
        for (&(ti, ci), clip) in places.iter().zip(clips) {
            std::mem::swap(&mut self.seq.track_mut(ti).clips[ci], clip);
        }
    }
}

/// Whether `next` starts where `clip` ends; `None` if it starts earlier.
fn meets(clip: &Clip, next: &Clip) -> Option<bool> {
    let end = clip.try_end().ok()?;
    (end <= next.timeline_start).then_some(end == next.timeline_start)
}

impl Run for InPlace<'_> {
    fn step(&mut self, edit: &Edit, removed: &mut Vec<TransitionId>) -> Option<()> {
        match edit {
            Edit::Move {
                clip,
                to,
                track,
                with_linked,
            } => {
                check_time(*to).ok()?;
                let members = self.members(*clip, *with_linked)?;
                let &(ti, ci) = self.clips.get(clip)?;
                if track.is_some_and(|t| t != self.seq.tracks[ti].id) {
                    return None;
                }
                let delta = math::sub(*to, self.clip((ti, ci)).timeline_start).ok()?;
                self.shift(&members, delta)?;
                for &(ti, ci) in &members {
                    // The cuts at both of its ends.
                    for ci in ci.saturating_sub(1)..=ci {
                        let clips = &self.seq.tracks[ti].clips;
                        let next = clips.get(ci + 1);
                        if next.and_then(|next| meets(&clips[ci], next)) != Some(true) {
                            removed.extend(self.remove_cut((ti, ci)));
                        }
                    }
                }
            }
            Edit::Slip {
                clip,
                delta,
                with_linked,
            } => {
                let members = self.members(*clip, *with_linked)?;
                self.slip(&members, *delta)?;
            }
            Edit::RemoveTransition {
                transition,
                with_linked,
            } => {
                let &(ti, ci) = self.transitions.get(transition)?;
                let link = |(ti, ci): Place| self.seq.tracks[ti].clips.get(ci)?.link;
                let mut cuts = vec![(ti, ci)];
                if *with_linked && let (Some(a), Some(b)) = (link((ti, ci)), link((ti, ci + 1))) {
                    let linked = self.groups.get(&a).into_iter().flatten();
                    cuts.extend(
                        linked.filter(|&&(tj, cj)| tj != ti && link((tj, cj + 1)) == Some(b)),
                    );
                }
                if cuts.iter().any(|&(ti, _)| self.seq.tracks[ti].locked) {
                    return None;
                }
                for cut in cuts {
                    removed.extend(self.remove_cut(cut));
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn finish(mut self: Box<Self>) -> Sequence {
        for &ti in &self.fewer {
            let cuts = &self.cuts;
            let Track { transitions, .. } = self.seq.track_mut(ti);
            transitions.retain(|tr| cuts.contains_key(&tr.from));
        }
        self.seq
    }
}

impl Sequence {
    /// Where every clip is.
    pub(super) fn places(&self) -> HashMap<ClipId, Place> {
        let mut places = HashMap::with_capacity(self.tracks.iter().map(|t| t.clips.len()).sum());
        for (ti, track) in self.tracks.iter().enumerate() {
            places.extend((track.clips.iter().enumerate()).map(|(ci, c)| (c.id, (ti, ci))));
        }
        places
    }
}
