//! The audio feed thread: mixes the timeline's audible clips into the output device and
//! provides the clock video is presented against.
//!
//! The thread owns the [`AudioOutput`]. While playing it keeps about a quarter second
//! buffered, waking roughly every 100 ms to top it up. While paused it blocks on its command
//! channel and the device stream is paused, so nothing runs. The device opens only when a
//! timeline with sound plays for the first time.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use fc_audio::{AudioClock, AudioOutput, OutputOptions, PlaybackClock};
use fc_core::{Rational, Time};
use fc_media::{AudioFormat, ProviderRegistry};
use fc_timeline::Sequence;

use crate::resolve::SourceResolver;

pub(crate) enum AudioCmd {
    Timeline(Arc<Sequence>, Arc<dyn SourceResolver>),
    /// Starts playing at a time; answers whether audio is actually playing.
    Play(Time, Sender<bool>),
    Pause,
    Seek(Time),
    Shutdown,
}

/// Audio kept ahead of the device (a quarter second) and the chunk mixed per step.
fn fill_target() -> Rational {
    Rational::new(1, 4)
}
const CHUNK_MS: i64 = 20;

/// Handle the engine keeps.
/// Counters for traces.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct AudioStats {
    pub chunks: u64,
    pub seeks: u64,
    pub decode_errors: u64,
    pub underrun_events: u64,
    pub underrun_frames: u64,
}

#[derive(Debug)]
pub(crate) struct AudioFeed {
    pub tx: Sender<AudioCmd>,
    pub stats: Arc<std::sync::Mutex<AudioStats>>,
    /// Set once the device has opened.
    pub clock: Arc<OnceLock<AudioClock>>,
}

struct Feeder {
    output: Option<AudioOutput>,
    failed: bool,
    seq: Option<Arc<Sequence>>,
    resolver: Option<Arc<dyn SourceResolver>>,
    mixer: crate::mixdown::TimelineAudio,
    next: Time,
    playing: bool,
    clock: Arc<OnceLock<AudioClock>>,
    scratch: Vec<f32>,
    stats: Arc<std::sync::Mutex<AudioStats>>,
}

impl Feeder {
    fn output(&mut self) -> Option<&mut AudioOutput> {
        if self.output.is_none() && !self.failed {
            match AudioOutput::open_default(OutputOptions::default()) {
                Ok(out) => {
                    let _ = self.clock.set(out.clock());
                    self.output = Some(out);
                }
                Err(e) => {
                    eprintln!("framecut: no audio output ({e}); playing silently");
                    self.failed = true;
                }
            }
        }
        self.output.as_mut()
    }

    /// Mixes `[start, start + len)` of the timeline into `self.scratch`.
    fn mix_chunk(&mut self, format: AudioFormat, start: Time, len: Time) {
        let (Some(seq), Some(resolver)) = (self.seq.clone(), self.resolver.clone()) else {
            let frames = (len.seconds() * Rational::from_int(format.sample_rate as i64)).round().max(0) as usize;
            self.scratch.clear();
            self.scratch.resize(frames * format.channels as usize, 0.0);
            return;
        };
        self.mixer.render(&seq, resolver.as_ref(), format, start, len, &mut self.scratch);
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        s.chunks += 1;
        s.seeks = self.mixer.seeks;
        s.decode_errors = self.mixer.decode_errors;
        if let Some(o) = self.output.as_ref() {
            let u = o.underruns();
            s.underrun_events = u.events;
            s.underrun_frames = u.frames;
        }
    }

    fn fill(&mut self) {
        let Some(format) = self.output.as_ref().map(|o| o.format()) else { return };
        let chunk = Time::from_seconds(Rational::new(CHUNK_MS, 1000));
        let end = self.seq.as_ref().map_or(Time::ZERO, |s| s.duration());
        while self.output.as_ref().is_some_and(|o| o.buffered().seconds() < fill_target()) {
            if self.next >= end {
                if let Some(o) = self.output.as_mut() {
                    o.finish();
                }
                return;
            }
            let start = self.next;
            self.mix_chunk(format, start, chunk);
            let samples = std::mem::take(&mut self.scratch);
            let pushed = self.output.as_mut().and_then(|o| o.push(start, &samples).ok()).unwrap_or(0);
            self.scratch = samples;
            if pushed == 0 {
                return;
            }
            self.next = start + Time::from_seconds(Rational::new(pushed as i64, format.sample_rate as i64));
        }
    }

    fn handle(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::Timeline(seq, resolver) => {
                self.seq = Some(seq);
                self.resolver = Some(resolver);
                // Edits may change what is audible anywhere: re-mix from the playhead.
                if self.playing {
                    let at = self.output.as_ref().map(|o| o.clock().now()).unwrap_or(self.next);
                    self.seek(at);
                }
            }
            AudioCmd::Play(at, ack) => {
                if self.output().is_none() {
                    let _ = ack.send(false);
                    return;
                }
                self.seek(at);
                self.fill();
                let ok = self.output.as_mut().is_some_and(|o| o.play().is_ok());
                self.playing = ok;
                let _ = ack.send(ok);
            }
            AudioCmd::Pause => {
                if let Some(o) = self.output.as_mut() {
                    let _ = o.pause();
                }
                self.playing = false;
            }
            AudioCmd::Shutdown => {}
            AudioCmd::Seek(at) => {
                self.seek(at);
                if self.playing {
                    self.fill();
                }
            }
        }
    }

    fn seek(&mut self, at: Time) {
        self.next = at;
        if let Some(o) = self.output.as_mut() {
            o.flush_to(at);
        }
    }
}

pub(crate) fn spawn(providers: ProviderRegistry) -> (AudioFeed, std::thread::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let clock = Arc::new(OnceLock::new());
    let stats = Arc::new(std::sync::Mutex::new(AudioStats::default()));
    let feeder = Feeder {
        stats: stats.clone(),

        output: None,
        failed: false,
        seq: None,
        resolver: None,
        mixer: crate::mixdown::TimelineAudio::new(providers.clone(), false),
        next: Time::ZERO,
        playing: false,
        clock: clock.clone(),
        scratch: Vec::new(),
    };
    let handle = std::thread::Builder::new()
        .name("framecut-audio".into())
        .spawn(move || run(feeder, rx))
        .expect("spawn audio");
    (AudioFeed { tx, stats, clock }, handle)
}

fn run(mut f: Feeder, rx: Receiver<AudioCmd>) {
    loop {
        let cmd = if f.playing {
            // Top up roughly every 100 ms while playing.
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        };
        if let Some(c) = cmd {
            if matches!(c, AudioCmd::Shutdown) {
                if let Some(o) = f.output.as_mut() {
                    let _ = o.pause();
                }
                return;
            }
            f.handle(c);
        }
        if f.playing {
            f.fill();
        }
    }
}
