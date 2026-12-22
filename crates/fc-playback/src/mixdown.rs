//! Mixing a timeline's audible clips into interleaved samples, for playback and export.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use fc_audio::MixInput;
use fc_core::{MediaId, Rational, Rounding, Time, TimeBase};
use fc_media::{AudioBlock, AudioFormat, AudioSession, ProviderRegistry};
use fc_timeline::{Sequence, TrackKind};

use crate::resolve::SourceResolver;

/// Open audio decoders kept for sources that recently played. Enough for cuts, overlaps and
/// a few tracks; the least recently used beyond this are closed.
const MAX_SOURCES: usize = 8;

/// Decoding through a forward jump up to this long beats seeking.
fn max_decode_through() -> Time {
    Time::from_secs_int(1)
}

/// One decoder per source file, positioned by media time.
struct AudioCursor {
    session: Box<dyn AudioSession>,
    /// The media it was opened for.
    media: MediaId,
    /// Decoded blocks not yet fully used, in media time order.
    blocks: Vec<AudioBlock>,
    /// Media time up to which `blocks` covers.
    end: Time,
    /// The stream ended at `end`.
    eof: bool,
    /// The render that last used this source.
    used: u64,
}

fn block_end(b: &AudioBlock) -> Time {
    b.start
        + Time::from_seconds(Rational::new(
            b.frames() as i64,
            b.format.sample_rate as i64,
        ))
}

impl AudioCursor {
    /// Makes sure decoded blocks cover `[from, to)` in media time. Returns whether it seeked.
    fn cover(&mut self, from: Time, to: Time) -> Result<bool, String> {
        let seek = if from < self.end {
            // Behind the decoded end: fine while a held block reaches back to `from`.
            self.blocks.first().is_none_or(|b| b.start > from)
        } else {
            // At or past it: decode through short gaps; past the end of the stream there is
            // nothing more until a seek back.
            !self.eof && from - self.end > max_decode_through()
        };
        if seek {
            self.session.seek(from).map_err(|e| e.to_string())?;
            self.blocks.clear();
            self.end = from;
            self.eof = false;
        }
        self.blocks.retain(|b| block_end(b) > from);
        while self.end < to && !self.eof {
            match self.session.next_block().map_err(|e| e.to_string())? {
                Some(b) => {
                    self.end = block_end(&b);
                    self.blocks.push(b);
                }
                None => self.eof = true,
            }
        }
        Ok(seek)
    }
}

/// The part of `b` from media time `cut_from` to `cut_to` (either end open when `None`), its
/// samples shared when nothing is cut.
fn trim(b: &AudioBlock, cut_from: Option<Time>, cut_to: Option<Time>) -> Option<AudioBlock> {
    let frames = b.frames() as i64;
    let sample = TimeBase::new(1, i64::from(b.format.sample_rate.max(1)));
    let offset = |t: Time| {
        (t - b.start)
            .to_ticks(sample, Rounding::Nearest)
            .clamp(0, frames)
    };
    let first = cut_from.map_or(0, offset);
    let last = cut_to.map_or(frames, offset);
    if first >= last {
        return None;
    }
    if first == 0 && last == frames {
        return Some(b.clone());
    }
    let channels = b.format.channels.max(1) as usize;
    Some(AudioBlock {
        start: b.start + Time::from_ticks(first, sample),
        samples: Arc::from(&b.samples[first as usize * channels..last as usize * channels]),
        ..b.clone()
    })
}

/// Whether `old` and `new` sound the same over `range`: the same parts of the same media at
/// the same source times and speeds, from clips with the same operations. Clip and track
/// identities don't matter (a split keeps the sound).
pub(crate) fn same_audio(old: &Sequence, new: &Sequence, range: Range<Time>) -> bool {
    let (a, b) = (old.audible(range.clone()), new.audible(range));
    a.len() == b.len()
        && a.iter().zip(&b).all(|(x, y)| {
            x.media == y.media
                && x.timeline == y.timeline
                && x.source == y.source
                && x.speed == y.speed
                && old.clip(x.clip).map(|c| &c.operations)
                    == new.clip(y.clip).map(|c| &c.operations)
        })
}

/// Renders timeline audio. Keeps one decoder per source so consecutive ranges decode
/// sequentially.
pub struct TimelineAudio {
    providers: ProviderRegistry,
    cursors: HashMap<PathBuf, AudioCursor>,
    /// Sources that failed to open or decode. Not retried until playback jumps (a seek or a
    /// new start), so a broken file costs one attempt instead of one per chunk.
    failed: HashSet<PathBuf>,
    /// Where the last render ended, to notice jumps.
    last_end: Option<Time>,
    renders: u64,
    originals: bool,
    pub seeks: u64,
    pub decode_errors: u64,
}

impl std::fmt::Debug for TimelineAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimelineAudio")
            .field("sources", &self.cursors.len())
            .field("originals", &self.originals)
            .finish()
    }
}

impl TimelineAudio {
    /// `originals`: read sound from the original files (export) instead of preview sources.
    pub fn new(providers: ProviderRegistry, originals: bool) -> TimelineAudio {
        TimelineAudio {
            providers,
            cursors: HashMap::new(),
            failed: HashSet::new(),
            last_end: None,
            renders: 0,
            originals,
            seeks: 0,
            decode_errors: 0,
        }
    }

    /// Closes every decoder, for example because the output format changed.
    pub(crate) fn forget_sources(&mut self) {
        self.cursors.clear();
        self.failed.clear();
        self.last_end = None;
    }

    /// Open decoders.
    pub(crate) fn sources(&self) -> usize {
        self.cursors.len()
    }

    /// Closes the decoders `seq` no longer needs: sources of media with no clip on its audio
    /// tracks, or that now resolve to another file. Resolves at most one media per open
    /// decoder.
    pub(crate) fn release_unused(&mut self, seq: &Sequence, resolver: &dyn SourceResolver) {
        if self.cursors.is_empty() {
            return;
        }
        let used: HashSet<MediaId> = seq
            .tracks_of(TrackKind::Audio)
            .flat_map(|t| t.clips())
            .map(|c| c.media)
            .collect();
        let originals = self.originals;
        self.cursors.retain(|path, c| {
            used.contains(&c.media)
                && resolver
                    .audio(c.media, originals)
                    .is_some_and(|s| &s.path == path)
        });
    }

    /// Mixes `[start, start + len)` of `seq` into `out` (resized to fit) in `format`.
    ///
    /// Each clip contributes exactly its own range: audio decoded past a clip's in or out
    /// point never leaks across a cut inside the range.
    pub fn render(
        &mut self,
        seq: &Sequence,
        resolver: &dyn SourceResolver,
        format: AudioFormat,
        start: Time,
        len: Time,
        out: &mut Vec<f32>,
    ) {
        let frames = (len.seconds() * Rational::from_int(format.sample_rate as i64))
            .round()
            .max(0) as usize;
        out.clear();
        out.resize(frames * format.channels as usize, 0.0);
        if self.last_end != Some(start) {
            self.failed.clear();
        }
        self.last_end = Some(start + len);
        self.renders += 1;
        let end = start + len;
        let mut blocks: Vec<AudioBlock> = Vec::new();
        for part in seq.audible(start..end) {
            // Speed changes on audio need resampling; muted until then.
            if part.speed != Rational::ONE {
                continue;
            }
            let Some(src) = resolver.audio(part.media, self.originals) else {
                continue;
            };
            if self.failed.contains(&src.path) {
                continue;
            }
            let media_from = src.start + part.source.start;
            let media_to = src.start + part.source.end;
            let cursor = match self.cursors.get_mut(&src.path) {
                Some(c) => c,
                None => {
                    let Ok(session) = self.providers.open_audio(&src.path, src.stream, format)
                    else {
                        self.decode_errors += 1;
                        self.failed.insert(src.path.clone());
                        continue;
                    };
                    self.cursors.entry(src.path.clone()).or_insert(AudioCursor {
                        session,
                        media: part.media,
                        blocks: Vec::new(),
                        end: Time::ZERO,
                        eof: false,
                        used: 0,
                    })
                }
            };
            cursor.used = self.renders;
            match cursor.cover(media_from, media_to) {
                Ok(seeked) => self.seeks += u64::from(seeked),
                Err(_) => {
                    // Reopen and seek next time playback jumps.
                    self.decode_errors += 1;
                    self.cursors.remove(&src.path);
                    self.failed.insert(src.path.clone());
                    continue;
                }
            }
            // Clip edges inside this range cut the blocks there; elsewhere the mix clips them
            // to the range itself, so they are shared as they are.
            let cut_from = (part.timeline.start > start).then_some(media_from);
            let cut_to = (part.timeline.end < end).then_some(media_to);
            // Re-time blocks from media time to timeline time.
            let shift = part.timeline.start - media_from;
            for b in &cursor.blocks {
                if b.start < media_to
                    && block_end(b) > media_from
                    && let Some(mut t) = trim(b, cut_from, cut_to)
                {
                    t.start += shift;
                    blocks.push(t);
                }
            }
        }
        self.close_idle();
        let inputs: Vec<MixInput<'_>> = blocks
            .iter()
            .map(|b| MixInput {
                block: b,
                gain: 1.0,
            })
            .collect();
        let _ = fc_audio::mix(out, format, start, &inputs);
    }

    /// Closes the least recently used decoders beyond [`MAX_SOURCES`].
    fn close_idle(&mut self) {
        while self.cursors.len() > MAX_SOURCES {
            let Some(oldest) = self
                .cursors
                .iter()
                .min_by_key(|(_, c)| c.used)
                .map(|(p, _)| p.clone())
            else {
                break;
            };
            self.cursors.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use fc_core::{FrameRate, MediaId};
    use fc_media::{DecodePreferences, MediaError, MediaProvider, SourceDescription, VideoSession};
    use fc_power::PreviewCeiling;
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

    use super::*;
    use crate::resolve::{ResolvedAudio, ResolvedSource};
    use crate::test_support::source;

    const STEREO: AudioFormat = AudioFormat::STEREO_48K;
    /// AAC-sized blocks.
    const BLOCK: i64 = 1024;

    #[derive(Debug, Default)]
    struct Counts {
        opens: u32,
        seeks: u32,
    }

    /// Audio sources whose every sample holds the source's own level, in 1024-frame blocks
    /// that start `offset` frames into the file and last `length` frames.
    #[derive(Debug)]
    struct Tones {
        counts: Arc<Mutex<Counts>>,
        offset: i64,
        length: i64,
    }

    fn level(path: &Path) -> f32 {
        match path.file_stem().and_then(|s| s.to_str()) {
            Some("a") => 0.1,
            Some("b") => 0.2,
            Some("c") => 0.4,
            _ => 0.05,
        }
    }

    #[derive(Debug)]
    struct Tone {
        level: f32,
        format: AudioFormat,
        next: i64,
        offset: i64,
        length: i64,
        counts: Arc<Mutex<Counts>>,
    }

    impl AudioSession for Tone {
        fn format(&self) -> AudioFormat {
            self.format
        }
        fn seek(&mut self, time: Time) -> Result<(), MediaError> {
            self.counts.lock().unwrap().seeks += 1;
            let frame = time.to_ticks(TimeBase::new(1, 48_000), Rounding::Down) - self.offset;
            self.next = self.offset + frame.clamp(0, self.length).div_euclid(BLOCK) * BLOCK;
            Ok(())
        }
        fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
            if self.next >= self.offset + self.length {
                return Ok(None);
            }
            let frames = BLOCK.min(self.offset + self.length - self.next);
            let block = AudioBlock {
                stream: 1,
                start: Time::from_ticks(self.next, TimeBase::new(1, 48_000)),
                format: self.format,
                samples: Arc::from(vec![self.level; frames as usize * 2]),
            };
            self.next += frames;
            Ok(Some(block))
        }
    }

    impl MediaProvider for Tones {
        fn name(&self) -> &'static str {
            "tones"
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, _: &Path) -> Result<SourceDescription, MediaError> {
            Err(MediaError::Unsupported("no probing".into()))
        }
        fn open_video(
            &self,
            _: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            Err(MediaError::Unsupported("no video".into()))
        }
        fn open_audio(
            &self,
            path: &Path,
            _: u32,
            format: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            if path.file_stem().is_some_and(|s| s == "broken") {
                return Err(MediaError::Unsupported("broken".into()));
            }
            self.counts.lock().unwrap().opens += 1;
            Ok(Box::new(Tone {
                level: level(path),
                format,
                next: self.offset,
                offset: self.offset,
                length: self.length,
                counts: self.counts.clone(),
            }))
        }
    }

    /// Resolves media `n` to a file named by `names[n]`.
    #[derive(Debug)]
    struct Names(Vec<(MediaId, &'static str)>);

    impl SourceResolver for Names {
        fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            let (_, name) = self.0.iter().find(|(m, _)| *m == media)?;
            Some(ResolvedSource {
                audio_stream: Some(1),
                ..source(Path::new(name))
            })
        }
        fn original(&self, media: MediaId) -> Option<ResolvedSource> {
            self.preview(media, PreviewCeiling::ProxyAtViewerSize)
        }
    }

    fn samples(n: i64) -> Time {
        Time::from_ticks(n, TimeBase::new(1, 48_000))
    }

    /// Clips of the given (source, source in, length in samples) on one audio track.
    fn timeline(clips: &[(&'static str, i64, i64)]) -> (Sequence, Names) {
        let mut p = Project::new();
        let seq = p.add_sequence("t", FrameRate::FPS_24);
        let a = p
            .apply(
                seq,
                Edit::AddTrack {
                    kind: TrackKind::Audio,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        let mut names = Vec::new();
        for &(name, source_in, len) in clips {
            let media = p.add_media(name);
            names.push((media, name));
            let clip = NewClip::new(media, samples(source_in), samples(len));
            p.apply(
                seq,
                Edit::Append {
                    tracks: vec![a],
                    clip,
                },
            )
            .unwrap();
        }
        (p.sequence(seq).unwrap().clone(), Names(names))
    }

    fn mixer(offset: i64, length: i64) -> (TimelineAudio, Arc<Mutex<Counts>>) {
        let counts = Arc::new(Mutex::new(Counts::default()));
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Tones {
            counts: counts.clone(),
            offset,
            length,
        }));
        (TimelineAudio::new(providers, false), counts)
    }

    fn left(out: &[f32]) -> Vec<f32> {
        out.iter().step_by(2).copied().collect()
    }

    /// Renders `[0, total)` in `chunk`-sample steps, as the audio thread does.
    fn render_all(
        m: &mut TimelineAudio,
        seq: &Sequence,
        names: &Names,
        total: i64,
        chunk: i64,
    ) -> Vec<f32> {
        let mut all = Vec::new();
        let mut out = Vec::new();
        let mut at = 0;
        while at < total {
            m.render(seq, names, STEREO, samples(at), samples(chunk), &mut out);
            all.extend(left(&out));
            at += chunk;
        }
        all.truncate(total as usize);
        all
    }

    #[test]
    fn clips_never_bleed_across_a_cut_inside_a_chunk() {
        // A cut at sample 1500, inside a 960-sample chunk and inside a decoded block on both
        // sides (the second clip starts 700 samples into its file).
        let (seq, names) = timeline(&[("a.mov", 0, 1500), ("b.mov", 700, 2500)]);
        let (mut m, _) = mixer(0, 48_000);
        let all = render_all(&mut m, &seq, &names, 4000, 960);
        assert!(
            all[..1500].iter().all(|&s| s == 0.1),
            "{:?}",
            &all[1490..1510]
        );
        assert!(
            all[1500..].iter().all(|&s| s == 0.2),
            "{:?}",
            &all[1490..1510]
        );
    }

    #[test]
    fn audio_keeps_its_start_offset_in_the_file() {
        // The stream's first sample is 800 samples after the video's (AAC priming handled by
        // the decoder); the clip starts at the file's start.
        let (seq, names) = timeline(&[("a.mov", 0, 3000)]);
        let (mut m, _) = mixer(800, 48_000);
        let all = render_all(&mut m, &seq, &names, 3000, 960);
        assert_eq!(all.iter().position(|&s| s != 0.0), Some(800));
        assert!(all[800..].iter().all(|&s| s == 0.1));
    }

    /// Media with nothing to show: a music file, or a clip whose proxy has no sound.
    #[derive(Debug)]
    struct SoundOnly(Names);

    impl SourceResolver for SoundOnly {
        fn preview(&self, _: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            None
        }
        fn original(&self, _: MediaId) -> Option<ResolvedSource> {
            None
        }
        fn audio(&self, media: MediaId, original: bool) -> Option<ResolvedAudio> {
            self.0.audio(media, original)
        }
    }

    #[test]
    fn sound_plays_from_where_the_resolver_says_even_without_a_picture() {
        let (seq, names) = timeline(&[("a.mov", 0, 3000)]);
        let sources = SoundOnly(names);
        let (mut m, _) = mixer(0, 48_000);
        let mut out = Vec::new();
        m.render(&seq, &sources, STEREO, samples(0), samples(960), &mut out);
        assert!(left(&out).iter().all(|&s| s == 0.1), "{:?}", &out[..8]);
        // The decoder stays open for as long as a clip plays it.
        m.release_unused(&seq, &sources);
        assert_eq!(m.sources(), 1);
    }

    #[test]
    fn past_the_end_of_a_stream_is_silent_without_seeking() {
        // The clip is longer than its sound.
        let (seq, names) = timeline(&[("a.mov", 0, 48_000 * 3)]);
        let (mut m, counts) = mixer(0, 30_000);
        let all = render_all(&mut m, &seq, &names, 48_000 * 3, 960);
        assert!(all[..30_000].iter().all(|&s| s == 0.1));
        assert!(all[30_000..].iter().all(|&s| s == 0.0));
        assert_eq!(
            counts.lock().unwrap().seeks,
            0,
            "sequential play never seeks"
        );
        assert_eq!(m.seeks, 0);
    }

    #[test]
    fn jumps_seek_and_sequential_chunks_do_not() {
        let (seq, names) = timeline(&[("a.mov", 0, 48_000 * 10)]);
        let (mut m, counts) = mixer(0, 48_000 * 10);
        let mut out = Vec::new();
        m.render(
            &seq,
            &names,
            STEREO,
            samples(48_000 * 5),
            samples(960),
            &mut out,
        );
        m.render(
            &seq,
            &names,
            STEREO,
            samples(48_000 * 5 + 960),
            samples(960),
            &mut out,
        );
        assert_eq!(counts.lock().unwrap().seeks, 1);
        // Back to the start.
        m.render(&seq, &names, STEREO, samples(0), samples(960), &mut out);
        assert_eq!(counts.lock().unwrap().seeks, 2);
        assert!(left(&out).iter().all(|&s| s == 0.1));
    }

    #[test]
    fn broken_sources_are_tried_once_until_playback_jumps() {
        let (seq, names) = timeline(&[("broken.mov", 0, 48_000)]);
        let (mut m, _) = mixer(0, 48_000);
        let all = render_all(&mut m, &seq, &names, 48_000, 960);
        assert!(all.iter().all(|&s| s == 0.0));
        assert_eq!(m.decode_errors, 1);
        let mut out = Vec::new();
        m.render(&seq, &names, STEREO, samples(0), samples(960), &mut out);
        assert_eq!(m.decode_errors, 2, "a jump retries");
    }

    #[test]
    fn decoders_of_sources_no_longer_playing_are_closed() {
        const NAMES: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
        let clips: Vec<(&'static str, i64, i64)> = NAMES.iter().map(|&n| (n, 0, 960)).collect();
        let (seq, names) = timeline(&clips);
        let (mut m, counts) = mixer(0, 48_000);
        render_all(&mut m, &seq, &names, 960 * 12, 960);
        assert_eq!(counts.lock().unwrap().opens, 12);
        assert!(m.cursors.len() <= MAX_SOURCES);
    }

    #[test]
    fn decoders_for_media_an_edit_removed_are_released() {
        // One project, as the app edits it: a, b and c on one track.
        let mut p = Project::new();
        let s = p.add_sequence("t", FrameRate::FPS_24);
        let track = p
            .apply(
                s,
                Edit::AddTrack {
                    kind: TrackKind::Audio,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        let mut names = Vec::new();
        for name in ["a.mov", "b.mov", "c.mov"] {
            let media = p.add_media(name);
            names.push((media, name));
            p.apply(
                s,
                Edit::Append {
                    tracks: vec![track],
                    clip: NewClip::new(media, Time::ZERO, samples(960)),
                },
            )
            .unwrap();
        }
        let names = Names(names);
        let seq = p.sequence(s).unwrap().clone();
        let (mut m, _) = mixer(0, 48_000);
        render_all(&mut m, &seq, &names, 960 * 3, 960);
        assert_eq!(m.sources(), 3);
        // The same timeline keeps them all.
        m.release_unused(&seq, &names);
        assert_eq!(m.sources(), 3);
        // a and c deleted: their decoders close.
        let clips = &seq.tracks_of(TrackKind::Audio).next().unwrap().clips();
        let (a, c) = (clips[0].id, clips[2].id);
        p.apply(
            s,
            Edit::Delete {
                clips: vec![a, c],
                with_linked: false,
            },
        )
        .unwrap();
        let only_b = p.sequence(s).unwrap().clone();
        m.release_unused(&only_b, &names);
        assert_eq!(m.sources(), 1);
        assert!(m.cursors.contains_key(Path::new("b.mov")));
        // Media that now resolves to another file closes too.
        let moved = Names(vec![(names.0[1].0, "b2.mov")]);
        m.release_unused(&only_b, &moved);
        assert_eq!(m.sources(), 0);
    }

    #[test]
    fn edits_elsewhere_sound_the_same() {
        let (seq, _) = timeline(&[("a.mov", 0, 4800), ("b.mov", 0, 4800)]);
        let range = samples(0)..samples(2400);
        assert!(same_audio(&seq, &seq, range.clone()));
        // Trimming the second clip doesn't touch the first 2400 samples, but does touch the
        // second clip's range.
        let (trimmed, _) = timeline(&[("a.mov", 0, 4800), ("b.mov", 0, 3000)]);
        assert!(same_audio(&seq, &trimmed, range));
        assert!(!same_audio(&seq, &trimmed, samples(4800)..samples(9600)));
        // Another source in or file at the same place sounds different.
        let (slipped, _) = timeline(&[("a.mov", 100, 4800), ("b.mov", 0, 4800)]);
        assert!(!same_audio(&seq, &slipped, samples(0)..samples(10)));
    }

    #[test]
    fn trim_shares_whole_blocks_and_cuts_partial_ones() {
        let b = AudioBlock {
            stream: 1,
            start: samples(100),
            format: STEREO,
            samples: Arc::from(vec![0.5; 200]),
        };
        let whole = trim(&b, None, None).unwrap();
        assert!(Arc::ptr_eq(&whole.samples, &b.samples));
        let cut = trim(&b, Some(samples(110)), Some(samples(150))).unwrap();
        assert_eq!((cut.start, cut.frames()), (samples(110), 40));
        assert!(trim(&b, Some(samples(300)), None).is_none());
    }
}
