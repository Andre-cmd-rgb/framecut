//! Playback clocks.
//!
//! Both clocks share one core: a line `position(t) = anchor_pos + (t - anchor_ns) * rate`,
//! clamped to `[lo, hi]`, counted in ticks of `1 / ticks_per_sec` seconds after `base`. A
//! writer publishes a whole new line under a seqlock. Readers never block or allocate: they
//! retry only if they raced a writer, which holds the sequence odd for a few stores.
//!
//! The clamp keeps the clock monotonic. A writer sets `lo` to the position readers could
//! already see, so a new anchor that lands slightly behind the old one holds the clock still
//! for a moment instead of stepping it back. `hi` is the end of the audio actually handed to
//! the device, so the audio clock never runs ahead of real samples.
//!
//! After an underrun the device played `hold_pad` ticks of silence while the timeline held
//! at `hold_pos`. Before that silence the speaker followed the same line shifted by
//! `hold_pad`, so the position is `max(line, min(line + hold_pad, hold_pos))`: the old line
//! up to the hold, the hold, then the new line. Once the new line passes `hold_pos` this is
//! just the line, so the pair can stay published until the next underrun replaces it.
//!
//! Every control write (play, pause, seek, a new stream) starts a new *generation*. The audio
//! callback tags its writes with the generation it last saw and the core drops them when
//! that is no longer current, so a period that raced a seek or a pause can never move the
//! clock back to old audio. Control writes never wait for the callback.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering, fence};
use std::time::Instant;

use fc_core::{Rational, Time};

/// Clock ticks per audio sample frame. At 48 kHz one tick is about 81 ns, far below what
/// video presentation needs, while times stay small exact fractions.
pub(crate) const SUBFRAMES: i64 = 256;

/// The tick rate of the [`MonotonicClock`]: the same grid as a 48 kHz audio clock.
const MONOTONIC_TICKS_PER_SEC: i64 = 48_000 * SUBFRAMES;

const NANOS_PER_SEC: i128 = 1_000_000_000;

/// The clock the player presents video against.
///
/// `now` is the timeline time being heard (or, for a silent clock, shown) at this instant. It
/// never decreases while the clock runs, except when the owner seeks.
pub trait PlaybackClock: Send + Sync {
    /// The current timeline time. Frozen while paused.
    fn now(&self) -> Time;
    /// Whether the clock is playing. An audio clock that has run out of samples still
    /// reports `true`; it holds its position until more audio is audible.
    fn is_running(&self) -> bool;
}

#[derive(Debug)]
enum TimeSource {
    /// Monotonic nanoseconds since this instant.
    Real(Instant),
    /// Nanoseconds set by tests.
    #[cfg(test)]
    Manual(AtomicU64),
}

/// One published clock state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) base_num: i64,
    pub(crate) base_den: i64,
    pub(crate) ticks_per_sec: i64,
    /// The monotonic time, in nanoseconds, at which `anchor_pos` is (or was) current.
    pub(crate) anchor_ns: u64,
    pub(crate) anchor_pos: i64,
    /// Where the timeline held during the last underrun, and for how long (see module docs).
    pub(crate) hold_pos: i64,
    pub(crate) hold_pad: i64,
    pub(crate) lo: i64,
    pub(crate) hi: i64,
    pub(crate) running: bool,
}

impl Line {
    /// A line held at `pos` ticks after `base`.
    pub(crate) fn held(
        base: Time,
        ticks_per_sec: i64,
        pos: i64,
        now_ns: u64,
        running: bool,
    ) -> Line {
        let base = base.seconds();
        Line {
            base_num: base.num(),
            base_den: base.den(),
            ticks_per_sec,
            anchor_ns: now_ns,
            anchor_pos: pos,
            hold_pos: pos,
            hold_pad: 0,
            lo: pos,
            hi: pos,
            running,
        }
    }

    /// This line, held at `pos` from `now_ns` on.
    pub(crate) fn hold(self, pos: i64, now_ns: u64, running: bool) -> Line {
        Line {
            anchor_ns: now_ns,
            anchor_pos: pos,
            hold_pos: pos,
            hold_pad: 0,
            lo: pos,
            hi: pos,
            running,
            ..self
        }
    }

    /// Position in ticks at monotonic time `ns`.
    pub(crate) fn position_at(&self, ns: u64) -> i64 {
        let dt = i128::from(ns) - i128::from(self.anchor_ns);
        let line = i128::from(self.anchor_pos)
            + (dt * i128::from(self.ticks_per_sec)).div_euclid(NANOS_PER_SEC);
        let before_hold = (line + i128::from(self.hold_pad)).min(i128::from(self.hold_pos));
        // `lo <= hi` always, and both fit in i64.
        line.max(before_hold)
            .clamp(i128::from(self.lo), i128::from(self.hi)) as i64
    }

    pub(crate) fn base(&self) -> Time {
        Time::from_seconds(Rational::try_new(self.base_num, self.base_den).unwrap_or_default())
    }

    /// The timeline time `pos` ticks after the base, exactly.
    pub(crate) fn time_of(&self, pos: i64) -> Time {
        let base = self.base().seconds();
        let exact = Rational::try_new(pos, self.ticks_per_sec).and_then(|o| base.checked_add(o));
        if let Ok(t) = exact {
            return Time::from_seconds(t);
        }
        // Only an unusual base (a huge denominator) gets here: fall back to whole frames.
        let frames = pos.div_euclid(SUBFRAMES);
        let rate = (self.ticks_per_sec / SUBFRAMES).max(1);
        Rational::try_new(frames, rate)
            .and_then(|o| base.checked_add(o))
            .map(Time::from_seconds)
            .unwrap_or(Time::from_seconds(base))
    }
}

/// The shared state behind both clocks.
#[derive(Debug)]
pub(crate) struct ClockCore {
    source: TimeSource,
    /// Writer lock. Control threads wait for it; the audio callback only tries it.
    writer: AtomicBool,
    /// The current generation: incremented by every control write, under the writer lock.
    generation: AtomicU64,
    /// Seqlock sequence: odd while a writer is storing a new line.
    seq: AtomicU64,
    base_num: AtomicI64,
    base_den: AtomicI64,
    ticks_per_sec: AtomicI64,
    anchor_ns: AtomicU64,
    anchor_pos: AtomicI64,
    hold_pos: AtomicI64,
    hold_pad: AtomicI64,
    lo: AtomicI64,
    hi: AtomicI64,
    running: AtomicBool,
}

impl ClockCore {
    /// A paused clock at `base`, timed by the system's monotonic clock.
    pub(crate) fn new(base: Time, ticks_per_sec: i64) -> ClockCore {
        ClockCore::with_source(TimeSource::Real(Instant::now()), base, ticks_per_sec)
    }

    /// A paused clock whose time only moves when a test calls [`ClockCore::set_manual_ns`].
    #[cfg(test)]
    pub(crate) fn manual(base: Time, ticks_per_sec: i64) -> ClockCore {
        ClockCore::with_source(TimeSource::Manual(AtomicU64::new(0)), base, ticks_per_sec)
    }

    #[cfg(test)]
    pub(crate) fn set_manual_ns(&self, ns: u64) {
        match &self.source {
            TimeSource::Manual(t) => t.store(ns, Ordering::Relaxed),
            TimeSource::Real(_) => panic!("not a manual clock"),
        }
    }

    fn with_source(source: TimeSource, base: Time, ticks_per_sec: i64) -> ClockCore {
        let line = Line::held(base, ticks_per_sec, 0, 0, false);
        ClockCore {
            source,
            writer: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            base_num: AtomicI64::new(line.base_num),
            base_den: AtomicI64::new(line.base_den),
            ticks_per_sec: AtomicI64::new(line.ticks_per_sec),
            anchor_ns: AtomicU64::new(line.anchor_ns),
            anchor_pos: AtomicI64::new(line.anchor_pos),
            hold_pos: AtomicI64::new(line.hold_pos),
            hold_pad: AtomicI64::new(line.hold_pad),
            lo: AtomicI64::new(line.lo),
            hi: AtomicI64::new(line.hi),
            running: AtomicBool::new(line.running),
        }
    }

    /// Monotonic nanoseconds on this clock's time source. Cheap and allocation-free, so the
    /// audio callback may call it.
    pub(crate) fn now_ns(&self) -> u64 {
        match &self.source {
            TimeSource::Real(origin) => {
                let d = Instant::now().saturating_duration_since(*origin);
                u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
            }
            #[cfg(test)]
            TimeSource::Manual(t) => t.load(Ordering::Relaxed),
        }
    }

    fn load_relaxed(&self) -> Line {
        Line {
            base_num: self.base_num.load(Ordering::Relaxed),
            base_den: self.base_den.load(Ordering::Relaxed),
            ticks_per_sec: self.ticks_per_sec.load(Ordering::Relaxed),
            anchor_ns: self.anchor_ns.load(Ordering::Relaxed),
            anchor_pos: self.anchor_pos.load(Ordering::Relaxed),
            hold_pos: self.hold_pos.load(Ordering::Relaxed),
            hold_pad: self.hold_pad.load(Ordering::Relaxed),
            lo: self.lo.load(Ordering::Relaxed),
            hi: self.hi.load(Ordering::Relaxed),
            running: self.running.load(Ordering::Relaxed),
        }
    }

    fn store_relaxed(&self, line: &Line) {
        self.base_num.store(line.base_num, Ordering::Relaxed);
        self.base_den.store(line.base_den, Ordering::Relaxed);
        self.ticks_per_sec
            .store(line.ticks_per_sec, Ordering::Relaxed);
        self.anchor_ns.store(line.anchor_ns, Ordering::Relaxed);
        self.anchor_pos.store(line.anchor_pos, Ordering::Relaxed);
        self.hold_pos.store(line.hold_pos, Ordering::Relaxed);
        self.hold_pad.store(line.hold_pad, Ordering::Relaxed);
        self.lo.store(line.lo, Ordering::Relaxed);
        self.hi.store(line.hi, Ordering::Relaxed);
        self.running.store(line.running, Ordering::Relaxed);
    }

    /// A consistent line and the monotonic time it was read at.
    pub(crate) fn read(&self) -> (Line, u64) {
        let mut spins = 0;
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 == 0 {
                let line = self.load_relaxed();
                // Read the time inside the section: a reader that sees the old line also
                // read the time before the writer took its own, so it never sees a later
                // position than the writer's floor.
                let now = self.now_ns();
                fence(Ordering::Acquire);
                if self.seq.load(Ordering::Relaxed) == s1 {
                    return (line, now);
                }
            }
            backoff(&mut spins);
        }
    }

    pub(crate) fn now(&self) -> Time {
        let (line, ns) = self.read();
        line.time_of(line.position_at(ns))
    }

    pub(crate) fn is_running(&self) -> bool {
        self.read().0.running
    }

    /// Replaces the line with `f(current, now_ns)` in a new generation, which it returns.
    /// Waits for the writer lock if the audio callback holds it (a few stores at most). For
    /// control threads only.
    pub(crate) fn control(&self, f: impl FnOnce(&Line, u64) -> Line) -> u64 {
        let mut spins = 0;
        while !self.try_lock_writer() {
            backoff(&mut spins);
        }
        // Under the writer lock, so no tagged write of the old generation can follow.
        let generation = self.generation.load(Ordering::Relaxed).wrapping_add(1);
        self.generation.store(generation, Ordering::Relaxed);
        self.publish_locked(f);
        generation
    }

    /// Moves the clock's base by `by`: every instant reads that much later (or earlier), and
    /// nothing else about the line changes. The generation stays, so the audio callback goes
    /// on updating the line. For control threads only.
    pub(crate) fn shift(&self, by: Time) {
        let mut spins = 0;
        while !self.try_lock_writer() {
            backoff(&mut spins);
        }
        self.publish_locked(|line, _| {
            let base = line.base().checked_add(by).unwrap_or(line.base()).seconds();
            Line {
                base_num: base.num(),
                base_den: base.den(),
                ..*line
            }
        });
    }

    /// Replaces the line with `f(current, now_ns)` if `generation` is still current. Gives
    /// up instead of waiting for the writer lock. For the audio callback: a write that
    /// raced a control write is stale, and the next period publishes again.
    pub(crate) fn try_update(&self, generation: u64, f: impl FnOnce(&Line, u64) -> Line) -> bool {
        if !self.try_lock_writer() {
            return false;
        }
        if self.generation.load(Ordering::Relaxed) != generation {
            self.writer.store(false, Ordering::Release);
            return false;
        }
        self.publish_locked(f);
        true
    }

    fn try_lock_writer(&self) -> bool {
        self.writer
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Publishes a new line. The caller holds the writer lock; this releases it.
    fn publish_locked(&self, f: impl FnOnce(&Line, u64) -> Line) {
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        // Take the time after marking the write, so no reader can have seen the old line at
        // a later time than `now` (see `read`).
        let now = self.now_ns();
        let current = self.load_relaxed();
        let next = f(&current, now);
        debug_assert!(next.lo <= next.hi && next.hold_pad >= 0);
        debug_assert!(next.base_den > 0 && next.ticks_per_sec > 0);
        self.store_relaxed(&next);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
        self.writer.store(false, Ordering::Release);
    }
}

fn backoff(spins: &mut u32) {
    if *spins < 64 {
        *spins += 1;
        std::hint::spin_loop();
    } else {
        std::thread::yield_now();
    }
}

/// The timeline time at the speaker, from an [`AudioOutput`](crate::AudioOutput).
///
/// Cloneable and lock-free. It keeps working across
/// [`AudioOutput::reopen`](crate::AudioOutput::reopen), so the player can hold one for the
/// whole session.
#[derive(Clone)]
pub struct AudioClock {
    core: Arc<ClockCore>,
}

impl AudioClock {
    pub(crate) fn new(core: Arc<ClockCore>) -> AudioClock {
        AudioClock { core }
    }
}

impl PlaybackClock for AudioClock {
    fn now(&self) -> Time {
        self.core.now()
    }

    fn is_running(&self) -> bool {
        self.core.is_running()
    }
}

impl fmt::Debug for AudioClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioClock")
            .field("now", &self.core.now())
            .field("running", &self.core.is_running())
            .finish()
    }
}

/// A playback clock driven by the system's monotonic clock, for silent clips or when no
/// audio device is available.
///
/// All handles share one clock; any of them can play, pause or seek it.
#[derive(Clone)]
pub struct MonotonicClock {
    core: Arc<ClockCore>,
}

impl MonotonicClock {
    /// A paused clock at `start`.
    pub fn new(start: Time) -> MonotonicClock {
        MonotonicClock::from_core(ClockCore::new(start, MONOTONIC_TICKS_PER_SEC))
    }

    fn from_core(core: ClockCore) -> MonotonicClock {
        MonotonicClock {
            core: Arc::new(core),
        }
    }

    /// Starts advancing from the current position. Does nothing if already running.
    pub fn play(&self) {
        self.core.control(|cur, now| {
            if cur.running {
                return *cur;
            }
            let pos = cur.position_at(now);
            Line {
                hi: i64::MAX,
                ..cur.hold(pos, now, true)
            }
        });
    }

    /// Freezes at the current position.
    pub fn pause(&self) {
        self.core
            .control(|cur, now| cur.hold(cur.position_at(now), now, false));
    }

    /// Jumps to `time`, keeping the running state.
    pub fn seek(&self, time: Time) {
        self.core.control(|cur, now| {
            let mut line = Line::held(time, cur.ticks_per_sec, 0, now, cur.running);
            if cur.running {
                line.hi = i64::MAX;
            }
            line
        });
    }
}

impl PlaybackClock for MonotonicClock {
    fn now(&self) -> Time {
        self.core.now()
    }

    fn is_running(&self) -> bool {
        self.core.is_running()
    }
}

impl fmt::Debug for MonotonicClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MonotonicClock")
            .field("now", &self.core.now())
            .field("running", &self.core.is_running())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use fc_core::FrameRate;

    use super::*;

    const MS: u64 = 1_000_000;

    fn ms(n: i64) -> Time {
        Time::from_seconds(Rational::new(n, 1000))
    }

    #[test]
    fn monotonic_clock_plays_pauses_and_seeks() {
        let clock = MonotonicClock::from_core(ClockCore::manual(
            Time::from_secs_int(5),
            MONOTONIC_TICKS_PER_SEC,
        ));
        let core = &clock.core;
        core.set_manual_ns(1000 * MS);
        assert_eq!(clock.now(), Time::from_secs_int(5));
        assert!(!clock.is_running());

        clock.play();
        assert!(clock.is_running());
        core.set_manual_ns(1500 * MS);
        assert_eq!(clock.now(), ms(5500));
        clock.play(); // idempotent: no hold, no jump
        core.set_manual_ns(1750 * MS);
        assert_eq!(clock.now(), ms(5750));

        core.set_manual_ns(2000 * MS);
        clock.pause();
        core.set_manual_ns(3000 * MS);
        assert_eq!(clock.now(), Time::from_secs_int(6));

        clock.seek(Time::from_secs_int(1));
        assert_eq!(clock.now(), Time::from_secs_int(1));
        core.set_manual_ns(4000 * MS);
        clock.play();
        core.set_manual_ns(4250 * MS);
        assert_eq!(clock.now(), ms(1250));

        // Seeking while running keeps running from the new time.
        clock.seek(Time::from_secs_int(10));
        core.set_manual_ns(4500 * MS);
        assert_eq!(clock.now(), ms(10_250));
    }

    #[test]
    fn writes_tagged_with_an_old_generation_are_dropped() {
        let tps = 48_000 * SUBFRAMES;
        let core = ClockCore::manual(Time::ZERO, tps);
        let first = core.control(|_, now| Line::held(Time::from_secs_int(1), tps, 0, now, true));
        // The callback of this generation moves the clock on.
        let moved = |cur: &Line, _: u64| Line {
            lo: 480 * SUBFRAMES,
            hi: 480 * SUBFRAMES,
            ..*cur
        };
        assert!(core.try_update(first, moved));
        assert_eq!(core.now(), ms(1010));
        // A seek starts a new generation; a period that raced it can no longer write.
        let second = core.control(|_, now| Line::held(Time::from_secs_int(5), tps, 0, now, true));
        assert_ne!(first, second);
        assert!(!core.try_update(first, moved));
        assert_eq!(core.now(), Time::from_secs_int(5));
        assert!(core.try_update(second, moved));
        assert_eq!(core.now(), ms(5010));
    }

    #[test]
    fn real_monotonic_clock_advances() {
        let clock = MonotonicClock::new(Time::ZERO);
        clock.play();
        let a = clock.now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = clock.now();
        assert!(b > a && b - a >= ms(15), "{a:?} -> {b:?}");
    }

    #[test]
    fn line_clamps_and_interpolates() {
        let tps = 48_000 * SUBFRAMES;
        let line = Line {
            anchor_ns: 10 * MS,
            anchor_pos: 480 * SUBFRAMES,
            lo: 100 * SUBFRAMES,
            hi: 960 * SUBFRAMES,
            ..Line::held(Time::ZERO, tps, 0, 0, true)
        };
        // 5 ms after the anchor is 240 frames later.
        assert_eq!(line.position_at(15 * MS), 720 * SUBFRAMES);
        // Before the anchor the line extrapolates back, down to `lo`.
        assert_eq!(line.position_at(5 * MS), 240 * SUBFRAMES);
        assert_eq!(line.position_at(0), 100 * SUBFRAMES);
        // And it never passes `hi`.
        assert_eq!(line.position_at(1000 * MS), 960 * SUBFRAMES);
        assert_eq!(line.time_of(48_000 * SUBFRAMES), Time::from_secs_int(1));
    }

    #[test]
    fn exact_times_on_ntsc_bases_ten_hours_in() {
        // A seek to a 29.97 fps frame ten hours in, then 1234.5 audio frames later.
        let rate = FrameRate::new(30_000, 1001);
        let base = rate.time_of_frame(1_078_920);
        let tps = 48_000 * SUBFRAMES;
        let line = Line::held(base, tps, 0, 0, true);
        let pos = 1234 * SUBFRAMES + SUBFRAMES / 2;
        let t = line.time_of(pos);
        assert_eq!(t - base, Time::from_seconds(Rational::new(24_690, 960_000)));
    }
}
