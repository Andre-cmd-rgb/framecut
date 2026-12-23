//! The audio feed thread: mixes the timeline's sound into the output device and provides the
//! clock video is presented against.
//!
//! The thread owns the [`AudioOutput`] and the [`TimelineAudio`] mixer. While playing it keeps
//! about a quarter second buffered, waking roughly every 100 ms to top it up: it decodes and
//! mixes, well ahead of the device, whose callback only copies from the queue. While paused it
//! blocks on its command channel and the device stream is paused, so nothing runs. The device
//! opens only when a timeline with sound plays for the first time.
//!
//! The thread answers every start and seek through the [`ClockLink`], so the engine never
//! waits for it. If the device fails while playing (unplugged, or the default device
//! changed, or it just stops asking for sound), the thread reopens the default device and
//! carries on from where the sound stopped; if no device works, video continues on the
//! monotonic clock. A failed device is tried again at the next start: the audio systems tell
//! nobody without an open stream that a device appeared, and looking for one now and then
//! would be polling.
//!
//! Reading a file can take long (a drive that is asleep, or no longer there). Clips that come
//! up are opened ahead, and what is queued covers short delays. When the sound runs dry for
//! longer, video goes on without it ([`ClockLink::now`]), and the thread joins it again once
//! it has read what it was waiting for. Gaps that keep coming are reported, with the file
//! (`late_sound.rs`).
//!
//! An edit while playing compiles the timeline's sound again. If what is queued for the
//! device would sound different, it is mixed again and swapped in without stopping the clock.
//! When an edit gives a silent timeline its first sound, video already runs on the monotonic
//! clock: the thread starts the device with silence, waits until its clock moves, sets that
//! clock to the time video shows, and only then hands it over ([`AudioCmd::Join`]).

use std::mem::discriminant;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use fc_audio::{AudioError, AudioOutput, OutputOptions, PlaybackClock};
use fc_core::{Rational, Rounding, Time, TimeBase};
use fc_media::{AudioFormat, ProviderRegistry};
use fc_timeline::Sequence;

use crate::clock::ClockLink;
use crate::late_sound::{LateSound, Lateness};
use crate::mixdown::{Program, TimelineAudio, playback_history};
use crate::resolve::SourceResolver;
use crate::sound::SoundOutput;

pub(crate) enum AudioCmd {
    Timeline(Arc<Sequence>, Arc<dyn SourceResolver>),
    /// No timeline (a project closed): stop and close every decoder.
    Clear,
    /// Starts playing at a time, for the engine clock's generation.
    Play(Time, u64),
    /// The timeline got its first sound while video plays on the monotonic clock: start the
    /// device alongside and take the clock over, for the engine clock's generation.
    Join(u64),
    Pause,
    /// Jumps while playing, for the engine clock's generation.
    Seek(Time, u64),
    /// Opens an output if none works, for the user who asked to try again.
    Try,
    Shutdown,
}

/// Audio kept ahead of a device that takes `period` at a time: a quarter second, or for one
/// that takes a lot at once two periods and what it plays while the thread sleeps.
fn fill_target(period: Time) -> Time {
    let two_and_a_wake = period + period + Time::from_seconds(Rational::new(1, 10));
    two_and_a_wake.max(Time::from_seconds(Rational::new(1, 4)))
}
/// The chunks it is mixed in, per second.
const CHUNKS_PER_SEC: u32 = 50;
/// How often the thread tops up the device while playing.
const WAKE: Duration = Duration::from_millis(100);
/// How often it looks whether the device has started while joining a running clock, and how
/// often at most (two seconds): the device's clock moves once two of its periods agree on
/// when they are heard.
const JOIN_WAKE: Duration = Duration::from_millis(10);
const JOIN_WAKES: u32 = 200;
/// A device that asks for no sound for this many wakes in a row (three seconds) has stopped,
/// whatever it says.
const STALLED_WAKES: u32 = 30;
/// Sound that fails this many times without playing [`STEADY_WAKES`] (ten seconds) in between,
/// by a failed device or because it wasn't ready in time, is given up until the next start, so
/// video doesn't stop for it over and over.
const MAX_FAILURES: u32 = 3;
const STEADY_WAKES: u32 = 100;

/// Counters for traces.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct AudioStats {
    pub chunks: u64,
    pub seeks: u64,
    pub decode_errors: u64,
    pub underrun_events: u64,
    pub underrun_frames: u64,
    /// Edits during playback that changed audio already queued for the device, which was
    /// mixed again and swapped in without stopping the clock.
    #[serde(default)]
    pub requeued: u64,
    /// Audio decoders open now.
    #[serde(default)]
    pub sources: u64,
    /// Device periods played silent because the feeder changed the queue in that very
    /// instant, on every try (not underruns; practically never).
    #[serde(default)]
    pub contended_periods: u64,
}

/// [`AudioStats`] as the thread counts them, for others to read at any time without a lock.
#[derive(Debug, Default)]
pub(crate) struct SharedStats {
    chunks: AtomicU64,
    seeks: AtomicU64,
    decode_errors: AtomicU64,
    underrun_events: AtomicU64,
    underrun_frames: AtomicU64,
    requeued: AtomicU64,
    sources: AtomicU64,
    contended_periods: AtomicU64,
}

impl SharedStats {
    pub fn get(&self) -> AudioStats {
        let of = |n: &AtomicU64| n.load(Ordering::Relaxed);
        AudioStats {
            chunks: of(&self.chunks),
            seeks: of(&self.seeks),
            decode_errors: of(&self.decode_errors),
            underrun_events: of(&self.underrun_events),
            underrun_frames: of(&self.underrun_frames),
            requeued: of(&self.requeued),
            sources: of(&self.sources),
            contended_periods: of(&self.contended_periods),
        }
    }
}

/// The engine's handle on the audio thread.
#[derive(Debug)]
pub(crate) struct AudioFeed {
    pub tx: Sender<AudioCmd>,
    pub stats: Arc<SharedStats>,
}

/// The output device as the feeder drives it: [`AudioOutput`], or a fake in tests.
pub(crate) trait Output: Send {
    fn format(&self) -> AudioFormat;
    fn clock(&self) -> Arc<dyn PlaybackClock>;
    fn buffered(&self) -> Time;
    fn push(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError>;
    fn flush_to(&mut self, at: Time);
    /// Replaces the queued audio without stopping the clock (see [`AudioOutput::replace_queued`]).
    fn replace_queued(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError>;
    /// Renames every instant by `by`: the clock reads that much later from now on, and what
    /// is queued stays where it is (see [`AudioOutput::shift`]).
    fn shift(&mut self, by: Time);
    fn finish(&mut self);
    fn play(&mut self) -> Result<(), AudioError>;
    fn pause(&mut self) -> Result<(), AudioError>;
    /// The stream failed or lost its device and must be reopened.
    fn broken(&self) -> bool;
    /// Opens the default device again, paused and empty, with the clock held where it was.
    fn reopen(&mut self) -> Result<AudioFormat, AudioError>;
    /// How much sound the device takes at a time (zero if it doesn't say).
    fn period(&self) -> Time;
    /// How often the device has asked for sound since it was opened.
    fn periods(&self) -> u64;
    /// Underrun events and padded frames.
    fn underruns(&self) -> (u64, u64);
    /// Periods played silent because the queue changed (see [`fc_audio::Underruns`]).
    fn contended(&self) -> u64 {
        0
    }
}

impl Output for AudioOutput {
    fn format(&self) -> AudioFormat {
        AudioOutput::format(self)
    }
    fn clock(&self) -> Arc<dyn PlaybackClock> {
        Arc::new(AudioOutput::clock(self))
    }
    fn buffered(&self) -> Time {
        AudioOutput::buffered(self)
    }
    fn push(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        AudioOutput::push(self, start, samples)
    }
    fn flush_to(&mut self, at: Time) {
        AudioOutput::flush_to(self, at);
    }
    fn replace_queued(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        AudioOutput::replace_queued(self, start, samples)
    }
    fn shift(&mut self, by: Time) {
        AudioOutput::shift(self, by);
    }
    fn finish(&mut self) {
        AudioOutput::finish(self);
    }
    fn play(&mut self) -> Result<(), AudioError> {
        AudioOutput::play(self)
    }
    fn pause(&mut self) -> Result<(), AudioError> {
        AudioOutput::pause(self)
    }
    fn broken(&self) -> bool {
        self.status().needs_reopen()
    }
    fn reopen(&mut self) -> Result<AudioFormat, AudioError> {
        AudioOutput::reopen(self)
    }
    fn period(&self) -> Time {
        AudioOutput::period(self).unwrap_or(Time::ZERO)
    }
    fn periods(&self) -> u64 {
        AudioOutput::periods(self)
    }
    fn underruns(&self) -> (u64, u64) {
        let u = AudioOutput::underruns(self);
        (u.events, u.frames)
    }
    fn contended(&self) -> u64 {
        AudioOutput::underruns(self).contended
    }
}

/// Opens the output device.
pub(crate) type OpenOutput = Box<dyn FnMut() -> Result<Box<dyn Output>, AudioError> + Send>;

/// What the thread is doing with the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Stopped,
    /// The device plays silence from `from` until its clock moves; then it takes over the
    /// clock video already runs on.
    Joining {
        from: Time,
        wakes: u32,
    },
    Playing,
}

struct Feeder {
    open: OpenOutput,
    output: Option<Box<dyn Output>>,
    /// The device would not open or reopen; logged once until it works again.
    unavailable: bool,
    timeline: Option<(Arc<Sequence>, Arc<dyn SourceResolver>)>,
    /// What `timeline` sounds like at the rate it was compiled for. `None` when it changed
    /// while nothing played: compiled when it is needed.
    program: Option<(Program, u32)>,
    mixer: TimelineAudio,
    /// Where the audio queued for the device ends.
    next: Time,
    mode: Mode,
    /// The engine clock generation of the last start or seek, for reporting a lost device.
    generation: u64,
    link: Arc<ClockLink>,
    scratch: Vec<f32>,
    stats: Arc<SharedStats>,
    /// The device's periods when they last changed, and the wakes since.
    periods: u64,
    quiet_wakes: u32,
    /// Times the device stopped asking for sound since it last did.
    stalls: u32,
    /// The queue still holds what an edit changed: there was no room for the new sound.
    stale: bool,
    /// Times the sound failed lately, and the wakes since the last one.
    failures: u32,
    steady_wakes: u32,
    /// Reading the files takes longer than hearing them: the queue isn't full yet although a
    /// full one's worth was added, so it is topped up again at once.
    behind: bool,
    /// The queue was emptied for a start or a jump and not filled again yet. That it is empty
    /// is no gap.
    emptied: bool,
    /// The file last waited for so long that the queue may have run out.
    slow: Option<PathBuf>,
    lateness: Lateness,
}

/// `frames` at `rate`, as a duration.
fn span(frames: usize, rate: u32) -> Time {
    Time::from_ticks(frames as i64, TimeBase::new(1, i64::from(rate.max(1))))
}

impl Feeder {
    fn new(providers: ProviderRegistry, link: Arc<ClockLink>, open: OpenOutput) -> Feeder {
        Feeder {
            open,
            output: None,
            unavailable: false,
            timeline: None,
            program: None,
            mixer: TimelineAudio::new(providers, false).with_history(playback_history()),
            next: Time::ZERO,
            mode: Mode::Stopped,
            generation: 0,
            link,
            scratch: Vec::new(),
            stats: Default::default(),
            periods: 0,
            quiet_wakes: 0,
            stalls: 0,
            stale: false,
            failures: 0,
            steady_wakes: 0,
            behind: false,
            emptied: false,
            slow: None,
            lateness: Lateness::default(),
        }
    }

    /// Tells the user what is new about sound that comes too late.
    fn late(&self, news: Option<LateSound>) {
        let Some(news) = news else {
            return;
        };
        match &news {
            LateSound::Gaps(file) => {
                log::warn!("the sound has gaps: {} is read too slowly", file.display());
            }
            LateSound::GivenUp(file) => {
                log::warn!("playing silently: {} is read too slowly", file.display());
            }
            LateSound::Over => log::info!("the sound has no more gaps"),
        }
        self.link.late.found(news);
    }

    /// Notes the file mixing just waited for, if that took so long that the queue, which holds
    /// more than one wake's sound when the thread wakes, may have run out.
    fn note_waits(&mut self) -> Option<PathBuf> {
        let file = self.mixer.waits.take(WAKE)?;
        self.slow = Some(file.clone());
        Some(file)
    }

    fn unavailable(&mut self, e: &AudioError) {
        self.missing(e.to_string());
    }

    /// Playback goes on silently. Why.
    fn missing(&mut self, why: String) {
        if !self.unavailable {
            log::warn!("no audio output ({why}); playing silently");
        }
        self.unavailable = true;
        self.link.sound.found(SoundOutput::Missing(why));
    }

    /// The output opened, or plays.
    fn works(&mut self) {
        self.unavailable = false;
        self.link.sound.found(SoundOutput::Works);
    }

    /// Opens the device's default replacement, if any works right now.
    fn reopen(&mut self) -> bool {
        let Some(o) = self.output.as_mut() else {
            return false;
        };
        self.quiet_wakes = 0;
        match o.reopen() {
            Ok(_) => {
                self.unavailable = false;
                self.periods = o.periods();
                true
            }
            Err(e) => {
                self.unavailable(&e);
                false
            }
        }
    }

    /// The working output: opened on first use, reopened if its stream broke. `None` when no
    /// device works right now.
    fn output(&mut self) -> Option<&mut Box<dyn Output>> {
        if self.output.as_ref().is_some_and(|o| o.broken()) && !self.reopen() {
            return None;
        }
        if self.output.is_none() {
            match (self.open)() {
                Ok(o) => {
                    self.link.set_audio_clock(o.clock());
                    self.output = Some(o);
                    self.unavailable = false;
                }
                Err(e) => {
                    self.unavailable(&e);
                    return None;
                }
            }
        }
        self.output.as_mut()
    }

    /// Makes sure the timeline is compiled for `rate`.
    fn compile(&mut self, rate: u32) {
        if self.program.as_ref().is_some_and(|(_, r)| *r == rate) {
            return;
        }
        self.program = self.timeline.as_ref().map(|(seq, resolver)| {
            let all = Time::ZERO..seq.duration();
            (self.mixer.compile(seq, all, resolver.as_ref(), rate), rate)
        });
    }

    /// Mixes `frames` frames of the timeline from `start` into `self.scratch`.
    fn mix(&mut self, format: AudioFormat, start: Time, frames: usize) {
        self.compile(format.sample_rate);
        let samples = frames * usize::from(format.channels);
        self.scratch.resize(samples, 0.0);
        let Some((program, _)) = &self.program else {
            self.scratch.fill(0.0);
            return;
        };
        self.mixer.prepare_program(program, format, start, frames);
        self.mixer.mix(&mut self.scratch);
        let set = |n: &AtomicU64, to: u64| n.store(to, Ordering::Relaxed);
        self.stats.chunks.fetch_add(1, Ordering::Relaxed);
        set(&self.stats.seeks, self.mixer.seeks);
        set(&self.stats.decode_errors, self.mixer.decode_errors);
        set(&self.stats.sources, self.mixer.sources() as u64);
        if let Some(o) = self.output.as_ref() {
            let (events, padded) = o.underruns();
            set(&self.stats.underrun_events, events);
            set(&self.stats.underrun_frames, padded);
            set(&self.stats.contended_periods, o.contended());
        }
    }

    /// Tops up what is queued for the device, then has decoders opened for what comes next.
    fn fill(&mut self) {
        let ran_dry = |f: &Feeder| f.output.as_ref().map_or(0, |o| o.underruns().0);
        let before = ran_dry(self);
        let emptied = std::mem::take(&mut self.emptied);
        let _ = self.mixer.waits.take(Duration::ZERO);
        self.top_up();
        if let Some(file) = self.note_waits()
            && !emptied
            && ran_dry(self) > before
        {
            let news = self.lateness.gap(file);
            self.late(news);
        }
        if let (Some(o), Some((program, _))) = (&self.output, &self.program) {
            self.mixer.look_ahead(program, o.format(), self.next);
        }
    }

    /// Adds a full queue's worth at most, so that commands are heard also while reading the
    /// files takes longer than playing them.
    fn top_up(&mut self) {
        self.behind = false;
        let Some((format, full)) = self.output.as_ref().map(|o| {
            let full = fill_target(o.period());
            (o.format(), full)
        }) else {
            return;
        };
        let enough = self.next + full;
        self.compile(format.sample_rate);
        let end = self.program.as_ref().map_or(Time::ZERO, |(p, _)| p.end());
        let frames = (format.sample_rate / CHUNKS_PER_SEC).max(1) as usize;
        while self.output.as_ref().is_some_and(|o| o.buffered() < full) {
            if self.next >= enough {
                self.behind = true;
                return;
            }
            if self.next >= end {
                if let Some(o) = self.output.as_mut() {
                    o.finish();
                }
                return;
            }
            let start = self.next;
            self.mix(format, start, frames);
            if self.link.went_on(self.generation) {
                // That took too long: video is somewhere else by now.
                return;
            }
            let pushed = self
                .output
                .as_mut()
                .and_then(|o| o.push(start, &self.scratch).ok())
                .unwrap_or(0);
            if pushed == 0 {
                return;
            }
            self.next = start + span(pushed, format.sample_rate);
        }
    }

    /// Flushes to `at`, fills and plays. Whether the device is playing.
    fn start_at(&mut self, at: Time) -> bool {
        // A stream that was fine when playback paused may not start any more: the second try
        // opens another.
        let mut refused = None;
        for _ in 0..2 {
            if self.output().is_none() {
                return false;
            }
            self.seek(at);
            self.fill();
            match self.output.as_mut().map(|o| o.play()) {
                Some(Ok(())) => {
                    self.works();
                    return true;
                }
                Some(Err(e)) => refused = Some(e),
                None => {}
            }
        }
        if let Some(e) = refused {
            self.unavailable(&e);
        }
        false
    }

    fn set_playing(&mut self, playing: bool) {
        self.mode = if playing {
            Mode::Playing
        } else {
            Mode::Stopped
        };
        self.quiet_wakes = 0;
    }

    fn pause(&mut self) {
        if self.mode != Mode::Stopped
            && let Some(o) = self.output.as_mut()
        {
            let _ = o.pause();
        }
        self.set_playing(false);
        // Nothing comes up any more.
        self.mixer.jump();
    }

    /// Keeps the audio queued for the device in step with an edit made while playing. Audio
    /// the edit leaves unchanged stays queued; otherwise the queued range is mixed again and
    /// swapped in without stopping the clock, so video never waits for the device to refill.
    /// `old` is what is queued now, if that is known.
    fn follow_edit(&mut self, old: Option<&Program>) {
        let Some((format, clock)) = self.output.as_ref().map(|o| (o.format(), o.clock())) else {
            return;
        };
        let rate = format.sample_rate;
        self.compile(rate);
        // The speaker's position: the device has read at least this far, often further.
        let heard = clock.now();
        let queued = heard..self.next;
        let old = old.filter(|_| !self.stale);
        self.stale = false;
        let same = match (old, &self.program) {
            (Some(old), Some((new, _))) => old.sounds_like(new, &queued),
            _ => false,
        };
        if queued.is_empty() || same {
            return;
        }
        // From at or before the speaker, on the grid of the queued samples.
        let frames = (queued.end - queued.start)
            .to_ticks(TimeBase::new(1, i64::from(rate)), Rounding::Up)
            .max(0) as usize;
        let from = self.next - span(frames, rate);
        self.mix(format, from, frames);
        let replaced = self
            .output
            .as_mut()
            .map(|o| o.replace_queued(from, &self.scratch));
        match replaced {
            Some(Ok(consumed)) if consumed > 0 => {
                self.next = from + span(consumed, rate);
                self.stats.requeued.fetch_add(1, Ordering::Relaxed);
            }
            // No room in the queue: the device hasn't dropped what earlier edits replaced yet.
            _ => self.stale = true,
        }
    }

    /// A new start: whatever the device and the files did before is forgotten.
    fn trust_device(&mut self) {
        self.slow = None;
        self.stalls = 0;
        self.failures = 0;
        self.steady_wakes = 0;
    }

    fn update_sources(&self) {
        self.stats
            .sources
            .store(self.mixer.sources() as u64, Ordering::Relaxed);
    }

    /// A new timeline: closes the decoders it doesn't need, and brings what is queued in line.
    /// While nothing plays it is compiled only when it is about to: many edits come and go
    /// before that.
    fn set_timeline(&mut self, seq: Arc<Sequence>, resolver: Arc<dyn SourceResolver>) {
        let old = self.program.take();
        let rate = self.output.as_ref().map(|o| o.format().sample_rate);
        self.mixer.release_unused(
            &seq,
            resolver.as_ref(),
            rate.unwrap_or(AudioFormat::STEREO_48K.sample_rate),
        );
        self.update_sources();
        self.timeline = Some((seq, resolver));
        if self.mode == Mode::Playing {
            self.follow_edit(old.as_ref().map(|(p, _)| p));
        }
    }

    fn handle(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::Timeline(seq, resolver) => self.set_timeline(seq, resolver),
            AudioCmd::Clear => {
                self.pause();
                let news = self.lateness.forget();
                self.late(news);
                self.timeline = None;
                self.program = None;
                self.mixer.forget_sources();
                self.update_sources();
            }
            AudioCmd::Play(at, generation) => {
                self.generation = generation;
                self.trust_device();
                self.mixer.jump();
                let playing = self.start_at(at);
                self.set_playing(playing);
                self.link.audio_answer(generation, playing);
                if playing {
                    let news = self.lateness.started();
                    self.late(news);
                }
            }
            AudioCmd::Join(generation) => {
                self.generation = generation;
                self.trust_device();
                self.mixer.jump();
                if !self.start_joining() {
                    self.output_failed();
                }
            }
            AudioCmd::Pause => self.pause(),
            AudioCmd::Try => {
                if self.mode != Mode::Stopped {
                    // One that failed while it plays is replaced where it stopped, by the tick
                    // that follows: opened here, it would wait to be told to play.
                    if self.output.as_ref().is_some_and(|o| !o.broken()) {
                        self.works();
                    }
                    return;
                }
                let Some(o) = self.output() else {
                    return;
                };
                // One that opened may still refuse to play. Emptied, it makes no sound.
                let at = o.clock().now();
                o.flush_to(at);
                let answer = o.play();
                let _ = o.pause();
                match answer {
                    Ok(()) => self.works(),
                    Err(e) => self.unavailable(&e),
                }
            }
            AudioCmd::Shutdown => {}
            AudioCmd::Seek(at, generation) => {
                self.generation = generation;
                let playing = self.mode == Mode::Playing;
                if playing {
                    self.mixer.jump();
                    self.seek(at);
                }
                self.link.audio_answer(generation, playing);
            }
        }
    }

    /// No output plays: video goes on without sound until the next start. Says so, unless
    /// why was reported already.
    fn output_failed(&mut self) {
        if !self.unavailable {
            self.missing("the sound output opens but doesn't play".to_string());
        }
        self.give_up();
    }

    /// Video goes on without sound until the next start.
    fn give_up(&mut self) {
        self.pause();
        self.link.audio_answer(self.generation, false);
    }

    /// Starts the device on silence beside the clock video runs on. Whether it did.
    fn start_joining(&mut self) -> bool {
        let Some((format, period)) = self.output().map(|o| (o.format(), o.period())) else {
            return false;
        };
        let rate = format.sample_rate;
        let grid = TimeBase::new(1, i64::from(rate.max(1)));
        // Finds the sound to come first, however long that takes: video doesn't wait for it
        // now, but would once the device times it.
        let frames = fill_target(period).to_ticks(grid, Rounding::Up).max(1) as usize;
        self.mix(format, self.link.now(), frames);
        self.note_waits();
        // On whole samples, so later times stay simple fractions.
        let from = Time::from_ticks(self.link.now().to_ticks(grid, Rounding::Down), grid);
        self.seek(from);
        self.mode = Mode::Joining { from, wakes: 0 };
        if !self.push_silence() {
            return false;
        }
        match self.output.as_mut().map(|o| o.play()) {
            Some(Ok(())) => true,
            Some(Err(e)) => {
                self.unavailable(&e);
                false
            }
            None => false,
        }
    }

    /// Tops up what is queued with silence, for a device that is joining: one with a long way
    /// to the speaker takes a lot before its clock moves.
    fn push_silence(&mut self) -> bool {
        let Some(o) = self.output.as_mut() else {
            return false;
        };
        let format = o.format();
        let grid = TimeBase::new(1, i64::from(format.sample_rate.max(1)));
        let missing = (fill_target(o.period()) - o.buffered()).to_ticks(grid, Rounding::Up);
        let samples = missing.max(0) as usize * usize::from(format.channels);
        self.scratch.clear();
        self.scratch.resize(samples, 0.0);
        match o.push(self.next, &self.scratch) {
            Ok(pushed) => {
                self.next += span(pushed, format.sample_rate);
                true
            }
            Err(_) => false,
        }
    }

    /// Takes the clock over once the device's runs. One that doesn't start is replaced once.
    fn join(&mut self, from: Time, wakes: u32) {
        let Some(o) = self.output.as_mut() else {
            return self.pause();
        };
        // Read before the time video shows: a delay in between then moves the clock on a
        // little, never back.
        let device = o.clock().now();
        let broken = o.broken();
        if broken || wakes >= JOIN_WAKES {
            self.stalls += u32::from(!broken);
            self.failures += 1;
            let again = self.failures <= MAX_FAILURES && self.stalls <= 1;
            if !(again && self.reopen() && self.start_joining()) {
                self.output_failed();
            }
            return;
        }
        if device <= from {
            self.push_silence();
            self.mode = Mode::Joining {
                from,
                wakes: wakes + 1,
            };
            return;
        }
        let grid = TimeBase::new(1, i64::from(o.format().sample_rate.max(1)));
        let mut by = Time::ZERO;
        let joined = self.link.audio_joins(self.generation, |shown| {
            by = Time::from_ticks((shown - device).to_ticks(grid, Rounding::Up), grid);
            o.shift(by);
        });
        if !joined {
            // A stop or a seek came first; its command is on the way.
            return;
        }
        self.next += by;
        self.works();
        let news = self.lateness.started();
        self.late(news);
        self.set_playing(true);
        // The queue holds silence so far.
        self.follow_edit(Some(&Program::default()));
        self.fill();
    }

    /// The device must be replaced: opens the default one and carries on from where the sound
    /// stopped, or hands video to the monotonic clock.
    fn recover(&mut self) {
        self.failures += 1;
        self.steady_wakes = 0;
        if self.failures > MAX_FAILURES || !self.reopen() {
            return self.output_failed();
        }
        // The clock held meanwhile, unless opening took longer than video waits.
        if self.link.went_on(self.generation) {
            if !self.start_joining() {
                self.output_failed();
            }
            return;
        }
        let at = self.output.as_ref().map(|o| o.clock().now());
        if self.start_at(at.unwrap_or(self.next)) {
            self.set_playing(true);
        } else {
            self.output_failed();
        }
    }

    /// Video went on without the sound, which wasn't ready in time: joins it again.
    fn rejoin(&mut self) {
        self.failures += 1;
        self.steady_wakes = 0;
        if self.failures > MAX_FAILURES {
            match self.slow.take() {
                // The output is fine, so it isn't reported missing.
                Some(file) => {
                    let news = self.lateness.gave_up(file);
                    self.late(news);
                }
                None => self.missing("the sound output keeps stopping".to_string()),
            }
            self.give_up();
        } else if !self.start_joining() {
            self.output_failed();
        }
    }

    /// Work while playing: replace a failed device, then top up. `woke` when the thread woke
    /// by itself, not for a command.
    fn tick(&mut self, woke: bool) {
        match self.mode {
            Mode::Stopped => return,
            Mode::Joining { from, wakes } => {
                if woke {
                    self.join(from, wakes);
                }
                return;
            }
            Mode::Playing => {}
        }
        if self.output.as_ref().is_some_and(|o| o.broken()) {
            return self.recover();
        }
        // Whether that was after waiting for WAKE.
        let waited = woke && !self.behind;
        if waited {
            self.steady_wakes += 1;
            if self.steady_wakes >= STEADY_WAKES {
                self.failures = 0;
                self.slow = None;
            }
            let news = self.lateness.calm();
            self.late(news);
        }
        if waited && self.stalled() {
            if self.stalls > 1 {
                // The replacement doesn't run either.
                self.failures = MAX_FAILURES;
            }
            return self.recover();
        }
        if woke && self.stale {
            self.follow_edit(None);
        }
        self.fill();
        if self.link.went_on(self.generation) {
            self.rejoin();
        }
    }

    /// Whether the device has stopped asking for sound without reporting anything, which would
    /// hold the clock, and with it video, for ever.
    fn stalled(&mut self) -> bool {
        let periods = self.output.as_ref().map_or(0, |o| o.periods());
        if periods != self.periods {
            self.periods = periods;
            self.quiet_wakes = 0;
            self.stalls = 0;
            return false;
        }
        self.quiet_wakes += 1;
        if self.quiet_wakes < STALLED_WAKES {
            return false;
        }
        self.quiet_wakes = 0;
        self.stalls += 1;
        true
    }

    fn seek(&mut self, at: Time) {
        self.next = at;
        self.stale = false;
        self.emptied = true;
        if let Some(o) = self.output.as_mut() {
            o.flush_to(at);
        }
    }
}

/// Starts the audio thread on the default output device.
pub(crate) fn spawn(
    providers: ProviderRegistry,
    link: Arc<ClockLink>,
) -> (AudioFeed, std::thread::JoinHandle<()>) {
    let options = OutputOptions {
        // Room for what is queued, and for all of it again when an edit replaces it.
        max_buffered: Duration::from_secs(1),
        ..OutputOptions::default()
    };
    let open: OpenOutput = Box::new(move || {
        AudioOutput::open_default(options.clone()).map(|o| Box::new(o) as Box<dyn Output>)
    });
    spawn_with(providers, link, open)
}

pub(crate) fn spawn_with(
    providers: ProviderRegistry,
    link: Arc<ClockLink>,
    open: OpenOutput,
) -> (AudioFeed, std::thread::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let feeder = Feeder::new(providers, link, open);
    let stats = feeder.stats.clone();
    let handle = std::thread::Builder::new()
        .name("framecut-audio".into())
        .spawn(move || run(feeder, rx))
        .expect("spawn audio");
    (AudioFeed { tx, stats }, handle)
}

/// Tells the engine clock when the thread ends, even by a panic, so video never waits for
/// an answer that can't come.
struct Gone(Arc<ClockLink>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.audio_gone();
    }
}

/// The next command, skipping timelines and jumps that are already out of date: while a clip
/// is dragged or a gain slider moves, edits can arrive faster than they are worth compiling,
/// and while a key repeats, jumps faster than every file is found again. The clock holds at
/// the latest jump until that one is answered.
fn latest(first: AudioCmd, rx: &Receiver<AudioCmd>, held: &mut Option<AudioCmd>) -> AudioCmd {
    let mut cmd = first;
    while matches!(cmd, AudioCmd::Timeline(..) | AudioCmd::Seek(..)) {
        match rx.try_recv() {
            Ok(newer) if discriminant(&newer) == discriminant(&cmd) => cmd = newer,
            Ok(other) => {
                *held = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
    cmd
}

fn run(mut f: Feeder, rx: Receiver<AudioCmd>) {
    let _gone = Gone(f.link.clone());
    let mut held: Option<AudioCmd> = None;
    loop {
        let wake = match f.mode {
            Mode::Stopped => None,
            Mode::Joining { .. } => Some(JOIN_WAKE),
            Mode::Playing if f.behind => Some(Duration::ZERO),
            Mode::Playing => Some(WAKE),
        };
        let cmd = match (held.take(), wake) {
            (Some(c), _) => Some(c),
            (None, Some(wake)) => match rx.recv_timeout(wake) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            (None, None) => match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            },
        };
        let woke = cmd.is_none();
        if let Some(c) = cmd {
            let c = latest(c, &rx, &mut held);
            if matches!(c, AudioCmd::Shutdown) {
                f.pause();
                return;
            }
            f.handle(c);
        }
        f.tick(woke);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    use fc_core::{FrameRate, MediaId};
    use fc_power::PreviewCeiling;
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

    use super::*;
    use crate::clock::{Clock, EngineClock, Timer};
    use crate::resolve::{AudioSource, ResolvedSource};

    mod late;

    const STEREO: AudioFormat = AudioFormat::STEREO_48K;

    struct DeviceState {
        format: AudioFormat,
        /// Frames queued and not yet "played".
        queued: usize,
        pushes: Vec<(Time, usize)>,
        flushes: Vec<Time>,
        replaces: Vec<(Time, usize)>,
        playing: bool,
        finished: bool,
        broken: bool,
        reopen_works: bool,
        play_works: bool,
        reopen_format: AudioFormat,
        reopens: u32,
        /// What happens while it opens again.
        during_reopen: Option<Box<dyn FnMut() + Send>>,
        /// Calls to play that fail from now on, breaking the stream.
        refuse_plays: u32,
        /// The queue has no room for a replacement.
        full: bool,
        period: Time,
        periods: u64,
        clock: Time,
    }

    /// A fake device whose state the test can see and change.
    #[derive(Clone)]
    struct Device(Arc<Mutex<DeviceState>>);

    impl Device {
        fn new() -> Device {
            Device(Arc::new(Mutex::new(DeviceState {
                format: STEREO,
                queued: 0,
                pushes: Vec::new(),
                flushes: Vec::new(),
                replaces: Vec::new(),
                playing: false,
                finished: false,
                broken: false,
                reopen_works: true,
                play_works: true,
                reopen_format: STEREO,
                reopens: 0,
                during_reopen: None,
                refuse_plays: 0,
                full: false,
                period: Time::ZERO,
                periods: 0,
                clock: Time::ZERO,
            })))
        }
        fn st(&self) -> std::sync::MutexGuard<'_, DeviceState> {
            self.0.lock().unwrap()
        }
        /// The device plays everything queued.
        fn drain(&self) {
            let mut s = self.st();
            s.queued = 0;
            s.periods += 1;
        }
    }

    struct DeviceClock(Device);
    impl PlaybackClock for DeviceClock {
        fn now(&self) -> Time {
            self.0.st().clock
        }
        fn is_running(&self) -> bool {
            true
        }
    }

    impl Output for Device {
        fn format(&self) -> AudioFormat {
            self.st().format
        }
        fn clock(&self) -> Arc<dyn PlaybackClock> {
            Arc::new(DeviceClock(self.clone()))
        }
        fn buffered(&self) -> Time {
            let s = self.st();
            Time::from_seconds(Rational::new(s.queued as i64, s.format.sample_rate as i64))
        }
        fn push(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
            let mut s = self.st();
            let frames = samples.len() / s.format.channels as usize;
            s.queued += frames;
            s.pushes.push((start, frames));
            s.finished = false;
            Ok(frames)
        }
        fn flush_to(&mut self, at: Time) {
            let mut s = self.st();
            s.queued = 0;
            s.flushes.push(at);
            s.clock = at;
        }
        fn replace_queued(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
            let mut s = self.st();
            if s.full {
                return Ok(0);
            }
            let frames = samples.len() / s.format.channels as usize;
            s.replaces.push((start, frames));
            s.queued = frames;
            Ok(frames)
        }
        fn shift(&mut self, by: Time) {
            self.st().clock += by;
        }
        fn finish(&mut self) {
            self.st().finished = true;
        }
        fn play(&mut self) -> Result<(), AudioError> {
            let mut s = self.st();
            if s.refuse_plays > 0 {
                s.refuse_plays -= 1;
                s.broken = true;
            }
            if s.broken || !s.play_works {
                return Err(AudioError::NoDevice);
            }
            s.playing = true;
            Ok(())
        }
        fn pause(&mut self) -> Result<(), AudioError> {
            self.st().playing = false;
            Ok(())
        }
        fn broken(&self) -> bool {
            self.st().broken
        }
        fn reopen(&mut self) -> Result<AudioFormat, AudioError> {
            let during = self.st().during_reopen.take();
            if let Some(mut during) = during {
                during();
            }
            let mut s = self.st();
            s.reopens += 1;
            if !s.reopen_works {
                return Err(AudioError::NoDevice);
            }
            s.broken = false;
            s.playing = false;
            s.queued = 0;
            s.format = s.reopen_format;
            Ok(s.format)
        }
        fn period(&self) -> Time {
            self.st().period
        }
        fn periods(&self) -> u64 {
            self.st().periods
        }
        fn underruns(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    /// Every media's sound is in this file (which doesn't open: it plays silent).
    #[derive(Debug)]
    struct SoundIn(&'static str);
    impl SourceResolver for SoundIn {
        fn preview(&self, _: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            None
        }
        fn original(&self, _: MediaId) -> Option<ResolvedSource> {
            None
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            None
        }
        fn audio(&self, _: MediaId, _: bool) -> Option<AudioSource> {
            Some(AudioSource {
                path: PathBuf::from(self.0),
                version: None,
                stream: 0,
                start: Time::ZERO,
                format: Some(STEREO),
            })
        }
    }

    /// A two-second timeline with one (offline) clip on V1 and A1.
    fn timeline() -> Arc<Sequence> {
        timeline_from(Time::ZERO)
    }

    /// [`timeline`] with the clip starting `source_in` into its file.
    fn timeline_from(source_in: Time) -> Arc<Sequence> {
        timeline_of(source_in, Time::from_secs_int(2))
    }

    fn timeline_of(source_in: Time, len: Time) -> Arc<Sequence> {
        let mut p = Project::new();
        let media = p.add_media("offline.mov");
        let seq = p.add_sequence("t", FrameRate::FPS_24);
        let v = p
            .apply(
                seq,
                Edit::AddTrack {
                    kind: TrackKind::Video,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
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
        let clip = NewClip::new(media, source_in, len);
        p.apply(
            seq,
            Edit::Append {
                tracks: vec![v, a],
                clip,
            },
        )
        .unwrap();
        Arc::new(p.sequence(seq).unwrap().clone())
    }

    /// A feeder on a fake device (or none), and an engine clock linked to it.
    fn rig(device: Option<Device>) -> (Feeder, EngineClock, Arc<Mutex<u32>>, Receiver<AudioCmd>) {
        rig_with(
            device,
            ProviderRegistry::new(),
            Arc::new(ClockLink::default()),
        )
    }

    fn rig_with(
        device: Option<Device>,
        providers: ProviderRegistry,
        link: Arc<ClockLink>,
    ) -> (Feeder, EngineClock, Arc<Mutex<u32>>, Receiver<AudioCmd>) {
        let opens = Arc::new(Mutex::new(0u32));
        let counter = opens.clone();
        let open: OpenOutput = Box::new(move || {
            *counter.lock().unwrap() += 1;
            device
                .clone()
                .map(|d| Box::new(d) as Box<dyn Output>)
                .ok_or(AudioError::NoDevice)
        });
        let mut feeder = Feeder::new(providers, link.clone(), open);
        // The engine's commands go to the test, which hands them to the feeder.
        let (tx, rx) = std::sync::mpsc::channel();
        let clock = EngineClock::new(
            Some(AudioFeed {
                tx,
                stats: Default::default(),
            }),
            link,
        );
        let seq = timeline();
        clock.set_timeline(&seq, &(Arc::new(SoundIn("a")) as Arc<dyn SourceResolver>));
        feeder.handle(rx.try_recv().unwrap());
        (feeder, clock, opens, rx)
    }

    fn deliver(feeder: &mut Feeder, rx: &Receiver<AudioCmd>) {
        while let Ok(cmd) = rx.try_recv() {
            feeder.handle(cmd);
        }
    }

    fn ms(n: i64) -> Time {
        Time::from_seconds(Rational::new(n, 1000))
    }

    #[test]
    fn plays_fills_contiguous_chunks_and_finishes_at_the_end() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(ms(500));
        assert_eq!(clock.now(), ms(500), "holds until audio answers");
        deliver(&mut feeder, &rx);
        assert!(clock.audio_driven());
        {
            let s = device.st();
            assert!(s.playing);
            assert_eq!(s.flushes, vec![ms(500)]);
            // A quarter second queued, in back-to-back 20 ms chunks from the start time.
            assert!(s.queued >= 12_000, "{}", s.queued);
            let mut expect = ms(500);
            for &(start, frames) in &s.pushes {
                assert_eq!(start, expect);
                assert_eq!(frames, 960);
                expect = start + Time::from_seconds(Rational::new(frames as i64, 48_000));
            }
        }
        // The device follows its own clock now.
        device.st().clock = ms(600);
        assert_eq!(clock.now(), ms(600));

        // Topping up runs to the end of the two-second timeline, then declares the end.
        for _ in 0..200 {
            device.drain();
            feeder.tick(true);
        }
        let s = device.st();
        assert!(s.finished);
        let (last, frames) = *s.pushes.last().unwrap();
        assert!(
            last < Time::from_secs_int(2)
                && last + Time::from_seconds(Rational::new(frames as i64, 48_000))
                    >= Time::from_secs_int(2)
        );
    }

    #[test]
    fn without_a_device_video_runs_silently_and_the_next_start_retries() {
        let (mut feeder, clock, opens, rx) = rig(None);
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert!(!clock.audio_driven() && clock.is_running());
        assert_eq!(feeder.mode, Mode::Stopped);
        clock.stop();
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert_eq!(*opens.lock().unwrap(), 2, "a device may appear later");
    }

    /// What the listener heard since the last call.
    fn heard(clock: &EngineClock) -> impl FnMut() -> Vec<SoundOutput> + use<> {
        let (tx, rx) = std::sync::mpsc::channel();
        clock.on_sound(move |s| tx.send(s).unwrap());
        move || rx.try_iter().collect()
    }

    fn missing() -> SoundOutput {
        SoundOutput::Missing(AudioError::NoDevice.to_string())
    }

    #[test]
    fn a_missing_output_is_reported_and_so_is_every_try_again() {
        let (mut feeder, clock, opens, rx) = rig(None);
        let mut heard = heard(&clock);
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [missing()]);
        // Trying again says so also when it didn't help.
        clock.try_sound();
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [missing()]);
        assert_eq!(*opens.lock().unwrap(), 2);
        // With the audio thread gone, there is still an answer.
        drop(rx);
        clock.try_sound();
        assert!(matches!(&heard()[..], [SoundOutput::Missing(_)]));
    }

    #[test]
    fn a_lost_output_is_reported_until_one_works_again() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        let mut heard = heard(&clock);
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [SoundOutput::Works]);
        {
            let mut s = device.st();
            s.broken = true;
            s.reopen_works = false;
        }
        feeder.tick(true);
        assert_eq!(heard(), [missing()]);
        // Back, and asked for: it opens without playing by itself.
        device.st().reopen_works = true;
        clock.try_sound();
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [SoundOutput::Works]);
        assert!(!device.st().playing && feeder.mode == Mode::Stopped);
    }

    #[test]
    fn an_output_that_opens_but_will_not_play_is_reported() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        let mut heard = heard(&clock);
        device.st().play_works = false;
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [missing()]);
        assert!(!clock.audio_driven() && clock.is_running());
        // Still there, still refusing: trying again doesn't call that working.
        clock.try_sound();
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [missing()]);
        device.st().play_works = true;
        clock.try_sound();
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [SoundOutput::Works]);
        let s = device.st();
        assert!(!s.playing && s.queued == 0, "a try makes no sound");
    }

    #[test]
    fn trying_the_sound_as_its_output_fails_keeps_it_playing() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        let mut heard = heard(&clock);
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [SoundOutput::Works]);
        {
            let mut s = device.st();
            (s.clock, s.broken) = (ms(800), true);
        }
        clock.try_sound();
        deliver(&mut feeder, &rx);
        feeder.tick(false);
        let s = device.st();
        assert!(s.playing && !s.broken);
        assert_eq!((s.reopens, s.flushes.last()), (1, Some(&ms(800))));
        drop(s);
        assert_eq!(heard(), [SoundOutput::Works]);
        // Nothing wrong with it: it just says so.
        clock.try_sound();
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [SoundOutput::Works]);
        assert!(device.st().playing && device.st().flushes.len() == 2);
    }

    #[test]
    fn seeks_flush_and_answer() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        clock.set(ms(1500));
        assert_eq!(clock.now(), ms(1500));
        device.st().clock = ms(1); // stale position until the flush
        assert_eq!(
            clock.now(),
            ms(1500),
            "holds at the target until the audio thread flushed"
        );
        deliver(&mut feeder, &rx);
        feeder.tick(true);
        assert_eq!(device.st().flushes.last(), Some(&ms(1500)));
        assert_eq!(clock.now(), ms(1500));
        assert_eq!(
            device.st().pushes.last().map(|p| p.0 >= ms(1500)),
            Some(true)
        );
    }

    #[test]
    fn a_lost_device_is_reopened_and_playback_continues_from_the_held_time() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        {
            let mut s = device.st();
            s.clock = ms(800);
            s.broken = true;
            // The new default device runs at another rate.
            s.reopen_format = AudioFormat {
                sample_rate: 44_100,
                channels: 2,
            };
        }
        feeder.tick(true);
        let s = device.st();
        assert_eq!(s.reopens, 1);
        assert!(s.playing && !s.broken);
        assert_eq!(s.flushes.last(), Some(&ms(800)));
        assert_eq!(s.pushes.last().unwrap().1, 882, "chunks in the new format");
        drop(s);
        assert!(clock.audio_driven());
        assert_eq!(clock.now(), ms(800));
    }

    #[test]
    fn a_device_that_takes_long_to_reopen_joins_video_where_that_went() {
        let device = Device::new();
        let timer = Timer::by_hand();
        let link = Arc::new(ClockLink::by(timer.clone()));
        let providers = ProviderRegistry::new();
        let (mut feeder, clock, _, rx) = rig_with(Some(device.clone()), providers, link.clone());
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert_eq!(clock.now(), Time::ZERO);
        {
            let mut s = device.st();
            (s.clock, s.broken) = (ms(800), true);
            // Wireless headphones that take three seconds to hand over, while video looks at
            // the clock and goes on after one.
            let (link, timer) = (link.clone(), timer.clone());
            s.during_reopen = Some(Box::new(move || {
                for _ in 0..30 {
                    link.now();
                    timer.advance(Duration::from_millis(100));
                }
            }));
        }
        assert_eq!(clock.now(), ms(800));
        feeder.tick(true);
        let shown = clock.now();
        assert!(shown > ms(2000), "video went on: {shown:?}");
        {
            let s = device.st();
            let from = *s.flushes.last().unwrap();
            assert!(
                shown - from < ms(1),
                "sound from {from:?}, video at {shown:?}"
            );
            assert_eq!(s.flushes.len(), 2, "never from where video isn't any more");
        }
        device.st().clock += ms(10);
        feeder.tick(true);
        assert!(clock.audio_driven() && feeder.mode == Mode::Playing);
        assert!(clock.now() >= shown);
    }

    #[test]
    fn a_lost_device_that_cannot_be_reopened_hands_video_to_the_monotonic_clock() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        {
            let mut s = device.st();
            s.clock = ms(800);
            s.broken = true;
            s.reopen_works = false;
        }
        feeder.tick(true);
        assert!(feeder.mode == Mode::Stopped, "no more wakeups");
        assert!(!clock.audio_driven() && clock.is_running());
        let t = clock.now();
        assert!(t >= ms(800) && t < ms(1800), "{t:?}");
        // Pausing and playing again tries the device again.
        clock.stop();
        device.st().reopen_works = true;
        clock.start(clock.now());
        deliver(&mut feeder, &rx);
        assert!(clock.audio_driven() && feeder.mode == Mode::Playing);
    }

    #[test]
    fn edits_while_playing_requeue_changed_audio_without_stopping_the_clock() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        device.st().clock = ms(100);
        let resolver = feeder.timeline.clone().unwrap().1;
        let queued_to = feeder.next;
        assert!(queued_to > ms(200), "{queued_to:?}");

        // A new timeline that sounds the same over the queued range: the queue stays.
        clock.set_timeline(&timeline(), &resolver);
        deliver(&mut feeder, &rx);
        assert!(device.st().replaces.is_empty());
        assert_eq!(feeder.next, queued_to);

        // An edit under the playhead: the queued range is mixed again from the speaker's
        // position and swapped in, with no flush, so the clock never holds.
        clock.set_timeline(&timeline_from(ms(500)), &resolver);
        deliver(&mut feeder, &rx);
        {
            let s = device.st();
            assert_eq!(
                s.flushes.len(),
                1,
                "only the start flushed: {:?}",
                s.flushes
            );
            assert_eq!(s.replaces.len(), 1);
            let (start, frames) = s.replaces[0];
            assert_eq!(start, ms(100));
            assert_eq!(
                start + Time::from_seconds(Rational::new(frames as i64, 48_000)),
                queued_to
            );
        }
        assert_eq!(feeder.next, queued_to);
        assert_eq!(feeder.stats.get().requeued, 1);
        assert!(clock.audio_driven());
        device.st().clock = ms(120);
        assert_eq!(
            clock.now(),
            ms(120),
            "the device clock drives video throughout"
        );

        // A new resolver that finds the same file changes nothing.
        let same: Arc<dyn SourceResolver> = Arc::new(SoundIn("a"));
        clock.set_timeline(&timeline_from(ms(500)), &same);
        deliver(&mut feeder, &rx);
        assert_eq!(device.st().replaces.len(), 1);

        // One that finds another file (a proxy got ready): requeued.
        let other: Arc<dyn SourceResolver> = Arc::new(SoundIn("b"));
        clock.set_timeline(&timeline_from(ms(500)), &other);
        deliver(&mut feeder, &rx);
        assert_eq!(device.st().replaces.len(), 2);

        // Paused, nothing is queued for the device; the next start mixes from scratch.
        clock.stop();
        deliver(&mut feeder, &rx);
        clock.set_timeline(&timeline(), &other);
        deliver(&mut feeder, &rx);
        assert_eq!(device.st().replaces.len(), 2);
    }

    #[test]
    fn an_edit_without_room_in_the_queue_is_heard_a_little_later() {
        // Edits in quick succession: the device hasn't dropped what the last ones replaced.
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        device.st().clock = ms(100);
        let queued_to = feeder.next;
        device.st().full = true;
        clock.set_timeline(&timeline_from(ms(500)), &sources());
        deliver(&mut feeder, &rx);
        feeder.tick(false);
        assert_eq!(feeder.next, queued_to);
        // The same sound again, but not what is queued.
        clock.set_timeline(&timeline_from(ms(500)), &sources());
        deliver(&mut feeder, &rx);
        assert!(device.st().replaces.is_empty());
        {
            let mut s = device.st();
            (s.full, s.clock) = (false, ms(150));
        }
        feeder.tick(true);
        {
            let s = device.st();
            assert_eq!(queued_to, ms(260));
            assert_eq!(s.replaces, [(ms(150), 110 * 48)], "from the speaker on");
            assert_eq!(s.flushes.len(), 1, "the clock never stopped");
        }
        assert!(feeder.next >= queued_to);
        feeder.tick(true);
        assert_eq!(device.st().replaces.len(), 1, "once");
        // A seek leaves nothing to replace.
        device.st().full = true;
        clock.set_timeline(&timeline(), &sources());
        clock.set(ms(900));
        deliver(&mut feeder, &rx);
        device.st().full = false;
        feeder.tick(true);
        assert_eq!(device.st().replaces.len(), 1);
    }

    #[test]
    fn clearing_stops_and_forgets_the_timeline() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert!(device.st().playing);
        clock.stop();
        clock.clear_timeline();
        deliver(&mut feeder, &rx);
        assert!(!device.st().playing && feeder.mode == Mode::Stopped);
        assert!(feeder.timeline.is_none() && feeder.program.is_none());
        assert_eq!(feeder.stats.get().sources, 0);
        // A start without a timeline answers at once and plays silence-free: video runs on.
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert!(clock.is_running());
    }

    /// [`timeline`] without its sound.
    fn silent_timeline() -> Arc<Sequence> {
        let mut p = Project::new();
        let media = p.add_media("offline.mov");
        let seq = p.add_sequence("t", FrameRate::FPS_24);
        let track = p
            .apply(
                seq,
                Edit::AddTrack {
                    kind: TrackKind::Video,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        p.apply(
            seq,
            Edit::Append {
                tracks: vec![track],
                clip: NewClip::new(media, Time::ZERO, Time::from_secs_int(2)),
            },
        )
        .unwrap();
        Arc::new(p.sequence(seq).unwrap().clone())
    }

    fn sources() -> Arc<dyn SourceResolver> {
        Arc::new(SoundIn("a"))
    }

    /// Plays a silent timeline from `at`, then gives it sound.
    fn joining(
        device: Option<Device>,
        at: Time,
    ) -> (Feeder, EngineClock, Arc<Mutex<u32>>, Receiver<AudioCmd>) {
        let (mut feeder, clock, opens, rx) = rig(device);
        clock.set_timeline(&silent_timeline(), &sources());
        clock.start(at);
        deliver(&mut feeder, &rx);
        assert!(clock.is_running() && !clock.audio_driven());
        assert_eq!(*opens.lock().unwrap(), 0, "silence leaves the device alone");
        clock.set_timeline(&timeline(), &sources());
        deliver(&mut feeder, &rx);
        (feeder, clock, opens, rx)
    }

    #[test]
    fn the_first_sound_added_while_playing_takes_the_clock_over() {
        let device = Device::new();
        let (mut feeder, clock, _, _rx) = joining(Some(device.clone()), ms(500));
        // The device runs on silence, and video on the clock it had.
        let from = {
            let s = device.st();
            assert!(s.playing && s.queued >= 12_000);
            assert!(s.replaces.is_empty());
            s.flushes[0]
        };
        assert!(from >= ms(500) && from < ms(1500), "{from:?}");
        assert!(!clock.audio_driven());
        feeder.tick(true);
        assert!(!clock.audio_driven(), "the device's clock hasn't moved yet");

        // Its first frames are heard 30 ms after they were queued, as far as it says.
        std::thread::sleep(Duration::from_millis(30));
        device.st().clock = from + ms(10);
        let before = clock.now();
        feeder.tick(true);
        assert!(clock.audio_driven() && feeder.mode == Mode::Playing);
        let after = clock.now();
        assert!(
            after >= before && after < before + ms(500),
            "{before:?} {after:?}"
        );
        assert_eq!(
            after,
            device.st().clock,
            "the device's clock was set to video's"
        );
        // What was queued as silence is mixed again, from what is heard now.
        {
            let s = device.st();
            let (start, frames) = s.replaces[0];
            assert!(start <= after && after - start < ms(1));
            let by = after - (from + ms(10));
            assert_eq!(start + span(frames, 48_000), from + ms(250) + by);
            assert_eq!(s.flushes.len(), 1);
        }
        // From here on it is ordinary playback.
        device.st().clock += ms(100);
        assert_eq!(clock.now(), after + ms(100));
        assert_eq!(clock.stop(), after + ms(100));
    }

    #[test]
    fn a_stop_or_a_seek_wins_over_a_device_about_to_join() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = joining(Some(device.clone()), Time::ZERO);
        // The device is ready, but the user stopped first.
        let from = device.st().flushes[0];
        device.st().clock = from + ms(10);
        let stopped = clock.stop();
        feeder.tick(true);
        assert!(!clock.audio_driven() && !clock.is_running());
        deliver(&mut feeder, &rx);
        assert!(!device.st().playing && feeder.mode == Mode::Stopped);
        assert_eq!(clock.now(), stopped);

        // A seek starts the device at its target like any start.
        let device = Device::new();
        let (mut feeder, clock, _, rx) = joining(Some(device.clone()), Time::ZERO);
        clock.set(ms(1500));
        assert_eq!(clock.now(), ms(1500));
        feeder.tick(true);
        deliver(&mut feeder, &rx);
        assert!(clock.audio_driven() && feeder.mode == Mode::Playing);
        assert_eq!(device.st().flushes.last(), Some(&ms(1500)));
        assert_eq!(clock.now(), ms(1500));
    }

    #[test]
    fn a_device_that_cannot_join_leaves_the_clock_alone() {
        // None there.
        let (mut feeder, clock, opens, _rx) = joining(None, Time::ZERO);
        assert_eq!(*opens.lock().unwrap(), 1);
        assert!(clock.is_running() && !clock.audio_driven());
        assert_eq!(feeder.mode, Mode::Stopped);
        feeder.tick(true);

        // One that opens but never plays: replaced after two seconds of looking, and given up
        // when its replacement doesn't play either.
        let device = Device::new();
        let (mut feeder, clock, _, _rx) = joining(Some(device.clone()), Time::ZERO);
        let mut told = heard(&clock);
        for reopens in [0, 1] {
            for _ in 0..=JOIN_WAKES {
                assert!(device.st().playing && told().is_empty());
                assert_eq!(device.st().reopens, reopens);
                feeder.tick(true);
            }
        }
        assert!(!device.st().playing && feeder.mode == Mode::Stopped);
        assert!(clock.is_running() && !clock.audio_driven());
        assert!(matches!(&told()[..], [SoundOutput::Missing(_)]));

        // One that goes away before it joins: the next takes its place.
        let device = Device::new();
        let (mut feeder, clock, _, _rx) = joining(Some(device.clone()), Time::ZERO);
        let mut told = heard(&clock);
        device.st().broken = true;
        feeder.tick(true);
        assert!(device.st().playing && device.st().reopens == 1);
        device.st().clock += ms(10);
        feeder.tick(true);
        assert!(clock.audio_driven());
        assert_eq!(told(), [SoundOutput::Works]);
    }

    #[test]
    fn a_device_far_from_its_speaker_gets_silence_until_it_joins() {
        let device = Device::new();
        let (mut feeder, clock, _, _rx) = joining(Some(device.clone()), Time::ZERO);
        let from = device.st().flushes[0];
        // It takes everything queued before the first of it is heard.
        for _ in 0..4 {
            device.drain();
            feeder.tick(true);
            assert!(device.st().queued >= 12_000);
        }
        let mut expect = from;
        for &(start, frames) in &device.st().pushes {
            assert_eq!(start, expect);
            expect = start + span(frames, 48_000);
        }
        assert_eq!(feeder.next, from + ms(1250));
        device.st().clock = from + ms(10);
        feeder.tick(true);
        assert!(clock.audio_driven());
    }

    #[test]
    fn removing_the_last_sound_while_playing_hands_the_clock_back() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        device.st().clock = ms(700);
        clock.set_timeline(&silent_timeline(), &sources());
        assert!(!clock.audio_driven() && clock.is_running());
        let t = clock.now();
        assert!(t >= ms(700) && t < ms(1700), "{t:?}");
        deliver(&mut feeder, &rx);
        assert!(!device.st().playing && feeder.mode == Mode::Stopped);
        std::thread::sleep(Duration::from_millis(5));
        assert!(clock.now() > t);
        // Undone: it joins again.
        clock.set_timeline(&timeline(), &sources());
        deliver(&mut feeder, &rx);
        assert!(matches!(feeder.mode, Mode::Joining { .. }));
        assert!(device.st().playing);
    }

    #[test]
    fn a_device_that_stops_asking_for_sound_is_replaced_then_given_up() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        // Runs for a while. Commands in between don't count as time passing.
        for _ in 0..50 {
            device.drain();
            feeder.tick(true);
            feeder.tick(false);
        }
        assert_eq!(device.st().reopens, 0);
        // Then it falls silent without a word (its position at 900 ms).
        device.st().clock = ms(900);
        for _ in 0..STALLED_WAKES {
            assert_eq!(device.st().reopens, 0);
            feeder.tick(true);
        }
        assert_eq!(device.st().reopens, 1);
        assert_eq!(device.st().flushes.last(), Some(&ms(900)));
        assert!(clock.audio_driven() && device.st().playing);
        // The new stream works: all is forgotten.
        device.drain();
        feeder.tick(true);
        for _ in 0..STALLED_WAKES {
            feeder.tick(true);
        }
        assert_eq!(device.st().reopens, 2);
        // This one never runs: video goes on without sound, and the user hears why.
        let mut heard = heard(&clock);
        for _ in 0..STALLED_WAKES {
            assert!(clock.audio_driven() && heard().is_empty());
            feeder.tick(true);
        }
        assert!(matches!(&heard()[..], [SoundOutput::Missing(_)]));
        assert_eq!(device.st().reopens, 2);
        assert!(!clock.audio_driven() && clock.is_running());
        assert!(clock.now() >= ms(900) && feeder.mode == Mode::Stopped);
    }

    #[test]
    fn a_device_that_fails_again_and_again_is_given_up() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        // Every new stream opens and fails at once.
        for n in 1..=MAX_FAILURES {
            device.st().broken = true;
            feeder.tick(true);
            assert_eq!(device.st().reopens, n);
            assert!(clock.audio_driven());
        }
        device.st().broken = true;
        feeder.tick(true);
        assert_eq!(device.st().reopens, MAX_FAILURES, "enough");
        assert!(!clock.audio_driven() && !device.st().playing);
        // The next start tries again, and failures far apart don't add up.
        clock.stop();
        clock.start(ms(100));
        deliver(&mut feeder, &rx);
        assert!(clock.audio_driven());
        for _ in 0..3 * MAX_FAILURES {
            device.st().broken = true;
            for _ in 0..=STEADY_WAKES {
                device.drain();
                feeder.next = Time::ZERO;
                feeder.tick(true);
            }
            assert!(clock.audio_driven());
        }
    }

    #[test]
    fn a_stream_that_does_not_start_is_opened_again() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        device.st().refuse_plays = 1;
        clock.start(ms(500));
        deliver(&mut feeder, &rx);
        assert!(clock.audio_driven());
        assert_eq!(device.st().reopens, 1);
        assert_eq!(device.st().flushes.last(), Some(&ms(500)));
        assert!(feeder.next > ms(500), "filled again");
        clock.stop();
        device.st().refuse_plays = 9;
        clock.start(ms(700));
        deliver(&mut feeder, &rx);
        assert!(!clock.audio_driven(), "video goes on without it");
        assert_eq!(device.st().reopens, 2);
    }

    #[test]
    fn a_device_that_takes_a_lot_at_once_gets_more() {
        let device = Device::new();
        device.st().period = ms(400);
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert_eq!(feeder.next, ms(900), "two periods and a wake's worth");
        assert_eq!(fill_target(ms(10)), ms(250));
    }

    #[test]
    fn only_the_last_of_several_waiting_edits_or_jumps_counts() {
        let (tx, rx) = std::sync::mpsc::channel();
        let seqs: Vec<_> = (0..4).map(|i| timeline_from(ms(i * 100))).collect();
        for seq in &seqs[1..] {
            tx.send(AudioCmd::Timeline(seq.clone(), sources())).unwrap();
        }
        tx.send(AudioCmd::Pause).unwrap();
        tx.send(AudioCmd::Timeline(seqs[0].clone(), sources()))
            .unwrap();
        let mut held = None;
        let first = AudioCmd::Timeline(seqs[0].clone(), sources());
        let AudioCmd::Timeline(seq, _) = latest(first, &rx, &mut held) else {
            panic!("expected a timeline")
        };
        assert!(Arc::ptr_eq(&seq, &seqs[3]));
        // Commands never change places.
        assert!(matches!(held, Some(AudioCmd::Pause)));
        assert!(matches!(rx.try_recv(), Ok(AudioCmd::Timeline(..))));

        for n in 2..=4 {
            tx.send(AudioCmd::Seek(ms(n * 100), n as u64)).unwrap();
        }
        tx.send(AudioCmd::Timeline(seqs[0].clone(), sources()))
            .unwrap();
        tx.send(AudioCmd::Seek(ms(900), 5)).unwrap();
        let mut held = None;
        let last = latest(AudioCmd::Seek(ms(100), 1), &rx, &mut held);
        assert!(matches!(last, AudioCmd::Seek(at, 4) if at == ms(400)));
        assert!(matches!(held, Some(AudioCmd::Timeline(..))));
        assert!(matches!(rx.try_recv(), Ok(AudioCmd::Seek(_, 5))));
    }

    /// A device that runs by itself: its clock follows real time while it has sound.
    #[derive(Debug)]
    struct Live {
        base: Time,
        /// Frames taken before `since`, and queued then.
        played: i64,
        queued: i64,
        since: Option<Instant>,
        lost: bool,
        periods: u64,
        /// Times it ran out of sound before more came.
        dry: u64,
    }

    impl Live {
        /// Frames heard by now (from 20 ms after the start, as if behind some latency).
        fn heard(&self) -> i64 {
            let run = self.since.map_or(0, |s| {
                (s.elapsed().as_micros() as i64 - 20_000).max(0) * 48 / 1000
            });
            self.played + run.min(self.queued)
        }
        fn settle(&mut self) {
            let heard = self.heard();
            self.queued -= heard - self.played;
            self.played = heard;
        }
        fn now(&self) -> Time {
            self.base + Time::from_ticks(self.heard(), TimeBase::new(1, 48_000))
        }
    }

    #[derive(Clone)]
    struct LiveDevice(Arc<Mutex<Live>>);

    impl LiveDevice {
        fn new() -> LiveDevice {
            LiveDevice(Arc::new(Mutex::new(Live {
                base: Time::ZERO,
                played: 0,
                queued: 0,
                since: None,
                lost: false,
                periods: 0,
                dry: 0,
            })))
        }
        fn st(&self) -> std::sync::MutexGuard<'_, Live> {
            self.0.lock().unwrap()
        }
    }

    impl PlaybackClock for LiveDevice {
        fn now(&self) -> Time {
            self.st().now()
        }
        fn is_running(&self) -> bool {
            true
        }
    }

    impl Output for LiveDevice {
        fn format(&self) -> AudioFormat {
            STEREO
        }
        fn clock(&self) -> Arc<dyn PlaybackClock> {
            Arc::new(self.clone())
        }
        fn buffered(&self) -> Time {
            let s = self.st();
            span((s.queued - (s.heard() - s.played)) as usize, 48_000)
        }
        fn push(&mut self, _: Time, samples: &[f32]) -> Result<usize, AudioError> {
            let mut s = self.st();
            s.settle();
            s.dry += u64::from(s.queued == 0 && s.since.is_some());
            s.queued += samples.len() as i64 / 2;
            // Running on from here: no second start.
            if s.since.is_some() {
                s.since = Instant::now().checked_sub(Duration::from_millis(20));
            }
            Ok(samples.len() / 2)
        }
        fn flush_to(&mut self, at: Time) {
            let mut s = self.st();
            (s.base, s.played, s.queued) = (at, 0, 0);
            s.since = s.since.map(|_| Instant::now());
        }
        fn replace_queued(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
            let mut s = self.st();
            s.settle();
            let from = (start - s.base).to_ticks(TimeBase::new(1, 48_000), Rounding::Nearest);
            s.queued = (from + samples.len() as i64 / 2 - s.played).max(0);
            if s.since.is_some() {
                s.since = Instant::now().checked_sub(Duration::from_millis(20));
            }
            Ok(samples.len() / 2)
        }
        fn shift(&mut self, by: Time) {
            self.st().base += by;
        }
        fn finish(&mut self) {}
        fn play(&mut self) -> Result<(), AudioError> {
            let mut s = self.st();
            if s.lost {
                return Err(AudioError::NoDevice);
            }
            s.since = Some(Instant::now());
            Ok(())
        }
        fn pause(&mut self) -> Result<(), AudioError> {
            let mut s = self.st();
            s.settle();
            s.since = None;
            Ok(())
        }
        fn broken(&self) -> bool {
            self.st().lost
        }
        fn reopen(&mut self) -> Result<AudioFormat, AudioError> {
            let mut s = self.st();
            let at = s.now();
            (s.base, s.played, s.queued) = (at, 0, 0);
            (s.since, s.lost) = (None, false);
            Ok(STEREO)
        }
        fn period(&self) -> Time {
            Time::ZERO
        }
        fn periods(&self) -> u64 {
            let mut s = self.st();
            s.periods += 1;
            s.periods
        }
        fn underruns(&self) -> (u64, u64) {
            (self.st().dry, 0)
        }
    }

    /// The real thread on `device`, and the engine clock it answers.
    fn live(
        device: &LiveDevice,
        providers: ProviderRegistry,
    ) -> (EngineClock, std::thread::JoinHandle<()>) {
        let link = Arc::new(ClockLink::default());
        let opened = device.clone();
        let open: OpenOutput = Box::new(move || Ok(Box::new(opened.clone()) as Box<dyn Output>));
        let (feed, thread) = spawn_with(providers, link.clone(), open);
        (EngineClock::new(Some(feed), link), thread)
    }

    #[test]
    fn the_clock_never_steps_back_whatever_happens_to_the_sound() {
        // The real threads on a device that runs by itself: sound comes and goes with edits,
        // the device is lost and found, playback seeks and pauses, all at odd moments.
        let device = LiveDevice::new();
        let (clock, thread) = live(&device, ProviderRegistry::new());
        let (sound, silence) = (timeline(), silent_timeline());
        let mut last = Time::ZERO;
        let mut both = [false, false];
        let mut watch = |clock: &EngineClock, wall: Duration| {
            let (started, from) = (Instant::now(), last);
            while started.elapsed() < wall {
                let t = clock.now();
                assert!(t >= last, "stepped back from {last:?} to {t:?}");
                last = t;
                both[usize::from(clock.audio_driven())] = true;
                std::thread::sleep(Duration::from_micros(200));
            }
            last - from
        };
        clock.set_timeline(&silence, &sources());
        clock.start(Time::ZERO);
        // Edits: silent, sound, silent, and quickly back and forth.
        let mut shown = Time::ZERO;
        for (i, wait) in [30, 90, 40, 5, 2, 70, 11, 90].into_iter().enumerate() {
            let seq = if i % 2 == 0 { &silence } else { &sound };
            clock.set_timeline(seq, &sources());
            shown += watch(&clock, Duration::from_millis(wait));
        }
        // Handing the clock over costs video next to nothing: it kept up with the wall.
        assert!(shown > ms(280), "{shown:?} shown of 338 ms");
        assert!(clock.audio_driven());
        // The device goes away while it drives, and comes back.
        device.st().lost = true;
        let went_on = watch(&clock, Duration::from_millis(250));
        assert!(went_on > ms(100), "{went_on:?} shown of 250 ms");
        assert!(clock.audio_driven() && !device.st().lost);
        let at = clock.stop();
        assert_eq!(clock.now(), at);
        clock.start(at);
        assert!(watch(&clock, Duration::from_millis(60)) > Time::ZERO);
        assert_eq!(both, [true, true], "both clocks had their turn");
        // Seeks go where they should, back too.
        assert!(clock.now() > ms(380));
        clock.set(ms(200));
        let t = clock.now();
        // The device may be playing from there already.
        assert!(t >= ms(200) && t < ms(500), "{t:?}");
        last = t;
        clock.shutdown();
        thread.join().unwrap();
        // The thread is gone: video goes on.
        let t = clock.now();
        assert!(t >= last);
        std::thread::sleep(Duration::from_millis(5));
        assert!(clock.now() > t);
    }

    /// A drive with sound on it that can fall asleep: nothing is read until it wakes up.
    #[derive(Clone, Default)]
    struct Drive {
        asleep: Arc<(Mutex<bool>, std::sync::Condvar)>,
        /// What happens with every block read.
        on_read: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    impl std::fmt::Debug for Drive {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Drive")
        }
    }

    impl Drive {
        fn sleep(&self, asleep: bool) {
            *self.asleep.0.lock().unwrap() = asleep;
            self.asleep.1.notify_all();
        }
        fn wait(&self) {
            let (asleep, changed) = &*self.asleep;
            drop(changed.wait_while(asleep.lock().unwrap(), |a| *a).unwrap());
        }
    }

    #[derive(Debug)]
    struct DriveFile(Drive, i64);

    impl fc_media::AudioSession for DriveFile {
        fn format(&self) -> AudioFormat {
            STEREO
        }
        fn seek(&mut self, time: Time) -> Result<(), fc_media::MediaError> {
            self.0.wait();
            self.1 = time.to_ticks(TimeBase::new(1, 48_000), Rounding::Down);
            Ok(())
        }
        fn next_block(&mut self) -> Result<Option<fc_media::AudioBlock>, fc_media::MediaError> {
            self.0.wait();
            if let Some(happens) = &self.0.on_read {
                happens();
            }
            let start = Time::from_ticks(self.1, TimeBase::new(1, 48_000));
            self.1 += 960;
            Ok(Some(fc_media::AudioBlock {
                stream: 0,
                start,
                format: STEREO,
                samples: vec![0.1; 1920].into(),
            }))
        }
    }

    impl fc_media::MediaProvider for Drive {
        fn name(&self) -> &'static str {
            "drive"
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(
            &self,
            _: &std::path::Path,
        ) -> Result<fc_media::SourceDescription, fc_media::MediaError> {
            Err(fc_media::MediaError::Unsupported("no probing".into()))
        }
        fn open_video(
            &self,
            _: &std::path::Path,
            _: u32,
            _: &fc_media::DecodePreferences,
        ) -> Result<Box<dyn fc_media::VideoSession>, fc_media::MediaError> {
            Err(fc_media::MediaError::Unsupported("no video".into()))
        }
        fn open_audio(
            &self,
            _: &std::path::Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn fc_media::AudioSession>, fc_media::MediaError> {
            self.wait();
            Ok(Box::new(DriveFile(self.clone(), 0)))
        }
    }

    #[test]
    fn a_drive_that_falls_asleep_stops_video_only_briefly_and_its_sound_returns() {
        let device = LiveDevice::new();
        let drive = Drive::default();
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(drive.clone()));
        let (clock, thread) = live(&device, providers);
        // Looks at the clock as video does, until `done`, and never sees it step back.
        let mut last = Time::ZERO;
        let mut watch = |done: &dyn Fn(Time) -> bool| {
            let started = Instant::now();
            loop {
                let t = clock.now();
                assert!(t >= last, "stepped back from {last:?} to {t:?}");
                last = t;
                if done(t) {
                    return (t, started.elapsed());
                }
                assert!(started.elapsed() < Duration::from_secs(20), "at {t:?}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        clock.set_timeline(
            &timeline_of(Time::ZERO, Time::from_secs_int(600)),
            &sources(),
        );
        clock.start(Time::ZERO);
        watch(&|t| t >= ms(300));
        assert!(clock.audio_driven());
        drive.sleep(true);
        // What is queued plays out, the clock stands still a second, and video goes on.
        let (at, waited) = watch(&|_| !clock.audio_driven());
        assert!(at < ms(5_000), "{at:?}");
        assert!(waited >= Duration::from_millis(900), "{waited:?}");
        watch(&|t| t >= at + ms(300));
        assert!(!clock.audio_driven());
        drive.sleep(false);
        let (joined, _) = watch(&|_| clock.audio_driven());
        assert!(joined >= at + ms(300));
        // In step with the sound again, and on.
        watch(&|t| t >= joined + ms(400));
        assert!(clock.audio_driven());
        assert!(device.st().queued > 0);
        clock.stop();
        clock.shutdown();
        thread.join().unwrap();
    }

    #[test]
    fn a_first_sound_that_is_slow_to_come_never_stops_video() {
        let device = LiveDevice::new();
        let drive = Drive::default();
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(drive.clone()));
        let (clock, thread) = live(&device, providers);
        clock.set_timeline(&silent_timeline(), &sources());
        clock.start(Time::ZERO);
        drive.sleep(true);
        clock.set_timeline(
            &timeline_of(Time::ZERO, Time::from_secs_int(600)),
            &sources(),
        );
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(400) {
            assert!(!clock.audio_driven(), "the sound isn't there yet");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(clock.now() >= ms(400));
        drive.sleep(false);
        while !clock.audio_driven() {
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(1));
        }
        clock.stop();
        clock.shutdown();
        thread.join().unwrap();
    }
}
