//! The catalog against the real test set (`testdata/manifest.json`), through the FFmpeg
//! provider. Every test skips quietly when the footage in `media/` is missing. Run with
//! `--release` for realistic timings; `--nocapture` prints them.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::{TempDir, on_battery, plugged_in};
use fc_catalog::identity::read_slices;
use fc_catalog::pairing::{decode_frame_span, packet_frame_span};
use fc_catalog::thumbnail::{render_thumbnail, render_thumbnail_reference};
use fc_catalog::{
    CalendarDate, Catalog, DaySource, IdentityCheck, IdentityDifference, ImportEvent,
    ImportOptions, ImportSummary, Importer, MatchQuality, PairingStatus, PictureShape, ProbeCache,
    SourceCheck, SourceIdentity, SourceRole, Thumbnail, ThumbnailEvent, ThumbnailPriority,
    ThumbnailSize, Thumbnailer,
};
use fc_color::ProfileRegistry;
use fc_core::{IdAllocator, MediaId, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{DecodePreferences, HardwarePreference, ProviderRegistry};
use fc_power::PowerProfile;
use serde_json::Value;

/// The repository root. Read at run time: a test archive built elsewhere runs here with
/// `CARGO_MANIFEST_DIR` remapped by nextest.
fn repo() -> PathBuf {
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

fn clips() -> Vec<Value> {
    manifest()["clips"].as_array().unwrap().clone()
}

/// `media/iphone`, if every original and proxy in the manifest is there.
fn test_set() -> Option<PathBuf> {
    let media = repo().join("media");
    for c in clips() {
        for role in ["original", "proxy"] {
            let p = media.join(c[role]["file"].as_str().unwrap());
            if !p.exists() {
                eprintln!("skipping: {} not present", p.display());
                return None;
            }
        }
    }
    Some(media.join("iphone"))
}

fn registry() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(FfmpegProvider::new()));
    r
}

fn importer(cache: &Path) -> Importer {
    Importer::new(
        registry(),
        Arc::new(ProfileRegistry::with_builtins()),
        ProbeCache::new(cache),
    )
}

struct Imported {
    catalog: Catalog,
    summary: ImportSummary,
    first_clip: Duration,
    all_clips: Duration,
}

fn import(importer: &Importer, folder: &Path, power: &PowerProfile) -> Imported {
    let start = Instant::now();
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let job = importer.import_folder(folder, power, ImportOptions::default());
    let (mut first_clip, mut all_clips, mut summary) = (None, Duration::ZERO, None);
    for event in job.events().iter() {
        if matches!(event, ImportEvent::Clip { .. }) {
            first_clip.get_or_insert(start.elapsed());
            all_clips = start.elapsed();
        }
        if let ImportEvent::Failed { path, error, .. } = &event {
            panic!("{}: {error}", path.display());
        }
        catalog.apply(&event, &mut ids);
        if let ImportEvent::Finished(s) = event {
            summary = Some(s);
        }
    }
    Imported {
        catalog,
        summary: summary.expect("Finished event"),
        first_clip: first_clip.unwrap_or_default(),
        all_clips,
    }
}

fn id_of(catalog: &Catalog, clip: &Value) -> MediaId {
    let name = Path::new(clip["original"]["file"].as_str().unwrap())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    catalog
        .entries()
        .find(|e| e.file_name() == name)
        .unwrap_or_else(|| panic!("{name} missing from the catalog"))
        .id
}

/// Recording days from the clips' local creation dates.
fn expected_day(id: &str) -> CalendarDate {
    let (m, d) = match id {
        "C053" | "C057" => (6, 10),
        "C075" | "C076" => (6, 15),
        "C119" | "C120" => (7, 20),
        "C128" => (7, 23),
        "C451" => (7, 29),
        "C705" => (8, 8),
        other => panic!("no expected day for {other}"),
    };
    CalendarDate::new(2026, m, d).unwrap()
}

#[test]
fn imports_the_test_set() {
    let Some(folder) = test_set() else {
        return;
    };
    let cache = TempDir::new("footage-import");
    let cold = import(&importer(cache.path()), &folder, &plugged_in());
    let s = &cold.summary;
    eprintln!(
        "cold import: first clip after {:?}, all {} clips after {:?}, finished (with {} \
         timestamp decodes) after {:?}",
        cold.first_clip, s.clips, cold.all_clips, s.decoded_spans, s.elapsed
    );
    assert_eq!(s.clips, 9, "{s:?}");
    assert_eq!(s.proxies, 9);
    assert_eq!(s.verified, 9);
    assert_eq!(s.not_usable, 0);
    assert_eq!(s.probed, 18);
    assert_eq!(
        s.decoded_spans, 18,
        "9 metadata-matched pairs, two files each"
    );
    assert_eq!((s.skipped, s.failed), (0, 0));

    let catalog = &cold.catalog;
    assert_eq!(catalog.len(), 9);
    assert!(
        catalog
            .entries()
            .all(|e| e.path().parent().unwrap().file_name().unwrap() == "iphone"),
        "proxies must not be clips of their own"
    );
    for c in clips() {
        let name = c["id"].as_str().unwrap();
        let entry = catalog.get(id_of(catalog, &c)).unwrap();
        let pairing = entry.proxy.as_ref().expect("every clip has a camera proxy");
        // Every camera proxy is usable, including C119/C120's: stored 16:9 with 3:4 pixels,
        // they display the same 4:3 picture as their square-pixel 1920x1440 originals.
        assert_eq!(pairing.status(), PairingStatus::Verified, "{name}");
        let preview = entry.preview_source();
        assert_eq!(preview.role, SourceRole::Proxy, "{name}");
        assert_eq!(entry.thumbnail_source().0, SourceRole::Proxy, "{name}");
        assert!(preview.mapping.is_identity());
        let t = Time::from_secs_int(1);
        assert_eq!(preview.mapping.to_proxy(t), t);
        let (o, p) = (
            entry.original.frame_span.unwrap(),
            pairing.file.as_ref().unwrap().frame_span.unwrap(),
        );
        assert_eq!(o, p, "{name}");
        assert_eq!(o.first, Time::ZERO, "{name}");
        let proxy_shape = PictureShape::of(pairing.file.as_ref().unwrap().video().unwrap().1);
        let original_shape = PictureShape::of(entry.video().unwrap());
        if name == "C119" || name == "C120" {
            assert_eq!(
                (original_shape, proxy_shape),
                (
                    PictureShape {
                        width: 1920,
                        height: 1440,
                        pixel_aspect: (1, 1)
                    },
                    PictureShape {
                        width: 1920,
                        height: 1080,
                        pixel_aspect: (3, 4)
                    }
                ),
                "{name}"
            );
        }
        assert!(
            entry.warnings().is_empty(),
            "{name}: {:?}",
            entry.warnings()
        );
        assert_eq!(
            entry.input_profile(),
            c["color"]["expected_profile"].as_str(),
            "{name}: {}",
            entry.profile.explanation()
        );
        let day = entry.recorded.as_ref().unwrap();
        assert_eq!(day.date, expected_day(name), "{name}");
        assert!(matches!(day.source, DaySource::LocalTag { .. }), "{name}");
        let identity = entry.identity().expect("originals are identified");
        assert_eq!(identity.size, entry.original.stamp.size, "{name}");
        assert!(!identity.streams.is_empty(), "{name}");
        assert!(identity.created.is_some(), "{name}");
    }

    let days = catalog.days();
    let summary: Vec<(String, usize)> = days
        .iter()
        .map(|d| (d.date.unwrap().to_string(), d.entries.len()))
        .collect();
    assert_eq!(
        summary,
        [
            ("2026-06-10", 2),
            ("2026-06-15", 2),
            ("2026-07-20", 2),
            ("2026-07-23", 1),
            ("2026-07-29", 1),
            ("2026-08-08", 1),
        ]
        .map(|(d, n)| (d.to_string(), n))
    );
    // Recording order within a day: C053 (13:10) before C057 (18:59).
    let first = catalog.get(days[0].entries[0]).unwrap();
    assert!(first.file_name().ends_with("C053.mov"));

    // Warm: a new importer on the same cache reads everything back without probing or
    // decoding, and the pairings come back verified.
    let warm = import(&importer(cache.path()), &folder, &plugged_in());
    let w = &warm.summary;
    eprintln!(
        "warm import: first clip after {:?}, finished after {:?}",
        warm.first_clip, w.elapsed
    );
    assert_eq!(
        (w.probed, w.cache_hits, w.decoded_spans),
        (0, 18, 0),
        "{w:?}"
    );
    assert_eq!((w.verified, w.not_usable), (9, 0));
    // Ids follow completion order, so compare by path.
    for a in cold.catalog.entries() {
        let b = warm
            .catalog
            .get(warm.catalog.find_by_path(a.path()).unwrap())
            .unwrap();
        assert_eq!(a.original, b.original);
        assert_eq!(a.proxy, b.proxy);
        assert_eq!(a.recorded, b.recorded);
        assert_eq!(a.profile, b.profile);
    }

    // Battery import with FFmpeg still verifies all 9 proxies eagerly via packet timestamps.
    let bat_cache = TempDir::new("footage-import-battery");
    let bat = import(&importer(bat_cache.path()), &folder, &on_battery());
    let bs = &bat.summary;
    eprintln!(
        "battery cold import: first clip after {:?}, all {} clips verified after {:?}",
        bat.first_clip, bs.clips, bs.elapsed
    );
    assert_eq!(
        (bs.clips, bs.proxies, bs.verified, bs.deferred),
        (9, 9, 9, 0)
    );
    for e in bat.catalog.entries() {
        assert_eq!(e.preview_source().role, SourceRole::Proxy);
    }
}

/// Packet timestamps give the same first and last pictures as decoding, on every original and
/// proxy: B-frames reorder all of them, and their MOV edit lists shift the timestamps.
#[test]
fn packet_spans_match_decoded_spans_on_the_test_set() {
    let Some(_) = test_set() else {
        return;
    };
    let reg = registry();
    let prefs = fc_catalog::import::verification_preferences(&on_battery());
    for c in clips() {
        for role in ["original", "proxy"] {
            let path = repo().join("media").join(c[role]["file"].as_str().unwrap());
            let desc = reg.probe(&path).unwrap();
            let (stream, _) = desc.video().unwrap();
            let end = stream
                .duration
                .or(desc.duration)
                .map(|d| stream.start.unwrap_or_default().max(Time::ZERO) + d);
            let packets = packet_frame_span(&reg, &path, stream.index).unwrap();
            let decoded = decode_frame_span(&reg, &path, stream.index, end, &prefs).unwrap();
            assert_eq!(packets, decoded, "{} {role}", c["id"]);
        }
    }
}

/// Mean luma, luma standard deviation and mean saturation (max − min) in 0..1.
fn picture_stats(t: &Thumbnail) -> (f64, f64, f64) {
    let px: Vec<[f64; 3]> = t
        .rgba
        .chunks(4)
        .map(|p| [p[0], p[1], p[2]].map(|v| f64::from(v) / 255.0))
        .collect();
    let n = px.len() as f64;
    let luma: Vec<f64> = px
        .iter()
        .map(|p| 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2])
        .collect();
    let mean = luma.iter().sum::<f64>() / n;
    let sd = (luma.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / n).sqrt();
    let sat = px
        .iter()
        .map(|p| p.iter().cloned().fold(0.0, f64::max) - p.iter().cloned().fold(1.0, f64::min))
        .sum::<f64>()
        / n;
    (mean, sd, sat)
}

#[test]
fn thumbnails_of_the_test_set() {
    let Some(folder) = test_set() else {
        return;
    };
    let cache = TempDir::new("footage-thumbs");
    let imported = import(&importer(cache.path()), &folder, &plugged_in());
    let catalog = &imported.catalog;
    let profiles = ProfileRegistry::with_builtins();
    let by_id: HashMap<String, MediaId> = clips()
        .iter()
        .map(|c| (c["id"].as_str().unwrap().to_string(), id_of(catalog, c)))
        .collect();

    let (thumbs, events) = Thumbnailer::new(registry(), Some(cache.path()), &plugged_in());
    let expected = [
        ("C075", (320, 180), SourceRole::Proxy),
        ("C076", (101, 180), SourceRole::Proxy),
        // Anamorphic proxies: 1920x1080 stored, 4:3 displayed.
        ("C119", (240, 180), SourceRole::Proxy),
        ("C120", (240, 180), SourceRole::Proxy),
        ("C128", (101, 180), SourceRole::Proxy),
    ];
    let start = Instant::now();
    let mut tickets = HashMap::new();
    for (name, _, role) in expected {
        let spec = catalog
            .thumbnail_spec(by_id[name], &profiles, None, ThumbnailSize::DEFAULT)
            .unwrap();
        assert_eq!(spec.role, role, "{name}");
        let t = thumbs.request(spec, ThumbnailPriority::Visible);
        tickets.insert(t.id(), name);
    }
    let mut got = HashMap::new();
    for _ in 0..expected.len() {
        match events.recv().unwrap() {
            ThumbnailEvent::Ready {
                ticket,
                thumbnail,
                cached,
                ..
            } => {
                assert!(!cached);
                let name = tickets[&ticket];
                eprintln!(
                    "thumbnail {name}: {}x{} after {:?}",
                    thumbnail.width,
                    thumbnail.height,
                    start.elapsed()
                );
                got.insert(name, thumbnail);
            }
            ThumbnailEvent::Failed { ticket, error, .. } => {
                panic!("{}: {error}", tickets[&ticket])
            }
        }
    }
    for (name, size, _) in expected {
        let t = &got[name];
        assert_eq!((t.width, t.height), size, "{name}");
        assert_eq!(t.rgba.len(), (size.0 * size.1 * 4) as usize);
    }

    // Apple Log converted through its profile has real contrast and color; the same frame
    // shown undecoded is the flat grey of a log signal.
    let managed = &got["C075"];
    let mut raw_spec = catalog
        .thumbnail_spec(by_id["C075"], &profiles, None, ThumbnailSize::DEFAULT)
        .unwrap();
    raw_spec.profile = None;
    let raw = render_thumbnail(&raw_spec, &registry(), &AtomicBool::new(false)).unwrap();
    let (m_mean, m_sd, m_sat) = picture_stats(managed);
    let (r_mean, r_sd, r_sat) = picture_stats(&raw);
    eprintln!(
        "C075 Apple Log: managed mean {m_mean:.3} sd {m_sd:.3} sat {m_sat:.3}; \
         undecoded mean {r_mean:.3} sd {r_sd:.3} sat {r_sat:.3}"
    );
    assert!(m_sd > 1.3 * r_sd, "contrast: {m_sd} vs {r_sd}");
    assert!(m_sat > 1.5 * r_sat, "saturation: {m_sat} vs {r_sat}");
    assert!(m_sd > 0.08, "a real picture, not a flat field: {m_sd}");
    // Rec.709 footage goes through the Rec.709 profile and is not flat either.
    let (_, sd709, _) = picture_stats(&got["C128"]);
    assert!(sd709 > 0.08, "{sd709}");

    // The second request for the same picture comes from the disk cache.
    let spec = catalog
        .thumbnail_spec(by_id["C075"], &profiles, None, ThumbnailSize::DEFAULT)
        .unwrap();
    let again = thumbs.request(spec, ThumbnailPriority::Visible);
    let t = Instant::now();
    match events.recv().unwrap() {
        ThumbnailEvent::Ready {
            ticket,
            thumbnail,
            cached,
            ..
        } => {
            assert_eq!(ticket, again.id());
            assert!(cached);
            assert_eq!(*thumbnail, **managed);
            eprintln!("cached thumbnail after {:?}", t.elapsed());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn fast_thumbnails_match_reference_pipeline_on_real_clips() {
    let Some(folder) = test_set() else {
        return;
    };
    let cache = TempDir::new("footage-thumb-acc");
    let imported = import(&importer(cache.path()), &folder, &on_battery());
    let catalog = &imported.catalog;
    let profiles = ProfileRegistry::with_builtins();
    let reg = registry();
    let cancelled = AtomicBool::new(false);

    // Every clip's proxy (10-bit 4:2:0, landscape/portrait/anamorphic, Apple Log + Rec.709),
    // plus originals covering 10-bit 4:2:2 HEVC (C075), 8-bit 4:2:0 H.264 (C128) and ProRes (C120).
    for c in clips() {
        let name = c["id"].as_str().unwrap();
        let id = id_of(catalog, &c);
        let spec = catalog
            .thumbnail_spec(id, &profiles, None, ThumbnailSize::DEFAULT)
            .unwrap();
        let fast = render_thumbnail(&spec, &reg, &cancelled).unwrap();
        let reference = render_thumbnail_reference(&spec, &reg, &cancelled).unwrap();
        assert_eq!(
            (fast.width, fast.height),
            (reference.width, reference.height),
            "{name}"
        );
        assert_eq!(fast.color, reference.color, "{name}");
        let max_err = fast
            .rgba
            .iter()
            .zip(&reference.rgba)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        assert!(
            max_err <= 1,
            "{name} proxy: max channel diff {max_err}/255 exceeds 1/255"
        );
    }

    for name in ["C075", "C128", "C120"] {
        let c = clips()
            .into_iter()
            .find(|c| c["id"].as_str() == Some(name))
            .unwrap();
        let id = id_of(catalog, &c);
        let mut spec = catalog
            .thumbnail_spec(id, &profiles, None, ThumbnailSize::DEFAULT)
            .unwrap();
        let entry = catalog.get(id).unwrap();
        let (stream, video) = entry.original.video().unwrap();
        spec.role = SourceRole::Original;
        spec.path = entry.original.path().to_path_buf();
        spec.stamp = entry.original.stamp;
        spec.stream = stream.index;
        spec.rotation = video.rotation;
        spec.sample_aspect_ratio = video.sample_aspect_ratio;
        spec.tagged = video.color.clone();
        let fast = render_thumbnail(&spec, &reg, &cancelled).unwrap();
        let reference = render_thumbnail_reference(&spec, &reg, &cancelled).unwrap();
        assert_eq!(
            (fast.width, fast.height),
            (reference.width, reference.height),
            "{name} orig"
        );
        let max_err = fast
            .rgba
            .iter()
            .zip(&reference.rgba)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        assert!(
            max_err <= 1,
            "{name} original: max channel diff {max_err}/255 exceeds 1/255"
        );
    }
}

/// Measures timestamp verification with different decoder settings. Not a pass/fail test:
/// `cargo test -p fc-catalog --release --test footage -- --ignored --nocapture`.
#[test]
#[ignore]
fn verification_cost() {
    let Some(_) = test_set() else {
        return;
    };
    let registry = registry();
    let media = repo().join("media");
    let configs = [
        (
            "hardware preferred, 1 thread",
            DecodePreferences {
                max_threads: 1,
                ..Default::default()
            },
        ),
        (
            "software, 1 thread",
            DecodePreferences {
                hardware: HardwarePreference::Avoid,
                max_threads: 1,
                ..Default::default()
            },
        ),
        (
            "software, 4 threads",
            DecodePreferences {
                hardware: HardwarePreference::Avoid,
                max_threads: 4,
                ..Default::default()
            },
        ),
    ];
    for (label, prefs) in &configs {
        let mut totals = [Duration::ZERO; 2];
        let mut per_clip = Vec::new();
        for c in clips() {
            let mut times = [Duration::ZERO; 3];
            for (i, role) in ["original", "proxy"].into_iter().enumerate() {
                let path = media.join(c[role]["file"].as_str().unwrap());
                let t = Instant::now();
                fc_catalog::pairing::decode_frame_span(&registry, &path, 0, None, prefs).unwrap();
                times[i] = t.elapsed();
                totals[i] += times[i];
                if role == "original" {
                    // Opening and decoding the first frame alone; the rest is the last GOP.
                    let t = Instant::now();
                    let mut s = registry.open_video(&path, 0, prefs).unwrap();
                    s.next_frame().unwrap();
                    times[2] = t.elapsed();
                }
            }
            per_clip.push(format!(
                "{} {:.0}/{:.0}/{:.0} ms",
                c["id"].as_str().unwrap(),
                times[0].as_secs_f64() * 1e3,
                times[2].as_secs_f64() * 1e3,
                times[1].as_secs_f64() * 1e3
            ));
        }
        eprintln!(
            "{label}: originals {:?}, proxies {:?} (9 clips)\n  per clip (original span/original \
             first frame/proxy span): {}",
            totals[0],
            totals[1],
            per_clip.join(", ")
        );
    }
}

/// Import and thumbnail timings: the test set cold and warm in both power profiles, a
/// 600-clip folder of hard links to it (in Cargo's scratch folder, never in `media/`; the
/// data then comes from the OS cache, so the import's own overhead shows), and 30
/// thumbnails. Not a pass/fail test:
/// `cargo test -p fc-catalog --release --test footage -- --ignored --nocapture timings`.
#[test]
#[ignore]
fn import_and_thumbnail_timings() {
    let Some(folder) = test_set() else {
        return;
    };
    let report = |label: &str, folder: &Path, power: &PowerProfile, cache: &Path| {
        let i = import(&importer(cache), folder, power);
        let s = &i.summary;
        eprintln!(
            "{label}: {} clips, {} verified, {} deferred, {} spans measured, {} probed, {} \
             cache hits; first clip {:?}, finished {:?}",
            s.clips,
            s.verified,
            s.deferred,
            s.decoded_spans,
            s.probed,
            s.cache_hits,
            i.first_clip,
            s.elapsed
        );
        i
    };
    let mut imported = None;
    for (label, power) in [("plugged in", plugged_in()), ("on battery", on_battery())] {
        let cache = TempDir::new("timing-cache");
        report(
            &format!("9 clips cold, {label}"),
            &folder,
            &power,
            cache.path(),
        );
        imported = Some(report(
            &format!("9 clips warm, {label}"),
            &folder,
            &power,
            cache.path(),
        ));
    }

    let big = TempDir::new("timing-600");
    std::fs::create_dir_all(big.join("Proxy")).unwrap();
    let media = repo().join("media");
    let all = clips();
    for n in 0..600 {
        let c = &all[n % all.len()];
        let name = format!("B{n:03}_{}.mov", c["id"].as_str().unwrap());
        for (role, dir) in [("original", ""), ("proxy", "Proxy/")] {
            let src = media.join(c[role]["file"].as_str().unwrap());
            std::fs::hard_link(&src, big.join(&format!("{dir}{name}"))).unwrap();
        }
    }
    for (label, power) in [("plugged in", plugged_in()), ("on battery", on_battery())] {
        let cache = TempDir::new("timing-cache-600");
        report(
            &format!("600 clips cold, {label}"),
            big.path(),
            &power,
            cache.path(),
        );
        report(
            &format!("600 clips warm, {label}"),
            big.path(),
            &power,
            cache.path(),
        );
    }
    drop(big);

    // 30 thumbnails: every proxy and original at its first frame, and the 12 next at 1 s.
    let imported = imported.unwrap();
    let catalog = &imported.catalog;
    let profiles = ProfileRegistry::with_builtins();
    let mut specs = Vec::new();
    for c in &all {
        let id = id_of(catalog, c);
        let proxy = catalog
            .thumbnail_spec(id, &profiles, None, ThumbnailSize::DEFAULT)
            .unwrap();
        let entry = catalog.get(id).unwrap();
        let (stream, video) = entry.original.video().unwrap();
        let mut original = proxy.clone();
        original.role = SourceRole::Original;
        original.path = entry.original.path().to_path_buf();
        original.stamp = entry.original.stamp;
        original.stream = stream.index;
        original.rotation = video.rotation;
        original.sample_aspect_ratio = video.sample_aspect_ratio;
        original.tagged = video.color.clone();
        specs.push(proxy);
        specs.push(original);
    }
    for i in 0..12 {
        let mut s = specs[i].clone();
        s.at = Some(Time::from_secs_int(1));
        specs.push(s);
    }
    assert_eq!(specs.len(), 30);
    let reg = registry();
    let cancelled = AtomicBool::new(false);
    for spec in &specs {
        // Warm the OS cache so both paths read the same way.
        render_thumbnail(spec, &reg, &cancelled).unwrap();
    }
    let t = Instant::now();
    for spec in &specs {
        render_thumbnail_reference(spec, &reg, &cancelled).unwrap();
    }
    let reference = t.elapsed();
    let t = Instant::now();
    for spec in &specs {
        render_thumbnail(spec, &reg, &cancelled).unwrap();
    }
    let fast = t.elapsed();
    for (label, power) in [("plugged in", plugged_in()), ("on battery", on_battery())] {
        let (thumbs, events) = Thumbnailer::new(registry(), None, &power);
        let t = Instant::now();
        for spec in &specs {
            thumbs.request(spec.clone(), ThumbnailPriority::Visible);
        }
        for _ in 0..specs.len() {
            assert!(matches!(
                events.recv().unwrap(),
                ThumbnailEvent::Ready { .. }
            ));
        }
        eprintln!("30 thumbnails through the pool, {label}: {:?}", t.elapsed());
        thumbs.wait_idle();
    }
    eprintln!(
        "30 thumbnails one at a time: f64 reference with a fresh decoder each {reference:?}, \
         fast path with a fresh decoder each {fast:?}"
    );
}

/// What taking a source identity costs on the test set: the two 64 KiB slices beside a
/// probe and a plain 1 MiB read (what the old head hash read). Every file's identity must be
/// distinct and stable. Prints timings with `--nocapture`; run with `--release` for real
/// numbers (the hash is a byte loop, slow in debug builds). The OS cache is warm after the
/// first pass, so the "first" column is the closest to a cold read this test can get.
#[test]
fn identity_cost_on_the_test_set() {
    let Some(_) = test_set() else {
        return;
    };
    let media = repo().join("media");
    let registry = registry();
    let mut seen = HashMap::new();
    let mut totals = [Duration::ZERO; 4];
    let mut rows = Vec::new();
    for c in clips() {
        for role in ["original", "proxy"] {
            let path = media.join(c[role]["file"].as_str().unwrap());
            let t = Instant::now();
            let first = read_slices(&path).unwrap();
            let cold = t.elapsed();
            let t = Instant::now();
            let again = read_slices(&path).unwrap();
            let warm = t.elapsed();
            assert_eq!(first, again, "{}", path.display());
            assert_eq!(first.size, c[role]["size"].as_u64().unwrap());
            let t = Instant::now();
            let desc = registry.probe(&path).unwrap();
            let probe = t.elapsed();
            let t = Instant::now();
            let mut head = vec![0u8; 1 << 20];
            std::io::Read::read_exact(&mut std::fs::File::open(&path).unwrap(), &mut head).unwrap();
            let mebibyte = t.elapsed();
            let identity = SourceIdentity::new(&desc, first);
            if let Some(other) = seen.insert(identity.slices.clone(), path.clone()) {
                panic!(
                    "{} and {} share an identity",
                    path.display(),
                    other.display()
                );
            }
            for (i, d) in [cold, warm, probe, mebibyte].into_iter().enumerate() {
                totals[i] += d;
            }
            rows.push(format!(
                "{} {role}: slices {:.2}/{:.2} ms, probe {:.1} ms, 1 MiB read {:.2} ms",
                c["id"].as_str().unwrap(),
                cold.as_secs_f64() * 1e3,
                warm.as_secs_f64() * 1e3,
                probe.as_secs_f64() * 1e3,
                mebibyte.as_secs_f64() * 1e3
            ));
            // Generous: only reading far more than two slices would come near it.
            assert!(
                warm < Duration::from_millis(250),
                "{}: {warm:?}",
                path.display()
            );
        }
    }
    let n = rows.len() as u32;
    eprintln!(
        "identity cost over {n} files, mean: slices first {:?}, again {:?}; probe {:?}; \
         1 MiB read {:?}\n  {}",
        totals[0] / n,
        totals[1] / n,
        totals[2] / n,
        totals[3] / n,
        rows.join("\n  ")
    );
}

/// Copies of real camera files (the small proxies, used as originals) checked and relinked
/// through FFmpeg: a moved and renamed card, a different movie at the old path, a truncated
/// copy, two identical copies, and Unicode and long paths. Never touches `media/`.
#[test]
fn real_clips_are_checked_and_relinked() {
    let Some(set) = test_set() else {
        return;
    };
    let (work, cache) = (TempDir::new("footage-integrity"), TempDir::new("cache"));
    let card = work.join("Card 1");
    std::fs::create_dir_all(&card).unwrap();
    let (a, b, c) = (
        "A001_07201956_C119.mov",
        "A001_07201958_C120.mov",
        "A001_07230629_C128.mov",
    );
    for name in [a, b] {
        std::fs::copy(set.join("Proxy").join(name), card.join(name)).unwrap();
    }
    let imp = importer(cache.path());
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    for e in imp
        .import_folder(&card, &plugged_in(), ImportOptions::default())
        .wait()
    {
        catalog.apply(&e, &mut ids);
    }
    let id_of = |catalog: &Catalog, name: &str| {
        catalog
            .entries()
            .find(|e| e.file_name() == name)
            .unwrap()
            .id
    };
    let (ida, idb) = (id_of(&catalog, a), id_of(&catalog, b));
    let saved = |id| catalog.get(id).unwrap().saved();
    let (sa, sb) = (saved(ida), saved(idb));
    let identity_a = sa.identity.clone().unwrap();
    assert!(imp.check_source(&card.join(a), &identity_a).is_same());
    assert!(
        identity_a.streams.len() >= 2,
        "video and audio: {:?}",
        identity_a.streams
    );

    // The card moves; one file is renamed into a long Unicode folder.
    let archive = work.join("Archive 2026");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::rename(&card, archive.join("Card 1")).unwrap();
    let deep: PathBuf = (0..6)
        .map(|i| format!("{i} Prises de vue — 東京 🎬 avec un nom assez long"))
        .collect();
    let long_dir = archive.join(&deep);
    std::fs::create_dir_all(&long_dir).unwrap();
    let renamed = long_dir.join("Plan n°2 🎞.mov");
    std::fs::rename(archive.join("Card 1").join(b), &renamed).unwrap();
    // Two identical copies of `a` elsewhere make it ambiguous.
    std::fs::create_dir_all(work.join("Backup/Card 1")).unwrap();
    std::fs::copy(
        archive.join("Card 1").join(a),
        work.join("Backup/Card 1").join(a),
    )
    .unwrap();

    let lost = [sa.lost(ida, &card.join(a)), sb.lost(idb, &card.join(b))];
    let t = Instant::now();
    let proposals = imp
        .find_relink_candidates(&lost, &[work.path().to_path_buf()], &AtomicBool::new(false))
        .unwrap();
    eprintln!(
        "relink search over {} with real clips: {:?}",
        work.path().display(),
        t.elapsed()
    );
    let pa = &proposals[0];
    assert!(pa.is_ambiguous(), "{pa:?}");
    assert_eq!(pa.safe_choice(), None);
    assert_eq!(pa.identical().count(), 2);
    let pb = &proposals[1];
    let long_path_works = renamed.as_os_str().len() > 260 && pb.preselected().is_some();
    match pb.preselected() {
        Some(choice) => {
            assert_eq!(choice.path, renamed);
            assert_eq!(choice.quality, MatchQuality::Renamed);
        }
        // Never offered without proof: a provider that cannot open the path offers nothing.
        None => eprintln!(
            "FINDING: the provider cannot probe {} ({} bytes): {:?}",
            renamed.display(),
            renamed.as_os_str().len(),
            imp.probe_file(&renamed, false).err()
        ),
    }
    eprintln!("long Unicode path probed: {long_path_works}");

    // Relink `a` to the copy the user picks; the id, overrides and identity hold.
    let pick = pa.preselected().unwrap().path.clone();
    let clip = imp.relink_clip(&pick).unwrap();
    assert_eq!(
        identity_a.check(clip.original.identity()),
        IdentityCheck::Same
    );
    let inv = catalog.relink(ida, clip).unwrap();
    assert!(inv.decoders && !inv.thumbnails && !inv.waveforms, "{inv:?}");
    assert_eq!(catalog.get(ida).unwrap().path(), pick);

    // A different movie at the old path.
    std::fs::create_dir_all(&card).unwrap();
    std::fs::copy(set.join("Proxy").join(c), card.join(a)).unwrap();
    let SourceCheck::Changed {
        differences,
        file: Some(_),
        ..
    } = imp.check_source(&card.join(a), &identity_a)
    else {
        panic!("a different movie must be reported changed");
    };
    assert!(
        differences.contains(&IdentityDifference::Content),
        "{differences:?}"
    );
    assert!(
        differences
            .iter()
            .any(|d| matches!(d, IdentityDifference::Size { .. })),
        "{differences:?}"
    );

    // A truncated copy.
    let bytes = std::fs::read(&pick).unwrap();
    std::fs::write(card.join(a), &bytes[..bytes.len() * 2 / 3]).unwrap();
    match imp.check_source(&card.join(a), &identity_a) {
        SourceCheck::Changed {
            differences,
            probe_error,
            ..
        } => {
            assert!(differences.contains(&IdentityDifference::Content));
            eprintln!("truncated copy: {differences:?}, probe error {probe_error:?}");
        }
        other => panic!("a truncated copy must be reported changed: {other:?}"),
    }
}
