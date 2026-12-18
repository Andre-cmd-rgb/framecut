//! Session markers: how the next start learns that the last session ended badly.
//!
//! Each session creates `sessions/<id>.running` and holds an exclusive lock on it for its
//! whole life. The OS releases the lock when the process ends, however it ends. A clean
//! exit removes the file; a panic also writes `sessions/<id>.panic` with the message and
//! backtrace. At the next start, a `.running` file whose lock can be taken belongs to a
//! session that is gone without a clean exit (panic, native crash, killed, power loss); it
//! becomes `<id>.crashed` and is reported until the app dismisses it. A `.running` file still
//! locked belongs to another live instance and is left alone.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// How a previous session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrashKind {
    /// A Rust panic; the text holds the message, location and backtrace.
    Panic(String),
    /// No clean exit and no panic: a native crash, a forced kill or a power loss.
    Unclean,
}

/// A previous session that did not end cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousCrash {
    /// Session id, `<unix ms>-<pid>`.
    pub session: String,
    /// Start of the session in Unix milliseconds (to match crash dumps written after it).
    pub started_unix_ms: u64,
    /// The marker's text: start time, app version, build.
    pub details: String,
    pub kind: CrashKind,
}

/// Upper bound for the panic file; later panics in the same session are not appended.
const PANIC_FILE_CAP: u64 = 1024 * 1024;
/// Reported crashes kept until dismissed.
const KEEP_CRASHED: usize = 8;

/// The live session's marker. Dropping it without [`SessionMarker::end`] leaves the file for
/// the next start to find, which is the point.
#[derive(Debug)]
pub(crate) struct SessionMarker {
    dir: PathBuf,
    id: String,
    file: Option<File>,
}

impl SessionMarker {
    pub fn create(dir: &Path, id: &str, details: &str) -> io::Result<SessionMarker> {
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{id}.running"));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(details.as_bytes())?;
        file.flush()?;
        file.lock()?;
        Ok(SessionMarker {
            dir: dir.to_owned(),
            id: id.to_owned(),
            file: Some(file),
        })
    }

    pub fn panic_path(&self) -> PathBuf {
        self.dir.join(format!("{}.panic", self.id))
    }

    /// A clean exit: the session leaves no marker behind. Idempotent.
    pub fn end(&mut self) {
        if let Some(file) = self.file.take() {
            // Remove while still holding the lock, so a starting instance can't mistake the
            // gap for a dead session.
            let _ = fs::remove_file(self.dir.join(format!("{}.running", self.id)));
            let _ = fs::remove_file(self.panic_path());
            drop(file);
        }
    }
}

/// Appends a panic report to `path`. Synchronous and small: it runs in the panic hook.
pub(crate) fn append_panic(path: &Path, text: &str) -> io::Result<()> {
    if fs::metadata(path).map(|m| m.len()).unwrap_or(0) >= PANIC_FILE_CAP {
        return Ok(());
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(text.as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_all()
}

fn session_start(id: &str) -> u64 {
    id.split('-')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn read_text(path: &Path) -> Option<String> {
    let mut s = String::new();
    let mut f = File::open(path).ok()?;
    Read::by_ref(&mut f)
        .take(PANIC_FILE_CAP)
        .read_to_string(&mut s)
        .ok()
        .map(|_| s)
}

/// Turns dead `.running` markers into `.crashed` ones and returns every crash not yet
/// dismissed, newest first. `own` is the current session, which is skipped.
pub(crate) fn collect(dir: &Path, own: &str) -> Vec<PreviousCrash> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut crashed = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = stem_with_ext(&path, "running") else {
            if let Some(id) = stem_with_ext(&path, "crashed") {
                crashed.push(id);
            }
            continue;
        };
        if id == own {
            continue;
        }
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue; // another instance is running
        }
        drop(file);
        if fs::rename(&path, dir.join(format!("{id}.crashed"))).is_ok() {
            crashed.push(id);
        }
    }
    crashed.sort_by_key(|id| std::cmp::Reverse(session_start(id)));
    for old in crashed.split_off(crashed.len().min(KEEP_CRASHED)) {
        let _ = fs::remove_file(dir.join(format!("{old}.crashed")));
        let _ = fs::remove_file(dir.join(format!("{old}.panic")));
    }
    crashed
        .into_iter()
        .map(|id| {
            let details = read_text(&dir.join(format!("{id}.crashed"))).unwrap_or_default();
            let kind = match read_text(&dir.join(format!("{id}.panic"))) {
                Some(text) if !text.trim().is_empty() => CrashKind::Panic(text),
                _ => CrashKind::Unclean,
            };
            PreviousCrash {
                started_unix_ms: session_start(&id),
                session: id,
                details,
                kind,
            }
        })
        .collect()
}

/// Forgets reported crashes (after the user saved or declined the report).
pub(crate) fn dismiss(dir: &Path, crashes: &[PreviousCrash]) -> io::Result<()> {
    for c in crashes {
        fs::remove_file(dir.join(format!("{}.crashed", c.session))).or_else(not_found_ok)?;
        fs::remove_file(dir.join(format!("{}.panic", c.session))).or_else(not_found_ok)?;
    }
    Ok(())
}

fn not_found_ok(e: io::Error) -> io::Result<()> {
    if e.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(e)
    }
}

fn stem_with_ext(path: &Path, ext: &str) -> Option<String> {
    (path.extension()? == ext).then(|| path.file_stem()?.to_str().map(str::to_owned))?
}

/// Files in `dirs`, newest first, modified at or after `since` (when given).
pub(crate) fn newest_files(
    dirs: &[PathBuf],
    since: Option<SystemTime>,
    limit: usize,
) -> Vec<PathBuf> {
    let mut found: Vec<(SystemTime, PathBuf)> = dirs
        .iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flat_map(|e| e.flatten())
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            m.is_file().then_some(())?;
            Some((m.modified().ok()?, e.path()))
        })
        .filter(|(t, _)| since.is_none_or(|s| *t >= s))
        .collect();
    found.sort_by_key(|e| std::cmp::Reverse(e.0));
    found.into_iter().take(limit).map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn a_clean_exit_leaves_nothing_to_report() {
        let dir = TestDir::new("clean");
        let mut m = SessionMarker::create(dir.path(), "1000-1", "started").unwrap();
        m.end();
        m.end();
        assert!(collect(dir.path(), "2000-2").is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_live_session_is_not_a_crash() {
        let dir = TestDir::new("live");
        let mut live = SessionMarker::create(dir.path(), "1000-1", "started").unwrap();
        // Another instance starting meanwhile can't take the lock.
        assert!(collect(dir.path(), "2000-2").is_empty());
        assert!(dir.path().join("1000-1.running").exists());
        live.end();
    }

    #[test]
    fn an_abandoned_session_is_unclean_and_a_panicked_one_says_why() {
        let dir = TestDir::new("crashed");
        {
            let m = SessionMarker::create(dir.path(), "1000-1", "version=1").unwrap();
            drop(m); // the process "died": lock released, file stays
        }
        {
            let m = SessionMarker::create(dir.path(), "3000-3", "version=2").unwrap();
            append_panic(&m.panic_path(), "panicked at 'boom'").unwrap();
            drop(m);
        }
        let crashes = collect(dir.path(), "4000-4");
        assert_eq!(crashes.len(), 2);
        assert_eq!(crashes[0].session, "3000-3");
        assert_eq!(crashes[0].started_unix_ms, 3000);
        assert!(matches!(&crashes[0].kind, CrashKind::Panic(t) if t.contains("boom")));
        assert_eq!(crashes[0].details, "version=2");
        assert_eq!(crashes[1].kind, CrashKind::Unclean);
        // Reported again until dismissed.
        assert_eq!(collect(dir.path(), "5000-5").len(), 2);
        dismiss(dir.path(), &crashes).unwrap();
        assert!(collect(dir.path(), "5000-5").is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn old_crashes_are_pruned() {
        let dir = TestDir::new("prune");
        for i in 0..12u64 {
            drop(SessionMarker::create(dir.path(), &format!("{}-1", 1000 + i), "x").unwrap());
        }
        let crashes = collect(dir.path(), "9999-9");
        assert_eq!(crashes.len(), KEEP_CRASHED);
        assert_eq!(crashes[0].session, "1011-1");
    }
}
