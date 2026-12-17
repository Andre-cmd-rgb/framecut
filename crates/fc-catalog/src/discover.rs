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
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return self.probe_unknown;
        };
        // Hidden files, including the `._name` resource forks some file systems leave next
        // to every clip.
        if name.starts_with('.') {
            return false;
        }
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) => {
                let ext = ext.to_ascii_lowercase();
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

    fn find(&self, original: &Path) -> Option<&PathBuf> {
        if let Some(p) = original.file_name().and_then(|n| self.by_name.get(n)) {
            return Some(p);
        }
        // Same stem with a different extension, only when that is unambiguous.
        match stem_key(original).and_then(|s| self.by_stem.get(&s)) {
            Some(list) if list.len() == 1 => list.first(),
            _ => None,
        }
    }
}

/// The proxy for one original: `<dir>/<proxy dir>/<same name or stem>`.
pub(crate) fn proxy_for(original: &Path, hints: &DiscoveryHints) -> Option<PathBuf> {
    let dir = original.parent()?;
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        let name = entry.file_name();
        if is_dir && hints.is_proxy_dir(&name.to_string_lossy()) {
            let files = list_files(&entry.path())
                .into_iter()
                .filter(|f| hints.is_candidate(f))
                .collect();
            if let Some(p) = ProxyIndex::new(files).find(original) {
                return Some(p.clone());
            }
        }
    }
    None
}

fn list_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

/// Walks `folder`, one directory at a time in name order, reporting each original with its
/// proxy as soon as its directory has been listed. Symbolic links to folders are not
/// followed, so a link loop cannot trap the walk.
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
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                if hints.is_proxy_dir(&name) {
                    proxy_files.extend(list_files(&path));
                } else if recursive && !name.starts_with('.') {
                    subdirs.push(path);
                }
            } else if kind.is_file() {
                files.push(path);
            }
        }
        files.sort();
        proxy_files.retain(|p| hints.is_candidate(p));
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
            let proxy = index.find(&file).cloned();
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
            index.find(Path::new("/a/A001_C001.mov")),
            Some(&PathBuf::from("/a/Proxy/A001_C001.mov"))
        );
        assert_eq!(
            index.find(Path::new("/a/A001_C002.braw")),
            Some(&PathBuf::from("/a/Proxy/A001_C002.mp4"))
        );
        assert_eq!(index.find(Path::new("/a/A001_C003.braw")), None);
        assert_eq!(index.find(Path::new("/a/A001_C009.mov")), None);
    }
}
