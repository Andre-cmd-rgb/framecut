//! The catalog pipeline end to end, with fake media files so it runs anywhere.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use common::{Fake, TempDir, fake_registry, on_battery, plugged_in, rec709_tags};
use fc_catalog::{
    CalendarDate, Catalog, DaySource, FailureKind, ImportEvent, ImportOptions, ImportSummary,
    Importer, MatchQuality, PairingIssue, PairingStatus, PictureShape, ProbeCache, SkipReason,
    SourceRole, ThumbnailColor, ThumbnailEvent, ThumbnailPriority, ThumbnailSize, Thumbnailer,
    VerifyPolicy,
};
use fc_color::ProfileRegistry;
use fc_core::{IdAllocator, MediaId};
use fc_power::{PowerProfile, Workers};

/// A card-like folder: two clips with proxies (one with a 16:9 proxy for a 4:3 original),
/// an orphan proxy, audio, a subfolder, and files that are not media.
fn card(root: &TempDir) {
    Fake::video(384, 216, 48)
        .iphone("2026-06-10T13:10:20+0200")
        .write(&root.join("A001_06101310_C053.mov"));
    Fake::video(192, 108, 48).write(&root.join("Proxy/A001_06101310_C053.mov"));
    Fake::video(192, 144, 24)
        .iphone("2026-07-20T19:56:15+0200")
        .write(&root.join("A001_07201956_C119.mov"));
    Fake::video(192, 108, 24).write(&root.join("Proxy/A001_07201956_C119.mov"));
    Fake::video(192, 108, 10).write(&root.join("Proxy/A001_08082106_C705.mov"));
    Fake::audio_only().write(&root.join("music.wav"));
    Fake {
        video: false,
        audio: false,
        ..Fake::video(0, 0, 0)
    }
    .write(&root.join("empty.mov"));
    std::fs::write(root.join("broken.mov"), b"not media").unwrap();
    std::fs::write(root.join("notes.txt"), b"day one").unwrap();
    // Never opened: their names say enough.
    for photo in ["IMG_1.HEIC", "IMG_2.jpg", "cover.png"] {
        std::fs::write(root.join(photo), b"a photo").unwrap();
    }
    std::fs::write(root.join("._A001_06101310_C053.mov"), b"resource fork").unwrap();
    Fake::video(64, 36, 12)
        .tag("creation_time", "2026-08-01T23:30:00.000000Z")
        .write(&root.join("B-roll/street.mp4"));
}

struct Setup {
    importer: Importer,
    counters: Arc<common::Counters>,
    profiles: Arc<ProfileRegistry>,
}

fn setup(cache: &TempDir) -> Setup {
    let (registry, counters) = fake_registry();
    let profiles = Arc::new(ProfileRegistry::with_builtins());
    Setup {
        importer: Importer::new(
            registry,
            Arc::clone(&profiles),
            ProbeCache::new(cache.path()),
        ),
        counters,
        profiles,
    }
}

fn import(
    importer: &Importer,
    folder: &TempDir,
    power: &PowerProfile,
    catalog: &mut Catalog,
    ids: &mut IdAllocator,
) -> (Vec<ImportEvent>, ImportSummary) {
    let events = importer
        .import_folder(folder.path(), power, ImportOptions::default())
        .wait();
    for e in &events {
        catalog.apply(e, ids);
    }
    let Some(ImportEvent::Finished(summary)) = events.last() else {
        panic!("Finished must be the last event: {events:?}");
    };
    let summary = summary.clone();
    (events, summary)
}

fn by_name(catalog: &Catalog, name: &str) -> MediaId {
    catalog
        .entries()
        .find(|e| e.file_name() == name)
        .unwrap_or_else(|| panic!("{name} not imported"))
        .id
}

#[test]
fn imports_a_card_pairs_proxies_and_skips_the_rest() {
    let (folder, cache) = (TempDir::new("card"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (events, summary) = import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);

    assert_eq!(summary.clips, 4, "{summary:?}");
    assert_eq!(catalog.len(), 4);
    assert_eq!(summary.proxies, 2);
    assert_eq!(summary.verified, 1);
    assert_eq!(summary.not_usable, 1);
    assert_eq!(summary.deferred, 0);
    assert_eq!(summary.skipped, 2, "orphan proxy and empty file");
    assert_eq!(summary.failed, 1, "broken.mov");
    assert_eq!(summary.ignored, 5, "notes, photos and the resource fork");
    assert!(!summary.cancelled);
    assert!(events.iter().any(|e| matches!(
        e,
        ImportEvent::Skipped { reason: SkipReason::OrphanProxy, path } if path.ends_with("A001_08082106_C705.mov")
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ImportEvent::ScanFinished { clips: 6 }))
    );
    // No proxy is a clip of its own.
    assert!(
        catalog
            .entries()
            .all(|e| !e.path().to_string_lossy().contains("Proxy"))
    );

    let c053 = catalog
        .get(by_name(&catalog, "A001_06101310_C053.mov"))
        .unwrap();
    let pairing = c053.proxy.as_ref().unwrap();
    assert_eq!(pairing.status(), PairingStatus::Verified);
    assert_eq!(c053.preview_source().role, SourceRole::Proxy);
    assert!(c053.preview_source().mapping.is_identity());
    assert!(c053.original.frame_span.is_some());
    assert!(c053.identity().is_some());
    // Proxies are found by name next to their original; they carry no identity.
    assert!(pairing.file.as_ref().unwrap().identity.is_none());

    let c119 = catalog
        .get(by_name(&catalog, "A001_07201956_C119.mov"))
        .unwrap();
    let pairing = c119.proxy.as_ref().unwrap();
    assert!(matches!(
        pairing.issues[..],
        [PairingIssue::AspectRatio {
            original: PictureShape {
                width: 192,
                height: 144,
                ..
            },
            proxy: PictureShape {
                width: 192,
                height: 108,
                ..
            }
        }]
    ));
    assert_eq!(c119.preview_source().role, SourceRole::Original);
    assert!(pairing.reasons()[0].contains("16:9"));

    let music = catalog.get(by_name(&catalog, "music.wav")).unwrap();
    assert!(music.proxy.is_none() && music.video().is_none());
    assert!(music.warnings().is_empty());
}

/// Read from the probed tags, so it is there after a cached import as after the first.
#[test]
fn clips_know_where_they_were_recorded() {
    let (folder, cache) = (TempDir::new("places"), TempDir::new("cache"));
    Fake::video(64, 36, 12)
        .iphone("2026-06-10T13:10:20+0200")
        .tag(
            "com.apple.quicktime.location.ISO6709",
            "+31.5085-009.7595+014.123/",
        )
        .write(&folder.join("essaouira.mov"));
    Fake::video(64, 36, 12)
        .iphone("2026-06-11T13:10:20+0200")
        .write(&folder.join("no-gps.mov"));
    for _ in 0..2 {
        let s = setup(&cache);
        let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
        import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
        let location = |name| catalog.get(by_name(&catalog, name)).unwrap().location();
        let at = location("essaouira.mov").expect("a position");
        assert_eq!((at.latitude, at.longitude), (31.5085, -9.7595));
        assert_eq!(location("no-gps.mov"), None);
    }
}

#[test]
fn days_and_profiles() {
    let (folder, cache) = (TempDir::new("days"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);

    let c053 = catalog
        .get(by_name(&catalog, "A001_06101310_C053.mov"))
        .unwrap();
    assert_eq!(c053.recording_date(), CalendarDate::new(2026, 6, 10));
    assert!(matches!(
        c053.recorded.as_ref().unwrap().source,
        DaySource::LocalTag { .. }
    ));
    assert_eq!(c053.input_profile(), Some("apple-log"));

    // A UTC tag late in the evening and no clip name: filed under the UTC date.
    let street = catalog.get(by_name(&catalog, "street.mp4")).unwrap();
    assert_eq!(street.recording_date(), CalendarDate::new(2026, 8, 1));
    // BT.2020 with no transfer tag but no Apple tags: the weaker "possibly log" rule.
    assert_eq!(street.input_profile(), Some("apple-log"));

    let days = catalog.days();
    let dates: Vec<_> = days.iter().map(|d| d.date.map(|d| d.to_string())).collect();
    let music_day = catalog
        .get(by_name(&catalog, "music.wav"))
        .unwrap()
        .recording_date()
        .map(|d| d.to_string());
    let mut expected = vec![
        Some("2026-06-10".to_string()),
        Some("2026-07-20".to_string()),
        Some("2026-08-01".to_string()),
    ];
    // music.wav falls back to its modified time (today).
    expected.push(music_day);
    expected.sort_by_key(|d| (d.is_none(), d.clone()));
    expected.dedup();
    assert_eq!(dates, expected);

    // Overrides live apart from probed data and win.
    let id = by_name(&catalog, "street.mp4");
    let o = catalog.overrides_mut(id).unwrap();
    o.input_profile = Some("rec709".into());
    o.recording_day = CalendarDate::new(2026, 6, 10);
    let street = catalog.get(id).unwrap();
    assert_eq!(street.input_profile(), Some("rec709"));
    assert_eq!(street.profile.profile.as_deref(), Some("apple-log"));
    let first_day = &catalog.days()[0];
    assert_eq!(first_day.date, CalendarDate::new(2026, 6, 10));
    assert_eq!(first_day.entries.len(), 2);
    // Recording order within the day: C053 at 13:10 local, street (23:30 UTC) after it.
    assert_eq!(
        first_day.entries[0],
        by_name(&catalog, "A001_06101310_C053.mov")
    );

    // Re-importing keeps ids and overrides.
    let before = catalog.len();
    import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    assert_eq!(catalog.len(), before);
    assert_eq!(catalog.get(id).unwrap().input_profile(), Some("rec709"));
}

#[test]
fn second_import_comes_from_the_cache() {
    let (folder, cache) = (TempDir::new("warm"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (_, cold) = import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    assert!(cold.probed > 0);
    assert_eq!(cold.decoded_spans, 2);
    let (probes, opens) = (s.counters.probes(), s.counters.opens());

    // A new importer (as after a restart) with the same cache folder.
    let again = setup(&cache);
    let (mut catalog2, mut ids2) = (Catalog::new(), IdAllocator::new());
    let (_, warm) = import(
        &again.importer,
        &folder,
        &on_battery(),
        &mut catalog2,
        &mut ids2,
    );
    assert_eq!(
        again.counters.probes(),
        1,
        "only broken.mov, which has no cache entry"
    );
    assert_eq!(again.counters.opens(), 0, "spans come from the cache");
    assert_eq!(warm.probed, 1);
    assert_eq!(warm.cache_hits, cold.probed - 1);
    assert_eq!(warm.decoded_spans, 0);
    // Cached spans verify the proxy even on battery.
    assert_eq!(warm.verified, 1);
    assert_eq!(warm.deferred, 0);
    assert_eq!(s.counters.probes(), probes);
    assert_eq!(s.counters.opens(), opens);

    // Touching a file changes its key: only that file is probed again.
    let c053 = folder.join("A001_06101310_C053.mov");
    let mut bytes = std::fs::read(&c053).unwrap();
    bytes.extend_from_slice(b"\n");
    std::fs::write(&c053, bytes).unwrap();
    let third = setup(&cache);
    let (_, after_edit) = import(
        &third.importer,
        &folder,
        &plugged_in(),
        &mut Catalog::new(),
        &mut IdAllocator::new(),
    );
    assert_eq!(after_edit.probed, 2, "the edited original and broken.mov");
    assert_eq!(
        after_edit.decoded_spans, 1,
        "only the edited original is decoded again"
    );
}

#[test]
fn battery_defers_verification_until_asked() {
    let (folder, cache) = (TempDir::new("battery"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (_, summary) = import(&s.importer, &folder, &on_battery(), &mut catalog, &mut ids);
    assert_eq!(summary.verified, 0);
    assert_eq!(summary.deferred, 1);
    assert_eq!(summary.decoded_spans, 0);
    assert_eq!(s.counters.opens(), 0, "no decoding on battery");

    let pending = catalog.needs_verification();
    assert_eq!(pending, vec![by_name(&catalog, "A001_06101310_C053.mov")]);
    let entry = catalog.get(pending[0]).unwrap();
    assert_eq!(
        entry.proxy.as_ref().unwrap().status(),
        PairingStatus::Unverified
    );
    // Not used for preview until verified, but fine for a thumbnail.
    assert_eq!(entry.preview_source().role, SourceRole::Original);
    assert_eq!(entry.thumbnail_source().0, SourceRole::Proxy);

    // Opening the clip verifies on demand.
    let prefs = fc_catalog::import::verification_preferences(&on_battery());
    let (original, pairing) =
        s.importer
            .verify_pairing(&entry.original, entry.proxy.as_ref().unwrap(), &prefs);
    assert_eq!(catalog.set_verified(original, pairing), Some(pending[0]));
    assert!(catalog.needs_verification().is_empty());
    assert_eq!(
        catalog.get(pending[0]).unwrap().preview_source().role,
        SourceRole::Proxy
    );
}

#[test]
fn shifted_proxy_timestamps_are_caught() {
    let (folder, cache) = (TempDir::new("shift"), TempDir::new("cache"));
    Fake::video(384, 216, 48).write(&folder.join("A001_06101310_C053.mov"));
    Fake {
        pts_shift: 20,
        ..Fake::video(192, 108, 48)
    }
    .write(&folder.join("Proxy/A001_06101310_C053.mov"));
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (_, summary) = import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    assert_eq!(summary.not_usable, 1);
    let entry = catalog.entries().next().unwrap();
    let issues = &entry.proxy.as_ref().unwrap().issues;
    assert!(matches!(
        issues[..],
        [
            PairingIssue::FirstTimestamp { .. },
            PairingIssue::LastTimestamp { .. }
        ]
    ));
    assert_eq!(entry.preview_source().role, SourceRole::Original);
    assert!(!entry.warnings().is_empty());
}

#[test]
fn anamorphic_proxy_with_the_same_displayed_shape_is_used() {
    // Like the test set's C119: a square-pixel 4:3 original and a proxy stored 16:9 with
    // 3:4 pixels, which displays 4:3.
    let (folder, cache) = (TempDir::new("anamorphic"), TempDir::new("cache"));
    Fake {
        color: rec709_tags(),
        ..Fake::video(192, 144, 24)
    }
    .write(&folder.join("A001_07201956_C119.mov"));
    Fake {
        color: rec709_tags(),
        sar: Some((3, 4)),
        ..Fake::video(192, 108, 24)
    }
    .write(&folder.join("Proxy/A001_07201956_C119.mov"));
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (_, summary) = import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    assert_eq!(
        (summary.verified, summary.not_usable),
        (1, 0),
        "{summary:?}"
    );
    let entry = catalog.entries().next().unwrap();
    assert_eq!(
        entry.proxy.as_ref().unwrap().status(),
        PairingStatus::Verified
    );
    assert_eq!(entry.preview_source().role, SourceRole::Proxy);
    assert!(entry.warnings().is_empty(), "{:?}", entry.warnings());

    // The thumbnail comes from the proxy and shows the 4:3 picture.
    let spec = catalog
        .thumbnail_spec(entry.id, &s.profiles, None, ThumbnailSize::DEFAULT)
        .unwrap();
    assert_eq!(spec.role, SourceRole::Proxy);
    assert_eq!(spec.sample_aspect_ratio, Some((3, 4)));
    let (registry, _) = fake_registry();
    let thumb =
        fc_catalog::thumbnail::render_thumbnail(&spec, &registry, &AtomicBool::new(false)).unwrap();
    assert_eq!((thumb.width, thumb.height), (144, 108));
}

#[test]
fn import_files_finds_the_proxy_next_to_each_file() {
    let (folder, cache) = (TempDir::new("files"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let job = s.importer.import_files(
        vec![folder.join("A001_06101310_C053.mov")],
        &plugged_in(),
        ImportOptions {
            verify: VerifyPolicy::OnDemand,
            ..ImportOptions::default()
        },
    );
    let mut catalog = Catalog::new();
    let mut ids = IdAllocator::new();
    for e in job.wait() {
        catalog.apply(&e, &mut ids);
    }
    let entry = catalog.entries().next().unwrap();
    assert_eq!(catalog.len(), 1);
    assert!(entry.proxy.as_ref().unwrap().needs_verification());
    assert_eq!(s.counters.opens(), 0);
}

#[test]
fn ids_can_come_from_the_project() {
    let (folder, cache) = (TempDir::new("ids"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let clip = s
        .importer
        .import_clip(&folder.join("A001_06101310_C053.mov"), None)
        .unwrap();
    let mut catalog = Catalog::new();
    catalog.insert(MediaId(42), clip.clone()).unwrap();
    assert!(catalog.insert(MediaId(42), clip.clone()).is_err());
    assert_eq!(catalog.find_by_path(clip.path()), Some(MediaId(42)));
    // `add` for a known path returns the existing id.
    let mut ids = IdAllocator::new();
    assert_eq!(catalog.add(clip, &mut ids), MediaId(42));
}

#[test]
fn relinks_a_moved_original() {
    let (folder, cache, moved) = (
        TempDir::new("relink"),
        TempDir::new("cache"),
        TempDir::new("moved"),
    );
    card(&folder);
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    let id = by_name(&catalog, "A001_06101310_C053.mov");
    catalog.overrides_mut(id).unwrap().disable_proxy = true;
    let entry = catalog.get(id).unwrap();
    let lost = entry.saved().lost(id, entry.path());
    assert!(lost.identity.is_some());

    // Move the card into a new folder; keep a renamed copy elsewhere too.
    let new_home = moved.join("Archive/2026/Card 1");
    std::fs::create_dir_all(new_home.parent().unwrap()).unwrap();
    std::fs::rename(folder.path(), &new_home).unwrap();
    std::fs::create_dir_all(moved.join("Copies")).unwrap();
    std::fs::copy(
        new_home.join("A001_06101310_C053.mov"),
        moved.join("Copies/renamed.mov"),
    )
    .unwrap();
    // Same name and size but different content: not the source.
    let decoy = moved.join("Decoy/A001_06101310_C053.mov");
    std::fs::create_dir_all(decoy.parent().unwrap()).unwrap();
    let mut bytes = std::fs::read(new_home.join("A001_06101310_C053.mov")).unwrap();
    bytes[0] = b' ';
    std::fs::write(&decoy, bytes).unwrap();

    assert!(catalog.missing().contains(&id));
    let found = &s
        .importer
        .find_relink_candidates(
            &[lost],
            &[moved.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap()[0];
    let qualities: Vec<MatchQuality> = found.candidates.iter().map(|c| c.quality).collect();
    assert_eq!(
        qualities,
        [
            MatchQuality::Exact,
            MatchQuality::Renamed,
            MatchQuality::Different
        ],
        "{found:?}"
    );
    // Two identical files: the user chooses; the one under its own name is preselected.
    assert!(found.is_ambiguous());
    assert_eq!(found.safe_choice(), None);
    let path = found.preselected().unwrap().path.clone();
    assert_eq!(path, new_home.join("A001_06101310_C053.mov"));

    let clip = s.importer.relink_clip(&path).unwrap();
    let invalidation = catalog.relink(id, clip).unwrap();
    assert!(invalidation.decoders && invalidation.proxy);
    assert!(!invalidation.thumbnails, "same content");
    let entry = catalog.get(id).unwrap();
    assert_eq!(entry.path(), path);
    assert!(entry.overrides.disable_proxy, "overrides survive relinking");
    assert_eq!(catalog.find_by_path(&path), Some(id));
    assert!(!catalog.missing().contains(&id));
}

#[test]
fn thumbnails_follow_priority_power_and_cancellation() {
    let (folder, cache) = (TempDir::new("thumbs"), TempDir::new("cache"));
    // Rec.709 white, portrait.
    Fake {
        rotation: 90,
        color: rec709_tags(),
        yuv: [235, 128, 128],
        ..Fake::video(64, 36, 4)
    }
    .write(&folder.join("white.mov"));
    Fake {
        color: rec709_tags(),
        yuv: [16, 128, 128],
        ..Fake::video(64, 36, 4)
    }
    .write(&folder.join("black.mov"));
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&s.importer, &folder, &on_battery(), &mut catalog, &mut ids);
    let white = by_name(&catalog, "white.mov");
    let black = by_name(&catalog, "black.mov");
    let spec = |id| {
        catalog
            .thumbnail_spec(id, &s.profiles, None, ThumbnailSize::DEFAULT)
            .unwrap()
    };

    let (registry, _) = fake_registry();
    let (thumbs, events) = Thumbnailer::new(registry, Some(cache.path()), &on_battery());
    // On battery, background requests wait and visible ones run.
    let background = thumbs.request(spec(black), ThumbnailPriority::Background);
    let cancelled = thumbs.request(spec(black), ThumbnailPriority::Background);
    let visible = thumbs.request(spec(white), ThumbnailPriority::Visible);
    thumbs.wait_idle();
    let got: Vec<_> = events.try_iter().collect();
    assert_eq!(got.len(), 1, "{got:?}");
    let ThumbnailEvent::Ready {
        ticket,
        media,
        thumbnail,
        cached,
    } = &got[0]
    else {
        panic!("{got:?}")
    };
    assert_eq!((*ticket, *media, *cached), (visible.id(), white, false));
    // 64x36 turned upright: 36x64, never enlarged.
    assert_eq!((thumbnail.width, thumbnail.height), (36, 64));
    assert_eq!(thumbnail.color, ThumbnailColor::Profile("rec709".into()));
    assert!(thumbnail.rgba.chunks(4).all(|p| p == [255, 255, 255, 255]));
    assert_eq!(thumbs.queued(), 2);

    // Plugged in, the background request runs; the cancelled one never reports.
    cancelled.cancel();
    thumbs.set_workers(Workers::alone(&plugged_in(), true));
    thumbs.wait_idle();
    let got: Vec<_> = events.try_iter().collect();
    assert_eq!(got.len(), 1, "{got:?}");
    let ThumbnailEvent::Ready {
        ticket, thumbnail, ..
    } = &got[0]
    else {
        panic!("{got:?}")
    };
    assert_eq!(*ticket, background.id());
    assert!(thumbnail.rgba.chunks(4).all(|p| p == [0, 0, 0, 255]));

    // Asking again reads the disk cache.
    let again = thumbs.request(spec(white), ThumbnailPriority::Visible);
    thumbs.wait_idle();
    let got: Vec<_> = events.try_iter().collect();
    assert!(matches!(
        &got[..],
        [ThumbnailEvent::Ready { ticket, cached: true, .. }] if *ticket == again.id()
    ));

    // A ticket can be promoted while it waits.
    thumbs.set_workers(Workers::alone(&on_battery(), false));
    let waiting = thumbs.request(spec(black), ThumbnailPriority::Background);
    thumbs.wait_idle();
    assert_eq!(events.try_iter().count(), 0);
    waiting.set_priority(ThumbnailPriority::Visible);
    thumbs.wait_idle();
    assert_eq!(events.try_iter().count(), 1);
}

/// Another file is at a source's path for a while, and pictures are asked for before the
/// catalog knows. They must not come back as the source's own once it is there again.
#[test]
fn a_picture_of_another_file_is_not_kept_as_the_source_s() {
    let (folder, cache) = (TempDir::new("replaced"), TempDir::new("cache"));
    let path = folder.join("shot.mov");
    let shot = |luma| Fake {
        color: rec709_tags(),
        yuv: [luma, 128, 128],
        ..Fake::video(64, 36, 4)
    };
    shot(235).write(&path);
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&s.importer, &folder, &on_battery(), &mut catalog, &mut ids);
    let id = by_name(&catalog, "shot.mov");
    let (registry, _) = fake_registry();
    let (thumbs, events) = Thumbnailer::new(registry, Some(cache.path()), &on_battery());
    let first_pixel = || {
        let spec = catalog.thumbnail_spec(id, &s.profiles, None, ThumbnailSize::DEFAULT);
        let _ticket = thumbs.request(spec.unwrap(), ThumbnailPriority::Visible);
        thumbs.wait_idle();
        match events.try_iter().last() {
            Some(ThumbnailEvent::Ready { thumbnail, .. }) => thumbnail.rgba[0],
            other => panic!("{other:?}"),
        }
    };

    let own = folder.join("elsewhere.mov");
    std::fs::rename(&path, &own).unwrap();
    shot(16).write(&path);
    assert_eq!(first_pixel(), 0, "what is there now");
    std::fs::rename(&own, &path).unwrap();
    assert_eq!(first_pixel(), 255, "the source is back");
}

#[test]
fn cancelling_an_import_finishes_promptly() {
    let (folder, cache) = (TempDir::new("cancel"), TempDir::new("cache"));
    for i in 0..40 {
        Fake::video(64, 36, 4).write(&folder.join(&format!("A001_06101310_C{i:03}.mov")));
    }
    let s = setup(&cache);
    let job = s
        .importer
        .import_folder(folder.path(), &on_battery(), ImportOptions::default());
    job.cancel();
    let events = job.wait();
    let Some(ImportEvent::Finished(summary)) = events.last() else {
        panic!("{events:?}")
    };
    assert!(summary.cancelled);
    let clips = events
        .iter()
        .filter(|e| matches!(e, ImportEvent::Clip { .. }))
        .count();
    assert_eq!(clips, summary.clips);
}

#[test]
fn a_panicking_provider_fails_one_file_and_the_import_still_finishes() {
    let (folder, cache) = (TempDir::new("panic"), TempDir::new("cache"));
    Fake::video(64, 36, 4).write(&folder.join("A001_06101310_C001.mov"));
    std::fs::write(folder.join("A001_06101310_C002.mov"), common::PANIC_FILE).unwrap();
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (events, summary) = import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    assert_eq!((summary.clips, summary.failed), (1, 1), "{summary:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        ImportEvent::Failed { path, error, .. }
            if path.ends_with("A001_06101310_C002.mov") && error.contains("internal error")
    )));

    // A thumbnail whose decoder panics is reported as failed, not left unanswered.
    let id = by_name(&catalog, "A001_06101310_C001.mov");
    let spec = catalog
        .thumbnail_spec(id, &s.profiles, None, ThumbnailSize::DEFAULT)
        .unwrap();
    std::fs::write(folder.join("A001_06101310_C001.mov"), common::PANIC_FILE).unwrap();
    let (registry, _) = fake_registry();
    let (thumbs, events) = Thumbnailer::new(registry, None, &plugged_in());
    let ticket = thumbs.request(spec, ThumbnailPriority::Visible);
    thumbs.wait_idle();
    let got: Vec<_> = events.try_iter().collect();
    assert!(
        matches!(&got[..], [ThumbnailEvent::Failed { ticket: t, error, .. }]
            if *t == ticket.id() && error.contains("internal error")),
        "{got:?}"
    );
}

#[test]
fn import_files_skips_repeats_and_maps_a_proxy_to_its_original() {
    let (folder, cache) = (TempDir::new("files-dedup"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let original = folder.join("A001_06101310_C053.mov");
    let job = s.importer.import_files(
        vec![
            original.clone(),
            original.clone(),
            folder.join("Proxy/A001_06101310_C053.mov"),
        ],
        &plugged_in(),
        ImportOptions::default(),
    );
    let events = job.wait();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ImportEvent::ScanFinished { clips: 1 }))
    );
    let clips: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ImportEvent::Clip { clip, .. } => Some(clip),
            _ => None,
        })
        .collect();
    assert_eq!(clips.len(), 1, "{events:?}");
    assert!(clips[0].path().ends_with("A001_06101310_C053.mov"));
    assert!(!clips[0].path().parent().unwrap().ends_with("Proxy"));
    assert!(clips[0].proxy.is_some());
}

#[test]
fn a_drop_of_files_and_folders_is_one_import() {
    let (folder, cache) = (TempDir::new("mixed"), TempDir::new("cache"));
    let (card, loose) = (folder.join("card"), folder.join("song.wav"));
    let original = card.join("A001_06101310_C001.mov");
    Fake::video(64, 36, 4).write(&original);
    Fake::video(32, 18, 4).write(&card.join("Proxy/A001_06101310_C001.mov"));
    Fake::video(64, 36, 4).write(&card.join("day 2/A001_06111310_C001.mov"));
    Fake::audio_only().write(&loose);
    let gone = folder.join("gone.mov");
    let text = folder.join("notes.txt");
    std::fs::write(&text, b"day one").unwrap();
    let s = setup(&cache);
    let events = s
        .importer
        .import_paths(
            // The original is listed on its own and is in the folder too.
            vec![
                original.clone(),
                card.clone(),
                loose.clone(),
                gone.clone(),
                text.clone(),
            ],
            &plugged_in(),
            ImportOptions::default(),
        )
        .wait();
    let mut clips: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ImportEvent::Clip { clip, .. } => Some((clip.path(), clip.proxy.is_some())),
            _ => None,
        })
        .collect();
    clips.sort();
    let day2 = card.join("day 2/A001_06111310_C001.mov");
    let mut want = vec![
        (original.as_path(), true),
        (day2.as_path(), false),
        (loose.as_path(), false),
    ];
    want.sort();
    assert_eq!(clips, want);
    let mut failed: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ImportEvent::Failed { path, kind, .. } => Some((path.as_path(), *kind)),
            _ => None,
        })
        .collect();
    failed.sort_by_key(|f| f.0);
    assert_eq!(
        failed,
        [
            (gone.as_path(), FailureKind::NotFound),
            (text.as_path(), FailureKind::Unsupported),
        ]
    );
    let Some(ImportEvent::Finished(summary)) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!((summary.clips, summary.failed), (3, 2), "{summary:?}");
}

/// Reading a pipe waits for someone to write to it, which an import can't be stopped from.
#[cfg(unix)]
#[test]
fn a_pipe_picked_for_a_movie_is_refused() {
    let (folder, cache) = (TempDir::new("pipe"), TempDir::new("cache"));
    let pipe = folder.join("pipe.mov");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipping: no mkfifo");
        return;
    }
    let importer = setup(&cache).importer;
    let (done, ended) = std::sync::mpsc::channel();
    let path = pipe.clone();
    std::thread::spawn(move || {
        let job = importer.import_paths(vec![path], &plugged_in(), ImportOptions::default());
        done.send(job.wait())
    });
    let events = ended
        .recv_timeout(Duration::from_secs(20))
        .expect("it ends");
    let failed = events.iter().find_map(|e| match e {
        ImportEvent::Failed { path, kind, .. } => Some((path, *kind)),
        _ => None,
    });
    assert_eq!(failed, Some((&pipe, FailureKind::Unreadable)));
}

/// A project can't hold a path that isn't valid Unicode, so such a file is refused by name, on
/// its own and in a folder, and the rest is imported.
#[cfg(unix)]
#[test]
fn files_named_outside_unicode_are_refused_for_their_name() {
    use std::os::unix::ffi::OsStrExt;
    let (folder, cache) = (TempDir::new("names"), TempDir::new("cache"));
    let good = folder.join("caf\u{e9}.mov");
    let bad = folder
        .join("")
        .join(std::ffi::OsStr::from_bytes(b"caf\xe9.mov"));
    for path in [&good, &bad] {
        Fake::video(64, 36, 4).write(path);
    }
    let s = setup(&cache);
    for paths in [
        vec![folder.path().to_path_buf()],
        vec![bad.clone(), good.clone()],
    ] {
        let events = s
            .importer
            .import_paths(paths, &plugged_in(), ImportOptions::default())
            .wait();
        let failed = events.iter().filter_map(|e| match e {
            ImportEvent::Failed { path, kind, .. } => Some((path, *kind)),
            _ => None,
        });
        assert_eq!(failed.collect::<Vec<_>>(), [(&bad, FailureKind::Name)]);
        let clips = events.iter().filter_map(|e| match e {
            ImportEvent::Clip { clip, .. } => Some(clip.path()),
            _ => None,
        });
        assert_eq!(clips.collect::<Vec<_>>(), [good.as_path()]);
    }
}

#[test]
fn a_control_cancels_the_import_whose_events_another_thread_reads() {
    let (folder, cache) = (TempDir::new("control"), TempDir::new("cache"));
    let files: Vec<_> = (0..200)
        .map(|i| {
            let p = folder.join(&format!("A001_06101310_C{i:03}.mov"));
            Fake::video(64, 36, 4).write(&p);
            p
        })
        .collect();
    let s = setup(&cache);
    let job = s
        .importer
        .import_files(files, &on_battery(), ImportOptions::default());
    let control = job.control();
    control.cancel();
    let events = std::thread::spawn(move || job.wait()).join().unwrap();
    assert!(control.is_cancelled());
    let Some(ImportEvent::Finished(summary)) = events.last() else {
        panic!("{events:?}")
    };
    assert!(summary.cancelled && summary.clips < 200, "{summary:?}");
}

/// Playback and the power plug change what an import may use while it runs. It always gets to
/// the end, with every clip and every proxy accounted for.
#[test]
fn an_import_finishes_whatever_it_is_given_while_it_runs() {
    let (folder, cache) = (TempDir::new("shares"), TempDir::new("cache"));
    const CLIPS: usize = 60;
    for i in 0..CLIPS {
        let name = format!("A001_06101310_C{i:03}");
        Fake::video(64, 36, 4).write(&folder.join(&format!("{name}.mov")));
        Fake::video(32, 18, 4).write(&folder.join(&format!("Proxy/{name}.mov")));
    }
    let s = setup(&cache);
    let job = s
        .importer
        .import_folder(folder.path(), &on_battery(), ImportOptions::default());
    let control = job.control();
    control.set_workers(0);
    let powers = [on_battery(), plugged_in()];
    let (mut clips, mut changes) = (0, (0u16..).zip(powers.iter().cycle()));
    let summary = loop {
        match job.events().recv_timeout(Duration::from_secs(20)) {
            Ok(ImportEvent::Finished(summary)) => break summary,
            Ok(ImportEvent::Clip { .. }) => clips += 1,
            Ok(_) => {}
            Err(e) => panic!("the import stands still after {clips} clips: {e}"),
        }
        let (n, power) = changes.next().unwrap();
        control.set_workers(n % 4);
        control.set_power_profile(power);
    };
    assert_eq!((clips, summary.clips, summary.failed), (CLIPS, CLIPS, 0));
    assert_eq!(summary.verified + summary.deferred, CLIPS, "{summary:?}");
}

/// Whoever divides the machine hears what the thumbnailer could use, and its answer holds
/// however often it changes.
#[test]
fn thumbnails_ask_for_workers_and_take_what_they_get() {
    let (folder, cache) = (TempDir::new("workers"), TempDir::new("cache"));
    for i in 0..3 {
        Fake::video(64, 36, 4).write(&folder.join(&format!("{i}.mov")));
    }
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&s.importer, &folder, &on_battery(), &mut catalog, &mut ids);
    let specs: Vec<_> = ["0.mov", "1.mov", "2.mov"]
        .map(|name| by_name(&catalog, name))
        .map(|id| catalog.thumbnail_spec(id, &s.profiles, None, ThumbnailSize::DEFAULT))
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(specs.len(), 3);
    let (registry, _) = fake_registry();
    let (thumbs, events) = Thumbnailer::new(registry, None, &plugged_in());
    let workers = |on_screen, background| Workers {
        on_screen,
        background,
    };
    thumbs.set_workers(workers(0, 0));
    let (tx, demand) = std::sync::mpsc::channel();
    thumbs.on_demand(move |w| tx.send(w).unwrap());
    let visible = thumbs.request(specs[0].clone(), ThumbnailPriority::Visible);
    let _offscreen = thumbs.request(specs[1].clone(), ThumbnailPriority::Background);
    let _offscreen = thumbs.request(specs[2].clone(), ThumbnailPriority::Background);
    let wanted = [(0, 0), (1, 0), (1, 1), (1, 2)].map(|(v, b)| workers(v, b));
    assert_eq!(demand.try_iter().collect::<Vec<_>>(), wanted);
    thumbs.wait_idle();
    assert_eq!(events.try_iter().count(), 0, "no worker, no picture");

    // On screen only, then the rest.
    thumbs.set_workers(workers(1, 0));
    thumbs.wait_idle();
    let got: Vec<_> = events.try_iter().collect();
    assert!(
        matches!(&got[..], [ThumbnailEvent::Ready { ticket, .. }] if *ticket == visible.id()),
        "{got:?}"
    );
    assert_eq!(demand.try_iter().collect::<Vec<_>>(), [workers(0, 2)]);
    thumbs.set_workers(workers(1, 1));
    thumbs.wait_idle();
    assert_eq!(events.try_iter().count(), 2);
    let wanted = [workers(0, 1), workers(0, 0)];
    assert_eq!(demand.try_iter().collect::<Vec<_>>(), wanted);
}

#[test]
fn originals_sharing_a_stem_do_not_both_claim_one_proxy() {
    let (folder, cache) = (TempDir::new("stems"), TempDir::new("cache"));
    Fake::video(64, 36, 4).write(&folder.join("A001_06101310_C001.mov"));
    Fake::video(64, 36, 4).write(&folder.join("A001_06101310_C001.mxf"));
    Fake::video(32, 18, 4).write(&folder.join("Proxy/A001_06101310_C001.mp4"));
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (events, summary) = import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    assert_eq!((summary.clips, summary.proxies), (2, 0), "{summary:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        ImportEvent::Skipped {
            reason: SkipReason::OrphanProxy,
            ..
        }
    )));
}

#[test]
fn a_verification_of_a_file_that_changed_since_is_not_applied() {
    let (folder, cache) = (TempDir::new("stale"), TempDir::new("cache"));
    card(&folder);
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&s.importer, &folder, &on_battery(), &mut catalog, &mut ids);
    let id = by_name(&catalog, "A001_06101310_C053.mov");
    let entry = catalog.get(id).unwrap().clone();
    let prefs = fc_catalog::import::verification_preferences(&plugged_in());
    let (original, pairing) =
        s.importer
            .verify_pairing(&entry.original, entry.proxy.as_ref().unwrap(), &prefs);
    assert!(pairing.usable_for_preview());

    // The original is replaced (new size) and re-imported before the result arrives.
    let path = folder.join("A001_06101310_C053.mov");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"\n\n");
    std::fs::write(&path, bytes).unwrap();
    import(&s.importer, &folder, &on_battery(), &mut catalog, &mut ids);
    assert_ne!(catalog.get(id).unwrap().original.stamp, original.stamp);

    assert_eq!(catalog.set_verified(original, pairing), None);
    assert_eq!(catalog.needs_verification(), vec![id]);
}

#[test]
fn spans_reach_the_last_frame_when_the_duration_is_unknown() {
    let (folder, cache) = (TempDir::new("no-duration"), TempDir::new("cache"));
    for (path, w, h) in [
        ("A001_06101310_C001.mov", 64, 36),
        ("Proxy/A001_06101310_C001.mov", 32, 18),
    ] {
        let mut f = Fake::video(w, h, 48).build();
        f.description.duration = None;
        for s in &mut f.description.streams {
            s.duration = None;
        }
        f.write(&folder.join(path));
    }
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (_, summary) = import(&s.importer, &folder, &plugged_in(), &mut catalog, &mut ids);
    assert_eq!(summary.verified, 1, "{summary:?}");
    let entry = catalog.entries().next().unwrap();
    let span = entry.original.frame_span.unwrap();
    assert_eq!(span.last, fc_core::FrameRate::FPS_24.time_of_frame(47));
}

/// Clips must end at the last picture, or an export would hold it frozen, whatever the file
/// declares. First like Matroska: the video stream declares no duration, and the container's
/// includes a longer audio tail.
#[test]
fn clips_end_at_the_last_picture_whatever_the_file_declares() {
    let (folder, cache) = (TempDir::new("mkv-tail"), TempDir::new("cache"));
    let mut f = Fake::video(64, 36, 48).build();
    f.description.duration = Some(fc_core::Time::from_secs_int(5));
    f.description.streams[0].duration = None;
    f.write(&folder.join("interview.mkv"));
    let two = fc_core::FrameRate::FPS_24.time_of_frame(48);

    // Without packet times the container's duration stays.
    let s = setup(&cache);
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&s.importer, &folder, &on_battery(), &mut catalog, &mut ids);
    let entry = catalog.entries().next().unwrap();
    assert_eq!(entry.duration(), Some(fc_core::Time::from_secs_int(5)));

    // With them, read without decoding even on battery and cached.
    let cache = TempDir::new("cache-pkt");
    let profiles = Arc::new(ProfileRegistry::with_builtins());
    for (round, expected_reads) in [(0, 1), (1, 0)] {
        let (registry, counters) = common::fake_registry_with_stream_times();
        let importer = Importer::new(
            registry,
            Arc::clone(&profiles),
            ProbeCache::new(cache.path()),
        );
        let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
        import(&importer, &folder, &on_battery(), &mut catalog, &mut ids);
        let entry = catalog.entries().next().unwrap();
        assert_eq!(entry.duration(), Some(two), "round {round}");
        assert_eq!(counters.stream_times(), expected_reads, "round {round}");
        assert_eq!(counters.opens(), 0, "no decoding");
    }

    // What a video declares itself is no more to go by: a file cut without encoding holds a
    // little less or more than it says.
    let other = TempDir::new("cut");
    let mut f = Fake::video(64, 36, 48).build();
    f.description.streams[0].duration = Some(fc_core::FrameRate::FPS_24.time_of_frame(50));
    f.write(&other.join("clip.mov"));
    let (registry, counters) = common::fake_registry_with_stream_times();
    let importer = Importer::new(registry, profiles, ProbeCache::new(cache.path()));
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    import(&importer, &other, &on_battery(), &mut catalog, &mut ids);
    assert_eq!(catalog.entries().next().unwrap().duration(), Some(two));
    assert_eq!((counters.stream_times(), counters.opens()), (1, 0));

    // Of a file that was cut off, what is left is known without reading more.
    let half = TempDir::new("cut-off");
    let mut f = Fake::video(64, 36, 48).build();
    f.description.streams[0].cut_off = Some(fc_core::Time::from_secs_int(1));
    f.write(&half.join("clip.mov"));
    let mut catalog = Catalog::new();
    import(&importer, &half, &on_battery(), &mut catalog, &mut ids);
    let one = Some(fc_core::Time::from_secs_int(1));
    assert_eq!(catalog.entries().next().unwrap().duration(), one);
    assert_eq!(counters.stream_times(), 1);

    // The probe can't always tell. Pictures that end long before the file says do, also when
    // it is known from the cache.
    let half = TempDir::new("ends-early");
    let mut f = Fake::video(64, 36, 24).build();
    f.description.streams[0].duration = Some(two);
    f.write(&half.join("clip.mxf"));
    for _ in 0..2 {
        let mut catalog = Catalog::new();
        import(&importer, &half, &on_battery(), &mut catalog, &mut ids);
        let entry = catalog.entries().next().unwrap();
        assert_eq!(entry.duration(), one);
        assert_eq!(entry.original.description.cut_off(), one);
        assert_eq!(counters.stream_times(), 2);
    }
    // So does a file first measured to compare it with another one.
    f.write(&half.join("proxy.mxf"));
    let probe = || {
        importer
            .probe_file(&half.join("proxy.mxf"), true)
            .unwrap()
            .0
    };
    let prefs = fc_media::DecodePreferences::default();
    assert!(importer.frame_span(&mut probe(), &prefs).unwrap().1);
    assert_eq!(probe().description.cut_off(), one);
}

/// Sound is as long as it says, or as is found when it says nothing. What is only promised is
/// refused: a copy that stopped after the header, and pictures nothing says the times of. A
/// recording without pictures that has a track for them is its sound.
#[test]
fn what_a_file_holds_is_measured_and_what_holds_nothing_is_refused() {
    let (folder, cache) = (TempDir::new("holds"), TempDir::new("cache"));
    let secs = |n| Some(fc_core::Time::from_secs_int(n));
    let write = |name: &str, fake: Fake, change: &dyn Fn(&mut common::FakeFile)| {
        let mut f = fake.build();
        change(&mut f);
        f.write(&folder.join(name));
    };
    let unsaid = |f: &mut common::FakeFile| {
        f.description.duration = None;
        f.description.streams[0].duration = None;
    };
    // Sound starts a little after time zero here, and its first packet with it.
    let from_start = |f: &mut common::FakeFile| {
        f.description.streams[0].start = secs(0);
    };
    let half = |f: &mut common::FakeFile| {
        from_start(f);
        f.frames.truncate(24);
    };
    let (sound, video) = (Fake::audio_only, || Fake::video(64, 36, 48));
    write("whole.mp3", sound(), &from_start);
    write("unsaid.aac", sound(), &|f| (unsaid(f), from_start(f)).1);
    write("half.flac", sound(), &half);
    write("empty.flac", sound(), &|f| f.frames.clear());
    write("empty.mkv", video(), &|f| f.frames.clear());
    write("sound only.webm", video(), &|f| f.empty = vec![0]);
    write("sound only, unsaid.webm", video(), &|f| {
        f.empty = vec![0];
        f.description.duration = None;
        f.description.streams[1].start = secs(0);
    });
    write("start of a copy.mkv", video(), &|f| {
        f.empty = vec![0];
        f.frames.truncate(6);
        f.description.streams[1].duration = None;
    });
    write("nothing at all.mkv", video(), &|f| f.empty = vec![0, 1]);
    write("no times.mov", video(), &|f| {
        (unsaid(f), f.untimed = true).1
    });
    write("no times.mp3", sound(), &|f| {
        (unsaid(f), f.untimed = true).1
    });
    write("photo.mov", video(), &|f| {
        unsaid(f);
        f.untimed = true;
        f.description.photo = true;
    });
    // Its times can't be read, but it says how long it is: better than nothing.
    write("scratched.mp4", video(), &|f| f.untimed = true);

    for round in ["cold", "warm"] {
        let importer = Importer::new(
            common::fake_registry_with_stream_times().0,
            Arc::new(ProfileRegistry::with_builtins()),
            ProbeCache::new(cache.path()),
        );
        let paths = vec![folder.path().to_path_buf()];
        let events = importer
            .import_paths(paths, &on_battery(), ImportOptions::default())
            .wait();
        let name = |p: &Path| p.file_name().unwrap().to_str().unwrap().to_owned();
        let mut clips = Vec::new();
        let mut failed = Vec::new();
        for event in &events {
            match event {
                ImportEvent::Clip { clip, .. } => {
                    let file = &clip.original;
                    let cut_off = file.description.cut_off();
                    clips.push((name(clip.path()), file.duration(), cut_off));
                }
                ImportEvent::Failed { path, kind, .. } => failed.push((name(path), *kind)),
                _ => {}
            }
        }
        clips.sort();
        failed.sort_by(|a, b| a.0.cmp(&b.0));
        let clip = |name: &str, length, cut_off| (name.to_owned(), length, cut_off);
        assert_eq!(
            clips,
            [
                clip("half.flac", secs(1), secs(1)),
                clip("photo.mov", None, None),
                clip("scratched.mp4", secs(2), None),
                clip("sound only, unsaid.webm", secs(2), None),
                clip("sound only.webm", secs(2), None),
                clip("unsaid.aac", secs(2), None),
                clip("whole.mp3", secs(2), None),
            ],
            "{round}"
        );
        let failure = |name: &str, kind| (name.to_owned(), kind);
        assert_eq!(
            failed,
            [
                failure("empty.flac", FailureKind::Damaged),
                failure("empty.mkv", FailureKind::Damaged),
                failure("no times.mov", FailureKind::NoLength),
                failure("no times.mp3", FailureKind::Damaged),
                failure("nothing at all.mkv", FailureKind::Damaged),
                failure("start of a copy.mkv", FailureKind::Damaged),
            ],
            "{round}"
        );
    }
}

#[test]
fn packet_timestamps_verify_eagerly_even_on_battery_without_decoding() {
    let (folder, cache) = (TempDir::new("pkt-battery"), TempDir::new("cache"));
    card(&folder);
    let (registry, counters) = common::fake_registry_with_stream_times();
    let profiles = Arc::new(ProfileRegistry::with_builtins());
    let importer = Importer::new(
        registry,
        Arc::clone(&profiles),
        ProbeCache::new(cache.path()),
    );

    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let (events, summary) = import(&importer, &folder, &on_battery(), &mut catalog, &mut ids);
    assert_eq!(summary.verified, 1, "{summary:?}");
    assert_eq!(summary.not_usable, 1);
    assert_eq!(summary.deferred, 0);
    assert_eq!(counters.opens(), 0, "no video decoding needed");
    assert_eq!(
        counters.stream_times(),
        4 + 1,
        "the originals, and the proxy of the one metadata-matching clip"
    );
    // The clip arrived already verified on its Clip event, without waiting for a Verified event.
    assert!(
        events.iter().any(|e| matches!(
            e,
            ImportEvent::Clip { clip, .. }
                if clip.path().ends_with("A001_06101310_C053.mov")
                    && clip.proxy.as_ref().is_some_and(|p| p.usable_for_preview())
        )),
        "{events:?}"
    );
    let c053 = catalog
        .get(by_name(&catalog, "A001_06101310_C053.mov"))
        .unwrap();
    assert_eq!(c053.preview_source().role, SourceRole::Proxy);

    // Warm import reads cached spans without calling stream_times or decoding.
    let (registry2, counters2) = common::fake_registry_with_stream_times();
    let importer2 = Importer::new(
        registry2,
        Arc::clone(&profiles),
        ProbeCache::new(cache.path()),
    );
    let (_, warm) = import(
        &importer2,
        &folder,
        &on_battery(),
        &mut Catalog::new(),
        &mut IdAllocator::new(),
    );
    assert_eq!(warm.verified, 1);
    assert_eq!(counters2.stream_times(), 0);
    assert_eq!(counters2.opens(), 0);

    // OnDemand policy still skips even packet-timestamp verification during import: only the
    // originals are read, for their length.
    let cache2 = TempDir::new("cache-ondemand");
    let (registry3, counters3) = common::fake_registry_with_stream_times();
    let importer3 = Importer::new(registry3, profiles, ProbeCache::new(cache2.path()));
    let job = importer3.import_folder(
        folder.path(),
        &plugged_in(),
        ImportOptions {
            verify: VerifyPolicy::OnDemand,
            ..ImportOptions::default()
        },
    );
    let mut cat3 = Catalog::new();
    let mut ids3 = IdAllocator::new();
    for e in job.wait() {
        cat3.apply(&e, &mut ids3);
    }
    assert_eq!(counters3.stream_times(), 4);
    assert_eq!(counters3.opens(), 0);
    assert_eq!(
        cat3.needs_verification(),
        vec![by_name(&cat3, "A001_06101310_C053.mov")]
    );
}
