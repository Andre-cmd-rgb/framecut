//! Media integrity with generated fake media: source identities, checking a reopened
//! project's files, relinking moved, renamed and copied sources, and input-profile
//! diagnostics. Runs anywhere; `footage.rs` repeats the key cases with real clips.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use common::{
    Fake, TempDir, fake_registry, fake_registry_with_stream_times, plugged_in, rec709_tags,
};
use fc_catalog::{
    AssumedBasis, Catalog, ExportGate, IdentityCheck, IdentityDifference, ImportEvent,
    ImportOptions, ImportedClip, Importer, Invalidation, KnownBasis, LostSource, MatchQuality,
    ProbeCache, ProfileDiagnosis, SavedSource, SourceCheck, SourceIdentity, UnsupportedColor,
};
use fc_color::{ProfileRegistry, UnhandledTransfer};
use fc_core::{IdAllocator, MediaId};
use fc_media::{ColorPrimaries, ColorRange, ColorTags, MatrixCoefficients, TransferCharacteristic};

const C053: &str = "A001_06101310_C053.mov";
const C119: &str = "A001_07201956_C119.mov";

fn c053() -> Fake {
    Fake::video(384, 216, 48).iphone("2026-06-10T13:10:20+0200")
}

fn c119() -> Fake {
    Fake::video(192, 144, 24).iphone("2026-07-20T19:56:15+0200")
}

/// A card: two originals with camera proxies.
fn card(dir: &Path) {
    c053().write(&dir.join(C053));
    Fake::video(192, 108, 48).write(&dir.join("Proxy").join(C053));
    c119().write(&dir.join(C119));
    Fake::video(96, 72, 24).write(&dir.join("Proxy").join(C119));
}

fn importer(cache: &TempDir) -> Importer {
    Importer::new(
        fake_registry().0,
        Arc::new(ProfileRegistry::with_builtins()),
        ProbeCache::new(cache.path()),
    )
}

fn import_folder(importer: &Importer, dir: &Path, options: ImportOptions) -> Vec<ImportedClip> {
    importer
        .import_folder(dir, &plugged_in(), options)
        .wait()
        .into_iter()
        .filter_map(|e| match e {
            ImportEvent::Clip { clip, .. } => Some(*clip),
            _ => None,
        })
        .collect()
}

/// Imports `dir` into a fresh catalog, like a first import into a project.
fn catalog_of(importer: &Importer, dir: &Path) -> (Catalog, IdAllocator) {
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    for e in importer
        .import_folder(dir, &plugged_in(), ImportOptions::default())
        .wait()
    {
        catalog.apply(&e, &mut ids);
    }
    (catalog, ids)
}

fn id_of(catalog: &Catalog, name: &str) -> MediaId {
    catalog
        .entries()
        .find(|e| e.file_name() == name)
        .unwrap_or_else(|| panic!("{name} not imported"))
        .id
}

/// What the project file would hold for `id`, written and read back through JSON.
fn saved(catalog: &Catalog, id: MediaId) -> SavedSource {
    let mut metadata = serde_json::Value::Null;
    assert!(
        catalog
            .get(id)
            .unwrap()
            .saved()
            .write_metadata(&mut metadata)
    );
    let text = serde_json::to_string(&metadata).unwrap();
    SavedSource::from_metadata(&serde_json::from_str(&text).unwrap())
}

fn identity(saved: &SavedSource) -> &SourceIdentity {
    saved.identity.as_ref().expect("an identity was saved")
}

#[test]
fn identities_are_saved_with_the_project_and_survive_reimport() {
    let (folder, cache) = (TempDir::new("identity-saved"), TempDir::new("cache"));
    card(folder.path());
    let imp = importer(&cache);
    let (mut catalog, _) = catalog_of(&imp, folder.path());
    let id = id_of(&catalog, C053);
    catalog.overrides_mut(id).unwrap().disable_proxy = true;
    let s = saved(&catalog, id);
    assert!(s.overrides.disable_proxy);
    let identity = identity(&s);
    assert_eq!(
        identity.created.as_deref(),
        Some("2026-06-10T13:10:20+0200")
    );
    assert_eq!(identity.streams.len(), 2, "video and audio");
    assert_ne!(
        identity.slices,
        catalog
            .get(id_of(&catalog, C119))
            .unwrap()
            .identity()
            .unwrap()
            .slices
    );

    // A warm re-import answers from the cache with the same identity, and so does a
    // re-import that reads the slices again.
    for recheck_content in [false, true] {
        let clips = import_folder(
            &imp,
            folder.path(),
            ImportOptions {
                recheck_content,
                ..ImportOptions::default()
            },
        );
        let clip = clips.iter().find(|c| c.path().ends_with(C053)).unwrap();
        assert_eq!(
            identity.check(clip.original.identity()),
            IdentityCheck::Same
        );
    }
    let SourceCheck::Same(file) = imp.check_source(&folder.join(C053), identity) else {
        panic!("the file is still the source");
    };
    assert_eq!(file.identity(), Some(identity));
    assert_eq!(file.path(), catalog.get(id).unwrap().path());
}

#[test]
fn saved_sources_read_older_and_damaged_metadata() {
    // As fc-app wrote it before identities: overrides only, other keys beside it.
    let old = serde_json::json!({
        "framecut.catalog": { "overrides": { "input_profile": "rec709", "recording_day": null, "disable_proxy": false } },
        "other": 1
    });
    let s = SavedSource::from_metadata(&old);
    assert_eq!(s.overrides.input_profile.as_deref(), Some("rec709"));
    assert_eq!(s.identity, None);

    // A damaged identity loses only itself.
    let damaged = serde_json::json!({
        "framecut.catalog": { "overrides": { "input_profile": "rec709", "recording_day": null, "disable_proxy": true }, "identity": { "size": "big" } }
    });
    let s = SavedSource::from_metadata(&damaged);
    assert!(s.overrides.disable_proxy);
    assert_eq!(s.identity, None);
    assert_eq!(
        SavedSource::from_metadata(&serde_json::Value::Null),
        SavedSource::default()
    );

    // Writing nothing removes the key and keeps the rest.
    let mut metadata = old.clone();
    assert!(SavedSource::default().write_metadata(&mut metadata));
    assert_eq!(metadata, serde_json::json!({ "other": 1 }));
    assert!(!SavedSource::default().write_metadata(&mut metadata));
}

#[test]
fn a_different_file_at_the_old_path_is_reported_changed() {
    let (folder, cache) = (TempDir::new("changed"), TempDir::new("cache"));
    card(folder.path());
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let s = saved(&catalog, id_of(&catalog, C053));
    let path = folder.join(C053);

    // Another recording now has the name.
    Fake::video(384, 216, 24)
        .iphone("2026-06-11T09:00:00+0200")
        .write(&path);
    let SourceCheck::Changed {
        differences,
        file: Some(file),
        probe_error: None,
    } = imp.check_source(&path, identity(&s))
    else {
        panic!("must be changed");
    };
    assert!(differences.contains(&IdentityDifference::Content));
    assert!(
        differences
            .iter()
            .any(|d| matches!(d, IdentityDifference::Duration { .. })),
        "{differences:?}"
    );
    assert!(
        differences
            .iter()
            .any(|d| matches!(d, IdentityDifference::CreationTime { .. })),
        "{differences:?}"
    );
    assert_eq!(file.path(), path);

    // A reopened project's import reports the new file's identity, which does not match.
    let clips = import_folder(&imp, folder.path(), ImportOptions::default());
    let clip = clips.iter().find(|c| c.path().ends_with(C053)).unwrap();
    assert!(matches!(
        identity(&s).check(clip.original.identity()),
        IdentityCheck::Changed(_)
    ));

    // Nothing there, or a folder there.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(imp.check_source(&path, identity(&s)), SourceCheck::Missing);
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(
        imp.check_source(&path, identity(&s)),
        SourceCheck::Unreadable(_)
    ));
}

/// The probe cache knows a file by path, size and modified time. A different file with all
/// three equal is caught by reading the slices again; a plain re-import still trusts the
/// cache, which is why reopening a project sets `recheck_content`.
#[test]
fn a_same_size_same_time_replacement_is_caught_by_rechecking_content() {
    let (folder, cache) = (TempDir::new("same-stamp"), TempDir::new("cache"));
    card(folder.path());
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let s = saved(&catalog, id_of(&catalog, C053));
    let path = folder.join(C053);
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let before = std::fs::read(&path).unwrap();

    // Same JSON length, other pixels, then the old modified time back.
    Fake {
        yuv: [129, 128, 128],
        ..c053()
    }
    .write(&path);
    assert_eq!(std::fs::read(&path).unwrap().len(), before.len());
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let trusted = import_folder(&imp, folder.path(), ImportOptions::default());
    let clip = trusted.iter().find(|c| c.path().ends_with(C053)).unwrap();
    assert_eq!(
        identity(&s).check(clip.original.identity()),
        IdentityCheck::Same,
        "documented limit: the cache answers for an unchanged stamp"
    );

    let job = imp.import_folder(
        folder.path(),
        &plugged_in(),
        ImportOptions {
            recheck_content: true,
            ..ImportOptions::default()
        },
    );
    let events = job.wait();
    let Some(ImportEvent::Finished(summary)) = events.last() else {
        panic!("no summary");
    };
    assert_eq!(summary.probed, 1, "only the replaced file is probed again");
    let clip = events
        .iter()
        .find_map(|e| match e {
            ImportEvent::Clip { clip, .. } if clip.path().ends_with(C053) => Some(clip),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        identity(&s).check(clip.original.identity()),
        IdentityCheck::Changed(vec![IdentityDifference::Content])
    );
    assert!(matches!(
        imp.check_source(&path, identity(&s)),
        SourceCheck::Changed { differences, .. } if differences == vec![IdentityDifference::Content]
    ));
    // The cache now holds the new file, so even a trusting import sees it.
    let trusted = import_folder(&imp, folder.path(), ImportOptions::default());
    let clip = trusted.iter().find(|c| c.path().ends_with(C053)).unwrap();
    assert!(matches!(
        identity(&s).check(clip.original.identity()),
        IdentityCheck::Changed(_)
    ));
}

#[test]
fn a_truncated_file_is_changed_not_the_source() {
    let (folder, cache) = (TempDir::new("truncated"), TempDir::new("cache"));
    card(folder.path());
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let s = saved(&catalog, id_of(&catalog, C053));
    let path = folder.join(C053);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
    let SourceCheck::Changed {
        differences,
        file,
        probe_error,
    } = imp.check_source(&path, identity(&s))
    else {
        panic!("must be changed");
    };
    assert!(file.is_none());
    assert!(probe_error.is_some());
    assert_eq!(
        differences,
        vec![
            IdentityDifference::Size {
                saved: bytes.len() as u64,
                found: (bytes.len() / 2) as u64
            },
            IdentityDifference::Content
        ]
    );
    // Searching does not offer it either.
    let lost = s.lost(MediaId(1), &path);
    let found = imp
        .find_relink_candidates(
            &[lost],
            &[folder.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(found[0].preselected(), None);
    assert_eq!(found[0].candidates[0].quality, MatchQuality::Different);
}

#[test]
fn a_moved_card_is_found_relinked_and_its_proxies_paired_again() {
    let (folder, cache, archive) = (
        TempDir::new("moved"),
        TempDir::new("cache"),
        TempDir::new("archive"),
    );
    card(folder.path());
    let imp = Importer::new(
        fake_registry_with_stream_times().0,
        Arc::new(ProfileRegistry::with_builtins()),
        ProbeCache::new(cache.path()),
    );
    let (mut catalog, _) = catalog_of(&imp, folder.path());
    let ids = [id_of(&catalog, C053), id_of(&catalog, C119)];
    catalog.overrides_mut(ids[0]).unwrap().input_profile = Some("rec709".into());
    let lost: Vec<LostSource> = ids
        .iter()
        .map(|&id| saved(&catalog, id).lost(id, catalog.get(id).unwrap().path()))
        .collect();

    // The whole card moves into an archive; an unrelated file shares a name elsewhere.
    let home = archive.join("2026/Card 1");
    std::fs::create_dir_all(home.parent().unwrap()).unwrap();
    std::fs::rename(folder.path(), &home).unwrap();
    Fake::video(64, 36, 5).write(&archive.join("Other").join(C119));
    assert_eq!(catalog.missing().len(), 2);

    let proposals = imp
        .find_relink_candidates(
            &lost,
            &[archive.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(proposals.len(), 2);
    for (p, name) in proposals.iter().zip([C053, C119]) {
        let choice = p.safe_choice().unwrap_or_else(|| panic!("{p:?}"));
        assert_eq!(choice.path, home.join(name));
        assert_eq!(choice.quality, MatchQuality::Exact);
        assert!(choice.differences.is_empty());
    }
    let other = &proposals[1].candidates[1];
    assert_eq!(other.quality, MatchQuality::Different);
    assert!(matches!(
        other.differences[0],
        IdentityDifference::Size { .. }
    ));

    for (p, &id) in proposals.iter().zip(&ids) {
        let clip = imp.relink_clip(&p.safe_choice().unwrap().path).unwrap();
        let inv = catalog.relink(id, clip).unwrap();
        assert_eq!(
            inv,
            Invalidation {
                decoders: true,
                probe: true,
                thumbnails: false,
                waveforms: false,
                proxy: true,
                input_profile: false,
            },
            "same content at a new path"
        );
        let entry = catalog.get(id).unwrap();
        assert_eq!(entry.id, id);
        assert!(entry.path().starts_with(&home));
        let pairing = entry.proxy.as_ref().unwrap();
        assert!(pairing.path.starts_with(home.join("Proxy")));
        assert!(pairing.usable_for_preview(), "checked from packet times");
    }
    assert_eq!(
        catalog
            .get(ids[0])
            .unwrap()
            .overrides
            .input_profile
            .as_deref(),
        Some("rec709"),
        "overrides survive relinking"
    );
    assert!(catalog.missing().is_empty());

    // Relinking to the same file again changes nothing.
    let clip = imp.relink_clip(&home.join(C053)).unwrap();
    assert!(catalog.relink(ids[0], clip).unwrap().is_empty());
}

#[test]
fn a_renamed_file_is_offered_not_chosen() {
    let (folder, cache) = (TempDir::new("renamed"), TempDir::new("cache"));
    card(folder.path());
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let id = id_of(&catalog, C053);
    let lost = saved(&catalog, id).lost(id, &folder.join(C053));
    let renamed = folder.join("Selects/opening shot.mov");
    std::fs::create_dir_all(renamed.parent().unwrap()).unwrap();
    std::fs::rename(folder.join(C053), &renamed).unwrap();

    let p = &imp
        .find_relink_candidates(
            &[lost],
            &[folder.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap()[0];
    assert_eq!(p.candidates.len(), 1, "{p:?}");
    assert_eq!(p.candidates[0].quality, MatchQuality::Renamed);
    assert_eq!(p.safe_choice(), None);
    assert_eq!(p.preselected().unwrap().path, renamed);
}

#[test]
fn identical_copies_are_ambiguous_and_decoys_are_different() {
    let (folder, cache, search) = (
        TempDir::new("copies"),
        TempDir::new("cache"),
        TempDir::new("search"),
    );
    card(folder.path());
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let id = id_of(&catalog, C053);
    let lost = saved(&catalog, id).lost(id, &folder.join("Trip/Card 1").join(C053));
    let original = std::fs::read(folder.join(C053)).unwrap();

    // Two identical copies, one in a folder named like the old one; a same-name file of the
    // same size with other content; a renamed identical copy.
    for dir in ["Backup A/Card 1", "Backup B"] {
        std::fs::create_dir_all(search.join(dir)).unwrap();
        std::fs::write(search.join(dir).join(C053), &original).unwrap();
    }
    let mut decoy = original.clone();
    let at = decoy.len() / 2;
    decoy[at] = if decoy[at] == b' ' { b'\t' } else { b' ' };
    std::fs::create_dir_all(search.join("Decoy")).unwrap();
    std::fs::write(search.join("Decoy").join(C053), &decoy).unwrap();
    std::fs::write(search.join("copy.mov"), &original).unwrap();

    let p = &imp
        .find_relink_candidates(
            &[lost],
            &[search.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap()[0];
    let summary: Vec<(PathBuf, MatchQuality)> = p
        .candidates
        .iter()
        .map(|c| {
            (
                c.path.strip_prefix(search.path()).unwrap().to_path_buf(),
                c.quality,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (Path::new("Backup A/Card 1").join(C053), MatchQuality::Exact),
            (Path::new("Backup B").join(C053), MatchQuality::Exact),
            (PathBuf::from("copy.mov"), MatchQuality::Renamed),
            (Path::new("Decoy").join(C053), MatchQuality::Different),
        ]
    );
    assert_eq!(p.candidates[0].shared_folders, 1);
    assert!(p.is_ambiguous());
    assert_eq!(p.safe_choice(), None, "the user chooses between copies");
    assert_eq!(
        p.preselected().unwrap().path,
        search.join("Backup A/Card 1").join(C053)
    );
    assert_eq!(
        p.candidates[3].differences,
        vec![IdentityDifference::Content]
    );
}

#[test]
fn unicode_and_long_paths_are_found_and_checked() {
    let (folder, cache) = (TempDir::new("unicode"), TempDir::new("cache"));
    let deep: PathBuf = std::iter::repeat_n("Ünïcødé 日本語 🎬 folder with a long name", 7)
        .enumerate()
        .map(|(i, s)| format!("{i} {s}"))
        .collect();
    let dir = folder.path().join("Été 2026 — カード").join(&deep);
    assert!(dir.as_os_str().len() > 300, "{}", dir.as_os_str().len());
    let name = "Prise n°1 — 東京 🎥.mov";
    c053().write(&dir.join(name));
    Fake::video(192, 108, 48).write(&dir.join("Proxy").join(name));

    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let id = id_of(&catalog, name);
    let s = saved(&catalog, id);
    let entry = catalog.get(id).unwrap();
    assert!(entry.proxy.is_some(), "proxy paired at a long path");
    assert!(imp.check_source(entry.path(), identity(&s)).is_same());

    // Moved and renamed into another long Unicode folder.
    let moved = folder
        .path()
        .join("Archivé")
        .join(&deep)
        .join("Nouveau nom 🎞.mov");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(entry.path(), &moved).unwrap();
    let p = &imp
        .find_relink_candidates(
            &[s.lost(id, entry.path())],
            &[folder.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap()[0];
    assert_eq!(p.preselected().unwrap().path, moved);
    assert_eq!(p.candidates[0].quality, MatchQuality::Renamed);
    assert_eq!(p.candidates[0].shared_folders, 7);
    assert!(imp.check_source(&moved, identity(&s)).is_same());
    let clip = imp.relink_clip(&moved).unwrap();
    assert_eq!(
        identity(&s).check(clip.original.identity()),
        IdentityCheck::Same
    );
}

/// Projects saved before identities can still find a missing source, by name only.
#[test]
fn sources_without_a_saved_identity_are_offered_by_name_only() {
    let (folder, cache) = (TempDir::new("no-identity"), TempDir::new("cache"));
    card(folder.path());
    std::fs::copy(folder.join(C053), folder.join("renamed.mov")).unwrap();
    let imp = importer(&cache);
    let lost = LostSource {
        media: MediaId(7),
        path: PathBuf::from("/gone").join(C053),
        identity: None,
    };
    let p = &imp
        .find_relink_candidates(
            &[lost],
            &[folder.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap()[0];
    assert_eq!(p.media, MediaId(7));
    assert_eq!(p.candidates.len(), 1, "renamed copies cannot be recognized");
    assert_eq!(p.candidates[0].quality, MatchQuality::NameOnly);
    assert_eq!(p.preselected(), None);
    assert_eq!(p.safe_choice(), None);

    // Searching a folder that does not exist is an error, not an empty answer.
    assert!(
        imp.find_relink_candidates(&[], &[folder.join("nowhere")], &AtomicBool::new(false))
            .is_err()
    );
    // Cancelled before it starts.
    assert!(matches!(
        imp.find_relink_candidates(&[], &[folder.path().to_path_buf()], &AtomicBool::new(true)),
        Err(fc_catalog::CatalogError::Cancelled)
    ));
}

/// Probe records written before identities are upgraded in place, without probing.
#[test]
fn cached_probes_without_identities_gain_them_without_probing() {
    let (folder, cache) = (TempDir::new("old-cache"), TempDir::new("cache"));
    card(folder.path());
    let (registry, counters) = fake_registry();
    let imp = Importer::new(
        registry,
        Arc::new(ProfileRegistry::with_builtins()),
        ProbeCache::new(cache.path()),
    );
    let first = import_folder(&imp, folder.path(), ImportOptions::default());
    let probes = counters.probes();
    for clip in &first {
        let key = fc_catalog::ProbeKey {
            path: clip.path().to_path_buf(),
            stamp: clip.original.stamp,
            providers: imp.providers_key().to_string(),
        };
        let mut record = imp.cache().load(&key).unwrap();
        record.identity = None;
        imp.cache().store(&record).unwrap();
    }
    let again = import_folder(&imp, folder.path(), ImportOptions::default());
    assert_eq!(counters.probes(), probes, "answered from the cache");
    for clip in &again {
        let before = first.iter().find(|c| c.path() == clip.path()).unwrap();
        assert_eq!(clip.original.identity, before.original.identity);
    }
}

/// A cached record without an identity cannot prove its probe describes the bytes there now.
/// When the bytes must be described as they are (reopening a project), it is probed again
/// rather than upgraded, so an identity never pairs new slices with an old probe.
#[test]
fn rechecking_content_probes_old_records_instead_of_upgrading_them() {
    let (folder, cache) = (TempDir::new("old-record-recheck"), TempDir::new("cache"));
    card(folder.path());
    let (registry, counters) = fake_registry();
    let imp = Importer::new(
        registry,
        Arc::new(ProfileRegistry::with_builtins()),
        ProbeCache::new(cache.path()),
    );
    let first = import_folder(&imp, folder.path(), ImportOptions::default());
    let originals = first.len();
    for clip in &first {
        let key = fc_catalog::ProbeKey {
            path: clip.path().to_path_buf(),
            stamp: clip.original.stamp,
            providers: imp.providers_key().to_string(),
        };
        let mut record = imp.cache().load(&key).unwrap();
        // An old record whose probe is not of the bytes there now (another file with the
        // same size and modified time replaced it): its creation tag is another one.
        record.identity = None;
        record.description.tags.insert(
            "com.apple.quicktime.creationdate".into(),
            "2020-01-01T00:00:00+0000".into(),
        );
        imp.cache().store(&record).unwrap();
    }
    let probes = counters.probes();
    let again = import_folder(
        &imp,
        folder.path(),
        ImportOptions {
            recheck_content: true,
            ..ImportOptions::default()
        },
    );
    assert_eq!(
        counters.probes(),
        probes + originals,
        "old records probed again"
    );
    for clip in &again {
        let before = first.iter().find(|c| c.path() == clip.path()).unwrap();
        assert_eq!(clip.original.identity, before.original.identity);
        assert_ne!(
            clip.original.identity().unwrap().created.as_deref(),
            Some("2020-01-01T00:00:00+0000")
        );
    }
    // The records now carry identities: the next recheck answers from the cache.
    let probes = counters.probes();
    import_folder(
        &imp,
        folder.path(),
        ImportOptions {
            recheck_content: true,
            ..ImportOptions::default()
        },
    );
    assert_eq!(counters.probes(), probes);
}

/// The same bytes read differently by another provider or version (FFmpeg updated, a fast
/// and a full probe path, a fixed tag reader) are the same source: probed fields never
/// override identical bytes, in checks or in relinking.
#[test]
fn identical_bytes_stay_the_source_when_a_provider_reads_them_differently() {
    let (folder, cache) = (TempDir::new("reread"), TempDir::new("cache"));
    card(folder.path());
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let id = id_of(&catalog, C053);
    let mut s = saved(&catalog, id);
    // As an older provider described it.
    let saved_id = s.identity.as_mut().unwrap();
    saved_id.duration = Some(fc_core::Time::from_secs_int(1000));
    saved_id.created = Some("2026-06-10T11:10:20.000000Z".into());
    saved_id.streams.clear();
    saved_id.streams.push(fc_catalog::StreamSignature::Video {
        codec: "other".into(),
        width: 1,
        height: 1,
    });
    let path = folder.join(C053);
    assert!(imp.check_source(&path, identity(&s)).is_same());

    let lost = s.lost(id, &folder.join("Old card").join(C053));
    let p = &imp
        .find_relink_candidates(
            &[lost],
            &[folder.path().to_path_buf()],
            &AtomicBool::new(false),
        )
        .unwrap()[0];
    assert_eq!(p.safe_choice().unwrap().path, path, "{p:?}");
}

/// A folder reached twice, through overlapping roots spelled differently, is read once: its
/// file is one candidate, not two "copies" that make the choice ambiguous.
#[test]
fn overlapping_roots_do_not_duplicate_candidates() {
    let (folder, cache) = (TempDir::new("overlap"), TempDir::new("cache"));
    card(&folder.join("Card 1"));
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let id = id_of(&catalog, C053);
    let lost = saved(&catalog, id).lost(id, &folder.join("Old/Card 1").join(C053));
    let roots = [
        folder.path().to_path_buf(),
        folder.join("Card 1").join("..").join("Card 1"),
    ];
    let p = &imp
        .find_relink_candidates(&[lost], &roots, &AtomicBool::new(false))
        .unwrap()[0];
    assert_eq!(p.candidates.len(), 1, "{p:?}");
    assert!(!p.is_ambiguous());
    assert_eq!(
        p.safe_choice().unwrap().path,
        folder.join("Card 1").join(C053)
    );
}

/// Saving never drops a saved identity because the source could not be read this time, nor
/// fields of the catalog's object written by a newer version.
#[test]
fn saving_keeps_a_saved_identity_and_unknown_fields() {
    let (folder, cache) = (TempDir::new("keep-identity"), TempDir::new("cache"));
    card(folder.path());
    let imp = importer(&cache);
    let (catalog, _) = catalog_of(&imp, folder.path());
    let s = saved(&catalog, id_of(&catalog, C053));
    let mut metadata = serde_json::Value::Null;
    s.write_metadata(&mut metadata);
    metadata[SavedSource::METADATA_KEY]["future"] = serde_json::json!(1);

    // Reopened while the file was locked: the entry has no identity.
    let mut unread = s.clone();
    unread.identity = None;
    unread.overrides.disable_proxy = true;
    assert!(unread.write_metadata(&mut metadata));
    let back = SavedSource::from_metadata(&metadata);
    assert_eq!(back.identity, s.identity);
    assert!(back.overrides.disable_proxy);
    assert_eq!(metadata[SavedSource::METADATA_KEY]["future"], 1);

    // Overrides back to defaults are removed; the identity and unknown fields stay.
    assert!(s.write_metadata(&mut metadata));
    assert!(
        metadata[SavedSource::METADATA_KEY]
            .get("overrides")
            .is_none()
    );
    assert!(!s.write_metadata(&mut metadata), "unchanged");
}

fn untagged() -> ColorTags {
    ColorTags {
        matrix: MatrixCoefficients::Unknown,
        primaries: ColorPrimaries::Unknown,
        transfer: TransferCharacteristic::Unknown,
        range: ColorRange::Unknown,
    }
}

#[test]
fn input_profiles_are_known_assumed_or_unsupported_never_silent() {
    let (folder, cache) = (TempDir::new("profiles"), TempDir::new("cache"));
    let dir = folder.path();
    c053().write(&dir.join("log.mov"));
    Fake {
        color: rec709_tags(),
        ..Fake::video(64, 36, 4)
    }
    .write(&dir.join("rec709.mov"));
    Fake {
        color: untagged(),
        ..Fake::video(64, 36, 4)
    }
    .write(&dir.join("untagged.mov"));
    Fake {
        color: ColorTags {
            transfer: TransferCharacteristic::Pq,
            ..rec709_tags()
        },
        ..Fake::video(64, 36, 4)
    }
    .write(&dir.join("pq.mov"));
    Fake {
        color: ColorTags {
            primaries: ColorPrimaries::Bt2020,
            ..rec709_tags()
        },
        ..Fake::video(64, 36, 4)
    }
    .write(&dir.join("wide.mov"));
    Fake::audio_only().write(&dir.join("music.wav"));

    let imp = importer(&cache);
    let profiles = ProfileRegistry::with_builtins();
    let (mut catalog, _) = catalog_of(&imp, dir);
    let diagnosis = |catalog: &Catalog, name: &str| {
        catalog
            .get(id_of(catalog, name))
            .unwrap()
            .profile_diagnosis(&profiles)
    };

    let log = diagnosis(&catalog, "log.mov");
    assert!(
        matches!(&log, ProfileDiagnosis::Known { profile, basis: KnownBasis::Recognized { .. } } if profile == "apple-log"),
        "{log:?}"
    );
    assert_eq!(log.export_gate(), ExportGate::Allow);
    assert!(matches!(
        diagnosis(&catalog, "rec709.mov"),
        ProfileDiagnosis::Known { profile, .. } if profile == "rec709"
    ));

    let untagged = diagnosis(&catalog, "untagged.mov");
    assert!(
        matches!(&untagged, ProfileDiagnosis::Assumed { profile, basis: AssumedBasis::WeakMatch { .. } } if profile == "rec709"),
        "{untagged:?}"
    );
    assert_eq!(untagged.export_gate(), ExportGate::Warn);
    assert_eq!(untagged.preview_profile(), Some("rec709"));
    assert!(
        untagged.explanation().contains("assumed"),
        "{}",
        untagged.explanation()
    );

    let pq = diagnosis(&catalog, "pq.mov");
    assert_eq!(
        pq,
        ProfileDiagnosis::Unsupported {
            problem: UnsupportedColor::Hdr(UnhandledTransfer::Pq),
            chosen: None
        }
    );
    assert_eq!(pq.export_gate(), ExportGate::Block);
    assert_eq!(pq.preview_profile(), Some("rec709"));

    let wide = diagnosis(&catalog, "wide.mov");
    assert!(matches!(
        &wide,
        ProfileDiagnosis::Unsupported { problem: UnsupportedColor::WideGamut { primaries }, chosen: None } if primaries == "bt2020"
    ));
    assert_eq!(wide.export_gate(), ExportGate::Block);

    let music = diagnosis(&catalog, "music.wav");
    assert_eq!(music, ProfileDiagnosis::NotVideo);
    assert_eq!(music.export_gate(), ExportGate::Allow);
    assert_eq!(music.preview_profile(), None);

    // Choosing a profile: confirms an assumption, overrides with a warning for HDR, and an
    // uninstalled choice blocks.
    let set = |catalog: &mut Catalog, name: &str, profile: &str| {
        let id = id_of(catalog, name);
        catalog.overrides_mut(id).unwrap().input_profile = Some(profile.into());
    };
    set(&mut catalog, "untagged.mov", "rec709");
    assert_eq!(
        diagnosis(&catalog, "untagged.mov"),
        ProfileDiagnosis::Known {
            profile: "rec709".into(),
            basis: KnownBasis::UserChoice
        }
    );
    set(&mut catalog, "pq.mov", "rec709");
    let pq = diagnosis(&catalog, "pq.mov");
    assert_eq!(pq.export_gate(), ExportGate::Warn);
    assert_eq!(pq.preview_profile(), Some("rec709"));
    set(&mut catalog, "wide.mov", "rec709");
    assert_eq!(
        diagnosis(&catalog, "wide.mov").export_gate(),
        ExportGate::Allow
    );
    set(&mut catalog, "log.mov", "removed-profile");
    let missing = diagnosis(&catalog, "log.mov");
    assert_eq!(
        missing,
        ProfileDiagnosis::Unsupported {
            problem: UnsupportedColor::MissingProfile("removed-profile".into()),
            chosen: None
        }
    );
    assert_eq!(missing.export_gate(), ExportGate::Block);
    for name in [
        "log.mov",
        "rec709.mov",
        "untagged.mov",
        "pq.mov",
        "wide.mov",
        "music.wav",
    ] {
        assert!(!diagnosis(&catalog, name).explanation().is_empty());
    }
}

/// Sound can begin and end in silence, so the same size and ends under another name may be
/// another stem of the same mix: it is offered, never preselected.
#[test]
fn sound_under_another_name_is_offered_unconfirmed() {
    let (folder, cache) = (TempDir::new("stems"), TempDir::new("cache"));
    let (drums, bass) = (folder.join("Drums.wav"), folder.join("Bass.wav"));
    Fake::audio_only().write(&drums);
    std::fs::copy(&drums, &bass).unwrap();
    let imp = importer(&cache);
    let clip = imp.relink_clip(&drums).unwrap();
    let identity = clip.original.identity().cloned();
    assert!(!identity.as_ref().unwrap().is_distinctive());
    let lost = |path: &str| LostSource {
        media: MediaId(1),
        path: PathBuf::from(path),
        identity: identity.clone(),
    };
    let look = |lost: LostSource| {
        let roots = [folder.path().to_path_buf()];
        let none = AtomicBool::new(false);
        imp.find_relink_candidates(&[lost], &roots, &none)
            .unwrap()
            .remove(0)
    };
    let named = look(lost("/gone/Drums.wav"));
    assert_eq!(named.preselected().unwrap().path, drums);
    let qualities: Vec<MatchQuality> = named.candidates.iter().map(|c| c.quality).collect();
    assert_eq!(qualities, [MatchQuality::Exact, MatchQuality::Alike]);
    let renamed = look(lost("/gone/Mix.wav"));
    assert_eq!(renamed.candidates.len(), 2);
    assert_eq!(renamed.preselected(), None);
}

/// A project can use a file in a proxy folder as a source. An original that appears next to
/// that folder later doesn't take its place, though an import would choose it.
#[test]
fn a_projects_source_in_a_proxy_folder_is_read_itself() {
    let (folder, cache) = (TempDir::new("proxy-source"), TempDir::new("cache"));
    card(folder.path());
    let (original, source) = (folder.join(C053), folder.path().join("Proxy").join(C053));
    let imp = importer(&cache);
    let read = |recheck_content| {
        let options = ImportOptions {
            recheck_content,
            ..ImportOptions::default()
        };
        let events = imp
            .import_files(vec![source.clone()], &plugged_in(), options)
            .wait();
        let clip = events.into_iter().find_map(|e| match e {
            ImportEvent::Clip { clip, .. } => Some(clip.path().to_path_buf()),
            _ => None,
        });
        clip.expect("a clip")
    };
    assert_eq!(read(false), original, "an import takes the original");
    assert_eq!(read(true), source, "a project keeps its source");
}
