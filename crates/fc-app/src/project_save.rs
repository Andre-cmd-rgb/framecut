//! What a project save may replace, what to ask and what to say when a save or an open can't
//! go ahead, and the platform's part of a save ([`PlatformFs`]).
//!
//! `fc-timeline` never replaces anything but a version of the same project, and only the
//! version the app expects ([`Expect`]): a plain Save expects the file as Framecut last read
//! or wrote it, a Save As to a name the user confirmed in the save dialog may replace any
//! project there, and a name Framecut completed with `.framecut` may replace nothing without
//! asking. Everything here is plain logic, tested without a window; `project_commands.rs`
//! runs it.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use fc_platform::FileId;
use fc_timeline::{DiskVersion, Expect, FileError, NotProject, PROJECT_EXTENSION, Project, SaveFs};

use crate::project_file::Snapshot;

/// How a save chose the file it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveTo {
    /// Save: the file the project was opened from or last saved to.
    Same,
    /// Save As to the exact name the save dialog returned. The dialog asked before letting
    /// the user pick an existing file.
    Confirmed,
    /// Save As to a name Framecut completed with `.framecut`: nobody confirmed replacing a
    /// file there.
    Completed,
    /// The user answered a question about this file with Replace (or Save).
    Replace,
}

/// The file a Save As writes for the name the save dialog returned: that name if it ends in
/// `.framecut` (in any case), else the name with `.framecut` appended (`Trip.mov` becomes
/// `Trip.mov.framecut`, never `Trip.framecut`, which the user didn't pick either).
pub fn save_as_target(chosen: PathBuf) -> (PathBuf, SaveTo) {
    let is_project = chosen
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(PROJECT_EXTENSION));
    if is_project {
        return (chosen, SaveTo::Confirmed);
    }
    let mut name: OsString = chosen.file_name().unwrap_or_default().to_os_string();
    if name.is_empty() {
        name.push("Untitled");
    }
    name.push(".");
    name.push(PROJECT_EXTENSION);
    (chosen.with_file_name(name), SaveTo::Completed)
}

/// What a save may find at its file. A plain Save expects the version Framecut last read or
/// wrote (`on_disk`); without one (a project restored from an older autosave) it expects
/// nothing there, so a project found there is asked about.
pub fn expect_for(to: SaveTo, on_disk: Option<DiskVersion>) -> Expect {
    match to {
        SaveTo::Same => on_disk.map_or(Expect::New, Expect::Unchanged),
        SaveTo::Confirmed | SaveTo::Replace => Expect::AnyProject,
        SaveTo::Completed => Expect::New,
    }
}

/// The paths a save of `project` must never write, whatever name they go by: every original
/// and proxy it names, every LUT a grade uses, and `more` (proxies the catalog paired).
pub fn protected_paths(project: &Project, more: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for m in project.media() {
        paths.push(m.path.clone());
        paths.extend(m.proxy.clone());
    }
    for seq in project.sequences() {
        for track in seq.tracks() {
            for clip in track.clips() {
                if crate::grade::is_graded(clip)
                    && let Some(lut) = crate::grade::clip_grade(clip).lut
                {
                    paths.push(lut);
                }
            }
        }
    }
    paths.extend(more);
    paths.sort();
    paths.dedup();
    paths
}

/// The platform's file operations for project saves: renames that never replace, from
/// `fc-platform`, and the project's source files, which a save refuses by file identity, so
/// no spelling of a movie's path (case, short names, links, another drive letter) can be
/// written over.
#[derive(Debug, Default)]
pub struct PlatformFs {
    protected: HashSet<FileId>,
}

impl PlatformFs {
    /// Protects the files at `paths` that exist now. Reads each file's identity: run it off
    /// the UI thread. A path that can't be identified (missing, offline, a file system without
    /// file numbers) is not protected by identity; the save still refuses anything that is
    /// not a project by its contents.
    pub fn protecting(paths: impl IntoIterator<Item = PathBuf>) -> PlatformFs {
        PlatformFs {
            protected: paths
                .into_iter()
                .filter_map(|p| FileId::of_path(&p).ok())
                .collect(),
        }
    }
}

impl SaveFs for PlatformFs {
    fn rename_no_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        fc_platform::rename_no_replace(from, to)
    }

    fn is_protected(&self, path: &Path) -> bool {
        !self.protected.is_empty()
            && FileId::of_path(path).is_ok_and(|id| self.protected.contains(&id))
    }
}

/// What happens to the step the unsaved-changes question asked for (quit, open or restore
/// another project) once its save is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterSave {
    /// The file holds the project as it is: go ahead.
    Continue,
    /// The project changed while the file was written: ask again, so the change is not lost.
    AskAgain,
    /// Another project is open by now: the step was about one that is gone.
    Drop,
}

/// Whether the step after a save goes ahead: only if the open project is still the one saved
/// (`asked`: its [`ProjectFile`](crate::project_file::ProjectFile) id and what the save
/// wrote), at the same revision, and clean. `now` is the open project's file id and snapshot.
pub fn after_save(asked: (u64, Snapshot), now: (u64, Snapshot), dirty: bool) -> AfterSave {
    if asked.0 != now.0 || asked.1.id != now.1.id {
        AfterSave::Drop
    } else if asked.1.revision == now.1.revision && !dirty {
        AfterSave::Continue
    } else {
        AfterSave::AskAgain
    }
}

/// What to tell the user when a save or an open can't go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub title: String,
    pub detail: String,
    /// The button that saves again over the file ([`SaveTo::Replace`]), when the save may
    /// go ahead once the user agrees. `None`: say why and never retry.
    pub retry: Option<&'static str>,
}

impl Problem {
    fn refused(title: String, detail: String) -> Problem {
        Problem {
            title,
            detail,
            retry: None,
        }
    }
}

/// `“Trip.framecut”`: a file's name as messages quote it.
fn quoted(path: &Path) -> String {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    format!("\u{201c}{name}\u{201d}")
}

/// `it holds binary data, such as a movie or a picture` as a sentence.
fn sentence(reason: impl std::fmt::Display) -> String {
    let text = reason.to_string();
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1024 * 1024)
}

/// What to say, and whether to ask, when saving to `target` failed with `e`. `to` is how the
/// save chose `target`.
pub fn save_problem(e: &FileError, target: &Path, to: SaveTo) -> Problem {
    let file = quoted(target);
    let backup = Project::backup_path(target);
    let not_saved = format!("Framecut didn't save {file}.");
    match e {
        FileError::Exists { path } if path == target => {
            let title = if to == SaveTo::Same {
                // A plain Save that doesn't know the version on disk (restored from an
                // autosave written by an older Framecut).
                format!(
                    "Framecut can't tell whether {file} changed since this project was \
                     autosaved. Replace it with this version?"
                )
            } else {
                format!("{file} already exists. Replace it?")
            };
            Problem {
                title,
                detail: format!("The version there is kept as {}.", quoted(&backup)),
                retry: Some("Replace"),
            }
        }
        FileError::ChangedOnDisk { path, gone } if path == target => {
            if *gone {
                Problem {
                    title: format!(
                        "{file} was moved or deleted since Framecut opened or saved it."
                    ),
                    detail: "Save the project there again?".to_string(),
                    retry: Some("Save"),
                }
            } else {
                Problem {
                    title: format!(
                        "{file} changed on disk since Framecut opened or saved it. Replace it \
                         with this version?"
                    ),
                    detail: format!(
                        "Another program or another Framecut window may have saved it. The \
                         version on disk is kept as {}.",
                        quoted(&backup)
                    ),
                    retry: Some("Replace"),
                }
            }
        }
        FileError::ChangedOnDisk { path, .. } | FileError::Exists { path } => Problem::refused(
            not_saved,
            format!(
                "{} changed while the project was being saved. Nothing was replaced; save \
                 again.",
                quoted(path)
            ),
        ),
        FileError::WouldReplace { path, reason } if path == &backup => Problem::refused(
            format!(
                "Framecut didn't save {file}: its backup {} is not a Framecut project.",
                quoted(path)
            ),
            format!(
                "{} Framecut keeps the replaced version there, so it left the project as it \
                 is. Move {} to another folder, then save again.",
                sentence(*reason),
                quoted(path)
            ),
        ),
        FileError::WouldReplace {
            path,
            reason: NotProject::Folder,
        } => Problem::refused(
            format!("{} is a folder.", quoted(path)),
            "Choose another name for the project.".to_string(),
        ),
        FileError::WouldReplace { path, reason } => Problem::refused(
            format!(
                "Framecut didn't save over {}: it is not a Framecut project.",
                quoted(path)
            ),
            format!(
                "{} It was left as it is. If it is a damaged copy of this project, move it to \
                 another folder and save again; or save under another name.",
                sentence(*reason)
            ),
        ),
        FileError::Protected { path } => Problem::refused(
            format!(
                "Framecut didn't save over {}: it is one of this project's source files.",
                quoted(path)
            ),
            "Originals, proxies and LUTs are never written. Choose another name for the \
             project."
                .to_string(),
        ),
        FileError::NotProjectPath { path } => Problem::refused(
            format!("{} is not a project file name.", quoted(path)),
            format!("Project files end in .{PROJECT_EXTENSION}."),
        ),
        FileError::TooLarge { size, limit } => Problem::refused(
            format!("{not_saved} The project is too large to open again."),
            format!(
                "It would be {} MB; Framecut opens projects of up to {} MB.",
                megabytes(*size),
                megabytes(*limit)
            ),
        ),
        FileError::TooComplex { what, limit } => Problem::refused(
            format!("{not_saved} The project has more {what} than Framecut can open again."),
            format!("Framecut opens projects with up to {limit} {what}."),
        ),
        FileError::Io {
            action,
            path,
            source,
        } => {
            let hint = match source.kind() {
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
                    "The disk is full: free some space or save elsewhere. "
                }
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                    "Check that the file isn't read-only and that you may write to its folder. "
                }
                _ => "",
            };
            Problem::refused(
                not_saved,
                // What to do first: some systems cut off what doesn't fit.
                format!("{hint}Couldn't {action} {}: {source}.", path.display()),
            )
        }
        other => Problem::refused(not_saved, format!("{other}.")),
    }
}

/// What to say when opening `path` failed with `e`. `backup_exists`: `<path>.bak`, the
/// version an earlier save replaced, is there to recover a damaged project from.
pub fn open_problem(e: &FileError, path: &Path, backup_exists: bool) -> Problem {
    let file = quoted(path);
    let backup_hint = if backup_exists {
        format!(
            "Its previous version is in {}: open that file to recover it. ",
            quoted(&Project::backup_path(path))
        )
    } else {
        String::new()
    };
    let damaged = || {
        Problem::refused(
            format!("{file} is damaged and can't be opened."),
            format!("{backup_hint}{}", sentence(e)),
        )
    };
    let named_like_project = path
        .extension()
        .is_some_and(|x| x.eq_ignore_ascii_case(PROJECT_EXTENSION));
    match e {
        // A project file that lost its contents (zeros after a power cut, say).
        FileError::NotAProject(reason) if named_like_project => Problem::refused(
            format!("{file} is damaged or not a Framecut project."),
            format!("{backup_hint}{}", sentence(*reason)),
        ),
        FileError::NotAProject(reason) => {
            let mut detail = sentence(*reason);
            if *reason == NotProject::Binary {
                detail.push_str(" To use a movie, a picture or a sound, import it into a project.");
            }
            Problem::refused(format!("{file} is not a Framecut project."), detail)
        }
        FileError::TooLarge { size, limit } => Problem::refused(
            format!("{file} is too large to be a Framecut project."),
            format!(
                "It is {} MB; Framecut opens projects of up to {} MB.",
                megabytes(*size),
                megabytes(*limit)
            ),
        ),
        FileError::TooComplex { what, limit } => Problem::refused(
            format!("{file} is too large to open."),
            format!("It has more {what} than the {limit} Framecut opens."),
        ),
        FileError::NewerVersion { .. } => Problem::refused(
            format!("{file} was saved by a newer version of Framecut."),
            "Update Framecut to open it.".to_string(),
        ),
        FileError::UnsupportedVersion(v) => Problem::refused(
            format!("{file} can't be opened by this version of Framecut."),
            format!("It uses project format {v}."),
        ),
        FileError::Json(_) | FileError::MissingVersion | FileError::Invalid(_) => damaged(),
        FileError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => {
            Problem::refused(
                format!("{file} can't be found."),
                format!(
                    "It may have been moved, renamed or deleted: {}.",
                    path.display()
                ),
            )
        }
        FileError::Io { source, .. } => Problem::refused(
            format!("Framecut couldn't open {file}."),
            format!("{source}."),
        ),
        other => Problem::refused(
            format!("Framecut couldn't open {file}."),
            format!("{other}."),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::fs;

    #[test]
    fn save_as_appends_the_extension_and_only_trusts_the_name_the_dialog_confirmed() {
        let (p, to) = save_as_target(PathBuf::from("C:/Films/Trip.framecut"));
        assert_eq!(
            (p, to),
            (PathBuf::from("C:/Films/Trip.framecut"), SaveTo::Confirmed)
        );
        let (p, to) = save_as_target(PathBuf::from("C:/Films/Trip.FrameCut"));
        assert_eq!(
            (p, to),
            (PathBuf::from("C:/Films/Trip.FrameCut"), SaveTo::Confirmed)
        );
        // A name without the extension, or with another one, is completed: never a movie.
        let (p, to) = save_as_target(PathBuf::from("C:/Films/Trip"));
        assert_eq!(
            (p, to),
            (PathBuf::from("C:/Films/Trip.framecut"), SaveTo::Completed)
        );
        let (p, to) = save_as_target(PathBuf::from("C:/Films/C0075.MOV"));
        assert_eq!(
            (p, to),
            (
                PathBuf::from("C:/Films/C0075.MOV.framecut"),
                SaveTo::Completed
            )
        );
        let (p, _) = save_as_target(PathBuf::from("C:/Films/My.Film"));
        assert_eq!(p, PathBuf::from("C:/Films/My.Film.framecut"));

        let v = DiskVersion::of(b"{}");
        assert_eq!(expect_for(SaveTo::Same, Some(v)), Expect::Unchanged(v));
        assert_eq!(expect_for(SaveTo::Same, None), Expect::New);
        assert_eq!(expect_for(SaveTo::Confirmed, Some(v)), Expect::AnyProject);
        assert_eq!(expect_for(SaveTo::Replace, None), Expect::AnyProject);
        assert_eq!(expect_for(SaveTo::Completed, Some(v)), Expect::New);
    }

    /// Questions that may end in a save over the file, and refusals that never do.
    #[test]
    fn save_problems_ask_or_refuse() {
        let target = Path::new("C:/Films/Trip.framecut");
        let backup = Project::backup_path(target);
        let exists = FileError::Exists {
            path: target.to_path_buf(),
        };
        let p = save_problem(&exists, target, SaveTo::Completed);
        assert_eq!(p.retry, Some("Replace"));
        assert_eq!(
            p.title,
            "\u{201c}Trip.framecut\u{201d} already exists. Replace it?"
        );
        assert!(p.detail.contains("Trip.framecut.bak"), "{}", p.detail);
        let p = save_problem(&exists, target, SaveTo::Same);
        assert!(
            p.title.starts_with("Framecut can't tell whether"),
            "{}",
            p.title
        );

        let changed = FileError::ChangedOnDisk {
            path: target.to_path_buf(),
            gone: false,
        };
        let p = save_problem(&changed, target, SaveTo::Same);
        assert_eq!(p.retry, Some("Replace"));
        assert!(p.title.contains("changed on disk"), "{}", p.title);
        let gone = FileError::ChangedOnDisk {
            path: target.to_path_buf(),
            gone: true,
        };
        assert_eq!(
            save_problem(&gone, target, SaveTo::Same).retry,
            Some("Save")
        );
        // The backup changing under the save is no question about the project file.
        let racing = FileError::ChangedOnDisk {
            path: backup.clone(),
            gone: false,
        };
        assert_eq!(save_problem(&racing, target, SaveTo::Same).retry, None);

        // A movie, a zero-filled file, a folder, a source file: say which, never retry.
        let movie = FileError::WouldReplace {
            path: target.to_path_buf(),
            reason: NotProject::Binary,
        };
        let p = save_problem(&movie, target, SaveTo::Confirmed);
        assert_eq!(p.retry, None);
        assert_eq!(
            p.title,
            "Framecut didn't save over \u{201c}Trip.framecut\u{201d}: it is not a Framecut project."
        );
        assert!(p.detail.starts_with("It holds binary data"), "{}", p.detail);
        assert!(
            p.detail.contains("move it to another folder"),
            "{}",
            p.detail
        );
        let bak = FileError::WouldReplace {
            path: backup.clone(),
            reason: NotProject::Text,
        };
        let p = save_problem(&bak, target, SaveTo::Same);
        assert_eq!(p.retry, None);
        assert!(
            p.title
                .contains("its backup \u{201c}Trip.framecut.bak\u{201d}"),
            "{}",
            p.title
        );
        assert!(
            p.detail
                .contains("Move \u{201c}Trip.framecut.bak\u{201d} to another folder")
        );
        let folder = FileError::WouldReplace {
            path: target.to_path_buf(),
            reason: NotProject::Folder,
        };
        assert_eq!(
            save_problem(&folder, target, SaveTo::Confirmed).title,
            "\u{201c}Trip.framecut\u{201d} is a folder."
        );
        let protected = FileError::Protected {
            path: target.to_path_buf(),
        };
        let p = save_problem(&protected, target, SaveTo::Confirmed);
        assert_eq!(p.retry, None);
        assert!(p.title.contains("source files"));
        for e in [
            FileError::NotProjectPath {
                path: target.to_path_buf(),
            },
            FileError::TooComplex {
                what: "clips and transitions",
                limit: 1_000_000,
            },
            FileError::TooLarge {
                size: 70 << 20,
                limit: 64 << 20,
            },
            FileError::Io {
                action: "replace",
                path: target.to_path_buf(),
                source: io::Error::new(io::ErrorKind::PermissionDenied, "the file is read-only"),
            },
        ] {
            let p = save_problem(&e, target, SaveTo::Replace);
            assert_eq!(p.retry, None, "{e}");
            assert!(!p.title.is_empty() && !p.detail.is_empty());
        }
        let full = FileError::Io {
            action: "write",
            path: target.to_path_buf(),
            source: io::Error::from(io::ErrorKind::StorageFull),
        };
        assert!(
            save_problem(&full, target, SaveTo::Same)
                .detail
                .starts_with("The disk is full")
        );
    }

    /// The unsaved-changes question's next step (quit, open, restore) runs only if the file
    /// holds the open project as it is: an edit made while the save was written is asked
    /// about again, and a step about a project closed meanwhile is dropped.
    #[test]
    fn the_step_after_a_save_needs_the_project_as_saved() {
        let id = fc_timeline::ProjectId::new();
        let at = |revision| Snapshot { id, revision };
        assert_eq!(
            after_save((1, at(7)), (1, at(7)), false),
            AfterSave::Continue
        );
        assert_eq!(
            after_save((1, at(7)), (1, at(8)), true),
            AfterSave::AskAgain
        );
        // Dirty without a new revision (a restored project, say): still asked.
        assert_eq!(
            after_save((1, at(7)), (1, at(7)), true),
            AfterSave::AskAgain
        );
        // A change the file state doesn't count (a catalog update) still differs.
        assert_eq!(
            after_save((1, at(7)), (1, at(8)), false),
            AfterSave::AskAgain
        );
        // Another project, or another identity, is open now.
        assert_eq!(after_save((1, at(7)), (2, at(7)), false), AfterSave::Drop);
        let other = Snapshot {
            id: fc_timeline::ProjectId::new(),
            revision: 7,
        };
        assert_eq!(after_save((1, at(7)), (1, other), false), AfterSave::Drop);
    }

    #[test]
    fn open_problems_say_what_the_file_is() {
        let path = Path::new("C:/Films/C0075.MOV");
        let p = open_problem(&FileError::NotAProject(NotProject::Binary), path, false);
        assert_eq!(
            p.title,
            "\u{201c}C0075.MOV\u{201d} is not a Framecut project."
        );
        assert!(p.detail.contains("import it"), "{}", p.detail);
        let p = open_problem(
            &FileError::TooLarge {
                size: 100 << 20,
                limit: 64 << 20,
            },
            path,
            false,
        );
        assert_eq!(
            p.detail,
            "It is 100 MB; Framecut opens projects of up to 64 MB."
        );
        let p = open_problem(
            &FileError::TooComplex {
                what: "tracks in a sequence",
                limit: 1000,
            },
            path,
            false,
        );
        assert!(p.detail.contains("tracks in a sequence"));

        let trip = Path::new("C:/Films/Trip.framecut");
        let damaged = FileError::MissingVersion;
        let p = open_problem(&damaged, trip, true);
        assert!(p.title.contains("is damaged"), "{}", p.title);
        // The way out comes before the reason.
        assert!(
            p.detail
                .starts_with("Its previous version is in \u{201c}Trip.framecut.bak\u{201d}"),
            "{}",
            p.detail
        );
        assert!(!open_problem(&damaged, trip, false).detail.contains(".bak"));
        // A project file full of zeros is damaged, and its backup is offered.
        let zeros = FileError::NotAProject(NotProject::Binary);
        let p = open_problem(&zeros, trip, true);
        assert!(p.title.contains("damaged"), "{}", p.title);
        assert!(p.detail.contains("Trip.framecut.bak"), "{}", p.detail);
        let missing = FileError::Io {
            action: "read",
            path: trip.to_path_buf(),
            source: io::Error::from(io::ErrorKind::NotFound),
        };
        assert_eq!(
            open_problem(&missing, trip, false).title,
            "\u{201c}Trip.framecut\u{201d} can't be found."
        );
    }

    /// The project's originals, proxies and LUTs are refused by identity, also under another
    /// spelling of their path; a new file and anything unidentifiable are not.
    #[test]
    fn protected_files_are_known_by_identity() {
        let dir = TempDir::new("protected");
        let movie = dir.path().join("A001.mov");
        let proxy = dir.path().join("Proxy").join("A001.mov");
        let lut = dir.path().join("Look.cube");
        fs::create_dir_all(proxy.parent().unwrap()).unwrap();
        for f in [&movie, &proxy, &lut] {
            fs::write(f, b"not a project").unwrap();
        }
        let mut project = crate::demo::empty();
        let id = project.add_media(&movie);
        project.media_mut(id).unwrap().proxy = Some(proxy.clone());
        let paths = protected_paths(&project, [lut.clone(), movie.clone()]);
        assert_eq!(paths.len(), 3, "{paths:?}");

        let fs_ = PlatformFs::protecting(paths);
        assert!(fs_.is_protected(&movie));
        assert!(fs_.is_protected(&proxy));
        assert!(fs_.is_protected(&lut));
        // Another spelling of the same file.
        let dotted = dir.path().join(".").join("A001.mov");
        assert!(fs_.is_protected(&dotted));
        assert!(
            !fs_.is_protected(&dir.path().join("Trip.framecut")),
            "doesn't exist"
        );
        let other = dir.path().join("Other.mov");
        fs::write(&other, b"x").unwrap();
        assert!(!fs_.is_protected(&other));

        // A save through it never writes a protected file, whatever the expectation.
        let renamed = dir.path().join("Trip.framecut");
        fs::hard_link(&movie, &renamed).unwrap();
        let options = fc_timeline::SaveOptions::new(Expect::AnyProject).with_fs(&fs_);
        let e = project.save_with(&renamed, options).unwrap_err();
        assert!(
            matches!(
                e,
                FileError::Protected { .. } | FileError::WouldReplace { .. }
            ),
            "{e}"
        );
        assert_eq!(fs::read(&movie).unwrap(), b"not a project");

        // New names go in without replacing.
        let fresh = dir.path().join("New.framecut");
        let options = fc_timeline::SaveOptions::new(Expect::New).with_fs(&fs_);
        project.save_with(&fresh, options).unwrap();
        assert!(Project::load(&fresh).is_ok());
    }
}
