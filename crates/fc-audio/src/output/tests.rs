//! The output on a made-up device, through cpal: formats, periods, and everything a device
//! can refuse.

use std::sync::Mutex;

use cpal::{
    ChannelCount, Data, DeviceDescription, DeviceDescriptionBuilder, DeviceId, Error, ErrorKind,
    FrameCount, InputCallbackInfo, OutputCallbackInfo, OutputStreamTimestamp, StreamConfig,
    StreamInstant, SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange,
};

use super::*;
use crate::PlaybackClock;

type DataCallback = Box<dyn FnMut(&mut Data, &OutputCallbackInfo) + Send>;
type ErrorCallback = Box<dyn FnMut(Error) + Send>;

struct OpenStream {
    id: u32,
    format: SampleFormat,
    channels: ChannelCount,
    running: bool,
    data: DataCallback,
    error: ErrorCallback,
}

/// What the made-up device is like and what became of its streams.
struct Card {
    present: bool,
    channels: ChannelCount,
    rate: u32,
    /// Its own sample format, and the others it takes.
    own: SampleFormat,
    takes: Vec<SampleFormat>,
    period: Option<FrameCount>,
    /// Takes one stream at a time.
    exclusive: bool,
    can_pause: bool,
    /// Streams that open but don't start.
    refuse_play: bool,
    /// Streams don't open.
    refuse_open: bool,
    streams: Vec<OpenStream>,
    opened: u32,
}

#[derive(Clone)]
struct FakeDevice(Arc<Mutex<Card>>);

struct FakeStream {
    card: Arc<Mutex<Card>>,
    id: u32,
}

impl FakeDevice {
    fn new(channels: ChannelCount, rate: u32, own: SampleFormat) -> FakeDevice {
        FakeDevice(Arc::new(Mutex::new(Card {
            present: true,
            channels,
            rate,
            own,
            takes: vec![own],
            period: Some(480),
            exclusive: false,
            can_pause: true,
            refuse_play: false,
            refuse_open: false,
            streams: Vec::new(),
            opened: 0,
        })))
    }

    fn card(&self) -> std::sync::MutexGuard<'_, Card> {
        self.0.lock().unwrap()
    }

    fn try_open(&self) -> Result<AudioOutput, AudioError> {
        let device = self.clone();
        AudioOutput::open(
            OutputOptions::default(),
            Box::new(move || {
                let there = device.card().present;
                there.then(|| cpal::platform::CustomDevice::from_device(device.clone()).into())
            }),
        )
    }

    fn open(&self) -> AudioOutput {
        self.try_open().unwrap()
    }

    /// The only open stream asks for `frames` frames as `T`, if it runs.
    fn period<T: SizedSample>(&self, frames: usize) -> Option<Vec<T>> {
        let mut card = self.card();
        let [stream] = card.streams.as_mut_slice() else {
            panic!("{} streams are open", card.streams.len());
        };
        if !stream.running {
            return None;
        }
        assert_eq!(stream.format, T::FORMAT);
        let mut samples = vec![T::EQUILIBRIUM; frames * usize::from(stream.channels)];
        // SAFETY: the samples are of the type the stream was opened with, and outlive `data`.
        let mut data =
            unsafe { Data::from_parts(samples.as_mut_ptr().cast(), samples.len(), stream.format) };
        let now = StreamInstant::from_nanos(1);
        let info = OutputCallbackInfo::new(OutputStreamTimestamp {
            callback: now,
            playback: now,
        });
        (stream.data)(&mut data, &info);
        Some(samples)
    }

    fn report(&self, kind: ErrorKind) {
        for s in &mut self.card().streams {
            (s.error)(kind.into());
        }
    }

    /// The ids of the open streams, and whether each runs.
    fn streams(&self) -> Vec<(u32, bool)> {
        let card = self.card();
        card.streams.iter().map(|s| (s.id, s.running)).collect()
    }
}

impl DeviceTrait for FakeDevice {
    type SupportedInputConfigs = std::iter::Empty<SupportedStreamConfigRange>;
    type SupportedOutputConfigs = std::vec::IntoIter<SupportedStreamConfigRange>;
    type Stream = FakeStream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        Ok(DeviceDescriptionBuilder::new("made up").build())
    }
    fn id(&self) -> Result<DeviceId, Error> {
        Err(ErrorKind::UnsupportedOperation.into())
    }
    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, Error> {
        Ok(std::iter::empty())
    }
    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, Error> {
        let card = self.card();
        let configs = |format: &SampleFormat| {
            let size = SupportedBufferSize::Unknown;
            // The device's own channel count isn't the first on offer.
            [2, card.channels]
                .map(|n| SupportedStreamConfigRange::new(n, 8_000, 192_000, size, *format))
        };
        Ok(card
            .takes
            .iter()
            .flat_map(configs)
            .collect::<Vec<_>>()
            .into_iter())
    }
    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        Err(ErrorKind::UnsupportedConfig.into())
    }
    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        let card = self.card();
        Ok(SupportedStreamConfig::new(
            card.channels,
            card.rate,
            SupportedBufferSize::Unknown,
            card.own,
        ))
    }
    fn build_input_stream_raw<D, E>(
        &self,
        _: StreamConfig,
        _: SampleFormat,
        _: D,
        _: E,
        _: Option<Duration>,
    ) -> Result<FakeStream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        Err(ErrorKind::UnsupportedOperation.into())
    }
    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        format: SampleFormat,
        data: D,
        error: E,
        _: Option<Duration>,
    ) -> Result<FakeStream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let mut card = self.card();
        if card.refuse_open || card.exclusive && !card.streams.is_empty() {
            return Err(ErrorKind::DeviceBusy.into());
        }
        assert!(card.takes.contains(&format));
        assert_eq!(
            (config.channels, config.sample_rate),
            (card.channels, card.rate)
        );
        card.opened += 1;
        let id = card.opened;
        card.streams.push(OpenStream {
            id,
            format,
            channels: config.channels,
            running: false,
            data: Box::new(data),
            error: Box::new(error),
        });
        Ok(FakeStream {
            card: Arc::clone(&self.0),
            id,
        })
    }
}

impl fmt::Display for FakeDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("made up")
    }
}
impl fmt::Debug for FakeDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("made up")
    }
}
impl PartialEq for FakeDevice {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for FakeDevice {}
impl std::hash::Hash for FakeDevice {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

impl FakeStream {
    fn run(&self, running: bool) {
        let mut card = self.card.lock().unwrap();
        let stream = card.streams.iter_mut().find(|s| s.id == self.id);
        stream.expect("open").running = running;
    }
}

impl StreamTrait for FakeStream {
    fn play(&self) -> Result<(), Error> {
        if self.card.lock().unwrap().refuse_play {
            return Err(ErrorKind::BackendError.into());
        }
        self.run(true);
        Ok(())
    }
    fn pause(&self) -> Result<(), Error> {
        if !self.card.lock().unwrap().can_pause {
            return Err(ErrorKind::UnsupportedOperation.into());
        }
        self.run(false);
        Ok(())
    }
    fn now(&self) -> StreamInstant {
        StreamInstant::from_nanos(1)
    }
    fn buffer_size(&self) -> Result<FrameCount, Error> {
        let period = self.card.lock().unwrap().period;
        period.ok_or_else(|| ErrorKind::UnsupportedOperation.into())
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        let mut card = self.card.lock().unwrap();
        card.streams.retain(|s| s.id != self.id);
    }
}

/// Plays `samples` and returns what the device gets for them.
fn played<T: SizedSample>(device: &FakeDevice, samples: &[f32]) -> Vec<T> {
    let mut out = device.open();
    let frames = samples.len() / usize::from(out.format().channels);
    assert_eq!(out.push(Time::ZERO, samples).unwrap(), frames);
    out.play().unwrap();
    device.period::<T>(frames).unwrap()
}

#[test]
fn every_sample_format_and_channel_count_gets_its_samples() {
    let levels = [0.0, 0.5, -0.5, 0.25, -1.0, 0.0];
    let device = |channels, format| FakeDevice::new(channels, 44_100, format);
    assert_eq!(
        played::<f32>(&device(2, SampleFormat::F32), &levels),
        levels
    );
    assert_eq!(
        played::<f32>(&device(6, SampleFormat::F32), &levels),
        levels
    );
    assert_eq!(
        played::<i16>(&device(1, SampleFormat::I16), &levels),
        [0, 16_384, -16_384, 8_192, i16::MIN, 0]
    );
    assert_eq!(
        played::<u8>(&device(3, SampleFormat::U8), &levels),
        [128, 192, 64, 160, 0, 128]
    );
    assert_eq!(
        played::<cpal::I24>(&device(2, SampleFormat::I24), &levels).map_to_i32(),
        [0, 1 << 22, -(1 << 22), 1 << 21, -(1 << 23), 0]
    );
    assert_eq!(
        played::<i32>(&device(2, SampleFormat::I32), &levels),
        [0, 1 << 30, -(1 << 30), 1 << 29, i32::MIN, 0]
    );
    assert_eq!(
        played::<f64>(&device(2, SampleFormat::F64), &levels),
        levels.map(f64::from)
    );
}

trait MapToI32 {
    fn map_to_i32(self) -> Vec<i32>;
}
impl MapToI32 for Vec<cpal::I24> {
    fn map_to_i32(self) -> Vec<i32> {
        self.into_iter().map(|s| s.inner()).collect()
    }
}

#[test]
fn floats_are_used_where_the_device_takes_them_in_its_own_shape() {
    let device = FakeDevice::new(6, 96_000, SampleFormat::I16);
    device.card().takes = vec![SampleFormat::I16, SampleFormat::F32];
    let out = device.open();
    assert_eq!(out.device_sample_format(), "f32");
    let format = out.format();
    assert_eq!((format.sample_rate, format.channels), (96_000, 6));
}

#[test]
fn a_device_without_a_usable_format_is_an_error() {
    let device = FakeDevice::new(2, 48_000, SampleFormat::DsdU8);
    assert!(matches!(
        device.try_open(),
        Err(AudioError::UnsupportedSampleFormat(_))
    ));
    let device = FakeDevice::new(0, 48_000, SampleFormat::F32);
    assert!(matches!(device.try_open(), Err(AudioError::Device(_))));
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    device.card().present = false;
    assert!(matches!(device.try_open(), Err(AudioError::NoDevice)));
}

#[test]
fn the_queue_is_longer_for_a_device_that_takes_a_lot_at_once() {
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    let out = device.open();
    assert_eq!(
        out.period(),
        Some(Time::from_seconds(Rational::new(1, 100)))
    );
    assert_eq!(out.capacity(), Time::from_seconds(Rational::new(1, 2)));
    assert_eq!(device.card().opened, 1);
    // Half a second at a time: with half a second of queue every other period would find
    // it empty. It is one that takes a single stream, too.
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    device.card().period = Some(24_000);
    device.card().exclusive = true;
    let mut out = device.open();
    assert_eq!(out.capacity(), Time::from_secs_int(2));
    assert_eq!(device.streams(), [(2, false)]);
    // It works like any other.
    assert_eq!(out.push(Time::ZERO, &[0.5; 48_000 * 3]).unwrap(), 72_000);
    out.play().unwrap();
    for _ in 0..3 {
        assert_eq!(device.period::<f32>(24_000).unwrap(), [0.5; 48_000]);
    }
    assert_eq!(out.underruns().events, 0);
    // One that doesn't say is taken as it comes.
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    device.card().period = None;
    assert_eq!(device.open().period(), None);
}

#[test]
fn a_device_for_one_stream_reopens() {
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    device.card().exclusive = true;
    let mut out = device.open();
    out.play().unwrap();
    device.report(ErrorKind::StreamInvalidated);
    assert_eq!(out.status(), OutputStatus::Invalidated);
    assert!(matches!(out.play(), Err(AudioError::NeedsReopen(_))));
    out.reopen().expect("the old stream makes room");
    assert_eq!(out.status(), OutputStatus::Ok);
    assert_eq!(device.streams(), [(2, false)]);
    out.play().unwrap();
    assert_eq!(device.streams(), [(2, true)]);

    // The new stream doesn't open, and the old one is gone: it stays that way until it does.
    device.card().refuse_open = true;
    assert!(out.reopen().is_err());
    assert_eq!(device.streams(), []);
    assert!(out.status().needs_reopen());
    assert!(out.play().is_err());
    out.pause().expect("nothing runs");
    assert!(out.reopen().is_err());
    device.card().refuse_open = false;
    out.reopen().unwrap();
    out.play().unwrap();
}

#[test]
fn without_another_device_the_old_stream_is_kept() {
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    let mut out = device.open();
    device.card().present = false;
    assert!(matches!(out.reopen(), Err(AudioError::NoDevice)));
    // Nothing was wrong with it.
    assert_eq!(out.status(), OutputStatus::Ok);
    out.push(Time::ZERO, &[0.5; 960]).unwrap();
    out.play().unwrap();
    assert_eq!(device.period::<f32>(480).unwrap(), [0.5; 960]);
}

#[test]
fn a_stream_that_does_not_start_has_failed() {
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    let mut out = device.open();
    device.card().refuse_play = true;
    assert!(matches!(out.play(), Err(AudioError::Device(_))));
    assert!(!out.is_playing());
    assert_eq!(out.status(), OutputStatus::Failed);
    device.card().refuse_play = false;
    out.reopen().unwrap();
    out.play().unwrap();
}

#[test]
fn a_device_that_cannot_pause_is_closed_instead() {
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    device.card().can_pause = false;
    let mut out = device.open();
    out.flush_to(Time::from_secs_int(3));
    out.play().unwrap();
    out.pause().unwrap();
    assert_eq!(device.streams(), [], "nothing runs while paused");
    assert_eq!(out.clock().now(), Time::from_secs_int(3));
    assert!(out.status().needs_reopen());
    out.reopen().unwrap();
    assert_eq!(out.clock().now(), Time::from_secs_int(3));
    out.play().unwrap();
    assert_eq!(device.streams(), [(2, true)]);
}

#[test]
fn only_errors_that_end_the_stream_ask_for_another() {
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let device = FakeDevice::new(2, 48_000, SampleFormat::F32);
    let mut out = device.open();
    let seen = Arc::clone(&statuses);
    out.options.on_status = Some(Arc::new(move |s| seen.lock().unwrap().push(s)));
    out.reopen().unwrap();
    for harmless in [ErrorKind::Xrun, ErrorKind::RealtimeDenied] {
        device.report(harmless);
        assert_eq!(out.status(), OutputStatus::Ok);
    }
    assert_eq!(out.underruns().device, 1);
    device.report(ErrorKind::DeviceChanged);
    assert!(!out.status().needs_reopen(), "it plays on elsewhere");
    device.report(ErrorKind::BackendError);
    device.report(ErrorKind::DeviceNotAvailable);
    device.report(ErrorKind::StreamInvalidated);
    assert_eq!(out.status(), OutputStatus::DeviceLost, "the worst stays");
    assert_eq!(
        *statuses.lock().unwrap(),
        [
            OutputStatus::Rerouted,
            OutputStatus::Failed,
            OutputStatus::DeviceLost
        ],
        "each change is told once"
    );
}
