//! Keeps the caches on disk (probe results, thumbnails, waveforms) from growing for ever.
//!
//! Once a session, a while after the window opened, each cache over its limit loses the files
//! written longest ago. One that is still needed is made again then, and is among the newest
//! from there on, so nothing has to be written down when a cached file is read.
//!
//! The data folder may be any folder of the user's (`FRAMECUT_DATA_DIR`), so only files named as
//! the caches name theirs are removed, and links are never followed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use fc_catalog::cache::PROBE_DIR;
use fc_catalog::thumbnail::THUMBNAIL_DIR;
use fc_waveform::cache::WAVEFORM_DIR;
use gpui::App;

/// After the start: opening the project comes first.
const LATER: Duration = Duration::from_secs(60);
/// A file being written has another name until it is whole. One this old is from a crash.
const UNFINISHED: Duration = Duration::from_secs(24 * 60 * 60);

struct Cache {
    /// Its folder, which ends in the version of its format.
    dir: &'static str,
    extension: &'static str,
    limit: u64,
}

const CACHES: [Cache; 3] = [
    // About 10,000 pictures.
    Cache {
        dir: THUMBNAIL_DIR,
        extension: "qoi",
        limit: 1 << 30,
    },
    // 260 hours of stereo sound: more than a film has, which would be read again every session.
    Cache {
        dir: WAVEFORM_DIR,
        extension: "wfm",
        limit: 2 << 30,
    },
    // Some 100,000 clips.
    Cache {
        dir: PROBE_DIR,
        extension: "json",
        limit: 256 << 20,
    },
];

/// Looks at the caches in `dir` once, on a background thread.
pub fn start(dir: Option<PathBuf>, cx: &App) {
    let Some(dir) = dir else { return };
    let executor = cx.background_executor().clone();
    let later = executor.timer(LATER);
    executor
        .spawn(async move {
            later.await;
            let (files, bytes) = trim(&dir, SystemTime::now());
            if files > 0 {
                log::info!("caches: {files} old files removed, {} MB", bytes >> 20);
            }
        })
        .detach();
}

/// Trims every cache in `dir`. Returns how many files it removed and their size.
fn trim(dir: &Path, now: SystemTime) -> (usize, u64) {
    let mut removed = (0, 0);
    let mut add = |(files, bytes): (usize, u64)| {
        removed.0 += files;
        removed.1 += bytes;
    };
    for cache in &CACHES {
        let folder = dir.join(cache.dir);
        add(trim_folder(&folder, cache, Some(cache.limit), now));
        for old in older_versions(dir, cache.dir) {
            add(trim_folder(&old, cache, None, now));
            // Only once nothing else is in it.
            let _ = fs::remove_dir(&old);
        }
    }
    removed
}

/// Whether the cache with files ending in `extension` wrote one called `name`: the hash of what
/// it is about, or `dir-` and the hash of a folder.
fn is_ours(name: &str, extension: &str) -> bool {
    let hash = name
        .strip_suffix(extension)
        .and_then(|n| n.strip_suffix('.'));
    let hash = hash.map(|n| n.strip_prefix("dir-").unwrap_or(n));
    let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    hash.is_some_and(|h| h.len() == 32 && h.bytes().all(hex))
}

/// Whether it called one so while writing it: `<name>.<process>-<count>.tmp`.
fn is_unfinished(name: &str, extension: &str) -> bool {
    let writer = name.strip_suffix(".tmp").and_then(|n| n.rsplit_once('.'));
    let number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    writer.is_some_and(|(whole, by)| {
        let by = by.split_once('-');
        is_ours(whole, extension) && by.is_some_and(|(pid, n)| number(pid) && number(n))
    })
}

/// Folders of earlier versions of the cache whose folder is `current`: nothing reads them.
fn older_versions(dir: &Path, current: &str) -> Vec<PathBuf> {
    let version = |name: &str| {
        let (cache, version) = name.rsplit_once("-v")?;
        Some((cache.to_string(), version.parse::<u32>().ok()?))
    };
    let Some((cache, now)) = version(current) else {
        return Vec::new();
    };
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(|e| {
            let of = e.file_name().to_str().and_then(version);
            // Not a link either.
            of.is_some_and(|(name, v)| name == cache && v < now)
                && e.file_type().is_ok_and(|t| t.is_dir())
        })
        .map(|e| e.path())
        .collect()
}

/// Brings the files of `cache` in `dir` under `limit` bytes, and well under, so that the next
/// few don't bring it back over; without a limit, removes them all. Touches no other files,
/// and no folders. Does nothing where `dir` is a link.
fn trim_folder(dir: &Path, cache: &Cache, limit: Option<u64>, now: SystemTime) -> (usize, u64) {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return (0, 0);
    }
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut unfinished = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        // What a link points to isn't the cache's.
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(written) = meta.modified() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if is_ours(name, cache.extension) {
            files.push((written, meta.len(), entry.path()));
        } else if is_unfinished(name, cache.extension)
            && now.duration_since(written).is_ok_and(|d| d > UNFINISHED)
        {
            unfinished.push((written, meta.len(), entry.path()));
        }
    }
    files.sort_unstable();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    let mut old = 0;
    if limit.is_none_or(|most| total > most) {
        let enough = limit.map(|most| most / 5 * 4);
        while old < files.len() && enough.is_none_or(|enough| total > enough) {
            total -= files[old].1;
            old += 1;
        }
    }
    let mut removed = (0, 0);
    for (written, size, path) in files.drain(..old).chain(unfinished) {
        // Another Framecut may have written it again meanwhile.
        let now = fs::symlink_metadata(&path).and_then(|m| m.modified());
        if now.is_ok_and(|now| now != written) {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed = (removed.0 + 1, removed.1 + size),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("caches: {} stays: {e}", path.display()),
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const HOUR: Duration = Duration::from_secs(3600);

    /// Writes `size` bytes at `path`, `hours` before `now`.
    fn write(path: &Path, size: usize, hours: u32, now: SystemTime) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![0; size]).unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(now - HOUR * hours).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap().flatten();
        let mut names: Vec<_> = entries
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }

    /// A name as the caches give them.
    fn hashed(c: char) -> String {
        c.to_string().repeat(32)
    }

    #[test]
    fn a_cache_over_its_limit_loses_its_oldest_files() {
        let dir = TempDir::new("cache-limit");
        let now = SystemTime::now();
        let file = |name: char| format!("{}.qoi", hashed(name));
        for (name, hours) in [('a', 5), ('b', 1), ('c', 9), ('d', 3), ('e', 7)] {
            write(&dir.path().join(file(name)), 100, hours, now);
        }
        // Not the cache's.
        write(&dir.path().join("notes.txt"), 1000, 99, now);
        // Being written, and left by a crash.
        let writing = format!("{}.1-1.tmp", file('f'));
        write(&dir.path().join(&writing), 100, 1, now);
        let crashed = format!("{}.1-2.tmp", file('0'));
        write(&dir.path().join(crashed), 100, 30, now);
        let trim = |limit| trim_folder(dir.path(), &CACHES[0], Some(limit), now);
        assert_eq!(
            trim(500),
            (1, 100),
            "at its limit, only what a crash left goes"
        );
        assert_eq!(trim(499), (2, 200), "down to four fifths");
        let left = [file('a'), file('b'), file('d'), writing, "notes.txt".into()];
        assert_eq!(names(dir.path()), left);
        assert_eq!(trim(499), (0, 0));
    }

    #[test]
    fn caches_of_earlier_versions_go() {
        let dir = TempDir::new("cache-versions");
        let now = SystemTime::now();
        let folders = [
            "thumb-v1",
            THUMBNAIL_DIR,
            "thumb-v99",
            "probe-v0",
            "other-v1",
        ];
        for folder in folders {
            let file = format!("{}.qoi", hashed('a'));
            write(&dir.path().join(folder).join(file), 10, 1, now);
        }
        let probe = format!("probe-v0/{}.json", hashed('b'));
        write(&dir.path().join(probe), 10, 1, now);
        assert_eq!(trim(dir.path(), now), (2, 20));
        // A folder that holds something else stays, as does a newer version's.
        let left = ["other-v1", "probe-v0", THUMBNAIL_DIR, "thumb-v99"];
        assert_eq!(names(dir.path()), left);
        let theirs = [format!("{}.qoi", hashed('a'))];
        assert_eq!(names(&dir.path().join("probe-v0")), theirs);
        // No caches yet.
        assert_eq!(trim(&dir.path().join("none"), now), (0, 0));
    }

    /// The names the caches give their files today are the ones looked for.
    #[test]
    fn the_caches_files_are_recognized() {
        let path = PathBuf::from("/footage/A001.mov");
        let stamp = |size| fc_catalog::FileStamp {
            size,
            modified: None,
        };
        let probe = fc_catalog::cache::ProbeKey {
            path: path.clone(),
            stamp: stamp(7),
            providers: "p=1".into(),
        };
        let picture = fc_catalog::ThumbnailSpec {
            media: fc_core::MediaId(1),
            role: fc_catalog::SourceRole::Original,
            path: path.clone(),
            stamp: stamp(7),
            stream: 0,
            rotation: 0,
            sample_aspect_ratio: None,
            tagged: fc_media::ColorTags::UNKNOWN,
            profile: None,
            at: None,
            size: fc_catalog::ThumbnailSize::DEFAULT,
        };
        let sound = fc_waveform::cache::WaveformKey {
            path,
            stamp: fc_waveform::FileStamp {
                size: 7,
                modified: None,
            },
            stream: 1,
            providers: "p=1".into(),
            sample_rate: 48_000,
            channels: 2,
            bucket: 256,
        };
        let names = [
            format!("{}.qoi", picture.cache_key("p=1")),
            sound.file_name(),
            probe.file_name(),
        ];
        for (cache, name) in CACHES.iter().zip(names) {
            assert!(is_ours(&name, cache.extension), "{name}");
        }
    }

    /// The data folder may be any folder of the user's: what only looks like a cache's file
    /// stays.
    #[test]
    fn only_files_a_cache_wrote_go() {
        let dir = TempDir::new("cache-names");
        let now = SystemTime::now();
        let hash = &hashed('c');
        let theirs = [
            "film.json",
            "cccc.json",
            "notes.tmp",
            "film.json.1-1.tmp",
            &format!("copy-{hash}.json"),
            &format!("{hash}.json.bak.tmp"),
            // Of another letter: Windows takes names that differ only in case for one.
            &format!("{}.json", hashed('D')),
        ];
        let ours = [
            format!("{hash}.json"),
            format!("dir-{hash}.json"),
            format!("{hash}.json.41-7.tmp"),
        ];
        let old = dir.path().join("probe-v0");
        for name in theirs.into_iter().chain(ours.iter().map(String::as_str)) {
            write(&old.join(name), 10, 99, now);
        }
        assert_eq!(trim(dir.path(), now), (3, 30));
        let mut theirs = theirs.map(str::to_owned);
        theirs.sort_unstable();
        assert_eq!(names(&old), theirs);
    }

    /// A cache's folder that is a link leads to a folder that isn't the cache's.
    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("cache-links");
        let now = SystemTime::now();
        let name = &format!("{}.json", hashed('a'));
        let elsewhere = dir.path().join("elsewhere");
        write(&elsewhere.join(name), 10, 99, now);
        let caches = dir.path().join("Cache");
        fs::create_dir(&caches).unwrap();
        symlink(&elsewhere, caches.join("probe-v0")).unwrap();
        symlink(&elsewhere, caches.join(PROBE_DIR)).unwrap();
        let current = &CACHES[2];
        assert_eq!(trim(&caches, now), (0, 0));
        assert_eq!(
            trim_folder(&caches.join(PROBE_DIR), current, Some(0), now),
            (0, 0)
        );
        // Nor is a link in a cache's folder a file of it.
        fs::create_dir(caches.join("probe-v1")).unwrap();
        symlink(elsewhere.join(name), caches.join("probe-v1").join(name)).unwrap();
        assert_eq!(trim(&caches, now), (0, 0));
        assert_eq!(names(&elsewhere), [name.as_str()]);
        assert_eq!(names(&caches), ["probe-v0", "probe-v1", PROBE_DIR]);
    }
}
