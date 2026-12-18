//! Saving project files without ever losing or replacing anything but an older version of the
//! same project.
//!
//! A save writes the new version to a file of its own, created exclusively next to the target
//! and flushed to disk; copies the version it replaces to `<name>.bak` the same way; then
//! renames the new file into place, which replaces the old one atomically. Before replacing
//! anything it reads the target: only a Framecut project (or an empty file) is replaced, never
//! a movie, a LUT or another program's file, and only the version the caller expects
//! ([`Expect`]). If anything fails, the target is left as it was and only the temporary files
//! this save created are removed.
//!
//! Two things need the operating system, so the app passes them in ([`SaveFs`]): renaming
//! without replacing on every file system, and telling which file a path names whatever its
//! spelling (to protect the project's own source files). [`PortableFs`] does what the
//! standard library can.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Deserialize;

use crate::file::{LoadLimits, PROJECT_EXTENSION, starts_like_project, without_bom};
use crate::identity::{random_u64, stable_hash};
use crate::model::{FormatVersion, Project};
use crate::{FileError, NotProject};

/// What a project file held when Framecut last read or wrote it: its size and a hash of its
/// bytes. Two versions are equal exactly when the contents are (but for a vanishingly
/// unlikely hash collision). The hash never changes between builds or platforms, so the app
/// may store it ([`DiskVersion::from_parts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiskVersion {
    size: u64,
    hash: u64,
}

impl DiskVersion {
    /// The version of a file holding `bytes`.
    pub fn of(bytes: &[u8]) -> DiskVersion {
        DiskVersion {
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            hash: stable_hash(bytes, 0xF11E),
        }
    }

    /// A version stored as [`DiskVersion::size`] and [`DiskVersion::content_hash`].
    pub fn from_parts(size: u64, content_hash: u64) -> DiskVersion {
        DiskVersion {
            size,
            hash: content_hash,
        }
    }

    pub fn size(self) -> u64 {
        self.size
    }

    pub fn content_hash(self) -> u64 {
        self.hash
    }
}

/// What a save may find at its target. Anything that is not a Framecut project is never
/// replaced, whatever this says ([`FileError::WouldReplace`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// Nothing, or an empty file: Save As to a name the user didn't confirm replacing (one
    /// the app completed with `.framecut`, say). A project there is [`FileError::Exists`]:
    /// ask, then save again with [`Expect::AnyProject`].
    New,
    /// The file as Framecut last read or wrote it: a plain Save. Anything else there,
    /// including nothing, is [`FileError::ChangedOnDisk`]: ask, then save again with
    /// [`Expect::AnyProject`] (or Save As).
    Unchanged(DiskVersion),
    /// Any Framecut project, or nothing: the user confirmed replacing it, or the file is
    /// Framecut's own (a recovery copy).
    AnyProject,
}

/// What a save needs from the operating system. The app supplies its platform's
/// (`fc-platform` has [`rename_no_replace`] and `FileId`); [`PortableFs`] is the fallback.
///
/// [`rename_no_replace`]: SaveFs::rename_no_replace
pub trait SaveFs {
    /// Moves the file at `from` to `to`, which must not exist: fails with
    /// [`io::ErrorKind::AlreadyExists`] if it does, atomically, so a file that appears there
    /// meanwhile is never replaced. Both are in one folder.
    fn rename_no_replace(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Whether `path` names, by any spelling (case, short names, links, mapped drives), a
    /// file the save must never write: one of the project's originals, proxies or LUTs. Such
    /// a save fails with [`FileError::Protected`]. A path that doesn't exist is not
    /// protected. Without an implementation, only the content checks protect them.
    fn is_protected(&self, path: &Path) -> bool {
        let _ = path;
        false
    }
}

/// What the standard library can do. Renaming without replacing links the file to its new
/// name, then removes the old name: atomic and never replacing where hard links exist. On file
/// systems without them (FAT, exFAT, some network shares) it checks that the name is free and
/// then renames, so a file appearing in between could be replaced; `fc-platform`'s rename
/// closes that gap. Protects nothing by identity.
#[derive(Debug, Clone, Copy, Default)]
pub struct PortableFs;

impl SaveFs for PortableFs {
    fn rename_no_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        match fs::hard_link(from, to) {
            Ok(()) => {
                // The new name holds the file; a temporary name left behind is harmless.
                let _ = fs::remove_file(from);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
            Err(_) => match fs::symlink_metadata(to) {
                Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
                Err(e) => Err(e),
            },
        }
    }
}

/// How [`Project::save_with`] saves.
#[derive(Clone, Copy)]
pub struct SaveOptions<'a> {
    /// What may be at the target.
    pub expect: Expect,
    /// Keep the replaced version as `<name>.bak` ([`Project::backup_path`]). On unless turned
    /// off; recovery copies need none.
    pub backup: bool,
    /// The operating system's part.
    pub fs: &'a dyn SaveFs,
}

impl SaveOptions<'static> {
    /// Expecting `expect`, with a backup, through [`PortableFs`].
    pub fn new(expect: Expect) -> SaveOptions<'static> {
        SaveOptions {
            expect,
            backup: true,
            fs: &PortableFs,
        }
    }
}

impl<'a> SaveOptions<'a> {
    /// Through the platform's [`SaveFs`].
    pub fn with_fs<'b>(self, fs: &'b dyn SaveFs) -> SaveOptions<'b> {
        SaveOptions {
            expect: self.expect,
            backup: self.backup,
            fs,
        }
    }

    /// Without keeping the replaced version.
    pub fn without_backup(self) -> SaveOptions<'a> {
        SaveOptions {
            backup: false,
            ..self
        }
    }
}

impl std::fmt::Debug for SaveOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveOptions")
            .field("expect", &self.expect)
            .field("backup", &self.backup)
            .finish_non_exhaustive()
    }
}

/// What a save did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// What the file holds now: expect it at the next save of this file
    /// ([`Expect::Unchanged`]).
    pub on_disk: DiskVersion,
    /// Where the replaced version was kept, if a project was replaced with backups on. `None`
    /// also when the replaced version was damaged and a backup already existed: that backup
    /// is kept instead, as it may be the last good copy.
    pub backup: Option<PathBuf>,
}

impl Project {
    /// Saves to `path`, replacing whatever Framecut project is there ([`Expect::AnyProject`])
    /// and keeping it as a backup, through [`PortableFs`]. See [`Project::save_with`].
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), FileError> {
        self.save_with(path, SaveOptions::new(Expect::AnyProject))
            .map(|_| ())
    }

    /// Saves to `path`, which must end in `.framecut`, without ever losing or replacing
    /// anything but a version of a project:
    ///
    /// 1. Refuses a path that is not a project name ([`FileError::NotProjectPath`]) or that
    ///    the app protects ([`FileError::Protected`]), and a project too large to open again
    ///    ([`FileError::TooLarge`], [`FileError::TooComplex`]).
    /// 2. Reads what is at `path`: refuses anything but a Framecut project or an empty file
    ///    ([`FileError::WouldReplace`]), and anything `options.expect` doesn't allow
    ///    ([`FileError::Exists`], [`FileError::ChangedOnDisk`]).
    /// 3. Writes the project to a new temporary file beside `path`, created exclusively, and
    ///    flushes it to disk.
    /// 4. With `options.backup`, writes the version it replaces to [`Project::backup_path`]
    ///    the same way (refusing to replace a backup that is not a project, and never
    ///    replacing a backup with a damaged version).
    /// 5. Checks the target is still what it read, then renames the new file into place:
    ///    atomically, never replacing anything if the target was absent.
    ///
    /// Any failure leaves `path` as it was and removes only the temporary files this save
    /// created. Saves may run on several threads at once. Call it off the UI thread: it
    /// reads the file it replaces.
    pub fn save_with(
        &self,
        path: impl AsRef<Path>,
        options: SaveOptions<'_>,
    ) -> Result<Saved, FileError> {
        let path = path.as_ref();
        check_project_path(path)?;
        let json = self.to_json()?;
        self.check_loadable(json.as_bytes(), &LoadLimits::DEFAULT)?;
        write_project(path, json.as_bytes(), &options)
    }

    /// Where [`Project::save`] keeps the previous version: `<file name>.bak` next to it.
    pub fn backup_path(path: impl AsRef<Path>) -> PathBuf {
        with_suffix(path.as_ref(), ".bak")
    }

    /// Refuses to write a file that loading within `limits` would refuse.
    fn check_loadable(&self, json: &[u8], limits: &LoadLimits) -> Result<(), FileError> {
        let size = u64::try_from(json.len()).unwrap_or(u64::MAX);
        if size > limits.max_bytes {
            return Err(FileError::TooLarge {
                size,
                limit: limits.max_bytes,
            });
        }
        crate::file::scan(json, limits)?;
        let at_most = |what, count: usize, limit: u64| {
            if u64::try_from(count).unwrap_or(u64::MAX) > limit {
                return Err(FileError::TooComplex { what, limit });
            }
            Ok(())
        };
        at_most("media files", self.media.len(), limits.max_media)?;
        at_most("sequences", self.sequences.len(), limits.max_sequences)?;
        let mut clips = 0_usize;
        for seq in &self.sequences {
            at_most("tracks in a sequence", seq.tracks.len(), limits.max_tracks)?;
            for track in &seq.tracks {
                clips = clips
                    .saturating_add(track.clips.len())
                    .saturating_add(track.transitions.len());
                for clip in &track.clips {
                    let operations = clip.operations.len();
                    at_most("operations on a clip", operations, limits.max_operations)?;
                }
            }
        }
        at_most("clips and transitions", clips, limits.max_clips)
    }
}

pub(crate) fn io(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> FileError {
    let path = path.to_path_buf();
    move |source| FileError::Io {
        action,
        path,
        source,
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// A name ending in `.framecut` (any case), without a `:` (on Windows, that would name a hidden
/// stream inside another file, such as a movie).
fn check_project_path(path: &Path) -> Result<(), FileError> {
    let named = path.file_name().is_some_and(|name| {
        !name.to_string_lossy().contains(':')
            && Path::new(name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(PROJECT_EXTENSION))
    });
    if named {
        Ok(())
    } else {
        Err(FileError::NotProjectPath {
            path: path.to_path_buf(),
        })
    }
}

fn write_project(path: &Path, bytes: &[u8], options: &SaveOptions<'_>) -> Result<Saved, FileError> {
    let fs_ = options.fs;
    let backup_path = Project::backup_path(path);
    for p in [Some(path), options.backup.then_some(backup_path.as_path())]
        .into_iter()
        .flatten()
    {
        if fs_.is_protected(p) {
            return Err(FileError::Protected {
                path: p.to_path_buf(),
            });
        }
    }
    let current = Current::read(path)?;
    current.allows(path, options.expect)?;

    let mut temps = Temps::default();
    let tmp = temps.write(path, bytes)?;
    let backup = match &current {
        Current::Project {
            bytes: old,
            complete,
            ..
        } if options.backup => {
            keep_backup(&backup_path, old, *complete, fs_, &mut temps)?.then_some(backup_path)
        }
        _ => None,
    };
    current.still_there(path)?;
    if let Current::Absent = current {
        fs_.rename_no_replace(&tmp, path)
            .map_err(|e| appeared(path, e, options.expect))?;
    } else {
        fs::rename(&tmp, path).map_err(io("replace", path))?;
    }
    temps.published(&tmp);
    sync_parent(path);
    Ok(Saved {
        on_disk: DiskVersion::of(bytes),
        backup,
    })
}

/// A no-replace rename to `path` failed: `AlreadyExists` means a file appeared there.
fn appeared(path: &Path, e: io::Error, expect: Expect) -> FileError {
    let path = path.to_path_buf();
    match (e.kind(), expect) {
        (io::ErrorKind::AlreadyExists, Expect::New) => FileError::Exists { path },
        (io::ErrorKind::AlreadyExists, _) => FileError::ChangedOnDisk { path, gone: false },
        _ => FileError::Io {
            action: "save to",
            path,
            source: e,
        },
    }
}

/// Copies `old`, the version being replaced, to `backup` through a temporary file, so the
/// backup is always a whole version. Replaces only a backup that is a project, and only with
/// a `complete` version: a damaged one (cut off, say) never replaces a backup, which may be
/// the last good copy of the project. Returns whether `old` was kept.
fn keep_backup(
    backup: &Path,
    old: &[u8],
    complete: bool,
    fs_: &dyn SaveFs,
    temps: &mut Temps,
) -> Result<bool, FileError> {
    let existing = Current::read(backup)?;
    if !complete && matches!(existing, Current::Project { .. }) {
        return Ok(false);
    }
    let tmp = temps.write(backup, old)?;
    if let Current::Absent = existing {
        fs_.rename_no_replace(&tmp, backup)
            .map_err(|e| appeared(backup, e, Expect::AnyProject))?;
    } else {
        existing.still_there(backup)?;
        fs::rename(&tmp, backup).map_err(io("replace", backup))?;
    }
    temps.published(&tmp);
    Ok(true)
}

/// What a save found at a path it may replace.
enum Current {
    Absent,
    Empty(Stamp),
    /// A project; `complete` unless damaged (it doesn't parse).
    Project {
        bytes: Vec<u8>,
        complete: bool,
        stamp: Stamp,
    },
}

/// A file's size and modification time, to notice it changing between reading and replacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn of(meta: &fs::Metadata) -> Stamp {
        Stamp {
            size: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

impl Current {
    /// Reads `path`, refusing anything that is not a Framecut project or an empty file.
    fn read(path: &Path) -> Result<Current, FileError> {
        let would_replace = |reason| FileError::WouldReplace {
            path: path.to_path_buf(),
            reason,
        };
        let meta = match fs::metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Current::Absent),
            Err(e) => return Err(io("check", path)(e)),
            Ok(meta) => meta,
        };
        if meta.is_dir() {
            return Err(would_replace(NotProject::Folder));
        }
        let limit = LoadLimits::DEFAULT.max_bytes;
        if meta.len() > limit {
            return Err(would_replace(NotProject::TooLarge));
        }
        let mut file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Current::Absent),
            other => other.map_err(io("read", path))?,
        };
        let stamp = Stamp::of(&file.metadata().map_err(io("read", path))?);
        let mut bytes = Vec::new();
        (&mut file)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(io("read", path))?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
            return Err(would_replace(NotProject::TooLarge));
        }
        let current = match project_kind(&bytes) {
            Err(NotProject::Empty) => Current::Empty(stamp),
            Err(reason) => return Err(would_replace(reason)),
            Ok(complete) => Current::Project {
                bytes,
                complete,
                stamp,
            },
        };
        // Someone marked it read-only: never replace it (Windows refuses anyway; Unix would
        // replace it, as only the folder's permissions count there).
        if meta.permissions().readonly() {
            let source = io::Error::new(io::ErrorKind::PermissionDenied, "the file is read-only");
            return Err(io("replace", path)(source));
        }
        Ok(current)
    }

    /// Whether `expect` allows replacing what was found.
    fn allows(&self, path: &Path, expect: Expect) -> Result<(), FileError> {
        let changed = |gone| FileError::ChangedOnDisk {
            path: path.to_path_buf(),
            gone,
        };
        match (self, expect) {
            (Current::Absent, Expect::Unchanged(_)) => Err(changed(true)),
            (Current::Empty(_), Expect::Unchanged(v)) if v != DiskVersion::of(b"") => {
                Err(changed(false))
            }
            (Current::Project { .. }, Expect::New) => Err(FileError::Exists {
                path: path.to_path_buf(),
            }),
            (Current::Project { bytes, .. }, Expect::Unchanged(v))
                if DiskVersion::of(bytes) != v =>
            {
                Err(changed(false))
            }
            _ => Ok(()),
        }
    }

    /// The file at `path` is still the one read, as far as its size and time tell: nobody
    /// replaced it while this save wrote. An absent file is checked by the rename itself.
    fn still_there(&self, path: &Path) -> Result<(), FileError> {
        let (Current::Empty(stamp) | Current::Project { stamp, .. }) = self else {
            return Ok(());
        };
        let changed = |gone| FileError::ChangedOnDisk {
            path: path.to_path_buf(),
            gone,
        };
        match fs::metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(changed(true)),
            Err(e) => Err(io("check", path)(e)),
            Ok(meta) if Stamp::of(&meta) != *stamp => Err(changed(false)),
            Ok(_) => Ok(()),
        }
    }
}

/// Whether `bytes` are a Framecut project: JSON text with a `format_version`, and whether it
/// is complete (parses). A project file damaged after its start (cut off, a byte changed,
/// even one that is no longer UTF-8) still counts, so a good version can replace it: it must
/// name `format_version` near its start, as Framecut writes it. Whole JSON whose
/// `format_version` is not a version is another program's file.
fn project_kind(bytes: &[u8]) -> Result<bool, NotProject> {
    #[derive(Deserialize)]
    struct Header {
        format_version: Option<FormatVersion>,
    }
    starts_like_project(bytes, true)?;
    let body = without_bom(bytes);
    match serde_json::from_slice::<Header>(body) {
        Ok(Header {
            format_version: Some(_),
        }) => Ok(true),
        Ok(Header {
            format_version: None,
        }) => Err(NotProject::NoVersion),
        Err(e) if e.is_data() => Err(NotProject::NoVersion),
        Err(_) => {
            let head = &body[..body.len().min(4096)];
            let key = b"\"format_version\"";
            if head.windows(key.len()).any(|w| w == key) {
                Ok(false)
            } else if std::str::from_utf8(body).is_err() {
                Err(NotProject::Binary)
            } else {
                Err(NotProject::Text)
            }
        }
    }
}

/// Temporary files this save created, removed when it ends unless published.
#[derive(Default)]
struct Temps(Vec<PathBuf>);

impl Temps {
    /// Writes `bytes` to a new file next to `near` (`<name>.<random>.tmp`), created
    /// exclusively so it is never anyone else's file, and flushes it to disk.
    fn write(&mut self, near: &Path, bytes: &[u8]) -> Result<PathBuf, FileError> {
        let mut attempts = 0;
        let (tmp, mut file) = loop {
            let tmp = with_suffix(near, &format!(".{:016x}.tmp", random_u64(3)));
            match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(file) => break (tmp, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 16 => {
                    attempts += 1;
                }
                Err(e) => return Err(io("create", &tmp)(e)),
            }
        };
        self.0.push(tmp.clone());
        file.write_all(bytes).map_err(io("write", &tmp))?;
        file.sync_all().map_err(io("flush", &tmp))?;
        Ok(tmp)
    }

    /// `tmp` was renamed into place: it is no longer this save's to remove.
    fn published(&mut self, tmp: &Path) {
        self.0.retain(|p| p != tmp);
    }
}

impl Drop for Temps {
    fn drop(&mut self) {
        for tmp in &self.0 {
            let _ = fs::remove_file(tmp);
        }
    }
}

/// Flushes the directory entry where the platform allows opening a directory as a file.
/// Elsewhere (Windows) this does nothing; the rename is still atomic.
fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && let Ok(dir) = File::open(dir)
    {
        let _ = dir.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_framecut_names_are_project_paths() {
        for ok in ["a.framecut", "dir/Trip.FRAMECUT", "x.y.Framecut"] {
            assert!(check_project_path(Path::new(ok)).is_ok(), "{ok}");
        }
        for bad in [
            "a.mov",
            "a.framecut.mov",
            "a.framecut.",
            "a.framecut ",
            ".framecut",
            "a",
            "dir/",
            "A001.mov:x.framecut",
            "",
        ] {
            assert!(
                matches!(
                    check_project_path(Path::new(bad)),
                    Err(FileError::NotProjectPath { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn project_kinds() {
        assert_eq!(
            project_kind(br#"{"format_version":{"major":1,"minor":3}}"#),
            Ok(true)
        );
        assert_eq!(
            project_kind(b"\xEF\xBB\xBF{\"format_version\":{\"major\":1,\"minor\":3}}"),
            Ok(true),
            "with a byte order mark"
        );
        assert_eq!(
            project_kind(b"{\n  \"format_version\": {\n    \"major\": 1,\n    \"minor\": 2\n  },\n  \"ids\": {\"ne"),
            Ok(false),
            "a project cut off"
        );
        // Cut off inside a character, or with a byte damaged so it is no longer UTF-8.
        let named = "{\"format_version\":{\"major\":1,\"minor\":3},\"name\":\"Caf\u{e9}\"}";
        let cut = &named.as_bytes()[..named.len() - 3];
        assert_eq!(project_kind(cut), Ok(false), "cut inside a character");
        let mut damaged = named.as_bytes().to_vec();
        damaged[named.len() - 2] = 0xFF;
        assert_eq!(project_kind(&damaged), Ok(false), "a damaged byte");
        assert_eq!(
            project_kind(br#"{"format_version":{"major":9,"minor":0},"x":[]}"#),
            Ok(true),
            "a newer project is still a project"
        );
        assert_eq!(
            project_kind(br#"{"window":{"width":800}}"#),
            Err(NotProject::NoVersion)
        );
        // Another program's JSON that happens to use the same key.
        assert_eq!(
            project_kind(br#"{"format_version": "2.1", "tracks": []}"#),
            Err(NotProject::NoVersion)
        );
        assert_eq!(project_kind(b"{ not json"), Err(NotProject::Text));
        assert_eq!(project_kind(b"{\xFF\xFE\0\x01"), Err(NotProject::Binary));
        assert_eq!(project_kind(b"\xFF\xFE{\0}\0"), Err(NotProject::Text));
        assert_eq!(project_kind(b"LUT_3D_SIZE 2\n"), Err(NotProject::Text));
        assert_eq!(project_kind(b"\0\0\0\x18ftypmp42"), Err(NotProject::Binary));
        assert_eq!(project_kind(b" \n"), Err(NotProject::Empty));
    }
}
