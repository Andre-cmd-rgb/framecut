//! What a timeline sounds like, compiled: every part heard on every audible track, with the
//! file that plays it, where it reads that file and its level over time.
//!
//! Compiled once per edit, then only looked up. Two programs can be compared over a range,
//! so an edit that leaves queued audio as it was doesn't touch it.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use fc_audio::{Envelope, MAX_RATIO, Ramp, SourceMap};
use fc_core::{MediaId, Rational, Time};
use fc_media::{AudioFormat, DamagePolicy};
use fc_timeline::{AudioPart, Sequence, TrackKind};

use crate::resolve::{AudioSource, FileVersion, SourceResolver};

/// Sample rates decoders are asked for as they are. Anything else (damaged metadata) is
/// converted by the decoder.
const NATIVE_RATES: Range<u32> = 1_000..1_000_000;

/// A sound stream and the format it is decoded to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Source {
    pub path: PathBuf,
    pub version: Option<FileVersion>,
    pub stream: u32,
    pub format: AudioFormat,
    pub damage: DamagePolicy,
}

impl Source {
    /// Decoded at its own rate, so the timeline alone decides where each sample goes, and as
    /// one channel if it has only one. More than two channels are mixed down to stereo by the
    /// decoder, which knows which speaker each is for. Damage in `originals`, which are for
    /// export, is an error: a film must not get silence where there was sound.
    fn new(source: AudioSource, originals: bool, rate: u32) -> Source {
        let format = decoded_format(&source, rate);
        Source {
            path: source.path,
            version: source.version,
            stream: source.stream,
            format,
            damage: if originals {
                DamagePolicy::Report
            } else {
                DamagePolicy::Tolerate
            },
        }
    }
}

/// The format `source` is decoded to for a mix at `rate`.
fn decoded_format(source: &AudioSource, rate: u32) -> AudioFormat {
    let own = source
        .format
        .filter(|f| NATIVE_RATES.contains(&f.sample_rate) && f.channels > 0);
    AudioFormat {
        sample_rate: own.map_or(rate, |f| f.sample_rate),
        channels: own.map_or(2, |f| f.channels.min(2)),
    }
}

/// Whether a clip of `source` at `speed` is silent in a mix at `rate`: so fast that nothing
/// recognizable is left (more than [`MAX_RATIO`] source samples per output sample).
pub fn too_fast_to_hear(source: &AudioSource, speed: Rational, rate: u32) -> bool {
    let own = decoded_format(source, rate).sample_rate;
    inaudible(&SourceMap::new(Time::ZERO, Time::ZERO, speed, own), rate)
}

fn inaudible(map: &SourceMap, rate: u32) -> bool {
    map.ratio(rate) > MAX_RATIO
}

/// Every source the audio tracks of `seq` have clips of, heard or not (a muted track may be
/// back in a moment).
pub(crate) fn sources(
    seq: &Sequence,
    resolver: &dyn SourceResolver,
    originals: bool,
    rate: u32,
) -> HashSet<Source> {
    let media: HashSet<MediaId> = seq
        .tracks_of(TrackKind::Audio)
        .flat_map(|t| t.clips())
        .map(|c| c.media)
        .collect();
    media
        .into_iter()
        .filter_map(|m| resolver.audio(m, originals))
        .map(|s| Source::new(s, originals, rate))
        .collect()
}

/// One clip's sound over its whole extent on the timeline, handles of its transitions
/// included.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Part {
    pub source: Arc<Source>,
    pub timeline: Range<Time>,
    pub map: SourceMap,
    pub envelope: Envelope,
}

impl Part {
    /// What is heard of this part within `range`, if anything: its extent cut to the range,
    /// and only the fades that move there.
    fn within(&self, range: &Range<Time>) -> Option<Part> {
        let timeline = self.timeline.start.max(range.start)..self.timeline.end.min(range.end);
        if timeline.start >= timeline.end {
            return None;
        }
        Some(Part {
            source: Arc::clone(&self.source),
            map: self.map,
            envelope: Envelope {
                gain: self.envelope.gain,
                rise: self.envelope.rise.filter(|r| r.end > timeline.start),
                fall: self.envelope.fall.filter(|r| r.start < timeline.end),
            },
            timeline,
        })
    }

    /// Whether `next` carries on with exactly what this part would play: the two halves of a
    /// split clip.
    fn continues_as(&self, next: &Part) -> bool {
        self.timeline.end == next.timeline.start
            && self.map == next.map
            && self.envelope.gain == next.envelope.gain
            && self.envelope.fall.is_none()
            && next.envelope.rise.is_none()
            && self.source == next.source
    }
}

/// A track's parts in time order. Neighbours overlap during a transition.
#[derive(Debug, Default)]
struct Track {
    parts: Vec<Part>,
    /// `reach[i]`: the latest end of `parts[..=i]`.
    reach: Vec<Time>,
}

impl Track {
    fn push(&mut self, part: Part) {
        if let Some(last) = self.parts.last_mut()
            && last.continues_as(&part)
        {
            last.timeline.end = part.timeline.end;
            last.envelope.fall = part.envelope.fall;
            if let Some(reach) = self.reach.last_mut() {
                *reach = (*reach).max(part.timeline.end);
            }
            return;
        }
        let reach = self
            .reach
            .last()
            .map_or(part.timeline.end, |r| (*r).max(part.timeline.end));
        self.parts.push(part);
        self.reach.push(reach);
    }

    fn heard<'a>(&'a self, range: &'a Range<Time>) -> impl Iterator<Item = &'a Part> {
        let first = self.reach.partition_point(|end| *end <= range.start);
        self.parts[first..]
            .iter()
            .take_while(|p| p.timeline.start < range.end)
            .filter(|p| p.timeline.end > range.start)
    }
}

fn ramp(r: fc_timeline::Ramp) -> Ramp {
    Ramp {
        start: r.start,
        end: r.end,
    }
}

/// See the module docs.
#[derive(Debug, Default)]
pub(crate) struct Program {
    /// One per track with sound, in track order (A1 first).
    tracks: Vec<Track>,
    /// Where the timeline ends: the end of its last frame.
    end: Time,
}

impl Program {
    /// What is heard of `seq` within `range`, mixed at `rate`. A part's samples and levels
    /// don't depend on the range, only which parts are listed. Media without sound, or that
    /// can't be found, is silent; so is a clip that is [`too_fast_to_hear`].
    pub fn compile(
        seq: &Sequence,
        range: Range<Time>,
        resolver: &dyn SourceResolver,
        originals: bool,
        rate: u32,
    ) -> Program {
        let mut sources: HashMap<MediaId, Option<(Arc<Source>, Time)>> = HashMap::new();
        let mut tracks: Vec<Track> = Vec::new();
        let mut last = None;
        for part in seq.audio_parts(range) {
            let source = sources.entry(part.media).or_insert_with(|| {
                let s = resolver.audio(part.media, originals)?;
                let start = s.start;
                Some((Arc::new(Source::new(s, originals, rate)), start))
            });
            let Some(compiled) = source
                .as_ref()
                .and_then(|(source, start)| compile_part(&part, source, *start))
                .filter(|p| !inaudible(&p.map, rate))
            else {
                continue;
            };
            if last != Some(part.track) {
                last = Some(part.track);
                tracks.push(Track::default());
            }
            if let Some(track) = tracks.last_mut() {
                track.push(compiled);
            }
        }
        Program {
            tracks,
            end: seq
                .duration()
                .max(seq.frame_rate().time_of_frame(seq.frames())),
        }
    }

    /// Where the timeline ends. Sound (or silence) has to reach this far for the clock to.
    pub fn end(&self) -> Time {
        self.end
    }

    /// The parts heard somewhere in `range`, track by track.
    pub fn heard<'a>(&'a self, range: &'a Range<Time>) -> impl Iterator<Item = &'a Part> {
        self.tracks.iter().flat_map(move |t| t.heard(range))
    }

    /// Whether this and `other` sound the same over `range`: the same samples of the same
    /// files at the same times and levels, bit for bit. Clip and track identities don't
    /// matter, nor does anything outside the range.
    pub fn sounds_like(&self, other: &Program, range: &Range<Time>) -> bool {
        self.heard(range)
            .filter_map(|p| p.within(range))
            .eq(other.heard(range).filter_map(|p| p.within(range)))
    }
}

fn compile_part(part: &AudioPart, source: &Arc<Source>, start: Time) -> Option<Part> {
    let read_from = start.checked_add(part.source.start).ok()?;
    Some(Part {
        source: Arc::clone(source),
        timeline: part.timeline.clone(),
        map: SourceMap::new(
            part.timeline.start,
            read_from,
            part.speed,
            source.format.sample_rate,
        ),
        envelope: Envelope {
            gain: part.envelope.gain,
            rise: part.envelope.rise.map(ramp),
            fall: part.envelope.fall.map(ramp),
        },
    })
}
