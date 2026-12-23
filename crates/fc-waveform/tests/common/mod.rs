//! Test helpers: temporary folders, power profiles and a fake provider that synthesizes
//! audio, so the service can be tested anywhere without footage or codecs.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use fc_core::{Rational, Time, TimeBase};
use fc_media::{
    AudioBlock, AudioFormat, AudioSession, AudioStreamInfo, DecodePreferences, MediaError,
    MediaProvider, ProviderRegistry, SourceDescription, StreamDescription, StreamKind,
    VideoSession,
};
use fc_power::{MachineInfo, PowerObservation, PowerProfile, PowerSource, UserOverride, decide};
use fc_waveform::{Waveform, WaveformEvent};

/// A folder under Cargo's test scratch directory, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        // A test archive built elsewhere runs where the build's target folder doesn't exist.
        let built = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let base = if built.is_dir() {
            built.to_path_buf()
        } else {
            std::env::temp_dir().join("fc-waveform-tests")
        };
        let path = base.join(format!(
            "{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const MACHINE: MachineInfo = MachineInfo {
    physical_cores: 8,
    logical_cpus: 16,
};

pub fn plugged_in() -> PowerProfile {
    decide(&PowerObservation::DESKTOP, UserOverride::Automatic, MACHINE)
}

pub fn on_battery() -> PowerProfile {
    let obs = PowerObservation {
        source: PowerSource::Battery,
        ..PowerObservation::DESKTOP
    };
    decide(&obs, UserOverride::Automatic, MACHINE)
}

/// Plugged in, but one job at a time, so the order jobs run in is observable.
pub fn one_at_a_time() -> PowerProfile {
    PowerProfile {
        decoder_threads: 1,
        background_threads: 1,
        ..plugged_in()
    }
}

/// On battery with one visible worker: background requests wait, visible ones run one at
/// a time, so their order is observable.
pub fn one_at_a_time_on_battery() -> PowerProfile {
    PowerProfile {
        decoder_threads: 1,
        ..on_battery()
    }
}

/// The 800/48000 s start offset AAC has in the test clips.
pub fn aac_start() -> Time {
    Time::from_seconds(Rational::new(800, 48_000))
}

pub type Signal = Arc<dyn Fn(u64, usize) -> f32 + Send + Sync>;

/// A synthetic stream: sample `n` of channel `c` is `signal(n, c)`.
#[derive(Clone)]
pub struct Synth {
    pub format: AudioFormat,
    pub start: Time,
    pub frames: u64,
    /// Frames per decoded block.
    pub block: usize,
    pub signal: Signal,
}

impl fmt::Debug for Synth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Synth")
            .field("format", &self.format)
            .field("start", &self.start)
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl Synth {
    pub fn duration(&self) -> Time {
        Time::from_seconds(Rational::new(
            self.frames as i64,
            i64::from(self.format.sample_rate),
        ))
    }

    /// Stereo 48 kHz: channel 0 a 1 kHz sine at 0.5 with a 0.9 burst from 1.0 to 1.5 s,
    /// channel 1 a ±0.25 square wave with a 100-sample half period.
    pub fn tones(seconds: u64) -> Synth {
        Synth {
            format: AudioFormat::STEREO_48K,
            start: aac_start(),
            frames: seconds * 48_000,
            block: 1024,
            signal: Arc::new(|n, c| {
                if c == 0 {
                    let amp = if (48_000..72_000).contains(&n) {
                        0.9
                    } else {
                        0.5
                    };
                    (amp * (2.0 * std::f64::consts::PI * 1000.0 * n as f64 / 48_000.0).sin()) as f32
                } else if (n / 100) % 2 == 0 {
                    0.25
                } else {
                    -0.25
                }
            }),
        }
    }
}

/// Holds decoding while closed.
#[derive(Debug, Default)]
pub struct Gate {
    closed: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    pub fn close(&self) {
        *self.closed.lock().unwrap() = true;
    }

    pub fn open(&self) {
        *self.closed.lock().unwrap() = false;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut closed = self.closed.lock().unwrap();
        while *closed {
            closed = self.cv.wait(closed).unwrap();
        }
    }
}

fn key(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap()
}

/// A provider serving [`Synth`] streams for registered paths: stream 0 is audio, stream 1
/// a data track.
#[derive(Debug)]
pub struct FakeProvider {
    files: Mutex<HashMap<PathBuf, Synth>>,
    opens: Mutex<HashMap<PathBuf, usize>>,
    version: String,
    pub gate: Arc<Gate>,
    started: Mutex<Option<Sender<PathBuf>>>,
}

impl FakeProvider {
    pub fn new(version: &str) -> Arc<FakeProvider> {
        Arc::new(FakeProvider {
            files: Mutex::default(),
            opens: Mutex::default(),
            version: version.into(),
            gate: Arc::default(),
            started: Mutex::default(),
        })
    }

    /// Writes a small file at `path` (so it has a size and modified time) and serves
    /// `synth` for it.
    pub fn add(&self, path: &Path, synth: Synth) {
        if !path.exists() {
            std::fs::write(path, b"fake audio").unwrap();
        }
        self.files.lock().unwrap().insert(key(path), synth);
    }

    pub fn registry(self: &Arc<Self>) -> ProviderRegistry {
        let mut r = ProviderRegistry::new();
        r.register(Arc::clone(self) as Arc<dyn MediaProvider>);
        r
    }

    /// Audio sessions opened for `path`.
    pub fn opens(&self, path: &Path) -> usize {
        self.opens
            .lock()
            .unwrap()
            .get(&key(path))
            .copied()
            .unwrap_or(0)
    }

    /// Reports every audio session opened, by path.
    pub fn on_open(&self) -> Receiver<PathBuf> {
        let (tx, rx) = std::sync::mpsc::channel();
        *self.started.lock().unwrap() = Some(tx);
        rx
    }

    fn synth(&self, path: &Path) -> Result<Synth, MediaError> {
        self.files
            .lock()
            .unwrap()
            .get(&key(path))
            .cloned()
            .ok_or_else(|| MediaError::Unsupported(format!("not fake: {}", path.display())))
    }
}

impl MediaProvider for FakeProvider {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn version(&self) -> String {
        self.version.clone()
    }

    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        let synth = self.synth(path)?;
        let tb = TimeBase::new(1, i64::from(synth.format.sample_rate));
        Ok(SourceDescription {
            path: key(path),
            container: "fake".into(),
            photo: false,
            duration: Some(synth.duration()),
            streams: vec![
                StreamDescription {
                    index: 0,
                    time_base: tb,
                    start: Some(synth.start),
                    duration: Some(synth.duration()),
                    frame_count: None,
                    cut_off: None,
                    codec: "pcm".into(),
                    profile: None,
                    codec_tag: None,
                    kind: StreamKind::Audio(AudioStreamInfo {
                        sample_rate: synth.format.sample_rate,
                        channels: synth.format.channels,
                        channel_layout: None,
                        sample_format: "flt".into(),
                    }),
                    tags: BTreeMap::new(),
                },
                StreamDescription {
                    index: 1,
                    time_base: tb,
                    start: None,
                    duration: None,
                    frame_count: None,
                    cut_off: None,
                    codec: "tmcd".into(),
                    profile: None,
                    codec_tag: None,
                    kind: StreamKind::Data,
                    tags: BTreeMap::new(),
                },
            ],
            tags: BTreeMap::new(),
            probed_by: format!("fake {}", self.version),
        })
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
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        let synth = self.synth(path)?;
        if stream != 0 {
            return Err(MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            });
        }
        if format != synth.format {
            return Err(MediaError::Unsupported(format!(
                "asked for {format:?}, the stream is {:?}",
                synth.format
            )));
        }
        *self.opens.lock().unwrap().entry(key(path)).or_default() += 1;
        if let Some(tx) = &*self.started.lock().unwrap() {
            let _ = tx.send(key(path));
        }
        Ok(Box::new(FakeSession {
            synth,
            pos: 0,
            gate: Arc::clone(&self.gate),
        }))
    }
}

struct FakeSession {
    synth: Synth,
    pos: u64,
    gate: Arc<Gate>,
}

impl fmt::Debug for FakeSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeSession")
            .field("pos", &self.pos)
            .finish()
    }
}

impl AudioSession for FakeSession {
    fn format(&self) -> AudioFormat {
        self.synth.format
    }

    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        let rate = Rational::from_int(i64::from(self.synth.format.sample_rate));
        self.pos = ((time - self.synth.start).seconds() * rate).floor().max(0) as u64;
        Ok(())
    }

    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        self.gate.wait();
        if self.pos >= self.synth.frames {
            return Ok(None);
        }
        let n = (self.synth.block as u64).min(self.synth.frames - self.pos);
        let ch = usize::from(self.synth.format.channels);
        let signal = &self.synth.signal;
        let samples: Vec<f32> = (self.pos..self.pos + n)
            .flat_map(|i| (0..ch).map(move |c| signal(i, c)))
            .collect();
        let start = self.synth.start
            + Time::from_seconds(Rational::new(
                self.pos as i64,
                i64::from(self.synth.format.sample_rate),
            ));
        self.pos += n;
        Ok(Some(AudioBlock {
            stream: 0,
            start,
            format: self.synth.format,
            samples: Arc::from(samples),
        }))
    }
}

/// Waits for the next event, failing the test after ten seconds.
pub fn next_event(rx: &Receiver<WaveformEvent>) -> WaveformEvent {
    rx.recv_timeout(Duration::from_secs(10))
        .expect("an event within ten seconds")
}

/// Waits for the next Ready or Failed event, skipping progress.
pub fn next_result(rx: &Receiver<WaveformEvent>) -> WaveformEvent {
    loop {
        match next_event(rx) {
            WaveformEvent::Progress { .. } => continue,
            e => return e,
        }
    }
}

/// The waveform of the next result, which must be Ready for `ticket`.
pub fn ready(rx: &Receiver<WaveformEvent>, ticket: u64) -> (Arc<Waveform>, bool) {
    match next_result(rx) {
        WaveformEvent::Ready {
            ticket: t,
            waveform,
            cached,
        } if t == ticket => (waveform, cached),
        other => panic!("expected Ready for ticket {ticket}, got {other:?}"),
    }
}
