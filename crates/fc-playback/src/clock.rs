//! Playback clocks. The engine presents video against one of these; with sound, the audio
//! output's clock drives playback, and silent playback uses [`MonotonicClock`].

use std::fmt::Debug;
use std::sync::Mutex;
use std::time::Instant;

use fc_core::{Rational, Time};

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

#[derive(Debug)]
struct State {
    base: Time,
    started: Option<Instant>,
}

/// A clock driven by the OS monotonic timer.
#[derive(Debug)]
pub struct MonotonicClock {
    state: Mutex<State>,
}

impl Default for MonotonicClock {
    fn default() -> Self {
        MonotonicClock { state: Mutex::new(State { base: Time::ZERO, started: None }) }
    }
}

fn elapsed(since: Instant) -> Time {
    let ns = since.elapsed().as_nanos().min(i64::MAX as u128) as i64;
    Time::from_seconds(Rational::new(ns, 1_000_000_000))
}

impl MonotonicClock {
    pub fn new() -> MonotonicClock {
        MonotonicClock::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Time {
        let s = self.lock();
        match s.started {
            Some(t) => s.base + elapsed(t),
            None => s.base,
        }
    }

    fn start(&self, at: Time) {
        let mut s = self.lock();
        s.base = at;
        s.started = Some(Instant::now());
    }

    fn stop(&self) -> Time {
        let mut s = self.lock();
        if let Some(t) = s.started.take() {
            s.base += elapsed(t);
        }
        s.base
    }

    fn set(&self, at: Time) {
        let mut s = self.lock();
        s.base = at;
        if s.started.is_some() {
            s.started = Some(Instant::now());
        }
    }

    fn is_running(&self) -> bool {
        self.lock().started.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_stops_and_jumps() {
        let c = MonotonicClock::new();
        assert_eq!(c.now(), Time::ZERO);
        c.start(Time::from_secs_int(5));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let t = c.now();
        assert!(t > Time::from_secs_int(5) && t < Time::from_seconds(Rational::new(52, 10)), "{t:?}");
        let stopped = c.stop();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(c.now(), stopped);
        c.set(Time::from_secs_int(1));
        assert_eq!(c.now(), Time::from_secs_int(1));
        assert!(!c.is_running());
    }
}

/// The engine's clock: the audio device's clock while a timeline with sound plays and a
/// device is open, the monotonic clock otherwise (silent timelines leave the device off).
#[derive(Debug)]
pub(crate) struct EngineClock {
    mono: MonotonicClock,
    audio: Option<crate::audio::AudioFeed>,
    use_audio: std::sync::atomic::AtomicBool,
    has_audio: std::sync::atomic::AtomicBool,
}

impl EngineClock {
    pub fn new(audio: Option<crate::audio::AudioFeed>) -> EngineClock {
        EngineClock {
            mono: MonotonicClock::new(),
            audio,
            use_audio: Default::default(),
            has_audio: Default::default(),
        }
    }

    pub fn set_timeline(
        &self,
        seq: &std::sync::Arc<fc_timeline::Sequence>,
        resolver: &std::sync::Arc<dyn crate::SourceResolver>,
    ) {
        use std::sync::atomic::Ordering;
        let sound = !seq.audible(Time::ZERO..seq.duration()).is_empty();
        self.has_audio.store(sound, Ordering::SeqCst);
        if let Some(a) = &self.audio {
            let _ = a.tx.send(crate::audio::AudioCmd::Timeline(seq.clone(), resolver.clone()));
        }
    }

    /// Stops the audio thread.
    pub fn shutdown(&self) {
        if let Some(a) = &self.audio {
            let _ = a.tx.send(crate::audio::AudioCmd::Shutdown);
        }
    }

    /// Whether video is currently timed by the audio device.
    pub fn audio_driven(&self) -> bool {
        self.use_audio.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn send(&self, cmd: crate::audio::AudioCmd) {
        if let Some(a) = &self.audio {
            let _ = a.tx.send(cmd);
        }
    }
}

impl Clock for EngineClock {
    fn now(&self) -> Time {
        use fc_audio::PlaybackClock;
        if self.audio_driven()
            && let Some(c) = self.audio.as_ref().and_then(|a| a.clock.get())
        {
            return c.now();
        }
        self.mono.now()
    }

    fn start(&self, at: Time) {
        use std::sync::atomic::Ordering;
        self.mono.start(at);
        self.use_audio.store(false, Ordering::SeqCst);
        if self.has_audio.load(Ordering::SeqCst)
            && let Some(a) = &self.audio
        {
            let (ack, answer) = std::sync::mpsc::channel();
            if a.tx.send(crate::audio::AudioCmd::Play(at, ack)).is_ok()
                && answer.recv_timeout(std::time::Duration::from_secs(2)) == Ok(true)
            {
                self.use_audio.store(true, Ordering::SeqCst);
            }
        }
    }

    fn stop(&self) -> Time {
        let t = self.now();
        self.send(crate::audio::AudioCmd::Pause);
        self.use_audio.store(false, std::sync::atomic::Ordering::SeqCst);
        self.mono.stop();
        self.mono.set(t);
        t
    }

    fn set(&self, at: Time) {
        self.mono.set(at);
        if self.audio_driven() {
            self.send(crate::audio::AudioCmd::Seek(at));
        }
    }

    fn is_running(&self) -> bool {
        self.mono.is_running()
    }
}

impl EngineClock {
    pub fn audio_stats(&self) -> Option<crate::audio::AudioStats> {
        self.audio.as_ref().map(|a| *a.stats.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
