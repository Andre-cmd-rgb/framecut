//! Putting a version's files in place and taking them away again.
//!
//! [`install`] unpacks everything that differs into a staging folder first, then swaps file by
//! file: the old file moves into a backup folder and the new one takes its place. If any move
//! fails, the moves are undone in reverse order, so the folder holds either the old version or
//! the new one, never a mix. Files that already match (a repair of an intact file, a DLL an
//! update didn't change) are left alone. Files of the old version the new one no longer has are
//! removed; anything else in the folder (a user's own files) is never touched.
//!
//! What may be replaced or removed is decided before anything is written: only files the
//! installed `manifest.txt` lists (plus the manifest and the cached setup). Without a readable
//! manifest, only a folder holding nothing but this setup's own files (what an interrupted run
//! left) is used at all ([`foreign_file`]). Links (symbolic links, junctions) inside the folder
//! are never followed: a file reached through one is neither replaced nor removed.
//!
//! A run can end at any step (the power fails, someone ends the setup). `manifest.txt` is
//! replaced last, in one step, after the old version's files are gone, so there is always one
//! that knows the installation's files. Those it doesn't know yet, new in the version that was
//! being installed, are listed by the manifest still waiting in the staging folder: the next run
//! takes them away again ([`take_back`]) and starts over, whichever version it installs.
//!
//! Renaming works even for a running executable, but the caller still asks the user to close
//! Framecut first (see `win::is_in_use`): a running old version next to new DLLs is no state to
//! leave anyone in.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::layout::{self, RelPath};
use crate::manifest::{self, Manifest};
use crate::payload::{self, Payload};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Payload(#[from] payload::Error),
    #[error("cancelled")]
    Cancelled,
    /// Something setup didn't install is where it would put or remove a file. Nothing changed.
    #[error(
        "{} isn't one of Framecut's files, and setup never replaces or removes files it didn't install",
        .0.display()
    )]
    NotOurs(PathBuf),
    /// A folder on the way to a file is a link to another place. Nothing changed.
    #[error("{} is a link to another place, and setup doesn't follow links", .0.display())]
    Link(PathBuf),
    /// A step failed and not every change could be undone; the replaced files that couldn't be
    /// put back are in `backup`. Running setup again repairs the installation.
    #[error("{error}; not every change could be undone (replaced files are in {})", .backup.display())]
    Incomplete { error: Box<Error>, backup: PathBuf },
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// A file copied from disk rather than unpacked: the cached setup.
#[derive(Clone, Debug)]
pub struct CopyFile {
    pub path: RelPath,
    pub from: PathBuf,
}

/// Bytes written so far out of the bytes that need writing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// Files written (new or replaced).
    pub written: Vec<RelPath>,
    /// Files that already matched and were left alone.
    pub unchanged: usize,
    /// Files of the old version the new one doesn't have.
    pub removed: Vec<RelPath>,
    /// Folders the installer couldn't clean up (a replaced file still in use). Removed on the
    /// next install or uninstall.
    pub leftovers: Vec<PathBuf>,
}

/// Full paths that Windows couldn't start or load from (see [`layout::MAX_FULL_PATH`]).
pub fn too_long(root: &Path, manifest: &Manifest) -> Vec<(RelPath, usize)> {
    manifest
        .entries
        .iter()
        .map(|e| e.path.clone())
        .chain([layout::fixed(layout::SETUP_CACHE)])
        .map(|p| {
            let len = layout::full_path_len(root, &p);
            (p, len)
        })
        .filter(|(_, len)| *len > layout::MAX_FULL_PATH)
        .collect()
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Packed(&'a payload::PackedFile),
    Disk(&'a Path),
}

/// One file to write.
struct Work<'a> {
    path: &'a RelPath,
    size: u64,
    source: Source<'a>,
}

/// Installs the payload's files (and `copies`) into `root`, replacing an older version in
/// place. `cancel` is polled between files while unpacking (before anything is replaced).
pub fn install(
    root: &Path,
    payload: &Payload,
    copies: &[CopyFile],
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Outcome, Error> {
    // Whose files are in the folder: the installed manifest's, or (without one) only a folder
    // holding nothing but this setup's own files is used.
    let old = Manifest::read(root).ok();
    if old.is_none()
        && let Some(file) = foreign_file(root, &payload.manifest())
    {
        return Err(Error::NotOurs(file));
    }
    take_back(root, old.as_ref());
    let leftovers = remove_work_folders(root);
    let staging = layout::fixed(layout::STAGING).under(root);
    let backup = backup_folder(root);
    for work in [&staging, &backup] {
        if is_link(work) {
            return Err(Error::Link(work.clone()));
        }
    }

    // What needs writing.
    let mut todo: Vec<Work> = Vec::new();
    let mut outcome = Outcome {
        leftovers,
        ..Outcome::default()
    };
    for packed in &payload.files {
        let e = &packed.entry;
        if manifest::file_matches(&e.path.under(root), e.size, &e.sha256) {
            outcome.unchanged += 1;
        } else {
            todo.push(Work {
                path: &e.path,
                size: e.size,
                source: Source::Packed(packed),
            });
        }
    }
    for copy in copies {
        if same_file(&copy.from, &copy.path.under(root)) {
            outcome.unchanged += 1;
            continue;
        }
        let size = fs::metadata(&copy.from).map_err(io_err(&copy.from))?.len();
        todo.push(Work {
            path: &copy.path,
            size,
            source: Source::Disk(&copy.from),
        });
    }
    // The old version's files the new one no longer has.
    let new_keys: HashSet<String> = payload
        .files
        .iter()
        .map(|f| f.entry.path.key())
        .chain(copies.iter().map(|c| c.path.key()))
        .collect();
    let stale: Vec<RelPath> = old
        .iter()
        .flat_map(|old| &old.entries)
        .map(|e| e.path.clone())
        .filter(|p| !new_keys.contains(&p.key()))
        .collect();
    preflight(root, old.as_ref(), &todo, &stale)?;
    fs::create_dir_all(root).map_err(io_err(root))?;

    let total = todo.iter().map(|w| w.size).sum();
    let mut done = 0;
    progress(Progress { done, total });

    // Unpack into the staging folder. Nothing in `root` has changed yet.
    let staged = stage(payload, &todo, &staging, cancel, &mut |n| {
        done += n;
        progress(Progress { done, total });
    });
    if let Err(e) = staged {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    // Swap. Every step is a rename recorded in `journal`, undone in reverse on failure.
    let mut journal: Vec<(PathBuf, PathBuf)> = Vec::new();
    if let Err(e) = swap(root, &staging, &backup, &todo, &stale, &mut journal) {
        if !undo(&journal) {
            // Keep what couldn't be put back; the error says where it is. The staging folder
            // stays too: its manifest tells the next run which of the new files are ours.
            return Err(Error::Incomplete {
                error: Box::new(e),
                backup,
            });
        }
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir_all(&backup);
        return Err(e);
    }

    outcome.written = todo.iter().map(|w| w.path.clone()).collect();
    for path in stale {
        if journal.iter().any(|(from, _)| *from == path.under(root)) {
            remove_empty_parents(root, &path);
            outcome.removed.push(path);
        }
    }
    let _ = fs::remove_dir_all(&staging);
    if backup.exists() && fs::remove_dir_all(&backup).is_err() {
        outcome.leftovers.push(backup);
    }
    Ok(outcome)
}

/// Checks, before anything is written, that every file `install` would replace or remove is
/// setup's to touch: listed by the installed manifest (any file, when there is no manifest and
/// [`foreign_file`] found the folder holds only this setup's files), never a folder, and never
/// reached through a link.
fn preflight(
    root: &Path,
    old: Option<&Manifest>,
    todo: &[Work],
    stale: &[RelPath],
) -> Result<(), Error> {
    for path in todo.iter().map(|w| w.path).chain(stale) {
        if let Some(link) = linked_parent(root, path) {
            return Err(Error::Link(link));
        }
    }
    let setup_files = [layout::MANIFEST, layout::SETUP_CACHE].map(|p| layout::fixed(p).key());
    for w in todo {
        let target = w.path.under(root);
        let Ok(meta) = fs::symlink_metadata(&target) else {
            continue;
        };
        let listed =
            setup_files.contains(&w.path.key()) || old.is_none_or(|old| old.get(w.path).is_some());
        if meta.is_dir() || !listed {
            return Err(Error::NotOurs(target));
        }
    }
    Ok(())
}

/// Undoes the renames in `journal`, newest first. False when any couldn't be undone.
fn undo(journal: &[(PathBuf, PathBuf)]) -> bool {
    let mut all = true;
    for (from, to) in journal.iter().rev() {
        if rename(to, from).is_err() {
            all = false;
        }
    }
    all
}

/// Whether `path` is a symbolic link or junction (any name-surrogate reparse point). Setup
/// never follows one.
fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// The first folder between `root` (excluded: the user chose it) and `path` that is a link.
fn linked_parent(root: &Path, path: &RelPath) -> Option<PathBuf> {
    let parents: Vec<&str> = path.parents().collect();
    for dir in parents.into_iter().rev() {
        let full = RelPath::new(dir)
            .expect("parent of a valid path")
            .under(root);
        match fs::symlink_metadata(&full) {
            Ok(m) if m.file_type().is_symlink() => return Some(full),
            Ok(_) => {}
            // Missing: nothing below it exists either.
            Err(_) => return None,
        }
    }
    None
}

/// The manifest of the version an interrupted run was putting in place, still in its staging
/// folder. The manifest is the last file that leaves it, so it is there whenever some of that
/// version's files already are where they belong and the installed manifest isn't the new one.
fn interrupted(root: &Path) -> Option<Manifest> {
    let staging = layout::fixed(layout::STAGING).under(root);
    if is_link(&staging) {
        return None;
    }
    Manifest::read(&staging).ok()
}

/// Removes the files an interrupted run already put in place that the installed manifest
/// (`old`) doesn't list, so nothing stays behind that no manifest knows: it would be nobody's
/// to an uninstall, and somebody else's to the next update. Only files with exactly the
/// contents that run installed.
fn take_back(root: &Path, old: Option<&Manifest>) {
    let Some(new) = interrupted(root) else {
        return;
    };
    for e in &new.entries {
        if old.is_some_and(|old| old.get(&e.path).is_some())
            || linked_parent(root, &e.path).is_some()
        {
            continue;
        }
        let file = e.path.under(root);
        if !is_link(&file) && manifest::file_matches(&file, e.size, &e.sha256) {
            // One that stays (it is in use) counts as someone else's from here on.
            let _ = remove_file(&file);
        }
        remove_empty_parents(root, &e.path);
    }
}

/// The first thing in `root` that a setup carrying `manifest` didn't put there: anything but
/// files identical to the manifest's (or to those an interrupted run was installing), the cached
/// setup, setup's work folders and empty folders.
/// A file named like one of ours with other contents counts (it may be someone's), so do links
/// and anything that can't be read. `None` for a missing or empty folder, or one holding only
/// what an interrupted run of a setup left: the only folders setup installs into when no
/// `manifest.txt` says what belongs to an installation.
pub fn foreign_file(root: &Path, manifest: &Manifest) -> Option<PathBuf> {
    let interrupted = interrupted(root);
    let cache = layout::fixed(layout::SETUP_CACHE);
    let own_manifest = layout::fixed(layout::MANIFEST);
    let ours = |rel: &RelPath, path: &Path| {
        rel.key() == cache.key()
            // A damaged manifest of ours (what Repair is for), not someone's manifest.txt.
            || (rel.key() == own_manifest.key() && looks_like_a_manifest(path))
            || [Some(manifest), interrupted.as_ref()]
                .into_iter()
                .flatten()
                .filter_map(|m| m.get(rel))
                .any(|e| manifest::file_matches(path, e.size, &e.sha256))
    };
    match fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(root.to_path_buf()),
        Ok(m) if !m.is_dir() && !m.file_type().is_symlink() => return Some(root.to_path_buf()),
        Ok(_) => {}
    }
    first_foreign(root, root, &ours)
}

/// Whether the file starts like a Framecut manifest of any format version.
fn looks_like_a_manifest(path: &Path) -> bool {
    use std::io::Read as _;
    let mut head = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(4096).read_to_end(&mut head))
        .is_ok_and(|_| {
            let tag = manifest::FORMAT.trim_end_matches(|c: char| c.is_ascii_digit());
            head.windows(tag.len()).any(|w| w == tag.as_bytes())
        })
}

fn first_foreign(
    root: &Path,
    dir: &Path,
    ours: &dyn Fn(&RelPath, &Path) -> bool,
) -> Option<PathBuf> {
    let Ok(items) = fs::read_dir(dir) else {
        return Some(dir.to_path_buf());
    };
    for item in items {
        let Ok(item) = item else {
            return Some(dir.to_path_buf());
        };
        let path = item.path();
        let Ok(kind) = item.file_type() else {
            return Some(path);
        };
        if kind.is_symlink() {
            return Some(path);
        }
        if kind.is_dir() {
            let work = dir == root
                && item
                    .file_name()
                    .to_str()
                    .is_some_and(layout::is_work_folder);
            if !work && let Some(found) = first_foreign(root, &path, ours) {
                return Some(found);
            }
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .ok()
            .and_then(|r| r.to_str())
            .and_then(|r| RelPath::new(r).ok());
        if !rel.is_some_and(|r| ours(&r, &path)) {
            return Some(path);
        }
    }
    None
}

/// Unpacks or copies every file of `todo` into `staging`; `progress` gets bytes written.
fn stage(
    payload: &Payload,
    todo: &[Work],
    staging: &Path,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), Error> {
    fs::create_dir_all(staging).map_err(io_err(staging))?;
    for w in todo {
        if cancel() {
            return Err(Error::Cancelled);
        }
        let dest = w.path.under(staging);
        create_parent(&dest)?;
        match w.source {
            Source::Packed(packed) => payload.extract(packed, &dest, &mut *progress)?,
            Source::Disk(from) => {
                fs::copy(from, &dest).map_err(io_err(&dest))?;
                // On disk before it is renamed into place, like the unpacked files.
                fs::OpenOptions::new()
                    .write(true)
                    .open(&dest)
                    .and_then(|f| f.sync_all())
                    .map_err(io_err(&dest))?;
                progress(w.size);
            }
        }
    }
    Ok(())
}

/// Moves the staged files into `root` (the files they replace into `backup`) and the stale
/// files into `backup`, recording every rename in `journal`. The manifest comes last and
/// replaces the old one in one step: it says what belongs to the installation, so the folder
/// never goes without, and once it is there nothing can fail any more.
fn swap(
    root: &Path,
    staging: &Path,
    backup: &Path,
    todo: &[Work],
    stale: &[RelPath],
    journal: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), Error> {
    let is_manifest = |w: &&Work| w.path.key() == layout::MANIFEST;
    for w in todo.iter().filter(|w| !is_manifest(w)) {
        let target = w.path.under(root);
        if fs::symlink_metadata(&target).is_ok() {
            move_file(&target, &w.path.under(backup), journal)?;
        }
        move_file(&w.path.under(staging), &target, journal)?;
    }
    for path in stale {
        let target = path.under(root);
        if target.is_file() {
            move_file(&target, &path.under(backup), journal)?;
        }
    }
    for w in todo.iter().filter(is_manifest) {
        let target = w.path.under(root);
        rename(&w.path.under(staging), &target).map_err(io_err(&target))?;
    }
    Ok(())
}

/// A backup folder that doesn't exist yet (`.setup-old`, or `.setup-old-2` when a file in the
/// previous one is still in use).
fn backup_folder(root: &Path) -> PathBuf {
    let free = |p: &Path| fs::symlink_metadata(p).is_err();
    let base = layout::fixed(layout::BACKUP).under(root);
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| root.join(format!("{}-{n}", layout::BACKUP)))
        .find(|p| free(p))
        .expect("unbounded")
}

/// Removes the staging and backup folders a previous run left (exactly the names
/// [`layout::is_work_folder`] accepts, never anything else); returns those that are still
/// there. A link with such a name is removed as a link; what it points to is left alone.
fn remove_work_folders(root: &Path) -> Vec<PathBuf> {
    let mut left = Vec::new();
    let Ok(items) = fs::read_dir(root) else {
        return left;
    };
    for item in items.flatten() {
        let name = item.file_name();
        if !name.to_str().is_some_and(layout::is_work_folder) {
            continue;
        }
        let Ok(kind) = item.file_type() else {
            continue;
        };
        let path = item.path();
        let removed = if kind.is_symlink() {
            fs::remove_dir(&path).or_else(|_| fs::remove_file(&path))
        } else if kind.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            continue;
        };
        if removed.is_err() {
            left.push(path);
        }
    }
    left
}

fn create_parent(path: &Path) -> Result<(), Error> {
    match path.parent() {
        Some(parent) => fs::create_dir_all(parent).map_err(io_err(parent)),
        None => Ok(()),
    }
}

fn move_file(from: &Path, to: &Path, journal: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), Error> {
    create_parent(to)?;
    rename(from, to).map_err(io_err(from))?;
    journal.push((from.to_path_buf(), to.to_path_buf()));
    Ok(())
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    tests::power_may_fail();
    patiently(|| fs::rename(from, to))
}

fn remove_file(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    tests::power_may_fail();
    patiently(|| fs::remove_file(path))
}

/// Tries `change` again for about a second while another program holds the file: virus
/// scanners and indexers open programs that were just written, and Windows neither renames nor
/// deletes a file somebody has open without sharing that.
pub(crate) fn patiently<T>(change: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let mut pause = Duration::from_millis(10);
    loop {
        match change() {
            Err(e) if is_held(&e) && pause < Duration::from_secs(1) => {
                std::thread::sleep(pause);
                pause *= 2;
            }
            result => return result,
        }
    }
}

/// Whether Windows refused because of how others have the file open: a sharing or lock
/// violation, or access denied (a file being deleted, or replaced while it is open).
fn is_held(e: &io::Error) -> bool {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    const LOCK_VIOLATION: i32 = 33;
    cfg!(windows)
        && matches!(
            e.raw_os_error(),
            Some(ACCESS_DENIED | SHARING_VIOLATION | LOCK_VIOLATION)
        )
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => false,
    }
}

/// Removes the now-empty folders above `path` inside `root` (never `root` itself, never a
/// link).
fn remove_empty_parents(root: &Path, path: &RelPath) {
    for dir in path.parents() {
        let full = RelPath::new(dir)
            .expect("parent of a valid path")
            .under(root);
        if is_link(&full) || fs::remove_dir(full).is_err() {
            break;
        }
    }
}

/// What uninstalling left behind.
#[derive(Debug, Default)]
pub struct Removal {
    pub removed: usize,
    pub failed: Vec<(RelPath, io::Error)>,
    /// Whether the installation folder itself is gone (it isn't when it holds other files).
    pub folder_removed: bool,
}

/// Removes the files `manifest` names, the manifest, the cached setup and the work folders,
/// then every folder that became empty, up to and including `root`. Nothing else: no folder
/// that isn't empty, and nothing reached through a link inside `root`.
pub fn remove(root: &Path, manifest: &Manifest) -> Removal {
    let mut out = Removal::default();
    take_back(root, Some(manifest));
    let mut paths: Vec<RelPath> = manifest.entries.iter().map(|e| e.path.clone()).collect();
    paths.push(layout::fixed(layout::SETUP_CACHE));
    // Last: until then an interrupted uninstall can be run again.
    paths.push(layout::fixed(layout::MANIFEST));
    for path in &paths {
        if let Some(link) = linked_parent(root, path) {
            let why = format!("{} is a link to another place; left alone", link.display());
            out.failed.push((path.clone(), io::Error::other(why)));
            continue;
        }
        match remove_file(&path.under(root)) {
            Ok(()) => out.removed += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => out.failed.push((path.clone(), e)),
        }
    }
    out.failed.extend(
        remove_work_folders(root)
            .into_iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| RelPath::new(n).ok())
            })
            .map(|p| (p, io::Error::other("in use"))),
    );
    let mut dirs: Vec<&str> = paths.iter().flat_map(|p| p.parents()).collect();
    // Deepest first, so a folder is empty by the time its parent is tried.
    dirs.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then(a.cmp(b))
    });
    dirs.dedup();
    for dir in dirs {
        let full = RelPath::new(dir)
            .expect("parent of a valid path")
            .under(root);
        if !is_link(&full) {
            let _ = fs::remove_dir(full);
        }
    }
    out.folder_removed =
        fs::symlink_metadata(root).is_err() || (!is_link(root) && fs::remove_dir(root).is_ok());
    out
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::payload::write_setup;
    use crate::pe::tests::tiny_image;

    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            Fixture {
                dir: crate::test_dir(name),
            }
        }

        /// Builds a setup holding `files` (path, contents) plus a manifest.
        fn setup(&self, name: &str, version: &str, files: &[(&str, &str)]) -> PathBuf {
            let src = self.dir.join(format!("src-{name}"));
            let _ = fs::remove_dir_all(&src);
            for (path, bytes) in files {
                let p = RelPath::new(path).unwrap().under(&src);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, bytes.as_bytes()).unwrap();
            }
            let manifest = Manifest::scan(&src, version).unwrap();
            fs::write(src.join(layout::MANIFEST), manifest.to_text()).unwrap();
            let packing = Manifest::packing_list(&src).unwrap();
            let out = self.dir.join(format!("{name}.exe"));
            write_setup(&tiny_image(), &src, &packing, &out, 1).unwrap();
            out
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn run(root: &Path, setup: &Path, copies: &[CopyFile]) -> Result<Outcome, Error> {
        let payload = Payload::open(setup).unwrap().unwrap();
        install(root, &payload, copies, &|| false, &mut |_| {})
    }

    #[test]
    fn installs_updates_repairs_and_removes() {
        let f = Fixture::new("files-cycle");
        let v1 = f.setup(
            "v1",
            "1.0.0",
            &[
                ("Framecut.exe", "launcher 1"),
                ("app/framecut.exe", "app 1"),
                ("app/old.dll", "old"),
                ("app/same.dll", "same"),
            ],
        );
        let v2 = f.setup(
            "v2",
            "2.0.0",
            &[
                ("Framecut.exe", "launcher 2"),
                ("app/framecut.exe", "app 2"),
                ("app/same.dll", "same"),
                ("app/plugins/new.dll", "new"),
            ],
        );
        let root = f.dir.join("Prøgrams").join("Framecut 测试");
        let cache = CopyFile {
            path: layout::fixed(layout::SETUP_CACHE),
            from: v1.clone(),
        };

        let first = run(&root, &v1, std::slice::from_ref(&cache)).unwrap();
        assert_eq!(first.written.len(), 6, "{first:?}"); // four files, manifest, cached setup
        assert_eq!(
            fs::read(root.join("app").join("framecut.exe")).unwrap(),
            b"app 1"
        );
        assert_eq!(
            fs::read(layout::fixed(layout::SETUP_CACHE).under(&root)).unwrap(),
            fs::read(&v1).unwrap()
        );
        fs::write(root.join("notes.txt"), b"the user's own file").unwrap();

        // Repair from the cached setup: nothing to do while everything matches.
        let cached = layout::fixed(layout::SETUP_CACHE).under(&root);
        let cache_self = CopyFile {
            path: layout::fixed(layout::SETUP_CACHE),
            from: cached.clone(),
        };
        let repair = run(&root, &cached, std::slice::from_ref(&cache_self)).unwrap();
        assert!(repair.written.is_empty());
        assert_eq!(repair.unchanged, 6);
        // A damaged and a deleted file come back.
        fs::write(root.join("app").join("framecut.exe"), b"app X").unwrap();
        fs::remove_file(root.join("app").join("old.dll")).unwrap();
        let repair = run(&root, &cached, &[cache_self]).unwrap();
        let mut fixed: Vec<_> = repair.written.iter().map(|p| p.as_str()).collect();
        fixed.sort();
        assert_eq!(fixed, ["app/framecut.exe", "app/old.dll"]);
        assert_eq!(
            fs::read(root.join("app").join("framecut.exe")).unwrap(),
            b"app 1"
        );

        // Update: changed files replaced, unchanged left alone, stale removed, user file kept.
        let cache2 = CopyFile {
            path: layout::fixed(layout::SETUP_CACHE),
            from: v2.clone(),
        };
        let update = run(&root, &v2, &[cache2]).unwrap();
        assert_eq!(
            update
                .removed
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            ["app/old.dll"]
        );
        assert!(!root.join("app").join("old.dll").exists());
        assert_eq!(
            fs::read(root.join("app").join("plugins").join("new.dll")).unwrap(),
            b"new"
        );
        assert_eq!(fs::read(root.join("Framecut.exe")).unwrap(), b"launcher 2");
        assert!(!update.written.iter().any(|p| p.as_str() == "app/same.dll"));
        assert_eq!(Manifest::read(&root).unwrap().version, "2.0.0");
        assert_eq!(
            fs::read(root.join("notes.txt")).unwrap(),
            b"the user's own file"
        );
        assert!(!root.join(layout::STAGING).exists() && !root.join(layout::BACKUP).exists());

        // Uninstall: only our files go; the folder stays for the user's file.
        let removal = remove(&root, &Manifest::read(&root).unwrap());
        assert!(removal.failed.is_empty(), "{:?}", removal.failed);
        assert!(!removal.folder_removed);
        let left: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["notes.txt"]);
        fs::remove_file(root.join("notes.txt")).unwrap();
        let again = remove(
            &root,
            &Manifest {
                version: "2.0.0".into(),
                entries: vec![],
            },
        );
        assert!(again.folder_removed);
    }

    #[test]
    fn failed_swap_restores_the_old_version() {
        let f = Fixture::new("files-rollback");
        let v1 = f.setup("v1", "1.0.0", &[("a.txt", "one"), ("b/c.txt", "one")]);
        let v2 = f.setup("v2", "2.0.0", &[("a.txt", "two"), ("b/c.txt", "two")]);
        let root = f.dir.join("install");
        run(&root, &v1, &[]).unwrap();
        // A file where v2 needs a folder: its swap fails after a.txt was already replaced.
        fs::remove_dir_all(root.join("b")).unwrap();
        fs::write(root.join("b"), b"in the way").unwrap();
        assert!(run(&root, &v2, &[]).is_err());
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"one");
        assert_eq!(Manifest::read(&root).unwrap().version, "1.0.0");
        assert_eq!(fs::read(root.join("b")).unwrap(), b"in the way");
        assert!(!root.join(layout::STAGING).exists());
    }

    /// Every file under `dir` with its contents, sorted: proves a step left a folder alone.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for item in fs::read_dir(&d).unwrap() {
                let path = item.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.file_type().is_symlink() {
                    out.push((path, b"<link>".to_vec()));
                } else if meta.is_dir() {
                    stack.push(path);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    out.push((path, bytes));
                }
            }
        }
        out.sort();
        out
    }

    /// A link at `link` to the folder `target`: a junction on Windows (no privileges needed,
    /// the common kind there), a symbolic link elsewhere.
    fn dir_link(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Removes the link itself, never what it points to.
    fn remove_dir_link(link: &Path) {
        fs::remove_dir(link)
            .or_else(|_| fs::remove_file(link))
            .unwrap();
    }

    #[test]
    fn new_installations_go_only_into_folders_without_other_files() {
        let f = Fixture::new("files-foreign");
        let v1 = f.setup(
            "v1",
            "1.0.0",
            &[
                ("Framecut.exe", "launcher 1"),
                ("build.txt", "build record"),
                ("app/framecut.exe", "app 1"),
            ],
        );
        let payload = Payload::open(&v1).unwrap().unwrap();

        // A folder holding someone's files, among them one named like ours and folders named
        // almost like setup's work folders: refused, nothing written or removed.
        let docs = f.dir.join("Documents");
        fs::create_dir_all(docs.join(".setup-mine")).unwrap();
        fs::create_dir_all(docs.join(".setup-old-x")).unwrap();
        fs::write(docs.join("build.txt"), b"my notes").unwrap();
        fs::write(docs.join(".setup-mine").join("keep.txt"), b"keep").unwrap();
        fs::write(docs.join(".setup-old-x").join("keep.txt"), b"keep").unwrap();
        let before = snapshot(&docs);
        assert!(foreign_file(&docs, &payload.manifest()).is_some());
        let r = run(&docs, &v1, &[]);
        assert!(matches!(r, Err(Error::NotOurs(_))), "{r:?}");
        assert_eq!(snapshot(&docs), before);
        assert!(!docs.join(layout::STAGING).exists() && !docs.join("app").exists());

        // Only someone's file, named like one of ours: still refused, still theirs.
        let only = f.dir.join("only");
        fs::create_dir_all(&only).unwrap();
        fs::write(only.join("build.txt"), b"my notes").unwrap();
        let r = run(&only, &v1, &[]);
        assert!(
            matches!(&r, Err(Error::NotOurs(p)) if p.ends_with("build.txt")),
            "{r:?}"
        );
        assert_eq!(fs::read(only.join("build.txt")).unwrap(), b"my notes");
        assert_eq!(fs::read_dir(&only).unwrap().count(), 1);

        // Missing, empty, or holding what an interrupted run of this setup left: fine.
        assert_eq!(
            foreign_file(&f.dir.join("missing"), &payload.manifest()),
            None
        );
        let partial = f.dir.join("partial");
        fs::create_dir_all(partial.join("app")).unwrap();
        fs::create_dir_all(partial.join("licenses")).unwrap();
        fs::create_dir_all(partial.join(layout::STAGING).join("app")).unwrap();
        fs::write(partial.join(layout::STAGING).join("app").join("x"), b"half").unwrap();
        fs::write(partial.join("app").join("framecut.exe"), b"app 1").unwrap();
        assert_eq!(foreign_file(&partial, &payload.manifest()), None);
        run(&partial, &v1, &[]).unwrap();
        assert_eq!(
            fs::read(partial.join("build.txt")).unwrap(),
            b"build record"
        );
        assert!(!partial.join(layout::STAGING).exists());

        // A damaged manifest of ours doesn't stop a repair; someone's manifest.txt does.
        let manifest = partial.join(layout::MANIFEST);
        fs::write(
            &manifest,
            format!("{}\nversion 1.0.0\ngarbage\n", manifest::FORMAT),
        )
        .unwrap();
        assert!(Manifest::read(&partial).is_err());
        run(&partial, &v1, &[]).unwrap();
        assert_eq!(Manifest::read(&partial).unwrap().version, "1.0.0");
        let list = f.dir.join("list");
        fs::create_dir_all(&list).unwrap();
        fs::write(list.join("Manifest.txt"), b"shopping list").unwrap();
        assert!(matches!(run(&list, &v1, &[]), Err(Error::NotOurs(_))));
        assert_eq!(
            fs::read(list.join("Manifest.txt")).unwrap(),
            b"shopping list"
        );
    }

    #[test]
    fn updates_never_replace_files_the_installation_doesnt_list() {
        let f = Fixture::new("files-unlisted");
        let v1 = f.setup("v1", "1.0.0", &[("Framecut.exe", "launcher 1")]);
        let v2 = f.setup(
            "v2",
            "2.0.0",
            &[
                ("Framecut.exe", "launcher 2"),
                ("app/plugins/new.dll", "new"),
            ],
        );
        let root = f.dir.join("install");
        run(&root, &v1, &[]).unwrap();
        // Someone's file where the new version puts one of its own.
        let theirs = root.join("app").join("plugins").join("new.dll");
        fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        fs::write(&theirs, b"mine").unwrap();
        let r = run(&root, &v2, &[]);
        assert!(
            matches!(&r, Err(Error::NotOurs(p)) if *p == theirs),
            "{r:?}"
        );
        assert_eq!(fs::read(&theirs).unwrap(), b"mine");
        assert_eq!(fs::read(root.join("Framecut.exe")).unwrap(), b"launcher 1");
        assert_eq!(Manifest::read(&root).unwrap().version, "1.0.0");
        // A folder where the new version puts a file: also refused.
        fs::remove_file(&theirs).unwrap();
        fs::create_dir(&theirs).unwrap();
        fs::write(theirs.join("inside.txt"), b"mine").unwrap();
        assert!(matches!(run(&root, &v2, &[]), Err(Error::NotOurs(_))));
        assert_eq!(fs::read(theirs.join("inside.txt")).unwrap(), b"mine");
        // Moved away, the update goes through.
        fs::remove_dir_all(&theirs).unwrap();
        run(&root, &v2, &[]).unwrap();
        assert_eq!(fs::read(&theirs).unwrap(), b"new");
    }

    #[test]
    fn only_setups_own_work_folders_are_removed() {
        let f = Fixture::new("files-work");
        let v1 = f.setup("v1", "1.0.0", &[("Framecut.exe", "launcher 1")]);
        let root = f.dir.join("install");
        run(&root, &v1, &[]).unwrap();
        for name in [".setup-mine", ".setup-old-x", ".setup-"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("keep.txt"), b"keep").unwrap();
        }
        fs::create_dir_all(root.join(".setup-old-3").join("app")).unwrap();
        fs::write(root.join(".setup-old-3").join("app").join("x.dll"), b"old").unwrap();
        run(&root, &v1, &[]).unwrap();
        assert!(!root.join(".setup-old-3").exists());
        let removal = remove(&root, &Manifest::read(&root).unwrap());
        assert!(removal.failed.is_empty(), "{:?}", removal.failed);
        assert!(!removal.folder_removed);
        for name in [".setup-mine", ".setup-old-x", ".setup-"] {
            assert_eq!(fs::read(root.join(name).join("keep.txt")).unwrap(), b"keep");
        }
    }

    #[test]
    fn links_inside_the_installation_are_never_followed() {
        let f = Fixture::new("files-links");
        let v1 = f.setup(
            "v1",
            "1.0.0",
            &[("Framecut.exe", "launcher 1"), ("app/old.dll", "old")],
        );
        let v2 = f.setup(
            "v2",
            "2.0.0",
            &[("Framecut.exe", "launcher 2"), ("app/new.dll", "new")],
        );
        let root = f.dir.join("install");
        run(&root, &v1, &[]).unwrap();
        // Someone else's folder, holding files named like ours, linked in place of `app`.
        let elsewhere = f.dir.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("old.dll"), b"theirs").unwrap();
        fs::write(elsewhere.join("new.dll"), b"theirs too").unwrap();
        fs::remove_dir_all(root.join("app")).unwrap();
        dir_link(&elsewhere, &root.join("app"));
        // ...and a link named like setup's staging folder.
        let other = f.dir.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("keep.txt"), b"keep").unwrap();
        dir_link(&other, &root.join(layout::STAGING));
        let theirs = snapshot(&elsewhere);
        let others = snapshot(&other);

        let r = run(&root, &v2, &[]);
        assert!(
            matches!(&r, Err(Error::Link(p)) if *p == root.join("app")),
            "{r:?}"
        );
        assert_eq!(snapshot(&elsewhere), theirs);
        assert_eq!(snapshot(&other), others);
        assert!(
            !is_link(&root.join(layout::STAGING)),
            "the link itself goes"
        );
        assert_eq!(fs::read(root.join("Framecut.exe")).unwrap(), b"launcher 1");

        let removal = remove(&root, &Manifest::read(&root).unwrap());
        let failed: Vec<_> = removal.failed.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(failed, ["app/old.dll"]);
        assert_eq!(snapshot(&elsewhere), theirs);
        assert!(is_link(&root.join("app")) && !removal.folder_removed);
        assert!(!root.join("Framecut.exe").exists());
        remove_dir_link(&root.join("app"));
        assert_eq!(snapshot(&elsewhere), theirs);
    }

    thread_local! {
        /// Changes to installed files this thread may still make before the power fails.
        static CHANGES_LEFT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    struct PowerCut;

    /// Called before every change to an installed file: ends the run there, as it stands, when
    /// a test wants the power to fail.
    pub(super) fn power_may_fail() {
        match CHANGES_LEFT.get() {
            Some(0) => std::panic::resume_unwind(Box::new(PowerCut)),
            Some(n) => CHANGES_LEFT.set(Some(n - 1)),
            None => {}
        }
    }

    /// Runs `work` until it has made `changes` changes. False when it needed no more.
    fn cut_off_after(changes: usize, work: impl FnOnce()) -> bool {
        CHANGES_LEFT.set(Some(changes));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        CHANGES_LEFT.set(None);
        match result {
            Ok(()) => false,
            Err(e) if e.is::<PowerCut>() => true,
            Err(e) => std::panic::resume_unwind(e),
        }
    }

    /// The power fails at every step of a first installation, an update and an uninstall. Then
    /// any setup (that one, the next version's, the one kept for repairs) still installs
    /// exactly its version, and an uninstall removes everything but the user's file.
    #[test]
    fn a_run_cut_off_anywhere_leaves_nothing_a_later_one_cant_handle() {
        let f = Fixture::new("files-power");
        let version = |n: &str, dlls: &[&str]| {
            let owned: Vec<(String, String)> = ["Framecut.exe", "app/framecut.exe"]
                .iter()
                .chain(dlls)
                .map(|p| (p.to_string(), format!("{p} of {n}")))
                .chain([("app/same.dll".to_string(), "same".to_string())])
                .collect();
            let files: Vec<(&str, &str)> = owned
                .iter()
                .map(|(p, c)| (p.as_str(), c.as_str()))
                .collect();
            f.setup(&format!("v{n}"), &format!("{n}.0.0"), &files)
        };
        let setups = [
            version("1", &["app/codec-1.dll", "old/only-1.txt"]),
            version("2", &["app/codec-2.dll", "app/plugins/new.dll"]),
            version("3", &["app/codec-2.dll", "app/plugins/new.dll"]),
        ];
        let cache = |from: &Path| CopyFile {
            path: layout::fixed(layout::SETUP_CACHE),
            from: from.to_path_buf(),
        };
        let root = f.dir.join("install");
        let cached = layout::fixed(layout::SETUP_CACHE).under(&root);
        // What an installation of a setup holds, besides the user's file.
        let expected: Vec<_> = setups
            .iter()
            .map(|setup| {
                run(&root, setup, &[cache(setup)]).unwrap();
                let held = snapshot(&root);
                fs::remove_dir_all(&root).unwrap();
                held
            })
            .collect();
        let notes = (root.join("notes.txt"), b"mine".to_vec());
        let with_notes = |held: &[(PathBuf, Vec<u8>)]| {
            let mut all = held.to_vec();
            all.push(notes.clone());
            all.sort();
            all
        };

        #[derive(Clone, Copy, Debug)]
        enum Then {
            Setup(usize),
            Repair,
            Uninstall,
        }
        for update in [false, true] {
            for then in [
                Then::Setup(0),
                Then::Setup(1),
                Then::Setup(2),
                Then::Repair,
                Then::Uninstall,
            ] {
                for changes in 0.. {
                    let _ = fs::remove_dir_all(&root);
                    if update {
                        run(&root, &setups[0], &[cache(&setups[0])]).unwrap();
                        fs::write(&notes.0, &notes.1).unwrap();
                    }
                    let cut = cut_off_after(changes, || {
                        run(&root, &setups[1], &[cache(&setups[1])]).unwrap();
                    });
                    let what = format!("update {update}, cut off after {changes}, then {then:?}");
                    let installed = match then {
                        Then::Setup(i) => {
                            run(&root, &setups[i], &[cache(&setups[i])])
                                .unwrap_or_else(|e| panic!("{what}: {e}"));
                            Some(i)
                        }
                        Then::Repair => {
                            // Not there yet, or just being replaced: the launcher doesn't offer it.
                            let Ok(kept) = fs::read(&cached) else {
                                assert!(cut, "{what}");
                                continue;
                            };
                            run(&root, &cached, &[cache(&cached)])
                                .unwrap_or_else(|e| panic!("{what}: {e}"));
                            setups.iter().position(|s| fs::read(s).unwrap() == kept)
                        }
                        Then::Uninstall => {
                            if let Ok(manifest) = Manifest::read(&root) {
                                let removal = remove(&root, &manifest);
                                assert!(removal.failed.is_empty(), "{what}: {:?}", removal.failed);
                                let left = if root.exists() {
                                    snapshot(&root)
                                } else {
                                    vec![]
                                };
                                let theirs = if update { vec![notes.clone()] } else { vec![] };
                                assert_eq!(left, theirs, "{what}");
                            } else {
                                assert!(!update && cut, "{what}: no manifest");
                            }
                            None
                        }
                    };
                    if let Some(i) = installed {
                        let should = if update {
                            with_notes(&expected[i])
                        } else {
                            expected[i].clone()
                        };
                        let paths = |held: &[(PathBuf, Vec<u8>)]| {
                            held.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>()
                        };
                        let held = snapshot(&root);
                        assert_eq!(paths(&held), paths(&should), "{what}");
                        assert!(held == should, "{what}: contents differ");
                    }
                    if !cut {
                        break;
                    }
                }
            }
        }

        // An uninstall cut off: run again, or a setup, and nothing of it is left behind.
        for changes in 0.. {
            let _ = fs::remove_dir_all(&root);
            run(&root, &setups[0], &[cache(&setups[0])]).unwrap();
            let manifest = Manifest::read(&root).unwrap();
            if !cut_off_after(changes, || drop(remove(&root, &manifest))) {
                assert!(!root.exists());
                break;
            }
            let manifest = Manifest::read(&root).expect("the manifest goes last");
            assert!(remove(&root, &manifest).folder_removed, "after {changes}");
        }
    }

    /// A virus scanner that looks at a program just written keeps others from renaming it for a
    /// moment.
    #[cfg(windows)]
    #[test]
    fn a_file_held_for_a_moment_doesnt_stop_setup() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let f = Fixture::new("files-held");
        let v1 = f.setup("v1", "1.0.0", &[("a.exe", "one"), ("b.dll", "one")]);
        let v2 = f.setup("v2", "2.0.0", &[("a.exe", "two"), ("b.dll", "two")]);
        let root = f.dir.join("install");
        run(&root, &v1, &[]).unwrap();
        let hold = |name: &str| {
            let file = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(root.join(name))
                .unwrap();
            assert!(fs::rename(root.join(name), root.join("other")).is_err());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                drop(file);
            })
        };
        let scanner = hold("b.dll");
        run(&root, &v2, &[]).unwrap();
        scanner.join().unwrap();
        assert_eq!(fs::read(root.join("b.dll")).unwrap(), b"two");
        let scanner = hold("a.exe");
        let removal = remove(&root, &Manifest::read(&root).unwrap());
        scanner.join().unwrap();
        assert!(removal.failed.is_empty(), "{:?}", removal.failed);
        assert!(removal.folder_removed);
    }

    #[test]
    fn undo_reports_moves_it_couldnt_undo() {
        let f = Fixture::new("files-undo");
        let (a, b) = (f.dir.join("a"), f.dir.join("b"));
        fs::write(&b, b"moved").unwrap();
        assert!(undo(&[(a.clone(), b.clone())]));
        assert_eq!(fs::read(&a).unwrap(), b"moved");
        assert!(!undo(&[(b.clone(), f.dir.join("gone"))]));
    }

    #[test]
    fn cancel_changes_nothing() {
        let f = Fixture::new("files-cancel");
        let v1 = f.setup("v1", "1.0.0", &[("a.txt", "one")]);
        let root = f.dir.join("install");
        let payload = Payload::open(&v1).unwrap().unwrap();
        let r = install(&root, &payload, &[], &|| true, &mut |_| {});
        assert!(matches!(r, Err(Error::Cancelled)));
        assert!(!root.join("a.txt").exists() && !root.join(layout::STAGING).exists());
    }

    #[test]
    fn long_paths_are_reported() {
        let manifest = Manifest {
            version: "1".into(),
            entries: vec![manifest::Entry {
                path: RelPath::new("app/x.dll").unwrap(),
                size: 0,
                sha256: [0; 32],
            }],
        };
        let short = PathBuf::from("C:/Users/u/AppData/Local/Programs/Framecut");
        assert!(too_long(&short, &manifest).is_empty());
        let long = PathBuf::from(format!("C:/{}", "d".repeat(250)));
        let found = too_long(&long, &manifest);
        assert_eq!(found.len(), 2, "app/x.dll and the cached setup");
    }
}
