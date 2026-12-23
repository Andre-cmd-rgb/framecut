//! Saving and loading project files.

mod common;

use std::fs;
use std::path::PathBuf;

use common::{Fx, secs};
use fc_core::{ClipId, FrameRate, Rational};
use fc_timeline::{Edit, EditError, FileError, FormatVersion, Operation, Project};
use serde_json::{Value, json};

/// A fresh directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("fc-timeline-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A small edit with linked clips, slow motion, operations and catalog metadata.
fn sample() -> Fx {
    let mut fx = Fx::new(FrameRate::new(24000, 1001));
    {
        let shot = fx.p.media_mut(fx.shot).unwrap();
        shot.proxy = Some(PathBuf::from("proxies/A001_proxy.mov"));
        shot.metadata = json!({ "codec": "hevc", "streams": [{ "time_base": [1, 480] }] });
    }
    let (v, _) = fx.append_av(0, 4);
    let slow = fx.shot(10, 5).with_speed(Rational::new(2, 5));
    fx.edit(Edit::Append {
        tracks: vec![fx.v1, fx.a1],
        clip: slow,
    });
    let ops = vec![
        Operation::new(
            1,
            "color.grade",
            2,
            json!({ "lut": "cinema-teal", "strength": 0.8 }),
        ),
        Operation::new(
            2,
            "vendor.future_effect",
            17,
            json!({ "anything": [1, { "deep": null }] }),
        ),
    ];
    fx.edit(Edit::SetOperations {
        clip: v,
        operations: ops,
    });
    fx
}

#[test]
fn save_and_load_round_trip() {
    let dir = TempDir::new("roundtrip");
    let path = dir.0.join("film.framecut");
    let fx = sample();
    fx.p.save(&path).unwrap();
    assert_eq!(
        dir.files(),
        ["film.framecut"],
        "no temporary or backup file after the first save"
    );

    let loaded = Project::load(&path).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
    assert_eq!(loaded.media(), fx.p.media());
    assert_eq!(loaded.to_json().unwrap(), fx.p.to_json().unwrap());
    assert_eq!(loaded.format_version(), FormatVersion::CURRENT);
    assert_eq!(loaded.undo_label(), None, "history is not saved");

    let json: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(json["format_version"], json!({ "major": 1, "minor": 4 }));
    assert_eq!(json["project_id"], json!(fx.p.id().to_string()));
    assert_eq!(loaded.id(), fx.p.id());
    assert_eq!(json["sequences"][0]["frame_rate"], json!([24000, 1001]));
}

#[test]
fn second_save_keeps_a_backup() {
    let dir = TempDir::new("backup");
    let path = dir.0.join("film.framecut");
    let mut fx = sample();
    fx.p.save(&path).unwrap();
    let first = fs::read_to_string(&path).unwrap();
    fx.edit(Edit::Append {
        tracks: vec![fx.v2],
        clip: fx.shot(30, 1),
    });
    fx.p.save(&path).unwrap();
    assert_eq!(dir.files(), ["film.framecut", "film.framecut.bak"]);
    assert_eq!(Project::backup_path(&path), dir.0.join("film.framecut.bak"));
    assert_eq!(
        fs::read_to_string(Project::backup_path(&path)).unwrap(),
        first
    );
    assert_eq!(Project::load(&path).unwrap().sequences(), fx.p.sequences());
}

#[test]
fn failed_save_leaves_nothing_behind() {
    let dir = TempDir::new("failed");
    let path = dir.0.join("missing-folder").join("film.framecut");
    let err = sample().p.save(&path).unwrap_err();
    assert!(matches!(err, FileError::Io { .. }), "{err}");
    assert!(dir.files().is_empty());
    assert!(matches!(Project::load(&path), Err(FileError::Io { .. })));
}

#[test]
fn unknown_fields_and_newer_minor_versions_survive() {
    let mut json: Value = serde_json::from_str(&sample().p.to_json().unwrap()).unwrap();
    json["format_version"]["minor"] = json!(7);
    json["future_project_setting"] = json!({ "a": 1 });
    json["media"][0]["future_media_field"] = json!("x");
    let seq = &mut json["sequences"][0];
    seq["future_sequence_field"] = json!([1, 2]);
    seq["tracks"][0]["future_track_field"] = json!(true);
    seq["tracks"][0]["clips"][0]["future_clip_field"] = json!({ "gain_db": -3 });
    seq["tracks"][0]["clips"][0]["operations"][1]["future_op_field"] = json!("kept");

    let loaded = Project::from_json(&json.to_string()).unwrap();
    assert_eq!(
        loaded.format_version(),
        FormatVersion { major: 1, minor: 7 }
    );
    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    assert_eq!(saved, json);
}

#[test]
fn newer_major_and_missing_versions_are_refused() {
    let mut json: Value = serde_json::from_str(&sample().p.to_json().unwrap()).unwrap();
    json["format_version"] = json!({ "major": 2, "minor": 0 });
    // A future major may change anything; the version check comes first.
    json["sequences"] = json!("reshaped");
    let err = Project::from_json(&json.to_string()).unwrap_err();
    assert!(
        matches!(
            err,
            FileError::NewerVersion {
                found: FormatVersion { major: 2, minor: 0 },
                ..
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("update Framecut"), "{err}");

    json.as_object_mut().unwrap().remove("format_version");
    assert!(matches!(
        Project::from_json(&json.to_string()),
        Err(FileError::MissingVersion)
    ));
    json["format_version"] = json!({ "major": 0, "minor": 9 });
    assert!(matches!(
        Project::from_json(&json.to_string()),
        Err(FileError::UnsupportedVersion(_))
    ));
    assert!(matches!(
        Project::from_json("{ not json"),
        Err(FileError::Json(_))
    ));
}

#[test]
fn loading_observes_saved_ids() {
    let mut json: Value = serde_json::from_str(&sample().p.to_json().unwrap()).unwrap();
    // A stale allocator: new IDs must still not collide with saved ones.
    json["ids"] = json!({ "next": 1 });
    json["sequences"][0]["tracks"][0]["clips"][0]["id"] = json!(500);
    let mut loaded = Project::from_json(&json.to_string()).unwrap();
    let v1 = loaded.sequence(0).unwrap().tracks().next().unwrap().id();
    let shot = loaded.media()[0].id();
    let clip = fc_timeline::NewClip::new(shot, secs(0), secs(1));
    let created = loaded
        .apply(
            0,
            Edit::Append {
                tracks: vec![v1],
                clip,
            },
        )
        .unwrap();
    assert!(created.clips[0] > ClipId(500), "{created:?}");
}

/// Whatever holds the highest saved ID, and whether the file's allocator is stale or missing,
/// new IDs go on after it.
#[test]
fn new_ids_never_repeat_a_saved_one() {
    let kinds = ["media", "track", "clip", "link", "transition"];
    let allocators = [Value::Null, json!({ "next": 1 }), json!({ "next": 12 })];
    for (high, ids) in kinds
        .iter()
        .flat_map(|high| allocators.iter().map(move |ids| (*high, ids)))
    {
        let id = |kind: &str, n: u64| if kind == high { 50 + n } else { n };
        let clip = |n: u64, link: u64, start: u64| {
            json!({
                "id": id("clip", n), "media": id("media", 1), "link": id("link", link),
                "timeline_start": [start, 1], "duration": [4, 1], "source_in": [10, 1],
            })
        };
        let mut file = json!({
            "format_version": { "major": 1, "minor": 3 },
            "ids": ids.clone(),
            "media": [{ "id": id("media", 1), "path": "a.mov" }],
            "sequences": [
                { "name": "Empty", "frame_rate": [24, 1], "tracks": [] },
                {
                    "name": "Main", "frame_rate": [24, 1],
                    "tracks": [
                        {
                            "id": id("track", 2), "kind": "video",
                            "clips": [clip(4, 8, 0), clip(5, 9, 4)],
                            "transitions": [{
                                "id": id("transition", 10), "from": id("clip", 4),
                                "to": id("clip", 5), "kind": "cross_dissolve",
                                "duration": [1, 1],
                            }],
                        },
                        {
                            "id": id("track", 3), "kind": "audio",
                            "clips": [clip(6, 8, 0), clip(7, 9, 4)],
                        },
                    ],
                },
            ],
        });
        if ids.is_null() {
            file.as_object_mut().unwrap().remove("ids");
        }
        let highest = (1..=10).flat_map(|n| kinds.map(|k| id(k, n)));
        let highest = highest.filter(|n| file.to_string().contains(&n.to_string()));
        let highest = highest.max().unwrap();

        let mut p = Project::from_json(&file.to_string()).unwrap();
        let what = format!("{high} highest, ids {ids}");
        let track = p.sequence(1).unwrap().tracks().next().unwrap().id();
        let edit = Edit::AddTrack {
            kind: fc_timeline::TrackKind::Audio,
            index: None,
        };
        let sound = p.apply(1, edit).unwrap().track.unwrap();
        let media = p.media()[0].id();
        let edit = Edit::Append {
            tracks: vec![track, sound],
            clip: fc_timeline::NewClip::new(media, secs(20), secs(2)),
        };
        let clips = p.apply(1, edit).unwrap().clips;
        let edit = Edit::AddTransition {
            clip: ClipId(id("clip", 5)),
            transition: fc_timeline::TransitionSpec::cross_dissolve(secs(1)),
            with_linked: false,
        };
        let transition = p.apply(1, edit).unwrap().transitions[0];
        let link = p.sequence(1).unwrap().clip(clips[0]).unwrap().link.unwrap();
        let mut new = vec![sound.0, clips[0].0, clips[1].0, transition.0, link.0];
        new.push(p.add_media("b.mov").0);
        assert!(new.iter().all(|n| *n > highest), "{what}: {new:?}");
        new.sort_unstable();
        new.dedup();
        assert_eq!(new.len(), 6, "{what}: {new:?}");
    }
}

/// A file name that isn't valid Unicode costs the project that file's place, never the save.
#[test]
fn a_media_path_that_is_not_unicode_can_be_saved() {
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(b"shots/caf\xe9.mov").to_owned()
    };
    #[cfg(windows)]
    let name = {
        use std::os::windows::ffi::OsStringExt;
        let wide: Vec<u16> = "shots/caf".encode_utf16().chain([0xD800]).collect();
        let mut name = std::ffi::OsString::from_wide(&wide);
        name.push(".mov");
        name
    };
    let mut fx = sample();
    let path = PathBuf::from(name);
    assert!(path.to_str().is_none());
    let shot = fx.p.media()[0].id();
    let media = fx.p.media_mut(shot).unwrap();
    media.proxy = Some(path.clone());
    media.path = path;
    let mut loaded = Project::from_json(&fx.p.to_json().unwrap()).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
    let media = loaded.media_mut(shot).unwrap();
    assert_eq!(media.path, PathBuf::from("shots/caf\u{fffd}.mov"));
    assert_eq!(media.proxy.as_ref(), Some(&media.path));
}

#[test]
fn inconsistent_projects_are_refused() {
    let base: Value = serde_json::from_str(&sample().p.to_json().unwrap()).unwrap();

    let mut overlap = base.clone();
    overlap["sequences"][0]["tracks"][0]["clips"][1]["timeline_start"] = json!([1, 1]);
    let err = Project::from_json(&overlap.to_string()).unwrap_err();
    assert!(
        matches!(err, FileError::Invalid(EditError::Overlap { .. })),
        "{err}"
    );

    let mut duplicate = base.clone();
    let first_id = duplicate["sequences"][0]["tracks"][0]["clips"][0]["id"].clone();
    duplicate["sequences"][0]["tracks"][0]["clips"][1]["id"] = first_id;
    let err = Project::from_json(&duplicate.to_string()).unwrap_err();
    assert!(
        matches!(err, FileError::Invalid(EditError::DuplicateId(_))),
        "{err}"
    );

    let mut dangling = base;
    dangling["media"] = json!([]);
    let err = Project::from_json(&dangling.to_string()).unwrap_err();
    assert!(
        matches!(err, FileError::Invalid(EditError::NoSuchMedia(_))),
        "{err}"
    );
}

/// Loads `json` after `change`, expecting an error and no panic.
fn refused(change: impl FnOnce(&mut Value)) -> FileError {
    let mut json: Value = serde_json::from_str(&sample().p.to_json().unwrap()).unwrap();
    change(&mut json);
    let text = json.to_string();
    match std::panic::catch_unwind(|| Project::from_json(&text)) {
        Ok(result) => result.expect_err("loaded"),
        Err(_) => panic!("loading panicked"),
    }
}

fn clip0(json: &mut Value) -> &mut Value {
    &mut json["sequences"][0]["tracks"][0]["clips"][0]
}

#[test]
fn hostile_numbers_are_refused_without_panicking() {
    // i64::MIN has no positive counterpart, so it is not a valid time.
    let err = refused(|j| clip0(j)["timeline_start"] = json!([i64::MIN, 1]));
    assert!(matches!(err, FileError::Json(_)), "{err}");
    let err = refused(|j| clip0(j)["timeline_start"] = json!([i64::MAX, 1]));
    assert!(
        matches!(err, FileError::Invalid(EditError::TimeOutOfRange(_))),
        "{err}"
    );
    // About a second, but with a denominator so large that its end is not representable.
    let err = refused(|j| clip0(j)["timeline_start"] = json!([i64::MAX - 10, i64::MAX]));
    assert!(
        matches!(err, FileError::Invalid(EditError::Overflow)),
        "{err}"
    );
    let err = refused(|j| clip0(j)["speed"] = json!([i64::MAX, 1]));
    assert!(
        matches!(err, FileError::Invalid(EditError::InvalidSpeed(_))),
        "{err}"
    );
    let err = refused(|j| clip0(j)["source_in"] = json!([1_i64 << 40, 1]));
    assert!(
        matches!(err, FileError::Invalid(EditError::TimeOutOfRange(_))),
        "{err}"
    );
    // A media duration is the catalog's: one out of range reads as unknown, so a project the
    // app saved with a damaged movie's duration still opens.
    let mut json: Value = serde_json::from_str(&sample().p.to_json().unwrap()).unwrap();
    json["media"][0]["duration"] = json!([-(1_i64 << 40), 1]);
    let loaded = Project::from_json(&json.to_string()).unwrap();
    assert_eq!(loaded.media()[0].duration, None);

    // Frame times at this rate overflow after a few frames.
    let err = refused(|j| j["sequences"][0]["frame_rate"] = json!([1, 1_i64 << 40]));
    assert!(
        matches!(err, FileError::Invalid(EditError::InvalidFrameRate(_))),
        "{err}"
    );
    let err = refused(|j| j["sequences"][0]["audio_sample_rate"] = json!(0));
    assert!(
        matches!(err, FileError::Invalid(EditError::InvalidSampleRate(0))),
        "{err}"
    );

    // IDs so large that new ones would run out (or wrap around and collide).
    let err = refused(|j| clip0(j)["id"] = json!(u64::MAX));
    assert!(
        matches!(err, FileError::Invalid(EditError::IdOutOfRange(u64::MAX))),
        "{err}"
    );
    let err = refused(|j| j["ids"] = json!({ "next": u64::MAX }));
    assert!(
        matches!(err, FileError::Invalid(EditError::IdOutOfRange(_))),
        "{err}"
    );
    let err = refused(|j| {
        // Both members, or loading clears the link as having a single member.
        clip0(j)["link"] = json!(1_u64 << 60);
        j["sequences"][0]["tracks"][2]["clips"][0]["link"] = json!(1_u64 << 60);
    });
    assert!(
        matches!(err, FileError::Invalid(EditError::IdOutOfRange(_))),
        "{err}"
    );

    let err = refused(|j| clip0(j)["operations"][1]["id"] = json!(1));
    assert!(
        matches!(
            err,
            FileError::Invalid(EditError::DuplicateOperation { id: 1, .. })
        ),
        "{err}"
    );
}

#[test]
fn single_member_links_are_cleared_on_load() {
    let mut json: Value = serde_json::from_str(&sample().p.to_json().unwrap()).unwrap();
    // The picture's sound is gone; its link group has one member left.
    let audio = &mut json["sequences"][0]["tracks"][2]["clips"][0];
    let picture_link = audio["link"].clone();
    audio.as_object_mut().unwrap().remove("link");
    let loaded = Project::from_json(&json.to_string()).unwrap();
    let picture = &loaded.sequence(0).unwrap().tracks().next().unwrap().clips()[0];
    assert!(picture_link.is_u64());
    assert_eq!(picture.link, None);
}

#[test]
fn concurrent_saves_never_mix_their_files() {
    let dir = TempDir::new("concurrent");
    let path = dir.0.join("film.framecut");
    let fx = sample();
    let project = &fx.p;
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..10 {
                    // A save that finds the file replaced by another while it writes, or that
                    // Windows refuses a rename, fails cleanly. None may corrupt the file.
                    match project.save(&path) {
                        Ok(()) | Err(FileError::Io { .. } | FileError::ChangedOnDisk { .. }) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
            });
        }
    });
    let loaded = Project::load(&path).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
    assert_eq!(
        Project::load(Project::backup_path(&path))
            .unwrap()
            .sequences(),
        fx.p.sequences()
    );
    assert_eq!(dir.files(), ["film.framecut", "film.framecut.bak"]);
}
