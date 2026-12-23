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
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use fc_media::{ProviderRegistry, SourceDescription};
use serde::{Deserialize, Serialize};

use crate::file::{FileStamp, SourceFile};
use crate::hash::hex_digest;
use crate::identity::SourceIdentity;
use crate::pairing::FrameSpan;

/// Version of the probe record format. Bumping it moves the cache to a fresh folder.
pub const PROBE_CACHE_FORMAT: u32 = 3;
/// Subfolder of the cache directory for probe records.
pub const PROBE_DIR: &str = "probe-v3";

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
    /// The original's identity; `None` for proxies and records written before identities.
    #[serde(default)]
    pub identity: Option<SourceIdentity>,
    pub frame_span: Option<FrameSpan>,
}

impl ProbeRecord {
    pub fn source_file(&self) -> SourceFile {
        SourceFile {
            description: self.description.clone(),
            stamp: self.key.stamp,
            identity: self.identity.clone(),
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

/// What is known about the cache folder: not looked at yet, missing, or there.
const DIR_UNKNOWN: u8 = 0;
const DIR_MISSING: u8 = 1;
const DIR_PRESENT: u8 = 2;

#[derive(Debug, Default)]
struct CacheState {
    dir_created: AtomicBool,
    /// [`DIR_UNKNOWN`], [`DIR_MISSING`] or [`DIR_PRESENT`], so a cold import into a fresh
    /// cache skips reads that would fail. Only a write makes it "present", and a check that
    /// finishes late never turns "present" back into "missing".
    dir_state: AtomicU8,
    bundles: RwLock<HashMap<BundleKey, Arc<BundleEntry>>>,
    /// Held while bundles are written, so an older snapshot of a bundle never replaces a
    /// newer one on disk.
    flushing: Mutex<()>,
}

/// Probe results on disk. Cheap to clone; clones share loaded directory bundles.
#[derive(Debug, Clone)]
pub struct ProbeCache {
    dir: Option<PathBuf>,
    state: Arc<CacheState>,
}

/// The bundle holding `key`'s record: its folder's.
fn bundle_key(key: &ProbeKey) -> Option<BundleKey> {
    Some(BundleKey {
        dir: key.path.parent()?.to_path_buf(),
        providers: key.providers.clone(),
    })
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
        let state = &self.state.dir_state;
        if state.load(Ordering::Acquire) == DIR_UNKNOWN {
            let seen = if dir.exists() {
                DIR_PRESENT
            } else {
                DIR_MISSING
            };
            // A write that happened meanwhile has already said "present".
            let _ = state.compare_exchange(DIR_UNKNOWN, seen, Ordering::AcqRel, Ordering::Acquire);
        }
        state.load(Ordering::Acquire) == DIR_MISSING
    }

    fn wrote(&self) {
        self.state.dir_state.store(DIR_PRESENT, Ordering::Release);
    }

    fn loaded_bundle(&self, bkey: &BundleKey) -> Option<Arc<BundleEntry>> {
        let map = self.state.bundles.read().unwrap_or_else(|e| e.into_inner());
        map.get(bkey).cloned()
    }

    /// The bundle of a folder, read from disk the first time. A missing, truncated or
    /// otherwise unreadable bundle reads as empty.
    fn bundle_for(&self, dir: &Path, bkey: &BundleKey) -> Arc<BundleEntry> {
        if let Some(entry) = self.loaded_bundle(bkey) {
            return entry;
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
        self.load_located(key).map(|(record, _)| record)
    }

    /// Like [`ProbeCache::load`], and whether the record came from its folder's bundle
    /// (rather than from a file of its own, as single stores and older caches write them).
    pub(crate) fn load_located(&self, key: &ProbeKey) -> Option<(ProbeRecord, bool)> {
        let dir = self.dir.as_ref()?;
        if let Some(bkey) = bundle_key(key) {
            let entry = self.bundle_for(dir, &bkey);
            let recs = entry.records.read().unwrap_or_else(|e| e.into_inner());
            if let Some(record) = recs.get(&key.path)
                && record.format == PROBE_CACHE_FORMAT
                && record.key == *key
            {
                return Some((record.clone(), true));
            }
        }
        if self.is_dir_missing(dir) {
            return None;
        }
        let path = dir.join(key.file_name());
        let bytes = std::fs::read(path).ok()?;
        let record: ProbeRecord = serde_json::from_slice(&bytes).ok()?;
        (record.format == PROBE_CACHE_FORMAT && record.key == *key).then_some((record, false))
    }

    /// Writes one record now. In a folder that has a bundle (a folder import made one), the
    /// record goes into the bundle and the bundle is written: a file of its own would be
    /// shadowed by the bundle's older copy of the record on the next load. Elsewhere the
    /// record gets a file of its own.
    pub fn store(&self, record: &ProbeRecord) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        if let Some(bkey) = bundle_key(&record.key) {
            let entry = self.loaded_bundle(&bkey).or_else(|| {
                (!self.is_dir_missing(dir) && dir.join(bkey.file_name()).is_file())
                    .then(|| self.bundle_for(dir, &bkey))
            });
            if let Some(entry) = entry {
                entry
                    .records
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(record.key.path.clone(), record.clone());
                entry.dirty.store(true, Ordering::Release);
                let _flushing = self
                    .state
                    .flushing
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                return self.write_bundle(dir, &bkey, &entry);
            }
        }
        let json = serde_json::to_vec(record).map_err(std::io::Error::other)?;
        write_atomic_cached(dir, &record.key.file_name(), &json, &self.state.dir_created)?;
        self.wrote();
        Ok(())
    }

    /// Stages `record` into its directory bundle in memory; persisted on [`Self::flush_bundles`].
    /// Falls back to an immediate individual write when `record.key.path` has no parent folder.
    pub(crate) fn stage_in_bundle(&self, record: ProbeRecord) {
        let Some(dir) = &self.dir else {
            return;
        };
        // JSON holds only Unicode paths; one record that cannot be written must not keep the
        // rest of its folder's bundle from being written. Such a file is simply not cached.
        if record.key.path.to_str().is_none() || record.description.path.to_str().is_none() {
            return;
        }
        let Some(bkey) = bundle_key(&record.key) else {
            let _ = self.store(&record);
            return;
        };
        let entry = self.bundle_for(dir, &bkey);
        entry
            .records
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(record.key.path.clone(), record);
        entry.dirty.store(true, Ordering::Release);
    }

    /// Writes one bundle if it changed since it was last written. The caller holds
    /// `flushing`. A failed write leaves it marked changed, for the next flush.
    fn write_bundle(
        &self,
        dir: &Path,
        bkey: &BundleKey,
        entry: &BundleEntry,
    ) -> std::io::Result<()> {
        if !entry.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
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
        let written = serde_json::to_vec(&bundle)
            .map_err(std::io::Error::other)
            .and_then(|json| {
                write_atomic_cached(dir, &bkey.file_name(), &json, &self.state.dir_created)
            });
        match &written {
            Ok(()) => self.wrote(),
            Err(_) => entry.dirty.store(true, Ordering::Release),
        }
        written
    }

    /// Writes every modified directory bundle atomically to disk.
    pub(crate) fn flush_bundles(&self) {
        let Some(dir) = &self.dir else {
            return;
        };
        let _flushing = self
            .state
            .flushing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dirty: Vec<(BundleKey, Arc<BundleEntry>)> = {
            let map = self.state.bundles.read().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|(_, e)| e.dirty.load(Ordering::Acquire))
                .map(|(k, e)| (k.clone(), Arc::clone(e)))
                .collect()
        };
        for (bkey, entry) in dirty {
            let _ = self.write_bundle(dir, &bkey, &entry);
        }
    }

    /// Forgets loaded bundles that hold nothing unwritten and that nobody is using, so a
    /// long-running app does not keep every folder it ever imported in memory, and the next
    /// import sees what other instances wrote since. They are read again when needed.
    pub(crate) fn release_clean_bundles(&self) {
        let mut map = self
            .state
            .bundles
            .write()
            .unwrap_or_else(|e| e.into_inner());
        // Every clone of an entry is taken under this lock, so one in use shows in the count.
        map.retain(|_, e| e.dirty.load(Ordering::Acquire) || Arc::strong_count(e) > 1);
    }

    /// Loaded bundles, for tests.
    #[cfg(test)]
    fn loaded_bundles(&self) -> usize {
        self.state.bundles.read().unwrap().len()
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
                photo: false,
                duration: None,
                streams: vec![],
                tags: BTreeMap::new(),
                probed_by: "ffmpeg=1".into(),
            },
            identity: None,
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
                photo: false,
                duration: None,
                streams: vec![],
                tags: BTreeMap::new(),
                probed_by: "ffmpeg=1".into(),
            },
            identity: None,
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

    fn temp_cache(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fc-catalog-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn record_at(path: &str, size: u64) -> ProbeRecord {
        let key = ProbeKey {
            path: PathBuf::from(path),
            stamp: FileStamp {
                size,
                modified: Some(FileTime { secs: 1, nanos: 0 }),
            },
            providers: "ffmpeg=1".into(),
        };
        ProbeRecord {
            format: PROBE_CACHE_FORMAT,
            description: SourceDescription {
                path: key.path.clone(),
                container: "mov".into(),
                photo: false,
                duration: None,
                streams: vec![],
                tags: BTreeMap::new(),
                probed_by: "ffmpeg=1".into(),
            },
            key,
            identity: None,
            frame_span: None,
        }
    }

    fn bundle_file(cache: &Path, record: &ProbeRecord) -> PathBuf {
        let bkey = bundle_key(&record.key).unwrap();
        cache.join(PROBE_DIR).join(bkey.file_name())
    }

    /// A force-killed run or a bad disk can leave anything in a bundle. Every damaged
    /// bundle reads as a miss, and the next flush replaces it.
    #[test]
    fn damaged_bundles_read_as_misses() {
        let dir = temp_cache("damaged-bundles");
        let records: Vec<ProbeRecord> = (0..20)
            .map(|i| record_at(&format!("/card/C{i:03}.mov"), 100 + i))
            .collect();
        let cache = ProbeCache::new(&dir);
        for r in &records {
            cache.stage_in_bundle(r.clone());
        }
        cache.flush_bundles();
        let file = bundle_file(&dir, &records[0]);
        let good = std::fs::read(&file).unwrap();
        assert_eq!(
            ProbeCache::new(&dir).load(&records[7].key),
            Some(records[7].clone())
        );

        let mut damaged: Vec<Vec<u8>> = [0, 1, good.len() / 3, good.len() / 2, good.len() - 1]
            .iter()
            .map(|&n| good[..n].to_vec())
            .collect();
        damaged.push(vec![0; good.len()]);
        damaged.push(b"{\"format\":1,\"key\":{\"dir\":\"/elsewhere\",\"providers\":\"ffmpeg=1\"},\"records\":[]}".to_vec());
        // A flipped byte may still be valid JSON (records carry no checksum, as single
        // files never did); it must not panic, and a record is only found under its own key.
        let flipped: Vec<Vec<u8>> = (1..8)
            .map(|k| {
                let mut b = good.clone();
                let at = b.len() * k / 8;
                b[at] ^= 0x5a;
                b
            })
            .collect();
        let misses = damaged.len();
        damaged.extend(flipped);
        for (i, bytes) in damaged.iter().enumerate() {
            std::fs::write(&file, bytes).unwrap();
            let fresh = ProbeCache::new(&dir);
            for r in &records {
                if let Some(found) = fresh.load(&r.key) {
                    assert!(i >= misses, "damage {i} read as a hit");
                    assert_eq!(found.key, r.key, "damage {i}");
                }
            }
            // Staging again rewrites a whole, readable bundle.
            fresh.stage_in_bundle(records[3].clone());
            fresh.flush_bundles();
            assert_eq!(
                ProbeCache::new(&dir).load(&records[3].key),
                Some(records[3].clone()),
                "damage {i}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A single store into a folder that has a bundle lands in the bundle; a file of its own
    /// would be hidden by the bundle's older copy of the record.
    #[test]
    fn single_stores_are_not_shadowed_by_bundles() {
        let dir = temp_cache("store-shadow");
        let r = record_at("/card/C001.mov", 100);
        let cache = ProbeCache::new(&dir);
        cache.stage_in_bundle(r.clone());
        cache.flush_bundles();

        // Another run (bundle not loaded) adds the verified span with a single store.
        let mut verified = r.clone();
        verified.frame_span = Some(crate::pairing::FrameSpan {
            first: fc_core::Time::ZERO,
            last: fc_core::Time::from_secs_int(5),
            last_duration: Some(fc_core::Time::from_secs_int(1)),
        });
        ProbeCache::new(&dir).store(&verified).unwrap();
        assert_eq!(ProbeCache::new(&dir).load(&r.key), Some(verified.clone()));

        // And with the bundle loaded.
        let loaded = ProbeCache::new(&dir);
        assert!(loaded.load(&r.key).is_some());
        let mut hashed = verified.clone();
        hashed.identity = Some(crate::identity::SourceIdentity {
            format: crate::identity::IDENTITY_FORMAT,
            size: 100,
            slices: "ab".into(),
            duration: None,
            streams: Vec::new(),
            created: None,
        });
        loaded.store(&hashed).unwrap();
        assert_eq!(ProbeCache::new(&dir).load(&r.key), Some(hashed));

        // A folder without a bundle still gets single files, which load as before.
        let lone = record_at("/other/C002.mov", 7);
        cache.store(&lone).unwrap();
        assert!(!bundle_file(&dir, &lone).exists());
        assert_eq!(
            ProbeCache::new(&dir).load_located(&lone.key),
            Some((lone, false))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Workers stage while checkpoints flush: nothing staged is lost on disk.
    #[test]
    fn concurrent_staging_and_flushing_lose_nothing() {
        let dir = temp_cache("concurrent-bundles");
        let cache = ProbeCache::new(&dir);
        let threads = 8;
        let per = 40;
        std::thread::scope(|s| {
            for t in 0..threads {
                let cache = cache.clone();
                s.spawn(move || {
                    for i in 0..per {
                        let folder = i % 3;
                        cache.stage_in_bundle(record_at(&format!("/card{folder}/T{t}_{i}.mov"), i));
                        if i % 7 == 0 {
                            cache.flush_bundles();
                        }
                        if i % 11 == 0 {
                            cache.release_clean_bundles();
                        }
                    }
                });
            }
        });
        cache.flush_bundles();
        let fresh = ProbeCache::new(&dir);
        for t in 0..threads {
            for i in 0..per {
                let r = record_at(&format!("/card{}/T{t}_{i}.mov", i % 3), i);
                assert_eq!(fresh.load_located(&r.key), Some((r, true)), "T{t}_{i}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn written_bundles_are_released_and_reloaded() {
        let dir = temp_cache("release-bundles");
        let cache = ProbeCache::new(&dir);
        let (a, b) = (record_at("/a/1.mov", 1), record_at("/b/2.mov", 2));
        cache.stage_in_bundle(a.clone());
        cache.stage_in_bundle(b.clone());
        // Nothing written yet: nothing may be forgotten.
        cache.release_clean_bundles();
        assert_eq!(cache.loaded_bundles(), 2);
        cache.flush_bundles();
        cache.release_clean_bundles();
        assert_eq!(cache.loaded_bundles(), 0);
        assert_eq!(cache.load(&a.key), Some(a));
        assert_eq!(cache.load(&b.key), Some(b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Another instance reading a bundle does not stop this one replacing it: the reader
    /// keeps the old whole file and the next load sees the new whole file.
    #[test]
    fn a_bundle_open_elsewhere_is_replaced_whole() {
        use std::io::Read;
        let dir = temp_cache("open-bundle");
        let (a, b) = (record_at("/card/1.mov", 1), record_at("/card/2.mov", 2));
        let first = ProbeCache::new(&dir);
        first.stage_in_bundle(a.clone());
        first.flush_bundles();
        let file = bundle_file(&dir, &a);
        let mut reader = std::fs::File::open(&file).unwrap();

        let second = ProbeCache::new(&dir);
        second.stage_in_bundle(b.clone());
        second.flush_bundles();
        let fresh = ProbeCache::new(&dir);
        assert_eq!(fresh.load(&a.key), Some(a));
        assert_eq!(fresh.load(&b.key), Some(b));

        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        let old: DirBundle = serde_json::from_slice(&old).unwrap();
        assert_eq!(old.records.len(), 1);
        drop(reader);
        let leftovers = std::fs::read_dir(dir.join(PROBE_DIR))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "tmp")
            })
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
