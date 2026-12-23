//! Small sources whose every picture says which file and frame it is, and whose sound says when
//! a flash is on screen.
//!
//! A picture's top is a row of blocks: file number and frame number in binary, white for 1.
//! Below, the left half is one color and the right half a gradient; one frame flashes its
//! bottom row white, and a click sounds for exactly that frame over the file's own tone.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_core::{FrameRate, MediaId, Rational, Time};
use fc_export::{ExportContext, ExportFiles, REC709_LIMITED};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, ChromaSubsampling, ColorTags, Container, DamagePolicy,
    DecodePreferences, EncodePreferences, HardwarePreference, MediaProvider, ProResProfile,
    ProviderRegistry, RateControl, Rgba16Picture, VideoCodec, VideoEncoding, VideoFrame,
    WriterSpec,
};
use fc_playback::{AudioSource, ProbeResolver, ResolvedSource, SourceResolver};
use fc_power::PreviewCeiling;

pub type Rgb = [f64; 3];

pub const SOUND: AudioFormat = AudioFormat {
    sample_rate: 48_000,
    channels: 2,
};
/// Blocks across the code: a white one, a black one, two bits of file number, eight of frame
/// number, most significant first.
pub const BLOCKS: usize = 12;
/// The part of the height the code covers.
pub const CODE: f64 = 2.0 / 9.0;
/// The part of the height the flash covers, from the bottom.
pub const FLASH: f64 = 1.0 / 9.0;
/// Loudness of the click, against the 0.1 of a file's tone.
pub const CLICK: f64 = 0.5;
pub const CLICK_HZ: f64 = 5000.0;

/// A source to write, and a model of what it shows.
#[derive(Debug, Clone)]
pub struct Source {
    pub name: &'static str,
    /// 0 to 3, in the code.
    pub id: usize,
    /// Upright size. A turned file stores it on its side.
    pub size: (usize, usize),
    pub rate: FrameRate,
    pub frames: i64,
    /// Clockwise turn to show it upright: 0 or 90.
    pub rotation: u16,
    pub flat: Rgb,
    pub gradient: [Rgb; 2],
    pub flash: i64,
    /// 0 writes no sound.
    pub tone_hz: f64,
    /// How many pictures long its sound is: it may end before the last one or go on after it.
    pub sound_frames: i64,
    pub color: ColorTags,
}

impl Source {
    pub fn new(name: &'static str, id: usize, rate: FrameRate, frames: i64) -> Source {
        Source {
            name,
            id,
            size: (320, 180),
            rate,
            frames,
            rotation: 0,
            flat: [0.6, 0.4, 0.3],
            gradient: [[0.2, 0.3, 0.5], [0.7, 0.6, 0.4]],
            flash: -1,
            tone_hz: 500.0,
            sound_frames: frames,
            color: REC709_LIMITED,
        }
    }

    /// Picture `n` at (`u`, `v`) in 0..1 of the upright picture.
    pub fn at(&self, n: i64, u: f64, v: f64) -> Rgb {
        if v < CODE {
            let block = (u * self.blocks_across()) as usize;
            let code = (self.id << 8) | n as usize;
            let on = match block {
                0 => true,
                2..BLOCKS => code >> (BLOCKS - 1 - block) & 1 == 1,
                _ => false,
            };
            return if on { [1.0; 3] } else { [0.0; 3] };
        }
        if n == self.flash && v >= 1.0 - FLASH {
            return [1.0; 3];
        }
        if u < 0.5 {
            return self.flat;
        }
        let [from, to] = self.gradient;
        let t = (u - 0.5) * 2.0;
        [0, 1, 2].map(|c| from[c] + (to[c] - from[c]) * t)
    }

    /// Blocks are a ninth of the height wide.
    pub fn blocks_across(&self) -> f64 {
        9.0 * self.size.0 as f64 / self.size.1 as f64
    }

    /// The time picture `n` starts showing.
    pub fn time(&self, n: i64) -> Time {
        self.rate.time_of_frame(n)
    }

    /// The picture showing at `t`: the last one that started by then.
    pub fn picture_at(&self, t: Time) -> i64 {
        let n = (t.seconds() * self.rate.as_rational()).floor();
        n.clamp(0, self.frames - 1)
    }

    pub fn write(&self, dir: &Path) -> PathBuf {
        let path = dir.join(self.name);
        let (w, h) = self.size;
        let (sw, sh) = if self.rotation == 90 { (h, w) } else { (w, h) };
        let mut spec = prores(sw as u32, sh as u32, self.rate, self.color.clone());
        if self.tone_hz == 0.0 {
            spec.audio = None;
        }
        let mut writer = FfmpegProvider::new()
            .create_writer(&path, &spec, &EncodePreferences::default())
            .unwrap();
        let mut pixels = vec![u16::MAX; sw * sh * 4];
        for n in 0..self.frames {
            for y in 0..sh {
                for x in 0..sw {
                    // Turning the stored picture clockwise shows it upright.
                    let (ux, uy) = if self.rotation == 90 {
                        (sh - 1 - y, x)
                    } else {
                        (x, y)
                    };
                    let u = (ux as f64 + 0.5) / w as f64;
                    let v = (uy as f64 + 0.5) / h as f64;
                    let rgb = self.at(n, u, v).map(|c| (c * 65535.0).round() as u16);
                    pixels[(y * sw + x) * 4..][..3].copy_from_slice(&rgb);
                }
            }
            let picture = Rgba16Picture {
                width: sw as u32,
                height: sh as u32,
                pixels: &pixels,
            };
            writer.write_video(self.time(n), picture).unwrap();
            if self.tone_hz > 0.0 && n < self.sound_frames {
                writer.write_audio(&self.sound(n)).unwrap();
            }
        }
        if self.tone_hz > 0.0 {
            for n in self.frames..self.sound_frames {
                writer.write_audio(&self.sound(n)).unwrap();
            }
        }
        writer.finish().unwrap();
        path
    }

    /// The samples of picture `n`: the tone, and the click while the flash shows.
    fn sound(&self, n: i64) -> Vec<f32> {
        let first = |n| sample_at(self.time(n));
        let mut out = Vec::new();
        for s in first(n)..first(n + 1) {
            let t = s as f64 / f64::from(SOUND.sample_rate);
            let wave = |hz: f64| (t * hz * std::f64::consts::TAU).sin();
            let mut v = 0.1 * wave(self.tone_hz);
            if n == self.flash {
                v += CLICK * wave(CLICK_HZ);
            }
            out.extend([v as f32; 2]);
        }
        out
    }
}

/// The sound sample at `t`.
pub fn sample_at(t: Time) -> i64 {
    (t.seconds() * Rational::from_int(i64::from(SOUND.sample_rate))).round()
}

/// Writes a file of nothing but sound: a tone of loudness 0.1, 16-bit stereo at `rate`.
pub fn wav(path: &Path, rate: u32, seconds: u32, tone_hz: f64) {
    let mut data = Vec::new();
    for n in 0..rate * seconds {
        let t = f64::from(n) / f64::from(rate);
        let v = 0.1 * (t * tone_hz * std::f64::consts::TAU).sin();
        let v = ((v * 32768.0).round() as i16).to_le_bytes();
        data.extend([v, v].concat());
    }
    let mut out = b"RIFF".to_vec();
    out.extend((36 + data.len() as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend([1u16, 2].map(u16::to_le_bytes).concat());
    out.extend([rate, rate * 4].map(u32::to_le_bytes).concat());
    out.extend([4u16, 16].map(u16::to_le_bytes).concat());
    out.extend(b"data");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    std::fs::write(path, out).unwrap();
}

/// A small, fast, nearly lossless file with sound.
pub fn prores(width: u32, height: u32, rate: FrameRate, color: ColorTags) -> WriterSpec {
    WriterSpec {
        container: Container::Mov,
        video: VideoEncoding {
            codec: VideoCodec::ProRes(ProResProfile::Hq),
            width,
            height,
            frame_rate: rate,
            bit_depth: 10,
            chroma: ChromaSubsampling::Cs422,
            color,
            rate: RateControl::CodecDefined,
            keyframe_interval: 0,
        },
        audio: Some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: SOUND,
            bitrate: 320_000,
        }),
        fast_start: true,
    }
}

pub fn providers() -> ProviderRegistry {
    let mut p = ProviderRegistry::new();
    p.register(Arc::new(FfmpegProvider::new()));
    p
}

/// A provider that hands every call on, for tests to override one.
#[macro_export]
macro_rules! pass_on {
    ($($method:ident),*) => { $( $crate::pass_on!(@ $method); )* };
    (@ about) => {
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn version(&self) -> String {
            self.inner.version()
        }
        fn probe(&self, path: &Path) -> Result<fc_media::SourceDescription, MediaError> {
            self.inner.probe(path)
        }
        fn stream_times(
            &self,
            path: &Path,
            stream: u32,
        ) -> Result<fc_media::StreamTimes, MediaError> {
            self.inner.stream_times(path, stream)
        }
        fn is_gap(
            &self,
            path: &Path,
            stream: u32,
            after: Time,
            before: Time,
        ) -> Result<bool, MediaError> {
            self.inner.is_gap(path, stream, after, before)
        }
        fn probe_encoder(
            &self,
            video: &fc_media::VideoEncoding,
            prefs: &EncodePreferences,
        ) -> fc_media::EncoderProbe {
            self.inner.probe_encoder(video, prefs)
        }
    };
    (@ decoding) => {
        fn open_video(
            &self,
            path: &Path,
            stream: u32,
            prefs: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            self.inner.open_video(path, stream, prefs)
        }
        fn open_audio(
            &self,
            path: &Path,
            stream: u32,
            format: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            self.inner.open_audio(path, stream, format)
        }
        fn open_audio_with(
            &self,
            path: &Path,
            stream: u32,
            format: AudioFormat,
            damage: fc_media::DamagePolicy,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            self.inner.open_audio_with(path, stream, format, damage)
        }
    };
}

/// A probing resolver that also knows which files are turned (our writer has no rotation tag).
#[derive(Debug)]
pub struct Turned {
    pub inner: ProbeResolver,
    pub rotations: Vec<(MediaId, u16)>,
}

impl SourceResolver for Turned {
    fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
        self.original(media)
    }

    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        let mut source = self.inner.original(media)?;
        if let Some((_, r)) = self.rotations.iter().find(|(m, _)| *m == media) {
            source.rotation = *r;
        }
        Some(source)
    }

    fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
        self.inner.audio(media, original)
    }

    fn name(&self, media: MediaId) -> Option<String> {
        self.inner.name(media)
    }

    fn unsupported_color(&self, media: MediaId) -> Option<String> {
        self.inner.unsupported_color(media)
    }
}

/// The platform's file operations, as the app wires them.
pub const FILES: ExportFiles = ExportFiles {
    create_held: fc_platform::create_held,
    release: fc_platform::release_hold,
    rename: fc_platform::rename_checked,
    same_file: |a, b| Ok(fc_platform::FileId::of_path(a)? == fc_platform::FileId::of_path(b)?),
    remove_unused: fc_platform::remove_unused,
    // The same everywhere: a container may have no identity.
    maker: || Some(1),
    free_space: fc_platform::free_space,
    largest_file: fc_platform::largest_file,
};

pub fn context(resolver: Arc<dyn SourceResolver>) -> ExportContext {
    ExportContext {
        providers: providers(),
        resolver,
        files: FILES,
        profile: fc_power::decide(
            &fc_power::PowerObservation::DESKTOP,
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        ),
        excluded_encoders: Vec::new(),
        share: Default::default(),
        threads: None,
    }
}

/// An empty folder of this test's own.
pub fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("framecut-film-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every picture of `path`, decoded in software.
pub fn pictures(path: &Path) -> Vec<VideoFrame> {
    decoded(path).collect()
}

/// The pictures of `path` one after another, for films too long to hold.
pub fn decoded(path: &Path) -> impl Iterator<Item = VideoFrame> {
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 2,
        damage: DamagePolicy::Report,
        ..Default::default()
    };
    let provider = FfmpegProvider::new();
    let stream = provider.probe(path).unwrap().video().unwrap().0.index;
    let mut session = provider.open_video(path, stream, &prefs).unwrap();
    std::iter::from_fn(move || session.next_frame().unwrap())
}

/// The left channel of `path` from time zero.
pub fn sound(path: &Path) -> Vec<f32> {
    let provider = FfmpegProvider::new();
    let stream = provider.probe(path).unwrap().audio().unwrap().0.index;
    let mut session = provider
        .open_audio_with(path, stream, SOUND, DamagePolicy::Report)
        .unwrap();
    let mut out: Vec<f32> = Vec::new();
    while let Some(b) = session.next_block().unwrap() {
        let at = sample_at(b.start);
        assert!((at - out.len() as i64).abs() <= 1, "sound is continuous");
        out.extend(b.samples.iter().step_by(usize::from(SOUND.channels)));
    }
    out
}

/// How loud `hz` is in `samples`: the amplitude of its sine (Goertzel).
pub fn amplitude(samples: &[f32], hz: f64) -> f64 {
    let step = hz * std::f64::consts::TAU / f64::from(SOUND.sample_rate);
    let (mut re, mut im) = (0.0, 0.0);
    for (i, s) in samples.iter().enumerate() {
        let a = step * i as f64;
        re += f64::from(*s) * a.cos();
        im += f64::from(*s) * a.sin();
    }
    2.0 * (re * re + im * im).sqrt() / samples.len() as f64
}
