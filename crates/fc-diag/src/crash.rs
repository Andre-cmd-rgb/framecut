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

/// Picks a program's own crash dumps out of a dump folder by their path. Folders like
/// Windows Error Reporting's per-user `CrashDumps` are shared with other programs, whose
/// dumps must never go into this program's reports: the app supplies the test (on Windows
/// `fc_platform::crash_dumps::is_own_dump`). For a folder only this program writes to, pass
/// `|_| true`.
pub type DumpFilter = fn(&Path) -> bool;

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
    /// Writes and locks the marker under a temporary name, then renames it to `.running`:
    /// an instance starting at the same moment must never find an unlocked `.running` file
    /// of a live session (it would report it as crashed). A file system without locks
    /// doesn't stop the session; its markers are then never collected.
    pub fn create(dir: &Path, id: &str, details: &str) -> io::Result<SessionMarker> {
        fs::create_dir_all(dir)?;
        let starting = dir.join(format!("{id}.starting"));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&starting)?;
        let _ = file.lock();
        let ready = file
            .write_all(details.as_bytes())
            .and_then(|()| file.flush())
            .and_then(|()| fs::rename(&starting, dir.join(format!("{id}.running"))));
        if let Err(e) = ready {
            drop(file);
            let _ = fs::remove_file(&starting);
            return Err(e);
        }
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

/// The start of a marker or panic file. Whatever isn't text is replaced, not a reason to lose
/// the rest: the cap can cut a character in two, and a power loss leaves odd bytes.
fn read_text(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    let f = File::open(path).ok()?;
    f.take(PANIC_FILE_CAP).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether another live process holds the marker at `path`. When that can't be told (the
/// file can't be opened, the file system has no locks), it counts as held: a live session
/// must never be reported as crashed.
fn held(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return true;
    };
    file.try_lock().is_err()
}

/// A `.starting` marker older than this belongs to a process that died while starting.
const STARTING_GRACE_MS: u64 = 60_000;

/// Turns dead `.running` markers into `.crashed` ones and returns every crash not yet
/// dismissed, newest first. `own` is the current session, which is skipped. Also removes
/// leftovers: `.starting` markers of processes that died while starting, and `.panic` files
/// without a session (a panic after a clean exit).
pub(crate) fn collect(dir: &Path, own: &str) -> Vec<PreviousCrash> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = crate::time::unix_millis(SystemTime::now());
    let mut crashed = Vec::new();
    let mut panics = Vec::new();
    let mut live = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(id) = stem_with_ext(&path, "crashed") {
            crashed.push(id);
        } else if let Some(id) = stem_with_ext(&path, "panic") {
            panics.push(id);
        } else if let Some(id) = stem_with_ext(&path, "starting") {
            if session_start(&id).saturating_add(STARTING_GRACE_MS) < now && !held(&path) {
                let _ = fs::remove_file(&path);
            } else {
                live.push(id);
            }
        } else if let Some(id) = stem_with_ext(&path, "running") {
            if id == own || held(&path) {
                live.push(id); // another instance is running
            } else if fs::rename(&path, dir.join(format!("{id}.crashed"))).is_ok() {
                crashed.push(id);
            } else {
                live.push(id);
            }
        }
    }
    for id in panics {
        if id != own && !live.contains(&id) && !crashed.contains(&id) {
            let _ = fs::remove_file(dir.join(format!("{id}.panic")));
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

/// Files in `dirs` that their folder's filter accepts, newest first, modified at or after
/// `since` (when given). Others' files are left out before the newest are chosen.
pub(crate) fn newest_files(
    dirs: &[(PathBuf, DumpFilter)],
    since: Option<SystemTime>,
    limit: usize,
) -> Vec<PathBuf> {
    let mut found: Vec<(SystemTime, PathBuf)> = dirs
        .iter()
        .filter_map(|(d, keep)| Some((fs::read_dir(d).ok()?, *keep)))
        .flat_map(|(entries, keep)| entries.flatten().map(move |e| (e, keep)))
        .filter_map(|(e, keep)| {
            let path = e.path();
            keep(&path).then_some(())?;
            let m = e.metadata().ok()?;
            m.is_file().then_some(())?;
            Some((m.modified().ok()?, path))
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
    fn a_panic_report_cut_at_the_cap_still_says_why() {
        let dir = TestDir::new("cut");
        let m = SessionMarker::create(dir.path(), "1000-1", "x").unwrap();
        // The cap falls inside a two-byte character.
        let long = format!("boom{}", "x".repeat(PANIC_FILE_CAP as usize - 5));
        append_panic(&m.panic_path(), &format!("{long}\u{e9}\u{e9}")).unwrap();
        drop(m);
        let crashes = collect(dir.path(), "2000-2");
        assert!(matches!(&crashes[0].kind, CrashKind::Panic(t) if t.starts_with("boom")));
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

    #[test]
    fn a_marker_is_complete_and_locked_before_it_is_called_running() {
        let dir = TestDir::new("starting");
        let mut live = SessionMarker::create(dir.path(), "1000-1", "details").unwrap();
        assert!(!dir.path().join("1000-1.starting").exists());
        // Locked: on Windows not even this process can read it through another handle.
        assert!(dir.path().join("1000-1.running").is_file());
        // A marker still being written (or left by a process that died while starting
        // moments ago) is neither a crash nor removed.
        let now = crate::time::unix_millis(SystemTime::now());
        let fresh = format!("{now}-2.starting");
        fs::write(dir.path().join(&fresh), "").unwrap();
        // One left long ago by a process that died while starting is cleaned up.
        fs::write(dir.path().join("2000-3.starting"), "").unwrap();
        assert!(collect(dir.path(), "5000-5").is_empty());
        assert!(dir.path().join(&fresh).exists());
        assert!(!dir.path().join("2000-3.starting").exists());
        assert!(dir.path().join("1000-1.running").exists());
        live.end();
        assert!(!dir.path().join("1000-1.running").exists());
    }

    #[test]
    fn panic_files_without_a_session_are_removed() {
        let dir = TestDir::new("orphan");
        let mut live = SessionMarker::create(dir.path(), "1000-1", "x").unwrap();
        append_panic(&live.panic_path(), "caught panic in a worker").unwrap();
        // A panic written after a clean exit has no marker left to report it with.
        append_panic(&dir.path().join("3000-3.panic"), "late").unwrap();
        assert!(collect(dir.path(), "5000-5").is_empty());
        assert!(live.panic_path().exists(), "a live session's panic is kept");
        assert!(!dir.path().join("3000-3.panic").exists());
        live.end();
    }
}
