//! Files that end before they say they do, as a copy that stopped halfway leaves them.

use std::path::{Path, PathBuf};

use fc_core::{FrameRate, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, ChromaSubsampling, ColorPrimaries, ColorRange,
    ColorTags, Container, DamagePolicy, DecodePreferences, EncodePreferences, HardwarePreference,
    MatrixCoefficients, MediaProvider, ProResProfile, RateControl, Rgba16Picture,
    TransferCharacteristic, VideoCodec, VideoEncoding, WriterSpec,
};

const FRAMES: i64 = 48;
const RATE: FrameRate = FrameRate::FPS_24;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let name = format!("framecut-cut-off-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Two seconds of ProRes with sound, with the index in front.
fn write_mov(path: &Path) {
    let spec = WriterSpec {
        container: Container::Mov,
        video: VideoEncoding {
            codec: VideoCodec::ProRes(ProResProfile::Lt),
            width: 64,
            height: 64,
            frame_rate: RATE,
            bit_depth: 10,
            chroma: ChromaSubsampling::Cs422,
            color: ColorTags {
                matrix: MatrixCoefficients::Bt709,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferCharacteristic::Bt709,
                range: ColorRange::Limited,
            },
            rate: RateControl::CodecDefined,
            keyframe_interval: 1,
        },
        audio: Some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: AudioFormat::STEREO_48K,
            bitrate: 128_000,
        }),
        fast_start: true,
    };
    let provider = FfmpegProvider::new();
    let mut writer = provider
        .create_writer(path, &spec, &EncodePreferences::default())
        .unwrap();
    for i in 0..FRAMES {
        // Another picture each time, so that they take about as much space each.
        let pixels: Vec<u16> = (0..64 * 64 * 4u32)
            .map(|n| (n.wrapping_mul(2_654_435_761) >> 17) as u16 ^ (i * 997) as u16)
            .collect();
        let picture = Rgba16Picture {
            width: 64,
            height: 64,
            pixels: &pixels,
        };
        writer.write_video(RATE.time_of_frame(i), picture).unwrap();
        writer.write_audio(&[0.1; 4000]).unwrap();
    }
    writer.finish().unwrap();
}

/// The pictures of `path` up to where reading fails.
fn pictures(path: &Path) -> i64 {
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        keep_on_gpu: false,
        damage: DamagePolicy::Report,
        ..DecodePreferences::default()
    };
    let mut session = FfmpegProvider::new().open_video(path, 0, &prefs).unwrap();
    std::iter::from_fn(|| session.next_frame().ok().flatten()).count() as i64
}

#[test]
fn a_half_copied_movie_says_where_it_ends() {
    let dir = TempDir::new("mov");
    let whole = dir.0.join("whole.mov");
    write_mov(&whole);
    let provider = FfmpegProvider::new();
    let desc = provider.probe(&whole).unwrap();
    assert_eq!(desc.cut_off(), None);
    assert_eq!(pictures(&whole), FRAMES);
    let bytes = std::fs::read(&whole).unwrap();
    for part in [0.4, 0.7, 0.95] {
        let half = dir.0.join("half.mov");
        std::fs::write(&half, &bytes[..(bytes.len() as f64 * part) as usize]).unwrap();
        let found = provider.probe(&half).unwrap();
        // The file says as much as before.
        assert_eq!(found.duration, desc.duration);
        assert_eq!(found.streams[0].frame_count, Some(FRAMES as u64));
        let there = pictures(&half);
        assert!((1..FRAMES).contains(&there), "{there} pictures of {part}");
        assert_eq!(
            found.streams[0].cut_off,
            Some(RATE.time_of_frame(there)),
            "the first picture that is not there"
        );
        let (picture, sound) = (found.streams[0].cut_off, found.streams[1].cut_off);
        assert_eq!(found.cut_off(), picture.min(sound));
        let away = sound.unwrap() - picture.unwrap();
        assert!(away < Time::from_secs_int(1) && -away < Time::from_secs_int(1));
    }
}

/// A WAV file of 8 kHz mono that says it holds `data` bytes of sound and holds `there` seconds.
fn wav(data: u32, there: u32) -> Vec<u8> {
    let mut out = b"RIFF".to_vec();
    out.extend(data.saturating_add(36).to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    out.extend(8_000u32.to_le_bytes());
    out.extend(16_000u32.to_le_bytes());
    out.extend(b"\x02\0\x10\0data");
    out.extend(data.to_le_bytes());
    out.extend(std::iter::repeat_n(7, there as usize * 16_000));
    out
}

#[test]
fn a_half_copied_wav_says_where_it_ends() {
    let dir = TempDir::new("wav");
    let path = dir.0.join("song.wav");
    let provider = FfmpegProvider::new();
    let cut_off = |data, there| {
        std::fs::write(&path, wav(data, there)).unwrap();
        let desc = provider.probe(&path).unwrap();
        assert_eq!(desc.streams.len(), 1);
        desc.cut_off()
    };
    assert_eq!(cut_off(5 * 16_000, 5), None);
    assert_eq!(cut_off(5 * 16_000, 2), Some(Time::from_secs_int(2)));
    // What programs write that send sound through a pipe and don't know how much will come.
    for unknown in [0, 0x7fff_f000, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
        assert_eq!(cut_off(unknown, 2), None, "{unknown:#x}");
    }
}
