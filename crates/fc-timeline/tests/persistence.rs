//! Safe saves, bounded loading, project identity and the revision counter.

mod common;

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use common::{Fx, secs, t};
use fc_core::{FrameRate, Rational, Rounding, Time, TimeBase};
use fc_timeline::{
    DiskVersion, Edit, EditError, Expect, FileError, LoadLimits, MAX_SAMPLE_RATE, MAX_TIME,
    NewClip, NotProject, Operation, PortableFs, Project, ProjectId, SaveFs, SaveOptions, Saved,
};
use serde_json::{Value, json};

/// A fresh directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir =
            std::env::temp_dir().join(format!("fc-timeline-persist-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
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

fn sample() -> Fx {
    let mut fx = Fx::new(FrameRate::new(24000, 1001));
    fx.append_av(10, 4);
    fx.append_av(30, 4);
    fx
}

fn edited(fx: &mut Fx) {
    let clip = fx.shot(40, 1);
    let v2 = fx.v2;
    fx.append_on(v2, clip);
}

/// The first bytes of an iPhone movie (an `ftyp` box), then a megabyte of picture data.
fn movie_bytes() -> Vec<u8> {
    let mut bytes = b"\0\0\0\x14ftypqt  \0\0\0\0qt  \0\0\0\x08wide".to_vec();
    bytes.extend((0..1_000_000_u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8));
    bytes
}

const LUT: &str =
    "TITLE \"Teal\"\nLUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";

#[test]
fn only_framecut_names_are_written() {
    let dir = TempDir::new("names");
    let fx = sample();
    for name in ["A001.mov", "Teal.cube", "film", "film.framecut.mov"] {
        let err = fx.p.save(dir.path(name)).unwrap_err();
        assert!(
            matches!(err, FileError::NotProjectPath { .. }),
            "{name}: {err}"
        );
    }
    assert!(dir.files().is_empty());
    fx.p.save(dir.path("Film.FRAMECUT")).unwrap();
    assert_eq!(dir.files(), ["Film.FRAMECUT"]);
}

#[test]
fn saves_never_replace_what_is_not_a_project() {
    let dir = TempDir::new("foreign");
    let fx = sample();
    let movie = movie_bytes();
    let cases: [(&str, &[u8], NotProject); 6] = [
        ("movie.framecut", &movie, NotProject::Binary),
        ("lut.framecut", LUT.as_bytes(), NotProject::Text),
        (
            "settings.framecut",
            br#"{"theme":"dark"}"#,
            NotProject::NoVersion,
        ),
        // Another program's JSON that uses the same key for something else.
        (
            "other.framecut",
            br#"{"format_version": "2.1", "layers": []}"#,
            NotProject::NoVersion,
        ),
        ("broken.framecut", b"{ not json at all", NotProject::Text),
        ("utf16.framecut", b"\xFF\xFE{\0}\0", NotProject::Text),
    ];
    for (name, bytes, reason) in cases {
        let path = dir.path(name);
        fs::write(&path, bytes).unwrap();
        for expect in [
            Expect::AnyProject,
            Expect::New,
            Expect::Unchanged(DiskVersion::of(bytes)),
        ] {
            let err = fx.p.save_with(&path, SaveOptions::new(expect)).unwrap_err();
            assert!(
                matches!(&err, FileError::WouldReplace { path: p, reason: r } if *p == path && *r == reason),
                "{name} {expect:?}: {err}"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes, "{name} untouched");
        }
    }
    fs::create_dir(dir.path("folder.framecut")).unwrap();
    let err = fx.p.save(dir.path("folder.framecut")).unwrap_err();
    assert!(
        matches!(
            err,
            FileError::WouldReplace {
                reason: NotProject::Folder,
                ..
            }
        ),
        "{err}"
    );
    // Nothing else appeared: no temporary files, no backups.
    assert_eq!(
        dir.files(),
        [
            "broken.framecut",
            "folder.framecut",
            "lut.framecut",
            "movie.framecut",
            "other.framecut",
            "settings.framecut",
            "utf16.framecut"
        ]
    );
}

#[test]
fn empty_files_and_damaged_projects_may_be_replaced() {
    let dir = TempDir::new("empty");
    let fx = sample();
    let empty = dir.path("new.framecut");
    fs::write(&empty, b"").unwrap();
    let saved =
        fx.p.save_with(&empty, SaveOptions::new(Expect::New))
            .unwrap();
    assert_eq!(saved.backup, None, "nothing worth keeping");
    assert_eq!(Project::load(&empty).unwrap().sequences(), fx.p.sequences());

    // A project cut off mid-file is still a project: a good version may replace it.
    let json = fx.p.to_json().unwrap();
    let cut = dir.path("cut.framecut");
    fs::write(&cut, &json[..json.len() / 2]).unwrap();
    assert!(matches!(Project::load(&cut), Err(FileError::Json(_))));
    let saved = fx.p.save(&cut);
    assert!(saved.is_ok(), "{saved:?}");
    assert_eq!(
        fs::read_to_string(Project::backup_path(&cut)).unwrap(),
        json[..json.len() / 2],
        "the damaged version is kept"
    );

    // Damage that leaves bytes that are not UTF-8 (cut inside a character, a changed byte)
    // doesn't make a project binary data that no save may replace.
    let mut named = fx.p.clone();
    named.set_id(ProjectId::new());
    let named_json = named
        .to_json()
        .unwrap()
        .replace("\"Main\"", "\"Caf\u{e9}\"");
    let at = named_json.find("Caf\u{e9}").unwrap() + 4;
    for (name, bytes) in [
        ("cut-in-char.framecut", named_json.as_bytes()[..at].to_vec()),
        ("bad-byte.framecut", {
            let mut b = named_json.as_bytes().to_vec();
            b[at] = 0xFF;
            b
        }),
    ] {
        let path = dir.path(name);
        fs::write(&path, &bytes).unwrap();
        let saved = fx.p.save(&path);
        assert!(saved.is_ok(), "{name}: {saved:?}");
        assert_eq!(Project::load(&path).unwrap().sequences(), fx.p.sequences());
    }
}

/// A damaged version never replaces an existing backup, which may be the last good copy:
/// after the project file was cut off, saving anything over it (even another project the
/// user chose to put there) keeps the good backup.
#[test]
fn a_damaged_version_never_replaces_a_good_backup() {
    let dir = TempDir::new("damaged-over-backup");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    fx.p.save(&path).unwrap();
    edited(&mut fx);
    fx.p.save(&path).unwrap();
    let backup = Project::backup_path(&path);
    let good = fs::read(&backup).unwrap();
    // The project file is cut off by something else (a sync conflict, a failing disk).
    let current = fs::read(&path).unwrap();
    let cut = &current[..current.len() / 2];
    fs::write(&path, cut).unwrap();
    let other = sample();
    let saved = other
        .p
        .save_with(&path, SaveOptions::new(Expect::AnyProject));
    let saved = saved.unwrap();
    assert_eq!(saved.backup, None, "the damaged version was not kept");
    assert_eq!(fs::read(&backup).unwrap(), good, "the good backup is kept");
    assert!(Project::load(&backup).is_ok());
    assert_eq!(Project::load(&path).unwrap().id(), other.p.id());
    assert_eq!(dir.files(), ["film.framecut", "film.framecut.bak"]);
    // A complete version replaces the backup as usual.
    let replaced = fs::read(&path).unwrap();
    let saved = fx.p.save_with(&path, SaveOptions::new(Expect::AnyProject));
    assert_eq!(saved.unwrap().backup, Some(backup.clone()));
    assert_eq!(fs::read(&backup).unwrap(), replaced);
}

#[test]
fn a_backup_that_is_not_a_project_is_never_replaced() {
    let dir = TempDir::new("foreign-backup");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    fx.p.save(&path).unwrap();
    let first = fs::read(&path).unwrap();
    let backup = Project::backup_path(&path);
    fs::write(&backup, movie_bytes()).unwrap();
    edited(&mut fx);
    let err = fx.p.save(&path).unwrap_err();
    assert!(
        matches!(&err, FileError::WouldReplace { path: p, reason: NotProject::Binary } if *p == backup),
        "{err}"
    );
    assert_eq!(fs::read(&path).unwrap(), first, "the project is unchanged");
    assert_eq!(fs::read(&backup).unwrap(), movie_bytes());
    assert_eq!(dir.files(), ["film.framecut", "film.framecut.bak"]);
    // Without a backup, the save goes through and leaves that file alone.
    fx.p.save_with(&path, SaveOptions::new(Expect::AnyProject).without_backup())
        .unwrap();
    assert_eq!(Project::load(&path).unwrap().sequences(), fx.p.sequences());
    assert_eq!(fs::read(&backup).unwrap(), movie_bytes());
}

#[test]
fn backups_keep_the_version_each_save_replaced() {
    let dir = TempDir::new("backups");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    let first =
        fx.p.save_with(&path, SaveOptions::new(Expect::New))
            .unwrap();
    assert_eq!(first.backup, None);
    let v1 = fs::read(&path).unwrap();
    assert_eq!(first.on_disk, DiskVersion::of(&v1));
    edited(&mut fx);
    let second =
        fx.p.save_with(&path, SaveOptions::new(Expect::Unchanged(first.on_disk)))
            .unwrap();
    assert_eq!(second.backup, Some(Project::backup_path(&path)));
    assert_eq!(fs::read(Project::backup_path(&path)).unwrap(), v1);
    let v2 = fs::read(&path).unwrap();
    edited(&mut fx);
    fx.p.save_with(&path, SaveOptions::new(Expect::Unchanged(second.on_disk)))
        .unwrap();
    assert_eq!(fs::read(Project::backup_path(&path)).unwrap(), v2);
    assert_eq!(dir.files(), ["film.framecut", "film.framecut.bak"]);
}

#[test]
fn saving_to_a_new_name_never_replaces_a_project() {
    let dir = TempDir::new("new-name");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    fx.p.save(&path).unwrap();
    let before = fs::read(&path).unwrap();
    edited(&mut fx);
    let err =
        fx.p.save_with(&path, SaveOptions::new(Expect::New))
            .unwrap_err();
    assert!(
        matches!(&err, FileError::Exists { path: p } if *p == path),
        "{err}"
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    // The user confirmed replacing it.
    fx.p.save_with(&path, SaveOptions::new(Expect::AnyProject))
        .unwrap();
    assert_eq!(Project::load(&path).unwrap().sequences(), fx.p.sequences());
    assert_eq!(fs::read(Project::backup_path(&path)).unwrap(), before);
}

#[test]
fn changes_made_by_others_are_never_overwritten_silently() {
    let dir = TempDir::new("changed");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    fx.p.save(&path).unwrap();
    let loaded = Project::load_file(&path, &LoadLimits::DEFAULT).unwrap();
    assert_eq!(loaded.on_disk, DiskVersion::of(&fs::read(&path).unwrap()));
    assert_eq!(loaded.project.id(), fx.p.id());

    // Another Framecut saves a different edit over it.
    let mut other = Project::load(&path).unwrap();
    other.apply(0, Edit::RemoveTrack { track: fx.a2 }).unwrap();
    other.save(&path).unwrap();
    let theirs = fs::read(&path).unwrap();

    edited(&mut fx);
    let expect = Expect::Unchanged(loaded.on_disk);
    let err = fx.p.save_with(&path, SaveOptions::new(expect)).unwrap_err();
    assert!(
        matches!(&err, FileError::ChangedOnDisk { path: p, gone: false } if *p == path),
        "{err}"
    );
    assert_eq!(fs::read(&path).unwrap(), theirs, "their version stays");

    // Moved away or deleted.
    fs::rename(&path, dir.path("moved.framecut")).unwrap();
    let err = fx.p.save_with(&path, SaveOptions::new(expect)).unwrap_err();
    assert!(
        matches!(err, FileError::ChangedOnDisk { gone: true, .. }),
        "{err}"
    );
    assert!(!path.exists());

    // The user chose to save anyway.
    let saved =
        fx.p.save_with(&path, SaveOptions::new(Expect::AnyProject))
            .unwrap();
    assert_eq!(saved.on_disk, DiskVersion::of(&fs::read(&path).unwrap()));
    assert_eq!(Project::load(&path).unwrap().sequences(), fx.p.sequences());
    // And keeps saving with what it wrote.
    edited(&mut fx);
    fx.p.save_with(&path, SaveOptions::new(Expect::Unchanged(saved.on_disk)))
        .unwrap();
}

#[test]
fn other_files_beside_the_project_are_left_alone() {
    let dir = TempDir::new("neighbors");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    fx.p.save(&path).unwrap();
    // Names earlier builds used for temporary files, and a stranger's.
    let neighbors = [
        ("film.framecut.tmp", "a"),
        ("film.framecut.1234-0.tmp", "b"),
        ("film.framecut.bak.1234-1.tmp", "c"),
        ("film.framecut.0000000000000000.tmp", "d"),
    ];
    for (name, text) in neighbors {
        fs::write(dir.path(name), text).unwrap();
    }
    edited(&mut fx);
    fx.p.save(&path).unwrap();
    // A failing save cleans up after itself too.
    let err =
        fx.p.save_with(&path, SaveOptions::new(Expect::New))
            .unwrap_err();
    assert!(matches!(err, FileError::Exists { .. }));
    for (name, text) in neighbors {
        assert_eq!(fs::read_to_string(dir.path(name)).unwrap(), text, "{name}");
    }
    assert_eq!(dir.files().len(), neighbors.len() + 2);
}

/// A [`SaveFs`] that protects some paths and can fail renames, recording what it was asked.
struct TestFs {
    protected: Vec<PathBuf>,
    fail_rename: Option<io::ErrorKind>,
    renames: RefCell<Vec<(PathBuf, PathBuf)>>,
}

impl TestFs {
    fn new() -> TestFs {
        TestFs {
            protected: Vec::new(),
            fail_rename: None,
            renames: RefCell::new(Vec::new()),
        }
    }
}

impl SaveFs for TestFs {
    fn rename_no_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.renames
            .borrow_mut()
            .push((from.to_path_buf(), to.to_path_buf()));
        match self.fail_rename {
            Some(kind) => Err(kind.into()),
            None => PortableFs.rename_no_replace(from, to),
        }
    }

    fn is_protected(&self, path: &Path) -> bool {
        self.protected.iter().any(|p| p == path)
    }
}

#[test]
fn the_app_protects_its_sources_and_renames_new_files() {
    let dir = TempDir::new("app-fs");
    let path = dir.path("film.framecut");
    let fx = sample();

    let mut fs_ = TestFs::new();
    fs_.protected.push(path.clone());
    let err =
        fx.p.save_with(&path, SaveOptions::new(Expect::New).with_fs(&fs_))
            .unwrap_err();
    assert!(
        matches!(&err, FileError::Protected { path: p } if *p == path),
        "{err}"
    );
    fs_.protected = vec![Project::backup_path(&path)];
    let err =
        fx.p.save_with(&path, SaveOptions::new(Expect::New).with_fs(&fs_))
            .unwrap_err();
    assert!(matches!(err, FileError::Protected { .. }), "{err}");
    // Without a backup that name is never written, so it doesn't matter.
    fx.p.save_with(
        &path,
        SaveOptions::new(Expect::New).with_fs(&fs_).without_backup(),
    )
    .unwrap();
    assert!(path.is_file());

    // A new file goes into place through the app's no-replace rename.
    let fresh = dir.path("fresh.framecut");
    let fs_ = TestFs::new();
    fx.p.save_with(&fresh, SaveOptions::new(Expect::New).with_fs(&fs_))
        .unwrap();
    let renames = fs_.renames.borrow();
    assert_eq!(renames.len(), 1);
    assert_eq!(renames[0].1, fresh);
    assert!(!renames[0].0.exists(), "the temporary name is gone");
}

#[test]
fn failed_publishes_leave_nothing_behind() {
    let dir = TempDir::new("failures");
    let path = dir.path("film.framecut");
    let fx = sample();
    // A file appears at the last moment.
    let mut fs_ = TestFs::new();
    fs_.fail_rename = Some(io::ErrorKind::AlreadyExists);
    let err =
        fx.p.save_with(&path, SaveOptions::new(Expect::New).with_fs(&fs_))
            .unwrap_err();
    assert!(matches!(err, FileError::Exists { .. }), "{err}");
    let err =
        fx.p.save_with(&path, SaveOptions::new(Expect::AnyProject).with_fs(&fs_))
            .unwrap_err();
    assert!(
        matches!(err, FileError::ChangedOnDisk { gone: false, .. }),
        "{err}"
    );
    // The disk fills up, or permission is refused, as the file goes into place.
    for kind in [io::ErrorKind::StorageFull, io::ErrorKind::PermissionDenied] {
        fs_.fail_rename = Some(kind);
        let err =
            fx.p.save_with(&path, SaveOptions::new(Expect::New).with_fs(&fs_))
                .unwrap_err();
        assert!(
            matches!(&err, FileError::Io { source, .. } if source.kind() == kind),
            "{err}"
        );
    }
    assert!(dir.files().is_empty(), "{:?}", dir.files());
    // A folder that isn't there.
    let err =
        fx.p.save(dir.path("gone").join("film.framecut"))
            .unwrap_err();
    assert!(matches!(err, FileError::Io { .. }), "{err}");
    assert!(dir.files().is_empty());
}

#[test]
fn read_only_projects_are_never_replaced() {
    let dir = TempDir::new("read-only");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    fx.p.save(&path).unwrap();
    let before = fs::read(&path).unwrap();
    let set_read_only = |read_only| {
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(read_only);
        fs::set_permissions(&path, permissions).unwrap();
    };
    set_read_only(true);
    edited(&mut fx);
    let err = fx.p.save(&path).unwrap_err();
    assert!(
        matches!(&err, FileError::Io { source, .. } if source.kind() == io::ErrorKind::PermissionDenied),
        "{err}"
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(dir.files(), ["film.framecut"]);
    set_read_only(false);
    fx.p.save(&path).unwrap();
}

#[test]
fn projects_too_large_to_open_again_are_not_written() {
    let dir = TempDir::new("too-large");
    let mut fx = sample();
    let clip = fx.seq().track(fx.v1).unwrap().clips()[0].id;
    let operations = (0..1001)
        .map(|i| Operation::new(i, "vendor.effect", 1, json!({})))
        .collect();
    fx.edit(Edit::SetOperations { clip, operations });
    let err = fx.p.save(dir.path("film.framecut")).unwrap_err();
    assert!(
        matches!(
            err,
            FileError::TooComplex {
                what: "operations on a clip",
                limit: 1000
            }
        ),
        "{err}"
    );
    assert!(dir.files().is_empty());
}

// ---- Loading ----

#[test]
fn opening_a_movie_or_lut_fails_fast_and_clearly() {
    let dir = TempDir::new("open-foreign");
    let movie = dir.path("A001.mov");
    fs::write(&movie, movie_bytes()).unwrap();
    let err = Project::load(&movie).unwrap_err();
    assert!(
        matches!(err, FileError::NotAProject(NotProject::Binary)),
        "{err}"
    );
    assert!(err.to_string().contains("movie"), "{err}");
    let lut = dir.path("Teal.cube");
    fs::write(&lut, LUT).unwrap();
    assert!(matches!(
        Project::load(&lut),
        Err(FileError::NotAProject(NotProject::Text))
    ));
    let empty = dir.path("empty.framecut");
    fs::write(&empty, b"\n").unwrap();
    assert!(matches!(
        Project::load(&empty),
        Err(FileError::NotAProject(NotProject::Empty))
    ));
    assert!(matches!(
        Project::load(&dir.0),
        Err(FileError::NotAProject(NotProject::Folder))
    ));
    // A file larger than any project is refused before it is read.
    let huge = dir.path("huge.framecut");
    let file = fs::File::create(&huge).unwrap();
    file.set_len(LoadLimits::DEFAULT.max_bytes + 1).unwrap();
    drop(file);
    assert!(matches!(
        Project::load(&huge),
        Err(FileError::TooLarge { limit, .. }) if limit == LoadLimits::DEFAULT.max_bytes
    ));
    // Not even a project that starts right but is binary further on.
    let mut sneaky = br#"{"format_version":{"major":1,"minor":3},"x":""#.to_vec();
    sneaky.extend(movie_bytes());
    assert!(matches!(
        Project::from_json(&String::from_utf8_lossy(&sneaky)),
        Err(FileError::Json(_) | FileError::TooComplex { .. })
    ));
    let path = dir.path("sneaky.framecut");
    fs::write(&path, &sneaky).unwrap();
    assert!(matches!(
        Project::load(&path),
        Err(FileError::NotAProject(NotProject::Binary))
    ));
}

#[test]
fn a_byte_order_mark_is_accepted() {
    let fx = sample();
    let json = format!("\u{feff}{}", fx.p.to_json().unwrap());
    let loaded = Project::from_json(&json).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
}

/// Levels and grades come back bit for bit: a number read back one step off would change the
/// picture a little with each save.
#[test]
fn numbers_come_back_exactly() {
    let mut fx = sample();
    let clip = fx.seq().track(fx.v1).unwrap().clips()[0].id;
    // Numbers whose shortest decimal form a fast parser rounds the wrong way.
    let params = json!({ "lift": 107.42857142857143, "gain": [0.1, 1.0 / 3.0, 5e-324] });
    let operations = vec![Operation::new(1, "color.grade", 1, params)];
    fx.edit(Edit::SetOperations { clip, operations });
    let loaded = Project::from_json(&fx.p.to_json().unwrap()).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
}

#[test]
fn limits_bound_what_loading_accepts() {
    let mut fx = sample();
    let clip = fx.seq().track(fx.v1).unwrap().clips()[0].id;
    let operations = vec![Operation::new(
        1,
        "color.grade",
        1,
        json!({ "exposure": 0.5 }),
    )];
    fx.edit(Edit::SetOperations { clip, operations });
    let json = fx.p.to_json().unwrap();
    let size = json.len() as u64;
    let limited = |change: fn(&mut LoadLimits)| {
        let mut limits = LoadLimits::DEFAULT;
        change(&mut limits);
        Project::from_json_with(&json, &limits)
    };
    assert!(limited(|_| {}).is_ok());
    let err = Project::from_json_with(
        &json,
        &LoadLimits {
            max_bytes: size - 1,
            ..LoadLimits::DEFAULT
        },
    )
    .unwrap_err();
    assert!(matches!(err, FileError::TooLarge { .. }), "{err}");
    fn case(
        change: fn(&mut LoadLimits),
        what: &'static str,
    ) -> (fn(&mut LoadLimits), &'static str) {
        (change, what)
    }
    for (change, what) in [
        case(|l| l.max_values = 50, "JSON values"),
        case(|l| l.max_objects = 5, "JSON objects"),
        case(|l| l.max_depth = 5, "levels of nesting"),
        case(|l| l.max_media = 1, "media files"),
        case(|l| l.max_sequences = 0, "sequences"),
        case(|l| l.max_tracks = 3, "tracks in a sequence"),
        case(|l| l.max_clips = 3, "clips and transitions"),
        case(|l| l.max_operations = 0, "operations on a clip"),
    ] {
        let err = limited(change).unwrap_err();
        assert!(
            matches!(err, FileError::TooComplex { what: w, .. } if w == what),
            "{what}: {err}"
        );
    }
}

#[test]
fn deep_nesting_is_refused_without_overflowing_the_stack() {
    let mut text = String::from(r#"{"format_version":{"major":1,"minor":3},"x":"#);
    text.push_str(&"[".repeat(100_000));
    text.push_str(&"]".repeat(100_000));
    text.push('}');
    assert!(matches!(
        Project::from_json(&text),
        Err(FileError::TooComplex {
            what: "levels of nesting",
            ..
        })
    ));
}

/// Every prefix of a saved project, and every single-byte change of a small one, either loads
/// or fails with an error; none panics.
#[test]
fn truncated_and_damaged_files_never_panic() {
    let fx = sample();
    let json = fx.p.to_json().unwrap();
    let bytes = json.as_bytes();
    let mut loaded = 0;
    for end in 0..bytes.len() {
        let text = String::from_utf8_lossy(&bytes[..end]);
        let result = std::panic::catch_unwind(|| Project::from_json(&text));
        match result {
            Ok(Ok(_)) => loaded += 1,
            Ok(Err(_)) => {}
            Err(_) => panic!("panicked on the first {end} bytes"),
        }
    }
    assert_eq!(loaded, 0, "no prefix is a whole project");
    let replacements = [b'0', b'9', b'-', b'"', b'{', b']', b',', b'\\', 0xFF, b' '];
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for _ in 0..3000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let mut damaged = bytes.to_vec();
        let at = (state % bytes.len() as u64) as usize;
        damaged[at] = replacements[(state >> 32) as usize % replacements.len()];
        let text = String::from_utf8_lossy(&damaged).into_owned();
        let outcome = std::panic::catch_unwind(|| {
            if let Ok(project) = Project::from_json(&text) {
                // What loads saves and loads again.
                let again = Project::from_json(&project.to_json().unwrap()).unwrap();
                assert_eq!(again.sequences(), project.sequences());
            }
        });
        assert!(outcome.is_ok(), "panicked on {text}");
    }
}

/// Times at the limit load, and every frame, sample and tick number computed from them fits;
/// one beyond is refused, on load and by edits.
#[test]
fn times_stay_within_conversion_range() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let v1 = fx.v1;
    let long = fx.p.add_media("long.mov");
    fx.p.media_mut(long).unwrap().duration = Some(MAX_TIME);
    let clip = NewClip::new(long, Time::ZERO, MAX_TIME - secs(10));
    let id = fx
        .edit(Edit::Append {
            tracks: vec![v1],
            clip,
        })
        .clips[0];
    // Up to the limit and no further.
    fx.edit(Edit::Move {
        clip: id,
        to: secs(10),
        track: None,
        with_linked: false,
    });
    let beyond = Edit::Move {
        clip: id,
        to: t(21, 2),
        track: None,
        with_linked: false,
    };
    assert!(matches!(
        fx.apply(beyond),
        Err(EditError::TimeOutOfRange(_))
    ));
    let json = fx.p.to_json().unwrap();
    let loaded = Project::from_json(&json).unwrap();
    let seq = loaded.sequence(0).unwrap();
    assert_eq!(seq.duration(), MAX_TIME);

    // The extremes of what a sequence may hold.
    let mut value: Value = serde_json::from_str(&json).unwrap();
    value["sequences"][0]["audio_sample_rate"] = json!(MAX_SAMPLE_RATE);
    let rates = [
        [i64::from(i32::MAX), 1],
        [i64::from(i32::MAX), i64::from(i32::MAX) - 1],
        [1, i64::from(i32::MAX)],
        [30000, 1001],
    ];
    for rate in rates {
        value["sequences"][0]["frame_rate"] = json!(rate);
        let loaded = Project::from_json(&value.to_string()).unwrap();
        let seq = loaded.sequence(0).unwrap();
        let rate = seq.frame_rate();
        for time in [
            seq.duration(),
            -MAX_TIME,
            MAX_TIME,
            t(1, i64::from(i32::MAX)),
        ] {
            for rounding in [Rounding::Down, Rounding::Up, Rounding::Nearest] {
                let frame = rate.frame_at(time, rounding);
                assert!(frame.unsigned_abs() <= 1 << 57, "{frame}");
                let samples = time.to_ticks(
                    TimeBase::new(1, i64::from(seq.audio_sample_rate())),
                    rounding,
                );
                assert!(samples.unsigned_abs() < 1 << 46, "{samples}");
                let ticks = time.to_ticks(TimeBase::new(1, i64::from(i32::MAX)), rounding);
                assert!(ticks.unsigned_abs() <= 1 << 57, "{ticks}");
            }
        }
    }
    value["sequences"][0]["audio_sample_rate"] = json!(MAX_SAMPLE_RATE + 1);
    assert!(matches!(
        Project::from_json(&value.to_string()),
        Err(FileError::Invalid(EditError::InvalidSampleRate(_)))
    ));

    // Beyond the limit in a file: start, length, source and media duration.
    let over = json!([(1_i64 << 26) + 1, 1]);
    fn first_clip(v: &mut Value) -> &mut Value {
        &mut v["sequences"][0]["tracks"][0]["clips"][0]
    }
    for field in ["timeline_start", "duration", "source_in"] {
        let mut v: Value = serde_json::from_str(&json).unwrap();
        first_clip(&mut v)[field] = over.clone();
        let err = Project::from_json(&v.to_string()).unwrap_err();
        assert!(
            matches!(err, FileError::Invalid(EditError::TimeOutOfRange(_))),
            "{field}: {err}"
        );
    }
    // A media duration is the catalog's: one beyond the limit (a damaged movie's, set through
    // `media_mut`) is saved, and must not make the project impossible to open again.
    let mut v: Value = serde_json::from_str(&json).unwrap();
    v["media"][2]["duration"] = over.clone();
    let loaded = Project::from_json(&v.to_string()).unwrap();
    assert_eq!(
        loaded.media_ref(long).unwrap().duration,
        None,
        "read as unknown"
    );
    let mut fx = sample();
    let shot = fx.shot;
    fx.p.media_mut(shot).unwrap().duration = Some(Time::from_secs_int(1 << 40));
    let loaded = Project::from_json(&fx.p.to_json().unwrap()).unwrap();
    assert_eq!(loaded.media_ref(shot).unwrap().duration, None);
    assert_eq!(loaded.sequences(), fx.p.sequences());
    // A huge speed is refused before its source range is computed.
    let mut v: Value = serde_json::from_str(&json).unwrap();
    first_clip(&mut v)["speed"] = json!([1_i64 << 40, 1]);
    assert!(matches!(
        Project::from_json(&v.to_string()),
        Err(FileError::Invalid(EditError::InvalidSpeed(_)))
    ));
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (picture, _) = fx.append_av(0, 4);
    assert!(matches!(
        fx.apply(Edit::SetSpeed {
            clip: picture,
            speed: Rational::new(1, 1 << 40),
            ripple: false,
            with_linked: false,
        }),
        Err(EditError::InvalidSpeed(_) | EditError::TimeOutOfRange(_))
    ));
}

// ---- Old files ----

/// A 1.2 file (track names, no identity) loads, gets a derived identity that is the same
/// every time the file is read, and saves as 1.3 with it.
#[test]
fn version_1_2_files_load_and_gain_an_identity() {
    let old = json!({
        "format_version": { "major": 1, "minor": 2 },
        "ids": { "next": 20 },
        "media": [{ "id": 1, "path": "shots/A001.mov", "proxy": null, "duration": [60, 1], "metadata": null }],
        "sequences": [{
            "name": "Main",
            "frame_rate": [24, 1],
            "audio_sample_rate": 48000,
            "tracks": [
                {
                    "id": 2, "kind": "video", "name": "Picture", "muted": false, "solo": false, "locked": false,
                    "clips": [{ "id": 10, "media": 1, "timeline_start": [0, 1], "duration": [4, 1], "source_in": [10, 1], "speed": [1, 1], "link": 12 }]
                },
                {
                    "id": 3, "kind": "audio", "muted": false, "solo": false, "locked": false,
                    "clips": [{ "id": 11, "media": 1, "timeline_start": [0, 1], "duration": [4, 1], "source_in": [10, 1], "speed": [1, 1], "link": 12 }]
                }
            ]
        }]
    });
    let text = old.to_string();
    let loaded = Project::from_json(&text).unwrap();
    assert_eq!(
        loaded.id(),
        Project::from_json(&text).unwrap().id(),
        "stable"
    );
    assert_ne!(
        loaded.id(),
        Project::from_json(&old.to_string().replace("Picture", "Pictures"))
            .unwrap()
            .id(),
        "another file, another identity"
    );
    let track = loaded.sequence(0).unwrap().tracks().next().unwrap();
    assert_eq!(track.name(), Some("Picture"));
    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    let mut expected = old;
    expected["format_version"]["minor"] = json!(3);
    expected["project_id"] = json!(loaded.id().to_string());
    assert_eq!(saved, expected);
    // Saved with it, the identity no longer depends on the contents.
    let reloaded = Project::from_json(&saved.to_string()).unwrap();
    assert_eq!(reloaded.id(), loaded.id());
}

#[test]
fn damaged_identities_are_replaced_not_refused() {
    let fx = sample();
    let mut json: Value = serde_json::from_str(&fx.p.to_json().unwrap()).unwrap();
    for bad in [
        json!("not-a-uuid"),
        json!(42),
        json!(null),
        json!("00000000-0000-0000-0000-000000000000"),
    ] {
        json["project_id"] = bad.clone();
        let loaded = Project::from_json(&json.to_string()).unwrap();
        assert_ne!(loaded.id(), fx.p.id(), "{bad}");
        assert!(loaded.to_json().unwrap().contains(&loaded.id().to_string()));
    }
}

// ---- Identity and revision ----

#[test]
fn save_as_gives_the_copy_an_identity_of_its_own() {
    let dir = TempDir::new("save-as");
    let original = dir.path("Trip.framecut");
    let copy_path = dir.path("Trip copy.framecut");
    let mut fx = sample();
    fx.p.save(&original).unwrap();
    let first = fx.p.id();
    assert_ne!(first, Project::new().id(), "new projects differ");

    // Save As: write a copy with a new identity; once written, the open project is that one.
    let mut copy = fx.p.clone();
    let id = ProjectId::new();
    copy.set_id(id);
    let revision = fx.p.revision();
    let saved: Saved = copy
        .save_with(&copy_path, SaveOptions::new(Expect::New))
        .unwrap();
    fx.p.set_id(id);
    assert_eq!(fx.p.revision(), revision, "a new identity is not an edit");
    assert_eq!(Project::load(&copy_path).unwrap().id(), id);
    assert_eq!(Project::load(&original).unwrap().id(), first);
    assert_eq!(
        saved.on_disk,
        DiskVersion::of(&fs::read(&copy_path).unwrap())
    );
    assert_eq!(id.to_string().parse::<ProjectId>(), Ok(id));
}

#[test]
fn the_revision_counts_every_change_and_nothing_else() {
    let mut p = Project::new();
    assert_eq!(p.revision(), 0);
    let media = p.add_media("a.mov");
    assert_eq!(p.revision(), 1);
    p.media_mut(media).unwrap().duration = Some(secs(60));
    assert_eq!(p.revision(), 2);
    assert!(p.media_mut(fc_core::MediaId(999)).is_none());
    assert_eq!(p.revision(), 2, "nothing to change");
    p.add_sequence("Main", FrameRate::FPS_24);
    assert_eq!(p.revision(), 3);
    let track = p
        .apply(
            0,
            Edit::AddTrack {
                kind: fc_timeline::TrackKind::Video,
                index: None,
            },
        )
        .unwrap()
        .track
        .unwrap();
    assert_eq!(p.revision(), 4);
    let clip = NewClip::new(media, secs(0), secs(4));
    p.apply(
        0,
        Edit::Append {
            tracks: vec![track],
            clip,
        },
    )
    .unwrap();
    assert_eq!(p.revision(), 5);
    // Refused, unchanged or previewed: no change.
    let refused = Edit::Append {
        tracks: vec![track],
        clip: NewClip::new(media, secs(-1), secs(4)),
    };
    assert!(p.apply(0, refused).is_err());
    let flags = p.sequence(0).unwrap().track(track).unwrap().flags();
    p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
    let clip = NewClip::new(media, secs(10), secs(1));
    p.preview(
        0,
        &Edit::Append {
            tracks: vec![track],
            clip,
        },
    )
    .unwrap();
    p.set_undo_limit(10);
    p.set_id(ProjectId::new());
    let _ = p.to_json().unwrap();
    assert_eq!(p.revision(), 5);
    // Undo and redo change what is saved.
    assert!(p.undo());
    assert_eq!(p.revision(), 6);
    assert!(p.redo());
    assert_eq!(p.revision(), 7);
    assert!(!p.redo());
    assert_eq!(p.revision(), 7);
    // Clones keep it; loading starts over.
    assert_eq!(p.clone().revision(), 7);
    assert_eq!(
        Project::from_json(&p.to_json().unwrap())
            .unwrap()
            .revision(),
        0
    );
}

#[test]
fn edits_made_during_a_save_are_told_apart() {
    let dir = TempDir::new("during");
    let path = dir.path("film.framecut");
    let mut fx = sample();
    // The app copies the project and notes its identity and revision...
    let snapshot = fx.p.clone();
    let (id, revision) = (fx.p.id(), fx.p.revision());
    // ...the user edits while the copy is written...
    edited(&mut fx);
    snapshot.save(&path).unwrap();
    // ...so the save holds an older state: the project stays unsaved.
    assert_eq!(fx.p.id(), id);
    assert_ne!(fx.p.revision(), revision);
}

/// A sequence whose frame rate a saved project couldn't hold is refused when it is made, so a
/// project never becomes impossible to open again.
#[test]
fn sequences_take_only_frame_rates_a_project_can_hold() {
    let max = i64::from(i32::MAX);
    let mut p = Project::new();
    for (num, den) in [(max + 1, 1), (1, max + 1), ((1 << 40) + 1, 3), (max * 4, 2)] {
        let rate = FrameRate::new(num, den);
        assert_eq!(
            p.try_add_sequence("Too fine", rate),
            Err(EditError::InvalidFrameRate(rate)),
            "{num}/{den}"
        );
        assert!(p.sequences().is_empty());
        assert_eq!(p.revision(), 0, "a refused sequence changes nothing");
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Project::new().add_sequence("Too fine", rate)
        }));
        assert!(panic.is_err(), "{num}/{den}");
    }
    // The limits themselves, and a rate that reduces into them, are fine and load again.
    let rates = [
        (max, 1),
        (1, max),
        (max, max - 1),
        (max * 2, 2),
        (30000, 1001),
    ];
    for (i, (num, den)) in rates.into_iter().enumerate() {
        let rate = FrameRate::new(num, den);
        assert_eq!(p.try_add_sequence(format!("S{i}"), rate), Ok(i));
        p.apply(
            i,
            Edit::AddTrack {
                kind: fc_timeline::TrackKind::Video,
                index: None,
            },
        )
        .unwrap();
    }
    let loaded = Project::from_json(&p.to_json().unwrap()).unwrap();
    assert_eq!(loaded.sequences(), p.sequences());
}
