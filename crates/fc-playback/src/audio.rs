//! The audio feed thread: mixes the timeline's audible clips into the output device and
//! provides the clock video is presented against.
//!
//! The thread owns the [`AudioOutput`]. While playing it keeps about a quarter second
//! buffered, waking roughly every 100 ms to top it up. While paused it blocks on its command
//! channel and the device stream is paused, so nothing runs. The device opens only when a
//! timeline with sound plays for the first time.
//!
//! The thread answers every start and seek through the [`ClockLink`], so the engine never
//! waits for it. If the device fails while playing (unplugged, or the default device
//! changed), the thread reopens the default device and carries on from where the sound
//! stopped; if no device works, video continues on the monotonic clock. A failed device is
//! tried again at the next start.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_audio::{AudioError, AudioOutput, OutputOptions, PlaybackClock};
use fc_core::{Rational, Time};
use fc_media::{AudioFormat, ProviderRegistry};
use fc_timeline::Sequence;

use crate::clock::ClockLink;
use crate::resolve::SourceResolver;
use crate::sound::SoundOutput;

pub(crate) enum AudioCmd {
    Timeline(Arc<Sequence>, Arc<dyn SourceResolver>),
    /// No timeline (a project closed): stop and close every decoder.
    Clear,
    /// Starts playing at a time, for the engine clock's generation.
    Play(Time, u64),
    Pause,
    /// Jumps while playing, for the engine clock's generation.
    Seek(Time, u64),
    /// Opens an output if none works, for the user who asked to try again.
    Try,
    Shutdown,
}

/// Audio kept ahead of the device (a quarter second) and the chunk mixed per step.
fn fill_target() -> Rational {
    Rational::new(1, 4)
}
const CHUNK_MS: i64 = 20;
/// How often the thread tops up the device while playing.
const WAKE: Duration = Duration::from_millis(100);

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
    /// Device periods played silent because a flush, play or pause held the output's lock
    /// just then (not underruns).
    #[serde(default)]
    pub contended_periods: u64,
}

/// The engine's handle on the audio thread.
#[derive(Debug)]
pub(crate) struct AudioFeed {
    pub tx: Sender<AudioCmd>,
    pub stats: Arc<Mutex<AudioStats>>,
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
    fn finish(&mut self);
    fn play(&mut self) -> Result<(), AudioError>;
    fn pause(&mut self) -> Result<(), AudioError>;
    /// The stream failed or lost its device and must be reopened.
    fn broken(&self) -> bool;
    /// Opens the default device again, paused and empty, with the clock held where it was.
    fn reopen(&mut self) -> Result<AudioFormat, AudioError>;
    /// Underrun events and padded frames.
    fn underruns(&self) -> (u64, u64);
    /// Periods played silent because the lock was held (see [`fc_audio::Underruns`]).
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

struct Feeder {
    open: OpenOutput,
    output: Option<Box<dyn Output>>,
    /// The device would not open or reopen; logged once until it works again.
    unavailable: bool,
    seq: Option<Arc<Sequence>>,
    resolver: Option<Arc<dyn SourceResolver>>,
    mixer: crate::mixdown::TimelineAudio,
    next: Time,
    playing: bool,
    /// The engine clock generation of the last start or seek, for reporting a lost device.
    generation: u64,
    link: Arc<ClockLink>,
    scratch: Vec<f32>,
    stats: Arc<Mutex<AudioStats>>,
}

impl Feeder {
    fn new(providers: ProviderRegistry, link: Arc<ClockLink>, open: OpenOutput) -> Feeder {
        Feeder {
            open,
            output: None,
            unavailable: false,
            seq: None,
            resolver: None,
            mixer: crate::mixdown::TimelineAudio::new(providers, false),
            next: Time::ZERO,
            playing: false,
            generation: 0,
            link,
            scratch: Vec::new(),
            stats: Default::default(),
        }
    }

    fn unavailable(&mut self, e: &AudioError) {
        if !self.unavailable {
            log::warn!("no audio output ({e}); playing silently");
        }
        self.unavailable = true;
        self.link.sound.found(SoundOutput::Missing(e.to_string()));
    }

    /// The output opened, or plays.
    fn works(&mut self) {
        self.unavailable = false;
        self.link.sound.found(SoundOutput::Works);
    }

    /// The working output: opened on first use, reopened if its stream broke. `None` when no
    /// device works right now.
    fn output(&mut self) -> Option<&mut Box<dyn Output>> {
        if let Some(o) = self.output.as_mut()
            && o.broken()
        {
            let before = o.format();
            match o.reopen() {
                Ok(format) => {
                    // Decoders produce the old format; open new ones.
                    if format != before {
                        self.mixer.forget_sources();
                    }
                    self.unavailable = false;
                }
                Err(e) => {
                    self.unavailable(&e);
                    return None;
                }
            }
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

    /// Mixes `[start, start + len)` of the timeline into `self.scratch`.
    fn mix_chunk(&mut self, format: AudioFormat, start: Time, len: Time) {
        let (Some(seq), Some(resolver)) = (self.seq.clone(), self.resolver.clone()) else {
            let frames = (len.seconds() * Rational::from_int(format.sample_rate as i64))
                .round()
                .max(0) as usize;
            self.scratch.clear();
            self.scratch.resize(frames * format.channels as usize, 0.0);
            return;
        };
        self.mixer.render(
            &seq,
            resolver.as_ref(),
            format,
            start,
            len,
            &mut self.scratch,
        );
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        s.chunks += 1;
        s.seeks = self.mixer.seeks;
        s.decode_errors = self.mixer.decode_errors;
        s.sources = self.mixer.sources() as u64;
        if let Some(o) = self.output.as_ref() {
            (s.underrun_events, s.underrun_frames) = o.underruns();
            s.contended_periods = o.contended();
        }
    }

    fn fill(&mut self) {
        let Some(format) = self.output.as_ref().map(|o| o.format()) else {
            return;
        };
        let chunk = Time::from_seconds(Rational::new(CHUNK_MS, 1000));
        let end = self.seq.as_ref().map_or(Time::ZERO, |s| s.duration());
        while self
            .output
            .as_ref()
            .is_some_and(|o| o.buffered().seconds() < fill_target())
        {
            if self.next >= end {
                if let Some(o) = self.output.as_mut() {
                    o.finish();
                }
                return;
            }
            let start = self.next;
            self.mix_chunk(format, start, chunk);
            let samples = std::mem::take(&mut self.scratch);
            let pushed = self
                .output
                .as_mut()
                .and_then(|o| o.push(start, &samples).ok())
                .unwrap_or(0);
            self.scratch = samples;
            if pushed == 0 {
                return;
            }
            self.next =
                start + Time::from_seconds(Rational::new(pushed as i64, format.sample_rate as i64));
        }
    }

    /// Flushes to `at`, fills and plays. Whether the device is playing.
    fn start_at(&mut self, at: Time) -> bool {
        if self.output().is_none() {
            return false;
        }
        self.seek(at);
        self.fill();
        match self.output.as_mut().map(|o| o.play()) {
            Some(Ok(())) => {
                self.works();
                true
            }
            Some(Err(e)) => {
                self.unavailable(&e);
                false
            }
            None => false,
        }
    }

    /// Keeps the audio queued for the device in step with an edit made while playing. Audio
    /// the edit leaves unchanged stays queued; otherwise the queued range is mixed again and
    /// swapped in without stopping the clock, so video never waits for the device to refill.
    /// `old` is the timeline before the edit, when it used the same sources.
    fn follow_edit(&mut self, old: Option<&Sequence>) {
        let (Some(o), Some(seq)) = (self.output.as_ref(), self.seq.clone()) else {
            return;
        };
        // The speaker's position: the device has read at least this far, often further.
        let heard = o.clock().now();
        if heard >= self.next
            || old.is_some_and(|old| crate::mixdown::same_audio(old, &seq, heard..self.next))
        {
            return;
        }
        let format = o.format();
        let rate = i64::from(format.sample_rate);
        // From at or before the speaker, on the grid of the queued samples.
        let frames = ((self.next - heard).seconds() * Rational::from_int(rate)).ceil();
        let from = self.next - Time::from_seconds(Rational::new(frames, rate));
        let to = self.next;
        self.mix_chunk(format, from, to - from);
        let samples = std::mem::take(&mut self.scratch);
        let replaced = self
            .output
            .as_mut()
            .map(|o| o.replace_queued(from, &samples));
        self.scratch = samples;
        match replaced {
            Some(Ok(consumed)) if consumed > 0 => {
                self.next = from + Time::from_seconds(Rational::new(consumed as i64, rate));
                self.stats
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .requeued += 1;
            }
            // No room in the queue (or a partial frame): start over from the speaker.
            _ => self.seek(heard),
        }
    }

    fn update_sources(&self) {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).sources = self.mixer.sources() as u64;
    }

    fn handle(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::Timeline(seq, resolver) => {
                let same_sources = self
                    .resolver
                    .as_ref()
                    .is_some_and(|r| Arc::ptr_eq(r, &resolver));
                let old = self.seq.replace(Arc::clone(&seq));
                self.resolver = Some(Arc::clone(&resolver));
                self.mixer.release_unused(&seq, resolver.as_ref());
                self.update_sources();
                if self.playing {
                    self.follow_edit(old.as_deref().filter(|_| same_sources));
                }
            }
            AudioCmd::Clear => {
                if self.playing
                    && let Some(o) = self.output.as_mut()
                {
                    let _ = o.pause();
                }
                self.playing = false;
                self.seq = None;
                self.resolver = None;
                self.mixer.forget_sources();
                self.update_sources();
            }
            AudioCmd::Play(at, generation) => {
                self.generation = generation;
                self.playing = self.start_at(at);
                self.link.audio_answer(generation, self.playing);
            }
            AudioCmd::Pause => {
                if let Some(o) = self.output.as_mut() {
                    let _ = o.pause();
                }
                self.playing = false;
            }
            AudioCmd::Try => {
                let asks = !self.playing;
                let Some(o) = self.output() else {
                    return;
                };
                let mut answer = Ok(());
                if asks {
                    // One that opened may still refuse to play. Emptied, it makes no sound.
                    let at = o.clock().now();
                    o.flush_to(at);
                    answer = o.play();
                    let _ = o.pause();
                }
                match answer {
                    Ok(()) => self.works(),
                    Err(e) => self.unavailable(&e),
                }
            }
            AudioCmd::Shutdown => {}
            AudioCmd::Seek(at, generation) => {
                self.generation = generation;
                if self.playing {
                    self.seek(at);
                }
                self.link.audio_answer(generation, self.playing);
            }
        }
    }

    /// Periodic work while playing: replace a failed device, then top up.
    fn tick(&mut self) {
        if !self.playing {
            return;
        }
        if self.output.as_ref().is_some_and(|o| o.broken()) {
            // The clock holds where the sound stopped; continue from there on the new device.
            let at = self.output.as_ref().map_or(self.next, |o| o.clock().now());
            self.playing = self.start_at(at);
            if !self.playing {
                self.link.audio_answer(self.generation, false);
            }
            return;
        }
        self.fill();
    }

    fn seek(&mut self, at: Time) {
        self.next = at;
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
    let open: OpenOutput = Box::new(|| {
        AudioOutput::open_default(OutputOptions::default()).map(|o| Box::new(o) as Box<dyn Output>)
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

fn run(mut f: Feeder, rx: Receiver<AudioCmd>) {
    let _gone = Gone(f.link.clone());
    loop {
        let cmd = if f.playing {
            // Top up roughly every 100 ms while playing.
            match rx.recv_timeout(WAKE) {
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
        f.tick();
    }
}

#[cfg(test)]
mod tests {
    use fc_audio::PlaybackClock;
    use fc_core::{FrameRate, MediaId};
    use fc_power::PreviewCeiling;
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

    use super::*;
    use crate::clock::{Clock, EngineClock};
    use crate::resolve::ResolvedSource;

    const STEREO: AudioFormat = AudioFormat::STEREO_48K;

    #[derive(Debug)]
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
                clock: Time::ZERO,
            })))
        }
        fn st(&self) -> std::sync::MutexGuard<'_, DeviceState> {
            self.0.lock().unwrap()
        }
        /// The device plays everything queued.
        fn drain(&self) {
            self.st().queued = 0;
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
            let frames = samples.len() / s.format.channels as usize;
            s.replaces.push((start, frames));
            s.queued = frames;
            Ok(frames)
        }
        fn finish(&mut self) {
            self.st().finished = true;
        }
        fn play(&mut self) -> Result<(), AudioError> {
            let mut s = self.st();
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
        fn underruns(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    #[derive(Debug)]
    struct NoSources;
    impl SourceResolver for NoSources {
        fn preview(&self, _: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            None
        }
        fn original(&self, _: MediaId) -> Option<ResolvedSource> {
            None
        }
    }

    /// A two-second timeline with one (offline) clip on V1 and A1.
    fn timeline() -> Arc<Sequence> {
        timeline_from(Time::ZERO)
    }

    /// [`timeline`] with the clip starting `source_in` into its file.
    fn timeline_from(source_in: Time) -> Arc<Sequence> {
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
        let clip = NewClip::new(media, source_in, Time::from_secs_int(2));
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
        let link = Arc::new(ClockLink::default());
        let opens = Arc::new(Mutex::new(0u32));
        let counter = opens.clone();
        let open: OpenOutput = Box::new(move || {
            *counter.lock().unwrap() += 1;
            device
                .clone()
                .map(|d| Box::new(d) as Box<dyn Output>)
                .ok_or(AudioError::NoDevice)
        });
        let mut feeder = Feeder::new(ProviderRegistry::new(), link.clone(), open);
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
        clock.set_timeline(&seq, &(Arc::new(NoSources) as Arc<dyn SourceResolver>));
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
            feeder.tick();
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
        assert!(!feeder.playing);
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
        feeder.tick();
        assert_eq!(heard(), [missing()]);
        // Back, and asked for: it opens without playing by itself.
        device.st().reopen_works = true;
        clock.try_sound();
        deliver(&mut feeder, &rx);
        assert_eq!(heard(), [SoundOutput::Works]);
        assert!(!device.st().playing && !feeder.playing);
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
        feeder.tick();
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
        feeder.tick();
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
        feeder.tick();
        assert!(!feeder.playing, "no more wakeups");
        assert!(!clock.audio_driven() && clock.is_running());
        let t = clock.now();
        assert!(t >= ms(800) && t < ms(1800), "{t:?}");
        // Pausing and playing again tries the device again.
        clock.stop();
        device.st().reopen_works = true;
        clock.start(clock.now());
        deliver(&mut feeder, &rx);
        assert!(clock.audio_driven() && feeder.playing);
    }

    #[test]
    fn edits_while_playing_requeue_changed_audio_without_stopping_the_clock() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        device.st().clock = ms(100);
        let resolver = feeder.resolver.clone().unwrap();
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
        assert_eq!(feeder.stats.lock().unwrap().requeued, 1);
        assert!(clock.audio_driven());
        device.st().clock = ms(120);
        assert_eq!(
            clock.now(),
            ms(120),
            "the device clock drives video throughout"
        );

        // With other sources (a new resolver) nothing can be assumed: requeued too.
        let other: Arc<dyn SourceResolver> = Arc::new(NoSources);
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
    fn clearing_stops_and_forgets_the_timeline() {
        let device = Device::new();
        let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert!(device.st().playing);
        clock.stop();
        clock.clear_timeline();
        deliver(&mut feeder, &rx);
        assert!(!device.st().playing && !feeder.playing);
        assert!(feeder.seq.is_none() && feeder.resolver.is_none());
        assert_eq!(feeder.stats.lock().unwrap().sources, 0);
        // A start without a timeline answers at once and plays silence-free: video runs on.
        clock.start(Time::ZERO);
        deliver(&mut feeder, &rx);
        assert!(clock.is_running());
    }
}
