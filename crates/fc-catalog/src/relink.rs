//! Relinking: finding originals that moved.
//!
//! An original is recognized by its file name, size and duration, plus a hash of its first
//! mebibyte taken at import. The search walks the chosen folder once for any number of
//! missing files, compares sizes first (a stat per file), hashes only same-size files and
//! probes only files that passed both, so a big folder costs little more than a listing.
//!
//! A file with the same size, head hash and duration but a different name is offered as a
//! renamed match, never chosen silently.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use fc_core::{MediaId, Time};
use serde::{Deserialize, Serialize};

use crate::discover::DiscoveryHints;
use crate::error::CatalogError;
use crate::file::{absolute, file_name_of, head_hash};
use crate::import::Importer;

/// What identifies an original wherever it is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Fingerprint {
    pub file_name: String,
    pub size: u64,
    pub duration: Option<Time>,
    /// Hash of the first mebibyte (see [`crate::file::head_hash`]).
    pub head_hash: Option<String>,
}

/// How a candidate matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelinkMatch {
    /// Same name, size, duration and (when recorded) head hash.
    SameName,
    /// Different name; same size, head hash and duration.
    Renamed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkCandidate {
    pub path: PathBuf,
    pub matched: RelinkMatch,
}

/// Candidates for one missing entry, same-name matches first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkResult {
    pub media: MediaId,
    pub candidates: Vec<RelinkCandidate>,
}

impl RelinkResult {
    /// The candidate to relink to without asking: the only same-name match, or the only
    /// candidate of any kind. `None` when there is nothing or a choice to make.
    pub fn unique(&self) -> Option<&Path> {
        let same: Vec<_> = self
            .candidates
            .iter()
            .filter(|c| c.matched == RelinkMatch::SameName)
            .collect();
        match (same.as_slice(), self.candidates.as_slice()) {
            ([one], _) => Some(&one.path),
            ([], [only]) if only.matched == RelinkMatch::SameName => Some(&only.path),
            _ => None,
        }
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a == b || a.eq_ignore_ascii_case(b)
}

impl Importer {
    /// Searches `root` and its subfolders for the files described by `wanted`.
    pub fn find_moved(
        &self,
        wanted: &[(MediaId, Fingerprint)],
        root: &Path,
        cancelled: &AtomicBool,
    ) -> Result<Vec<RelinkResult>, CatalogError> {
        let root = absolute(root);
        std::fs::metadata(&root).map_err(|e| CatalogError::io(&root, e))?;
        let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
        for (i, (_, fp)) in wanted.iter().enumerate() {
            by_size.entry(fp.size).or_default().push(i);
        }
        let mut results: Vec<RelinkResult> = wanted
            .iter()
            .map(|(id, _)| RelinkResult {
                media: *id,
                candidates: Vec::new(),
            })
            .collect();
        let hints = DiscoveryHints::default();

        let mut pending = vec![root];
        while let Some(dir) = pending.pop() {
            if cancelled.load(Ordering::Relaxed) {
                return Err(CatalogError::Cancelled);
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                if kind.is_dir() {
                    // Proxies are never originals.
                    if !hints.is_proxy_dir(&name) {
                        subdirs.push(entry.path());
                    }
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let Some(indices) = by_size.get(&meta.len()) else {
                    continue;
                };
                let path = entry.path();
                let mut hash: Option<Option<String>> = None;
                let mut duration: Option<Option<Time>> = None;
                for &i in indices {
                    let fp = &wanted[i].1;
                    let named = same_name(&file_name_of(&path), &fp.file_name);
                    // A renamed file must prove itself by hash.
                    if !named && fp.head_hash.is_none() {
                        continue;
                    }
                    if let Some(expected) = &fp.head_hash {
                        let actual = hash.get_or_insert_with(|| head_hash(&path).ok());
                        if actual.as_ref() != Some(expected) {
                            continue;
                        }
                    }
                    let actual = duration.get_or_insert_with(|| {
                        self.probe_file(&path, false)
                            .ok()
                            .and_then(|(f, _)| f.duration())
                    });
                    if fp.duration.is_some() && *actual != fp.duration {
                        continue;
                    }
                    results[i].candidates.push(RelinkCandidate {
                        path: path.clone(),
                        matched: if named {
                            RelinkMatch::SameName
                        } else {
                            RelinkMatch::Renamed
                        },
                    });
                }
            }
            subdirs.sort();
            pending.extend(subdirs.into_iter().rev());
        }
        for r in &mut results {
            r.candidates
                .sort_by_key(|c| (c.matched == RelinkMatch::Renamed, c.path.clone()));
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(cands: &[(&str, RelinkMatch)]) -> RelinkResult {
        RelinkResult {
            media: MediaId(1),
            candidates: cands
                .iter()
                .map(|(p, m)| RelinkCandidate {
                    path: PathBuf::from(p),
                    matched: *m,
                })
                .collect(),
        }
    }

    #[test]
    fn unique_needs_one_clear_answer() {
        use RelinkMatch::*;
        assert_eq!(result(&[]).unique(), None);
        assert_eq!(result(&[("a", SameName)]).unique(), Some(Path::new("a")));
        assert_eq!(
            result(&[("a", SameName), ("b", Renamed)]).unique(),
            Some(Path::new("a"))
        );
        assert_eq!(result(&[("a", SameName), ("b", SameName)]).unique(), None);
        // A rename alone is offered, not chosen.
        assert_eq!(result(&[("b", Renamed)]).unique(), None);
    }
}
