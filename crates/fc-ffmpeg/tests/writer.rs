//! The FFmpeg writer on synthetic pictures: encoder choice, color conversion, tags, timing
//! and audio. Needs no footage. Encoders this machine lacks are skipped with a note, except
//! where the test is about a missing encoder.

use std::path::{Path, PathBuf};

use fc_core::{FrameRate, Rational, Rounding, Time, TimeBase};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, ChromaSubsampling, ColorPrimaries, ColorRange,
    ColorTags, Container, DamagePolicy, DecodePreferences, EncodePreferences, FrameData,
    HardwarePreference, MatrixCoefficients, MediaError, MediaProvider, ProResProfile,
    ProviderRegistry, RateControl, Rgba16Picture, TransferCharacteristic, VideoCodec,
    VideoEncoding, WriterSpec,
};

const REC709: ColorTags = ColorTags {
    matrix: MatrixCoefficients::Bt709,
    primaries: ColorPrimaries::Bt709,
    transfer: TransferCharacteristic::Bt709,
    range: ColorRange::Limited,
};

fn out_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("framecut-writer-tests-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn registry() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(std::sync::Arc::new(FfmpegProvider::new()));
    r
}

fn spec(codec: VideoCodec, w: u32, h: u32, depth: u8, chroma: ChromaSubsampling) -> WriterSpec {
    WriterSpec {
        container: if matches!(codec, VideoCodec::ProRes(_)) {
            Container::Mov
        } else {
            Container::Mp4
        },
        video: VideoEncoding {
            codec,
            width: w,
            height: h,
            frame_rate: FrameRate::FPS_24,
            bit_depth: depth,
            chroma,
            color: REC709,
            rate: if matches!(codec, VideoCodec::ProRes(_)) {
                RateControl::CodecDefined
            } else {
                RateControl::Vbr {
                    average_bps: 8_000_000,
                    peak_bps: 12_000_000,
                }
            },
            keyframe_interval: 24,
        },
        audio: Some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: AudioFormat::STEREO_48K,
            bitrate: 192_000,
        }),
        fast_start: true,
    }
}

/// A flat picture of one display-referred RGB color.
fn solid(w: u32, h: u32, rgb: [f64; 3]) -> Vec<u16> {
    let px = rgb.map(|v| (v * 65535.0).round() as u16);
    (0..w * h)
        .flat_map(|_| [px[0], px[1], px[2], 65535])
        .collect()
}

/// BT.709 limited-range code values for an RGB color at `depth` bits.
fn expected_ycbcr(rgb: [f64; 3], depth: u8) -> [f64; 3] {
    let y = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
    let cb = (rgb[2] - y) / 1.8556;
    let cr = (rgb[0] - y) / 1.5748;
    let s = f64::from(1u32 << (depth - 8));
    [
        (16.0 + 219.0 * y) * s,
        (128.0 + 224.0 * cb) * s,
        (128.0 + 224.0 * cr) * s,
    ]
}

/// Writes `frames` pictures of `rgb` and 2 s of a 440 Hz tone.
fn write(
    path: &Path,
    spec: &WriterSpec,
    frames: i64,
    rgb: [f64; 3],
) -> Result<fc_media::WriterInfo, MediaError> {
    let reg = registry();
    let mut w = reg.create_writer(
        path,
        spec,
        &EncodePreferences {
            max_threads: 4,
            ..Default::default()
        },
    )?;
    let info = w.info().clone();
    let (vw, vh) = (spec.video.width, spec.video.height);
    let pixels = solid(vw, vh, rgb);
    let rate = spec.video.frame_rate;
    let per_frame = 48_000 / 24;
    for i in 0..frames {
        w.write_video(
            rate.time_of_frame(i),
            Rgba16Picture {
                width: vw,
                height: vh,
                pixels: &pixels,
            },
        )?;
        let tone: Vec<f32> = (0..per_frame)
            .flat_map(|n| {
                let t = (i * per_frame + n) as f32 / 48_000.0;
                let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.25;
                [s, s]
            })
            .collect();
        w.write_audio(&tone)?;
    }
    let summary = w.finish()?;
    assert_eq!(summary.video_frames, frames as u64);
    assert_eq!(summary.audio_frames, (frames * per_frame) as u64);
    assert!(summary.bytes > 0);
    Ok(info)
}

/// Mean Y, Cb, Cr over the middle of the decoded frame at `t`.
fn decoded_mean(path: &Path, t: Time) -> ([f64; 3], String) {
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        keep_on_gpu: false,
        max_threads: 4,
        ..Default::default()
    };
    let mut s = FfmpegProvider::new().open_video(path, 0, &prefs).unwrap();
    s.seek(t).unwrap();
    let f = s.next_frame().unwrap().unwrap();
    let FrameData::Cpu(planes) = &f.data else {
        panic!("cpu frame")
    };
    let wide = f.layout.bit_depth > 8;
    let read = |plane: usize, x: usize, y: usize| -> f64 {
        let row = &planes.plane(plane)[y * planes.stride(plane)..];
        if wide {
            u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) as f64
        } else {
            row[x] as f64
        }
    };
    let (w, h) = (f.width as usize, f.height as usize);
    let (cw, ch) = match f.layout.chroma {
        ChromaSubsampling::Cs420 => (w / 2, h / 2),
        ChromaSubsampling::Cs422 => (w / 2, h),
        _ => (w, h),
    };
    let mean = |plane: usize, pw: usize, ph: usize| {
        let mut sum = 0.0;
        let mut n = 0.0;
        for y in (ph / 4..ph * 3 / 4).step_by(7) {
            for x in (pw / 4..pw * 3 / 4).step_by(7) {
                sum += read(plane, x, y);
                n += 1.0;
            }
        }
        sum / n
    };
    (
        [mean(0, w, h), mean(1, cw, ch), mean(2, cw, ch)],
        f.layout.format.clone(),
    )
}

fn assert_close(got: [f64; 3], want: [f64; 3], tol: f64, ctx: &str) {
    for c in 0..3 {
        assert!(
            (got[c] - want[c]).abs() <= tol,
            "{ctx}: component {c}: got {:.2}, want {:.2} (all {got:?} vs {want:?})",
            got[c],
            want[c]
        );
    }
}

/// Probes the output and checks the parts every preset shares.
fn check_file(path: &Path, spec: &WriterSpec, frames: u64) -> fc_media::SourceDescription {
    let desc = FfmpegProvider::new().probe(path).unwrap();
    let (vs, v) = desc.video().expect("video stream");
    assert_eq!((v.width, v.height), (spec.video.width, spec.video.height));
    assert_eq!(vs.frame_count, Some(frames), "frame count");
    assert_eq!(v.color, REC709, "color tags");
    assert_eq!(v.rotation, 0);
    // Exactly as long as the pictures written: the last one lasts a whole frame too.
    let want = spec.video.frame_rate.time_of_frame(frames as i64);
    assert_eq!(vs.duration, Some(want), "video duration");
    let (as_, a) = desc.audio().expect("audio stream");
    assert_eq!(as_.codec, "aac");
    assert_eq!((a.sample_rate, a.channels), (48_000, 2));
    // AAC encodes 1024 samples ahead of the first one (priming); the edit list hides them,
    // so the sound lasts exactly as long as the samples written.
    assert_eq!(as_.duration, Some(want), "audio duration");
    desc
}

#[test]
fn h264_mp4_is_tagged_and_accurate() {
    let s = spec(VideoCodec::H264, 1280, 720, 8, ChromaSubsampling::Cs420);
    let probe = registry().probe_encoder(&s.video, &EncodePreferences::default());
    let Some(chosen) = probe.chosen() else {
        eprintln!(
            "skipping: no H.264 encoder ({})",
            probe.unavailable_reason()
        );
        return;
    };
    eprintln!(
        "H.264 encoder: {} (hardware {})",
        chosen.name, chosen.hardware
    );
    let path = out_dir().join("h264.mp4");
    let rgb = [0.6, 0.3, 0.2];
    let info = write(&path, &s, 48, rgb).unwrap();
    assert_eq!(info.video_encoder.name, chosen.name);
    let desc = check_file(&path, &s, 48);
    assert_eq!(desc.video().unwrap().0.codec, "h264");
    let (mean, layout) = decoded_mean(&path, Time::from_secs_int(1));
    assert_eq!(layout, "yuv420p");
    assert_close(mean, expected_ycbcr(rgb, 8), 2.0, "H.264");
    let _ = std::fs::remove_file(path);
}

#[test]
fn hevc_master_is_10_bit() {
    let s = spec(VideoCodec::Hevc, 1920, 1080, 10, ChromaSubsampling::Cs420);
    let probe = registry().probe_encoder(&s.video, &EncodePreferences::default());
    let Some(chosen) = probe.chosen() else {
        eprintln!(
            "skipping: no 10-bit HEVC encoder ({})",
            probe.unavailable_reason()
        );
        return;
    };
    eprintln!("HEVC 10-bit encoder: {}", chosen.name);
    let path = out_dir().join("hevc10.mp4");
    let rgb = [0.25, 0.5, 0.75];
    let info = write(&path, &s, 48, rgb).unwrap();
    eprintln!("input layout: {}", info.pixel_format);
    let desc = check_file(&path, &s, 48);
    let (vs, v) = desc.video().unwrap();
    assert_eq!(vs.codec, "hevc");
    assert_eq!(vs.profile.as_deref(), Some("Main 10"));
    assert_eq!(vs.codec_tag.as_deref(), Some("hvc1"));
    assert_eq!(v.pixel.bit_depth, 10);
    let (mean, _) = decoded_mean(&path, Time::from_secs_int(1));
    assert_close(mean, expected_ycbcr(rgb, 10), 6.0, "HEVC");
    let _ = std::fs::remove_file(path);
}

/// ProRes has no word for the shape of its pixels, so only the container says it. Read as
/// square, a widescreen film stored as 1440x1080 would come out squeezed.
#[test]
fn pixel_shapes_only_the_container_gives_are_read() {
    let s = spec(
        VideoCodec::ProRes(ProResProfile::Hq),
        240,
        180,
        10,
        ChromaSubsampling::Cs422,
    );
    let path = out_dir().join("wide-pixels.mov");
    write(&path, &s, 2, [0.5; 3]).unwrap();
    let shape = || {
        let described = registry().probe(&path).unwrap();
        described.video().unwrap().1.sample_aspect_ratio
    };
    assert!(matches!(shape(), None | Some((1, 1))), "{:?}", shape());
    let mut file = std::fs::read(&path).unwrap();
    let square = [&b"pasp"[..], &[0, 0, 0, 1], &[0, 0, 0, 1]].concat();
    let at = file.windows(12).position(|w| w == square).unwrap();
    (file[at + 7], file[at + 11]) = (4, 3);
    std::fs::write(&path, file).unwrap();
    assert_eq!(shape(), Some((4, 3)));
    let _ = std::fs::remove_file(path);
}

#[test]
fn prores_hq_mov_is_exact() {
    let s = spec(
        VideoCodec::ProRes(ProResProfile::Hq),
        1920,
        1080,
        10,
        ChromaSubsampling::Cs422,
    );
    let path = out_dir().join("prores.mov");
    let rgb = [0.8, 0.7, 0.1];
    let info = write(&path, &s, 24, rgb).unwrap();
    assert_eq!(info.video_encoder.name, "prores_ks");
    assert_eq!(info.pixel_format, "yuv422p10le");
    let desc = check_file(&path, &s, 24);
    let (vs, _) = desc.video().unwrap();
    assert_eq!(vs.codec, "prores");
    assert_eq!(
        vs.codec_tag.as_deref(),
        Some("apch"),
        "ProRes 422 HQ fourcc"
    );
    assert!(desc.container.contains("mov"));
    let (mean, layout) = decoded_mean(&path, Time::from_seconds(fc_core::Rational::new(1, 2)));
    assert_eq!(layout, "yuv422p10le");
    // ProRes quantizes each block's DC term, so a flat area can land a couple of codes off;
    // the conversion itself is checked exactly in the writer's unit tests.
    assert_close(mean, expected_ycbcr(rgb, 10), 3.0, "ProRes");
    let _ = std::fs::remove_file(path);
}

#[test]
fn missing_encoders_fail_clearly_without_substitutes() {
    let s = spec(VideoCodec::H264, 640, 360, 8, ChromaSubsampling::Cs420);
    let all: Vec<String> = [
        "h264_amf",
        "h264_nvenc",
        "h264_qsv",
        "h264_mf",
        "libopenh264",
    ]
    .map(String::from)
    .to_vec();
    let prefs = EncodePreferences {
        excluded: all.clone(),
        ..Default::default()
    };
    let reg = registry();
    let probe = reg.probe_encoder(&s.video, &prefs);
    assert!(!probe.is_available());
    let reason = probe.unavailable_reason();
    for name in &all {
        assert!(reason.contains(&format!("{name}: excluded")), "{reason}");
    }
    let path = out_dir().join("never.mp4");
    let err = reg.create_writer(&path, &s, &prefs).unwrap_err();
    assert!(matches!(err, MediaError::PathUnavailable { .. }), "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("H.264") && msg.contains("libopenh264: excluded"),
        "{msg}"
    );
    assert!(!path.exists(), "no file for a failed open");

    // Excluding only the first choice moves to the next implementation of the same format.
    let first = reg.probe_encoder(&s.video, &EncodePreferences::default());
    if let Some(chosen) = first.chosen() {
        let prefs = EncodePreferences {
            excluded: vec![chosen.name.clone()],
            ..Default::default()
        };
        let next = reg.probe_encoder(&s.video, &prefs);
        assert_ne!(
            next.chosen().map(|c| c.name.clone()),
            Some(chosen.name.clone())
        );
    }
}

/// FFmpeg's AAC encoder can shape its noise over time (TNS). In FFmpeg 9.1 that turned the
/// start or end of a high tone, or a moment of a voice, into something else for 20 ms, with an
/// error as loud as the sound.
#[test]
fn sound_comes_back_as_it_was_written() {
    const RATE: usize = 48_000;
    // Short enough that a wrong moment stands out, long enough to measure.
    const WINDOW: usize = 512;
    let pixels = solid(64, 64, [0.5; 3]);
    for bitrate in [192_000, 320_000] {
        for hz in [8_500.0, 11_500.0, 12_000.0] {
            let mut s = spec(
                VideoCodec::ProRes(ProResProfile::Proxy),
                64,
                64,
                10,
                ChromaSubsampling::Cs422,
            );
            s.audio.as_mut().unwrap().bitrate = bitrate;
            let path = out_dir().join(format!("beeps-{bitrate}-{hz}.mov"));
            let mut w = registry()
                .create_writer(&path, &s, &EncodePreferences::default())
                .unwrap();
            let picture = Rgba16Picture {
                width: 64,
                height: 64,
                pixels: &pixels,
            };
            w.write_video(Time::ZERO, picture).unwrap();
            // Two seconds of beeps, five a second.
            let beeps: Vec<f32> = (0..2 * RATE)
                .map(|n| {
                    let t = n as f64 / RATE as f64;
                    let on = (t * 5.0).fract() < 0.5;
                    (if on {
                        0.3 * (std::f64::consts::TAU * hz * t).sin()
                    } else {
                        0.0
                    }) as f32
                })
                .collect();
            let stereo: Vec<f32> = beeps.iter().flat_map(|s| [*s; 2]).collect();
            w.write_audio(&stereo).unwrap();
            w.finish().unwrap();

            let (start, samples) = sound(&path, AudioFormat::STEREO_48K);
            assert_eq!((start, samples.len()), (Time::ZERO, beeps.len()));
            for (i, (got, want)) in samples.chunks(WINDOW).zip(beeps.chunks(WINDOW)).enumerate() {
                let sum: f32 = got.iter().zip(want).map(|(a, b)| (a - b).powi(2)).sum();
                let error = (sum / got.len() as f32).sqrt();
                // The beeps' own level is 0.21.
                assert!(
                    error < 0.03,
                    "{hz} Hz at {bitrate} bit/s: off by {error} at sample {}",
                    i * WINDOW
                );
            }
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// What differs between left and right is soft in most sound: a room around a voice. FFmpeg
/// 9.1's AAC encoder lost a sixth of it at any bit rate while it held that in every moment.
#[test]
fn the_room_around_a_voice_comes_back() {
    const RATE: usize = 48_000;
    let len = 3 * RATE;
    // A voice's overtones, gliding up and down.
    let mut phase = 0.0;
    let voice: Vec<f64> = (0..len)
        .map(|n| {
            let t = n as f64 / RATE as f64;
            phase += (140.0 + 15.0 * (4.4 * t).sin()) / RATE as f64;
            let sum =
                |sum, k| sum + (std::f64::consts::TAU * phase * f64::from(k)).sin() / f64::from(k);
            0.2 * (1..60).fold(0.0, sum)
        })
        .collect();
    // Echoes, 16 dB softer, with the other sign on the other side.
    let echoes = [(311, 0.8), (733, 0.6), (1201, -0.7), (1777, 0.5)];
    let room = |n: usize| {
        let echo =
            |(late, level): (usize, f64)| n.checked_sub(late).map_or(0.0, |n| level * voice[n]);
        0.16 * echoes.into_iter().map(echo).sum::<f64>()
    };
    let stereo: Vec<f32> = (0..len)
        .flat_map(|n| [(voice[n] + room(n)) as f32, (voice[n] - room(n)) as f32])
        .collect();
    let mut s = spec(
        VideoCodec::ProRes(ProResProfile::Proxy),
        64,
        64,
        10,
        ChromaSubsampling::Cs422,
    );
    s.audio.as_mut().unwrap().bitrate = 320_000;
    let path = out_dir().join("room.mov");
    let mut w = registry()
        .create_writer(&path, &s, &EncodePreferences::default())
        .unwrap();
    let picture = Rgba16Picture {
        width: 64,
        height: 64,
        pixels: &solid(64, 64, [0.5; 3]),
    };
    w.write_video(Time::ZERO, picture).unwrap();
    w.write_audio(&stereo).unwrap();
    w.finish().unwrap();

    let (_, got) = every_channel(&path, AudioFormat::STEREO_48K);
    assert_eq!(got.len(), stereo.len());
    let (mut error, mut level) = (0.0, 0.0);
    let sides = |s: &[f32]| -> Vec<f64> {
        let (pairs, _) = s.as_chunks::<2>();
        pairs.iter().map(|[l, r]| f64::from(l - r)).collect()
    };
    for (got, want) in sides(&got).into_iter().zip(sides(&stereo)) {
        error += (got - want).powi(2);
        level += want.powi(2);
    }
    let off = (error / level).sqrt();
    assert!(off < 0.1, "the room is off by {off:.3} of its level");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn video_times_must_advance() {
    let s = spec(
        VideoCodec::ProRes(ProResProfile::Proxy),
        320,
        240,
        10,
        ChromaSubsampling::Cs422,
    );
    let path = out_dir().join("times.mov");
    let mut w = registry()
        .create_writer(&path, &s, &EncodePreferences::default())
        .unwrap();
    let px = solid(320, 240, [0.5; 3]);
    let pic = Rgba16Picture {
        width: 320,
        height: 240,
        pixels: &px,
    };
    w.write_video(Time::ZERO, pic).unwrap();
    assert!(w.write_video(Time::ZERO, pic).is_err());
    let small = Rgba16Picture {
        width: 160,
        height: 120,
        pixels: &px,
    };
    assert!(
        w.write_video(FrameRate::FPS_24.time_of_frame(1), small)
            .is_err()
    );
    drop(w);
    let _ = std::fs::remove_file(path);
}

#[test]
fn hardware_preference_is_honored() {
    let s = spec(VideoCodec::H264, 640, 360, 8, ChromaSubsampling::Cs420);
    let sw = registry().probe_encoder(
        &s.video,
        &EncodePreferences {
            hardware: HardwarePreference::Avoid,
            ..Default::default()
        },
    );
    if let Some(c) = sw.chosen() {
        assert!(!c.hardware, "{c:?}");
    }
    let prores = spec(
        VideoCodec::ProRes(ProResProfile::Hq),
        640,
        360,
        10,
        ChromaSubsampling::Cs422,
    );
    let hw_only = registry().probe_encoder(
        &prores.video,
        &EncodePreferences {
            hardware: HardwarePreference::Require,
            ..Default::default()
        },
    );
    assert!(
        !hw_only.is_available(),
        "ProRes has no hardware encoder here"
    );
}

/// Top-level box types of an MP4 or MOV file, in order, with where they start.
fn top_level_boxes(path: &Path) -> Vec<(String, usize)> {
    let data = std::fs::read(path).unwrap();
    let mut boxes = Vec::new();
    let mut at = 0usize;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as u64;
        let kind = String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned();
        let size = match size {
            1 => u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()),
            0 => (data.len() - at) as u64,
            s => s,
        };
        boxes.push((kind, at));
        if size < 8 {
            break;
        }
        at += size as usize;
    }
    boxes
}

#[test]
fn fast_start_puts_the_index_first() {
    let mut s = spec(
        VideoCodec::ProRes(ProResProfile::Proxy),
        320,
        240,
        10,
        ChromaSubsampling::Cs422,
    );
    for fast in [true, false] {
        s.fast_start = fast;
        let path = out_dir().join(format!("faststart-{fast}.mov"));
        write(&path, &s, 12, [0.5, 0.5, 0.5]).unwrap();
        let boxes = top_level_boxes(&path);
        let at = |kind| boxes.iter().find(|b| b.0 == kind).expect(kind).1;
        assert_eq!(at("moov") < at("mdat"), fast, "{boxes:?}");
        check_file(&path, &s, 12);
        let _ = std::fs::remove_file(path);
    }
}

/// With the number of pictures known, finishing only fills in the index: a film's gigabytes
/// aren't read and written once more, for minutes in which nobody can cancel. Whatever the
/// index has to list fits its room, and the file takes nothing that wouldn't.
#[test]
fn the_index_of_a_known_number_of_pictures_has_its_room_at_the_front() {
    let prores = VideoCodec::ProRes(ProResProfile::Proxy);
    let reg = registry();
    for (codec, chroma, depth, pictures) in [
        (prores, ChromaSubsampling::Cs422, 10, 1),
        (prores, ChromaSubsampling::Cs422, 10, 7),
        (VideoCodec::H264, ChromaSubsampling::Cs420, 8, 2000),
        (VideoCodec::Hevc, ChromaSubsampling::Cs420, 8, 500),
    ] {
        let mut s = spec(codec, 320, 184, depth, chroma);
        s.video.frame_rate = FrameRate::new(24_000, 1001);
        if !reg
            .probe_encoder(&s.video, &Default::default())
            .is_available()
        {
            eprintln!("skipping {codec}: no encoder");
            continue;
        }
        let path = out_dir().join(format!("room-{pictures}.{}", s.container.extension()));
        let prefs = EncodePreferences {
            max_threads: 2,
            pictures: Some(pictures),
            ..Default::default()
        };
        let mut w = reg.create_writer(&path, &s, &prefs).unwrap();
        let pixels = solid(320, 184, [0.5, 0.4, 0.3]);
        let picture = Rgba16Picture {
            width: 320,
            height: 184,
            pixels: &pixels,
        };
        let time = |n: u64| s.video.frame_rate.time_of_frame(n as i64);
        let second = TimeBase::new(1, 48_000);
        for n in 0..pictures {
            w.write_video(time(n), picture).unwrap();
            let samples =
                time(n + 1).to_ticks(second, Rounding::Up) - time(n).to_ticks(second, Rounding::Up);
            w.write_audio(&vec![0.0; samples as usize * 2]).unwrap();
        }
        // More than was said is refused, and harms nothing.
        let more = w.write_video(time(pictures), picture);
        assert!(matches!(more, Err(MediaError::Unsupported(_))), "{more:?}");
        let more = w.write_audio(&vec![0.0; 48_000]);
        assert!(matches!(more, Err(MediaError::Unsupported(_))), "{more:?}");

        let on_disk = std::fs::read(&path).unwrap();
        let before = on_disk.windows(4).position(|w| w == b"mdat");
        w.finish().unwrap();
        let boxes = top_level_boxes(&path);
        let kinds: Vec<&str> = boxes.iter().map(|b| b.0.as_str()).collect();
        assert!(kinds.starts_with(&["ftyp", "moov", "free"]), "{kinds:?}");
        let (last, at) = boxes.last().unwrap();
        assert_eq!(last, "mdat");
        // The first pictures of a short film may not be on the disk yet.
        match before {
            Some(before) => assert_eq!(before, at + 4, "{codec}: the pictures moved"),
            None => assert!(pictures < 10, "{codec}: nothing written yet"),
        }
        let desc = FfmpegProvider::new().probe(&path).unwrap();
        let (vs, _) = desc.video().unwrap();
        assert_eq!(vs.frame_count, Some(pictures), "{codec}");
        assert_eq!(vs.duration, Some(time(pictures)), "{codec}");
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn bad_paths_and_junk_files_fail_cleanly() {
    let s = spec(
        VideoCodec::ProRes(ProResProfile::Proxy),
        320,
        240,
        10,
        ChromaSubsampling::Cs422,
    );
    // A folder that doesn't exist: an I/O error, not a panic, and nothing created.
    let path = out_dir().join("missing-folder").join("x.mov");
    let err = registry()
        .create_writer(&path, &s, &EncodePreferences::default())
        .unwrap_err();
    assert!(matches!(err, MediaError::Io { .. }), "{err}");
    assert!(!path.exists());
    // Decoding a file that isn't media: an error, not a panic.
    let junk = out_dir().join("junk.mov");
    std::fs::write(&junk, b"not a movie at all").unwrap();
    assert!(FfmpegProvider::new().probe(&junk).is_err());
    assert!(
        FfmpegProvider::new()
            .open_video(&junk, 0, &DecodePreferences::default())
            .is_err()
    );
    assert!(FfmpegProvider::new().stream_times(&junk, 0).is_err());
    let _ = std::fs::remove_file(junk);
}

/// Times of every picture of `path`, and the end of the last.
fn picture_times(path: &Path) -> (Vec<Time>, Option<Time>) {
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        damage: DamagePolicy::Report,
        ..Default::default()
    };
    let mut s = FfmpegProvider::new().open_video(path, 0, &prefs).unwrap();
    let (mut times, mut end) = (Vec::new(), None);
    while let Some(f) = s.next_frame().unwrap() {
        times.push(f.pts);
        end = f.end();
    }
    (times, end)
}

/// All samples of the first channel of `path`'s sound, and when they start.
fn sound(path: &Path, format: AudioFormat) -> (Time, Vec<f32>) {
    let (start, samples) = every_channel(path, format);
    let one = samples.into_iter().step_by(format.channels.into());
    (start, one.collect())
}

/// [`sound`] of all channels, interleaved.
fn every_channel(path: &Path, format: AudioFormat) -> (Time, Vec<f32>) {
    let mut s = FfmpegProvider::new()
        .open_audio_with(path, 1, format, DamagePolicy::Report)
        .unwrap();
    let (mut start, mut samples) = (None, Vec::new());
    while let Some(b) = s.next_block().unwrap() {
        let from = *start.get_or_insert(b.start);
        let rate = Rational::from_int(i64::from(format.sample_rate));
        let frames = samples.len() / usize::from(format.channels);
        let at = from + Time::from_seconds(Rational::from_int(frames as i64) / rate);
        assert_eq!(b.start, at, "sound has no gaps");
        samples.extend(b.samples.iter());
    }
    (start.expect("some sound"), samples)
}

#[test]
fn pictures_and_sound_keep_exact_times() {
    let rates = [
        (24_000, 1001),
        (25, 1),
        (30_000, 1001),
        (60_000, 1001),
        (120, 1),
    ];
    let codecs = [
        (VideoCodec::H264, 8, ChromaSubsampling::Cs420),
        (VideoCodec::Hevc, 8, ChromaSubsampling::Cs420),
        (
            VideoCodec::ProRes(ProResProfile::Proxy),
            10,
            ChromaSubsampling::Cs422,
        ),
    ];
    for (i, (num, den)) in rates.into_iter().enumerate() {
        for (j, (codec, depth, chroma)) in codecs.into_iter().enumerate() {
            for sample_rate in [48_000, 44_100] {
                let what = format!("{codec:?} at {num}/{den}, {sample_rate} Hz");
                let mut s = spec(codec, 64, 64, depth, chroma);
                let rate = FrameRate::new(num, den);
                s.video.frame_rate = rate;
                let format = AudioFormat {
                    sample_rate,
                    ..AudioFormat::STEREO_48K
                };
                s.audio.as_mut().unwrap().format = format;
                let path = out_dir().join(format!("times-{i}-{j}-{sample_rate}.mov"));
                let prefs = EncodePreferences {
                    hardware: HardwarePreference::Avoid,
                    ..Default::default()
                };
                let mut w = match registry().create_writer(&path, &s, &prefs) {
                    Ok(w) => w,
                    Err(MediaError::PathUnavailable { reason, .. }) => {
                        eprintln!("skipping {what}: {reason}");
                        continue;
                    }
                    Err(e) => panic!("{what}: {e}"),
                };
                // Pictures one after another, then some hours later.
                let hours = 3 * 3600 * num / den;
                let frames: Vec<i64> = (0..30).chain(hours..hours + 30).collect();
                let pixels = solid(64, 64, [0.5; 3]);
                for &n in &frames {
                    let picture = Rgba16Picture {
                        width: 64,
                        height: 64,
                        pixels: &pixels,
                    };
                    w.write_video(rate.time_of_frame(n), picture).unwrap();
                }
                // A click every 10,000 samples, and a length no packet has.
                let n = 50_123;
                let tone: Vec<f32> = (0..n)
                    .flat_map(|i| [if i % 10_000 == 5_000 { 0.9 } else { 0.0 }; 2])
                    .collect();
                for part in tone.chunks(2 * 777) {
                    w.write_audio(part).unwrap();
                }
                w.finish().unwrap();

                let (times, end) = picture_times(&path);
                let want: Vec<Time> = frames.iter().map(|&n| rate.time_of_frame(n)).collect();
                assert_eq!(times, want, "{what}");
                assert_eq!(end, Some(rate.time_of_frame(hours + 30)), "{what}");
                let (start, samples) = sound(&path, format);
                assert_eq!((start, samples.len()), (Time::ZERO, n), "{what}");
                let clicks: Vec<usize> = (0..n).filter(|&i| samples[i] > 0.4).collect();
                assert_eq!(clicks, [5_000, 15_000, 25_000, 35_000, 45_000], "{what}");
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[test]
fn what_no_file_can_hold_is_refused() {
    let reg = registry();
    let prefs = EncodePreferences {
        hardware: HardwarePreference::Avoid,
        ..Default::default()
    };
    let prores = VideoCodec::ProRes(ProResProfile::Proxy);
    let good = spec(prores, 64, 64, 10, ChromaSubsampling::Cs422);
    type Change = fn(&mut WriterSpec);
    let changes: [(&str, Change); 6] = [
        ("full-range ProRes", |s| {
            s.video.color.range = ColorRange::Full
        }),
        ("ProRes in MP4", |s| s.container = Container::Mp4),
        ("constant luminance", |s| {
            s.video.color.matrix = MatrixCoefficients::Bt2020Cl
        }),
        ("RGB", |s| s.video.color.matrix = MatrixCoefficients::Rgb),
        ("a matrix nobody knows", |s| {
            s.video.color.matrix = MatrixCoefficients::Other("ycgco".into())
        }),
        ("a rate no encoder takes", |s| {
            s.video.frame_rate = FrameRate::new((24 << 32) + 1, 1 << 32)
        }),
    ];
    for (i, (what, change)) in changes.into_iter().enumerate() {
        let mut s = good.clone();
        change(&mut s);
        let path = out_dir().join(format!("refused-{i}.mov"));
        let e = reg.create_writer(&path, &s, &prefs).expect_err(what);
        assert!(
            matches!(
                e,
                MediaError::Unsupported(_) | MediaError::PathUnavailable { .. }
            ),
            "{what}: {e}"
        );
        assert!(!path.exists(), "{what}: a file was made");
    }

    // Times before the file's start, and beyond what it can count.
    let path = out_dir().join("times-refused.mov");
    let mut w = reg.create_writer(&path, &good, &prefs).unwrap();
    let pixels = solid(64, 64, [0.5; 3]);
    let picture = Rgba16Picture {
        width: 64,
        height: 64,
        pixels: &pixels,
    };
    let before = FrameRate::FPS_24.time_of_frame(-1);
    for time in [before, Time::from_seconds(Rational::from_int(i64::MAX))] {
        assert!(w.write_video(time, picture).is_err(), "{time:?}");
    }
    // A picture that was refused isn't missing: the file goes on.
    w.write_video(Time::ZERO, picture).unwrap();
    assert_eq!(w.finish().unwrap().video_frames, 1);
    let _ = std::fs::remove_file(path);
}
