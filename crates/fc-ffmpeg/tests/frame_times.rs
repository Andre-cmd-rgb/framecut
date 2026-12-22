//! The times of every picture, read without decoding, are the ones decoding gives: on files
//! this crate writes, at constant and variable rates. Needs no footage.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use fc_core::{FrameRate, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, Container, DecodeControl,
    DecodePreferences, EncodePreferences, HardwarePreference, MatrixCoefficients, MediaProvider,
    ProResProfile, RateControl, Rgba16Picture, TransferCharacteristic, VideoCodec, VideoEncoding,
    WriterSpec,
};

const SIZE: (u32, u32) = (320, 240);

struct Written(PathBuf);

impl Drop for Written {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Writes a picture at each of `frames` of a `rate` grid. `None` when there's no encoder.
fn write(name: &str, codec: VideoCodec, rate: FrameRate, frames: &[i64]) -> Option<Written> {
    let provider = FfmpegProvider::new();
    let prores = matches!(codec, VideoCodec::ProRes(_));
    let spec = WriterSpec {
        container: if prores {
            Container::Mov
        } else {
            Container::Mp4
        },
        video: VideoEncoding {
            codec,
            width: SIZE.0,
            height: SIZE.1,
            frame_rate: rate,
            bit_depth: if prores { 10 } else { 8 },
            chroma: if prores {
                ChromaSubsampling::Cs422
            } else {
                ChromaSubsampling::Cs420
            },
            color: ColorTags {
                matrix: MatrixCoefficients::Bt709,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferCharacteristic::Bt709,
                range: ColorRange::Limited,
            },
            rate: if prores {
                RateControl::CodecDefined
            } else {
                RateControl::Vbr {
                    average_bps: 1_000_000,
                    peak_bps: 2_000_000,
                }
            },
            keyframe_interval: 24,
        },
        audio: None,
        fast_start: true,
    };
    let prefs = EncodePreferences::default();
    if !provider.probe_encoder(&spec.video, &prefs).is_available() {
        eprintln!("skipped: no {codec} encoder here");
        return None;
    }
    let file = Written(std::env::temp_dir().join(format!(
        "framecut-frame-times-{}-{name}",
        std::process::id()
    )));
    let mut w = provider.create_writer(&file.0, &spec, &prefs).unwrap();
    for &i in frames {
        let level = (i % 200) as u16 * 256;
        let pixels: Vec<u16> = (0..SIZE.0 * SIZE.1)
            .flat_map(|_| [level, level, level, u16::MAX])
            .collect();
        let picture = Rgba16Picture {
            width: SIZE.0,
            height: SIZE.1,
            pixels: &pixels,
        };
        w.write_video(rate.time_of_frame(i), picture).unwrap();
    }
    w.finish().unwrap();
    Some(file)
}

fn decoded(path: &Path) -> Vec<Time> {
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        ..Default::default()
    };
    let mut session = FfmpegProvider::new().open_video(path, 0, &prefs).unwrap();
    let mut times = Vec::new();
    while let Some(f) = session.next_frame().unwrap() {
        times.push(f.pts);
    }
    times
}

/// What a phone writes: around 30 pictures a second, with dropped and late ones.
fn variable() -> Vec<i64> {
    let gaps = [4, 4, 5, 3, 4, 8, 4, 1, 4, 4, 13, 4];
    gaps.iter()
        .cycle()
        .scan(0, |t, gap| {
            let at = *t;
            *t += gap;
            Some(at)
        })
        .take(60)
        .collect()
}

#[test]
fn times_without_decoding_are_the_times_decoding_gives() {
    let grid = FrameRate::new(120, 1);
    let even: Vec<i64> = (0..60).collect();
    let prores = VideoCodec::ProRes(ProResProfile::Proxy);
    let cases = [
        ("vfr.mov", prores, grid, variable()),
        (
            "cfr.mov",
            prores,
            FrameRate::new(24_000, 1001),
            even.clone(),
        ),
        ("vfr.mp4", VideoCodec::H264, grid, variable()),
        (
            "cfr.mp4",
            VideoCodec::H264,
            FrameRate::new(24_000, 1001),
            even,
        ),
    ];
    for (name, codec, rate, frames) in cases {
        let Some(file) = write(name, codec, rate, &frames) else {
            continue;
        };
        let times = FfmpegProvider::new()
            .frame_times(&file.0, 0, &DecodeControl::none())
            .unwrap();
        let read: Vec<Time> = (0..times.len()).map(|i| times.time(i)).collect();
        assert_eq!(read, decoded(&file.0), "{name}");
        let written: Vec<Time> = frames.iter().map(|&i| rate.time_of_frame(i)).collect();
        assert_eq!(read, written, "{name}");
        assert_eq!(times.is_even(), name.starts_with("cfr"), "{name}");
        assert!(times.end() > times.time(times.len() - 1), "{name}");
    }
}

#[test]
fn reading_times_stops_when_nobody_wants_them() {
    let codec = VideoCodec::ProRes(ProResProfile::Proxy);
    let file = write("cancel.mov", codec, FrameRate::FPS_24, &[0, 1, 2]).unwrap();
    let generation = Arc::new(AtomicU64::new(0));
    let control = DecodeControl::current(&generation);
    generation.fetch_add(1, Ordering::AcqRel);
    let err = FfmpegProvider::new()
        .frame_times(&file.0, 0, &control)
        .unwrap_err();
    assert!(err.is_cancelled(), "{err}");
    let missing =
        FfmpegProvider::new().frame_times(Path::new("no-such-file.mov"), 0, &DecodeControl::none());
    assert!(missing.is_err());
}

/// A drive that delivers a few bytes at a time: the read ends when it is cancelled, not when
/// the picture under way has arrived.
#[cfg(unix)]
#[test]
fn cancelling_ends_a_read_from_a_slow_drive() {
    use std::io::Write as _;
    use std::sync::mpsc;
    use std::time::Duration;

    let codec = VideoCodec::ProRes(ProResProfile::Proxy);
    let file = write("whole.mov", codec, FrameRate::FPS_24, &[0, 1, 2]).unwrap();
    let bytes = std::fs::read(&file.0).unwrap();
    let slow = Written(file.0.with_extension("slow.mov"));
    let made = std::process::Command::new("mkfifo").arg(&slow.0).status();
    assert!(made.unwrap().success());

    let (tx, trickling) = mpsc::channel();
    let pipe = slow.0.clone();
    std::thread::spawn(move || {
        let mut pipe = std::fs::OpenOptions::new().write(true).open(pipe).unwrap();
        // The header at once, then the first picture so slowly that it takes minutes.
        let header = bytes.windows(4).position(|w| w == b"mdat").unwrap() + 8;
        let mut sent = pipe.write_all(&bytes[..header]);
        for byte in &bytes[header..] {
            if sent.is_err() {
                break;
            }
            let _ = tx.send(());
            std::thread::sleep(Duration::from_millis(20));
            sent = pipe.write_all(&[*byte]);
        }
    });
    let generation = Arc::new(AtomicU64::new(0));
    let control = DecodeControl::current(&generation);
    let path = slow.0.clone();
    let (done, answer) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(FfmpegProvider::new().frame_times(&path, 0, &control));
    });
    for _ in 0..10 {
        trickling.recv_timeout(Duration::from_secs(30)).unwrap();
    }
    generation.fetch_add(1, Ordering::AcqRel);
    let answer = answer.recv_timeout(Duration::from_secs(20));
    let err = answer.expect("it goes on reading").unwrap_err();
    assert!(err.is_cancelled(), "{err}");
}
