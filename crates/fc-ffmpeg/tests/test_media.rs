//! Checks the FFmpeg provider against the test media manifest (`testdata/manifest.json`).
//! Every test skips quietly when the footage in `media/` is missing.

use std::path::{Path, PathBuf};
use std::time::Instant;

use fc_core::{FrameRate, Rational, Time};
use fc_ffmpeg::{FfmpegHwFrame, FfmpegProvider};
use fc_media::{
    AudioFormat, DecodePath, DecodePreferences, FrameData, HardwarePreference, MediaProvider,
    StreamKind, TransferCharacteristic, VideoSession,
};
use serde_json::Value;

fn repo() -> PathBuf {
    // The run-time value first: tests run from a prebuilt archive (scripts/run-tests.sh)
    // get this checkout, while env! holds the build machine's path.
    Path::new(
        &std::env::var_os("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into()),
    )
    .join("../..")
}

fn manifest() -> Value {
    let text = std::fs::read_to_string(repo().join("testdata/manifest.json")).expect("manifest");
    serde_json::from_str(&text).expect("valid manifest")
}

fn media(file: &str) -> Option<PathBuf> {
    let p = repo().join("media").join(file);
    if p.exists() {
        Some(p)
    } else {
        eprintln!("skipping: {} not present", p.display());
        None
    }
}

fn clip(id: &str) -> Value {
    manifest()["clips"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()
        .clone()
}

fn rate(v: &Value) -> FrameRate {
    FrameRate::new(v[0].as_i64().unwrap(), v[1].as_i64().unwrap())
}

fn software() -> DecodePreferences {
    DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 8,
        keep_on_gpu: false,
        ..Default::default()
    }
}

#[test]
fn probes_match_manifest() {
    let provider = FfmpegProvider::new();
    for c in manifest()["clips"].as_array().unwrap() {
        for (role, entry) in [("original", &c["original"]), ("proxy", &c["proxy"])] {
            let Some(path) = media(entry["file"].as_str().unwrap()) else {
                continue;
            };
            let desc = provider.probe(&path).unwrap();
            let (stream, video) = desc.video().expect("video stream");
            let ctx = format!("{} {role}", c["id"]);
            assert_eq!(stream.codec, entry["codec"].as_str().unwrap(), "{ctx}");
            assert_eq!(
                stream.profile.as_deref(),
                entry["profile"].as_str(),
                "{ctx}"
            );
            assert_eq!(
                (video.width as u64, video.height as u64),
                (
                    entry["width"].as_u64().unwrap(),
                    entry["height"].as_u64().unwrap()
                ),
                "{ctx}"
            );
            assert_eq!(
                video.pixel.format,
                entry["pix_fmt"].as_str().unwrap(),
                "{ctx}"
            );
            assert_eq!(stream.frame_count, entry["frames"].as_u64(), "{ctx}");
            if role == "original" {
                assert_eq!(
                    video.rotation as u64,
                    entry["rotation"].as_u64().unwrap(),
                    "{ctx}"
                );
                assert_eq!(
                    video.nominal_rate,
                    Some(rate(&entry["nominal_rate"])),
                    "{ctx}"
                );
                assert_eq!(
                    video.average_rate,
                    Some(rate(&entry["average_rate"])),
                    "{ctx}"
                );
                let expect_709 = c["color"]["transfer"] == "bt709";
                assert_eq!(
                    video.color.transfer == TransferCharacteristic::Bt709,
                    expect_709,
                    "{ctx}"
                );
            }
            assert!(desc.audio().is_some(), "{ctx}: audio stream");
        }
    }
}

#[test]
fn audio_starts_after_video() {
    let c = clip("C075");
    let Some(path) = media(c["original"]["file"].as_str().unwrap()) else {
        return;
    };
    let desc = FfmpegProvider::new().probe(&path).unwrap();
    let (audio, info) = desc.audio().unwrap();
    assert_eq!(info.sample_rate, 48_000);
    assert_eq!(
        audio.start,
        Some(Time::from_seconds(Rational::new(800, 48_000)))
    );
}

/// Decodes every frame and returns their presentation times.
fn all_pts(session: &mut dyn VideoSession) -> Vec<Time> {
    let mut pts = Vec::new();
    while let Some(f) = session.next_frame().unwrap() {
        pts.push(f.pts);
    }
    pts
}

#[test]
fn proxy_and_original_share_timestamps() {
    let provider = FfmpegProvider::new();
    for id in ["C075", "C705", "C053"] {
        let c = clip(id);
        let (Some(orig), Some(proxy)) = (
            media(c["original"]["file"].as_str().unwrap()),
            media(c["proxy"]["file"].as_str().unwrap()),
        ) else {
            continue;
        };
        let mut a = provider.open_video(&orig, 0, &software()).unwrap();
        let mut b = provider.open_video(&proxy, 0, &software()).unwrap();
        let (pa, pb) = (all_pts(a.as_mut()), all_pts(b.as_mut()));
        assert_eq!(
            pa.len() as u64,
            c["original"]["frames"].as_u64().unwrap(),
            "{id}"
        );
        assert!(
            pa.windows(2).all(|w| w[0] < w[1]),
            "{id}: pts must increase"
        );
        assert_eq!(pa, pb, "{id}: proxy timestamps must match the original");
        assert_eq!(pa[0], Time::ZERO, "{id}");
    }
}

#[test]
fn exact_seek_returns_displayed_frame() {
    let c = clip("C057");
    let Some(path) = media(c["proxy"]["file"].as_str().unwrap()) else {
        return;
    };
    let provider = FfmpegProvider::new();
    let mut s = provider.open_video(&path, 0, &software()).unwrap();
    let pts = all_pts(s.as_mut());
    for &i in &[0usize, 1, 59, 300, pts.len() / 2, pts.len() - 1] {
        // Exactly on a frame, and halfway into it.
        let on = pts[i];
        s.seek(on).unwrap();
        assert_eq!(
            s.next_frame().unwrap().unwrap().pts,
            on,
            "seek to frame {i}"
        );
        if i + 1 < pts.len() {
            let mid = Time::from_seconds(
                (pts[i].seconds() + pts[i + 1].seconds()) / Rational::from_int(2),
            );
            s.seek(mid).unwrap();
            assert_eq!(
                s.next_frame().unwrap().unwrap().pts,
                on,
                "seek into frame {i}"
            );
            // Decoding continues in order after a seek.
            assert_eq!(
                s.next_frame().unwrap().unwrap().pts,
                pts[i + 1],
                "frame after {i}"
            );
        }
    }
    // Backwards after forwards.
    s.seek(pts[10]).unwrap();
    assert_eq!(s.next_frame().unwrap().unwrap().pts, pts[10]);
}

#[test]
fn cpu_frames_have_planes() {
    let c = clip("C075");
    let Some(path) = media(c["proxy"]["file"].as_str().unwrap()) else {
        return;
    };
    let mut s = FfmpegProvider::new()
        .open_video(&path, 0, &software())
        .unwrap();
    let f = s.next_frame().unwrap().unwrap();
    assert_eq!(f.layout.format, "yuv420p10le");
    let FrameData::Cpu(planes) = &f.data else {
        panic!("expected CPU frame")
    };
    assert_eq!(planes.plane_count(), 3);
    assert!(planes.stride(0) >= 1920 * 2);
    assert_eq!(planes.plane(0).len(), planes.stride(0) * 1080);
    assert_eq!(planes.plane(1).len(), planes.stride(1) * 540);
}

#[test]
fn hardware_decode_or_clean_fallback() {
    let kinds = fc_ffmpeg::available_device_kinds();
    eprintln!("hardware devices: {kinds:?}");
    let provider = FfmpegProvider::new();
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: 8,
        keep_on_gpu: true,
        ..Default::default()
    };

    // Proxy: 10-bit 4:2:0 HEVC decodes in hardware on any recent GPU.
    let c = clip("C075");
    if let Some(proxy) = media(c["proxy"]["file"].as_str().unwrap()) {
        let mut s = provider.open_video(&proxy, 0, &prefs).unwrap();
        let first = s.next_frame().unwrap().unwrap();
        eprintln!("proxy: {:?} -> {:?}", s.info(), first.data);
        if !kinds.is_empty() {
            assert!(
                matches!(s.info().path, DecodePath::Hardware { .. }),
                "{:?}",
                s.info()
            );
            let FrameData::Gpu(surface) = &first.data else {
                panic!("expected GPU frame")
            };
            let hw = surface
                .as_any()
                .downcast_ref::<FfmpegHwFrame>()
                .expect("FFmpeg hardware frame");
            assert!(!hw.native_handles().0.is_null());
            assert_eq!(first.layout.format, "p010le");
        }
        let n = 1 + all_pts(s.as_mut()).len();
        assert_eq!(n as u64, c["proxy"]["frames"].as_u64().unwrap());
    }

    // Original: whatever the GPU can't decode must fall back to software with a reason, and
    // still deliver every frame.
    if let Some(orig) = media(c["original"]["file"].as_str().unwrap()) {
        let mut s = provider.open_video(&orig, 0, &prefs).unwrap();
        let t = Instant::now();
        let n = all_pts(s.as_mut()).len();
        eprintln!("original: {:?}, {n} frames in {:?}", s.info(), t.elapsed());
        assert_eq!(n as u64, c["original"]["frames"].as_u64().unwrap());
        if matches!(s.info().path, DecodePath::Software { .. }) && !kinds.is_empty() {
            assert!(s.info().fallback_reason.is_some());
        }
    }
}

#[test]
fn every_codec_in_the_set_decodes() {
    let provider = FfmpegProvider::new();
    for id in ["C119", "C128", "C120"] {
        let c = clip(id);
        let Some(path) = media(c["original"]["file"].as_str().unwrap()) else {
            continue;
        };
        let mut s = provider.open_video(&path, 0, &software()).unwrap();
        let n = all_pts(s.as_mut()).len() as u64;
        assert_eq!(n, c["original"]["frames"].as_u64().unwrap(), "{id}");
    }
}

#[test]
fn audio_decodes_to_mix_format_and_seeks() {
    let c = clip("C075");
    let Some(path) = media(c["proxy"]["file"].as_str().unwrap()) else {
        return;
    };
    let provider = FfmpegProvider::new();
    let desc = provider.probe(&path).unwrap();
    let idx = desc
        .streams
        .iter()
        .find(|s| matches!(s.kind, StreamKind::Audio(_)))
        .unwrap()
        .index;
    let mut a = provider
        .open_audio(&path, idx, AudioFormat::STEREO_48K)
        .unwrap();
    let mut frames = 0usize;
    let first = a.next_block().unwrap().unwrap();
    assert_eq!(first.start, Time::from_seconds(Rational::new(800, 48_000)));
    frames += first.frames();
    while let Some(b) = a.next_block().unwrap() {
        assert!(b.samples.iter().all(|s| s.is_finite() && s.abs() <= 1.5));
        frames += b.frames();
    }
    // About 6.885 s of audio.
    assert!((frames as i64 - 330_500).abs() < 2048, "{frames}");

    let target = Time::from_secs_int(3);
    a.seek(target).unwrap();
    let b = a.next_block().unwrap().unwrap();
    assert!(
        b.start <= target + Time::from_seconds(Rational::new(1, 48_000))
            && b.start >= target - Time::from_seconds(Rational::new(1, 48_000)),
        "{:?}",
        b.start
    );
}

#[test]
fn switching_sources_keeps_the_decoder_and_frames_match() {
    let (Some(a), Some(b), Some(other)) = (
        media("iphone/Proxy/A001_06150832_C075.mov"),
        media("iphone/Proxy/A001_06150834_C076.mov"),
        media("iphone/Proxy/A001_06101859_C057.mov"),
    ) else {
        return;
    };
    let provider = FfmpegProvider::new();
    for prefs in [
        software(),
        DecodePreferences {
            hardware: HardwarePreference::Prefer,
            ..Default::default()
        },
    ] {
        let mut fresh = provider.open_video(&b, 0, &prefs).unwrap();
        let expected = all_pts(fresh.as_mut());

        let mut s = provider.open_video(&a, 0, &prefs).unwrap();
        for _ in 0..30 {
            s.next_frame().unwrap();
        }
        let path_before = s.info().path.clone();
        // A 720p clip is a different format: refused, nothing changes.
        assert!(!s.switch_source(&other, 0).unwrap());
        assert!(s.switch_source(&b, 0).unwrap());
        assert_eq!(
            s.info().path,
            path_before,
            "same decoder path after a switch"
        );
        s.seek(Time::ZERO).unwrap();
        let got = all_pts(s.as_mut());
        assert_eq!(got, expected, "{:?}", s.info().path);
        // And back, mid-clip.
        assert!(s.switch_source(&a, 0).unwrap());
        let t = Time::from_secs_int(3);
        s.seek(t).unwrap();
        let f = s.next_frame().unwrap().unwrap();
        assert_eq!(f.pts, Time::from_seconds(Rational::new(72, 24)));
    }
}

#[test]
fn stream_times_match_decoded_frames() {
    let provider = FfmpegProvider::new();
    let cases = [
        ("C075", "proxy"),
        ("C057", "proxy"),
        ("C705", "proxy"),
        ("C119", "original"),
        ("C128", "original"),
    ];
    for (id, which) in cases {
        let c = clip(id);
        let Some(path) = media(c[which]["file"].as_str().unwrap()) else {
            continue;
        };
        let t = Instant::now();
        let times = provider.stream_times(&path, 0).unwrap();
        let took = t.elapsed();
        let mut s = provider.open_video(&path, 0, &software()).unwrap();
        let pts = all_pts(s.as_mut());
        eprintln!("{id} {which}: {times:?} in {took:?}");
        assert_eq!(times.first, pts[0], "{id} {which}: first");
        assert_eq!(times.last, *pts.last().unwrap(), "{id} {which}: last");
        let d = times.last_duration.expect("MOV records sample durations");
        assert!(d > Time::ZERO, "{id} {which}: {d:?}");
    }
}

#[test]
fn stream_times_refuse_audio_and_missing_files() {
    let provider = FfmpegProvider::new();
    let err = provider
        .stream_times(Path::new("no/such/file.mov"), 0)
        .unwrap_err();
    assert!(matches!(err, fc_media::MediaError::NotFound(_)), "{err}");
    let c = clip("C075");
    let Some(path) = media(c["proxy"]["file"].as_str().unwrap()) else {
        return;
    };
    let desc = provider.probe(&path).unwrap();
    let audio = desc.audio().unwrap().0.index;
    assert!(provider.stream_times(&path, audio).is_err());
}

#[test]
fn audio_after_a_seek_matches_continuous_decoding() {
    let c = clip("C075");
    let Some(path) = media(c["original"]["file"].as_str().unwrap()) else {
        return;
    };
    let provider = FfmpegProvider::new();
    let desc = provider.probe(&path).unwrap();
    let idx = desc.audio().unwrap().0.index;
    let format = AudioFormat::STEREO_48K;
    let rate = i64::from(format.sample_rate);

    // Every sample, by its index from time zero.
    let mut all: Vec<f32> = Vec::new();
    let mut first_index = None;
    let mut a = provider.open_audio(&path, idx, format).unwrap();
    while let Some(b) = a.next_block().unwrap() {
        let start = (b.start.seconds() * Rational::from_int(rate)).round();
        let at = *first_index.get_or_insert(start);
        let offset = ((start - at) * 2) as usize;
        assert_eq!(offset, all.len(), "blocks are contiguous");
        all.extend_from_slice(&b.samples);
    }
    let at0 = first_index.unwrap();

    // A seek lands mid-frame (AAC frames are 1024 samples); the samples there must be the
    // ones continuous decoding produced, not a frame decoded without its predecessor.
    for target in [
        Time::from_seconds(Rational::new(3 * 48_000 + 517, 48_000)),
        Time::from_seconds(Rational::new(48_000 + 3, 48_000)),
    ] {
        a.seek(target).unwrap();
        let b = a.next_block().unwrap().unwrap();
        assert_eq!(b.start, target, "starts exactly at the target");
        let index = (b.start.seconds() * Rational::from_int(rate)).round() - at0;
        let want = &all[index as usize * 2..][..b.samples.len()];
        let worst = b
            .samples
            .iter()
            .zip(want)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-6, "{target:?}: samples differ by up to {worst}");
    }
}

#[test]
fn formats_the_gpu_rejects_are_remembered() {
    let kinds = fc_ffmpeg::available_device_kinds();
    let c = clip("C075");
    let (Some(orig), false) = (
        media(c["original"]["file"].as_str().unwrap()),
        kinds.is_empty(),
    ) else {
        return;
    };
    let provider = FfmpegProvider::new();
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: 8,
        ..Default::default()
    };
    let mut first = provider.open_video(&orig, 0, &prefs).unwrap();
    first.next_frame().unwrap().unwrap();
    eprintln!("first session: {:?}", first.info());
    if matches!(first.info().path, DecodePath::Hardware { .. }) {
        eprintln!("this GPU decodes the original; nothing to remember");
        return;
    }
    // The second session knows before decoding anything.
    let t = Instant::now();
    let second = provider.open_video(&orig, 0, &prefs).unwrap();
    eprintln!(
        "second session: {:?} opened in {:?}",
        second.info(),
        t.elapsed()
    );
    assert!(matches!(
        second.info().path,
        DecodePath::Software { threads: 8 }
    ));
    let reason = second.info().fallback_reason.clone().expect("says why");
    assert_eq!(reason.cause, fc_media::FallbackCause::Format);
    let reason = reason.detail;
    assert!(reason.contains("earlier"), "{reason}");
    // And "require" fails at once instead of after a test decode.
    let err = provider
        .open_video(
            &orig,
            0,
            &DecodePreferences {
                hardware: HardwarePreference::Require,
                ..prefs.clone()
            },
        )
        .unwrap_err();
    assert!(
        matches!(err, fc_media::MediaError::PathUnavailable { .. }),
        "{err}"
    );
}

#[test]
fn exact_seek_across_codecs() {
    let provider = FfmpegProvider::new();
    for (id, which) in [
        ("C119", "original"),
        ("C705", "proxy"),
        ("C128", "original"),
    ] {
        let c = clip(id);
        let Some(path) = media(c[which]["file"].as_str().unwrap()) else {
            continue;
        };
        let mut s = provider.open_video(&path, 0, &software()).unwrap();
        let pts = all_pts(s.as_mut());
        let n = pts.len();
        for i in [0, 1, 2, 7, 23, 24, 25, n / 3, n / 2 + 1, n - 2, n - 1] {
            s.seek(pts[i]).unwrap();
            assert_eq!(
                s.next_frame().unwrap().unwrap().pts,
                pts[i],
                "{id} {which}: seek to frame {i}"
            );
            if i + 1 < n {
                assert_eq!(
                    s.next_frame().unwrap().unwrap().pts,
                    pts[i + 1],
                    "{id} {which}: frame after {i}"
                );
            }
        }
        // Before the first frame shows the first frame.
        s.seek(pts[0] - Time::from_secs_int(1)).unwrap();
        assert_eq!(s.next_frame().unwrap().unwrap().pts, pts[0], "{id}");
    }
}
