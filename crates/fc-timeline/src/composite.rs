//! Compositing queries: the layers to blend at a time, and the sound to mix over a range.
//!
//! Each video track contributes one layer: a clip, or the two clips of a running transition.
//! Layers come top first and stop at the first opaque one, so the engine never decodes what is
//! covered. Audio parts carry an envelope with the clip's gain, fades and crossfades.

use std::f64::consts::FRAC_PI_2;
use std::ops::{ControlFlow, Range};

use fc_core::{ClipId, FrameRate, MediaId, Rational, Time, TrackId};

use crate::generator::ClipSource;
use crate::model::{Clip, Sequence, Track, TrackKind};
use crate::transition::{Transition, TransitionId, TransitionKind};

/// What to draw at one timeline time.
#[derive(Debug, Clone, PartialEq)]
pub struct Composite<'a> {
    pub time: Time,
    /// One layer per visible video track with something at `time`, top first. Stops at the
    /// first opaque layer: the tracks below it are covered and left out.
    pub layers: Vec<VideoLayer<'a>>,
}

impl Composite<'_> {
    /// Whether the bottom layer covers the whole frame, so nothing (not even black) shows
    /// through.
    pub fn is_covered(&self) -> bool {
        self.layers.last().is_some_and(|l| l.opaque)
    }
}

/// One video track's contribution at a time.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoLayer<'a> {
    pub track: TrackId,
    pub content: LayerContent<'a>,
    /// Hides everything below. True when every clip in the layer is a file or a solid color
    /// at full opacity (a transition between two such clips is opaque throughout). Titles
    /// are overlays and never opaque.
    pub opaque: bool,
}

impl<'a> VideoLayer<'a> {
    /// The clips to draw: one, or the outgoing and incoming clips of a transition.
    pub fn clips(&self) -> impl Iterator<Item = &ClipLayer<'a>> + '_ {
        let (first, second) = match &self.content {
            LayerContent::Clip(c) => (c, None),
            LayerContent::Transition(t) => (&t.outgoing, Some(&t.incoming)),
        };
        std::iter::once(first).chain(second)
    }
}

/// A single clip, or two clips passing into each other.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerContent<'a> {
    Clip(ClipLayer<'a>),
    Transition(TransitionLayer<'a>),
}

/// A clip as drawn at one time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipLayer<'a> {
    pub clip: ClipId,
    /// The file to decode or the generator to draw.
    pub source: ClipSource<'a>,
    /// Exact source time (the generator's clock for a generator). Inside a transition it may
    /// lie in the clip's handle, beyond its own source range.
    pub source_time: Time,
    /// Source seconds per timeline second.
    pub speed: Rational,
    /// Opacity at this time, fades included, in 0..1.
    pub opacity: f32,
}

impl ClipLayer<'_> {
    fn is_opaque(&self) -> bool {
        self.opacity >= 1.0
            && match self.source {
                ClipSource::Media(_) => true,
                ClipSource::Generator(g) => g.is_opaque(),
            }
    }
}

/// A running transition.
#[derive(Debug, Clone, PartialEq)]
pub struct TransitionLayer<'a> {
    pub transition: TransitionId,
    pub kind: &'a TransitionKind,
    /// How far the transition has run: 0 at its start, approaching 1 at its end.
    pub progress: Rational,
    /// The progress at which a dip shows only its color: the frame start nearest its
    /// midpoint, so every dip that covers a frame start shows its color alone on one frame.
    /// 1/2 when the midpoint is on the frame grid, and for kinds that are not dips.
    pub turn: Rational,
    pub outgoing: ClipLayer<'a>,
    pub incoming: ClipLayer<'a>,
}

impl TransitionLayer<'_> {
    /// Blend weights of the outgoing and incoming clips, the one way to get them, shared by
    /// preview and export so they blend identically. For a dip the rest of the weight goes to
    /// [`TransitionKind::dip_color`]: the outgoing picture fades to the color until
    /// [`TransitionLayer::turn`] and the incoming one rises from it after, so the frame at the
    /// turn is the color alone. Otherwise the two weights sum to 1.
    pub fn weights(&self) -> (f32, f32) {
        self.kind
            .weights(self.progress.to_f64() as f32, self.turn.to_f64() as f32)
    }
}

/// Part of a clip heard inside a requested timeline range.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioPart {
    pub track: TrackId,
    pub clip: ClipId,
    pub media: MediaId,
    /// Where the clip is heard within the request. Inside a crossfade it extends beyond the
    /// clip's own range, into its handle; inside a dip it ends (or starts) where the dip is
    /// silent, the instant its picture shows only its color ([`TransitionLayer::turn`]).
    pub timeline: Range<Time>,
    pub source: Range<Time>,
    pub speed: Rational,
    /// Level over `timeline`.
    pub envelope: Envelope,
}

/// A clip's level over time: its gain, then at most one rise from silence (a fade in or the
/// incoming side of a transition) and one fall to silence (a fade out or the outgoing side).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Envelope {
    /// The clip's gain as a factor on samples (1 leaves them unchanged).
    pub gain: f32,
    pub rise: Option<Ramp>,
    pub fall: Option<Ramp>,
}

impl Envelope {
    /// Factor on samples at `time`. Rises and falls follow an equal-power curve (a quarter
    /// sine), so the two sides of a crossfade keep uncorrelated material at an even loudness.
    pub fn gain_at(&self, time: Time) -> f32 {
        let mut g = f64::from(self.gain);
        if let Some(r) = self.rise {
            g *= (r.position(time) * FRAC_PI_2).sin();
        }
        if let Some(r) = self.fall {
            g *= ((1.0 - r.position(time)) * FRAC_PI_2).sin();
        }
        g as f32
    }
}

/// A timeline range over which a level moves between silence and full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ramp {
    pub start: Time,
    pub end: Time,
}

impl Ramp {
    /// Where `time` lies along the ramp: 0 before its start, 1 at or after its end. A ramp
    /// of no length (a dip of one frame turning on its first frame) is a step, complete at
    /// its instant.
    pub fn position(&self, time: Time) -> f64 {
        if time >= self.end {
            return 1.0;
        }
        if time <= self.start {
            return 0.0;
        }
        let (done, length) = (time - self.start, self.end - self.start);
        done.seconds().checked_div(length.seconds()).map_or_else(
            // Too fine to divide exactly; one too short to measure is complete.
            |_| (done.as_secs_f64() / length.as_secs_f64()).min(1.0),
            Rational::to_f64,
        )
    }
}

impl Sequence {
    /// The layers to draw at `time`: per visible video track, top first, the clip there or the
    /// two clips of a running transition with its progress, each with its exact source time
    /// and opacity. Stops after the first opaque layer.
    pub fn composite_at(&self, time: Time) -> Composite<'_> {
        let mut layers = Vec::new();
        self.composite_into(time, &mut layers);
        Composite { time, layers }
    }

    /// [`Sequence::composite_at`] into a list the caller keeps: `layers` is cleared and
    /// refilled, so drawing frame after frame from one sequence allocates nothing once the
    /// list has room for the deepest stack. The frame is covered when the last layer is
    /// opaque.
    pub fn composite_into<'a>(&'a self, time: Time, layers: &mut Vec<VideoLayer<'a>>) {
        layers.clear();
        for track in self.active_tracks(TrackKind::Video).rev() {
            if let Some(layer) = video_layer(track, time, self.frame_rate) {
                let opaque = layer.opaque;
                layers.push(layer);
                if opaque {
                    break;
                }
            }
        }
    }

    /// [`Sequence::composite_at`] the start of frame `index`.
    pub fn composite_at_frame(&self, index: i64) -> Composite<'_> {
        self.composite_at(self.frame_rate.time_of_frame(index))
    }

    /// What is heard within `range`: per audible track (A1 first), each clip heard there in
    /// time order, with its envelope. During a crossfade both clips are listed.
    pub fn audio_parts(&self, range: Range<Time>) -> Vec<AudioPart> {
        let mut out = Vec::new();
        self.audio_parts_into(range, &mut out);
        out
    }

    /// [`Sequence::audio_parts`] into a list the caller keeps: `out` is cleared and refilled,
    /// so a mixer asking block after block allocates nothing once the list has grown.
    pub fn audio_parts_into(&self, range: Range<Time>, out: &mut Vec<AudioPart>) {
        out.clear();
        self.each_audio_part(range, |part| {
            out.push(part);
            ControlFlow::Continue(())
        });
    }

    /// Whether anything is heard at all: [`Sequence::audio_parts`] of the whole sequence isn't
    /// empty. Looks no further than the first part.
    pub fn has_sound(&self) -> bool {
        let mut found = false;
        self.each_audio_part(Time::ZERO..self.duration(), |_| {
            found = true;
            ControlFlow::Break(())
        });
        found
    }

    /// Hands [`Sequence::audio_parts`] to `visit` one by one, until it breaks off.
    fn each_audio_part(
        &self,
        range: Range<Time>,
        mut visit: impl FnMut(AudioPart) -> ControlFlow<()>,
    ) {
        for track in self.active_tracks(TrackKind::Audio) {
            // The clip before the first one under the range may cross-fade into it.
            let first = track
                .clips
                .partition_point(|c| c.timeline_end() <= range.start)
                .saturating_sub(1);
            for (ci, clip) in track.clips.iter().enumerate().skip(first) {
                let (heard, envelope) = audible_extent(track, ci, self.frame_rate);
                // Later clips are heard no earlier than this one starts.
                if clip.timeline_start >= range.end && heard.start >= range.end {
                    break;
                }
                let (start, end) = (heard.start.max(range.start), heard.end.min(range.end));
                if start >= end || clip.is_generator() {
                    continue;
                }
                let part = AudioPart {
                    track: track.id,
                    clip: clip.id,
                    media: clip.media,
                    timeline: start..end,
                    source: clip.map_to_source(start)..clip.map_to_source(end),
                    speed: clip.speed,
                    envelope,
                };
                if visit(part).is_break() {
                    return;
                }
            }
        }
    }
}

/// Layer of `track` (on a sequence at `rate`) at `time`, if a clip is there.
fn video_layer(track: &Track, time: Time, rate: FrameRate) -> Option<VideoLayer<'_>> {
    let ci = track
        .clips
        .partition_point(|c| c.timeline_start <= time)
        .checked_sub(1)?;
    let clip = &track.clips[ci];
    if clip.timeline_end() <= time {
        return None;
    }
    let content = match running_transition(track, ci, time) {
        Some((tr, oi, start)) => {
            let progress_at = |t: Time| (t - start).seconds() / tr.duration.seconds();
            let progress = progress_at(time);
            let turn = if tr.kind.is_dip() {
                progress_at(tr.turn_at(track.clips[oi].timeline_end(), rate))
            } else {
                Rational::new(1, 2)
            };
            LayerContent::Transition(TransitionLayer {
                transition: tr.id,
                kind: &tr.kind,
                progress,
                turn,
                outgoing: clip_layer(track, &track.clips[oi], time),
                incoming: clip_layer(track, &track.clips[oi + 1], time),
            })
        }
        None => LayerContent::Clip(clip_layer(track, clip, time)),
    };
    let opaque = match &content {
        LayerContent::Clip(c) => c.is_opaque(),
        LayerContent::Transition(t) => t.outgoing.is_opaque() && t.incoming.is_opaque(),
    };
    Some(VideoLayer {
        track: track.id,
        content,
        opaque,
    })
}

/// The transition running at `time` on clip `ci` (which covers `time`): its outgoing clip's
/// index and its start.
fn running_transition(track: &Track, ci: usize, time: Time) -> Option<(&Transition, usize, Time)> {
    let clip = &track.clips[ci];
    if let Some(tr) = track.transition_from(clip.id)
        && track.clips.get(ci + 1).is_some_and(|next| next.id == tr.to)
    {
        let start = tr.span(clip.timeline_end()).start;
        if time >= start {
            return Some((tr, ci, start));
        }
    }
    if let Some(tr) = track.transition_to(clip.id)
        && ci > 0
        && track.clips[ci - 1].id == tr.from
    {
        let span = tr.span(clip.timeline_start);
        if time < span.end {
            return Some((tr, ci - 1, span.start));
        }
    }
    None
}

fn clip_layer<'a>(track: &'a Track, clip: &'a Clip, time: Time) -> ClipLayer<'a> {
    let o = clip.opacity();
    let mut opacity = o.value.clamp(0.0, 1.0);
    if let Some(r) = fade_in(track, clip, o.fade_in) {
        opacity *= r.position(time);
    }
    if let Some(r) = fade_out(track, clip, o.fade_out) {
        opacity *= 1.0 - r.position(time);
    }
    ClipLayer {
        clip: clip.id,
        source: clip.source(),
        source_time: clip.map_to_source(time),
        speed: clip.speed,
        opacity: opacity as f32,
    }
}

/// The fade at the clip's in point, shortened to the clip, unless a transition is there.
fn fade_in(track: &Track, clip: &Clip, fade: Time) -> Option<Ramp> {
    if !fade.seconds().is_positive() || track.transition_to(clip.id).is_some() {
        return None;
    }
    Some(Ramp {
        start: clip.timeline_start,
        end: clip.timeline_start + fade.min(clip.duration),
    })
}

/// The fade at the clip's out point, shortened to the clip, unless a transition is there.
fn fade_out(track: &Track, clip: &Clip, fade: Time) -> Option<Ramp> {
    if !fade.seconds().is_positive() || track.transition_from(clip.id).is_some() {
        return None;
    }
    let end = clip.timeline_end();
    Some(Ramp {
        start: end - fade.min(clip.duration),
        end,
    })
}

/// Where clip `ci` of an audio track (on a sequence at `rate`) is heard, and its envelope.
fn audible_extent(track: &Track, ci: usize, rate: FrameRate) -> (Range<Time>, Envelope) {
    let clip = &track.clips[ci];
    let gain = clip.gain();
    let mut heard = clip.timeline_start..clip.timeline_end();
    let mut rise = fade_in(track, clip, gain.fade_in);
    let mut fall = fade_out(track, clip, gain.fade_out);
    if let Some(tr) = track.transition_to(clip.id) {
        let (span, turn) = sound_span(tr, clip.timeline_start, rate);
        let ramp = Ramp {
            start: turn.unwrap_or(span.start),
            end: span.end,
        };
        heard.start = ramp.start;
        rise = Some(ramp);
    }
    if let Some(tr) = track.transition_from(clip.id) {
        let (span, turn) = sound_span(tr, clip.timeline_end(), rate);
        let ramp = Ramp {
            start: span.start,
            end: turn.unwrap_or(span.end),
        };
        heard.end = ramp.end;
        fall = Some(ramp);
    }
    let envelope = Envelope {
        gain: gain.linear() as f32,
        rise,
        fall,
    };
    (heard, envelope)
}

/// The span of `tr` at `cut` and, for a dip, where it is silent: the instant the picture
/// shows only the dip's color ([`Transition::turn_at`]).
fn sound_span(tr: &Transition, cut: Time, rate: FrameRate) -> (Range<Time>, Option<Time>) {
    let turn = tr.kind.is_dip().then(|| tr.turn_at(cut, rate));
    (tr.span(cut), turn)
}
