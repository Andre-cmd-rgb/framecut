//! Summaries on disk, so each source is decoded once.
//!
//! One file per audio stream, named by a hash of its path, stream and decode format, so a
//! newer summary of a changed file (or of a newer [`WAVEFORM_FORMAT`]) replaces the old one
//! instead of piling up beside it. The full [`WaveformKey`] (path, size, modified time,
//! stream, provider versions, format and bucket size) is stored inside and compared on
//! load: a changed file, provider or layout is a miss, never stale data. Files of streams
//! that are never asked for again stay until the app trims the folder.
//!
//! Layout, all little-endian:
//!
//! ```text
//! "FCWF"  u32 header length  JSON header (format version, key, rate, channels, start,
//!                             frames, samples per bucket, FNV-1a 64 of the buckets)
//! base buckets, channel after channel: i16 min, i16 max, u16 rms
//! ```
//!
//! Six bytes per channel per 256 samples at 48 kHz: about 132 KiB per minute of stereo.
//! Coarser levels are rebuilt on load. Writes go to a uniquely named temporary file renamed
//! into place, so readers in any process see a whole file or none, and concurrent writers
//! of one slot leave one whole file. A file damaged anyway (cut short, or zeros where a
//! crash lost data) fails its length or checksum and is redone. Cache failures are never
//! fatal; the work is redone. Paths that aren't valid Unicode are not cached.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fc_core::Time;
use fc_media::{AudioFormat, ProviderRegistry};
use serde::{Deserialize, Serialize};

use crate::hash::{fnv64, hex_digest};
use crate::summary::{Bucket, Waveform, base_bucket};

/// Version of the file layout and of the summary math. Files of other versions are misses
/// and are replaced in place, since the version is not part of the file name.
pub const WAVEFORM_FORMAT: u32 = 2;
/// Subfolder of the cache directory for waveform summaries. Its version changes only with
/// the file naming ([`WaveformKey::file_name`]); a new name for every slot would orphan
/// the old files.
pub const WAVEFORM_DIR: &str = "waveform-v1";

const MAGIC: [u8; 4] = *b"FCWF";
const BUCKET_BYTES: usize = 6;

/// Size and modified time of a file: if either changes, its summary is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    /// Seconds and nanoseconds since the Unix epoch, if the platform reports it.
    pub modified: Option<(i64, u32)>,
}

impl FileStamp {
    pub fn read(path: &Path) -> std::io::Result<FileStamp> {
        let meta = std::fs::metadata(path)?;
        Ok(FileStamp {
            size: meta.len(),
            modified: meta.modified().ok().map(unix_time),
        })
    }
}

fn unix_time(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(before) => {
            let d = before.duration();
            match d.subsec_nanos() {
                0 => (-(d.as_secs() as i64), 0),
                n => (-(d.as_secs() as i64) - 1, 1_000_000_000 - n),
            }
        }
    }
}

/// Every registered provider and its version, in registration order. Part of every key, so
/// updating or adding a provider (which may decode differently) makes a new summary.
pub fn providers_key(registry: &ProviderRegistry) -> String {
    registry
        .providers()
        .iter()
        .map(|p| format!("{}={}", p.name(), p.version()))
        .collect::<Vec<_>>()
        .join(";")
}

/// Identifies one summary of one audio stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WaveformKey {
    /// Absolute path.
    pub path: PathBuf,
    pub stamp: FileStamp,
    pub stream: u32,
    /// See [`providers_key`].
    pub providers: String,
    /// The format the stream is decoded to.
    pub sample_rate: u32,
    pub channels: u16,
    /// Samples per base bucket.
    pub bucket: u32,
}

impl WaveformKey {
    pub fn new(
        path: &Path,
        stamp: FileStamp,
        stream: u32,
        providers: &str,
        format: AudioFormat,
    ) -> WaveformKey {
        WaveformKey {
            path: path.to_path_buf(),
            stamp,
            stream,
            providers: providers.to_string(),
            sample_rate: format.sample_rate,
            channels: format.channels,
            bucket: base_bucket(format.sample_rate),
        }
    }

    /// The cache file's name: a hash of what identifies the stream, not of its version, so
    /// a new summary of the same stream overwrites the old one.
    pub fn file_name(&self) -> String {
        #[derive(Serialize)]
        struct Slot<'a> {
            /// The same JSON string as the path itself; lossy only for paths that aren't
            /// Unicode, which are never stored.
            path: std::borrow::Cow<'a, str>,
            stream: u32,
            sample_rate: u32,
            channels: u16,
            bucket: u32,
        }
        let slot = Slot {
            path: self.path.to_string_lossy(),
            stream: self.stream,
            sample_rate: self.sample_rate,
            channels: self.channels,
            bucket: self.bucket,
        };
        let json = serde_json::to_vec(&slot).expect("cache keys serialize");
        format!("{}.wfm", hex_digest(&json))
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    format: u32,
    key: WaveformKey,
    sample_rate: u32,
    channels: u16,
    start: Time,
    frames: u64,
    bucket: u32,
    /// [`fnv64`] of the bucket bytes.
    checksum: u64,
}

/// The bytes of a cache file for `waveform` under `key`, or `None` if the key's path isn't
/// valid Unicode (the header is JSON).
pub fn encode(key: &WaveformKey, waveform: &Waveform) -> Option<Vec<u8>> {
    let base = waveform.base_data();
    let mut payload = Vec::with_capacity(base.len() * BUCKET_BYTES);
    for b in base {
        payload.extend_from_slice(&b.min.to_le_bytes());
        payload.extend_from_slice(&b.max.to_le_bytes());
        payload.extend_from_slice(&b.rms.to_le_bytes());
    }
    let header = Header {
        format: WAVEFORM_FORMAT,
        key: key.clone(),
        sample_rate: waveform.sample_rate(),
        channels: waveform.channels(),
        start: waveform.start(),
        frames: waveform.frames(),
        bucket: waveform.bucket_samples(),
        checksum: fnv64(&payload),
    };
    let header = serde_json::to_vec(&header).ok()?;
    let mut out = Vec::with_capacity(8 + header.len() + payload.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&u32::try_from(header.len()).ok()?.to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&payload);
    Some(out)
}

/// Reads a cache file, if it is complete, of this version and for exactly `expected`.
pub fn decode(bytes: &[u8], expected: &WaveformKey) -> Option<Waveform> {
    let rest = bytes.strip_prefix(&MAGIC)?;
    let (len, rest) = rest.split_first_chunk::<4>()?;
    let len = u32::from_le_bytes(*len) as usize;
    if rest.len() < len {
        return None;
    }
    let (header, payload) = rest.split_at(len);
    let header: Header = serde_json::from_slice(header).ok()?;
    if header.format != WAVEFORM_FORMAT
        || header.key != *expected
        || (header.sample_rate, header.channels, header.bucket)
            != (expected.sample_rate, expected.channels, expected.bucket)
        || fnv64(payload) != header.checksum
    {
        return None;
    }
    let (buckets, rest) = payload.as_chunks::<BUCKET_BYTES>();
    if !rest.is_empty() {
        return None;
    }
    let base = buckets
        .iter()
        .map(|&[a, b, c, d, e, f]| Bucket {
            min: i16::from_le_bytes([a, b]),
            max: i16::from_le_bytes([c, d]),
            rms: u16::from_le_bytes([e, f]),
        })
        .collect();
    let format = AudioFormat {
        sample_rate: header.sample_rate,
        channels: header.channels,
    };
    Waveform::from_base(format, header.start, header.frames, header.bucket, base)
}

/// Waveform summaries on disk. Cheap to clone.
#[derive(Debug, Clone)]
pub struct WaveformCache {
    dir: Option<PathBuf>,
}

impl WaveformCache {
    /// Caches under `cache_dir`/[`WAVEFORM_DIR`]. The folder is created on first write.
    pub fn new(cache_dir: &Path) -> WaveformCache {
        WaveformCache {
            dir: Some(cache_dir.join(WAVEFORM_DIR)),
        }
    }

    /// No caching: every request decodes.
    pub fn disabled() -> WaveformCache {
        WaveformCache { dir: None }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Where the summary for `key` lives.
    pub fn path_of(&self, key: &WaveformKey) -> Option<PathBuf> {
        Some(self.dir.as_ref()?.join(key.file_name()))
    }

    pub fn load(&self, key: &WaveformKey) -> Option<Waveform> {
        let bytes = std::fs::read(self.path_of(key)?).ok()?;
        decode(&bytes, key)
    }

    /// Writes the summary for `key`, replacing any older one of the same stream. Does
    /// nothing when caching is off or the path can't be stored.
    pub fn store(&self, key: &WaveformKey, waveform: &Waveform) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let Some(bytes) = encode(key, waveform) else {
            return Ok(());
        };
        write_atomic(dir, &key.file_name(), &bytes)
    }
}

/// Writes `bytes` to `dir/name` through a temporary file and a rename.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        "{name}.{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, dir.join(name)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::WaveformBuilder;
    use fc_core::Rational;
    use fc_media::AudioBlock;
    use std::sync::Arc;

    fn key(size: u64, secs: i64, providers: &str) -> WaveformKey {
        WaveformKey::new(
            Path::new("/footage/A001_06150832_C075.mov"),
            FileStamp {
                size,
                modified: Some((secs, 0)),
            },
            1,
            providers,
            AudioFormat::STEREO_48K,
        )
    }

    fn waveform() -> Waveform {
        let format = AudioFormat::STEREO_48K;
        let mut b = WaveformBuilder::new(format, 256).unwrap();
        let samples: Vec<f32> = (0..48_000 * 2 + 77)
            .map(|i| ((i as f32) * 0.01).sin() * (i % 5) as f32 / 5.0)
            .collect();
        b.push(&AudioBlock {
            stream: 1,
            start: Time::from_seconds(Rational::new(800, 48_000)),
            format,
            samples: Arc::from(samples),
        })
        .unwrap();
        b.finish().unwrap()
    }

    #[test]
    fn names_follow_the_stream_and_keys_follow_its_version() {
        let base = key(100, 1, "ffmpeg=1");
        // A changed file or provider keeps the slot (and replaces the file)...
        for other in [
            key(101, 1, "ffmpeg=1"),
            key(100, 2, "ffmpeg=1"),
            key(100, 1, "ffmpeg=2"),
        ] {
            assert_eq!(base.file_name(), other.file_name());
            assert_ne!(base, other);
        }
        // ...a different stream, file or format gets its own.
        let mut moved = base.clone();
        moved.path = PathBuf::from("/elsewhere/A001_06150832_C075.mov");
        let mut stream = base.clone();
        stream.stream = 2;
        let mono = WaveformKey::new(
            &base.path,
            base.stamp,
            1,
            "ffmpeg=1",
            AudioFormat {
                sample_rate: 48_000,
                channels: 1,
            },
        );
        for other in [moved, stream, mono] {
            assert_ne!(base.file_name(), other.file_name());
        }
        assert_eq!(base.file_name().len(), 32 + ".wfm".len());
    }

    #[test]
    fn encoding_round_trips_exactly_and_rejects_damage() {
        let w = waveform();
        let k = key(100, 1, "ffmpeg=1");
        let bytes = encode(&k, &w).unwrap();
        let back = decode(&bytes, &k).expect("round trip");
        assert_eq!(back, w);
        assert_eq!(back.level_count(), w.level_count());
        // Six bytes per bucket and channel plus a small header.
        let payload = w.base_data().len() * BUCKET_BYTES;
        assert!(
            bytes.len() > payload && bytes.len() < payload + 1024,
            "{}",
            bytes.len()
        );

        assert!(decode(&bytes, &key(100, 1, "ffmpeg=2")).is_none());
        assert!(decode(&bytes[..bytes.len() - 1], &k).is_none());
        assert!(decode(&bytes[..bytes.len() - BUCKET_BYTES], &k).is_none());
        assert!(decode(&bytes[..20], &k).is_none());
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(decode(&bad, &k).is_none());
        // Whole length but damaged buckets: one flipped bit, or zeros where a crash lost
        // the end of the data.
        let mut flipped = bytes.clone();
        flipped[bytes.len() - payload / 2] ^= 0x10;
        assert!(decode(&flipped, &k).is_none());
        let mut zeroed = bytes.clone();
        zeroed[bytes.len() - payload / 3..].fill(0);
        assert!(decode(&zeroed, &k).is_none());
        // A header length past the end, and an older format version.
        let mut long = bytes.clone();
        long[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&long, &k).is_none());
        let header_len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let mut v1_bytes = bytes[..8 + header_len].to_vec();
        let pos = v1_bytes
            .windows(10)
            .position(|w| w == b"\"format\":2")
            .unwrap();
        v1_bytes[pos + 9] = b'1';
        v1_bytes.extend_from_slice(&bytes[8 + header_len..]);
        assert!(decode(&v1_bytes, &k).is_none());
    }

    /// Random bytes, cut and spliced files never panic, whatever their header claims.
    #[test]
    fn decoding_garbage_never_panics() {
        let w = waveform();
        let k = key(100, 1, "ffmpeg=1");
        let bytes = encode(&k, &w).unwrap();
        let mut seed = 99u64;
        let mut rand = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed >> 33
        };
        for _ in 0..2000 {
            let mut b = bytes.clone();
            match rand() % 3 {
                0 => b.truncate(rand() as usize % bytes.len()),
                1 => {
                    for _ in 0..1 + rand() % 8 {
                        let i = rand() as usize % b.len();
                        b[i] = rand() as u8;
                    }
                }
                _ => {
                    let n = rand() as usize % 64;
                    b = (0..n).map(|_| rand() as u8).collect();
                    if n > 8 {
                        b[..4].copy_from_slice(&MAGIC);
                    }
                }
            }
            if let Some(back) = decode(&b, &k) {
                assert_eq!(back, w, "only an intact file decodes");
            }
        }
    }

    /// Paths that aren't Unicode can't go in the JSON header: such streams are simply not
    /// cached, rather than panicking.
    #[test]
    fn paths_that_are_not_unicode_are_not_cached() {
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/footage/\xffclip.mov"))
        };
        #[cfg(windows)]
        let path = {
            use std::os::windows::ffi::OsStringExt;
            let mut wide: Vec<u16> = "C:\\footage\\".encode_utf16().collect();
            wide.extend([0xD800, u16::from(b'a')]);
            PathBuf::from(std::ffi::OsString::from_wide(&wide))
        };
        #[cfg(not(any(unix, windows)))]
        let path = PathBuf::from("/footage/clip.mov");
        if path.to_str().is_some() {
            return;
        }
        let k = WaveformKey::new(
            &path,
            FileStamp {
                size: 1,
                modified: None,
            },
            0,
            "ffmpeg=1",
            AudioFormat::STEREO_48K,
        );
        assert_eq!(k.file_name().len(), 32 + ".wfm".len());
        assert!(encode(&k, &waveform()).is_none());
        let dir =
            std::env::temp_dir().join(format!("fc-waveform-cache-utf8-{}", std::process::id()));
        let cache = WaveformCache::new(&dir);
        cache.store(&k, &waveform()).unwrap();
        assert!(cache.load(&k).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writers in several threads (as in several processes: every temporary file has its
    /// own name) replacing one slot while readers load it: readers see a whole summary or
    /// none, and no temporary file is left.
    #[test]
    fn concurrent_writers_and_readers_of_one_slot() {
        let dir =
            std::env::temp_dir().join(format!("fc-waveform-cache-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = WaveformCache::new(&dir);
        let w = waveform();
        let keys: Vec<WaveformKey> = (0..4).map(|i| key(100 + i, 1, "ffmpeg=1")).collect();
        std::thread::scope(|s| {
            for k in &keys {
                let (cache, w) = (cache.clone(), w.clone());
                s.spawn(move || {
                    for _ in 0..20 {
                        // Replacing a file a reader has open may fail on some systems; the
                        // cache then just keeps the other writer's summary.
                        let _ = cache.store(k, &w);
                    }
                });
            }
            for k in &keys {
                let cache = cache.clone();
                let w = &w;
                s.spawn(move || {
                    for _ in 0..50 {
                        if let Some(back) = cache.load(k) {
                            assert_eq!(back, *w);
                        }
                    }
                });
            }
        });
        let names: Vec<String> = std::fs::read_dir(dir.join(WAVEFORM_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [keys[0].file_name()]);
        assert_eq!(keys.iter().filter(|k| cache.load(k).is_some()).count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_load_and_replace() {
        let dir = std::env::temp_dir().join(format!(
            "fc-waveform-cache-unit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = WaveformCache::new(&dir);
        let w = waveform();
        let k = key(100, 1, "ffmpeg=1");
        assert!(cache.load(&k).is_none());
        cache.store(&k, &w).unwrap();
        assert_eq!(cache.load(&k), Some(w.clone()));
        // The file changed: the old summary is a miss, and the new one takes its place.
        let k2 = key(200, 1, "ffmpeg=1");
        assert!(cache.load(&k2).is_none());
        cache.store(&k2, &w).unwrap();
        assert!(cache.load(&k).is_none());
        assert!(cache.load(&k2).is_some());
        let files = std::fs::read_dir(dir.join(WAVEFORM_DIR)).unwrap().count();
        assert_eq!(files, 1);

        assert!(WaveformCache::disabled().load(&k).is_none());
        WaveformCache::disabled().store(&k, &w).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_times_before_the_epoch() {
        use std::time::Duration;
        let before = UNIX_EPOCH - Duration::new(2, 250_000_000);
        assert_eq!(unix_time(before), (-3, 750_000_000));
        // Whole 100 ns steps: some platforms keep file times no finer.
        assert_eq!(unix_time(UNIX_EPOCH + Duration::new(5, 700)), (5, 700));
    }
}
