//! Invariants checked after every edit and on load.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use fc_core::{ClipId, FrameRate, MediaId, Rational, Time};
use serde_json::Value;

use crate::file::{LoadLimits, NESTING, OPERATIONS};
use crate::generator::NO_MEDIA;
use crate::levels::check_levels;
use crate::model::{Clip, LinkGroup, MediaRef, Operation, Sequence, Track, TrackKind};
use crate::transition::{Transition, TransitionId};
use crate::{Edge, EditError, math};

/// Largest numerator and denominator of a sequence frame rate or a clip speed: FFmpeg's
/// rational range, so every rate a file reports fits, and frame times stay far from overflow.
const MAX_RATE_PART: i64 = i32::MAX as i64;

/// The longest time, either way, a project holds: 2^26 seconds, about 776 days. Every clip
/// start, end, length, source in and source out in a sequence that loads or that an edit
/// leaves lies within `-MAX_TIME..=MAX_TIME` (edits that would go beyond are refused with
/// [`EditError::TimeOutOfRange`]). A media duration beyond it loads as unknown.
///
/// That leaves room to convert without overflow: a frame index at any sequence rate (whose
/// parts are at most 2^31) is at most 2^57, a sample index at [`MAX_SAMPLE_RATE`] below
/// 2^46, a tick count in any FFmpeg time base at most 2^57 and nanoseconds below 2^56, so
/// `i64` sums of a few of them fit too.
pub const MAX_TIME: Time = Time::from_seconds(Rational::from_int(1 << 26));

/// The highest sequence audio rate: 768 kHz, the highest rate audio hardware records.
pub const MAX_SAMPLE_RATE: u32 = 768_000;

/// A sequence frame rate a project can hold: numerator and denominator at most
/// `MAX_RATE_PART`.
pub(crate) fn check_frame_rate(rate: FrameRate) -> Result<(), EditError> {
    let r = rate.as_rational();
    if r.num() > MAX_RATE_PART || r.den() > MAX_RATE_PART {
        return Err(EditError::InvalidFrameRate(rate));
    }
    Ok(())
}

/// The sequence has a usable frame rate and audio rate, and the clips on every track are
/// valid, sorted and non-overlapping, refer to known media (or are generators on video
/// tracks) and have unique, valid operations. Transitions join clips that meet, fit in them
/// and have the handles before each incoming clip's in point. Every time is within
/// [`MAX_TIME`].
///
/// Source ranges are checked against media durations only by the edits that create or extend
/// them (see [`check_handles`] for transitions), so a project stays loadable when the catalog
/// later reports a shorter file.
///
/// `known` says whether the project has a file. `old` is the sequence an edit was made to,
/// valid itself with the same media: what the edit left as it was needs no second look, so
/// checking takes little on a long film.
pub(crate) fn check_sequence(
    old: Option<&Sequence>,
    seq: &Sequence,
    known: impl Fn(&MediaId) -> bool,
) -> Result<(), EditError> {
    check_frame_rate(seq.frame_rate)?;
    if seq.audio_sample_rate == 0 || seq.audio_sample_rate > MAX_SAMPLE_RATE {
        return Err(EditError::InvalidSampleRate(seq.audio_sample_rate));
    }
    for track in &seq.tracks {
        let before = old.and_then(|old| old.tracks.iter().find(|t| t.id == track.id));
        if before.is_some_and(|b| Arc::ptr_eq(b, track)) {
            continue;
        }
        // A track keeps its kind, so its old clips are valid on it.
        let mut before = before.map_or(&[][..], |t| &t.clips);
        // The clip before this one, and whether it stands before this one in `before` too,
        // both unchanged.
        let mut previous: Option<(&Clip, bool)> = None;
        for clip in &track.clips {
            // Clips are taken out or put in at a few places, so the old version of one is
            // next, or one further.
            let skipped = before.iter().take(2).position(|c| c.id == clip.id);
            let was = skipped.map(|i| &before[i]);
            if let Some(i) = skipped {
                before = &before[i + 1..];
            }
            let same = was.is_some_and(|w| w.eq_ignoring_start(clip));
            let in_place = same && was.is_some_and(|w| w.timeline_start == clip.timeline_start);
            if !same {
                check_content(track, clip, &known)?;
            }
            if !in_place {
                check_clip_shape(clip)?;
            }
            if let Some((prev, prev_in_place)) = previous
                && !(in_place && prev_in_place && skipped == Some(0))
            {
                check_follows(track, prev, clip)?;
            }
            previous = Some((clip, in_place));
        }
        check_transitions(track)?;
    }
    Ok(())
}

/// What `clip` of `track` plays and its operations are valid.
pub(crate) fn check_content(
    track: &Track,
    clip: &Clip,
    known: impl Fn(&MediaId) -> bool,
) -> Result<(), EditError> {
    check_source(track, clip, known)?;
    check_operations(clip.id, &clip.operations)
}

/// [`check_sequence`] for a clip put at the end of `track`, valid without it.
pub(crate) fn check_last_clip(
    track: &Track,
    known: impl Fn(&MediaId) -> bool,
) -> Result<(), EditError> {
    let Some((last, rest)) = track.clips.split_last() else {
        return Ok(());
    };
    check_content(track, last, known)?;
    check_clip_shape(last)?;
    rest.last()
        .map_or(Ok(()), |before| check_follows(track, before, last))
}

/// `next` starts where `clip`, the one before it on `track`, ends, or later.
fn check_follows(track: &Track, clip: &Clip, next: &Clip) -> Result<(), EditError> {
    if clip.try_end()? > next.timeline_start {
        return Err(EditError::Overlap {
            track: track.id,
            first: clip.id,
            second: next.id,
        });
    }
    Ok(())
}

/// A file clip names known media; a generator clip has no media and sits on a video track.
fn check_source(
    track: &Track,
    clip: &Clip,
    known: impl Fn(&MediaId) -> bool,
) -> Result<(), EditError> {
    match &clip.generator {
        None if !known(&clip.media) => Err(EditError::NoSuchMedia(clip.media)),
        None => Ok(()),
        Some(_) if track.kind != TrackKind::Video => Err(EditError::WrongTrackKind {
            track: track.id,
            expected: TrackKind::Video,
        }),
        Some(g) if clip.media != NO_MEDIA => Err(EditError::InvalidGenerator(g.kind.clone())),
        Some(g) => g.check(),
    }
}

/// Levels of objects and arrays around the parameters of an operation in a project file.
pub(crate) const AROUND_OPERATION: u32 = 9;
/// Levels of objects and arrays around the parameters of a generator in a project file.
pub(crate) const AROUND_GENERATOR: u32 = 8;

/// A project file holding `params` inside `around` levels is not nested too deep to open.
/// Checked where an edit brings parameters, not for every clip after every edit.
pub(crate) fn check_nesting(params: &Value, around: u32) -> Result<(), EditError> {
    fn fits(value: &Value, levels: u32) -> bool {
        match value {
            Value::Array(items) => levels > 0 && items.iter().all(|v| fits(v, levels - 1)),
            Value::Object(fields) => levels > 0 && fields.values().all(|v| fits(v, levels - 1)),
            _ => true,
        }
    }
    let limit = LoadLimits::DEFAULT.max_depth;
    if !fits(params, limit - around) {
        return Err(EditError::TooComplex {
            what: NESTING,
            limit: limit.into(),
        });
    }
    Ok(())
}

/// There are no more operations than a project file may hold for one clip, their IDs are
/// unique, and the opacity and gain this build reads are valid.
pub(crate) fn check_operations(clip: ClipId, operations: &[Operation]) -> Result<(), EditError> {
    let limit = LoadLimits::DEFAULT.max_operations;
    if u64::try_from(operations.len()).unwrap_or(u64::MAX) > limit {
        return Err(EditError::TooComplex {
            what: OPERATIONS,
            limit,
        });
    }
    // Pairwise for the few a clip usually has; a set for long lists from a file.
    if operations.len() <= 32 {
        for (i, op) in operations.iter().enumerate() {
            if operations[..i].iter().any(|o| o.id == op.id) {
                return Err(EditError::DuplicateOperation { clip, id: op.id });
            }
        }
    } else {
        let mut seen = HashSet::with_capacity(operations.len());
        if let Some(op) = operations.iter().find(|op| !seen.insert(op.id)) {
            return Err(EditError::DuplicateOperation { clip, id: op.id });
        }
    }
    check_levels(clip, operations)
}

/// `t` is within [`MAX_TIME`] either way.
pub(crate) fn check_range(t: Time) -> Result<(), EditError> {
    if t > MAX_TIME || t < -MAX_TIME {
        Err(EditError::TimeOutOfRange(t))
    } else {
        Ok(())
    }
}

/// Positive duration and speed (with parts no larger than a frame rate's), non-negative start
/// and (except for generators) source in, representable ends, and every time within
/// [`MAX_TIME`].
pub(crate) fn check_clip_shape(clip: &Clip) -> Result<(), EditError> {
    if !clip.duration.seconds().is_positive() {
        return Err(EditError::EmptyClip);
    }
    let speed = clip.speed;
    if !speed.is_positive() || speed.num() > MAX_RATE_PART || speed.den() > MAX_RATE_PART {
        return Err(EditError::InvalidSpeed(speed));
    }
    if clip.timeline_start.is_negative() {
        return Err(EditError::NegativeTime(clip.timeline_start));
    }
    check_range(clip.timeline_start)?;
    check_range(clip.duration)?;
    check_range(clip.source_in)?;
    check_range(clip.try_end()?)?;
    let source_out = clip.try_source_out()?;
    check_range(source_out)?;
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
        check_range(tr.duration)?;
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
pub(crate) fn check_head(tr: &Transition, to: &Clip, before: Time) -> Result<(), EditError> {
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
/// on it moved), so an edit is only refused for what it changes. Transitions must be in cut
/// order in both sequences.
pub(crate) fn check_handles(
    old: &Sequence,
    new: &Sequence,
    media: &[MediaRef],
) -> Result<(), EditError> {
    let mut durations = None;
    for track in &new.tracks {
        if track.transitions.is_empty() || old.tracks.iter().any(|t| Arc::ptr_eq(t, track)) {
            continue;
        }
        let old_track = old.tracks.iter().find(|t| t.id == track.id);
        let before: HashMap<TransitionId, (&Transition, &Clip)> = old_track
            .into_iter()
            .flat_map(|t| outgoing(t))
            .map(|(tr, from)| (tr.id, (tr, from)))
            .collect();
        for (tr, from) in outgoing(track) {
            let before = before.get(&tr.id).copied();
            if from.is_generator() || before.is_some_and(|b| plays_as_before(b, (tr, from))) {
                continue;
            }
            let durations = durations.get_or_insert_with(|| {
                let known = media.iter().filter_map(|m| Some((m.id, m.duration?)));
                known.collect::<HashMap<MediaId, Time>>()
            });
            check_tail(before, (tr, from), durations.get(&from.media).copied())?;
        }
    }
    Ok(())
}

/// [`check_handles`] for one transition and its outgoing clip, whose media is `known` to be
/// that long. `before`: the two before the edit, if the transition was there.
pub(crate) fn check_tail(
    before: Option<(&Transition, &Clip)>,
    (tr, from): (&Transition, &Clip),
    known: Option<Time>,
) -> Result<(), EditError> {
    let Some(duration) = known.filter(|_| !from.is_generator()) else {
        return Ok(());
    };
    let (_, after) = tr.try_around_cut()?;
    let out = from.try_source_out()?;
    let reach = math::add(out, math::mul(after, from.speed)?)?;
    // How far the transition reached before the edit; a new one reached nothing past its
    // clip's out point.
    let previous = || -> Option<Time> {
        let (o, f) = before.filter(|(_, f)| f.media == from.media)?;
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
    Ok(())
}

/// Each transition of `track`, which must be in cut order, with its outgoing clip.
fn outgoing(track: &Track) -> impl Iterator<Item = (&Transition, &Clip)> {
    let mut clips = track.clips.iter();
    let transitions = track.transitions.iter();
    transitions.filter_map(move |tr| Some((tr, clips.find(|c| c.id == tr.from)?)))
}

/// Whether a transition is unchanged and its outgoing clip plays the same source range at the
/// same speed, so it reaches exactly as far past the clip as before.
fn plays_as_before(old: (&Transition, &Clip), new: (&Transition, &Clip)) -> bool {
    let range = |c: &Clip| (c.media, c.source_in, c.duration, c.speed);
    old.0 == new.0 && range(old.1) == range(new.1)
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

/// Refuses a ripple that moves the clips of one link group by different amounts, which would
/// change how a picture and its sound line up: a J-cut's sound left behind while its picture
/// moves, say. `named` are the clips the edit changes on purpose (the trimmed or retimed clip,
/// and its partners when the edit includes them), which may change on their own.
///
/// Ripples move later clips without changing them otherwise, so comparing starts is enough.
/// Clips on tracks the edit left untouched stay where they were.
pub(crate) fn check_sync(
    old: &Sequence,
    new: &Sequence,
    named: &[ClipId],
) -> Result<(), EditError> {
    // How far the first linked clip seen of each group moved.
    let mut moved: HashMap<LinkGroup, (ClipId, Time)> = HashMap::new();
    let mut untouched = Vec::new();
    for track in &new.tracks {
        let Some(before) = old.tracks.iter().find(|t| t.id == track.id) else {
            continue;
        };
        if Arc::ptr_eq(before, track) {
            untouched.push(track);
            continue;
        }
        let starts: HashMap<ClipId, Time> = before
            .clips
            .iter()
            .filter(|c| c.link.is_some())
            .map(|c| (c.id, c.timeline_start))
            .collect();
        for clip in &track.clips {
            let (Some(group), Some(&start)) = (clip.link, starts.get(&clip.id)) else {
                continue;
            };
            if named.contains(&clip.id) {
                continue;
            }
            let shift = math::sub(clip.timeline_start, start)?;
            let &mut (first, first_shift) = moved.entry(group).or_insert((clip.id, shift));
            if first_shift != shift {
                return Err(out_of_sync((clip.id, shift), first));
            }
        }
    }
    if moved.values().all(|&(_, shift)| shift == Time::ZERO) {
        return Ok(());
    }
    for track in untouched {
        for clip in &track.clips {
            if let Some(group) = clip.link
                && !named.contains(&clip.id)
                && let Some(&(first, shift)) = moved.get(&group)
                && shift != Time::ZERO
            {
                return Err(EditError::BreaksSync {
                    moved: first,
                    partner: clip.id,
                });
            }
        }
    }
    Ok(())
}

/// `clip` moved by `shift`, unlike `other`: names the one that moved as `moved`.
fn out_of_sync((clip, shift): (ClipId, Time), other: ClipId) -> EditError {
    if shift == Time::ZERO {
        EditError::BreaksSync {
            moved: other,
            partner: clip,
        }
    } else {
        EditError::BreaksSync {
            moved: clip,
            partner: other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Edit, NewClip, Project};

    /// Looking only at what changed finds exactly what looking at everything finds, whatever
    /// was done to a valid sequence.
    #[test]
    fn checking_the_change_is_checking_everything() {
        let f = |n: i64| FrameRate::FPS_24.time_of_frame(n);
        let mut p = Project::new();
        let media = p.add_media("a.mov");
        let seq = p.add_sequence("s", FrameRate::FPS_24);
        let track = p.apply(
            seq,
            Edit::AddTrack {
                kind: TrackKind::Video,
                index: None,
            },
        );
        let track = track.unwrap().track.unwrap();
        for i in 0..12 {
            // Half of the cuts have a gap after them.
            let edit = Edit::Overwrite {
                tracks: vec![track],
                at: f(i * 20 + i / 2),
                clip: NewClip::new(media, f(30), f(20)),
            };
            p.apply(seq, edit).unwrap();
        }
        let old = p.sequence(seq).unwrap().clone();
        let mut state = 7_u64;
        let mut random = |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % n
        };
        let (mut refused, mut fine) = (0, 0);
        for _ in 0..4000 {
            let mut new = old.clone();
            let clips = &mut Arc::make_mut(&mut new.tracks[0]).clips;
            for _ in 0..1 + random(3) {
                let i = random(clips.len());
                match random(8) {
                    0 => clips[i].timeline_start += f(random(5) as i64 - 2),
                    1 => clips[i].duration += f(random(4) as i64 - 2),
                    2 => clips[i].duration = Time::ZERO,
                    3 => clips[i].media = fc_core::MediaId(99),
                    4 => clips[i].source_in = -f(1),
                    5 => {
                        clips.remove(i);
                    }
                    6 => {
                        let clip = clips[i].clone();
                        clips.insert(random(clips.len()), clip);
                    }
                    _ => clips.swap(i, random(12).min(i)),
                }
            }
            let known = |id: &MediaId| p.media.iter().any(|m| m.id == *id);
            let whole = check_sequence(None, &new, known);
            assert_eq!(check_sequence(Some(&old), &new, known), whole);
            match whole {
                Ok(()) => fine += 1,
                Err(_) => refused += 1,
            }
        }
        assert!(
            refused > 1000 && fine > 200,
            "{refused} refused, {fine} fine"
        );
    }
}
