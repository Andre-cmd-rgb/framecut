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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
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
    for prefs in [software(), DecodePreferences { hardware: HardwarePreference::Prefer, ..Default::default() }] {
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
        assert_eq!(s.info().path, path_before, "same decoder path after a switch");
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
