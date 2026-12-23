//! Relinking: finding originals that moved or were renamed, by their [`SourceIdentity`].
//!
//! [`Importer::find_relink_candidates`] walks the folders the user chose once for any number
//! of lost sources. It compares sizes first (a directory listing gives them), reads the
//! identity slices (128 KiB) only of files with a wanted size, and probes (through the cache)
//! only files whose slices match, so a big folder costs little more than a listing. It never
//! decodes.
//!
//! The result is a [`RelinkProposal`] per source for the user to review: identical files
//! first, then files that may be it or share only the name (shown with what is known, never
//! offered as the source). Nothing is relinked here. Once the user accepts a candidate,
//! [`Importer::relink_clip`] imports it and [`crate::Catalog::relink`] points the entry at
//! it, keeping its [`MediaId`] and the user's overrides, and returns the [`Invalidation`]
//! saying what the caller must refresh.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use fc_core::MediaId;
use serde::{Deserialize, Serialize};

use crate::catalog::CatalogEntry;
use crate::discover::DiscoveryHints;
use crate::error::CatalogError;
use crate::file::{absolute, file_name_of};
use crate::identity::{IDENTITY_FORMAT, IdentityDifference, SourceIdentity, read_slices};
use crate::import::{ImportedClip, Importer};
use crate::pairing::ProxyPairing;

/// A source the project cannot find where it was, to look for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostSource {
    pub media: MediaId,
    /// Where it was last seen.
    pub path: PathBuf,
    /// The saved identity. A project saved before identities has none; its source can then
    /// only be offered by name ([`MatchQuality::NameOnly`]).
    pub identity: Option<SourceIdentity>,
}

/// How a candidate matches a lost source, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatchQuality {
    /// Identical, under the same file name.
    Exact,
    /// Identical, under another file name.
    Renamed,
    /// The same file name and longer, beginning with all the source had: the source was a copy
    /// that stopped halfway ([`SourceIdentity::is_start_of`]).
    Longer,
    /// Sound of the same size with the same ends, under another file name. It may be the
    /// source or another stem of the same mix ([`SourceIdentity::is_distinctive`]). The user
    /// must confirm it.
    Alike,
    /// The same file name; the source has no saved identity to compare, so the content is
    /// unconfirmed. The user must confirm it.
    NameOnly,
    /// Not the source: the same name (or the same size and end slices) with other content.
    /// Listed so the user can see why it is not offered; relinking to it would substitute a
    /// different file.
    Different,
}

/// One file that may be a lost source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkCandidate {
    pub path: PathBuf,
    pub quality: MatchQuality,
    /// What differs from the saved identity; empty for identical files.
    pub differences: Vec<IdentityDifference>,
    /// How many folder names, counted upwards from the file, the candidate shares with the
    /// old path: `Card 1/A001.mov` found again as `Archive/Card 1/A001.mov` shares one.
    pub shared_folders: usize,
}

impl RelinkCandidate {
    /// Whether the candidate is the source's content (same identity).
    pub fn is_identical(&self) -> bool {
        matches!(self.quality, MatchQuality::Exact | MatchQuality::Renamed)
    }
}

/// Candidates for one lost source, best first: identical files (same name before renamed,
/// then the most shared folder names, then path), then unconfirmed and different files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkProposal {
    pub media: MediaId,
    pub candidates: Vec<RelinkCandidate>,
}

/// Non-identical candidates kept per source, so a common file name cannot flood a proposal.
pub const MAX_OTHER_CANDIDATES: usize = 8;

impl RelinkProposal {
    /// Identical candidates, best first.
    pub fn identical(&self) -> impl Iterator<Item = &RelinkCandidate> {
        self.candidates.iter().filter(|c| c.is_identical())
    }

    /// Several identical copies: the user chooses which one to use.
    pub fn is_ambiguous(&self) -> bool {
        self.identical().nth(1).is_some()
    }

    /// The candidate the app may relink without asking (telling the user it did): the only
    /// identical file, under its old name. Its content is the source's, so nothing is
    /// substituted. `None` when there is none, when it was renamed, or when there are
    /// several copies.
    pub fn safe_choice(&self) -> Option<&RelinkCandidate> {
        let mut identical = self.identical();
        match (identical.next(), identical.next()) {
            (Some(one), None) if one.quality == MatchQuality::Exact => Some(one),
            _ => None,
        }
    }

    /// The candidate to preselect when asking the user: the best identical one, even when
    /// there are several. Never a name-only or different file.
    pub fn preselected(&self) -> Option<&RelinkCandidate> {
        self.identical().next()
    }
}

/// What a caller must refresh after [`crate::Catalog::relink`] (or after inserting a source
/// that was offline: [`Invalidation::ALL`]). Disk caches (probe, thumbnails, waveforms) are
/// keyed by path, size and modified time, so they never return another file's data and need
/// nothing; these flags are about what the caller holds by [`MediaId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Invalidation {
    /// The entry now reads another file (or the same file changed): close decoders and
    /// audio sessions opened for this media and resolve its sources again.
    pub decoders: bool,
    /// The probe changed (path, streams, duration, color tags): refresh what is shown from
    /// it and the project's media reference.
    pub probe: bool,
    /// The pictures may differ: drop thumbnails and head frames held for this media.
    pub thumbnails: bool,
    /// The sound may differ: drop waveform summaries held for this media.
    pub waveforms: bool,
    /// The proxy pairing changed or is not verified yet: resolve the preview source again,
    /// and run [`Importer::verify_pairing`] when [`ProxyPairing::needs_verification`].
    pub proxy: bool,
    /// The input profile suggestion changed: show the new diagnosis. The user's own
    /// choice is kept.
    pub input_profile: bool,
}

impl Invalidation {
    pub const ALL: Invalidation = Invalidation {
        decoders: true,
        probe: true,
        thumbnails: true,
        waveforms: true,
        proxy: true,
        input_profile: true,
    };

    /// What changes when `old` is replaced by `new`.
    pub fn between(old: &CatalogEntry, new: &ImportedClip) -> Invalidation {
        let same_content = match (old.original.identity(), new.original.identity()) {
            (Some(a), Some(b)) => a.check(Some(b)) == crate::identity::IdentityCheck::Same,
            _ => false,
        };
        let same_file = old.path() == new.path() && old.original.stamp == new.original.stamp;
        Invalidation {
            decoders: !same_file || !same_content,
            probe: old.original.description != new.original.description,
            thumbnails: !same_content,
            waveforms: !same_content,
            proxy: old.proxy != new.proxy
                || new
                    .proxy
                    .as_ref()
                    .is_some_and(ProxyPairing::needs_verification),
            input_profile: old.profile != new.profile,
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Invalidation::default()
    }
}

/// File names compare without case, as on the file systems cameras and editors use.
fn name_key(name: &str) -> String {
    name.to_lowercase()
}

fn folder_names(path: &Path) -> impl Iterator<Item = String> + '_ {
    path.parent()
        .into_iter()
        .flat_map(Path::components)
        .rev()
        .take_while(|c| matches!(c, Component::Normal(_)))
        .map(|c| name_key(&c.as_os_str().to_string_lossy()))
}

/// Folder names shared by two paths, counted upwards from their files.
pub fn shared_folders(old: &Path, new: &Path) -> usize {
    folder_names(old)
        .zip(folder_names(new))
        .take_while(|(a, b)| a == b)
        .count()
}

impl Importer {
    /// Searches `roots` and their subfolders for `lost` sources. Returns one proposal per
    /// lost source, in order. A root that does not exist is an error; folders that cannot be
    /// read are skipped; links to folders are not followed. `cancelled` is checked between
    /// files.
    pub fn find_relink_candidates(
        &self,
        lost: &[LostSource],
        roots: &[PathBuf],
        cancelled: &AtomicBool,
    ) -> Result<Vec<RelinkProposal>, CatalogError> {
        let roots: Vec<PathBuf> = roots.iter().map(|r| absolute(r)).collect();
        for root in &roots {
            std::fs::metadata(root).map_err(|e| CatalogError::io(root, e))?;
        }
        let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, l) in lost.iter().enumerate() {
            if let Some(id) = &l.identity {
                by_size.entry(id.size).or_default().push(i);
            }
            by_name
                .entry(name_key(&file_name_of(&l.path)))
                .or_default()
                .push(i);
        }
        let mut found: Vec<Vec<RelinkCandidate>> = vec![Vec::new(); lost.len()];
        let mut seen_dirs = HashSet::new();
        let hints = DiscoveryHints::default();
        let mut pending: Vec<PathBuf> = roots.into_iter().rev().collect();
        while let Some(dir) = pending.pop() {
            if cancelled.load(Ordering::Relaxed) {
                return Err(CatalogError::Cancelled);
            }
            // Keyed by the resolved path, so a folder reached twice (overlapping roots spelled
            // differently, a root that is a link into another root) is read once and its
            // files are not offered as two copies.
            if !seen_dirs.insert(std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone())) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for entry in entries.flatten() {
                // Also between files: one folder can hold thousands, and a size match costs
                // two reads and maybe a probe.
                if cancelled.load(Ordering::Relaxed) {
                    return Err(CatalogError::Cancelled);
                }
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
                let size = meta.len();
                let named = by_name.get(&name_key(&name));
                let sized = by_size.get(&size);
                if named.is_none() && sized.is_none() {
                    continue;
                }
                let mut wanted: Vec<usize> =
                    named.into_iter().chain(sized).flatten().copied().collect();
                wanted.sort_unstable();
                wanted.dedup();
                let path = entry.path();
                let mut file = FileLook::new(self, &path, size);
                for i in wanted {
                    let source = &lost[i];
                    let same_name = named.is_some_and(|n| n.contains(&i));
                    if let Some(c) = file.compare(source, same_name) {
                        found[i].push(c);
                    }
                }
            }
            subdirs.sort();
            pending.extend(subdirs.into_iter().rev());
        }
        Ok(lost
            .iter()
            .zip(found)
            .map(|(l, mut candidates)| {
                candidates.sort_by(|a, b| {
                    (a.quality, std::cmp::Reverse(a.shared_folders), &a.path).cmp(&(
                        b.quality,
                        std::cmp::Reverse(b.shared_folders),
                        &b.path,
                    ))
                });
                let mut others = 0;
                candidates.retain(|c| {
                    c.is_identical() || {
                        others += 1;
                        others <= MAX_OTHER_CANDIDATES
                    }
                });
                RelinkProposal {
                    media: l.media,
                    candidates,
                }
            })
            .collect())
    }
}

/// What has been read of one file during a search, so several lost sources of the same size
/// read it once.
struct FileLook<'a> {
    importer: &'a Importer,
    path: &'a Path,
    size: u64,
    slices: Option<Option<crate::identity::Slices>>,
    identity: Option<Option<SourceIdentity>>,
}

impl<'a> FileLook<'a> {
    fn new(importer: &'a Importer, path: &'a Path, size: u64) -> FileLook<'a> {
        FileLook {
            importer,
            path,
            size,
            slices: None,
            identity: None,
        }
    }

    /// The file's identity from a probe through the cache, read once.
    fn identity(&mut self) -> Option<&SourceIdentity> {
        let (importer, path) = (self.importer, self.path);
        self.identity
            .get_or_insert_with(|| importer.probe_fresh(path).ok().and_then(|f| f.identity))
            .as_ref()
    }

    fn compare(&mut self, source: &LostSource, same_name: bool) -> Option<RelinkCandidate> {
        let path = self.path;
        let candidate = |quality, differences| RelinkCandidate {
            path: path.to_path_buf(),
            quality,
            differences,
            shared_folders: shared_folders(&source.path, path),
        };
        let Some(saved) = &source.identity else {
            return same_name.then(|| candidate(MatchQuality::NameOnly, Vec::new()));
        };
        if saved.size != self.size {
            return same_name.then(|| {
                let longer = saved.is_start_of(path).unwrap_or(false);
                candidate(
                    match longer {
                        true => MatchQuality::Longer,
                        false => MatchQuality::Different,
                    },
                    vec![IdentityDifference::Size {
                        saved: saved.size,
                        found: self.size,
                    }],
                )
            });
        }
        if saved.format == IDENTITY_FORMAT {
            let slices = self.slices.get_or_insert_with(|| read_slices(path).ok());
            let Some(slices) = slices else {
                return None;
            };
            if !saved.same_slices(slices) {
                return same_name.then(|| {
                    candidate(MatchQuality::Different, vec![IdentityDifference::Content])
                });
            }
        } else if !same_name {
            // An identity from another recipe cannot prove a renamed file.
            return None;
        }
        let differences = match self.identity() {
            Some(found) => saved.differences(found),
            // Same size and end slices, but the provider cannot read it now.
            None => return same_name.then(|| candidate(MatchQuality::NameOnly, Vec::new())),
        };
        let quality = if !differences.is_empty() {
            MatchQuality::Different
        } else if saved.format != IDENTITY_FORMAT {
            MatchQuality::NameOnly
        } else if same_name {
            MatchQuality::Exact
        } else if saved.is_distinctive() {
            MatchQuality::Renamed
        } else {
            MatchQuality::Alike
        };
        Some(candidate(quality, differences))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(cands: &[(&str, MatchQuality)]) -> RelinkProposal {
        RelinkProposal {
            media: MediaId(1),
            candidates: cands
                .iter()
                .map(|(p, q)| RelinkCandidate {
                    path: PathBuf::from(p),
                    quality: *q,
                    differences: Vec::new(),
                    shared_folders: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn only_one_identical_same_name_file_is_safe() {
        use MatchQuality::*;
        let p = |c: &[(&str, MatchQuality)]| proposal(c);
        assert_eq!(p(&[]).safe_choice(), None);
        assert_eq!(
            p(&[("a", Exact)]).safe_choice().unwrap().path,
            Path::new("a")
        );
        assert_eq!(
            p(&[("a", Exact), ("x", Different), ("y", NameOnly)])
                .safe_choice()
                .unwrap()
                .path,
            Path::new("a")
        );
        // Two copies: ambiguous, the user chooses; the same-name one is preselected.
        let two = p(&[("a", Exact), ("b", Renamed)]);
        assert_eq!(two.safe_choice(), None);
        assert!(two.is_ambiguous());
        assert_eq!(two.preselected().unwrap().path, Path::new("a"));
        // A rename alone is offered, not chosen.
        let renamed = p(&[("b", Renamed)]);
        assert_eq!(renamed.safe_choice(), None);
        assert_eq!(renamed.preselected().unwrap().path, Path::new("b"));
        // Name-only and different files are never chosen nor preselected.
        let others = p(&[("y", NameOnly), ("x", Different)]);
        assert_eq!(others.safe_choice(), None);
        assert_eq!(others.preselected(), None);
        assert!(!others.is_ambiguous());
    }

    #[test]
    fn shared_folders_count_from_the_file_up() {
        let old = Path::new("/footage/Trip/Card 1/A001.mov");
        assert_eq!(
            shared_folders(old, Path::new("/archive/2026/Trip/card 1/A001.mov")),
            2
        );
        assert_eq!(shared_folders(old, Path::new("/archive/Card 1/x.mov")), 1);
        assert_eq!(
            shared_folders(old, Path::new("/archive/Card 2/A001.mov")),
            0
        );
        assert_eq!(shared_folders(old, Path::new("A001.mov")), 0);
    }

    #[test]
    fn invalidation_all_is_not_empty() {
        assert!(Invalidation::default().is_empty());
        assert!(!Invalidation::ALL.is_empty());
    }
}
