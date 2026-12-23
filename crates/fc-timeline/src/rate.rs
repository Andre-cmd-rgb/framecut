//! Changing a sequence's frame rate.
//!
//! The cuts of pictures lie on the frames they were made at, so the rate is fixed once a clip
//! of a file with a picture is on the timeline. Titles, colors and sound have no frames of
//! their own: a film that starts with a title or a song still takes the rate of its first shot.

use fc_core::{FrameRate, MediaId, Rounding, Time};

use crate::error::EditError;
use crate::math;
use crate::model::{Clip, MediaRef, Sequence, TrackKind};

impl Sequence {
    /// Whether [`crate::Edit::SetFrameRate`] can give the sequence another rate: no video track
    /// has a clip of a file, no track with clips is locked, and there are no transitions, which
    /// may only just fit the clips they join.
    pub fn frame_rate_is_free(&self) -> bool {
        self.tracks().all(|t| {
            let moves = |c: &Clip| t.kind() == TrackKind::Audio || c.is_generator();
            t.clips().is_empty()
                || !t.flags().locked && t.transitions().is_empty() && t.clips().iter().all(moves)
        })
    }

    /// The sequence as [`crate::Edit::SetFrameRate`] makes it: to work out where something goes
    /// that is placed on it in the same step.
    pub fn at_frame_rate(
        &self,
        rate: FrameRate,
        media: &[MediaRef],
    ) -> Result<Sequence, EditError> {
        let mut moved = self.clone();
        moved.change_rate(rate, media)?;
        Ok(moved)
    }

    /// Sets the rate and moves what is there to the nearest frames of it. Clips that met still
    /// meet, except where sound has nothing left to fill the rest of its last frame.
    pub(crate) fn change_rate(
        &mut self,
        rate: FrameRate,
        media: &[MediaRef],
    ) -> Result<(), EditError> {
        if !self.frame_rate_is_free() {
            return Err(EditError::SequenceNotEmpty);
        }
        self.frame_rate = rate;
        for ti in 0..self.tracks.len() {
            if self.tracks[ti].clips.is_empty() {
                continue;
            }
            move_to_frames(&mut self.track_mut(ti).clips, rate, media)?;
        }
        Ok(())
    }
}

/// Moves the clips of a track, in order, to the nearest frames of `rate`.
pub(crate) fn move_to_frames(
    clips: &mut [Clip],
    rate: FrameRate,
    media: &[MediaRef],
) -> Result<(), EditError> {
    let nearest = |t: Time| rate.frame_at(t, Rounding::Nearest);
    let mut free = 0;
    for clip in clips {
        let first = nearest(clip.timeline_start).max(free);
        let end = nearest(clip.try_end()?).max(first + 1);
        let start = rate.time_of_frame(first);
        let mut duration = math::sub(rate.time_of_frame(end), start)?;
        if end > first + 1 && duration > clip.duration && !has(media, clip, duration)? {
            duration = math::sub(rate.time_of_frame(end - 1), start)?;
        }
        (clip.timeline_start, clip.duration) = (start, duration);
        free = end;
    }
    Ok(())
}

/// Whether the source of `clip` lasts for `duration` from its in point, as far as is known.
fn has(media: &[MediaRef], clip: &Clip, duration: Time) -> Result<bool, EditError> {
    if clip.is_generator() {
        return Ok(true);
    }
    let length = |id: MediaId| media.iter().find(|m| m.id == id)?.duration;
    let end = math::add(clip.source_in, math::mul(duration, clip.speed)?)?;
    Ok(length(clip.media).is_none_or(|length| end <= length))
}
