//! Time queries: what is visible and audible at a timeline time.

use std::ops::Range;

use fc_core::{ClipId, MediaId, Rational, Rounding, Time, TrackId};

use crate::model::{Clip, Sequence, Track, TrackKind};

/// One clip present at a timeline time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layer {
    pub track: TrackId,
    pub clip: ClipId,
    pub media: MediaId,
    /// Exact source time to show or play, in seconds from the start of the media.
    pub source_time: Time,
    /// Source seconds per timeline second.
    pub speed: Rational,
}

/// Everything present at one timeline time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moment {
    pub time: Time,
    /// Visible file-backed video, top layer first. Hidden tracks are left out; covered layers
    /// are not, the compositor decides what is covered. Generator clips (titles, colors) are
    /// left out too: see [`Sequence::composite_at`].
    pub video: Vec<Layer>,
    /// Audible clips in track order (A1 first).
    pub audio: Vec<Layer>,
}

/// Part of an audible clip inside a requested timeline range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudibleRange {
    pub track: TrackId,
    pub clip: ClipId,
    pub media: MediaId,
    pub timeline: Range<Time>,
    pub source: Range<Time>,
    pub speed: Rational,
}

impl Sequence {
    /// End of the last clip on any track.
    pub fn duration(&self) -> Time {
        self.tracks().map(Track::end).max().unwrap_or(Time::ZERO)
    }

    /// `time` moved onto the sequence's frame grid.
    pub fn snap(&self, time: Time, rounding: Rounding) -> Time {
        self.frame_rate
            .time_of_frame(self.frame_rate.frame_at(time, rounding))
    }

    /// Visible video layers and audible clips at `time`, with exact source times: the clip
    /// under `time` on each track, as if every transition were a cut, without generator
    /// clips. [`Sequence::composite_at`] reports transitions, generators and opacity.
    pub fn at(&self, time: Time) -> Moment {
        let layer = |t: &Track| {
            let clip = t.clip_at(time).filter(|c| !c.is_generator())?;
            Some(Layer {
                track: t.id,
                clip: clip.id,
                media: clip.media,
                source_time: clip.map_to_source(time)?,
                speed: clip.speed,
            })
        };
        let mut video: Vec<Layer> = self
            .active_tracks(TrackKind::Video)
            .filter_map(layer)
            .collect();
        video.reverse();
        let audio = self
            .active_tracks(TrackKind::Audio)
            .filter_map(layer)
            .collect();
        Moment { time, video, audio }
    }

    /// [`Sequence::at`] the start of frame `index`.
    pub fn at_frame(&self, index: i64) -> Moment {
        self.at(self.frame_rate.time_of_frame(index))
    }

    /// Audible clip parts within `range`, in track order and then time order: each clip's own
    /// range at full level, as if every transition were a cut. [`Sequence::audio_parts`] adds
    /// crossfades, gains and fades.
    pub fn audible(&self, range: Range<Time>) -> Vec<AudibleRange> {
        let mut out = Vec::new();
        for track in self.active_tracks(TrackKind::Audio) {
            let first = track
                .clips
                .partition_point(|c| c.timeline_end() <= range.start);
            for clip in track.clips[first..]
                .iter()
                .take_while(|c| c.timeline_start < range.end)
            {
                if let Some(part) = audible_part(track, clip, &range) {
                    out.push(part);
                }
            }
        }
        out
    }

    /// Tracks of `kind` that are not muted and, if any track of that kind is soloed, soloed.
    pub(crate) fn active_tracks(&self, kind: TrackKind) -> impl DoubleEndedIterator<Item = &Track> {
        let solo = self.tracks_of(kind).any(|t| t.solo);
        self.tracks
            .iter()
            .map(|t| &**t)
            .filter(move |t| t.kind == kind && !t.muted && (t.solo || !solo))
    }
}

fn audible_part(track: &Track, clip: &Clip, range: &Range<Time>) -> Option<AudibleRange> {
    let start = clip.timeline_start.max(range.start);
    let end = clip.timeline_end().min(range.end);
    if start >= end {
        return None;
    }
    Some(AudibleRange {
        track: track.id,
        clip: clip.id,
        media: clip.media,
        source: clip.map_to_source(start)?..clip.map_to_source(end)?,
        timeline: start..end,
        speed: clip.speed,
    })
}
