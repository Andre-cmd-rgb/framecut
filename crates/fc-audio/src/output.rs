//! The device output, through cpal.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use fc_core::{Rational, Time};
use fc_media::{AudioBlock, AudioFormat};

use crate::clock::{AudioClock, ClockCore, SUBFRAMES};
use crate::feed::{Callback, Feeder, Shared};
use crate::ring::MAX_FRAMES;
use crate::{AudioError, OutputStatus};

/// Called from the audio system's own thread when the stream's status changes. Keep it short
/// and non-blocking: send a message or set a flag.
pub type StatusCallback = Arc<dyn Fn(OutputStatus) + Send + Sync>;

/// How to open an [`AudioOutput`].
#[derive(Clone)]
pub struct OutputOptions {
    /// The most audio the ring holds ahead of the device. The feeder keeps it topped up;
    /// [`AudioOutput::push`] accepts no more than this. At most 2^22 frames (87 s at 48 kHz).
    /// For a device that takes a lot at once it is raised to four of its periods.
    pub max_buffered: Duration,
    /// Frames per device period, or `None` for the device's default. Smaller periods lower
    /// latency and cost more wakeups.
    pub period_frames: Option<u32>,
    /// Told when the stream reports a problem (for example the default device changed), so
    /// the engine can [`AudioOutput::reopen`] without polling.
    pub on_status: Option<StatusCallback>,
}

impl Default for OutputOptions {
    fn default() -> Self {
        OutputOptions {
            max_buffered: Duration::from_millis(500),
            period_frames: None,
            on_status: None,
        }
    }
}

impl fmt::Debug for OutputOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputOptions")
            .field("max_buffered", &self.max_buffered)
            .field("period_frames", &self.period_frames)
            .field("on_status", &self.on_status.as_ref().map(|_| "set"))
            .finish()
    }
}

/// Underrun counts since the stream was opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Underruns {
    /// Device periods that were padded with silence while playing.
    pub events: u64,
    /// Silent frames padded in total.
    pub frames: u64,
    /// Underruns the device itself reported, below this crate's ring.
    pub device: u64,
    /// Periods played silent because the feeder changed the queue at the very instant the
    /// callback read it, again on every retry. Nothing is locked, so this stays at zero in
    /// practice. Not underruns: nothing ran dry.
    pub contended: u64,
}

/// The queue holds at least this many device periods, so it can be topped up between two of
/// them whatever their size.
const MIN_PERIODS: usize = 4;

/// Finds the device to open: the system's default output, or a made-up one in tests.
type FindDevice = Box<dyn Fn() -> Option<cpal::Device> + Send>;

/// One device stream.
struct Device {
    name: String,
    sample_format: SampleFormat,
    /// `None` once it was closed: to make room for another that then didn't open, or because
    /// the device can't pause.
    stream: Option<cpal::Stream>,
    feeder: Feeder,
    /// Frames the device takes at a time, if it says.
    period: Option<usize>,
}

/// Audio output on the system's default device, and the producer that feeds it.
///
/// One feeding thread owns this (it is `Send`): it pushes audio, and plays, pauses and
/// flushes. Other threads follow playback through [`AudioOutput::clock`]. The device stream
/// is paused whenever playback is, so an idle output costs nothing.
pub struct AudioOutput {
    options: OutputOptions,
    find: FindDevice,
    clock: Arc<ClockCore>,
    device: Device,
}

impl fmt::Debug for AudioOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioOutput")
            .field("device", &self.device.name)
            .field("format", &self.format())
            .field("sample_format", &self.device.sample_format)
            .field("feeder", &self.device.feeder)
            .field("status", &self.status())
            .finish()
    }
}

impl AudioOutput {
    /// Opens the default output device at its own rate and channel count, paused, with the
    /// clock held at zero. Returns [`AudioError::NoDevice`] if there is no output device.
    pub fn open_default(options: OutputOptions) -> Result<AudioOutput, AudioError> {
        AudioOutput::open(
            options,
            Box::new(|| cpal::default_host().default_output_device()),
        )
    }

    fn open(options: OutputOptions, find: FindDevice) -> Result<AudioOutput, AudioError> {
        // Placeholder rate; `Feeder::new` sets the device's.
        let clock = Arc::new(ClockCore::new(Time::ZERO, 48_000 * SUBFRAMES));
        let device = Device::open(&find, &options, &clock, Time::ZERO)?;
        Ok(AudioOutput {
            options,
            find,
            clock,
            device,
        })
    }

    /// Closes the current stream and opens the default device again, for example after the
    /// default device changed or was unplugged. The clock keeps its handles and holds at the
    /// current time. The new stream is paused and empty, and its format may differ: check
    /// the returned format, reopen decoders if it changed, refill, then play.
    ///
    /// If there is no device to open, the old stream stays, paused with its queued audio, and
    /// the clock holds at the same time and follows it again once it plays. If there is one
    /// but it doesn't open, the old stream is closed and it is tried again: some devices take
    /// one stream at a time. Should that fail too, the output needs another reopen.
    pub fn reopen(&mut self) -> Result<AudioFormat, AudioError> {
        let at = self.clock.now();
        self.device.feeder.set_playing(false);
        if let Some(stream) = &self.device.stream {
            // A dead stream may refuse to pause; it is dropped below either way.
            let _ = stream.pause();
        }
        let (options, clock, find) = (&self.options, &self.clock, &self.find);
        let Device { feeder, stream, .. } = &mut self.device;
        self.device = feeder.reopen_with(|| match Device::open(find, options, clock, at) {
            Err(e) if !matches!(e, AudioError::NoDevice) && stream.take().is_some() => {
                Device::open(find, options, clock, at)
            }
            opened => opened,
        })?;
        Ok(self.format())
    }

    /// The format to ask decoders for: the device's rate and channel count, interleaved
    /// `f32`.
    pub fn format(&self) -> AudioFormat {
        self.device.feeder.format()
    }

    /// The device's name, for logs and traces.
    pub fn device_name(&self) -> &str {
        &self.device.name
    }

    /// The device's native sample type, for traces. Conversion from `f32` happens in the
    /// callback if it is not `f32`.
    pub fn device_sample_format(&self) -> String {
        self.device.sample_format.to_string()
    }

    /// A handle to the playback clock. Valid for the life of this output, across reopens.
    pub fn clock(&self) -> AudioClock {
        AudioClock::new(Arc::clone(&self.clock))
    }

    /// The stream's health. If [`OutputStatus::needs_reopen`], call [`AudioOutput::reopen`].
    pub fn status(&self) -> OutputStatus {
        let status = self.shared().status();
        if self.device.stream.is_none() && !status.needs_reopen() {
            return OutputStatus::Invalidated;
        }
        status
    }

    fn shared(&self) -> &Shared {
        self.device.feeder.shared()
    }

    /// Starts playback. The clock holds at its current time until the first pushed frame is
    /// heard, then advances with the audio. Push some audio first to avoid an underrun.
    ///
    /// A stream that doesn't start counts as failed: reopen it.
    pub fn play(&mut self) -> Result<(), AudioError> {
        let status = self.status();
        if status.needs_reopen() {
            return Err(AudioError::NeedsReopen(status));
        }
        let Some(stream) = &self.device.stream else {
            return Err(AudioError::NeedsReopen(status));
        };
        self.device.feeder.set_playing(true);
        if let Err(e) = stream.play() {
            self.device.feeder.set_playing(false);
            self.shared().report(OutputStatus::Failed);
            return Err(AudioError::device(e));
        }
        Ok(())
    }

    /// Pauses the device stream and freezes the clock. Buffered audio is kept, so `play`
    /// resumes where it stopped.
    ///
    /// A stream that can't pause would go on asking for silence many times a second, so it is
    /// closed instead, and must be reopened to play again.
    pub fn pause(&mut self) -> Result<(), AudioError> {
        self.device.feeder.set_playing(false);
        let Some(stream) = &self.device.stream else {
            return Ok(());
        };
        match stream.pause() {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == cpal::ErrorKind::UnsupportedOperation => {
                self.device.stream = None;
                Ok(())
            }
            Err(e) => Err(AudioError::device(e)),
        }
    }

    pub fn is_playing(&self) -> bool {
        self.device.feeder.is_playing()
    }

    /// Drops all buffered audio and restarts the clock at `time`, for seeks. Push audio from
    /// `time` next. While playing, the clock holds at `time` until that audio is heard.
    ///
    /// Never waits for the device: the clock holds at `time` at once, and the queued audio
    /// the device hasn't taken yet is dropped at once, so after a seek while paused the
    /// whole queue is free for the new audio.
    pub fn flush_to(&mut self, time: Time) {
        self.device.feeder.flush_to(time);
    }

    /// Renames every instant by `by`: from now on the clock reads that much later (earlier if
    /// negative), and the queued audio stands for times that much later. Nothing else
    /// changes: the sound plays on and the clock keeps running. For taking over from another
    /// clock: start on silence, wait until this clock moves, then shift it onto the other.
    pub fn shift(&mut self, by: Time) {
        self.device.feeder.shift(by);
    }

    /// Queues interleaved samples in [`AudioOutput::format`] whose first frame plays at
    /// timeline time `start`, and returns how many frames were consumed.
    ///
    /// Frames that overlap audio already queued are skipped, and a gap before `start` is
    /// filled with silence. When the buffer is full, fewer frames are consumed; push the rest
    /// later from `start + consumed`. Never blocks.
    pub fn push(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        self.device.feeder.push(start, samples)
    }

    /// Replaces the audio queued ahead of the device with `samples` (interleaved, in
    /// [`AudioOutput::format`], first frame at timeline time `start`), for an edit during
    /// playback. Unlike [`AudioOutput::flush_to`] the clock keeps running: what the device
    /// already has plays out, and the next period continues with the new audio at the same
    /// timeline time, so video never waits.
    ///
    /// No lock is taken: the new audio goes into the queue behind the old, and the device
    /// callback drops the old when it next runs. `start` should be at or before the clock's
    /// time (the device reads ahead of what is heard); new frames for times the device has
    /// already played are dropped too. Returns how many frames were taken; when the queue is
    /// full that is fewer, and the rest is pushed later from `start + taken`.
    pub fn replace_queued(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        self.device.feeder.replace_queued(start, samples)
    }

    /// Queues a decoded block. Its format must match [`AudioOutput::format`].
    pub fn push_block(&mut self, block: &AudioBlock) -> Result<usize, AudioError> {
        if block.format != self.format() {
            return Err(AudioError::FormatMismatch {
                expected: self.format(),
                got: block.format,
            });
        }
        self.push(block.start, &block.samples)
    }

    /// Declares that no more audio follows until the next push or flush, so the output
    /// running dry is not counted as an underrun. The clock holds at the end of the audio.
    pub fn finish(&mut self) {
        self.device.feeder.finish();
    }

    /// Audio queued ahead of the device, exactly.
    pub fn buffered(&self) -> Time {
        self.frames_to_time(self.device.feeder.buffered_frames())
    }

    /// Audio that still fits in the queue.
    pub fn space(&self) -> Time {
        self.frames_to_time(self.device.feeder.space_frames())
    }

    /// The queue's size: [`OutputOptions::max_buffered`] rounded to whole frames.
    pub fn capacity(&self) -> Time {
        self.frames_to_time(self.device.feeder.capacity_frames())
    }

    /// The timeline time of the next frame the output expects: where to continue decoding.
    pub fn next_time(&self) -> Time {
        self.device.feeder.next_time()
    }

    fn frames_to_time(&self, frames: usize) -> Time {
        Time::from_seconds(Rational::new(
            frames as i64,
            i64::from(self.format().sample_rate),
        ))
    }

    pub fn underruns(&self) -> Underruns {
        let (events, frames) = self.shared().underruns();
        Underruns {
            events,
            frames,
            device: self.shared().device_xruns(),
            contended: self.shared().contended(),
        }
    }

    /// How far ahead of the speaker the device's last period was written: the output
    /// latency the clock compensates for. `None` until the first period.
    pub fn output_latency(&self) -> Option<Duration> {
        self.shared().latency_ns().map(Duration::from_nanos)
    }

    /// How much the device takes at a time, if it says. The queue must hold more than this
    /// whenever the device asks.
    pub fn period(&self) -> Option<Time> {
        self.device.period.map(|frames| self.frames_to_time(frames))
    }

    /// Device periods rendered since the stream opened. Stops increasing while paused.
    pub fn periods(&self) -> u64 {
        self.shared().callbacks()
    }
}

impl Device {
    fn open(
        find: &FindDevice,
        options: &OutputOptions,
        clock: &Arc<ClockCore>,
        at: Time,
    ) -> Result<Device, AudioError> {
        let device = find().ok_or(AudioError::NoDevice)?;
        let name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "unknown device".to_owned());
        let (mut config, sample_format) = choose_config(&device)?;
        if let Some(frames) = options.period_frames {
            config.buffer_size = cpal::BufferSize::Fixed(frames);
        }
        let format = AudioFormat {
            sample_rate: config.sample_rate,
            channels: config.channels,
        };
        if format.sample_rate == 0 || format.channels == 0 {
            return Err(AudioError::Device(format!("device reports {format:?}")));
        }
        let mut capacity = (options.max_buffered.as_nanos() * u128::from(format.sample_rate)
            / 1_000_000_000)
            .max(1) as usize;
        loop {
            let (feeder, callback) = Feeder::new(format, capacity, Arc::clone(clock), at);
            let shared = Arc::clone(feeder.shared());
            let stream = start(&device, config, sample_format, callback, shared, options)?;
            // Only an open stream says how much it takes at a time.
            let period = stream.buffer_size().ok().map(|p| p as usize);
            let period = period.filter(|p| *p > 0);
            let needed = period.unwrap_or(0).saturating_mul(MIN_PERIODS);
            if needed <= capacity || needed > MAX_FRAMES {
                return Ok(Device {
                    name,
                    sample_format,
                    stream: Some(stream),
                    feeder,
                    period,
                });
            }
            // Again with a longer queue.
            capacity = needed;
        }
    }
}

/// The device's default (native) rate and channel count, as `f32` if the device takes it.
fn choose_config(device: &cpal::Device) -> Result<(cpal::StreamConfig, SampleFormat), AudioError> {
    let default = device.default_output_config().map_err(AudioError::device)?;
    if default.sample_format() == SampleFormat::F32 {
        return Ok((default.config(), SampleFormat::F32));
    }
    let same_shape_f32 = device
        .supported_output_configs()
        .ok()
        .and_then(|mut ranges| {
            ranges.find_map(|r| {
                (r.sample_format() == SampleFormat::F32 && r.channels() == default.channels())
                    .then(|| r.try_with_sample_rate(default.sample_rate()))
                    .flatten()
            })
        });
    Ok(match same_shape_f32 {
        Some(f32_config) => (f32_config.config(), SampleFormat::F32),
        None => (default.config(), default.sample_format()),
    })
}

fn start(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    sample_format: SampleFormat,
    callback: Callback,
    shared: Arc<Shared>,
    options: &OutputOptions,
) -> Result<cpal::Stream, AudioError> {
    match sample_format {
        SampleFormat::F32 => build::<f32>(device, config, callback, shared, options),
        SampleFormat::F64 => build::<f64>(device, config, callback, shared, options),
        SampleFormat::I8 => build::<i8>(device, config, callback, shared, options),
        SampleFormat::I16 => build::<i16>(device, config, callback, shared, options),
        SampleFormat::I24 => build::<cpal::I24>(device, config, callback, shared, options),
        SampleFormat::I32 => build::<i32>(device, config, callback, shared, options),
        SampleFormat::I64 => build::<i64>(device, config, callback, shared, options),
        SampleFormat::U8 => build::<u8>(device, config, callback, shared, options),
        SampleFormat::U16 => build::<u16>(device, config, callback, shared, options),
        SampleFormat::U24 => build::<cpal::U24>(device, config, callback, shared, options),
        SampleFormat::U32 => build::<u32>(device, config, callback, shared, options),
        SampleFormat::U64 => build::<u64>(device, config, callback, shared, options),
        other => Err(AudioError::UnsupportedSampleFormat(other.to_string())),
    }
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut callback: Callback,
    shared: Arc<Shared>,
    options: &OutputOptions,
) -> Result<cpal::Stream, AudioError>
where
    T: SizedSample + FromSample<f32>,
{
    let on_status = options.on_status.clone();
    let stream = device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                let ts = info.timestamp();
                let latency = ts.playback.duration_since(ts.callback);
                let latency_ns = u64::try_from(latency.as_nanos()).unwrap_or(u64::MAX);
                callback.render(data, latency_ns);
            },
            move |err: cpal::Error| {
                let status = match err.kind() {
                    cpal::ErrorKind::Xrun => {
                        shared.count_device_xrun();
                        return;
                    }
                    // Informational: the stream keeps running at normal priority.
                    cpal::ErrorKind::RealtimeDenied => return,
                    cpal::ErrorKind::DeviceChanged => OutputStatus::Rerouted,
                    cpal::ErrorKind::DeviceNotAvailable => OutputStatus::DeviceLost,
                    cpal::ErrorKind::StreamInvalidated => OutputStatus::Invalidated,
                    _ => OutputStatus::Failed,
                };
                let (before, now) = shared.report(status);
                if now != before
                    && let Some(callback) = &on_status
                {
                    callback(now);
                }
            },
            None,
        )
        .map_err(AudioError::device)?;
    Ok(stream)
}

#[cfg(test)]
mod tests;
