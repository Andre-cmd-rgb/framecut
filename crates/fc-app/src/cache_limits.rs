//! Keeps the caches on disk (probe results, thumbnails, waveforms) from growing for ever.
//!
//! Once a session, a while after the window opened, each cache over its limit loses the files
//! written longest ago. One that is still needed is made again then, and is among the newest
//! from there on, so nothing has to be written down when a cached file is read.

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
            of.is_some_and(|(name, v)| name == cache && v < now)
        })
        .map(|e| e.path())
        .collect()
}

/// Brings the files of `cache` in `dir` under `limit` bytes, and well under, so that the next
/// few don't bring it back over; without a limit, removes them all. Touches no other files,
/// and no folders.
fn trim_folder(dir: &Path, cache: &Cache, limit: Option<u64>, now: SystemTime) -> (usize, u64) {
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
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some(e) if e == cache.extension => files.push((written, meta.len(), path)),
            Some("tmp") if now.duration_since(written).is_ok_and(|d| d > UNFINISHED) => {
                unfinished.push((written, meta.len(), path));
            }
            _ => {}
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
    for (_, size, path) in files.drain(..old).chain(unfinished) {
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

    #[test]
    fn a_cache_over_its_limit_loses_its_oldest_files() {
        let dir = TempDir::new("cache-limit");
        let now = SystemTime::now();
        for (name, hours) in [("a", 5), ("b", 1), ("c", 9), ("d", 3), ("e", 7)] {
            write(&dir.path().join(format!("{name}.qoi")), 100, hours, now);
        }
        // Not the cache's.
        write(&dir.path().join("notes.txt"), 1000, 99, now);
        // Being written, and left by a crash.
        write(&dir.path().join("f.qoi.1-1.tmp"), 100, 1, now);
        write(&dir.path().join("g.qoi.1-2.tmp"), 100, 30, now);
        let trim = |limit| trim_folder(dir.path(), &CACHES[0], Some(limit), now);
        assert_eq!(
            trim(500),
            (1, 100),
            "at its limit, only what a crash left goes"
        );
        assert_eq!(trim(499), (2, 200), "down to four fifths");
        let left = ["a.qoi", "b.qoi", "d.qoi", "f.qoi.1-1.tmp", "notes.txt"];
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
            write(&dir.path().join(folder).join("a.qoi"), 10, 1, now);
        }
        write(&dir.path().join("probe-v0/b.json"), 10, 1, now);
        assert_eq!(trim(dir.path(), now), (2, 20));
        // A folder that holds something else stays, as does a newer version's.
        let left = ["other-v1", "probe-v0", THUMBNAIL_DIR, "thumb-v99"];
        assert_eq!(names(dir.path()), left);
        assert_eq!(names(&dir.path().join("probe-v0")), ["a.qoi"]);
        // No caches yet.
        assert_eq!(trim(&dir.path().join("none"), now), (0, 0));
    }
}
