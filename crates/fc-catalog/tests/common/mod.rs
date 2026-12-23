//! Test helpers: temporary folders, power profiles and a fake media provider.
//!
//! A fake media file is JSON naming its own description, frame times and pixel value, so the
//! catalog pipeline can be tested anywhere without footage or codecs.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use fc_core::{FrameRate, Time, TimeBase};
use fc_media::{
    AudioFormat, AudioSession, AudioStreamInfo, ChromaSubsampling, ColorPrimaries, ColorRange,
    ColorTags, CpuPlanes, DamageKind, DecodePath, DecodePreferences, FrameData, MatrixCoefficients,
    MediaError, MediaProvider, PixelLayout, ProviderRegistry, Rect, SourceDescription,
    StreamDescription, StreamKind, StreamTimes, TransferCharacteristic, VideoFrame, VideoSession,
    VideoSessionInfo, VideoStreamInfo,
};
use fc_power::{MachineInfo, PowerObservation, PowerProfile, PowerSource, UserOverride, decide};
use serde::{Deserialize, Serialize};

/// A folder under Cargo's test scratch directory, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        // A test archive built elsewhere runs where the build's target folder doesn't exist.
        let built = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let base = if built.is_dir() {
            built.to_path_buf()
        } else {
            std::env::temp_dir().join("fc-catalog-tests")
        };
        let path = base.join(format!(
            "{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const MACHINE: MachineInfo = MachineInfo {
    physical_cores: 8,
    logical_cpus: 16,
};

pub fn plugged_in() -> PowerProfile {
    decide(&PowerObservation::DESKTOP, UserOverride::Automatic, MACHINE)
}

pub fn on_battery() -> PowerProfile {
    let obs = PowerObservation {
        source: PowerSource::Battery,
        ..PowerObservation::DESKTOP
    };
    decide(&obs, UserOverride::Automatic, MACHINE)
}

/// What a fake media file contains.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FakeFile {
    pub description: SourceDescription,
    /// Presentation times of every video frame, or of the packets of sound without a picture.
    pub frames: Vec<Time>,
    /// The file has pictures or sound, but no times for them.
    #[serde(default)]
    pub untimed: bool,
    /// Streams the file has a header for and nothing else.
    #[serde(default)]
    pub empty: Vec<u32>,
    /// 8-bit Y′CbCr code values of every pixel.
    pub yuv: [u8; 3],
}

/// Builds fake files.
#[derive(Debug, Clone)]
pub struct Fake {
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub rate: FrameRate,
    pub rotation: u16,
    pub color: ColorTags,
    pub tags: BTreeMap<String, String>,
    pub video: bool,
    pub audio: bool,
    pub yuv: [u8; 3],
    /// Shift every frame time by this many 1/480 s ticks.
    pub pts_shift: i64,
    /// Pixel (sample) aspect ratio; `None` for square pixels.
    pub sar: Option<(u32, u32)>,
}

pub fn log_tags() -> ColorTags {
    ColorTags {
        matrix: MatrixCoefficients::Bt2020Ncl,
        primaries: ColorPrimaries::Bt2020,
        transfer: TransferCharacteristic::Unknown,
        range: ColorRange::Limited,
    }
}

pub fn rec709_tags() -> ColorTags {
    ColorTags {
        matrix: MatrixCoefficients::Bt709,
        primaries: ColorPrimaries::Bt709,
        transfer: TransferCharacteristic::Bt709,
        range: ColorRange::Limited,
    }
}

impl Fake {
    pub fn video(width: u32, height: u32, frames: usize) -> Fake {
        Fake {
            width,
            height,
            frames,
            rate: FrameRate::FPS_24,
            rotation: 0,
            color: log_tags(),
            tags: BTreeMap::new(),
            video: true,
            audio: true,
            yuv: [128, 128, 128],
            pts_shift: 0,
            sar: None,
        }
    }

    pub fn audio_only() -> Fake {
        Fake {
            video: false,
            ..Fake::video(0, 0, 48)
        }
    }

    pub fn tag(mut self, key: &str, value: &str) -> Fake {
        self.tags.insert(key.into(), value.into());
        self
    }

    /// Tags of an iPhone clip in Apple Log recorded at local time `when` (with offset).
    pub fn iphone(self, when: &str) -> Fake {
        self.tag("com.apple.quicktime.creationdate", when)
            .tag("com.apple.quicktime.model", "Apple iPhone 15 Pro 24mm")
            .tag("com.apple.proapps.manufacturer", "Apple Inc.")
    }

    pub fn build(&self) -> FakeFile {
        let tb = TimeBase::new(1, 480);
        let frame_ticks =
            (FrameRate::as_time_base(self.rate).as_rational() / tb.as_rational()).round();
        let frames: Vec<Time> = (0..self.frames as i64)
            .map(|i| Time::from_ticks(i * frame_ticks + self.pts_shift, tb))
            .collect();
        let duration = self.rate.time_of_frame(self.frames as i64);
        let mut streams = Vec::new();
        if self.video {
            streams.push(StreamDescription {
                index: 0,
                time_base: tb,
                start: Some(Time::ZERO),
                duration: Some(duration),
                frame_count: Some(self.frames as u64),
                cut_off: None,
                codec: "fake".into(),
                profile: None,
                codec_tag: None,
                kind: StreamKind::Video(VideoStreamInfo {
                    width: self.width,
                    height: self.height,
                    rotation: self.rotation,
                    nominal_rate: Some(self.rate),
                    average_rate: Some(self.rate),
                    pixel: layout(),
                    color: self.color.clone(),
                    sample_aspect_ratio: self.sar,
                }),
                tags: BTreeMap::new(),
            });
        }
        if self.audio {
            streams.push(StreamDescription {
                index: streams.len() as u32,
                time_base: TimeBase::new(1, 48_000),
                start: Some(Time::from_ticks(800, TimeBase::new(1, 48_000))),
                duration: Some(duration),
                frame_count: None,
                cut_off: None,
                codec: "fake-audio".into(),
                profile: None,
                codec_tag: None,
                kind: StreamKind::Audio(AudioStreamInfo {
                    sample_rate: 48_000,
                    channels: 2,
                    channel_layout: Some("stereo".into()),
                    sample_format: "fltp".into(),
                }),
                tags: BTreeMap::new(),
            });
        }
        FakeFile {
            description: SourceDescription {
                path: PathBuf::new(),
                container: "fake".into(),
                photo: false,
                duration: Some(duration),
                streams,
                tags: self.tags.clone(),
                probed_by: String::new(),
            },
            frames,
            untimed: false,
            empty: Vec::new(),
            yuv: self.yuv,
        }
    }

    pub fn write(&self, path: &Path) {
        self.build().write(path);
    }
}

impl FakeFile {
    pub fn write(&self, path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec_pretty(self).unwrap()).unwrap();
    }
}

fn layout() -> PixelLayout {
    PixelLayout {
        format: "yuv420p".into(),
        bit_depth: 8,
        chroma: ChromaSubsampling::Cs420,
        planar: true,
        alpha: false,
    }
}

/// How often the fake provider was asked to do work.
#[derive(Debug, Default)]
pub struct Counters {
    pub probes: AtomicUsize,
    pub opens: AtomicUsize,
    pub stream_times: AtomicUsize,
}

impl Counters {
    pub fn probes(&self) -> usize {
        self.probes.load(Ordering::SeqCst)
    }

    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    pub fn stream_times(&self) -> usize {
        self.stream_times.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Default)]
pub struct FakeProvider {
    pub counters: Arc<Counters>,
    pub supports_stream_times: bool,
}

/// A registry holding one fake provider (without `stream_times`), and its counters.
pub fn fake_registry() -> (ProviderRegistry, Arc<Counters>) {
    let provider = FakeProvider::default();
    let counters = Arc::clone(&provider.counters);
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(provider));
    (registry, counters)
}

/// A registry holding one fake provider that implements `stream_times`, and its counters.
pub fn fake_registry_with_stream_times() -> (ProviderRegistry, Arc<Counters>) {
    let provider = FakeProvider {
        counters: Arc::new(Counters::default()),
        supports_stream_times: true,
    };
    let counters = Arc::clone(&provider.counters);
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(provider));
    (registry, counters)
}

/// Contents of a fake file that makes the provider panic, like a buggy decoder would on a
/// damaged file.
pub const PANIC_FILE: &[u8] = b"panic";

fn read(path: &Path) -> Result<FakeFile, MediaError> {
    let bytes = std::fs::read(path).map_err(|source| MediaError::Io {
        path: path.into(),
        source,
    })?;
    if bytes == PANIC_FILE {
        panic!("fake provider panicked on {}", path.display());
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| MediaError::Unsupported(format!("{} is not a fake file: {e}", path.display())))
}

impl MediaProvider for FakeProvider {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn version(&self) -> String {
        "fake 1".into()
    }

    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        self.counters.probes.fetch_add(1, Ordering::SeqCst);
        let mut d = read(path)?.description;
        d.path = path.into();
        d.probed_by = "fake 1".into();
        Ok(d)
    }

    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        _prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.counters.opens.fetch_add(1, Ordering::SeqCst);
        let file = read(path)?;
        let (_, v) = file
            .description
            .video()
            .filter(|(s, _)| s.index == stream)
            .ok_or(MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            })?;
        Ok(Box::new(FakeSession {
            info: VideoSessionInfo {
                provider: "fake",
                decoder: "fake".into(),
                path: DecodePath::Software { threads: 1 },
                fallback_reason: None,
            },
            width: v.width,
            height: v.height,
            color: v.color.clone(),
            frames: file.frames,
            yuv: file.yuv,
            pos: 0,
        }))
    }

    fn open_audio(
        &self,
        _: &Path,
        _: u32,
        _: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        Err(MediaError::Unsupported("fake audio".into()))
    }

    fn stream_times(&self, path: &Path, stream: u32) -> Result<StreamTimes, MediaError> {
        if !self.supports_stream_times {
            return Err(MediaError::Unsupported(
                "fake does not read packet times".into(),
            ));
        }
        self.counters.stream_times.fetch_add(1, Ordering::SeqCst);
        let file = read(path)?;
        let streams = &file.description.streams;
        let read =
            (streams.iter().find(|s| s.index == stream)).ok_or(MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            })?;
        if file.untimed {
            return Err(MediaError::Provider {
                provider: "fake",
                message: "no times".into(),
            });
        }
        let packet = match &read.kind {
            StreamKind::Video(v) => v.nominal_rate,
            _ => Some(FrameRate::FPS_24),
        }
        .map(FrameRate::frame_duration);
        let there = file
            .frames
            .first()
            .filter(|_| !file.empty.contains(&stream));
        let first = *there.ok_or(MediaError::Damaged {
            stream,
            at: Time::ZERO,
            kind: DamageKind::EndsEarly,
            detail: "nothing there".into(),
        })?;
        let last = *file.frames.last().unwrap_or(&first);
        Ok(StreamTimes {
            first,
            last,
            last_duration: packet.filter(|_| matches!(read.kind, StreamKind::Audio(_))),
            cut_off: read
                .duration
                .zip(packet)
                .is_some_and(|(says, len)| StreamTimes::is_cut_off(last + len, len, says)),
        })
    }
}

#[derive(Debug)]
struct FakeSession {
    info: VideoSessionInfo,
    width: u32,
    height: u32,
    color: ColorTags,
    frames: Vec<Time>,
    yuv: [u8; 3],
    pos: usize,
}

#[derive(Debug)]
struct FakePlanes {
    planes: [Vec<u8>; 3],
    strides: [usize; 3],
}

impl CpuPlanes for FakePlanes {
    fn plane_count(&self) -> usize {
        3
    }
    fn plane(&self, index: usize) -> &[u8] {
        &self.planes[index]
    }
    fn stride(&self, index: usize) -> usize {
        self.strides[index]
    }
}

impl VideoSession for FakeSession {
    fn info(&self) -> &VideoSessionInfo {
        &self.info
    }

    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.pos = self.frames.iter().rposition(|&p| p <= time).unwrap_or(0);
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        let Some(&pts) = self.frames.get(self.pos) else {
            return Ok(None);
        };
        self.pos += 1;
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let planes = FakePlanes {
            planes: [
                vec![self.yuv[0]; w * h],
                vec![self.yuv[1]; cw * ch],
                vec![self.yuv[2]; cw * ch],
            ],
            strides: [w, cw, cw],
        };
        Ok(Some(VideoFrame {
            stream: 0,
            pts,
            duration: None,
            width: self.width,
            height: self.height,
            visible: Rect {
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            },
            layout: layout(),
            color: self.color.clone(),
            data: FrameData::Cpu(Arc::new(planes)),
        }))
    }
}
