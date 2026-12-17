//! Invariants checked after every edit and on load.

use std::collections::HashSet;
use std::sync::Arc;

use fc_core::{ClipId, Time};

use crate::generator::NO_MEDIA;
use crate::levels::check_levels;
use crate::model::{Clip, MediaRef, Operation, Sequence, Track, TrackKind};
use crate::transition::{Transition, TransitionId};
use crate::{Edge, EditError, math};

/// Largest numerator and denominator of a sequence frame rate: FFmpeg's rational range, so
/// every rate a file reports fits, and frame times stay far from overflow.
const MAX_RATE_PART: i64 = i32::MAX as i64;

/// The sequence has a usable frame rate and audio rate, and the clips on every track are
/// valid, sorted and non-overlapping, refer to known media (or are generators on video
/// tracks) and have unique, valid operations. Transitions join clips that meet, fit in them
/// and have the handles before each incoming clip's in point.
///
/// Source ranges are checked against media durations only by the edits that create or extend
/// them (see [`check_handles`] for transitions), so a project stays loadable when the catalog
/// later reports a shorter file.
pub(crate) fn check_sequence(seq: &Sequence, media: &[MediaRef]) -> Result<(), EditError> {
    let rate = seq.frame_rate.as_rational();
    if rate.num() > MAX_RATE_PART || rate.den() > MAX_RATE_PART {
        return Err(EditError::InvalidFrameRate(seq.frame_rate));
    }
    if seq.audio_sample_rate == 0 {
        return Err(EditError::InvalidSampleRate(seq.audio_sample_rate));
    }
    let known: HashSet<_> = media.iter().map(|m| m.id).collect();
    for track in &seq.tracks {
        let mut previous: Option<(&Clip, Time)> = None;
        for clip in &track.clips {
            check_source(track, clip, &known)?;
            check_clip_shape(clip)?;
            check_operations(clip.id, &clip.operations)?;
            let end = clip.try_end()?;
            if let Some((prev, prev_end)) = previous
                && prev_end > clip.timeline_start
            {
                return Err(EditError::Overlap {
                    track: track.id,
                    first: prev.id,
                    second: clip.id,
                });
            }
            previous = Some((clip, end));
        }
        check_transitions(track)?;
    }
    Ok(())
}

/// A file clip names known media; a generator clip has no media and sits on a video track.
fn check_source(
    track: &Track,
    clip: &Clip,
    known: &HashSet<fc_core::MediaId>,
) -> Result<(), EditError> {
    match &clip.generator {
        None if !known.contains(&clip.media) => Err(EditError::NoSuchMedia(clip.media)),
        None => Ok(()),
        Some(_) if track.kind != TrackKind::Video => Err(EditError::WrongTrackKind {
            track: track.id,
            expected: TrackKind::Video,
        }),
        Some(g) if clip.media != NO_MEDIA => Err(EditError::InvalidGenerator(g.kind.clone())),
        Some(g) => g.check(),
    }
}

/// Operation IDs are unique within a clip, and the opacity and gain this build reads are
/// valid.
pub(crate) fn check_operations(clip: ClipId, operations: &[Operation]) -> Result<(), EditError> {
    for (i, op) in operations.iter().enumerate() {
        if operations[..i].iter().any(|o| o.id == op.id) {
            return Err(EditError::DuplicateOperation { clip, id: op.id });
        }
    }
    check_levels(clip, operations)
}

/// Positive duration and speed, non-negative start and (except for generators) source in,
/// representable ends.
pub(crate) fn check_clip_shape(clip: &Clip) -> Result<(), EditError> {
    if !clip.duration.seconds().is_positive() {
        return Err(EditError::EmptyClip);
    }
    if !clip.speed.is_positive() {
        return Err(EditError::InvalidSpeed(clip.speed));
    }
    if clip.timeline_start.is_negative() {
        return Err(EditError::NegativeTime(clip.timeline_start));
    }
    clip.try_end()?;
    let source_out = clip.try_source_out()?;
    if clip.source_in.is_negative() && !clip.is_generator() {
        return Err(EditError::OutsideMedia {
            media: clip.media,
            start: clip.source_in,
            end: source_out,
        });
    }
    Ok(())
}

/// Every transition has a positive duration and joins two clips that meet, each cut has at
/// most one, the parts on each clip fit in it, and each incoming file clip has the source
/// material before its in point that the transition plays.
fn check_transitions(track: &Track) -> Result<(), EditError> {
    if track.transitions.is_empty() {
        return Ok(());
    }
    let positions = track.clip_positions();
    // The transition at each clip's in point and out point, with the time it covers there.
    let n = track.clips.len();
    let (mut ins, mut outs): (Vec<Option<(&Transition, Time)>>, Vec<_>) =
        (vec![None; n], vec![None; n]);
    for tr in &track.transitions {
        if !tr.duration.seconds().is_positive() {
            return Err(EditError::EmptyTransition);
        }
        let fi = *positions
            .get(&tr.from)
            .ok_or(EditError::TransitionNotAdjacent(tr.id))?;
        let from = &track.clips[fi];
        let to = track
            .clips
            .get(fi + 1)
            .filter(|to| to.id == tr.to)
            .ok_or(EditError::TransitionNotAdjacent(tr.id))?;
        if from.try_end()? != to.timeline_start {
            return Err(EditError::TransitionNotAdjacent(tr.id));
        }
        if let Some((other, _)) = outs[fi].or(ins[fi + 1]) {
            return Err(EditError::TransitionExists(other.id));
        }
        let (before, after) = tr.try_around_cut()?;
        outs[fi] = Some((tr, before));
        ins[fi + 1] = Some((tr, after));
        check_head(tr, to, before)?;
    }
    for ((clip, inside), outside) in track.clips.iter().zip(&ins).zip(&outs) {
        let Some((tr, _)) = outside.or(*inside) else {
            continue;
        };
        let part = |p: &Option<(&Transition, Time)>| p.map_or(Time::ZERO, |(_, t)| t);
        if math::add(part(inside), part(outside))? > clip.duration {
            return Err(EditError::TransitionDoesNotFit {
                transition: tr.id,
                clip: clip.id,
            });
        }
    }
    Ok(())
}

/// Transitions on `track` that no longer fit their clips, with the reason: their clips do not
/// meet ([`EditError::TransitionNotAdjacent`]), the incoming clip lacks the handle before its
/// in point ([`EditError::NotEnoughHandles`]), or a clip is too short for its transitions
/// ([`EditError::TransitionDoesNotFit`]; the earlier cut keeps its transition).
///
/// A build that predates transitions keeps them as unknown fields while it moves, trims and
/// deletes clips, so a file it saved can hold such transitions; loading drops them. Damage
/// that no edit can cause (an empty duration, two transitions on one cut, overflow) is not
/// listed, so [`check_sequence`] still refuses the file. Transitions must be in cut order.
pub(crate) fn stale_transitions(track: &Track) -> Vec<(TransitionId, EditError)> {
    let mut stale = Vec::new();
    if track.transitions.is_empty() {
        return stale;
    }
    let positions = track.clip_positions();
    let n = track.clips.len();
    // Timeline time kept transitions cover at each clip's in point, and which out points
    // have one.
    let (mut ins, mut outs) = (vec![Time::ZERO; n], vec![false; n]);
    for tr in &track.transitions {
        let Ok((before, after)) = tr.try_around_cut() else {
            continue;
        };
        if !tr.duration.seconds().is_positive() {
            continue;
        }
        let not_adjacent = (tr.id, EditError::TransitionNotAdjacent(tr.id));
        let Some(&fi) = positions.get(&tr.from) else {
            stale.push(not_adjacent);
            continue;
        };
        let from = &track.clips[fi];
        let Some(to) = track.clips.get(fi + 1).filter(|to| to.id == tr.to) else {
            stale.push(not_adjacent);
            continue;
        };
        match from.try_end() {
            Ok(end) if end == to.timeline_start => {}
            Ok(_) => {
                stale.push(not_adjacent);
                continue;
            }
            Err(_) => continue,
        }
        if outs[fi] {
            continue;
        }
        match check_head(tr, to, before) {
            Ok(()) => {}
            Err(e @ EditError::NotEnoughHandles { .. }) => {
                stale.push((tr.id, e));
                continue;
            }
            Err(_) => continue,
        }
        let does_not_fit = |clip: &Clip| {
            let reason = EditError::TransitionDoesNotFit {
                transition: tr.id,
                clip: clip.id,
            };
            (tr.id, reason)
        };
        match math::add(ins[fi], before) {
            Ok(used) if used > from.duration => {
                stale.push(does_not_fit(from));
                continue;
            }
            Ok(_) => {}
            Err(_) => continue,
        }
        if after > to.duration {
            stale.push(does_not_fit(to));
            continue;
        }
        outs[fi] = true;
        ins[fi + 1] = after;
    }
    stale
}

/// The incoming file clip has `before` of timeline time of source material before its in
/// point. This does not depend on the catalog: source time 0 is the first frame.
fn check_head(tr: &Transition, to: &Clip, before: Time) -> Result<(), EditError> {
    if to.is_generator() || before == Time::ZERO {
        return Ok(());
    }
    let start = math::sub(to.source_in, math::mul(before, to.speed)?)?;
    if start.is_negative() {
        return Err(EditError::NotEnoughHandles {
            transition: tr.id,
            clip: to.id,
            edge: Edge::In,
            needed: before,
            available: math::div(to.source_in, to.speed)?,
        });
    }
    Ok(())
}

/// Refuses an edit that makes a transition play source material past the known end of its
/// outgoing clip's media, beyond what it played before the edit. Like trims, it leaves alone
/// a handle the catalog shortened after the transition was made, so projects stay editable.
/// Tracks the edit did not change are skipped, and so are transitions whose outgoing clip
/// plays the same source range as before (a track's flags or name changed, or another clip
/// on it moved), so an edit is only refused for what it changes.
pub(crate) fn check_handles(
    old: &Sequence,
    new: &Sequence,
    media: &[MediaRef],
) -> Result<(), EditError> {
    for track in &new.tracks {
        if track.transitions.is_empty() || old.tracks.iter().any(|t| Arc::ptr_eq(t, track)) {
            continue;
        }
        let old_track = old.tracks.iter().find(|t| t.id == track.id);
        for tr in &track.transitions {
            let Some(from) = track.clips.iter().find(|c| c.id == tr.from) else {
                continue;
            };
            if from.is_generator() || old_track.is_some_and(|t| plays_as_before(t, tr, from)) {
                continue;
            }
            let Some(duration) = media
                .iter()
                .find(|m| m.id == from.media)
                .and_then(|m| m.duration)
            else {
                continue;
            };
            let (_, after) = tr.try_around_cut()?;
            let out = from.try_source_out()?;
            let reach = math::add(out, math::mul(after, from.speed)?)?;
            // How far the transition reached before the edit; a new one reached nothing past
            // its clip's out point.
            let previous = || -> Option<Time> {
                let t = old_track?;
                let o = t.transitions.iter().find(|o| o.id == tr.id)?;
                let f = t.clips.iter().find(|c| c.id == o.from)?;
                if f.media != from.media {
                    return None;
                }
                let (_, after) = o.try_around_cut().ok()?;
                math::add(f.try_source_out().ok()?, math::mul(after, f.speed).ok()?).ok()
            };
            if reach > previous().unwrap_or(out) && reach > duration {
                let available = math::div(math::sub(duration, out)?, from.speed)?;
                return Err(EditError::NotEnoughHandles {
                    transition: tr.id,
                    clip: from.id,
                    edge: Edge::Out,
                    needed: after,
                    available: available.max(Time::ZERO),
                });
            }
        }
    }
    Ok(())
}

/// Whether `old` held transition `tr` unchanged with outgoing clip `from` playing the same
/// source range at the same speed, so `tr` reaches exactly as far past it as before.
fn plays_as_before(old: &Track, tr: &Transition, from: &Clip) -> bool {
    old.transitions.iter().any(|o| o == tr)
        && old.clips.iter().any(|c| {
            c.id == from.id
                && c.media == from.media
                && c.source_in == from.source_in
                && c.duration == from.duration
                && c.speed == from.speed
        })
}

/// A locked track must keep its clips and transitions and cannot be removed. Its flags may
/// change, so it can be unlocked, and so may its clips' links, which are a relationship rather
/// than a change to the clip (deleting a picture alone unlinks its sound on a locked track).
pub(crate) fn check_locks(old: &Sequence, new: &Sequence) -> Result<(), EditError> {
    for before in old.tracks.iter().filter(|t| t.locked) {
        match new.tracks.iter().find(|t| t.id == before.id) {
            None => return Err(EditError::TrackLocked(before.id)),
            Some(after)
                if !Arc::ptr_eq(after, before)
                    && (!same_ignoring_links(&after.clips, &before.clips)
                        || after.transitions != before.transitions) =>
            {
                return Err(EditError::TrackLocked(before.id));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn same_ignoring_links(a: &[Clip], b: &[Clip]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignoring_link(y))
}
