//! On-disk caches, so re-importing a folder is instant and thumbnails are decoded once.
//!
//! Probe results are JSON, named by a hash of the key: absolute path, size, modified time and
//! the versions of every registered provider. Any change to the file or to a provider makes a
//! new key, so stale entries are simply never read. The full key is stored inside each record
//! and compared on load, so a hash collision cannot return the wrong file's data.
//!
//! Folder imports bundle records per directory (`dir-<hash>.json`) so warm imports of large
//! folders read one file per directory instead of one per clip, and cold imports avoid
//! thousands of atomic file creations. Single-file [`ProbeCache::store`] calls still write
//! individual records and remain readable alongside directory bundles.
//!
//! Writes go to a temporary file first and are renamed into place, so a crash never leaves a
//! half-written record. Cache failures are never fatal; the work is just redone.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use fc_media::{ProviderRegistry, SourceDescription};
use serde::{Deserialize, Serialize};

use crate::file::{FileStamp, SourceFile};
use crate::hash::hex_digest;
use crate::pairing::FrameSpan;

/// Version of the probe record format. Bumping it moves the cache to a fresh folder.
pub const PROBE_CACHE_FORMAT: u32 = 1;
/// Subfolder of the cache directory for probe records.
pub const PROBE_DIR: &str = "probe-v1";

/// Every registered provider and its version, in registration order. Part of every cache key,
/// so updating or adding a provider invalidates what it might probe differently.
pub fn providers_key(registry: &ProviderRegistry) -> String {
    registry
        .providers()
        .iter()
        .map(|p| format!("{}={}", p.name(), p.version()))
        .collect::<Vec<_>>()
        .join(";")
}

/// Identifies one probe of one file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProbeKey {
    pub path: PathBuf,
    pub stamp: FileStamp,
    pub providers: String,
}

impl ProbeKey {
    /// The record's file name: a hash of the whole key.
    pub fn file_name(&self) -> String {
        format!("{}.json", hex_digest(&key_bytes(self)))
    }
}

/// What the probe cache stores per file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeRecord {
    pub format: u32,
    pub key: ProbeKey,
    pub description: SourceDescription,
    pub head_hash: Option<String>,
    pub frame_span: Option<FrameSpan>,
}

impl ProbeRecord {
    pub fn source_file(&self) -> SourceFile {
        SourceFile {
            description: self.description.clone(),
            stamp: self.key.stamp,
            head_hash: self.head_hash.clone(),
            frame_span: self.frame_span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct BundleKey {
    dir: PathBuf,
    providers: String,
}

impl BundleKey {
    fn file_name(&self) -> String {
        format!("dir-{}.json", hex_digest(&key_bytes(self)))
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct DirBundle {
    format: u32,
    key: BundleKey,
    records: Vec<ProbeRecord>,
}

#[derive(Debug, Default)]
struct BundleEntry {
    records: RwLock<HashMap<PathBuf, ProbeRecord>>,
    dirty: AtomicBool,
}

#[derive(Debug, Default)]
struct CacheState {
    dir_created: AtomicBool,
    /// True once we observed that the cache directory does not exist on disk yet; cleared on
    /// the first write so cold imports into a fresh cache avoid per-file ENOENT checks.
    dir_checked: AtomicBool,
    dir_missing: AtomicBool,
    bundles: RwLock<HashMap<BundleKey, Arc<BundleEntry>>>,
}

/// Probe results on disk. Cheap to clone; clones share loaded directory bundles.
#[derive(Debug, Clone)]
pub struct ProbeCache {
    dir: Option<PathBuf>,
    state: Arc<CacheState>,
}

impl ProbeCache {
    /// Caches under `cache_dir`/[`PROBE_DIR`]. The folder is created on first write.
    pub fn new(cache_dir: &Path) -> ProbeCache {
        ProbeCache {
            dir: Some(cache_dir.join(PROBE_DIR)),
            state: Arc::new(CacheState::default()),
        }
    }

    /// No caching: every import probes again.
    pub fn disabled() -> ProbeCache {
        ProbeCache {
            dir: None,
            state: Arc::new(CacheState::default()),
        }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    fn is_dir_missing(&self, dir: &Path) -> bool {
        if !self.state.dir_checked.load(Ordering::Acquire) {
            let missing = !dir.exists();
            self.state.dir_missing.store(missing, Ordering::Release);
            self.state.dir_checked.store(true, Ordering::Release);
            return missing;
        }
        self.state.dir_missing.load(Ordering::Acquire)
    }

    fn bundle_for(&self, dir: &Path, bkey: &BundleKey) -> Arc<BundleEntry> {
        {
            let map = self.state.bundles.read().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get(bkey) {
                return Arc::clone(entry);
            }
        }
        let mut map = self
            .state
            .bundles
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(bkey) {
            return Arc::clone(entry);
        }
        let mut records = HashMap::new();
        if !self.is_dir_missing(dir)
            && let Ok(bytes) = std::fs::read(dir.join(bkey.file_name()))
            && let Ok(bundle) = serde_json::from_slice::<DirBundle>(&bytes)
            && bundle.format == PROBE_CACHE_FORMAT
            && bundle.key == *bkey
        {
            records.reserve(bundle.records.len());
            for r in bundle.records {
                if r.format == PROBE_CACHE_FORMAT {
                    records.insert(r.key.path.clone(), r);
                }
            }
        }
        let entry = Arc::new(BundleEntry {
            records: RwLock::new(records),
            dirty: AtomicBool::new(false),
        });
        map.insert(bkey.clone(), Arc::clone(&entry));
        entry
    }

    pub fn load(&self, key: &ProbeKey) -> Option<ProbeRecord> {
        let dir = self.dir.as_ref()?;
        if let Some(parent) = key.path.parent() {
            let bkey = BundleKey {
                dir: parent.to_path_buf(),
                providers: key.providers.clone(),
            };
            let entry = self.bundle_for(dir, &bkey);
            let recs = entry.records.read().unwrap_or_else(|e| e.into_inner());
            if let Some(record) = recs.get(&key.path)
                && record.format == PROBE_CACHE_FORMAT
                && record.key == *key
            {
                return Some(record.clone());
            }
        }
        if self.is_dir_missing(dir) {
            return None;
        }
        let path = dir.join(key.file_name());
        let bytes = std::fs::read(path).ok()?;
        let record: ProbeRecord = serde_json::from_slice(&bytes).ok()?;
        (record.format == PROBE_CACHE_FORMAT && record.key == *key).then_some(record)
    }

    pub fn store(&self, record: &ProbeRecord) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let json = serde_json::to_vec(record).map_err(std::io::Error::other)?;
        write_atomic_cached(dir, &record.key.file_name(), &json, &self.state.dir_created)?;
        self.state.dir_missing.store(false, Ordering::Release);
        self.state.dir_checked.store(true, Ordering::Release);
        // Keep any already-loaded directory bundle in sync so subsequent loads don't return an
        // older record.
        if let Some(parent) = record.key.path.parent() {
            let bkey = BundleKey {
                dir: parent.to_path_buf(),
                providers: record.key.providers.clone(),
            };
            let existing = {
                let map = self.state.bundles.read().unwrap_or_else(|e| e.into_inner());
                map.get(&bkey).cloned()
            };
            if let Some(entry) = existing {
                entry
                    .records
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(record.key.path.clone(), record.clone());
            }
        }
        Ok(())
    }

    /// Stages `record` into its directory bundle in memory; persisted on [`Self::flush_bundles`].
    /// Falls back to an immediate individual write when `record.key.path` has no parent folder.
    pub(crate) fn stage_in_bundle(&self, record: ProbeRecord) {
        let Some(dir) = &self.dir else {
            return;
        };
        let Some(parent) = record.key.path.parent() else {
            let _ = self.store(&record);
            return;
        };
        let bkey = BundleKey {
            dir: parent.to_path_buf(),
            providers: record.key.providers.clone(),
        };
        let entry = self.bundle_for(dir, &bkey);
        entry
            .records
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(record.key.path.clone(), record);
        entry.dirty.store(true, Ordering::Release);
    }

    /// Writes every modified directory bundle atomically to disk.
    pub(crate) fn flush_bundles(&self) {
        let Some(dir) = &self.dir else {
            return;
        };
        let snapshot: Vec<(BundleKey, Arc<BundleEntry>)> = {
            let map = self.state.bundles.read().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|(_, e)| e.dirty.load(Ordering::Acquire))
                .map(|(k, e)| (k.clone(), Arc::clone(e)))
                .collect()
        };
        for (bkey, entry) in snapshot {
            if !entry.dirty.swap(false, Ordering::AcqRel) {
                continue;
            }
            let records: Vec<ProbeRecord> = {
                let recs = entry.records.read().unwrap_or_else(|e| e.into_inner());
                recs.values().cloned().collect()
            };
            let bundle = DirBundle {
                format: PROBE_CACHE_FORMAT,
                key: bkey.clone(),
                records,
            };
            if let Ok(json) = serde_json::to_vec(&bundle) {
                if write_atomic_cached(dir, &bkey.file_name(), &json, &self.state.dir_created)
                    .is_ok()
                {
                    self.state.dir_missing.store(false, Ordering::Release);
                    self.state.dir_checked.store(true, Ordering::Release);
                } else {
                    entry.dirty.store(true, Ordering::Release);
                }
            }
        }
    }
}

/// Bytes identifying a cache key: its JSON, or for a key JSON cannot hold (a file name that
/// is not valid Unicode) its debug form, which still differs for different paths. Such a
/// key's record cannot be written either, so the file is simply not cached.
pub(crate) fn key_bytes<K: Serialize + std::fmt::Debug>(key: &K) -> Vec<u8> {
    serde_json::to_vec(key).unwrap_or_else(|_| format!("{key:?}").into_bytes())
}

/// Writes `bytes` to `dir/name` through a temporary file and a rename, caching `create_dir_all`
/// via `dir_created`.
pub(crate) fn write_atomic_cached(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    dir_created: &AtomicBool,
) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if !dir_created.load(Ordering::Acquire) {
        std::fs::create_dir_all(dir)?;
        dir_created.store(true, Ordering::Release);
    }
    let tmp = dir.join(format!(
        "{name}.{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        if e.kind() == std::io::ErrorKind::NotFound {
            std::fs::create_dir_all(dir)?;
            dir_created.store(true, Ordering::Release);
            std::fs::write(&tmp, bytes)?;
        } else {
            return Err(e);
        }
    }
    std::fs::rename(&tmp, dir.join(name)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Writes `bytes` to `dir/name` through a temporary file and a rename.
#[cfg(test)]
pub(crate) fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let created = AtomicBool::new(false);
    write_atomic_cached(dir, name, bytes, &created)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::FileTime;
    use std::collections::BTreeMap;

    fn key(size: u64, secs: i64, providers: &str) -> ProbeKey {
        ProbeKey {
            path: PathBuf::from("/footage/A001_06150832_C075.mov"),
            stamp: FileStamp {
                size,
                modified: Some(FileTime { secs, nanos: 0 }),
            },
            providers: providers.into(),
        }
    }

    #[test]
    fn keys_change_with_size_time_and_provider() {
        let base = key(100, 1, "ffmpeg=1");
        assert_eq!(base.file_name(), key(100, 1, "ffmpeg=1").file_name());
        for other in [
            key(101, 1, "ffmpeg=1"),
            key(100, 2, "ffmpeg=1"),
            key(100, 1, "ffmpeg=2"),
        ] {
            assert_ne!(base.file_name(), other.file_name(), "{other:?}");
        }
        let mut moved = base.clone();
        moved.path = PathBuf::from("/elsewhere/A001_06150832_C075.mov");
        assert_ne!(base.file_name(), moved.file_name());
        assert_eq!(base.file_name().len(), 32 + ".json".len());
    }

    #[test]
    fn store_and_load_round_trip_and_reject_foreign_keys() {
        let dir = std::env::temp_dir().join(format!(
            "fc-catalog-cache-unit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let cache = ProbeCache::new(&dir);
        let k = key(100, 1, "ffmpeg=1");
        let record = ProbeRecord {
            format: PROBE_CACHE_FORMAT,
            key: k.clone(),
            description: SourceDescription {
                path: k.path.clone(),
                container: "mov".into(),
                duration: None,
                streams: vec![],
                tags: BTreeMap::new(),
                probed_by: "ffmpeg=1".into(),
            },
            head_hash: Some("ab".into()),
            frame_span: None,
        };
        assert_eq!(cache.load(&k), None);
        cache.store(&record).unwrap();
        assert_eq!(cache.load(&k), Some(record.clone()));
        assert_eq!(cache.load(&key(100, 1, "ffmpeg=2")), None);

        // A record whose stored key differs from the requested one (as after a hash
        // collision) is not returned.
        let other = key(5, 5, "x");
        let json = serde_json::to_vec(&record).unwrap();
        write_atomic(&dir.join(PROBE_DIR), &other.file_name(), &json).unwrap();
        assert_eq!(cache.load(&other), None);

        assert_eq!(ProbeCache::disabled().load(&k), None);
        ProbeCache::disabled().store(&record).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundle_round_trip_and_invalidation() {
        let dir = std::env::temp_dir().join(format!(
            "fc-catalog-bundle-unit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = ProbeCache::new(&dir);
        let k1 = key(100, 1, "ffmpeg=1");
        let r1 = ProbeRecord {
            format: PROBE_CACHE_FORMAT,
            key: k1.clone(),
            description: SourceDescription {
                path: k1.path.clone(),
                container: "mov".into(),
                duration: None,
                streams: vec![],
                tags: BTreeMap::new(),
                probed_by: "ffmpeg=1".into(),
            },
            head_hash: Some("aa".into()),
            frame_span: None,
        };
        cache.stage_in_bundle(r1.clone());
        cache.flush_bundles();

        // Reload on a fresh ProbeCache instance.
        let fresh = ProbeCache::new(&dir);
        assert_eq!(fresh.load(&k1), Some(r1));
        // Modified size invalidates the entry.
        assert_eq!(fresh.load(&key(101, 1, "ffmpeg=1")), None);
        // Different provider version invalidates the bundle.
        assert_eq!(fresh.load(&key(100, 1, "ffmpeg=2")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
