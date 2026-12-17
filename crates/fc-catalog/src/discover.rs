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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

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
                let ext = ext.to_string_lossy().to_ascii_lowercase();
                self.media_extensions.contains(&ext) || self.probe_unknown
            }
            None => self.probe_unknown,
        }
    }

    pub fn is_proxy_dir(&self, name: &str) -> bool {
        self.proxy_dirs.iter().any(|d| d.eq_ignore_ascii_case(name))
    }
}

/// An original and the proxy found for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    pub original: PathBuf,
    pub proxy: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalkItem {
    Clip(Found),
    /// A file in a proxy folder whose original is not here.
    OrphanProxy(PathBuf),
    /// Not a media candidate.
    Ignored(PathBuf),
    /// A folder that could not be read.
    Unreadable(PathBuf, String),
}

fn stem_key(path: &Path) -> Option<String> {
    path.file_stem().map(|s| s.to_string_lossy().to_lowercase())
}

/// What a directory entry is. Symbolic links to files count as files; links to folders are
/// never followed, so a link loop cannot trap a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
    Other,
}

fn entry_kind(entry: &std::fs::DirEntry) -> EntryKind {
    match entry.file_type() {
        Ok(t) if t.is_dir() => EntryKind::Dir,
        Ok(t) if t.is_file() => EntryKind::File,
        Ok(t) if t.is_symlink() && std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file()) => {
            EntryKind::File
        }
        _ => EntryKind::Other,
    }
}

/// Media candidates in a proxy folder, by exact name and by lowercase stem.
struct ProxyIndex {
    by_name: HashMap<std::ffi::OsString, PathBuf>,
    by_stem: HashMap<String, Vec<PathBuf>>,
}

impl ProxyIndex {
    fn new(files: Vec<PathBuf>) -> ProxyIndex {
        let mut by_name = HashMap::new();
        let mut by_stem: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for f in files {
            if let Some(stem) = stem_key(&f) {
                by_stem.entry(stem).or_default().push(f.clone());
            }
            if let Some(name) = f.file_name() {
                by_name.insert(name.to_os_string(), f);
            }
        }
        ProxyIndex { by_name, by_stem }
    }

    /// The proxy with the original's file name, else the only proxy with its stem.
    /// `stem_unique` says whether the original is the only candidate original with that stem:
    /// `A.mov` and `A.wav` next to each other must not both claim `Proxy/A.mp4`.
    fn find(&self, original: &Path, stem_unique: bool) -> Option<&PathBuf> {
        if let Some(p) = original.file_name().and_then(|n| self.by_name.get(n)) {
            return Some(p);
        }
        if !stem_unique {
            return None;
        }
        match stem_key(original).and_then(|s| self.by_stem.get(&s)) {
            Some(list) if list.len() == 1 => list.first(),
            _ => None,
        }
    }
}

/// The media candidates of `dir` and the candidates in its proxy folders.
fn list_dir_with_proxies(dir: &Path, hints: &DiscoveryHints) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut files, mut proxies) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry_kind(&entry) {
            EntryKind::Dir if hints.is_proxy_dir(&entry.file_name().to_string_lossy()) => {
                proxies.extend(list_files(&entry.path()));
            }
            EntryKind::File => files.push(entry.path()),
            _ => {}
        }
    }
    files.retain(|f| hints.is_candidate(f));
    proxies.retain(|f| hints.is_candidate(f));
    files.sort();
    (files, proxies)
}

/// Lowercase stems that more than one of `files` share.
fn shared_stems(files: &[PathBuf]) -> std::collections::HashSet<String> {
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
    stem_key(original).is_none_or(|s| !shared.contains(&s))
}

/// The proxy for one original: `<dir>/<proxy dir>/<same name or stem>`, chosen exactly as a
/// folder walk would.
pub(crate) fn proxy_for(original: &Path, hints: &DiscoveryHints) -> Option<PathBuf> {
    let (files, proxies) = list_dir_with_proxies(original.parent()?, hints);
    let shared = shared_stems(&files);
    ProxyIndex::new(proxies)
        .find(original, stem_unique(original, &shared))
        .cloned()
}

/// When `file` sits in a proxy folder, the original next to that folder that it is the
/// proxy of. Lets an import of a proxy file import its original instead.
pub(crate) fn original_for_proxy(file: &Path, hints: &DiscoveryHints) -> Option<PathBuf> {
    let proxy_dir = file.parent()?;
    if !hints.is_proxy_dir(&proxy_dir.file_name()?.to_string_lossy()) {
        return None;
    }
    let (files, _) = list_dir_with_proxies(proxy_dir.parent()?, hints);
    let stem = stem_key(file);
    files
        .into_iter()
        .filter(|f| f.file_name() == file.file_name() || stem_key(f) == stem)
        .find(|f| proxy_for(f, hints).as_deref() == Some(file))
}

fn list_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| entry_kind(e) == EntryKind::File)
        .map(|e| e.path())
        .collect();
    files.sort();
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
                emit(WalkItem::Unreadable(dir, e.to_string()));
                continue;
            }
        };
        let mut files = Vec::new();
        let mut subdirs = Vec::new();
        let mut proxy_files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            match entry_kind(&entry) {
                EntryKind::Dir if hints.is_proxy_dir(&name) => {
                    proxy_files.extend(list_files(&path));
                }
                EntryKind::Dir if recursive && !name.starts_with('.') => subdirs.push(path),
                EntryKind::File => files.push(path),
                _ => {}
            }
        }
        files.sort();
        proxy_files.retain(|p| hints.is_candidate(p));
        let candidates: Vec<PathBuf> = files
            .iter()
            .filter(|f| hints.is_candidate(f))
            .cloned()
            .collect();
        let shared = shared_stems(&candidates);
        let index = ProxyIndex::new(proxy_files.clone());
        let mut claimed = std::collections::HashSet::new();
        for file in files {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            if !hints.is_candidate(&file) {
                emit(WalkItem::Ignored(file));
                continue;
            }
            let proxy = index.find(&file, stem_unique(&file, &shared)).cloned();
            if let Some(p) = &proxy {
                claimed.insert(p.clone());
            }
            emit(WalkItem::Clip(Found {
                original: file,
                proxy,
            }));
        }
        for p in proxy_files {
            if !claimed.contains(&p) {
                emit(WalkItem::OrphanProxy(p));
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
        let index = ProxyIndex::new(vec![
            PathBuf::from("/a/Proxy/A001_C001.mov"),
            PathBuf::from("/a/Proxy/A001_C002.mp4"),
            PathBuf::from("/a/Proxy/A001_C003.mov"),
            PathBuf::from("/a/Proxy/A001_C003.mp4"),
        ]);
        assert_eq!(
            index.find(Path::new("/a/A001_C001.mov"), true),
            Some(&PathBuf::from("/a/Proxy/A001_C001.mov"))
        );
        assert_eq!(
            index.find(Path::new("/a/A001_C002.braw"), true),
            Some(&PathBuf::from("/a/Proxy/A001_C002.mp4"))
        );
        assert_eq!(index.find(Path::new("/a/A001_C003.braw"), true), None);
        assert_eq!(index.find(Path::new("/a/A001_C009.mov"), true), None);
        // Two originals sharing a stem: only an exact name claims the proxy.
        assert_eq!(index.find(Path::new("/a/A001_C002.braw"), false), None);
        assert_eq!(
            index.find(Path::new("/a/A001_C001.mov"), false),
            Some(&PathBuf::from("/a/Proxy/A001_C001.mov"))
        );
    }

    #[test]
    fn shared_stems_are_case_insensitive() {
        let files = [
            PathBuf::from("/a/A.mov"),
            PathBuf::from("/a/a.WAV"),
            PathBuf::from("/a/B.mov"),
        ];
        let shared = shared_stems(&files);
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
