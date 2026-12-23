//! What tells two states of a sequence apart. The undo history keeps one [`Patch`] a step, not
//! the tracks as they were: a thousand steps on a film of thousands of clips hold a thousand
//! small changes instead of a thousand copies of its tracks.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use fc_core::{ClipId, Time};

use crate::math;
use crate::model::{Clip, Project, Sequence, Track};
use crate::transition::Transition;

/// Makes one state of a sequence, the target, from another, the base. A step on the undo stack
/// has the state before the edit as its target and the one after it as its base; on the redo
/// stack it is the other way around.
#[derive(Debug, Clone)]
pub(crate) struct Patch {
    /// The target without its tracks.
    sequence: Sequence,
    tracks: Vec<TrackPatch>,
}

/// One track of the target.
#[derive(Debug, Clone)]
enum TrackPatch {
    /// The base's track `index`, as it is. The patch does not hold it: a reference would keep
    /// this version of the track alive once a later edit replaces it.
    Same(usize),
    /// The base's track `index` with changes.
    Changed {
        index: usize,
        /// The target's track without its clips and transitions.
        track: Box<Track>,
        clips: Vec<Run>,
        transitions: Splice,
    },
    /// A track that has little or nothing in common with the base.
    Whole(Arc<Track>),
}

/// Clips of the target, in order.
#[derive(Debug, Clone)]
enum Run {
    /// Clips of the base's track, all moved by the same time (zero for most).
    Kept {
        clips: Range<usize>,
        by: Time,
    },
    New(Vec<Clip>),
}

/// The target's transitions: the base's with `replaced` exchanged for `with`.
#[derive(Debug, Clone)]
struct Splice {
    replaced: Range<usize>,
    with: Vec<Transition>,
}

// The three functions below name every field, never `..`: a new one doesn't compile until it
// is decided how undo and redo bring it back.

/// `sequence` with other `tracks`.
fn with_tracks(sequence: &Sequence, tracks: Vec<Arc<Track>>) -> Sequence {
    let Sequence {
        name,
        frame_rate,
        frame_rate_chosen,
        audio_sample_rate,
        tracks: _,
        extra,
    } = sequence;
    Sequence {
        name: name.clone(),
        frame_rate: *frame_rate,
        frame_rate_chosen: *frame_rate_chosen,
        audio_sample_rate: *audio_sample_rate,
        tracks,
        extra: extra.clone(),
    }
}

/// `track` with other `clips` and `transitions`.
fn with_clips(track: &Track, clips: Vec<Clip>, transitions: Vec<Transition>) -> Track {
    let Track {
        id,
        kind,
        name,
        muted,
        solo,
        locked,
        clips: _,
        transitions: _,
        extra,
    } = track;
    Track {
        id: *id,
        kind: *kind,
        name: name.clone(),
        muted: *muted,
        solo: *solo,
        locked: *locked,
        clips,
        transitions,
        extra: extra.clone(),
    }
}

/// The sequence of `project` a patch is for: all an [`crate::Edit`] can change of a project,
/// besides the IDs it hands out.
pub(crate) fn patched(project: &mut Project, index: usize) -> &mut Sequence {
    let Project {
        sequences,
        // Changed by steps of their own (`history.rs`).
        media: _,
        // An undone edit's IDs are never handed out again.
        ids: _,
        // Not the user's to undo.
        format_version: _,
        id: _,
        extra: _,
        history: _,
        dropped: _,
        revision: _,
    } = project;
    &mut sequences[index]
}

impl Patch {
    /// The patch that makes `target` from `base`.
    pub fn between(target: &Sequence, base: &Sequence) -> Patch {
        Patch {
            sequence: with_tracks(target, Vec::new()),
            tracks: target
                .tracks
                .iter()
                .enumerate()
                .map(|(i, track)| TrackPatch::between(track, i, base))
                .collect(),
        }
    }

    /// The target, made from `base`, the state [`Patch::between`] was given.
    pub fn apply(&self, base: &Sequence) -> Sequence {
        let tracks = self.tracks.iter().map(|t| t.apply(base)).collect();
        with_tracks(&self.sequence, tracks)
    }
}

impl TrackPatch {
    /// `at`: where `track` is in the target; it is mostly in the same place in the base.
    fn between(track: &Arc<Track>, at: usize, base: &Sequence) -> TrackPatch {
        let same_place = base.tracks.get(at).is_some_and(|t| t.id == track.id);
        let index = if same_place {
            at
        } else {
            match base.tracks.iter().position(|t| t.id == track.id) {
                Some(i) => i,
                None => return TrackPatch::Whole(Arc::clone(track)),
            }
        };
        let old = &base.tracks[index];
        if Arc::ptr_eq(old, track) {
            return TrackPatch::Same(index);
        }
        let clips = runs(&track.clips, &old.clips);
        let new: usize = clips
            .iter()
            .map(|r| match r {
                Run::Kept { .. } => 0,
                Run::New(clips) => clips.len(),
            })
            .sum();
        // A copy of nearly everything would only take more memory than the track itself.
        if new > 0 && new >= track.clips.len().div_ceil(2) {
            return TrackPatch::Whole(Arc::clone(track));
        }
        TrackPatch::Changed {
            index,
            track: Box::new(with_clips(track, Vec::new(), Vec::new())),
            clips,
            transitions: Splice::between(&track.transitions, &old.transitions),
        }
    }

    fn apply(&self, base: &Sequence) -> Arc<Track> {
        match self {
            TrackPatch::Same(index) => Arc::clone(&base.tracks[*index]),
            TrackPatch::Whole(track) => Arc::clone(track),
            TrackPatch::Changed {
                index,
                track,
                clips,
                transitions,
            } => {
                let old = &base.tracks[*index];
                let count = clips.iter().map(Run::len).sum();
                let mut all = Vec::with_capacity(count);
                for run in clips {
                    run.extend(&mut all, &old.clips);
                }
                Arc::new(with_clips(track, all, transitions.apply(&old.transitions)))
            }
        }
    }
}

impl Run {
    fn len(&self) -> usize {
        match self {
            Run::Kept { clips, .. } => clips.len(),
            Run::New(clips) => clips.len(),
        }
    }

    fn extend(&self, out: &mut Vec<Clip>, base: &[Clip]) {
        match self {
            Run::New(clips) => out.extend_from_slice(clips),
            Run::Kept { clips, by } => {
                let from = out.len();
                out.extend_from_slice(&base[clips.clone()]);
                if *by != Time::ZERO {
                    for c in &mut out[from..] {
                        c.timeline_start += *by;
                    }
                }
            }
        }
    }
}

/// The clips of `target` in terms of those of `base`.
fn runs(target: &[Clip], base: &[Clip]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    // Where clips are in `base`, once one is not where it is expected.
    let mut places: Option<HashMap<ClipId, usize>> = None;
    let mut next = 0;
    for clip in target {
        let at = match base.get(next) {
            Some(b) if b.id == clip.id => Some(next),
            _ => places
                .get_or_insert_with(|| base.iter().enumerate().map(|(i, c)| (c.id, i)).collect())
                .get(&clip.id)
                .copied(),
        };
        next = at.map_or(next, |i| i + 1);
        let kept = at.and_then(|i| Some((i, moved(clip, &base[i])?)));
        match (kept, runs.last_mut()) {
            (Some((i, by)), Some(Run::Kept { clips, by: b })) if clips.end == i && *b == by => {
                clips.end += 1;
            }
            (Some((i, by)), _) => runs.push(Run::Kept {
                clips: i..i + 1,
                by,
            }),
            (None, Some(Run::New(clips))) => clips.push(clip.clone()),
            (None, _) => runs.push(Run::New(vec![clip.clone()])),
        }
    }
    runs
}

/// How far `clip` moved along the timeline since `base`, if that is all that changed. `None`
/// also for a distance too fine to be exact.
fn moved(clip: &Clip, base: &Clip) -> Option<Time> {
    if !clip.eq_ignoring_start(base) {
        return None;
    }
    if clip.timeline_start == base.timeline_start {
        return Some(Time::ZERO);
    }
    math::sub(clip.timeline_start, base.timeline_start).ok()
}

impl Splice {
    fn between(target: &[Transition], base: &[Transition]) -> Splice {
        let same = target.iter().zip(base).take_while(|(a, b)| a == b).count();
        let (t, b) = (&target[same..], &base[same..]);
        let after = t
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        Splice {
            replaced: same..base.len() - after,
            with: t[..t.len() - after].to_vec(),
        }
    }

    fn apply(&self, base: &[Transition]) -> Vec<Transition> {
        let mut out = Vec::with_capacity(base.len() - self.replaced.len() + self.with.len());
        out.extend_from_slice(&base[..self.replaced.start]);
        out.extend_from_slice(&self.with);
        out.extend_from_slice(&base[self.replaced.end..]);
        out
    }
}
