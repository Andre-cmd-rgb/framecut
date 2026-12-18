//! Putting a version's files in place and taking them away again.
//!
//! [`install`] unpacks everything that differs into a staging folder first, then swaps file by
//! file: the old file moves into a backup folder and the new one takes its place. If any move
//! fails, the moves are undone in reverse order, so the folder holds either the old version or
//! the new one, never a mix. Files that already match (a repair of an intact file, a DLL an
//! update didn't change) are left alone. Files of the old version the new one no longer has are
//! removed; anything else in the folder (a user's own files) is never touched.
//!
//! Renaming works even for a running executable, but the caller still asks the user to close
//! Framecut first (see `win::is_in_use`): a running old version next to new DLLs is no state to
//! leave anyone in.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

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
    fs::create_dir_all(root).map_err(io_err(root))?;
    let leftovers = remove_work_folders(root);
    let staging = layout::fixed(layout::STAGING).under(root);
    let backup = backup_folder(root);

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

    // The old version's files the new one no longer has.
    let new_keys: HashSet<String> = payload
        .files
        .iter()
        .map(|f| f.entry.path.key())
        .chain(copies.iter().map(|c| c.path.key()))
        .collect();
    let stale: Vec<RelPath> = match Manifest::read(root) {
        Ok(old) => old
            .entries
            .into_iter()
            .map(|e| e.path)
            .filter(|p| !new_keys.contains(&p.key()))
            .collect(),
        Err(_) => Vec::new(),
    };

    // Swap. Every step is a rename recorded in `journal`, undone in reverse on failure.
    let mut journal: Vec<(PathBuf, PathBuf)> = Vec::new();
    if let Err(e) = swap(root, &staging, &backup, &todo, &stale, &mut journal) {
        for (from, to) in journal.iter().rev() {
            let _ = fs::rename(to, from);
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
                progress(w.size);
            }
        }
    }
    Ok(())
}

/// Moves the staged files into `root` (the files they replace into `backup`) and the stale
/// files into `backup`, recording every rename in `journal`.
fn swap(
    root: &Path,
    staging: &Path,
    backup: &Path,
    todo: &[Work],
    stale: &[RelPath],
    journal: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), Error> {
    for w in todo {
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
    Ok(())
}

/// A backup folder that doesn't exist yet (`.setup-old`, or `.setup-old-2` when a file in the
/// previous one is still in use).
fn backup_folder(root: &Path) -> PathBuf {
    let base = layout::fixed(layout::BACKUP).under(root);
    if !base.exists() {
        return base;
    }
    (2..)
        .map(|n| root.join(format!("{}-{n}", layout::BACKUP)))
        .find(|p| !p.exists())
        .expect("unbounded")
}

/// Removes staging and backup folders a previous run left (`.setup-*`); returns those that
/// are still there.
fn remove_work_folders(root: &Path) -> Vec<PathBuf> {
    let mut left = Vec::new();
    let Ok(items) = fs::read_dir(root) else {
        return left;
    };
    for item in items.flatten() {
        let name = item.file_name();
        let is_ours = name.to_str().is_some_and(|n| n.starts_with(".setup-"));
        if is_ours
            && item.file_type().is_ok_and(|t| t.is_dir())
            && fs::remove_dir_all(item.path()).is_err()
        {
            left.push(item.path());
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
    fs::rename(from, to).map_err(io_err(from))?;
    journal.push((from.to_path_buf(), to.to_path_buf()));
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => false,
    }
}

/// Removes the now-empty folders above `path` inside `root` (never `root` itself).
fn remove_empty_parents(root: &Path, path: &RelPath) {
    for dir in path.parents() {
        if fs::remove_dir(
            RelPath::new(dir)
                .expect("parent of a valid path")
                .under(root),
        )
        .is_err()
        {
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
/// then every folder that became empty, up to and including `root`. Nothing else.
pub fn remove(root: &Path, manifest: &Manifest) -> Removal {
    let mut out = Removal::default();
    let mut paths: Vec<RelPath> = manifest.entries.iter().map(|e| e.path.clone()).collect();
    paths.push(layout::fixed(layout::MANIFEST));
    paths.push(layout::fixed(layout::SETUP_CACHE));
    for path in &paths {
        match fs::remove_file(path.under(root)) {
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
        let _ = fs::remove_dir(
            RelPath::new(dir)
                .expect("parent of a valid path")
                .under(root),
        );
    }
    out.folder_removed = fs::remove_dir(root).is_ok() || !root.exists();
    out
}

#[cfg(test)]
mod tests {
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
