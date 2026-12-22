//! The sample ring between the feeding thread and the device callback, the commands between
//! them, and the callback itself as a plain struct ([`Callback`]) that tests drive with a
//! fake device.
//!
//! Positions are counted in device sample frames after the clock base (the time given to the
//! last flush). The feeder writes frames in timeline order; the callback counts the real
//! frames it hands to the device and publishes, once per period, where those frames will be
//! heard.
//!
//! # No lock
//!
//! The callback owns its state, and neither side ever waits for the other:
//!
//! - Play, pause and flush publish a held clock at once, in a new clock generation, then a
//!   [`Command`] that the callback reads at the start of its next period. The callback tags
//!   its clock writes with the generation it read, so a period that raced a control call
//!   can never publish a stale position, and a paused device that never calls back is never
//!   waited for.
//! - A flush takes back the queued audio the callback hasn't claimed
//!   ([`RingWriter::retract`]), so a seek frees the whole ring for the new audio even while
//!   the device is paused.
//! - A replacement of queued audio (an edit while playing) goes into the ring behind the old,
//!   then a marker says where it starts, and the callback drops the old audio when it sees
//!   the marker. A fence, published before the new samples, keeps the callback out of them
//!   until then, so nothing plays twice.
//!
//! Each period the callback reads the ring, then the commands, works out what to drop and
//! what to play, and claims exactly that with one compare-and-swap that fails if the feeder
//! touched the ring meanwhile; then it simply reads again. The feeder publishes commands
//! before the samples they describe, so samples are never seen without their command.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering, fence};

use cpal::{FromSample, Sample};
use fc_core::{Rounding, Time, TimeBase};
use fc_media::AudioFormat;

use crate::clock::{ClockCore, Line, SUBFRAMES};
use crate::ring::{RingReader, RingWriter, ring};
use crate::{AudioError, OutputStatus};

/// Periods to wait for consistent device timestamps after `play` before trusting them anyway.
const MAX_SETTLE_PERIODS: u32 = 8;

/// Reads of the ring and commands a period may take. Each retry means the feeder changed
/// them in that very instant, so a period runs out of tries practically never; it is then
/// silent and counted as contended.
const MAX_TRIES: u32 = 8;

const NANOS: i128 = 1_000_000_000;

/// What the feeder asks of the callback. The counters only grow, so the callback notices
/// every change even when several land between two of its periods.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Command {
    /// The clock generation of the latest control call; the callback's clock writes carry it.
    generation: u64,
    playing: bool,
    /// Calls to play. Each restarts the device, whose timing then settles again.
    plays: u64,
    /// Flushes. Each restarts the count of frames after the clock base.
    flushes: u64,
    /// Replacements published before the latest flush: their audio went with it.
    flush_swaps: u64,
    /// Replacements published.
    swaps: u64,
    /// Where the latest replacement starts in the ring, and its first frame after the base.
    swap_pos: u64,
    swap_frame: i64,
    /// Replacements staged: one more than `swaps` while a replacement's samples go in.
    staged: u64,
    /// Where the staged replacement starts in the ring.
    fence: u64,
}

const COMMAND_WORDS: usize = 10;

impl Command {
    fn to_words(self) -> [u64; COMMAND_WORDS] {
        [
            self.generation,
            u64::from(self.playing),
            self.plays,
            self.flushes,
            self.flush_swaps,
            self.swaps,
            self.swap_pos,
            self.swap_frame as u64,
            self.staged,
            self.fence,
        ]
    }

    fn from_words(w: [u64; COMMAND_WORDS]) -> Command {
        Command {
            generation: w[0],
            playing: w[1] != 0,
            plays: w[2],
            flushes: w[3],
            flush_swaps: w[4],
            swaps: w[5],
            swap_pos: w[6],
            swap_frame: w[7] as i64,
            staged: w[8],
            fence: w[9],
        }
    }
}

/// The latest [`Command`]: written only by the feeder, read by the callback without
/// waiting (a seqlock with a single writer).
struct Commands {
    seq: AtomicU64,
    words: [AtomicU64; COMMAND_WORDS],
}

impl Commands {
    fn new(command: Command) -> Commands {
        Commands {
            seq: AtomicU64::new(0),
            words: command.to_words().map(AtomicU64::new),
        }
    }

    /// Publishes `command`. Only the feeder calls this.
    fn publish(&self, command: Command) {
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        for (word, value) in self.words.iter().zip(command.to_words()) {
            word.store(value, Ordering::Relaxed);
        }
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// The latest command, or `None` if the feeder was publishing one just then.
    fn read(&self) -> Option<Command> {
        let s = self.seq.load(Ordering::Acquire);
        if s & 1 == 1 {
            return None;
        }
        let words = std::array::from_fn(|i| self.words[i].load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        (self.seq.load(Ordering::Relaxed) == s).then(|| Command::from_words(words))
    }
}

/// State shared by the feeder, the device callback and the error callback.
pub(crate) struct Shared {
    clock: Arc<ClockCore>,
    commands: Commands,
    /// Set by `finish`: running dry is expected, not an underrun.
    ending: AtomicBool,
    underrun_events: AtomicU64,
    underrun_frames: AtomicU64,
    callbacks: AtomicU64,
    latency_ns: AtomicU64,
    device_xruns: AtomicU64,
    /// Periods played silent because the feeder changed the ring in that very instant, on
    /// every try.
    contended: AtomicU64,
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

/// The callback's own state, changed only when a period commits.
#[derive(Debug, Clone, Copy)]
struct State {
    /// The last command applied, field by field.
    generation: u64,
    plays: u64,
    flushes: u64,
    swaps: u64,
    /// Real frames handed to the device since the clock base.
    frames_out: i64,
    /// Silent frames padded since the last real frame (an underrun in progress).
    pad_run: i64,
    /// Frames still to drop as they arrive: the device had already played further than an
    /// applied replacement reached (it didn't fit in the ring), and the frames after it come
    /// later through `push`. Dropping them keeps the ring in step with `frames_out`.
    owed: u64,
    /// All frames (real and padding) handed to the device since `play`.
    device_frames: i64,
    /// After `play`, some devices report positions before they have really started (WASAPI
    /// reports zero latency first). Until two periods agree on when the first frame is heard,
    /// the clock keeps holding instead of starting early and then stalling.
    settling: bool,
    settle_periods: u32,
    /// When the first frame since `play` is heard, by the previous period's report.
    last_origin_ns: i128,
}

impl State {
    fn new(command: &Command) -> State {
        State {
            generation: command.generation,
            plays: command.plays,
            flushes: command.flushes,
            swaps: command.swaps,
            frames_out: 0,
            pad_run: 0,
            owed: 0,
            device_frames: 0,
            settling: true,
            settle_periods: 0,
            last_origin_ns: 0,
        }
    }

    /// Applies the control calls in `command` that this state hasn't seen yet.
    fn follow(&mut self, command: &Command) {
        if command.generation != self.generation {
            self.generation = command.generation;
            self.pad_run = 0;
        }
        if command.plays != self.plays {
            self.plays = command.plays;
            self.device_frames = 0;
            self.settling = true;
            self.settle_periods = 0;
        }
        if command.flushes != self.flushes {
            self.flushes = command.flushes;
            self.frames_out = 0;
            self.owed = 0;
            // A replacement not applied yet referred to the old base; it went with it.
            self.swaps = command.flush_swaps;
        }
    }

    /// Whether this period's timing agrees with the previous one, so the device is running
    /// and its reports can drive the clock.
    fn settled(&mut self, audible_ns: u64, device_before: i64, frames: usize, rate: u32) -> bool {
        if !self.settling {
            return true;
        }
        let rate = i128::from(rate);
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

/// The device callback: the sole owner of the ring's reading side and of its own state.
pub(crate) struct Callback {
    shared: Arc<Shared>,
    reader: RingReader,
    channels: usize,
    sample_rate: u32,
    state: State,
}

impl fmt::Debug for Callback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Callback")
            .field("reader", &self.reader)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Callback {
    /// One device period: fills `out` (interleaved, any sample type) from the ring and
    /// publishes where its first frame will be heard. `latency_ns` is how long from now
    /// until the first frame of `out` reaches the speaker.
    ///
    /// Never allocates, blocks, decodes or logs.
    pub(crate) fn render<T>(&mut self, out: &mut [T], latency_ns: u64)
    where
        T: Sample + FromSample<f32>,
    {
        let shared = &*self.shared;
        let callback_ns = shared.clock.now_ns();
        shared.callbacks.fetch_add(1, Ordering::Relaxed);
        shared.latency_ns.store(latency_ns, Ordering::Relaxed);
        let channels = self.channels;
        let frames = out.len() / channels;

        for _ in 0..MAX_TRIES {
            // The ring first, then the commands: samples are published after the commands
            // that describe them, so whatever this sees of the ring, the commands cover.
            let snap = self.reader.snapshot();
            let Some(command) = shared.commands.read() else {
                continue;
            };
            let mut s = self.state;
            s.follow(&command);
            // Device streams pause asynchronously, so a period can arrive after `pause`.
            if !command.playing {
                self.state = s;
                out.fill(T::EQUILIBRIUM);
                return;
            }

            // The audio this period may use ends where the ring's does, or where a
            // replacement whose marker isn't out yet starts.
            let mut end = snap.tail;
            if command.staged != command.swaps {
                end = end.min(command.fence).max(snap.claim);
            }
            let mut pos = snap.claim;
            if command.swaps != s.swaps {
                // Drop the old audio queued before the replacement, then the replacement's
                // frames the device has already played; what of those hasn't arrived yet
                // is owed.
                s.swaps = command.swaps;
                pos = pos.max(command.swap_pos.min(end));
                let next = command
                    .swap_frame
                    .wrapping_add(pos.wrapping_sub(command.swap_pos) as i64);
                s.owed = s.frames_out.saturating_sub(next).max(0) as u64;
            }
            if s.owed > 0 {
                let dropped = s.owed.min(end - pos);
                pos += dropped;
                s.owed -= dropped;
            }
            let real = (frames as u64).min(end - pos) as usize;
            if !self.reader.claim(snap, pos + real as u64 - snap.claim) {
                // The feeder wrote, flushed or replaced in between: look again.
                continue;
            }
            let (a, b) = self.reader.claimed(pos, real);
            for (o, x) in out.iter_mut().zip(a.iter().chain(b)) {
                *o = T::from_sample(*x);
            }
            self.reader.release();
            out[real * channels..].fill(T::EQUILIBRIUM);
            self.commit(s, real, frames, callback_ns, latency_ns);
            return;
        }
        shared.contended.fetch_add(1, Ordering::Relaxed);
        out.fill(T::EQUILIBRIUM);
    }

    /// Counts a period that played `real` of `frames` frames and publishes the clock.
    fn commit(
        &mut self,
        mut s: State,
        real: usize,
        frames: usize,
        callback_ns: u64,
        latency_ns: u64,
    ) {
        let shared = &*self.shared;
        let start = s.frames_out;
        let pad_before = s.pad_run;
        let pad = (frames - real) as i64;
        let device_before = s.device_frames;
        s.frames_out += real as i64;
        s.device_frames += frames as i64;
        s.pad_run = if real > 0 { pad } else { pad_before + pad };
        if pad > 0 && !shared.ending.load(Ordering::Relaxed) {
            shared.underrun_events.fetch_add(1, Ordering::Relaxed);
            shared
                .underrun_frames
                .fetch_add(pad as u64, Ordering::Relaxed);
        }

        // Frame `start` is heard at `audible_ns`, and the speaker holds at `start + real`
        // once these frames have played. If silence was padded before this period, the
        // speaker held at `start` through it (see the clock module docs). The write carries
        // this period's generation: if a control call came in between, it is dropped and the
        // next period publishes again.
        let audible_ns = callback_ns.saturating_add(latency_ns);
        let settled = s.settled(audible_ns, device_before, frames, self.sample_rate);
        self.state = s;
        if !settled {
            return;
        }
        let end = (start + real as i64) * SUBFRAMES;
        shared.clock.try_update(s.generation, |cur, now| {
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
    }
}

/// Where a staged replacement starts: its ring position and its first frame after the base.
#[derive(Debug, Clone, Copy)]
struct Marker {
    pos: u64,
    frame: i64,
}

/// The feeding thread's side: pushes samples, and flushes, plays and pauses the callback.
pub(crate) struct Feeder {
    shared: Arc<Shared>,
    writer: RingWriter,
    format: AudioFormat,
    frame: TimeBase,
    /// The time of frame 0.
    base: Time,
    /// Frame index of the next sample to write.
    next_frame: i64,
    playing: bool,
    /// The command last published.
    command: Command,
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
    /// A paused feeder whose clock holds at `base`, and the callback it feeds. Resets `clock`
    /// to this stream's rate, in a new generation: a callback of an earlier stream on the
    /// same clock can no longer move it.
    pub(crate) fn new(
        format: AudioFormat,
        capacity_frames: usize,
        clock: Arc<ClockCore>,
        base: Time,
    ) -> (Feeder, Callback) {
        assert!(format.channels > 0 && format.sample_rate > 0, "{format:?}");
        let channels = usize::from(format.channels);
        let (writer, reader) = ring(capacity_frames.max(1), channels);
        let ticks_per_sec = i64::from(format.sample_rate) * SUBFRAMES;
        let generation = clock.control(|_, now| Line::held(base, ticks_per_sec, 0, now, false));
        let command = Command {
            generation,
            ..Command::default()
        };
        let shared = Arc::new(Shared {
            clock,
            commands: Commands::new(command),
            ending: AtomicBool::new(false),
            underrun_events: AtomicU64::new(0),
            underrun_frames: AtomicU64::new(0),
            callbacks: AtomicU64::new(0),
            latency_ns: AtomicU64::new(0),
            device_xruns: AtomicU64::new(0),
            contended: AtomicU64::new(0),
            status: AtomicU8::new(OutputStatus::Ok.to_u8()),
        });
        let callback = Callback {
            shared: Arc::clone(&shared),
            reader,
            channels,
            sample_rate: format.sample_rate,
            state: State::new(&command),
        };
        let feeder = Feeder {
            shared,
            writer,
            format,
            frame: TimeBase::new(1, i64::from(format.sample_rate)),
            base,
            next_frame: 0,
            playing: false,
            command,
        };
        (feeder, callback)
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
        self.writer.queued()
    }

    /// Frames that fit in the ring right now.
    pub(crate) fn space_frames(&self) -> usize {
        self.writer.space()
    }

    pub(crate) fn capacity_frames(&self) -> usize {
        self.writer.capacity()
    }

    /// The timeline time of the next frame the output expects.
    pub(crate) fn next_time(&self) -> Time {
        self.base + Time::from_ticks(self.next_frame, self.frame)
    }

    fn check_frames(&self, samples: &[f32]) -> Result<usize, AudioError> {
        let channels = self.channels();
        if samples.len().is_multiple_of(channels) {
            Ok(samples.len() / channels)
        } else {
            Err(AudioError::PartialFrame {
                len: samples.len(),
                channels: self.format.channels,
            })
        }
    }

    /// Writes `samples` (interleaved, starting at timeline time `start`) and returns how many
    /// of its frames were consumed: written, or skipped because they overlap audio already
    /// buffered. A gap before `start` is filled with silence first. Stops early when the ring
    /// is full; push the rest later from `start + consumed`.
    pub(crate) fn push(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        let frames = self.check_frames(samples)?;
        if frames == 0 {
            return Ok(0);
        }
        let at = self.frame_index(start);
        if at > self.next_frame {
            let gap = (at - self.next_frame) as u64;
            let fill = self
                .writer
                .write_silence(gap.min(usize::MAX as u64) as usize);
            self.wrote(fill);
            if (fill as u64) < gap {
                return Ok(0);
            }
        }
        let skip = if at < self.next_frame {
            ((self.next_frame - at) as u64).min(frames as u64) as usize
        } else {
            0
        };
        let channels = self.channels();
        let n = self.writer.write(&samples[skip * channels..]);
        self.wrote(n);
        Ok(skip + n)
    }

    fn wrote(&mut self, frames: usize) {
        if frames > 0 {
            self.next_frame += frames as i64;
            self.shared.ending.store(false, Ordering::Relaxed);
        }
    }

    fn publish(&self) {
        self.shared.commands.publish(self.command);
    }

    /// Drops all buffered audio and restarts the clock at `time`. While playing, the clock
    /// holds at `time` until the first new frame is heard. Never waits for the callback: the
    /// frames it hasn't claimed are taken back at once, and the clock is held in a new
    /// generation, so a period that raced this can't move it.
    pub(crate) fn flush_to(&mut self, time: Time) {
        self.writer.retract();
        self.base = time;
        self.next_frame = 0;
        self.shared.ending.store(false, Ordering::Relaxed);
        let ticks_per_sec = i64::from(self.format.sample_rate) * SUBFRAMES;
        let playing = self.playing;
        self.command.generation = self
            .shared
            .clock
            .control(|_, now| Line::held(time, ticks_per_sec, 0, now, playing));
        self.command.flushes += 1;
        self.command.flush_swaps = self.command.swaps;
        self.publish();
    }

    /// Renames every instant by `by`: the clock and the queued audio keep running as they
    /// are, only the timeline times they stand for change. Positions count from the base, so
    /// the callback doesn't notice.
    pub(crate) fn shift(&mut self, by: Time) {
        if let Ok(base) = self.base.checked_add(by) {
            self.base = base;
            self.shared.clock.shift(by);
        }
    }

    /// Replaces the audio queued ahead of the device with `samples` (interleaved, first frame
    /// at timeline time `start`), without touching the clock or waiting for the callback:
    /// frames the device already has play out, and its next period continues with the new
    /// audio at the same timeline time.
    ///
    /// The new audio goes into the ring after the old, then a marker says where it starts;
    /// the callback drops the old audio, and the new audio for frames it has already played,
    /// when it next runs. Until then it plays only old audio (a fence published before the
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
    /// the marker to publish (ring position and first frame) and the frames taken, or `None`
    /// if nothing fit.
    fn stage_replacement(
        &mut self,
        start: Time,
        samples: &[f32],
    ) -> Result<Option<(Marker, usize)>, AudioError> {
        let frames = self.check_frames(samples)?;
        let n = frames.min(self.writer.space());
        if n == 0 {
            return Ok(None);
        }
        let at = self.frame_index(start);
        let pos = self.writer.tail();
        // Before the samples: a callback that can see them can see this too.
        self.command.staged = self.command.swaps + 1;
        self.command.fence = pos;
        self.publish();
        let written = self.writer.write(&samples[..n * self.channels()]);
        debug_assert_eq!(written, n);
        self.next_frame = at + n as i64;
        self.shared.ending.store(false, Ordering::Relaxed);
        Ok(Some((Marker { pos, frame: at }, n)))
    }

    /// The second half: only now may the callback drop the old audio, the new being there.
    fn publish_replacement(&mut self, marker: Marker) {
        self.command.swaps = self.command.staged;
        self.command.swap_pos = marker.pos;
        self.command.swap_frame = marker.frame;
        self.publish();
    }

    /// Lets the callback consume audio (or not) and starts or freezes the clock. The device
    /// stream itself is started and paused by the caller. Never waits for the callback.
    pub(crate) fn set_playing(&mut self, playing: bool) {
        if playing == self.playing {
            return;
        }
        // Hold where we are. When playing, the next period moves the clock on from here.
        self.command.generation = self
            .shared
            .clock
            .control(|cur, now| cur.hold(cur.position_at(now), now, playing));
        self.command.playing = playing;
        if playing {
            self.command.plays += 1;
        }
        self.publish();
        self.playing = playing;
    }

    /// No more audio until the next push or flush: running dry is not an underrun.
    pub(crate) fn finish(&mut self) {
        self.shared.ending.store(true, Ordering::Relaxed);
    }

    /// Opens a new stream on this feeder's clock with `open` (which makes a new [`Feeder`]
    /// and so takes the clock over in a new generation). If `open` fails, this paused feeder
    /// takes the clock back as it was: held at the same position against its own base and
    /// rate, in a generation its callback follows. Without that, the clock would keep the
    /// abandoned stream's base and rate, and this stream's callback couldn't move it until
    /// the next play, pause or seek, and would then count from the wrong base.
    pub(crate) fn reopen_with<D>(
        &mut self,
        open: impl FnOnce() -> Result<D, AudioError>,
    ) -> Result<D, AudioError> {
        debug_assert!(!self.playing, "pause before reopening");
        let (line, _) = self.shared.clock.read();
        open().inspect_err(|_| {
            self.command.generation = self
                .shared
                .clock
                .control(|_, now| line.hold(line.position_at(now), now, false));
            self.publish();
        })
    }
}

#[cfg(test)]
mod tests;
