use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fc_core::{ClipId, FrameRate, MediaId, Rounding, TrackId};
use fc_media::{
    AudioBlock, AudioSession, DecodePreferences, MediaProvider, SourceDescription, VideoSession,
};
use fc_power::PreviewCeiling;
use fc_timeline::{Edit, Gain, NewClip, Project, TrackKind, TransitionKind, TransitionSpec};

use super::*;
use crate::resolve::{AudioSource, FileVersion, ResolvedSource};

const STEREO: AudioFormat = AudioFormat::STEREO_48K;
/// AAC-sized blocks.
const BLOCK: i64 = 1024;

#[derive(Debug, Default)]
struct Counts {
    opens: u32,
    seeks: u32,
    blocks: u32,
    /// The files opened on another thread than the test's.
    ahead: Vec<String>,
}

impl Counts {
    fn open(&mut self, name: &str) {
        self.opens += 1;
        if std::thread::current().name() == Some("framecut-audio-open") {
            self.ahead.push(name.into());
        }
    }
}

/// A sample's value, by its number and channel.
type Value = fn(i64, usize) -> f32;

/// A sound file: `length` samples from sample `first` of its media time, in blocks.
#[derive(Debug, Clone)]
struct File {
    rate: u32,
    channels: u16,
    first: i64,
    length: i64,
    value: Value,
    /// Blocks starting in these samples are missing from the file.
    holes: Vec<Range<i64>>,
    /// Timestamps are rounded to whole milliseconds, as in Matroska.
    coarse: bool,
    /// Decoding fails from this sample on.
    broken_from: Option<i64>,
}

impl Default for File {
    fn default() -> File {
        File {
            rate: 48_000,
            channels: 2,
            first: 0,
            length: 48_000 * 60,
            value: |_, _| 0.1,
            holes: Vec::new(),
            coarse: false,
            broken_from: None,
        }
    }
}

impl File {
    fn level(value: Value) -> File {
        File {
            value,
            ..File::default()
        }
    }
}

type Files = HashMap<&'static str, File>;

/// Decodes [`File`]s by name. "broken" files don't open, "asleep" ones not while they are.
#[derive(Debug)]
struct Tones {
    files: Files,
    counts: Arc<Mutex<Counts>>,
    /// How long opening and seeking take.
    slow: Duration,
    asleep: Arc<AtomicBool>,
}

#[derive(Debug)]
struct Tone {
    file: File,
    format: AudioFormat,
    next: i64,
    counts: Arc<Mutex<Counts>>,
}

impl Tone {
    fn time_of(&self, n: i64) -> Time {
        let t = Time::from_ticks(n, TimeBase::new(1, i64::from(self.file.rate)));
        if self.file.coarse {
            let ms = TimeBase::new(1, 1000);
            return Time::from_ticks(t.to_ticks(ms, Rounding::Nearest), ms);
        }
        t
    }
}

impl AudioSession for Tone {
    fn format(&self) -> AudioFormat {
        self.format
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        assert!(!time.is_negative());
        self.counts.lock().unwrap().seeks += 1;
        let sample = time.to_ticks(TimeBase::new(1, i64::from(self.file.rate)), Rounding::Down)
            - self.file.first;
        self.next = self.file.first + sample.clamp(0, self.file.length).div_euclid(BLOCK) * BLOCK;
        // A decoder goes by the times the file gives: what ends before the target by those is
        // left out.
        let length = Time::from_ticks(BLOCK, TimeBase::new(1, i64::from(self.file.rate)));
        if self.time_of(self.next) + length <= time {
            self.next += BLOCK;
        }
        Ok(())
    }
    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        while self.file.holes.iter().any(|h| h.contains(&self.next)) {
            self.next += BLOCK;
        }
        let end = self.file.first + self.file.length;
        if self.next >= end {
            return Ok(None);
        }
        if self.file.broken_from.is_some_and(|b| self.next >= b) {
            return Err(MediaError::Unsupported("damaged here".into()));
        }
        self.counts.lock().unwrap().blocks += 1;
        let frames = BLOCK.min(end - self.next);
        let channels = usize::from(self.format.channels);
        let block = AudioBlock {
            stream: 1,
            start: self.time_of(self.next),
            format: self.format,
            samples: (self.next..self.next + frames)
                .flat_map(|n| (0..channels).map(move |c| (n, c)))
                .map(|(n, c)| (self.file.value)(n, c))
                .collect(),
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
        let name = path.to_str().unwrap();
        if name.starts_with("broken") {
            return Err(MediaError::Unsupported("broken".into()));
        }
        let file = self.files.get(name).cloned().unwrap_or_default();
        assert_eq!(format.sample_rate, file.rate, "{name} at its own rate");
        std::thread::sleep(self.slow);
        let started = std::time::Instant::now();
        while name == "asleep"
            && self.asleep.load(Ordering::Relaxed)
            && started.elapsed() < Duration::from_secs(10)
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.counts.lock().unwrap().open(name);
        Ok(Box::new(Tone {
            next: file.first,
            file,
            format,
            counts: self.counts.clone(),
        }))
    }
}

/// Resolves media to the files they are named after.
#[derive(Debug, Clone, Default)]
struct Names {
    media: Vec<(MediaId, &'static str)>,
    formats: HashMap<&'static str, AudioFormat>,
    version: Option<FileVersion>,
}

impl SourceResolver for Names {
    fn preview(&self, _: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
        None
    }
    fn original(&self, _: MediaId) -> Option<ResolvedSource> {
        None
    }
    fn unsupported_color(&self, _: MediaId) -> Option<String> {
        None
    }
    fn audio(&self, media: MediaId, _: bool) -> Option<AudioSource> {
        let (_, name) = self.media.iter().find(|(m, _)| *m == media)?;
        Some(AudioSource {
            path: name.into(),
            version: self.version,
            stream: 1,
            start: Time::ZERO,
            format: self.formats.get(name).copied(),
        })
    }
}

fn samples(n: i64) -> Time {
    Time::from_ticks(n, TimeBase::new(1, 48_000))
}

fn secs(num: i64, den: i64) -> Time {
    Time::from_seconds(Rational::new(num, den))
}

/// A timeline under construction, and the files it plays.
struct Rig {
    project: Project,
    seq: usize,
    files: Files,
    names: Names,
    slow: Duration,
    asleep: Arc<AtomicBool>,
}

impl Rig {
    fn new(files: impl IntoIterator<Item = (&'static str, File)>) -> Rig {
        let mut project = Project::new();
        let seq = project.add_sequence("t", FrameRate::FPS_24);
        let files: Files = files.into_iter().collect();
        let formats = files
            .iter()
            .map(|(name, f)| {
                let format = AudioFormat {
                    sample_rate: f.rate,
                    channels: f.channels,
                };
                (*name, format)
            })
            .collect();
        Rig {
            project,
            seq,
            files,
            slow: Duration::ZERO,
            asleep: Arc::default(),
            names: Names {
                media: Vec::new(),
                formats,
                version: None,
            },
        }
    }

    fn apply(&mut self, edit: Edit) -> fc_timeline::Created {
        self.project.apply(self.seq, edit).unwrap()
    }

    fn track(&mut self) -> TrackId {
        self.apply(Edit::AddTrack {
            kind: TrackKind::Audio,
            index: None,
        })
        .track
        .unwrap()
    }

    fn media(&mut self, name: &'static str) -> MediaId {
        if let Some((m, _)) = self.names.media.iter().find(|(_, n)| *n == name) {
            return *m;
        }
        let media = self.project.add_media(name);
        self.names.media.push((media, name));
        media
    }

    /// Puts `len` of `name` from `source_in` at the end of `track`.
    fn append(&mut self, track: TrackId, name: &'static str, source_in: Time, len: Time) -> ClipId {
        self.append_at_speed(track, name, source_in, len, Rational::ONE)
    }

    fn append_at_speed(
        &mut self,
        track: TrackId,
        name: &'static str,
        source_in: Time,
        len: Time,
        speed: Rational,
    ) -> ClipId {
        let media = self.media(name);
        self.apply(Edit::Append {
            tracks: vec![track],
            clip: NewClip::new(media, source_in, len).with_speed(speed),
        })
        .clips[0]
    }

    /// Joins `clip` to the next one over `frames` timeline frames (2000 samples each).
    fn transition(&mut self, clip: ClipId, kind: TransitionKind, frames: i64) {
        self.apply(Edit::AddTransition {
            clip,
            transition: TransitionSpec::new(kind, samples(2000 * frames)),
            with_linked: false,
        });
    }

    fn sequence(&self) -> Sequence {
        self.project.sequence(self.seq).unwrap().clone()
    }

    fn mixer(&self) -> (TimelineAudio, Arc<Mutex<Counts>>) {
        let counts = Arc::new(Mutex::new(Counts::default()));
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Tones {
            files: self.files.clone(),
            counts: counts.clone(),
            slow: self.slow,
            asleep: self.asleep.clone(),
        }));
        (TimelineAudio::new(providers, false), counts)
    }

    fn program(&self) -> Program {
        let seq = self.sequence();
        Program::compile(
            &seq,
            Time::ZERO..seq.duration(),
            &self.names,
            false,
            STEREO.sample_rate,
        )
    }

    /// Everything from `from` to `to` (in samples), in blocks of the given sizes, over and
    /// over.
    fn render(&self, from: i64, to: i64, sizes: &[i64]) -> Vec<f32> {
        self.render_with(&mut self.mixer().0, from, to, sizes)
    }

    fn render_with(&self, m: &mut TimelineAudio, from: i64, to: i64, sizes: &[i64]) -> Vec<f32> {
        let seq = self.sequence();
        let (mut all, mut out) = (Vec::new(), Vec::new());
        let mut at = from;
        for size in sizes.iter().cycle() {
            let n = (*size).min(to - at);
            if n <= 0 {
                break;
            }
            m.render(&seq, &self.names, STEREO, samples(at), samples(n), &mut out);
            assert_eq!(out.len(), n as usize * 2);
            all.extend_from_slice(&out);
            at += n;
        }
        all
    }
}

fn left(out: &[f32]) -> Vec<f32> {
    out.iter().step_by(2).copied().collect()
}

fn right(out: &[f32]) -> Vec<f32> {
    out.iter().skip(1).step_by(2).copied().collect()
}

/// Clips of (file, source in, length in samples) on one track, of files whose samples hold
/// a level of their own: 0.1 for a, 0.2 for b and so on.
fn tones(clips: &[(&'static str, i64, i64)]) -> Rig {
    let levels: [(&'static str, Value); 12] = [
        ("a", |_, _| 0.1),
        ("b", |_, _| 0.2),
        ("c", |_, _| 0.3),
        ("d", |_, _| 0.4),
        ("e", |_, _| 0.5),
        ("f", |_, _| 0.6),
        ("g", |_, _| 0.05),
        ("h", |_, _| 0.05),
        ("i", |_, _| 0.05),
        ("j", |_, _| 0.05),
        ("k", |_, _| 0.05),
        ("l", |_, _| 0.05),
    ];
    let mut rig = Rig::new(levels.map(|(name, value)| (name, File::level(value))));
    let track = rig.track();
    for &(name, source_in, len) in clips {
        rig.append(track, name, samples(source_in), samples(len));
    }
    rig
}

#[test]
fn clips_never_bleed_across_a_cut_inside_a_chunk() {
    // A cut at sample 1500, inside a 960-sample chunk and inside a decoded block on both
    // sides (the second clip starts 700 samples into its file).
    let rig = tones(&[("a", 0, 1500), ("b", 700, 2500)]);
    let all = left(&rig.render(0, 4000, &[960]));
    assert!(all[..1500].iter().all(|&s| s == 0.1));
    assert!(all[1500..].iter().all(|&s| s == 0.2));
}

#[test]
fn audio_keeps_its_start_offset_in_the_file() {
    // The stream's first sample is 800 samples after the video's; the clip starts at the
    // file's start. Clip starts and sources that aren't at the start of anything too: every
    // sample is the source's own, at its exact place.
    let mut rig = Rig::new([(
        "a",
        File {
            first: 800,
            value: |n, c| (n % 1000) as f32 / 2000.0 + c as f32 * 0.25 + 0.001,
            ..File::default()
        },
    )]);
    let track = rig.track();
    rig.append(track, "a", Time::ZERO, samples(3000));
    rig.append(track, "a", samples(12_345), samples(3000));
    let all = rig.render(0, 6000, &[960]);
    let want = |n: i64, c: usize| (n % 1000) as f32 / 2000.0 + c as f32 * 0.25 + 0.001;
    for (n, frame) in all.chunks(2).enumerate() {
        let n = n as i64;
        let source = if n < 3000 { n } else { n - 3000 + 12_345 };
        for (c, s) in frame.iter().enumerate() {
            let expect = if source < 800 { 0.0 } else { want(source, c) };
            assert_eq!(*s, expect, "frame {n}, channel {c}");
        }
    }
}

#[test]
fn past_the_end_of_a_stream_is_silent_without_seeking() {
    // The clip is longer than its sound.
    let mut rig = tones(&[("a", 0, 48_000 * 3)]);
    rig.files.get_mut("a").unwrap().length = 30_000;
    let (mut m, counts) = rig.mixer();
    let all = left(&rig.render_with(&mut m, 0, 48_000 * 3, &[960]));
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
    let rig = tones(&[("a", 0, 48_000 * 10)]);
    let (mut m, counts) = rig.mixer();
    rig.render_with(&mut m, 48_000 * 5, 48_000 * 5 + 1920, &[960]);
    assert_eq!(counts.lock().unwrap().seeks, 1);
    // A little further on: decoded through.
    rig.render_with(&mut m, 48_000 * 5 + 20_000, 48_000 * 5 + 20_960, &[960]);
    assert_eq!(counts.lock().unwrap().seeks, 1);
    // Back to the start.
    let out = rig.render_with(&mut m, 0, 960, &[960]);
    assert_eq!(counts.lock().unwrap().seeks, 2);
    assert!(out.iter().all(|&s| s == 0.1));
}

#[test]
fn broken_sources_are_tried_once_until_playback_jumps() {
    let rig = tones(&[("broken.mov", 0, 48_000)]);
    let (mut m, _) = rig.mixer();
    let all = rig.render_with(&mut m, 0, 48_000, &[960]);
    assert!(all.iter().all(|&s| s == 0.0));
    assert_eq!(m.decode_errors, 1);
    assert_eq!(m.failure().unwrap().path, Path::new("broken.mov"));
    assert!(m.failure().unwrap().message.contains("broken"));
    rig.render_with(&mut m, 0, 960, &[960]);
    assert_eq!(m.decode_errors, 2, "a jump retries");
}

#[test]
fn a_source_that_breaks_while_playing_goes_silent_and_leaves_the_others() {
    // One file on two tracks breaks a second in; another plays on.
    let mut rig = tones(&[("a", 0, 96_000)]);
    rig.files.get_mut("a").unwrap().broken_from = Some(BLOCK * 40);
    let (two, three) = (rig.track(), rig.track());
    rig.append(two, "a", Time::ZERO, samples(96_000));
    rig.append(three, "b", Time::ZERO, samples(96_000));
    let (mut m, _) = rig.mixer();
    let all = left(&rig.render_with(&mut m, 0, 96_000, &[960]));
    assert!(all[..960 * 40].iter().all(|&s| (s - 0.4).abs() < 1e-6));
    assert!(all[48_000..].iter().all(|&s| s == 0.2));
    assert_eq!(m.decode_errors, 1, "both parts fail together, once");
    assert_eq!(m.sources(), 1);
}

#[test]
fn a_file_replaced_on_disk_is_opened_again() {
    let mut rig = tones(&[("a", 0, 48_000)]);
    let (mut m, counts) = rig.mixer();
    for (size, opens) in [(1, 1), (1, 1), (2, 2)] {
        rig.names.version = Some(FileVersion {
            size,
            modified: None,
        });
        rig.render_with(&mut m, 0, 960, &[960]);
        assert_eq!(counts.lock().unwrap().opens, opens);
    }
    m.release_unused(&rig.sequence(), &rig.names, STEREO.sample_rate);
    assert_eq!(m.sources(), 1, "the one before is closed");
}

#[test]
fn decoders_of_sources_no_longer_playing_are_closed() {
    const NAMES: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
    let clips: Vec<(&'static str, i64, i64)> = NAMES.iter().map(|&n| (n, 0, 960)).collect();
    let rig = tones(&clips);
    let (mut m, counts) = rig.mixer();
    rig.render_with(&mut m, 0, 960 * 12, &[960]);
    assert_eq!(counts.lock().unwrap().opens, 12);
    assert_eq!(m.sources(), MAX_IDLE + 1);

    // Twelve at once all stay open: closing one that plays would seek in every block.
    let mut rig = tones(&[]);
    for name in NAMES {
        let track = rig.track();
        rig.append(track, name, Time::ZERO, samples(48_000));
    }
    let (mut m, counts) = rig.mixer();
    rig.render_with(&mut m, 0, 48_000, &[960]);
    assert_eq!(counts.lock().unwrap().opens, 12);
    assert_eq!(counts.lock().unwrap().seeks, 0);
    assert_eq!(m.sources(), 12);
}

#[test]
fn decoders_for_media_an_edit_removed_are_released() {
    let mut rig = tones(&[("a", 0, 960), ("b", 0, 960), ("c", 0, 960)]);
    let (mut m, _) = rig.mixer();
    rig.render_with(&mut m, 0, 960 * 3, &[960]);
    assert_eq!(m.sources(), 3);
    m.release_unused(&rig.sequence(), &rig.names, 48_000);
    assert_eq!(m.sources(), 3, "the same timeline keeps them all");
    let track = rig
        .sequence()
        .tracks_of(TrackKind::Audio)
        .next()
        .unwrap()
        .id();
    let flags = |muted| Edit::SetTrackFlags {
        track,
        flags: fc_timeline::TrackFlags {
            muted,
            ..Default::default()
        },
    };
    rig.apply(flags(true));
    m.release_unused(&rig.sequence(), &rig.names, 48_000);
    assert_eq!(m.sources(), 3, "a muted track may be back in a moment");
    rig.apply(flags(false));
    // a and c deleted: their decoders close.
    let seq = rig.sequence();
    let clips = seq.tracks_of(TrackKind::Audio).next().unwrap().clips();
    let gone = vec![clips[0].id, clips[2].id];
    rig.apply(Edit::Delete {
        clips: gone,
        with_linked: false,
    });
    m.release_unused(&rig.sequence(), &rig.names, 48_000);
    assert_eq!(m.sources(), 1);
    assert_eq!(m.readers[0].source.path, Path::new("b"));
    // Media that now resolves to another file closes too.
    let b = rig.names.media[1].0;
    rig.names.media = vec![(b, "b2")];
    m.release_unused(&rig.sequence(), &rig.names, 48_000);
    assert_eq!(m.sources(), 0);
}

#[test]
fn programs_compare_by_sound_over_a_range() {
    let base = || tones(&[("a", 0, 48_000), ("b", 48_000, 48_000)]);
    let program = base().program();
    let first = samples(0)..samples(24_000);
    let whole = samples(0)..samples(96_000);
    let differs = |rig: &Rig, range: &Range<Time>| !program.sounds_like(&rig.program(), range);
    assert!(!differs(&base(), &whole));

    // Trimming the second clip doesn't touch the first half second, but does touch its own.
    let trimmed = tones(&[("a", 0, 48_000), ("b", 48_000, 30_000)]);
    assert!(!differs(&trimmed, &first) && differs(&trimmed, &whole));
    // Another source in, file or level.
    let slipped = tones(&[("a", 100, 48_000), ("b", 48_000, 48_000)]);
    assert!(differs(&slipped, &first));
    let other = tones(&[("c", 0, 48_000), ("b", 48_000, 48_000)]);
    assert!(differs(&other, &first));
    let clip = |rig: &Rig, i: usize| {
        let seq = rig.sequence();
        seq.tracks_of(TrackKind::Audio).next().unwrap().clips()[i].id
    };
    let mut louder = base();
    let a = clip(&louder, 0);
    louder.apply(Edit::SetGain {
        clip: a,
        gain: Gain::new(3.0),
    });
    assert!(differs(&louder, &first));
    // A fade or a crossfade changes only where it moves.
    let mut faded = base();
    faded.apply(Edit::SetGain {
        clip: a,
        gain: Gain::new(0.0).with_fades(Time::ZERO, samples(12_000)),
    });
    assert!(!differs(&faded, &first) && differs(&faded, &whole));
    let mut crossed = base();
    crossed.transition(a, TransitionKind::CrossDissolve, 4);
    assert!(!differs(&crossed, &first) && differs(&crossed, &whole));
    // A split, another track or another clip with the same sound change nothing.
    let mut split = base();
    split.apply(Edit::Split {
        clip: a,
        at: samples(12_000),
        with_linked: false,
    });
    assert!(!differs(&split, &whole));
    let mut below = Rig::new(base().files);
    below.names.formats = base().names.formats;
    let (_, track) = (below.track(), below.track());
    below.append(track, "a", Time::ZERO, samples(48_000));
    below.append(track, "b", samples(48_000), samples(48_000));
    assert!(!differs(&below, &whole));
}

/// Everything at once: a crossfade between two takes of one file, a dip, fades and gain, a
/// split clip, slow, fast and conformed clips, and sources at other rates and channel counts,
/// some starting between two samples.
fn everything() -> Rig {
    let noise = |n: i64, c: usize| {
        let x = (n.wrapping_mul(7919) + c as i64 * 104_729).rem_euclid(2003);
        (x as f32 / 2003.0 - 0.5) * 0.5
    };
    let file = |rate, channels, first| File {
        rate,
        channels,
        first,
        value: noise,
        ..File::default()
    };
    let mut rig = Rig::new([
        ("takes", file(48_000, 2, 800)),
        ("mono", file(48_000, 1, 0)),
        ("cd", file(44_100, 2, 1234)),
        ("hires", file(96_000, 2, 0)),
    ]);
    let s = secs;
    let one = rig.track();
    let a = rig.append(one, "takes", s(1, 1), s(1, 1));
    let b = rig.append(one, "takes", s(7, 1), s(1, 1));
    rig.append(one, "mono", s(3, 7), s(1, 1));
    rig.transition(a, TransitionKind::CrossDissolve, 10);
    rig.transition(b, TransitionKind::DipToBlack, 7);
    rig.apply(Edit::SetGain {
        clip: a,
        gain: Gain::new(4.0).with_fades(s(1, 4), Time::ZERO),
    });
    let two = rig.track();
    let slow = rig.append_at_speed(two, "takes", s(3, 1), s(1, 1), Rational::new(2, 5));
    rig.append_at_speed(two, "mono", s(3, 1), s(1, 1), Rational::new(2, 1));
    rig.append_at_speed(two, "cd", s(2, 3), s(1, 1), Rational::new(1000, 1001));
    rig.apply(Edit::Split {
        clip: slow,
        at: s(11, 24),
        with_linked: false,
    });
    let three = rig.track();
    rig.append(three, "cd", Time::ZERO, s(1, 1));
    rig.append(three, "hires", s(1001, 30_000), s(2, 1));
    rig
}

#[test]
fn one_block_and_irregular_chunks_are_bit_equal() {
    let rig = everything();
    let total = 48_000 * 3 + 500; // and a tail past the end
    let whole = rig.render(0, total, &[total]);
    assert!(whole.iter().any(|s| s.abs() > 0.5));
    for sizes in [
        &[960][..],
        &[1, 7, 2002, 960, 331, 4801],
        &[1601, 1602, 1602],
    ] {
        let chunks = rig.render(0, total, sizes);
        let differs = whole
            .iter()
            .zip(&chunks)
            .position(|(a, b)| a.to_bits() != b.to_bits());
        assert_eq!(differs, None, "in blocks of {sizes:?}");
    }
    // Started in the middle, with decoders that seek there.
    let from = 70_001;
    let seeked = rig.render(from, total, &[960]);
    assert_eq!(seeked, whole[from as usize * 2..]);
    // The tail is silent and complete.
    assert_eq!(whole.len(), total as usize * 2);
    assert!(whole[48_000 * 3 * 2..].iter().all(|&s| s == 0.0));
}

#[test]
fn a_crossfade_between_two_takes_of_one_file_keeps_the_power() {
    // The first take is only on the left channel, the second only on the right.
    let mut rig = Rig::new([(
        "takes",
        File::level(|n, c| {
            let second_take = n > 48_000 * 10;
            if (c == 1) == second_take { 0.5 } else { 0.0 }
        }),
    )]);
    let track = rig.track();
    let a = rig.append(track, "takes", secs(1, 1), secs(2, 1));
    rig.append(track, "takes", secs(20, 1), secs(2, 1));
    rig.transition(a, TransitionKind::CrossDissolve, 12);
    let (mut m, counts) = rig.mixer();
    let all = rig.render_with(&mut m, 0, 48_000 * 4, &[960]);
    let (l, r) = (left(&all), right(&all));
    // Half a second centered on the cut at two seconds.
    let (from, to) = (48_000 * 2 - 12_000, 48_000 * 2 + 12_000);
    assert!(l[..=from].iter().all(|&s| s == 0.5) && r[..=from].iter().all(|&s| s == 0.0));
    assert!(l[to..].iter().all(|&s| s == 0.0) && r[to..].iter().all(|&s| s == 0.5));
    for n in from + 1..to {
        let (out, inc) = (f64::from(l[n]) / 0.5, f64::from(r[n]) / 0.5);
        assert!((out * out + inc * inc - 1.0).abs() < 1e-6, "power at {n}");
        assert!(l[n] <= l[n - 1] && r[n] >= r[n - 1], "monotonic at {n}");
    }
    let counts = counts.lock().unwrap();
    assert_eq!(counts.opens, 2, "a decoder for each take");
    assert!(counts.seeks <= 2, "each positioned once: {}", counts.seeks);
}

#[test]
fn a_dip_is_silent_at_its_turn() {
    let mut rig = tones(&[("a", 48_000, 96_000), ("b", 48_000, 96_000)]);
    let seq = rig.sequence();
    let a = seq.tracks_of(TrackKind::Audio).next().unwrap().clips()[0].id;
    rig.transition(a, TransitionKind::DipToBlack, 12);
    let all = left(&rig.render(0, 96_000 * 2, &[960]));
    let (from, turn, to) = (96_000 - 12_000, 96_000, 96_000 + 12_000);
    assert!(all[..=from].iter().all(|&s| s == 0.1));
    assert!(all[to..].iter().all(|&s| s == 0.2));
    assert_eq!(all[turn], 0.0, "silent at the turn");
    // The level moves by at most a sample's step there: no click, and no overlap.
    assert!(all[turn - 1] < 1e-4 && all[turn + 1] < 1e-4);
    assert!(all[from..turn].windows(2).all(|w| w[1] <= w[0]));
    assert!(all[turn..to].windows(2).all(|w| w[1] >= w[0]));
}

/// A 997 Hz sine, sample by sample. Three hours in it is still exact: the phase is reduced
/// with whole numbers first.
fn sine(n: i64, rate: i64) -> f64 {
    let cycles = (n * 997).rem_euclid(rate) as f64 / rate as f64;
    (2.0 * PI * cycles).sin()
}

#[test]
fn speeds_move_the_pitch_and_keep_the_phase_three_hours_in() {
    let long = 48_000 * 3600 * 4;
    let mut rig = Rig::new([
        (
            "48",
            File {
                length: long,
                value: |n, _| (sine(n, 48_000) * 0.5) as f32,
                ..File::default()
            },
        ),
        (
            "44",
            File {
                rate: 44_100,
                length: long,
                value: |n, _| (sine(n, 44_100) * 0.5) as f32,
                ..File::default()
            },
        ),
    ]);
    let track = rig.track();
    let source_in = secs(3 * 3600 * 7 + 1, 7);
    let speeds = [
        ("48", Rational::new(2, 5)),
        ("48", Rational::new(2, 1)),
        ("48", Rational::new(1000, 1001)),
        ("44", Rational::ONE),
        ("44", Rational::new(1001, 1000)),
    ];
    for (name, speed) in speeds {
        rig.append_at_speed(track, name, source_in, secs(1, 1), speed);
    }
    let out = left(&rig.render(0, 48_000 * 5, &[960]));
    for (i, (name, speed)) in speeds.iter().enumerate() {
        let mut worst = 0.0f64;
        for n in 0..48_000i64 {
            // Cycles since the file's start, whole ones dropped exactly.
            let t = source_in + samples(n).scale(*speed);
            let cycles = t.seconds() * Rational::from_int(997);
            let phase = (cycles - Rational::from_int(cycles.floor())).to_f64();
            let ideal = (2.0 * PI * phase).sin() * 0.5;
            worst = worst.max((f64::from(out[i * 48_000 + n as usize]) - ideal).abs());
        }
        assert!(worst < 1e-4, "{name} at {speed}: off by {worst:e}");
    }
}

#[test]
fn holes_are_silent_and_move_nothing() {
    // Blocks 20..30 and 60..61 are missing from the file, and Matroska's rounded timestamps
    // don't tear blocks apart.
    for coarse in [false, true] {
        let mut rig = Rig::new([(
            "a",
            File {
                value: |n, _| 0.1 + (n % 997) as f32 * 1e-4,
                holes: vec![BLOCK * 20..BLOCK * 30, BLOCK * 60..BLOCK * 61],
                coarse,
                ..File::default()
            },
        )]);
        let track = rig.track();
        rig.append(track, "a", Time::ZERO, samples(BLOCK * 100));
        let out = left(&rig.render(0, BLOCK * 100, &[960]));
        let at = |range: Range<i64>| &out[range.start as usize..range.end as usize];
        // With coarse stamps everything after a hole may be up to half a millisecond off.
        let slack = if coarse { 24 } else { 0 };
        for hole in [BLOCK * 20..BLOCK * 30, BLOCK * 60..BLOCK * 61] {
            let inside = at(hole.start + slack..hole.end - slack);
            assert!(inside.iter().all(|&s| s == 0.0), "coarse: {coarse}");
        }
        for sound in [
            0..BLOCK * 20,
            BLOCK * 30..BLOCK * 60,
            BLOCK * 61..BLOCK * 100,
        ] {
            let sound = at(sound.start + slack..sound.end - slack);
            let steps = sound
                .windows(2)
                .filter(|w| (w[1] - w[0] - 1e-4).abs() > 1e-5 && w[1] != 0.1)
                .count();
            assert!(
                sound.iter().all(|&s| s >= 0.1) && steps == 0,
                "coarse: {coarse}"
            );
        }
        if !coarse {
            assert_eq!(
                out[(BLOCK * 30) as usize],
                0.1 + (BLOCK * 30 % 997) as f32 * 1e-4
            );
        }
    }
}

#[test]
fn a_clip_stays_with_its_decoder() {
    // Matroska rounds times to milliseconds, so decoders of one file that sought to different
    // places can be up to one apart. A clip that plays through a moment which another clip of
    // that file has shown before must not go over to that clip's decoder: that is a click.
    const IN: i64 = 54_720;
    let value: Value = |n, _| (n % 9973) as f32 * 5e-5;
    let mut rig = Rig::new([(
        "a",
        File {
            value,
            coarse: true,
            ..File::default()
        },
    )]);
    let (long, early) = (rig.track(), rig.track());
    rig.append(long, "a", samples(IN), secs(3, 1));
    // Half a second from later in the file, over the long clip's start.
    rig.append(early, "a", secs(2, 1), secs(1, 2));
    for block in [960, 2002] {
        let out = left(&rig.render(0, 120_000, &[block]));
        let out = &out[24_000..];
        // How far from its place each sample is.
        let shift = |i: usize, s: f32| {
            let n = IN + 24_000 + i as i64;
            (-48..=48).find(|k| value(n + k, 0) == s)
        };
        let first = shift(0, out[0]);
        assert!(first.is_some());
        for (i, &s) in out.iter().enumerate() {
            assert_eq!(shift(i, s), first, "sample {i} in blocks of {block}");
        }
    }
}

#[test]
fn a_clip_begins_with_sound_where_times_are_rounded() {
    // Block 103 of the file ends at sample 105,472 + 1024 = 106,496, but by its time, rounded
    // down, 16 samples earlier; block 104 starts 16 later by its own.
    let value: Value = |n, _| 0.1 + (n % 997) as f32 * 1e-4;
    for from in [106_470, 106_485, 106_490, 106_500, 106_520] {
        let mut rig = Rig::new([(
            "a",
            File {
                value,
                coarse: true,
                ..File::default()
            },
        )]);
        let track = rig.track();
        rig.append(track, "a", samples(from), samples(5000));
        let out = left(&rig.render(0, 5000, &[960]));
        let shift = (-48..=48).find(|k| value(from + k, 0) == out[0]);
        let shift = shift.unwrap_or_else(|| panic!("{} at first, from {from}", out[0]));
        for (i, &s) in out.iter().enumerate() {
            assert_eq!(
                s,
                value(from + shift + i as i64, 0),
                "sample {i} from {from}"
            );
        }
    }
}

#[test]
fn loud_mixes_are_limited_once() {
    let mut rig = tones(&[("f", 0, 9600)]);
    let two = rig.track();
    rig.append(two, "f", samples(100), samples(4800));
    let out = left(&rig.render(0, 9600, &[960]));
    let mut once = [0.6f32 + 0.6];
    fc_audio::limit(&mut once);
    assert!(once[0] > 0.99 && once[0] < 1.0);
    assert!(out[..4800].iter().all(|&s| s == once[0]), "{}", out[0]);
    assert!(out[4800..].iter().all(|&s| s == 0.6));
}

#[test]
fn channels_go_where_they_belong() {
    let mut rig = Rig::new([
        (
            "mono",
            File {
                channels: 1,
                value: |_, _| 0.25,
                ..File::default()
            },
        ),
        ("stereo", File::level(|_, c| if c == 0 { 0.5 } else { 0.1 })),
    ]);
    let track = rig.track();
    rig.append(track, "mono", Time::ZERO, samples(960));
    rig.append_at_speed(
        track,
        "mono",
        Time::from_secs_int(1),
        samples(960),
        Rational::new(1, 2),
    );
    rig.append(track, "stereo", Time::ZERO, samples(960));
    // Mono plays at its own level on both sides, at any speed.
    let out = rig.render(0, 960 * 3, &[700]);
    assert!(out[..960 * 2].iter().all(|&s| s == 0.25));
    assert!(
        out[960 * 2..960 * 4]
            .iter()
            .all(|&s| (s - 0.25).abs() < 1e-6)
    );
    assert!(out[960 * 4..].chunks(2).all(|f| f == [0.5, 0.1]));
    // Outputs with one channel and with six.
    let seq = rig.sequence();
    let (mut m, _) = rig.mixer();
    let mut on = |channels: u16| {
        let format = AudioFormat { channels, ..STEREO };
        let mut out = Vec::new();
        m.render(
            &seq,
            &rig.names,
            format,
            samples(1900),
            samples(40),
            &mut out,
        );
        assert_eq!(out.len(), 40 * usize::from(channels));
        out
    };
    let mono = on(1);
    assert!(mono[..20].iter().all(|s| (s - 0.25).abs() < 1e-6));
    assert!(mono[20..].iter().all(|s| (s - 0.3).abs() < 1e-6));
    let six = on(6);
    assert!(
        six[20 * 6..]
            .chunks(6)
            .all(|f| f == [0.5, 0.1, 0.0, 0.0, 0.0, 0.0])
    );
}

#[test]
fn mixing_again_what_is_queued_needs_no_seek() {
    let mut rig = tones(&[("a", 48_000, 48_000 * 5)]);
    let two = rig.track();
    rig.append_at_speed(two, "b", secs(1, 1), secs(5, 1), Rational::new(3, 1));
    let program = rig.program();
    let (m, counts) = rig.mixer();
    let mut m = m.with_history(playback_history());
    let mut out = vec![0.0; 960 * 2];
    let mut block = |m: &mut TimelineAudio, at: i64, frames: usize| {
        out.resize(
            m.prepare_program(&program, STEREO, samples(at), frames),
            0.0,
        );
        m.mix(&mut out);
        out.clone()
    };
    for b in 0..100 {
        block(&mut m, b * 960, 960);
    }
    let sought = counts.lock().unwrap().seeks;
    // An edit: from 0.4 s before the end of what was mixed, to its end, then on.
    let again = block(&mut m, 96_000 - 19_200, 19_200);
    assert!(again.iter().all(|&s| (s - 0.3).abs() < 1e-6));
    block(&mut m, 96_000, 960);
    assert_eq!(counts.lock().unwrap().seeks, sought);
}

/// Plays `rig` from `from` to `to` in 20 ms blocks as the feeder does, looking ahead after
/// each, and checks it sounds exactly as without that. `between` runs after each block with
/// its number.
fn play_ahead(
    rig: &Rig,
    m: &mut TimelineAudio,
    from: i64,
    to: i64,
    mut between: impl FnMut(i64, &TimelineAudio),
) {
    let program = rig.program();
    let expected = rig.render(from, to, &[960]);
    let mut out = vec![0.0; 960 * 2];
    for b in 0..(to - from) / 960 {
        let at = from + b * 960;
        m.prepare_program(&program, STEREO, samples(at), 960);
        m.mix(&mut out);
        let want = &expected[b as usize * 1920..][..1920];
        assert!(out == want, "block {b}");
        m.look_ahead(&program, STEREO, samples(at + 960));
        between(b, m);
    }
}

#[test]
fn decoders_for_the_next_clips_are_opened_ahead_on_their_own_thread() {
    let second = 48_000;
    let rig = tones(&[
        ("a", second, 3 * second),
        ("b", 30 * second, second),
        ("c", second, 3 * second),
        ("d", 0, second),
    ]);
    let (mut m, counts) = rig.mixer();
    play_ahead(&rig, &mut m, 0, second * 8, |b, _| {
        let opened = || counts.lock().unwrap().ahead.clone();
        // b, three seconds in, is asked for two seconds before.
        let expect = match b {
            0..50 => vec![],
            50..100 => vec!["b"],
            _ => return,
        };
        let started = std::time::Instant::now();
        while opened() != expect && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(opened(), expect, "after block {b}");
    });
    let counts = counts.lock().unwrap();
    assert_eq!(counts.opens, 4, "none was opened twice");
    assert_eq!(counts.ahead, ["b", "c", "d"]);
    assert_eq!(
        counts.seeks, 1,
        "a second in is near enough, thirty are not"
    );
    assert_eq!(m.seeks, 1);
}

#[test]
fn jump_cuts_in_one_file_take_turns_between_two_decoders() {
    let second = 48_000;
    let clips: Vec<_> = (0..12).map(|i| ("a", i * 5 * second, second)).collect();
    let rig = tones(&clips);
    let (mut m, counts) = rig.mixer();
    play_ahead(&rig, &mut m, 0, 12 * second, |_, _| {});
    let opens = counts.lock().unwrap().opens;
    assert!(opens <= 4, "two ahead, one playing, one done: {opens}");
}

#[test]
fn what_comes_first_is_opened_first() {
    let names: Vec<&'static str> = (0..12)
        .map(|i| &*Box::leak(format!("quick{i}").into_boxed_str()))
        .collect();
    let mut rig = tones(&names.iter().map(|n| (*n, 0, 4800)).collect::<Vec<_>>());
    let track = rig.track();
    rig.append(track, "a", Time::ZERO, samples(12_000));
    rig.append(track, "b", Time::ZERO, samples(12_000));
    let (mut m, counts) = rig.mixer();
    let program = rig.program();
    m.prepare_program(&program, STEREO, Time::ZERO, 960);
    m.look_ahead(&program, STEREO, samples(960));
    let started = std::time::Instant::now();
    while counts.lock().unwrap().ahead.len() < MAX_AHEAD {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        counts.lock().unwrap().ahead,
        ["quick1", "quick2", "b", "quick3", "quick4", "quick5"]
    );
}

#[test]
fn a_decoder_being_opened_when_its_clip_starts_is_waited_for() {
    // Opening takes longer than the first clip lasts.
    let mut rig = tones(&[("a", 0, 1920), ("b", 0, 9600), ("broken", 0, 960)]);
    rig.slow = Duration::from_millis(60);
    let (mut m, counts) = rig.mixer();
    play_ahead(&rig, &mut m, 0, 1920 + 9600 + 960, |_, _| {});
    let counts = counts.lock().unwrap();
    assert_eq!(
        (counts.opens, counts.ahead.as_slice()),
        (2, &["b".to_string()][..])
    );
    assert_eq!(m.decode_errors, 1);
    assert_eq!(m.failure().unwrap().path, Path::new("broken"));
}

#[test]
fn a_file_that_never_opens_holds_up_no_other() {
    let second = 48_000;
    let rig = tones(&[
        ("a", 0, second),
        ("asleep", 0, second),
        ("b", 0, 3 * second),
        ("c", 0, second),
    ]);
    rig.asleep.store(true, Ordering::Relaxed);
    let (mut m, counts) = rig.mixer();
    let program = rig.program();
    m.prepare_program(&program, STEREO, samples(second / 2), 960);
    m.look_ahead(&program, STEREO, samples(second / 2 + 960));
    assert_eq!(m.ahead.asked(), 2, "asleep, then b");
    // b is needed while the thread is still at the other.
    m.prepare_program(&program, STEREO, samples(2 * second), 960);
    let mut out = vec![0.0; 960 * 2];
    m.mix(&mut out);
    assert!(out.iter().all(|&s| s != 0.0));
    assert!(counts.lock().unwrap().ahead.is_empty(), "b didn't wait");
    assert_eq!(m.ahead.asked(), 1);
    // The thread goes on where it was, without opening b again.
    rig.asleep.store(false, Ordering::Relaxed);
    m.look_ahead(&program, STEREO, samples(4 * second));
    let started = std::time::Instant::now();
    while counts.lock().unwrap().ahead.len() < 2 {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
    let counts = counts.lock().unwrap();
    assert_eq!(counts.ahead, ["asleep", "c"]);
    assert_eq!(counts.opens, 4, "each once");
}

#[test]
fn a_jump_forgets_the_decoders_still_being_opened() {
    let second = 48_000;
    let mut rig = tones(&[("a", 0, second), ("b", 0, second), ("c", 0, 9 * second)]);
    rig.slow = Duration::from_millis(30);
    let program = rig.program();
    let (mut m, counts) = rig.mixer();
    m.prepare_program(&program, STEREO, Time::ZERO, 960);
    m.look_ahead(&program, STEREO, samples(960));
    assert_eq!(m.ahead.asked(), 2);
    m.jump();
    assert_eq!(m.ahead.asked(), 0);
    // Playing from elsewhere never sees b.
    m.prepare_program(&program, STEREO, samples(5 * second), 960);
    m.look_ahead(&program, STEREO, samples(5 * second + 960));
    std::thread::sleep(Duration::from_millis(100));
    m.jump();
    assert_eq!(m.sources(), 2, "a and c");
    assert!(counts.lock().unwrap().opens <= 3);
}

#[test]
fn many_quick_cuts_never_close_what_was_just_opened() {
    // Twenty files a tenth of a second each, over ten that play throughout: more than are
    // kept open ahead at once.
    let names: Vec<&'static str> = (0..20)
        .map(|i| &*Box::leak(format!("quick{i}").into_boxed_str()))
        .collect();
    let mut rig = tones(&names.iter().map(|n| (*n, 0, 4800)).collect::<Vec<_>>());
    for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
        let track = rig.track();
        rig.append(track, name, Time::ZERO, samples(96_000));
    }
    let (mut m, counts) = rig.mixer();
    play_ahead(&rig, &mut m, 0, 96_000, |_, m| {
        assert!(m.sources() <= 11 + MAX_IDLE + MAX_AHEAD);
    });
    assert_eq!(counts.lock().unwrap().opens, 30, "each once");
}

#[test]
fn a_clip_too_fast_to_hear_is_silent_and_costs_nothing() {
    let mut rig = tones(&[]);
    let track = rig.track();
    rig.append_at_speed(
        track,
        "a",
        Time::ZERO,
        secs(1, 1),
        Rational::new(1_000_000, 1),
    );
    rig.append_at_speed(track, "a", Time::ZERO, samples(960), Rational::new(50, 1));
    let (mut m, counts) = rig.mixer();
    let out = rig.render_with(&mut m, 0, 48_000 + 960, &[960]);
    assert!(out[..96_000].iter().all(|&s| s == 0.0));
    assert!(
        out[96_000 + 200..96_000 + 1900]
            .iter()
            .all(|&s| (s - 0.1).abs() < 1e-6)
    );
    assert!(counts.lock().unwrap().blocks < 100);
}

#[test]
fn many_speeds_share_a_few_filters() {
    let mut rig = tones(&[]);
    let track = rig.track();
    for i in 0..20 {
        rig.append_at_speed(
            track,
            "a",
            secs(1, 1),
            samples(960),
            Rational::new(100 + i, 100),
        );
        rig.append_at_speed(
            track,
            "a",
            secs(1, 1),
            samples(960),
            Rational::new(50 + i, 100),
        );
    }
    let (mut m, _) = rig.mixer();
    let out = rig.render_with(&mut m, 0, 960 * 40, &[960]);
    assert!(out.iter().all(|&s| (s - 0.1).abs() < 1e-6));
    assert!(m.filters.len() <= MAX_FILTERS, "{}", m.filters.len());
}

#[test]
#[ignore = "timing: run in release with --ignored --nocapture"]
fn mix_speed() {
    use std::time::Instant;

    // An hour-long timeline of 2000 clips on two tracks, a crossfade at every other cut.
    let mut rig = everything();
    let names = ["takes", "mono", "cd", "hires"];
    for t in 0..2 {
        let track = rig.track();
        let mut clips = Vec::new();
        for i in 0..1000i64 {
            let name = names[(i % 4) as usize];
            clips.push(rig.append(track, name, secs(2 + i % 40, 1), secs(43 + t, 12)));
        }
        for clip in clips.iter().step_by(2).take(499) {
            rig.transition(*clip, TransitionKind::CrossDissolve, 12);
        }
    }
    let seq = rig.sequence();
    let timed = |what: &str, runs: u32, mut f: Box<dyn FnMut() + '_>| {
        f();
        let started = Instant::now();
        (0..runs).for_each(|_| f());
        println!("{what}: {:?}", started.elapsed() / runs);
    };
    timed(
        "parts of 2000 clips",
        20,
        Box::new(|| {
            std::hint::black_box(seq.audio_parts(Time::ZERO..seq.duration()));
        }),
    );
    timed(
        "compiling 2000 clips",
        20,
        Box::new(|| {
            std::hint::black_box(rig.program());
        }),
    );
    let program = rig.program();
    timed(
        "comparing a quarter second",
        1000,
        Box::new(|| {
            std::hint::black_box(program.sounds_like(&program, &(secs(1800, 1)..secs(7201, 4))));
        }),
    );

    // Ten seconds of each kind of clip, in 20 ms blocks, decoding (made up here) apart.
    for (what, name, speed) in [
        ("copied", "takes", Rational::ONE),
        ("mono, copied", "mono", Rational::ONE),
        ("44.1 kHz", "cd", Rational::ONE),
        ("2/5 speed", "takes", Rational::new(2, 5)),
        ("2x speed", "takes", Rational::new(2, 1)),
        ("8x speed", "takes", Rational::new(8, 1)),
    ] {
        let mut one = Rig::new(rig.files.clone());
        one.names.formats = rig.names.formats.clone();
        let track = one.track();
        one.append_at_speed(track, name, secs(1, 1), secs(10, 1), speed);
        let program = one.program();
        let (mut m, _) = one.mixer();
        let mut out = vec![0.0; 960 * 2];
        let (mut prepared, mut mixed) = (Duration::ZERO, Duration::ZERO);
        for block in 0..500 {
            let t = Instant::now();
            m.prepare_program(&program, STEREO, samples(block * 960), 960);
            let u = Instant::now();
            m.mix(&mut out);
            prepared += u - t;
            mixed += u.elapsed();
        }
        println!(
            "{what}: per second of sound {:?} preparing, {:?} mixing",
            prepared / 10,
            mixed / 10
        );
    }
}
