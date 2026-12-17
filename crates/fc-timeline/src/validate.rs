//! Invariants checked after every edit and on load.

use std::collections::HashSet;
use std::sync::Arc;

use fc_core::{ClipId, Time};

use crate::EditError;
use crate::model::{Clip, MediaRef, Operation, Sequence};

/// Largest numerator and denominator of a sequence frame rate: FFmpeg's rational range, so
/// every rate a file reports fits, and frame times stay far from overflow.
const MAX_RATE_PART: i64 = i32::MAX as i64;

/// The sequence has a usable frame rate and audio rate, and the clips on every track are
/// valid, sorted and non-overlapping, refer to known media and have unique operation IDs.
///
/// Source ranges are checked against media durations only by the edits that create or extend
/// them, so a project stays loadable when the catalog later reports a shorter file.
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
            if !known.contains(&clip.media) {
                return Err(EditError::NoSuchMedia(clip.media));
            }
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
    }
    Ok(())
}

/// Operation IDs are unique within a clip.
pub(crate) fn check_operations(clip: ClipId, operations: &[Operation]) -> Result<(), EditError> {
    for (i, op) in operations.iter().enumerate() {
        if operations[..i].iter().any(|o| o.id == op.id) {
            return Err(EditError::DuplicateOperation { clip, id: op.id });
        }
    }
    Ok(())
}

/// Positive duration and speed, non-negative start and source in, representable ends.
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
    if clip.source_in.is_negative() {
        return Err(EditError::OutsideMedia {
            media: clip.media,
            start: clip.source_in,
            end: source_out,
        });
    }
    Ok(())
}

/// A locked track must keep its clips and cannot be removed. Its flags may change, so it can be
/// unlocked, and so may its clips' links, which are a relationship rather than a change to the
/// clip (deleting a picture alone unlinks its sound on a locked track).
pub(crate) fn check_locks(old: &Sequence, new: &Sequence) -> Result<(), EditError> {
    for before in old.tracks.iter().filter(|t| t.locked) {
        match new.tracks.iter().find(|t| t.id == before.id) {
            None => return Err(EditError::TrackLocked(before.id)),
            Some(after)
                if !Arc::ptr_eq(after, before)
                    && !same_ignoring_links(&after.clips, &before.clips) =>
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
