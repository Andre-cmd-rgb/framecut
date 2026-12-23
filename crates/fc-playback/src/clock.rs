//! Playback clocks. The engine presents video against one of these; with sound, the audio
//! output's clock drives playback, and silent playback uses [`MonotonicClock`].

use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use fc_audio::PlaybackClock;
use fc_core::{Rational, Time};

use crate::audio::{AudioCmd, AudioFeed, AudioStats};
use crate::late_sound::LateSound;
use crate::sound::{SoundOutput, SoundReport};

/// Timeline time as the viewer should show it right now.
pub trait Clock: Send + Sync + Debug {
    fn now(&self) -> Time;
    /// Starts running from `at`.
    fn start(&self, at: Time);
    /// Freezes and returns the time it stopped at.
    fn stop(&self) -> Time;
    /// Jumps to `at`, keeping the running state.
    fn set(&self, at: Time);
    fn is_running(&self) -> bool;
}

/// What the engine goes by for the time that passes: the OS monotonic timer. The engine's tests
/// can move it by hand instead, so that what they see doesn't depend on how fast the machine
/// is.
#[derive(Debug, Clone, Default)]
pub(crate) struct Timer {
    #[cfg(test)]
    by_hand: Option<Arc<(Mutex<Instant>, std::sync::Condvar)>>,
}

impl Timer {
    pub fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(t) = &self.by_hand {
            return *t.0.lock().unwrap();
        }
        Instant::now()
    }

    /// Sleeps for `d` (moved by hand: at most, or until it is moved).
    pub fn sleep(&self, d: Duration) {
        #[cfg(test)]
        if let Some(t) = &self.by_hand {
            drop(t.1.wait_timeout(t.0.lock().unwrap(), d));
            return;
        }
        std::thread::sleep(d);
    }
}

#[cfg(test)]
impl Timer {
    /// A timer that stands still until [`Timer::advance`].
    pub fn by_hand() -> Timer {
        Timer {
            by_hand: Some(Arc::new((Mutex::new(Instant::now()), Default::default()))),
        }
    }

    pub fn advance(&self, d: Duration) {
        let t = self.by_hand.as_ref().expect("a timer moved by hand");
        *t.0.lock().unwrap() += d;
        t.1.notify_all();
    }
}

/// A monotonic clock's state: where it was set, and since when it runs.
#[derive(Debug, Clone)]
struct Mono {
    timer: Timer,
    base: Time,
    started: Option<Instant>,
}

impl Default for Mono {
    fn default() -> Self {
        Mono::by(Timer::default())
    }
}

impl Mono {
    fn by(timer: Timer) -> Mono {
        Mono {
            timer,
            base: Time::ZERO,
            started: None,
        }
    }

    fn elapsed(&self, since: Instant) -> Time {
        let elapsed = self.timer.now().saturating_duration_since(since);
        let ns = elapsed.as_nanos().min(i64::MAX as u128) as i64;
        Time::from_seconds(Rational::new(ns, 1_000_000_000))
    }

    fn now(&self) -> Time {
        match self.started {
            Some(t) => self.base + self.elapsed(t),
            None => self.base,
        }
    }

    fn start(&mut self, at: Time) {
        self.base = at;
        self.started = Some(self.timer.now());
    }

    /// Stops and holds at `at`.
    fn hold(&mut self, at: Time) {
        self.base = at;
        self.started = None;
    }

    fn stop(&mut self) -> Time {
        if let Some(t) = self.started.take() {
            self.base += self.elapsed(t);
        }
        self.base
    }

    fn set(&mut self, at: Time) {
        self.base = at;
        if self.started.is_some() {
            self.started = Some(self.timer.now());
        }
    }
}

/// A clock driven by the OS monotonic timer.
#[derive(Debug, Default)]
pub struct MonotonicClock {
    state: Mutex<Mono>,
}

impl MonotonicClock {
    pub fn new() -> MonotonicClock {
        MonotonicClock::default()
    }

    fn lock(&self) -> MutexGuard<'_, Mono> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Time {
        self.lock().now()
    }

    fn start(&self, at: Time) {
        self.lock().start(at);
    }

    fn stop(&self) -> Time {
        self.lock().stop()
    }

    fn set(&self, at: Time) {
        self.lock().set(at);
    }

    fn is_running(&self) -> bool {
        self.lock().started.is_some()
    }
}

/// How long the audio clock may stand still, once it ran, before video goes on without it.
/// It stands still while the sound isn't ready (a file on a drive that is asleep or no longer
/// answers) and when the device stops asking for it.
const PATIENCE: Duration = Duration::from_secs(1);
/// The same for a start or a seek, until sound is first heard. Longer: the device may have to
/// open and every file has to be found, and playback should begin with its sound.
const START_PATIENCE: Duration = Duration::from_secs(5);

/// Which clock times video. Shared by the engine (through [`EngineClock`]) and the audio
/// thread, which answers the engine's starts and seeks and reports a device it lost.
///
/// While the audio device times video, the monotonic clock holds still. The monotonic clock
/// takes over from the audio clock's position when audio can't play (no device, or the
/// device failed and could not be reopened), when the audio clock stands still for too long
/// ([`ClockLink::now`]) and when an edit removes the timeline's last sound; the audio device
/// takes over when an edit gives a silent timeline its first sound, and again after it stood
/// still, once its clock runs and has been set to the time shown. Video never jumps, and
/// waits for sound only so long.
#[derive(Default)]
pub(crate) struct ClockLink {
    state: Mutex<LinkState>,
    /// The device's clock, set once a device has opened. It survives reopens.
    audio_clock: OnceLock<Arc<dyn PlaybackClock>>,
    /// Hears whether the audio thread found a working output.
    pub sound: SoundReport<SoundOutput>,
    /// Hears about files that aren't read in time for their sound.
    pub late: SoundReport<LateSound>,
}

#[derive(Debug, Default)]
struct LinkState {
    mono: Mono,
    /// Bumped by every engine start, stop and seek. The audio thread's answers carry the
    /// generation they answer; older ones are ignored.
    generation: u64,
    /// The audio device times video (the engine is playing a timeline with sound).
    audio: bool,
    /// Audio was asked to start or jump to this time and hasn't confirmed yet: the clock
    /// holds here meanwhile.
    pending: Option<Time>,
    /// The audio thread is starting the device to take over from the running monotonic
    /// clock.
    joining: bool,
    /// Where the audio clock was last seen.
    seen: Option<Seen>,
}

/// Where the audio clock stood when it was last looked at, and since when.
#[derive(Debug, Clone, Copy)]
struct Seen {
    generation: u64,
    at: Time,
    since: Instant,
    /// It has moved since the start or seek.
    ran: bool,
}

impl LinkState {
    /// Whether the audio clock, now at `t`, has stood there for longer than video waits.
    fn stands_still(&mut self, t: Time) -> bool {
        let before = self.seen.filter(|s| s.generation == self.generation);
        let now = self.mono.timer.now();
        match before {
            Some(s) if s.at == t => {
                now.saturating_duration_since(s.since)
                    >= if s.ran { PATIENCE } else { START_PATIENCE }
            }
            _ => {
                self.seen = Some(Seen {
                    generation: self.generation,
                    at: t,
                    since: now,
                    ran: before.is_some(),
                });
                false
            }
        }
    }
}

impl Debug for ClockLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClockLink")
            .field("state", &*self.lock())
            .field("device", &self.audio_clock.get().is_some())
            .finish()
    }
}

impl ClockLink {
    /// A link whose monotonic clock goes by `timer`.
    pub fn by(timer: Timer) -> ClockLink {
        ClockLink {
            state: Mutex::new(LinkState {
                mono: Mono::by(timer),
                ..LinkState::default()
            }),
            ..ClockLink::default()
        }
    }

    fn lock(&self) -> MutexGuard<'_, LinkState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records the device's clock. Only the first one is kept: reopening keeps the handle.
    pub fn set_audio_clock(&self, clock: Arc<dyn PlaybackClock>) {
        let _ = self.audio_clock.set(clock);
    }

    fn now_locked(&self, st: &LinkState) -> Time {
        if st.audio {
            if let Some(t) = st.pending {
                return t;
            }
            if let Some(c) = self.audio_clock.get() {
                return c.now();
            }
        }
        st.mono.now()
    }

    /// The time to show now. When the audio clock has stood still for too long, the monotonic
    /// clock carries on from there, and the audio thread is to join it once the sound is
    /// ready ([`ClockLink::went_on`]). Noticed here, as whoever waits for the clock keeps
    /// looking at it, while the audio thread may be stuck reading a file.
    pub fn now(&self) -> Time {
        let mut st = self.lock();
        let t = self.now_locked(&st);
        if st.audio && st.stands_still(t) {
            st.seen = None;
            st.audio = false;
            st.pending = None;
            st.joining = true;
            st.mono.start(t);
        }
        t
    }

    /// Whether video went on without the sound of the start or seek `generation`, so the
    /// device has to join the running clock again.
    pub fn went_on(&self, generation: u64) -> bool {
        let st = self.lock();
        st.joining && st.generation == generation
    }

    /// The audio device runs beside the monotonic clock, as [`AudioCmd::Join`] or
    /// [`ClockLink::went_on`] asked for in `generation`, and now takes over. `align` gets the
    /// time shown and must set the audio clock to it (or just past it). Not done, and `false`,
    /// if the engine stopped or jumped meanwhile.
    pub fn audio_joins(&self, generation: u64, align: impl FnOnce(Time)) -> bool {
        let mut st = self.lock();
        if !st.joining || st.generation != generation {
            return false;
        }
        let shown = self.now_locked(&st);
        align(shown);
        st.joining = false;
        st.audio = true;
        st.pending = None;
        st.mono.hold(shown);
        true
    }

    /// The audio thread's answer to the engine's start or seek `generation`: audio plays
    /// from there (`playing`), or it can't play, and video carries on with the monotonic
    /// clock from where it is. Answers to older generations are ignored; every newer start
    /// or seek gets its own answer.
    pub fn audio_answer(&self, generation: u64, playing: bool) {
        let mut st = self.lock();
        if st.generation != generation {
            return;
        }
        if !playing {
            st.joining = false;
        }
        if !st.audio {
            return;
        }
        if playing {
            st.pending = None;
        } else {
            let t = self.now_locked(&st);
            st.audio = false;
            st.pending = None;
            // `audio` is only set while the engine plays.
            st.mono.start(t);
        }
    }

    /// The audio thread stopped (shutdown or a panic): never wait for it again.
    pub fn audio_gone(&self) {
        if std::thread::panicking() {
            self.sound
                .found(SoundOutput::Missing("an internal error".to_string()));
        }
        let generation = self.lock().generation;
        self.audio_answer(generation, false);
    }
}

/// The engine's clock: the audio device's clock while a timeline with sound plays and a
/// device works, the monotonic clock otherwise (silent timelines leave the device off).
///
/// Nothing here blocks: starting and seeking audio are requests the audio thread answers
/// through the [`ClockLink`], and the clock holds at the requested time until it does.
#[derive(Debug)]
pub(crate) struct EngineClock {
    link: Arc<ClockLink>,
    audio: Option<AudioFeed>,
    has_audio: AtomicBool,
}

impl EngineClock {
    pub fn new(audio: Option<AudioFeed>, link: Arc<ClockLink>) -> EngineClock {
        EngineClock {
            link,
            audio,
            has_audio: AtomicBool::new(false),
        }
    }

    pub fn set_timeline(
        &self,
        seq: &std::sync::Arc<fc_timeline::Sequence>,
        resolver: &std::sync::Arc<dyn crate::SourceResolver>,
    ) {
        let sound = seq.has_sound();
        let mut st = self.link.lock();
        let had_sound = self.has_audio.swap(sound, Ordering::SeqCst);
        self.send(AudioCmd::Timeline(seq.clone(), resolver.clone()));
        if sound && !had_sound && !st.audio && st.mono.started.is_some() {
            // The first sound, while playing: the device starts beside the clock and takes
            // over when it runs.
            st.generation += 1;
            st.joining = self.send(AudioCmd::Join(st.generation));
        } else if !sound && (st.audio || st.joining) {
            // The last sound is gone: the device stops, and the clock runs on from here.
            let t = self.link.now_locked(&st);
            st.generation += 1;
            self.send(AudioCmd::Pause);
            st.audio = false;
            st.pending = None;
            st.joining = false;
            st.mono.start(t);
        }
    }

    /// No timeline any more: the audio thread stops and closes its decoders.
    pub fn clear_timeline(&self) {
        self.has_audio.store(false, Ordering::SeqCst);
        if let Some(a) = &self.audio {
            let _ = a.tx.send(AudioCmd::Clear);
        }
    }

    /// Stops the audio thread.
    pub fn shutdown(&self) {
        if let Some(a) = &self.audio {
            let _ = a.tx.send(AudioCmd::Shutdown);
        }
    }

    /// How soon whoever waits for the clock must look at it again, for it to notice that the
    /// audio clock stands still ([`ClockLink::now`]). `None` while sound has no part in it.
    pub fn look_within(&self) -> Option<Duration> {
        let st = self.link.lock();
        (st.audio || st.joining).then_some(PATIENCE)
    }

    /// Whether video is currently timed by the audio device.
    pub fn audio_driven(&self) -> bool {
        self.link.lock().audio
    }

    fn send(&self, cmd: AudioCmd) -> bool {
        self.audio.as_ref().is_some_and(|a| a.tx.send(cmd).is_ok())
    }

    /// Hears about every try to open a sound output, from the audio thread.
    pub fn on_sound(&self, listener: impl Fn(SoundOutput) + Send + Sync + 'static) {
        self.link.sound.listen(listener);
    }

    /// Hears from the audio thread when files aren't read in time for their sound.
    pub fn on_late_sound(&self, listener: impl Fn(LateSound) + Send + Sync + 'static) {
        self.link.late.listen(listener);
    }

    /// Asks the audio thread to open a sound output now; its listener hears the answer.
    pub fn try_sound(&self) {
        if self.audio.is_some() && !self.send(AudioCmd::Try) {
            self.link.sound.found(SoundOutput::Missing(
                "sound stopped after an internal error".to_string(),
            ));
        }
    }

    pub fn audio_stats(&self) -> Option<AudioStats> {
        self.audio.as_ref().map(|a| a.stats.get())
    }
}

impl Clock for EngineClock {
    fn now(&self) -> Time {
        self.link.now()
    }

    fn start(&self, at: Time) {
        let mut st = self.link.lock();
        st.generation += 1;
        st.mono.hold(at);
        st.pending = None;
        st.joining = false;
        st.audio =
            self.has_audio.load(Ordering::SeqCst) && self.send(AudioCmd::Play(at, st.generation));
        if st.audio {
            // Hold at `at` until the audio thread answers.
            st.pending = Some(at);
        } else {
            st.mono.start(at);
        }
    }

    fn stop(&self) -> Time {
        let mut st = self.link.lock();
        let t = self.link.now_locked(&st);
        st.generation += 1;
        if st.audio || st.joining {
            self.send(AudioCmd::Pause);
        }
        st.audio = false;
        st.pending = None;
        st.joining = false;
        st.mono.hold(t);
        t
    }

    fn set(&self, at: Time) {
        let mut st = self.link.lock();
        st.generation += 1;
        st.mono.set(at);
        let cmd = if st.audio {
            AudioCmd::Seek(at, st.generation)
        } else if st.joining {
            // The device was about to take over: start it there instead.
            AudioCmd::Play(at, st.generation)
        } else {
            return;
        };
        st.joining = false;
        st.audio = self.send(cmd);
        if st.audio {
            st.pending = Some(at);
            st.mono.hold(at);
        } else {
            // The audio thread is gone: carry on silently.
            st.pending = None;
            st.mono.start(at);
        }
    }

    fn is_running(&self) -> bool {
        let st = self.link.lock();
        st.audio || st.mono.started.is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Receiver;
    use std::time::Duration;

    use super::*;

    #[test]
    fn runs_stops_and_jumps() {
        let c = MonotonicClock::new();
        assert_eq!(c.now(), Time::ZERO);
        c.start(Time::from_secs_int(5));
        std::thread::sleep(Duration::from_millis(20));
        let t = c.now();
        assert!(
            t > Time::from_secs_int(5) && t < Time::from_seconds(Rational::new(52, 10)),
            "{t:?}"
        );
        let stopped = c.stop();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(c.now(), stopped);
        c.set(Time::from_secs_int(1));
        assert_eq!(c.now(), Time::from_secs_int(1));
        assert!(!c.is_running());
    }

    /// An audio clock the test sets by hand.
    #[derive(Debug, Default)]
    struct HandClock(Mutex<Time>);

    impl PlaybackClock for HandClock {
        fn now(&self) -> Time {
            *self.0.lock().unwrap()
        }
        fn is_running(&self) -> bool {
            true
        }
    }

    fn secs(n: i64) -> Time {
        Time::from_secs_int(n)
    }

    /// An engine clock whose audio thread is the test: commands arrive on the receiver.
    fn rig() -> (
        EngineClock,
        Arc<ClockLink>,
        Receiver<AudioCmd>,
        Arc<HandClock>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let link = Arc::new(ClockLink::default());
        let hand = Arc::new(HandClock::default());
        link.set_audio_clock(hand.clone());
        let feed = AudioFeed {
            tx,
            stats: Default::default(),
        };
        let clock = EngineClock::new(Some(feed), link.clone());
        clock.has_audio.store(true, Ordering::SeqCst);
        (clock, link, rx, hand)
    }

    fn play_generation(rx: &Receiver<AudioCmd>) -> (Time, u64) {
        match rx.try_recv() {
            Ok(AudioCmd::Play(at, g)) => (at, g),
            Ok(_) => panic!("expected Play"),
            Err(e) => panic!("expected Play: {e}"),
        }
    }

    #[test]
    fn holds_until_audio_answers_then_follows_the_device() {
        let (clock, link, rx, hand) = rig();
        clock.start(secs(3));
        let (at, generation) = play_generation(&rx);
        assert_eq!(at, secs(3));
        // The device is still opening: hold.
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(clock.now(), secs(3));
        assert!(clock.is_running() && clock.audio_driven());
        *hand.0.lock().unwrap() = secs(3);
        link.audio_answer(generation, true);
        *hand.0.lock().unwrap() = secs(4);
        assert_eq!(clock.now(), secs(4));

        // A seek holds at the target until the audio thread has flushed to it.
        clock.set(secs(10));
        let Ok(AudioCmd::Seek(to, seek_generation)) = rx.try_recv() else {
            panic!("expected Seek")
        };
        assert_eq!(to, secs(10));
        assert_eq!(clock.now(), secs(10));
        link.audio_answer(generation, true); // stale: still holding
        assert_eq!(clock.now(), secs(10));
        link.audio_answer(seek_generation, true);
        *hand.0.lock().unwrap() = secs(11);
        assert_eq!(clock.now(), secs(11));

        // Stopping freezes at the audio position and pauses the device.
        assert_eq!(clock.stop(), secs(11));
        assert!(matches!(rx.try_recv(), Ok(AudioCmd::Pause)));
        *hand.0.lock().unwrap() = secs(12);
        assert_eq!(clock.now(), secs(11));
        assert!(!clock.is_running() && !clock.audio_driven());
    }

    #[test]
    fn falls_back_to_the_monotonic_clock_when_audio_cannot_play() {
        let (clock, link, rx, _hand) = rig();
        clock.start(secs(2));
        let (_, generation) = play_generation(&rx);
        link.audio_answer(generation, false);
        assert!(!clock.audio_driven() && clock.is_running());
        std::thread::sleep(Duration::from_millis(20));
        let t = clock.now();
        assert!(t > secs(2) && t < secs(3), "{t:?}");
        // Silent from here: seeks don't go to the audio thread.
        clock.set(secs(5));
        assert!(rx.try_recv().is_err());
        assert!(clock.now() >= secs(5));
    }

    #[test]
    fn a_lost_device_hands_over_at_the_audio_position() {
        let (clock, link, rx, hand) = rig();
        clock.start(Time::ZERO);
        let (_, generation) = play_generation(&rx);
        link.audio_answer(generation, true);
        *hand.0.lock().unwrap() = secs(7);
        // The device died and stays frozen; the audio thread could not reopen it.
        link.audio_answer(generation, false);
        let t = clock.now();
        assert!(t >= secs(7) && t < secs(8), "{t:?}");
        std::thread::sleep(Duration::from_millis(20));
        assert!(clock.now() > t, "the monotonic clock runs on");
    }

    #[test]
    fn video_waits_for_a_clock_that_stands_still_only_so_long() {
        let (clock, link, rx, hand) = rig();
        let ago = |d: Duration| {
            let mut st = link.lock();
            let seen = st.seen.as_mut().expect("the audio clock was looked at");
            seen.since = seen.since.checked_sub(d).unwrap();
        };
        let almost = |d: Duration| d - Duration::from_millis(500);
        clock.start(secs(2));
        let (_, generation) = play_generation(&rx);
        // The start waits longer: before the audio thread answers and after.
        assert_eq!(clock.now(), secs(2));
        ago(PATIENCE);
        assert_eq!(clock.now(), secs(2));
        *hand.0.lock().unwrap() = secs(2);
        link.audio_answer(generation, true);
        assert_eq!(clock.now(), secs(2));
        ago(almost(START_PATIENCE - PATIENCE));
        assert_eq!(clock.now(), secs(2));
        assert!(clock.audio_driven() && !link.went_on(generation));
        // It runs, then stands still at 3 s: video goes on from there.
        for t in [secs(2) + Time::from_seconds(Rational::new(1, 2)), secs(3)] {
            *hand.0.lock().unwrap() = t;
            assert_eq!(clock.now(), t);
        }
        ago(almost(PATIENCE));
        assert_eq!(clock.now(), secs(3));
        assert!(clock.audio_driven());
        ago(PATIENCE);
        assert_eq!(clock.now(), secs(3));
        assert!(!clock.audio_driven() && clock.is_running());
        assert!(link.went_on(generation) && !link.went_on(generation - 1));
        std::thread::sleep(Duration::from_millis(5));
        let t = clock.now();
        assert!(t > secs(3) && t < secs(4), "{t:?}");
        // The audio thread's late answer to the start changes nothing; joining does.
        link.audio_answer(generation, true);
        assert!(!clock.audio_driven());
        assert!(link.audio_joins(generation, |shown| *hand.0.lock().unwrap() = shown));
        assert!(clock.audio_driven() && clock.now() >= t);

        // A seek that isn't answered.
        clock.set(secs(20));
        assert_eq!(clock.now(), secs(20));
        ago(PATIENCE);
        assert_eq!(clock.now(), secs(20));
        assert!(clock.audio_driven());
        ago(START_PATIENCE);
        clock.now();
        assert!(!clock.audio_driven() && clock.now() >= secs(20));
        // The next seek asks for the sound again, and so does the next start; a stop doesn't.
        while rx.try_recv().is_ok() {}
        clock.set(secs(30));
        assert_eq!(play_generation(&rx).0, secs(30));
        clock.stop();
        let latest = link.lock().generation;
        assert!(!link.went_on(latest));
    }

    #[test]
    fn answers_from_an_earlier_start_are_ignored() {
        let (clock, link, rx, _hand) = rig();
        clock.start(secs(1));
        let (_, first) = play_generation(&rx);
        clock.stop();
        clock.start(secs(4));
        assert!(matches!(rx.try_recv(), Ok(AudioCmd::Pause)));
        let (_, second) = play_generation(&rx);
        link.audio_answer(first, false);
        assert!(
            clock.audio_driven(),
            "a failure of an earlier start must not switch clocks"
        );
        assert_eq!(clock.now(), secs(4));
        link.audio_answer(second, true);
        assert!(clock.audio_driven());
    }

    #[test]
    fn silent_timelines_and_a_dead_audio_thread_use_the_monotonic_clock() {
        let (clock, link, rx, _hand) = rig();
        clock.has_audio.store(false, Ordering::SeqCst);
        clock.start(secs(1));
        assert!(
            rx.try_recv().is_err(),
            "a silent timeline leaves the device alone"
        );
        assert!(!clock.audio_driven() && clock.is_running());
        clock.stop();

        clock.has_audio.store(true, Ordering::SeqCst);
        clock.start(secs(1));
        let _ = play_generation(&rx);
        link.audio_gone();
        assert!(!clock.audio_driven() && clock.is_running());
        drop(rx);
        clock.stop();
        clock.start(secs(2));
        assert!(!clock.audio_driven() && clock.is_running());
    }
}
