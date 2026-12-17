//! The sample ring between the feeding thread and the device callback, and the callback
//! itself as a plain function ([`Shared::render`]) that tests drive with a fake device.
//!
//! Positions are counted in device sample frames after the clock base (the time given to the
//! last flush). The feeder writes frames in timeline order; the callback counts the real
//! frames it hands to the device and publishes, once per period, where those frames will be
//! heard.

use std::cell::UnsafeCell;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use cpal::{FromSample, Sample};
use fc_core::{Rounding, Time, TimeBase};
use fc_media::AudioFormat;
use rtrb::{Consumer, Producer, RingBuffer};

use crate::clock::{ClockCore, Line, SUBFRAMES};
use crate::{AudioError, OutputStatus};

/// A lock the audio callback only ever tries. Control threads wait for it, but the callback
/// holds it just while it copies one period, so they wait microseconds at most.
pub(crate) struct TryLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `locked` gives one thread at a time access to `value`, and the Acquire/Release
// pair on it orders that access. `T` itself moves between threads, so it must be `Send`.
unsafe impl<T: Send> Sync for TryLock<T> {}

impl<T> TryLock<T> {
    pub(crate) fn new(value: T) -> TryLock<T> {
        TryLock {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    pub(crate) fn try_lock(&self) -> Option<TryLockGuard<'_, T>> {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| TryLockGuard { lock: self })
    }

    /// Waits for the lock. Never call this from the audio callback.
    pub(crate) fn lock(&self) -> TryLockGuard<'_, T> {
        let mut spins = 0u32;
        loop {
            if let Some(guard) = self.try_lock() {
                return guard;
            }
            if spins < 64 {
                spins += 1;
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

pub(crate) struct TryLockGuard<'a, T> {
    lock: &'a TryLock<T>,
}

impl<T> Deref for TryLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard exists only while this thread holds the lock.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for TryLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard exists only while this thread holds the lock, and `&mut self`
        // makes this the only reference through it.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for TryLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// Periods to wait for consistent device timestamps after `play` before trusting them anyway.
const MAX_SETTLE_PERIODS: u32 = 8;

/// The callback's side of the ring.
struct Feed {
    consumer: Consumer<f32>,
    channels: usize,
    sample_rate: u32,
    /// Real frames handed to the device since the clock base.
    frames_out: i64,
    /// Silent frames padded since the last real frame (an underrun in progress).
    pad_run: i64,
    playing: bool,
    /// All frames (real and padding) handed to the device since `play`.
    device_frames: i64,
    /// After `play`, some devices report positions before they have really started (WASAPI
    /// reports zero latency first). Until two periods agree on when the first frame is heard,
    /// the clock keeps holding instead of starting early and then stalling.
    settling: bool,
    settle_periods: u32,
    /// When the first frame since `play` is heard, by the previous period's report.
    last_origin_ns: i128,
    /// Frames taken from the ring since it was created, played or dropped.
    read_total: u64,
    /// The last replacement of queued audio applied (see [`Shared::swap`]).
    swap_seen: u64,
    /// Frames still to drop as they arrive: the device had already played further than an
    /// applied replacement reached (it didn't fit in the ring), and the frames after it come
    /// later through `push`. Dropping them keeps the ring in step with `frames_out`.
    owed: u64,
}

/// No replacement published yet.
const NO_SWAP: u64 = u64::MAX;
/// No replacement being written.
const NO_FENCE: u64 = u64::MAX;

impl Feed {
    /// Drops up to `frames` frames from the ring without playing them, never past ring
    /// position `end`. Returns how many it dropped. Never blocks or allocates.
    fn skip(&mut self, frames: u64, end: u64) -> u64 {
        let n = frames.min(end.saturating_sub(self.read_total));
        if n == 0 {
            return 0;
        }
        match self.consumer.read_chunk(n as usize * self.channels) {
            Ok(chunk) => {
                chunk.commit_all();
                self.read_total += n;
                n
            }
            Err(_) => 0,
        }
    }

    /// Applies a replacement the feeder published: new audio starting at ring position
    /// `ring`, whose first frame is frame `frame` after the clock base. Drops the old audio
    /// queued before it, then the new audio for frames the device has already played, so the
    /// next frame out is the one after the device's last; what of that hasn't arrived yet is
    /// owed. Reads nothing at or past ring position `end`. Positions are compared modulo
    /// 2^32, which holds as long as they are less than a day of audio apart.
    fn apply_swap(&mut self, swap: u64, end: u64) {
        let (ring, frame) = ((swap >> 32) as u32, swap as u32);
        let stale = ring.wrapping_sub(self.read_total as u32) as i32;
        if stale > 0 {
            self.skip(stale as u64, end);
        }
        // The frame the ring holds next: `frame`, unless the old audio wasn't all there yet.
        let next = frame.wrapping_add((self.read_total as u32).wrapping_sub(ring));
        let behind = (self.frames_out as u32).wrapping_sub(next) as i32;
        self.owed = if behind > 0 {
            behind as u64 - self.skip(behind as u64, end)
        } else {
            0
        };
    }

    /// Whether this period's timing agrees with the previous one, so the device is running
    /// and its reports can drive the clock.
    fn settled(&mut self, audible_ns: u64, device_before: i64, frames: usize) -> bool {
        if !self.settling {
            return true;
        }
        let rate = i128::from(self.sample_rate);
        let origin = i128::from(audible_ns) - i128::from(device_before) * NANOS / rate;
        let tolerance = (frames as i128 * NANOS / rate / 4).max(50_000);
        let agrees = self.settle_periods > 0 && (origin - self.last_origin_ns).abs() <= tolerance;
        self.last_origin_ns = origin;
        self.settle_periods += 1;
        if agrees || self.settle_periods >= MAX_SETTLE_PERIODS {
            self.settling = false;
        }
        !self.settling
    }
}

const NANOS: i128 = 1_000_000_000;

/// State shared by the feeder, the device callback and the error callback.
pub(crate) struct Shared {
    clock: Arc<ClockCore>,
    feed: TryLock<Feed>,
    /// Set by `finish`: running dry is expected, not an underrun.
    ending: AtomicBool,
    underrun_events: AtomicU64,
    underrun_frames: AtomicU64,
    callbacks: AtomicU64,
    latency_ns: AtomicU64,
    device_xruns: AtomicU64,
    /// Periods played silent because a control call (flush, play, pause) held the lock.
    contended: AtomicU64,
    /// The latest replacement of queued audio: the ring position where the new audio starts
    /// (high 32 bits) and its first frame after the clock base (low 32 bits), or [`NO_SWAP`].
    /// Published after the new audio is in the ring; the callback applies it without a lock.
    swap: AtomicU64,
    /// The ring position where the latest replacement starts, or [`NO_FENCE`]. Set before its
    /// samples go in: until the callback sees the replacement's marker in `swap`, it never
    /// reads at or past this position, so it can't play new audio as if it were old.
    fence: AtomicU64,
    status: AtomicU8,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("callbacks", &self.callbacks())
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl Shared {
    /// The whole device callback: fills `out` (interleaved, any sample type) from the ring
    /// and publishes where its first frame will be heard. `latency_ns` is how long from now
    /// until the first frame of `out` reaches the speaker.
    ///
    /// Never allocates, blocks, decodes or logs.
    pub(crate) fn render<T>(&self, out: &mut [T], latency_ns: u64)
    where
        T: Sample + FromSample<f32>,
    {
        let callback_ns = self.clock.now_ns();
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.latency_ns.store(latency_ns, Ordering::Relaxed);

        // The feeder holds the lock only to flush, pause or play; this period is silent.
        let Some(mut feed) = self.feed.try_lock() else {
            self.contended.fetch_add(1, Ordering::Relaxed);
            out.fill(T::EQUILIBRIUM);
            return;
        };
        // Device streams pause asynchronously, so a period can arrive after `pause`.
        if !feed.playing {
            out.fill(T::EQUILIBRIUM);
            return;
        }
        // A consistent view: the latest replacement marker, what the ring holds, and the fence
        // of a replacement still being written. Read in this order with no new marker in
        // between, samples of a replacement are only ever seen together with its fence, and
        // the fence with every marker published before it.
        let mut view = None;
        for _ in 0..4 {
            let swap = self.swap.load(Ordering::Acquire);
            let held = (feed.consumer.slots() / feed.channels) as u64;
            let fence = self.fence.load(Ordering::Acquire);
            if self.swap.load(Ordering::Acquire) == swap {
                view = Some((swap, held, fence));
                break;
            }
        }
        // Replacements published faster than this period could look (never in practice):
        // silent rather than a guess.
        let Some((swap, held, fence)) = view else {
            self.contended.fetch_add(1, Ordering::Relaxed);
            out.fill(T::EQUILIBRIUM);
            return;
        };
        // The audio this period may use ends where the ring's does, or where a replacement
        // whose marker isn't out yet starts.
        let mut end = feed.read_total + held;
        if fence != NO_FENCE && (swap == NO_SWAP || (swap >> 32) as u32 != fence as u32) {
            end = end.min(fence);
        }
        if swap != feed.swap_seen {
            feed.swap_seen = swap;
            feed.apply_swap(swap, end);
        }
        if feed.owed > 0 {
            let owed = feed.owed;
            feed.owed -= feed.skip(owed, end);
        }

        let channels = feed.channels;
        let frames = out.len() / channels;
        let real = frames.min(end.saturating_sub(feed.read_total) as usize);
        if real > 0
            && let Ok(chunk) = feed.consumer.read_chunk(real * channels)
        {
            let (a, b) = chunk.as_slices();
            for (o, s) in out.iter_mut().zip(a.iter().chain(b)) {
                *o = T::from_sample(*s);
            }
            chunk.commit_all();
            feed.read_total += real as u64;
        }
        out[real * channels..].fill(T::EQUILIBRIUM);

        let start = feed.frames_out;
        let pad_before = feed.pad_run;
        let pad = (frames - real) as i64;
        let device_before = feed.device_frames;
        feed.frames_out += real as i64;
        feed.device_frames += frames as i64;
        feed.pad_run = if real > 0 { pad } else { pad_before + pad };
        if pad > 0 && !self.ending.load(Ordering::Relaxed) {
            self.underrun_events.fetch_add(1, Ordering::Relaxed);
            self.underrun_frames
                .fetch_add(pad as u64, Ordering::Relaxed);
        }

        // Frame `start` is heard at `audible_ns`, and the speaker holds at `start + real`
        // once these frames have played. If silence was padded before this period, the
        // speaker held at `start` through it (see the clock module docs). Every clock writer
        // takes the feed lock first, so with it held here `try_update` does not miss.
        let audible_ns = callback_ns.saturating_add(latency_ns);
        if !feed.settled(audible_ns, device_before, frames) {
            return;
        }
        let end = (start + real as i64) * SUBFRAMES;
        self.clock.try_update(|cur, now| {
            let floor = cur.position_at(now).min(end);
            let (hold_pos, hold_pad) = if pad_before > 0 {
                (start * SUBFRAMES, pad_before * SUBFRAMES)
            } else {
                (cur.hold_pos, cur.hold_pad)
            };
            Line {
                anchor_ns: audible_ns,
                anchor_pos: start * SUBFRAMES,
                hold_pos,
                hold_pad,
                lo: floor,
                hi: end,
                running: true,
                ..*cur
            }
        });
        drop(feed);
    }

    /// Records a status reported by the audio system, keeping the most severe one. Returns
    /// the status before and after. Called from the audio system's error callback.
    pub(crate) fn report(&self, status: OutputStatus) -> (OutputStatus, OutputStatus) {
        let prev = self.status.fetch_max(status.to_u8(), Ordering::AcqRel);
        (
            OutputStatus::from_u8(prev),
            OutputStatus::from_u8(prev.max(status.to_u8())),
        )
    }

    pub(crate) fn count_device_xrun(&self) {
        self.device_xruns.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn status(&self) -> OutputStatus {
        OutputStatus::from_u8(self.status.load(Ordering::Acquire))
    }

    pub(crate) fn callbacks(&self) -> u64 {
        self.callbacks.load(Ordering::Relaxed)
    }

    pub(crate) fn underruns(&self) -> (u64, u64) {
        (
            self.underrun_events.load(Ordering::Relaxed),
            self.underrun_frames.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn device_xruns(&self) -> u64 {
        self.device_xruns.load(Ordering::Relaxed)
    }

    pub(crate) fn contended(&self) -> u64 {
        self.contended.load(Ordering::Relaxed)
    }

    /// The latency the device reported in its last period, if it has run.
    pub(crate) fn latency_ns(&self) -> Option<u64> {
        (self.callbacks() > 0).then(|| self.latency_ns.load(Ordering::Relaxed))
    }
}

/// The feeding thread's side: pushes samples, and flushes, plays and pauses the callback.
pub(crate) struct Feeder {
    shared: Arc<Shared>,
    producer: Producer<f32>,
    format: AudioFormat,
    frame: TimeBase,
    /// The time of frame 0.
    base: Time,
    /// Frame index of the next sample to write.
    next_frame: i64,
    /// Frames written to the ring since it was created, silence included.
    written_total: u64,
    playing: bool,
}

impl fmt::Debug for Feeder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Feeder")
            .field("format", &self.format)
            .field("base", &self.base)
            .field("next_frame", &self.next_frame)
            .field("playing", &self.playing)
            .finish_non_exhaustive()
    }
}

impl Feeder {
    /// A paused feeder whose clock holds at `base`. Resets `clock` to this stream's rate.
    pub(crate) fn new(
        format: AudioFormat,
        capacity_frames: usize,
        clock: Arc<ClockCore>,
        base: Time,
    ) -> Feeder {
        assert!(format.channels > 0 && format.sample_rate > 0, "{format:?}");
        let channels = usize::from(format.channels);
        let (producer, consumer) = RingBuffer::new(capacity_frames.max(1) * channels);
        let ticks_per_sec = i64::from(format.sample_rate) * SUBFRAMES;
        clock.update(|_, now| Line::held(base, ticks_per_sec, 0, now, false));
        let shared = Arc::new(Shared {
            clock,
            feed: TryLock::new(Feed {
                consumer,
                channels,
                sample_rate: format.sample_rate,
                frames_out: 0,
                pad_run: 0,
                playing: false,
                device_frames: 0,
                settling: true,
                settle_periods: 0,
                last_origin_ns: 0,
                read_total: 0,
                swap_seen: NO_SWAP,
                owed: 0,
            }),
            ending: AtomicBool::new(false),
            underrun_events: AtomicU64::new(0),
            underrun_frames: AtomicU64::new(0),
            callbacks: AtomicU64::new(0),
            latency_ns: AtomicU64::new(0),
            device_xruns: AtomicU64::new(0),
            contended: AtomicU64::new(0),
            swap: AtomicU64::new(NO_SWAP),
            fence: AtomicU64::new(NO_FENCE),
            status: AtomicU8::new(OutputStatus::Ok.to_u8()),
        });
        Feeder {
            shared,
            producer,
            format,
            frame: TimeBase::new(1, i64::from(format.sample_rate)),
            base,
            next_frame: 0,
            written_total: 0,
            playing: false,
        }
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub(crate) fn format(&self) -> AudioFormat {
        self.format
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.playing
    }

    fn channels(&self) -> usize {
        usize::from(self.format.channels)
    }

    fn frame_index(&self, time: Time) -> i64 {
        (time - self.base).to_ticks(self.frame, Rounding::Nearest)
    }

    /// Frames buffered ahead of the device.
    pub(crate) fn buffered_frames(&self) -> usize {
        (self.producer.buffer().capacity() - self.producer.slots()) / self.channels()
    }

    /// Frames that fit in the ring right now.
    pub(crate) fn space_frames(&self) -> usize {
        self.producer.slots() / self.channels()
    }

    pub(crate) fn capacity_frames(&self) -> usize {
        self.producer.buffer().capacity() / self.channels()
    }

    /// The timeline time of the next frame the output expects.
    pub(crate) fn next_time(&self) -> Time {
        self.base + Time::from_ticks(self.next_frame, self.frame)
    }

    /// Writes `samples` (interleaved, starting at timeline time `start`) and returns how many
    /// of its frames were consumed: written, or skipped because they overlap audio already
    /// buffered. A gap before `start` is filled with silence first. Stops early when the ring
    /// is full; push the rest later from `start + consumed`.
    pub(crate) fn push(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        let channels = self.channels();
        if !samples.len().is_multiple_of(channels) {
            return Err(AudioError::PartialFrame {
                len: samples.len(),
                channels: self.format.channels,
            });
        }
        let frames = samples.len() / channels;
        if frames == 0 {
            return Ok(0);
        }
        let at = self.frame_index(start);
        if at > self.next_frame {
            let gap = (at - self.next_frame) as u64;
            let fill = gap.min(self.space_frames() as u64) as usize;
            self.write_silence(fill);
            if (fill as u64) < gap {
                return Ok(0);
            }
        }
        let skip = if at < self.next_frame {
            ((self.next_frame - at) as u64).min(frames as u64) as usize
        } else {
            0
        };
        let n = (frames - skip).min(self.space_frames());
        if n > 0 {
            let (written, _) = self
                .producer
                .push_partial_slice(&samples[skip * channels..(skip + n) * channels]);
            debug_assert_eq!(written.len(), n * channels);
            self.next_frame += n as i64;
            self.written_total += n as u64;
            self.shared.ending.store(false, Ordering::Relaxed);
        }
        Ok(skip + n)
    }

    fn write_silence(&mut self, frames: usize) {
        if frames == 0 {
            return;
        }
        if let Ok(chunk) = self.producer.write_chunk(frames * self.channels()) {
            chunk.commit_all();
            self.next_frame += frames as i64;
            self.written_total += frames as u64;
            self.shared.ending.store(false, Ordering::Relaxed);
        }
    }

    /// Drops all buffered audio and restarts the clock at `time`. While playing, the clock
    /// holds at `time` until the first new frame is heard.
    pub(crate) fn flush_to(&mut self, time: Time) {
        let shared = Arc::clone(&self.shared);
        let mut feed = shared.feed.lock();
        let stale = feed.consumer.slots();
        if let Ok(chunk) = feed.consumer.read_chunk(stale) {
            chunk.commit_all();
            feed.read_total += (stale / usize::from(self.format.channels)) as u64;
        }
        // A replacement not applied yet referred to the old base; it is gone with it. This
        // thread wrote every replacement, so the marker read here is the latest, and its
        // fence no longer holds the callback back.
        feed.swap_seen = shared.swap.load(Ordering::Acquire);
        feed.owed = 0;
        feed.frames_out = 0;
        feed.pad_run = 0;
        shared.ending.store(false, Ordering::Relaxed);
        let ticks_per_sec = i64::from(self.format.sample_rate) * SUBFRAMES;
        let playing = feed.playing;
        shared
            .clock
            .update(|_, now| Line::held(time, ticks_per_sec, 0, now, playing));
        drop(feed);
        self.base = time;
        self.next_frame = 0;
    }

    /// Replaces the audio queued ahead of the device with `samples` (interleaved, first frame
    /// at timeline time `start`), without touching the clock or taking the callback's lock:
    /// frames the device already has play out, and its next period continues with the new
    /// audio at the same timeline time.
    ///
    /// The new audio goes into the ring after the old, then one atomic marker says where it
    /// starts; the callback drops the old audio, and the new audio for frames it has already
    /// played, when it next runs. Until then it plays only old audio (a fence set before the
    /// new samples keeps it out of them), so nothing plays twice even if the old audio runs
    /// out meanwhile. `start` must be at or before the device's read position (the clock's
    /// time is). Returns how many frames of `samples` were taken: fewer when the ring is full,
    /// in which case push the rest later from `start + taken`; frames the device had already
    /// played past the taken ones are dropped as they arrive.
    pub(crate) fn replace_queued(
        &mut self,
        start: Time,
        samples: &[f32],
    ) -> Result<usize, AudioError> {
        let staged = self.stage_replacement(start, samples)?;
        if let Some((marker, _)) = staged {
            self.publish_replacement(marker);
        }
        Ok(staged.map_or(0, |(_, n)| n))
    }

    /// The first half of [`Feeder::replace_queued`]: the fence, then the new samples. Returns
    /// the marker to publish and the frames taken, or `None` if nothing fit.
    fn stage_replacement(
        &mut self,
        start: Time,
        samples: &[f32],
    ) -> Result<Option<(u64, usize)>, AudioError> {
        let channels = self.channels();
        if !samples.len().is_multiple_of(channels) {
            return Err(AudioError::PartialFrame {
                len: samples.len(),
                channels: self.format.channels,
            });
        }
        let n = (samples.len() / channels).min(self.space_frames());
        if n == 0 {
            return Ok(None);
        }
        let at = self.frame_index(start);
        let ring = self.written_total;
        // Before the samples: a callback that can see them can see this too.
        self.shared.fence.store(ring, Ordering::Release);
        let (written, _) = self.producer.push_partial_slice(&samples[..n * channels]);
        debug_assert_eq!(written.len(), n * channels);
        self.written_total += n as u64;
        self.next_frame = at + n as i64;
        self.shared.ending.store(false, Ordering::Relaxed);
        Ok(Some((((ring as u32 as u64) << 32) | (at as u32 as u64), n)))
    }

    /// The second half: only now may the callback drop the old audio, the new being there.
    fn publish_replacement(&self, marker: u64) {
        self.shared.swap.store(marker, Ordering::Release);
    }

    /// Lets the callback consume audio (or not) and starts or freezes the clock. The device
    /// stream itself is started and paused by the caller.
    pub(crate) fn set_playing(&mut self, playing: bool) {
        if playing == self.playing {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let mut feed = shared.feed.lock();
        feed.playing = playing;
        feed.pad_run = 0;
        if playing {
            feed.device_frames = 0;
            feed.settling = true;
            feed.settle_periods = 0;
        }
        // Hold where we are. When playing, the next period moves the clock on from here.
        shared
            .clock
            .update(|cur, now| cur.hold(cur.position_at(now), now, playing));
        drop(feed);
        self.playing = playing;
    }

    /// No more audio until the next push or flush: running dry is not an underrun.
    pub(crate) fn finish(&mut self) {
        self.shared.ending.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use fc_core::Rational;

    use super::*;
    use crate::clock::Line;

    const MS: u64 = 1_000_000;
    const RATE: u32 = 48_000;
    const FORMAT: AudioFormat = AudioFormat {
        sample_rate: RATE,
        channels: 2,
    };
    /// 10 ms periods.
    const PERIOD: usize = 480;

    fn ms(n: i64) -> Time {
        Time::from_seconds(Rational::new(n, 1000))
    }

    fn us(n: i64) -> Time {
        Time::from_seconds(Rational::new(n, 1_000_000))
    }

    fn frames(n: i64) -> Time {
        Time::from_ticks(n, TimeBase::new(1, i64::from(RATE)))
    }

    /// A feeder plus a fake device driven on a manual clock.
    struct Rig {
        clock: Arc<ClockCore>,
        feeder: Feeder,
        last: Time,
    }

    impl Rig {
        fn new(capacity_frames: usize) -> Rig {
            let clock = Arc::new(ClockCore::manual(Time::ZERO, 1));
            let feeder = Feeder::new(FORMAT, capacity_frames, clock.clone(), Time::ZERO);
            Rig {
                clock,
                feeder,
                last: Time::ZERO,
            }
        }

        fn at(&self, ns: u64) {
            self.clock.set_manual_ns(ns);
        }

        /// One device period of `n` frames at `ns`, heard `latency_ns` later.
        fn period(&self, ns: u64, n: usize, latency_ns: u64) -> Vec<f32> {
            self.at(ns);
            let mut out = vec![f32::NAN; n * 2];
            self.feeder.shared.render(&mut out, latency_ns);
            out
        }

        /// The clock at `ns`, checked never to step back from the previous reading.
        fn now(&mut self, ns: u64) -> Time {
            self.at(ns);
            let t = self.clock.now();
            assert!(
                t >= self.last,
                "clock stepped back: {:?} -> {t:?}",
                self.last
            );
            self.last = t;
            t
        }

        /// Pushes `n` frames of `value` at `start`.
        fn push(&mut self, start: Time, n: usize, value: f32) -> usize {
            self.feeder.push(start, &vec![value; n * 2]).unwrap()
        }
    }

    #[test]
    fn clock_follows_heard_samples() {
        let mut rig = Rig::new(RATE as usize);
        assert_eq!(rig.push(Time::ZERO, 24_000, 0.25), 24_000);
        assert_eq!(rig.feeder.next_time(), ms(500));
        rig.feeder.set_playing(true);
        let latency = 25 * MS;
        for p in 0..40u64 {
            let t = p * 10 * MS;
            let out = rig.period(t, PERIOD, latency);
            assert!(out.iter().all(|&s| s == 0.25));
            for offset in [0, 3 * MS, 7 * MS, 9_999_999] {
                let now = t + offset;
                let expected = ms(now as i64 / MS as i64 - 25).max(Time::ZERO);
                let got = rig.now(now);
                // Exact to the tick at whole milliseconds; within a tick otherwise.
                assert!(
                    (got - expected).abs_le(us(1)) || !now.is_multiple_of(MS),
                    "at {now} ns: {got:?}, expected {expected:?}"
                );
            }
        }
        assert_eq!(rig.feeder.shared.underruns(), (0, 0));
        assert_eq!(rig.feeder.buffered_frames(), 24_000 - 40 * PERIOD);
    }

    #[test]
    fn underrun_holds_the_clock_until_audio_returns() {
        let mut rig = Rig::new(RATE as usize);
        rig.push(Time::ZERO, 1200, 0.5); // 25 ms
        rig.feeder.set_playing(true);
        let latency = 20 * MS;
        rig.period(0, PERIOD, latency);
        rig.period(10 * MS, PERIOD, latency);
        let out = rig.period(20 * MS, PERIOD, latency);
        assert!(out[..480].iter().all(|&s| s == 0.5));
        assert!(out[480..].iter().all(|&s| s == 0.0));
        assert_eq!(rig.feeder.shared.underruns(), (1, 240));
        rig.period(30 * MS, PERIOD, latency);
        assert_eq!(rig.feeder.shared.underruns(), (2, 720));
        // The last real frame is heard at 20 + 20 + 5 ms; the clock holds there.
        assert_eq!(rig.now(44 * MS), ms(24));
        assert_eq!(rig.now(45 * MS), ms(25));
        assert_eq!(rig.now(200 * MS), ms(25));
        assert!(rig.feeder.shared.clock.is_running());

        // Audio returns at 50 ms and is heard 20 ms later; the clock moves on from 25 ms.
        assert_eq!(rig.push(ms(25), PERIOD, 0.5), PERIOD);
        rig.period(50 * MS, PERIOD, latency);
        assert_eq!(rig.now(60 * MS), ms(25));
        assert_eq!(rig.now(70 * MS), ms(25));
        assert_eq!(rig.now(75 * MS), ms(30));
    }

    #[test]
    fn pause_freezes_and_play_resumes_without_a_jump() {
        let mut rig = Rig::new(RATE as usize);
        rig.push(Time::ZERO, 24_000, 0.1);
        rig.feeder.set_playing(true);
        for p in 0..=10u64 {
            rig.period(p * 10 * MS, PERIOD, 30 * MS);
        }
        rig.at(105 * MS);
        rig.feeder.set_playing(false);
        let held = rig.now(105 * MS);
        assert_eq!(held, ms(75));
        assert!(!rig.feeder.shared.clock.is_running());
        // A late period after pause outputs silence and consumes nothing.
        let buffered = rig.feeder.buffered_frames();
        let out = rig.period(110 * MS, PERIOD, 30 * MS);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(rig.feeder.buffered_frames(), buffered);
        assert_eq!(rig.now(500 * MS), held);
        assert_eq!(rig.feeder.shared.underruns(), (0, 0));

        // The device kept the 35 ms it had queued (75..110 ms) across the pause, so the first
        // period after play is heard 35 ms later, in line with the held position.
        rig.at(600 * MS);
        rig.feeder.set_playing(true);
        assert_eq!(rig.now(600 * MS), held);
        rig.period(600 * MS, PERIOD, 35 * MS);
        // One period to confirm the device's timing; the clock keeps holding meanwhile.
        assert_eq!(rig.now(605 * MS), held);
        rig.period(610 * MS, PERIOD, 35 * MS);
        assert_eq!(rig.now(611 * MS), ms(86));
        assert_eq!(rig.now(620 * MS), ms(95));
    }

    #[test]
    fn waits_for_the_device_to_really_start() {
        // Timestamps recorded from WASAPI on the development laptop: the device position
        // stays at zero for two periods, so the first reports claim the first frame is heard
        // immediately, then 10 ms in; from the third period on, 20.09 ms in.
        let mut rig = Rig::new(RATE as usize);
        rig.push(Time::ZERO, 24_000, 0.1);
        rig.at(0);
        rig.feeder.set_playing(true);
        let truth = |ns: u64| {
            Time::from_seconds(Rational::new(
                (ns as i64 - 20_090_000).max(0),
                1_000_000_000,
            ))
        };
        let periods = [
            (1_009_000, 1056, 0),
            (10_258_000, 480, 22_000_000),
            (19_972_000, 480, 32_000_000),
            (29_902_000, 480, 32_188_000),
            (40_113_000, 480, 31_979_000),
            (50_007_000, 480, 32_083_000),
        ];
        let mut first_move = None;
        for (callback_ns, frames, latency_ns) in periods {
            rig.period(callback_ns, frames, latency_ns);
            for now in (callback_ns..callback_ns + 9 * MS).step_by(500_000) {
                let got = rig.now(now);
                // Never ahead of what is really heard (beyond the reports' own jitter).
                assert!(
                    got <= truth(now) + us(150),
                    "at {now}: {got:?} > {:?}",
                    truth(now)
                );
                if got > Time::ZERO && first_move.is_none() {
                    first_move = Some(now);
                }
            }
        }
        // It starts at the fourth period, about one period after the audio did.
        assert_eq!(first_move, Some(29_902_000));
        assert!((rig.now(60 * MS) - truth(60 * MS)).abs_le(us(150)));
    }

    #[test]
    fn flush_while_playing_restarts_at_the_new_time() {
        let mut rig = Rig::new(RATE as usize);
        rig.push(Time::ZERO, 24_000, 0.1);
        rig.feeder.set_playing(true);
        for p in 0..5u64 {
            rig.period(p * 10 * MS, PERIOD, 20 * MS);
        }
        rig.at(55 * MS);
        let target = Time::from_secs_int(10);
        rig.feeder.flush_to(target);
        rig.last = Time::ZERO; // a seek may go anywhere
        assert_eq!(rig.feeder.buffered_frames(), 0);
        assert_eq!(rig.now(55 * MS), target);
        assert_eq!(rig.feeder.next_time(), target);

        assert_eq!(rig.push(target, 4800, 0.5), 4800);
        let out = rig.period(60 * MS, PERIOD, 20 * MS);
        assert!(out.iter().all(|&s| s == 0.5));
        // Old audio still in the device plays until 80 ms; the clock holds at the target.
        assert_eq!(rig.now(70 * MS), target);
        assert_eq!(rig.now(80 * MS), target);
        assert_eq!(rig.now(85 * MS), target + ms(5));
    }

    #[test]
    fn replacing_queued_audio_keeps_the_clock_running() {
        let mut rig = Rig::new(RATE as usize);
        rig.push(Time::ZERO, 24_000, 0.1);
        rig.feeder.set_playing(true);
        // Six 10 ms periods heard 20 ms later: the device has read up to 60 ms.
        for p in 0..6u64 {
            rig.period(p * 10 * MS, PERIOD, 20 * MS);
        }
        assert_eq!(rig.now(55 * MS), ms(35));
        // New audio from 30 ms (where the speaker was a moment ago), each sample holding its
        // timeline frame number, so the test can see exactly where playback continues.
        let first = 30 * RATE as usize / 1000;
        let samples: Vec<f32> = (first..first + 9600)
            .flat_map(|f| [f as f32, f as f32])
            .collect();
        assert_eq!(rig.feeder.replace_queued(ms(30), &samples).unwrap(), 9600);
        assert_eq!(rig.feeder.next_time(), ms(230));
        // Until the callback runs, the new audio waits behind the old (500 - 60 ms of it).
        assert_eq!(rig.feeder.buffered_frames(), 24_000 - 2880 + 9600);
        // The clock never held: it runs straight on through the swap.
        assert_eq!(rig.now(56 * MS), ms(36));
        let out = rig.period(60 * MS, PERIOD, 20 * MS);
        assert_eq!(
            out[0], 2880.0,
            "continues at the frame after the device's last"
        );
        assert!(
            out.chunks(2)
                .enumerate()
                .all(|(i, s)| s[0] == (2880 + i) as f32)
        );
        // The old audio and the new audio's first 30 ms (already played) are gone.
        assert_eq!(rig.feeder.buffered_frames(), 9600 - 1440 - PERIOD);
        assert_eq!(rig.now(65 * MS), ms(45));
        assert_eq!(rig.now(75 * MS), ms(55));
        rig.period(70 * MS, PERIOD, 20 * MS);
        assert_eq!(rig.now(85 * MS), ms(65));
        assert_eq!(rig.feeder.shared.underruns(), (0, 0));
        assert_eq!(rig.feeder.shared.contended(), 0);
        assert!(rig.feeder.replace_queued(ms(0), &[0.0; 3]).is_err());
    }

    #[test]
    fn a_replacement_that_does_not_fit_continues_with_push() {
        // A 300 ms ring, nearly full of old audio when the new arrives.
        let mut rig = Rig::new(14_400);
        rig.push(Time::ZERO, 14_400, 0.1);
        rig.feeder.set_playing(true);
        rig.period(0, PERIOD, 20 * MS);
        rig.period(10 * MS, PERIOD, 20 * MS);
        // 960 frames free: the first 960 of 4800 new frames go in.
        let new: Vec<f32> = (0..4800).flat_map(|f| [f as f32, f as f32]).collect();
        assert_eq!(rig.feeder.replace_queued(Time::ZERO, &new).unwrap(), 960);
        assert_eq!(rig.feeder.next_time(), frames(960));
        // The callback drops the old audio and the 960 new frames it had already played: none
        // left, so the period pads, and the rest follows with an ordinary push.
        let out = rig.period(20 * MS, PERIOD, 20 * MS);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(rig.feeder.push(frames(960), &new[960 * 2..]).unwrap(), 3840);
        let out = rig.period(30 * MS, PERIOD, 20 * MS);
        assert_eq!(out[0], 960.0, "no frame repeated or lost");
        // A flush forgets a replacement the callback hasn't applied.
        rig.feeder.replace_queued(frames(1000), &new[..20]).unwrap();
        rig.feeder.flush_to(Time::from_secs_int(5));
        rig.last = Time::ZERO;
        assert_eq!(rig.push(Time::from_secs_int(5), 480, 0.5), 480);
        let out = rig.period(40 * MS, PERIOD, 20 * MS);
        assert!(out.iter().all(|&s| s == 0.5));
    }

    /// Interleaved stereo samples for frames `first..first + n`, each holding its frame number.
    fn numbered(first: usize, n: usize) -> Vec<f32> {
        (first..first + n)
            .flat_map(|f| [f as f32, f as f32])
            .collect()
    }

    #[test]
    fn a_replacement_shorter_than_what_the_device_played_stays_in_step() {
        // A 100 ms ring. The device has read 1440 frames; the ring is topped up again, so only
        // 440 frames of the new audio fit, fewer than the 1440 the device already played.
        let mut rig = Rig::new(4800);
        rig.push(Time::ZERO, 4800, 0.1);
        rig.feeder.set_playing(true);
        for p in 0..3u64 {
            rig.period(p * 10 * MS, PERIOD, 20 * MS);
        }
        rig.push(frames(4800), 1000, 0.1);
        let new = numbered(0, 4800);
        assert_eq!(rig.feeder.replace_queued(Time::ZERO, &new).unwrap(), 440);
        // Old audio and all 440 new frames dropped; 1000 more are owed, so the period pads.
        let out = rig.period(30 * MS, PERIOD, 20 * MS);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(rig.feeder.push(frames(440), &new[440 * 2..]).unwrap(), 4360);
        // The owed frames go as they arrive: playback continues right after the device's last.
        let out = rig.period(40 * MS, PERIOD, 20 * MS);
        assert_eq!(out[0], 1440.0, "in step with the frames played");
        assert!(
            out.chunks(2)
                .enumerate()
                .all(|(i, s)| s == [(1440 + i) as f32; 2])
        );
        assert_eq!(rig.feeder.buffered_frames(), 4360 - 1000 - PERIOD);
        assert_eq!(rig.feeder.shared.underruns(), (1, PERIOD as u64));
        rig.now(45 * MS);
        rig.now(75 * MS);
    }

    #[test]
    fn the_callback_never_plays_a_replacement_before_its_marker() {
        let mut rig = Rig::new(RATE as usize);
        rig.push(Time::ZERO, 960, 0.25);
        rig.feeder.set_playing(true);
        rig.period(0, PERIOD, 20 * MS);
        // The new audio is in the ring, its marker not published yet.
        let (marker, taken) = rig
            .feeder
            .stage_replacement(frames(240), &numbered(240, 2000))
            .unwrap()
            .unwrap();
        assert_eq!(taken, 2000);
        let out = rig.period(10 * MS, PERIOD, 20 * MS);
        assert!(out.iter().all(|&s| s == 0.25), "the old audio plays out");
        // Out of old audio: silence, not the new audio from frame 240 (a repeat).
        let out = rig.period(20 * MS, PERIOD, 20 * MS);
        assert!(out.iter().all(|&s| s == 0.0), "{:?}", &out[..4]);
        rig.feeder.publish_replacement(marker);
        let out = rig.period(30 * MS, PERIOD, 20 * MS);
        assert_eq!(out[0], 960.0, "the frame after the device's last");
    }

    #[test]
    fn replacements_racing_the_callback_keep_every_frame_in_order() {
        // Real threads: a fake device renders periods of random length as fast as it can
        // while this thread replaces the queued audio again and again from just behind the
        // device's position and tops the ring up. Every sample holds its frame number (plus
        // one; zero is padding), so the device checks that each frame it plays is exactly the
        // one after the last, across every seam, whatever the interleaving.
        const RING: usize = 4096;
        const WRAP: u64 = 1 << 22; // frame numbers stay exact in f32
        let value = |f: u64| ((f % WRAP) + 1) as f32;
        let clock = Arc::new(ClockCore::new(Time::ZERO, 1));
        let mut feeder = Feeder::new(FORMAT, RING, clock, Time::ZERO);
        feeder.set_playing(true);
        let shared = feeder.shared().clone();
        let played = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let device = {
            let (played, stop) = (played.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut seed = 0x9e37_79b9_7f4a_7c15u64;
                let mut out = vec![0.0f32; 2 * 512];
                let (mut next, mut padded) = (0u64, 0u64);
                while !stop.load(Ordering::Acquire) {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let out = &mut out[..2 * (32 + (seed % 480) as usize)];
                    shared.render(out, MS);
                    for f in out.as_chunks::<2>().0 {
                        if f[0] == 0.0 {
                            padded += 1;
                            continue;
                        }
                        assert_eq!(*f, [value(next); 2], "after frame {next}");
                        next += 1;
                    }
                    played.store(next, Ordering::Release);
                }
                (next, padded)
            })
        };
        let fill = |buf: &mut Vec<f32>, first: u64, n: u64| {
            buf.clear();
            buf.extend((first..first + n).flat_map(|f| [value(f); 2]));
        };
        let (mut next, mut replaced, mut seed) = (0u64, 0u32, 0x2545_f491_4f6c_dd1du64);
        let mut buf = Vec::new();
        let started = std::time::Instant::now();
        while replaced < 3000 && started.elapsed() < std::time::Duration::from_secs(10) {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            if seed % 3 != 0 {
                fill(&mut buf, next, feeder.space_frames() as u64);
                next += feeder.push(frames(next as i64), &buf).unwrap() as u64;
            }
            // From up to 30 ms behind what the device has played (the clock lags the device),
            // a replacement of up to two rings: often more than fits.
            let at = played.load(Ordering::Acquire).saturating_sub(seed % 1440);
            fill(&mut buf, at, 1 + (seed >> 16) % (2 * RING as u64));
            let taken = feeder.replace_queued(frames(at as i64), &buf).unwrap() as u64;
            if taken > 0 {
                next = at + taken;
                replaced += 1;
            }
            std::thread::yield_now();
        }
        stop.store(true, Ordering::Release);
        let (played, padded) = device.join().unwrap();
        assert!(replaced >= 100, "only {replaced} replacements");
        assert!(
            played > 20 * RING as u64,
            "played {played} frames, {padded} padded"
        );
    }

    #[test]
    fn flush_while_paused_moves_the_held_clock() {
        let mut rig = Rig::new(RATE as usize);
        rig.at(5 * MS);
        rig.feeder.flush_to(Time::from_secs_int(3));
        assert_eq!(rig.now(5 * MS), Time::from_secs_int(3));
        assert_eq!(rig.now(500 * MS), Time::from_secs_int(3));
        assert!(!rig.feeder.shared.clock.is_running());
    }

    #[test]
    fn gaps_are_silent_and_overlaps_are_skipped() {
        let mut rig = Rig::new(RATE as usize);
        assert_eq!(rig.push(Time::ZERO, 100, 0.1), 100);
        assert_eq!(rig.push(frames(150), 100, 0.2), 100);
        // Starts 10 frames before the buffered end: those 10 are skipped.
        assert_eq!(rig.push(frames(240), 20, 0.3), 20);
        // Entirely before the buffered end: all consumed, nothing written.
        assert_eq!(rig.push(frames(0), 50, 0.9), 50);
        assert_eq!(rig.feeder.buffered_frames(), 260);

        rig.feeder.set_playing(true);
        let out = rig.period(0, 260, MS);
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        assert!(left[..100].iter().all(|&s| s == 0.1));
        assert!(left[100..150].iter().all(|&s| s == 0.0));
        assert!(left[150..250].iter().all(|&s| s == 0.2));
        assert!(left[250..].iter().all(|&s| s == 0.3));
    }

    #[test]
    fn push_stops_when_full_and_resumes_after_a_gap_fill() {
        let mut rig = Rig::new(1000);
        assert_eq!(rig.push(Time::ZERO, 1500, 0.1), 1000);
        assert_eq!(rig.feeder.space_frames(), 0);
        assert_eq!(rig.push(frames(1000), 10, 0.1), 0);
        rig.feeder.set_playing(true);
        rig.period(0, 400, MS);
        assert_eq!(rig.push(frames(1000), 500, 0.1), 400);
        // A gap bigger than the free space fills what it can and consumes nothing yet.
        rig.period(10 * MS, 300, MS);
        assert_eq!(rig.push(frames(2000), 10, 0.1), 0);
        assert_eq!(rig.feeder.next_time(), frames(1700));
        assert_eq!(
            rig.feeder
                .push(Time::ZERO, &[0.0; 3])
                .unwrap_err()
                .to_string(),
            "3 samples is not a whole number of 2-channel frames"
        );
    }

    #[test]
    fn converts_to_integer_device_formats() {
        let rig = Rig::new(1000);
        let mut feeder = rig.feeder;
        feeder.push(Time::ZERO, &[0.5, -0.5, 1.0, -1.0]).unwrap();
        feeder.set_playing(true);
        let mut out = [7i16; 6];
        feeder.shared.render(&mut out, MS);
        assert_eq!(out, [16384, -16384, i16::MAX, i16::MIN, 0, 0]);
        let mut out = [7u16; 2];
        feeder.shared.render(&mut out, MS);
        assert_eq!(out, [32768, 32768]);
    }

    #[test]
    fn finish_runs_dry_without_underruns() {
        let mut rig = Rig::new(1000);
        rig.push(Time::ZERO, 100, 0.1);
        rig.feeder.finish();
        rig.feeder.set_playing(true);
        rig.period(0, PERIOD, MS);
        rig.period(10 * MS, PERIOD, MS);
        assert_eq!(rig.feeder.shared.underruns(), (0, 0));
        // Pushing again re-arms underrun counting.
        rig.push(frames(100), 100, 0.1);
        rig.period(20 * MS, PERIOD, MS);
        assert_eq!(rig.feeder.shared.underruns(), (1, 380));
    }

    #[test]
    fn jittery_callbacks_keep_the_clock_close_and_monotonic() {
        let mut rig = Rig::new(RATE as usize * 2);
        rig.push(Time::ZERO, 90_000, 0.0);
        rig.feeder.set_playing(true);
        // A cheap deterministic generator: no extra test dependencies.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move |range: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % range
        };
        let device_latency = 30 * MS;
        let mut worst = Time::ZERO;
        for p in 0..180u64 {
            // The device asks for frame p * 480, heard at exactly 10p ms + latency. The
            // callback runs up to 3 ms late, and its latency report is off by up to ±20 µs.
            let heard_ns = p * 10 * MS + device_latency;
            let callback_ns = p * 10 * MS + rand(3 * MS);
            let noise = rand(40_000) as i64 - 20_000;
            let latency = (heard_ns as i64 - callback_ns as i64 + noise) as u64;
            rig.period(callback_ns, PERIOD, latency);
            // Readings before the next period, in time order.
            let mut offsets = [0; 4].map(|_: u64| rand(10 * MS - 3 * MS));
            offsets.sort_unstable();
            for offset in offsets {
                let now = callback_ns + offset;
                let got = rig.now(now);
                let truth = Time::from_seconds(Rational::new(
                    (now as i64 - device_latency as i64).max(0),
                    1_000_000_000,
                ));
                worst = worst.max((got - truth).abs());
            }
        }
        assert!(worst <= us(45), "worst error {worst:?}");
    }

    #[test]
    fn concurrent_reader_never_sees_the_clock_step_back() {
        // Real time, real threads: a fake device thread renders 1 ms periods while a reader
        // hammers the clock. The device plays at the sample rate whatever the thread's timer
        // resolution (sleeps can last 15.6 ms on Windows): each wakeup renders every period
        // due in the next 30 ms, with the latency until it is heard, like a real device queue.
        let clock = Arc::new(ClockCore::new(Time::ZERO, 1));
        let mut feeder = Feeder::new(FORMAT, RATE as usize, clock.clone(), Time::ZERO);
        feeder.push(Time::ZERO, &vec![0.0; 48_000 * 2]).unwrap();
        feeder.set_playing(true);
        let shared = feeder.shared().clone();
        let stop = Arc::new(AtomicBool::new(false));
        let device = {
            let stop = stop.clone();
            let clock = clock.clone();
            std::thread::spawn(move || {
                const QUEUE_NS: u64 = 30 * MS;
                let mut out = vec![0.0f32; 96];
                let start = clock.now_ns();
                let mut rendered = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let now = clock.now_ns();
                    loop {
                        let heard = start + QUEUE_NS + rendered * 1_000_000_000 / u64::from(RATE);
                        if heard > now + QUEUE_NS {
                            break;
                        }
                        shared.render(&mut out, heard.saturating_sub(now));
                        rendered += (out.len() / 2) as u64;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            })
        };
        let mut last = Time::ZERO;
        let start = std::time::Instant::now();
        let mut reads = 0u64;
        // At least 150 ms, and on a loaded machine until the clock has clearly moved.
        while start.elapsed() < std::time::Duration::from_millis(150)
            || (last <= ms(50) && start.elapsed() < std::time::Duration::from_secs(3))
        {
            let t = clock.now();
            assert!(t >= last, "{last:?} -> {t:?}");
            last = t;
            reads += 1;
        }
        stop.store(true, Ordering::Relaxed);
        device.join().unwrap();
        assert!(
            last > ms(50),
            "clock barely moved: {last:?} after {reads} reads"
        );
    }

    #[test]
    fn line_lo_is_the_previous_position() {
        // After an underrun the new anchor lies in the future; readers hold at the last
        // real frame instead of extrapolating back.
        let line = Line {
            anchor_ns: 100 * MS,
            anchor_pos: 4800 * SUBFRAMES,
            lo: 4800 * SUBFRAMES,
            hi: 5280 * SUBFRAMES,
            ..Line::held(Time::ZERO, i64::from(RATE) * SUBFRAMES, 0, 0, true)
        };
        assert_eq!(line.position_at(90 * MS), 4800 * SUBFRAMES);
    }

    trait AbsLe {
        fn abs(self) -> Time;
        fn abs_le(self, bound: Time) -> bool;
    }

    impl AbsLe for Time {
        fn abs(self) -> Time {
            if self.is_negative() { -self } else { self }
        }
        fn abs_le(self, bound: Time) -> bool {
            AbsLe::abs(self) <= bound
        }
    }
}
