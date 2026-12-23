//! Changing a sequence's frame rate.
//!
//! The cuts of pictures lie on the frames they were made at, so the rate is fixed once a clip
//! of a file with a picture is on the timeline. Titles, colors and sound have no frames of
//! their own: a film that starts with a title or a song still takes the rate of its first shot.

use std::collections::HashMap;

use fc_core::{FrameRate, MediaId, Rational, Rounding, Time};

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
    ///
    /// Only the cuts move: what is heard stays where it is in time, so that a song cut in pieces
    /// still plays without a skip and sounds on several tracks stay together.
    pub(crate) fn change_rate(
        &mut self,
        rate: FrameRate,
        media: &[MediaRef],
    ) -> Result<(), EditError> {
        if !self.frame_rate_is_free() {
            return Err(EditError::SequenceNotEmpty);
        }
        self.frame_rate = rate;
        let nearest = |t: Time| rate.frame_at(t, Rounding::Nearest);
        // Where a clip's first frame is now before the start of its file, there is nothing to
        // fill it with: the file moves earlier by that much (half a frame at most), in all its
        // clips.
        let mut earlier: HashMap<Lies, Time> = HashMap::new();
        let mut frames = Vec::with_capacity(self.tracks.len());
        for track in &self.tracks {
            let mut free = 0;
            let mut on_track = Vec::with_capacity(track.clips.len());
            for clip in &track.clips {
                let first = nearest(clip.timeline_start).max(free);
                let end = nearest(clip.try_end()?).max(first + 1);
                free = end;
                on_track.push(first..end);
                if let Some(file) = Lies::of(clip)? {
                    let missing = math::sub(file.start, rate.time_of_frame(first))?;
                    if missing > Time::ZERO {
                        let by = earlier.entry(file).or_insert(missing);
                        *by = missing.max(*by);
                    }
                }
            }
            frames.push(on_track);
        }
        for (ti, on_track) in frames.into_iter().enumerate() {
            if on_track.is_empty() {
                continue;
            }
            for (clip, frames) in self.track_mut(ti).clips.iter_mut().zip(on_track) {
                let start = rate.time_of_frame(frames.start);
                let mut duration = math::sub(rate.time_of_frame(frames.end), start)?;
                if let Some(file) = Lies::of(clip)? {
                    let by = earlier.get(&file).copied().unwrap_or(Time::ZERO);
                    let by = math::add(math::sub(start, clip.timeline_start)?, by)?;
                    let source_in = math::add(clip.source_in, math::mul(by, clip.speed)?)?;
                    let out = math::add(source_in, math::mul(duration, clip.speed)?)?;
                    if frames.end > frames.start + 1
                        && out > clip.try_source_out()?
                        && length(media, clip.media).is_some_and(|length| out > length)
                    {
                        duration = math::sub(rate.time_of_frame(frames.end - 1), start)?;
                    }
                    clip.source_in = source_in;
                }
                (clip.timeline_start, clip.duration) = (start, duration);
            }
        }
        Ok(())
    }
}

/// A file as it lies on the timeline. The clips of one that lies in one place, on any track, are
/// in sync with each other.
#[derive(PartialEq, Eq, Hash)]
struct Lies {
    media: MediaId,
    speed: Rational,
    /// When its first sound would be heard.
    start: Time,
}

impl Lies {
    /// `None` for a title or a color.
    fn of(clip: &Clip) -> Result<Option<Lies>, EditError> {
        if clip.is_generator() {
            return Ok(None);
        }
        let before = math::div(clip.source_in, clip.speed)?;
        Ok(Some(Lies {
            media: clip.media,
            speed: clip.speed,
            start: math::sub(clip.timeline_start, before)?,
        }))
    }
}

/// How long the file is, as far as is known.
fn length(media: &[MediaRef], id: MediaId) -> Option<Time> {
    media.iter().find(|m| m.id == id)?.duration
}
