//! Finding media in folders.
//!
//! Extensions only decide what is worth *trying*; the provider's probe decides what a file
//! is. A `.mov` that turns out to hold nothing playable is skipped after probing, and with
//! [`DiscoveryHints::probe_unknown`] files with other extensions are tried too.
//!
//! Camera proxies live in a subfolder next to their originals (`Proxy/` by default) under
//! the same file name, or the same stem with another extension. They are paired with their
//! originals, never imported as clips of their own.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::file::FileStamp;

/// What discovery looks at. The defaults cover common camera and phone footage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryHints {
    /// Lowercase extensions worth probing.
    pub media_extensions: Vec<String>,
    /// Subfolder names (case-insensitive) that hold camera proxies.
    pub proxy_dirs: Vec<String>,
    /// Also probe files whose extension is missing or not listed.
    pub probe_unknown: bool,
}

impl Default for DiscoveryHints {
    fn default() -> Self {
        let ext = [
            // Video containers.
            "mov", "mp4", "m4v", "mxf", "mkv", "webm", "avi", "mts", "m2ts", "ts", "mpg", "mpeg",
            "3gp", // Audio.
            "wav", "aif", "aiff", "mp3", "m4a", "aac", "flac", "ogg", "opus",
        ];
        DiscoveryHints {
            media_extensions: ext.iter().map(|e| e.to_string()).collect(),
            proxy_dirs: vec!["Proxy".into()],
            probe_unknown: false,
        }
    }
}

impl DiscoveryHints {
    /// Whether to probe this file.
    pub fn is_candidate(&self, path: &Path) -> bool {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else {
            return false;
        };
        // Hidden files, including the `._name` resource forks some file systems leave next
        // to every clip.
        if name.starts_with('.') {
            return false;
        }
        match path.extension() {
            Some(ext) => {
                if self.probe_unknown {
                    return true;
                }
                let ext = ext.to_string_lossy();
                self.media_extensions
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(&ext))
            }
            None => self.probe_unknown,
        }
    }

    pub fn is_proxy_dir(&self, name: &str) -> bool {
        self.proxy_dirs.iter().any(|d| d.eq_ignore_ascii_case(name))
    }
}

/// An original and the proxy found for it, with directory-entry stamps when available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    pub original: PathBuf,
    pub original_stamp: Option<FileStamp>,
    pub proxy: Option<PathBuf>,
    pub proxy_stamp: Option<FileStamp>,
}

#[derive(Debug)]
pub(crate) enum WalkItem {
    Clip(Found),
    /// A file in a proxy folder whose original is not here.
    OrphanProxy(PathBuf),
    /// Not a media candidate.
    Ignored,
    /// A folder that could not be read.
    Unreadable(PathBuf, std::io::Error),
}

fn stem_key(path: &Path) -> Option<String> {
    path.file_stem().map(|s| s.to_string_lossy().to_lowercase())
}

/// What a directory entry is. Symbolic links to files count as files (without reusing the
/// link's own metadata); links to folders are never followed, so a link loop cannot trap a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File(Option<FileStamp>),
    Dir,
    Other,
}

fn entry_kind(entry: &std::fs::DirEntry) -> EntryKind {
    match entry.file_type() {
        Ok(t) if t.is_dir() => EntryKind::Dir,
        Ok(t) if t.is_file() => {
            let stamp = entry.metadata().ok().map(|m| FileStamp::from_metadata(&m));
            EntryKind::File(stamp)
        }
        Ok(t) if t.is_symlink() => {
            if let Ok(meta) = std::fs::metadata(entry.path())
                && meta.is_file()
            {
                EntryKind::File(Some(FileStamp::from_metadata(&meta)))
            } else {
                EntryKind::Other
            }
        }
        _ => EntryKind::Other,
    }
}

struct DirFile {
    path: PathBuf,
    stamp: Option<FileStamp>,
}

/// Media candidates in a proxy folder, indexed into a slice by exact name and lowercase stem.
struct ProxyIndex {
    by_name: HashMap<OsString, usize>,
    by_stem: HashMap<String, Vec<usize>>,
}

impl ProxyIndex {
    fn new(files: &[DirFile]) -> ProxyIndex {
        let mut by_name = HashMap::with_capacity(files.len());
        let mut by_stem: HashMap<String, Vec<usize>> = HashMap::with_capacity(files.len());
        for (i, f) in files.iter().enumerate() {
            if let Some(stem) = stem_key(&f.path) {
                by_stem.entry(stem).or_default().push(i);
            }
            if let Some(name) = f.path.file_name() {
                by_name.insert(name.to_os_string(), i);
            }
        }
        ProxyIndex { by_name, by_stem }
    }

    /// The index of the proxy with the original's file name, else the only proxy with its
    /// stem. `stem_unique` says whether the original is the only candidate original with that
    /// stem: `A.mov` and `A.wav` next to each other must not both claim `Proxy/A.mp4`.
    fn find(&self, original: &Path, stem_unique: bool) -> Option<usize> {
        if let Some(&idx) = original.file_name().and_then(|n| self.by_name.get(n)) {
            return Some(idx);
        }
        if !stem_unique {
            return None;
        }
        match stem_key(original).and_then(|s| self.by_stem.get(&s)) {
            Some(list) if list.len() == 1 => list.first().copied(),
            _ => None,
        }
    }
}

/// The media candidates of `dir` and the candidates in its proxy folders.
fn list_dir_with_proxies(dir: &Path, hints: &DiscoveryHints) -> (Vec<DirFile>, Vec<DirFile>) {
    let (mut files, mut proxies) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry_kind(&entry) {
            EntryKind::Dir if hints.is_proxy_dir(&entry.file_name().to_string_lossy()) => {
                proxies.extend(list_files(&entry.path()));
            }
            EntryKind::File(stamp) => files.push(DirFile {
                path: entry.path(),
                stamp,
            }),
            _ => {}
        }
    }
    files.retain(|f| hints.is_candidate(&f.path));
    proxies.retain(|f| hints.is_candidate(&f.path));
    files.sort_by(|a, b| a.path.cmp(&b.path));
    (files, proxies)
}

/// Lowercase stems that more than one of `files` share.
fn shared_stems<'a>(files: impl Iterator<Item = &'a Path>) -> std::collections::HashSet<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for f in files {
        if let Some(s) = stem_key(f) {
            *counts.entry(s).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .filter(|&(_, n)| n > 1)
        .map(|(s, _)| s)
        .collect()
}

fn stem_unique(original: &Path, shared: &std::collections::HashSet<String>) -> bool {
    if shared.is_empty() {
        return true;
    }
    stem_key(original).is_none_or(|s| !shared.contains(&s))
}

/// One folder's media candidates and the candidates in its proxy folders.
struct Folder {
    files: Vec<DirFile>,
    proxies: Vec<DirFile>,
    index: ProxyIndex,
    shared: std::collections::HashSet<String>,
}

/// Pairs single files with what lies next to them, choosing exactly as a folder walk would.
/// Each folder is listed and its proxies indexed once however many of its files are asked
/// about: importing a thousand files picked from one card must not list the card a thousand
/// times, nor opening a project with them.
pub(crate) struct Neighbors<'a> {
    hints: &'a DiscoveryHints,
    folders: HashMap<PathBuf, Folder>,
}

impl<'a> Neighbors<'a> {
    pub fn new(hints: &'a DiscoveryHints) -> Neighbors<'a> {
        Neighbors {
            hints,
            folders: HashMap::new(),
        }
    }

    fn folder(&mut self, dir: &Path) -> &Folder {
        if !self.folders.contains_key(dir) {
            let (files, proxies) = list_dir_with_proxies(dir, self.hints);
            let shared = shared_stems(files.iter().map(|f| f.path.as_path()));
            self.folders.insert(
                dir.to_path_buf(),
                Folder {
                    files,
                    index: ProxyIndex::new(&proxies),
                    proxies,
                    shared,
                },
            );
        }
        &self.folders[dir]
    }

    /// The proxy for one original: `<dir>/<proxy dir>/<same name or stem>`.
    pub fn proxy_for(&mut self, original: &Path) -> Option<PathBuf> {
        let folder = self.folder(original.parent()?);
        let unique = stem_unique(original, &folder.shared);
        (folder.index.find(original, unique)).map(|i| folder.proxies[i].path.clone())
    }

    /// When `file` sits in a proxy folder, the original next to that folder that it is the
    /// proxy of. Lets an import of a proxy file import its original instead.
    pub fn original_for_proxy(&mut self, file: &Path) -> Option<PathBuf> {
        let proxy_dir = file.parent()?;
        if !self
            .hints
            .is_proxy_dir(&proxy_dir.file_name()?.to_string_lossy())
        {
            return None;
        }
        let stem = stem_key(file);
        let folder = self.folder(proxy_dir.parent()?);
        folder
            .files
            .iter()
            .filter(|f| f.path.file_name() == file.file_name() || stem_key(&f.path) == stem)
            .find(|f| {
                (folder.index)
                    .find(&f.path, stem_unique(&f.path, &folder.shared))
                    .is_some_and(|i| folder.proxies[i].path == file)
            })
            .map(|f| f.path.clone())
    }
}

fn list_files(dir: &Path) -> Vec<DirFile> {
    let mut files: Vec<DirFile> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| match entry_kind(&e) {
            EntryKind::File(stamp) => Some(DirFile {
                path: e.path(),
                stamp,
            }),
            _ => None,
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

/// Walks `folder`, one directory at a time in name order, reporting each original with its
/// proxy as soon as its directory has been listed. Symbolic links to files are read;
/// links to folders are not followed, so a link loop cannot trap the walk.
pub(crate) fn walk(
    folder: &Path,
    hints: &DiscoveryHints,
    recursive: bool,
    cancelled: &AtomicBool,
    emit: &mut dyn FnMut(WalkItem),
) {
    let mut pending = vec![folder.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                emit(WalkItem::Unreadable(dir, e));
                continue;
            }
        };
        let mut files: Vec<(DirFile, bool)> = Vec::new();
        let mut subdirs = Vec::new();
        let mut proxy_files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            match entry_kind(&entry) {
                EntryKind::Dir => {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if hints.is_proxy_dir(&name) {
                        proxy_files.extend(list_files(&path));
                    } else if recursive && !name.starts_with('.') {
                        subdirs.push(path);
                    }
                }
                EntryKind::File(stamp) => {
                    let is_cand = hints.is_candidate(&path);
                    files.push((DirFile { path, stamp }, is_cand));
                }
                EntryKind::Other => {}
            }
        }
        files.sort_by(|a, b| a.0.path.cmp(&b.0.path));
        proxy_files.retain(|p| hints.is_candidate(&p.path));
        let shared = shared_stems(
            files
                .iter()
                .filter(|(_, cand)| *cand)
                .map(|(f, _)| f.path.as_path()),
        );
        let index = ProxyIndex::new(&proxy_files);
        let mut claimed = vec![false; proxy_files.len()];
        for (file, is_cand) in files {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            if !is_cand {
                emit(WalkItem::Ignored);
                continue;
            }
            let proxy_idx = index.find(&file.path, stem_unique(&file.path, &shared));
            let (proxy, proxy_stamp) = match proxy_idx {
                Some(idx) => {
                    claimed[idx] = true;
                    (Some(proxy_files[idx].path.clone()), proxy_files[idx].stamp)
                }
                None => (None, None),
            };
            emit(WalkItem::Clip(Found {
                original: file.path,
                original_stamp: file.stamp,
                proxy,
                proxy_stamp,
            }));
        }
        for (p, was_claimed) in proxy_files.into_iter().zip(claimed) {
            if !was_claimed {
                emit(WalkItem::OrphanProxy(p.path));
            }
        }
        // Depth-first in name order: pop takes the last pushed, so push in reverse.
        subdirs.sort();
        pending.extend(subdirs.into_iter().rev());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_are_hints() {
        let hints = DiscoveryHints::default();
        assert!(hints.is_candidate(Path::new("/a/A001_06150832_C075.MOV")));
        assert!(hints.is_candidate(Path::new("/a/song.flac")));
        assert!(!hints.is_candidate(Path::new("/a/notes.txt")));
        assert!(!hints.is_candidate(Path::new("/a/._A001_06150832_C075.mov")));
        assert!(!hints.is_candidate(Path::new("/a/README")));
        let all = DiscoveryHints {
            probe_unknown: true,
            ..DiscoveryHints::default()
        };
        assert!(all.is_candidate(Path::new("/a/README")));
        assert!(all.is_candidate(Path::new("/a/clip.weird")));
        assert!(hints.is_proxy_dir("proxy") && hints.is_proxy_dir("Proxy"));
    }

    #[test]
    fn proxies_match_by_name_then_unambiguous_stem() {
        let files: Vec<DirFile> = [
            "/a/Proxy/A001_C001.mov",
            "/a/Proxy/A001_C002.mp4",
            "/a/Proxy/A001_C003.mov",
            "/a/Proxy/A001_C003.mp4",
        ]
        .into_iter()
        .map(|p| DirFile {
            path: PathBuf::from(p),
            stamp: None,
        })
        .collect();
        let index = ProxyIndex::new(&files);
        let found = |p: &str, unique: bool| {
            index
                .find(Path::new(p), unique)
                .map(|i| files[i].path.as_path())
        };
        assert_eq!(
            found("/a/A001_C001.mov", true),
            Some(Path::new("/a/Proxy/A001_C001.mov"))
        );
        assert_eq!(
            found("/a/A001_C002.braw", true),
            Some(Path::new("/a/Proxy/A001_C002.mp4"))
        );
        assert_eq!(found("/a/A001_C003.braw", true), None);
        assert_eq!(found("/a/A001_C009.mov", true), None);
        // Two originals sharing a stem: only an exact name claims the proxy.
        assert_eq!(found("/a/A001_C002.braw", false), None);
        assert_eq!(
            found("/a/A001_C001.mov", false),
            Some(Path::new("/a/Proxy/A001_C001.mov"))
        );
    }

    #[test]
    fn a_folder_is_listed_once_for_all_its_files() {
        let dir = std::env::temp_dir().join(format!("fc-catalog-near-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Proxy")).unwrap();
        let touch = |rel: &str| {
            let p = dir.join(rel);
            std::fs::write(&p, b"").unwrap();
            p
        };
        let (a, b) = (touch("A.mov"), touch("B.mov"));
        let pa = touch("Proxy/A.mov");
        let hints = DiscoveryHints::default();
        let mut near = Neighbors::new(&hints);
        assert_eq!(near.proxy_for(&a), Some(pa.clone()));
        // Written after the listing: a second listing of the folder would find it.
        let pb = touch("Proxy/B.mov");
        assert_eq!(near.proxy_for(&b), None);
        assert_eq!(near.original_for_proxy(&pa), Some(a));
        assert_eq!(Neighbors::new(&hints).proxy_for(&b), Some(pb));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_stems_are_case_insensitive() {
        let files = [
            PathBuf::from("/a/A.mov"),
            PathBuf::from("/a/a.WAV"),
            PathBuf::from("/a/B.mov"),
        ];
        let shared = shared_stems(files.iter().map(PathBuf::as_path));
        assert!(!stem_unique(&files[0], &shared));
        assert!(stem_unique(&files[2], &shared));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_do_not_hide_media() {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"clip\xff.mov");
        assert!(DiscoveryHints::default().is_candidate(&Path::new("/a").join(name)));
    }
}
