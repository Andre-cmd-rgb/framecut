//! Framecut's production diagnostics.
//!
//! - **Rotating local logs.** A `log` facade backend that formats on the caller's thread,
//!   queues the line without ever blocking (a full queue drops and counts), and writes on one
//!   thread to `<dir>/framecut.log`, rotated at a size cap (`framecut.1.log` … by default
//!   5 × 2 MiB). The writer sleeps while nothing is logged and flushes once per burst.
//! - **Session header**: app version, build id (embedded at build time, see [`build_id`]),
//!   OS and any details the app adds later (GPU, decoders) with [`Diagnostics::set_detail`].
//! - **Crash markers.** A locked marker per session; a panic hook that writes the message and
//!   backtrace synchronously. The next start reports sessions that ended without a clean exit
//!   ([`Diagnostics::previous_crashes`]), panics and native crashes alike.
//! - **Diagnostic bundles**: one zip with logs, session details, crash reports and whatever
//!   the app adds (settings, machine info, bench summaries, crash dumps), redacted by default.
//!
//! The crate is portable: no OS calls beyond `std`. The app passes OS-specific facts in.
//! Typical use (in the app's `main`):
//!
//! ```no_run
//! # fn os_version() -> String { String::new() }
//! let config = fc_diag::DiagConfig::new("/path/to/app-data/logs");
//! let session = fc_diag::SessionInfo::new("Framecut", env!("CARGO_PKG_VERSION"), os_version());
//! let diag = fc_diag::Diagnostics::start(config, session).expect("logs");
//! diag.install_logger().ok();
//! diag.install_panic_hook();
//! log::info!("started");
//! // … on a clean quit:
//! diag.end_session();
//! ```

mod bundle;
mod crash;
mod redact;
mod time;
mod writer;
mod zip;

#[cfg(test)]
mod testdir;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

pub use bundle::{Bundle, BundleFile, BundleOptions, BundleReport};
pub use crash::{CrashKind, DumpFilter, PreviousCrash};
pub use log::LevelFilter;
pub use redact::Redactor;
pub use writer::Logger;

use crash::SessionMarker;
use writer::Rotation;

/// The build identifier embedded at build time: `FRAMECUT_BUILD_ID` if it was set, else the
/// short git commit for release builds, else `dev`.
pub fn build_id() -> &'static str {
    env!("FC_DIAG_BUILD_ID")
}

/// The Cargo profile the crate was built with (`release` or `debug`).
pub fn build_profile() -> &'static str {
    env!("FC_DIAG_BUILD_PROFILE")
}

/// A level named in the environment variable `var` (`error`, `warn`, `info`, `debug`,
/// `trace`, `off`), if it holds one.
pub fn level_from_env(var: &str) -> Option<LevelFilter> {
    std::env::var(var).ok()?.trim().parse().ok()
}

/// Where and how much to log.
#[derive(Debug, Clone)]
pub struct DiagConfig {
    /// Folder for logs, session markers (`sessions/`) and nothing else. Created if missing.
    pub dir: PathBuf,
    /// Log file name without extension.
    pub file_stem: String,
    pub max_file_bytes: u64,
    /// Files kept, the current one included.
    pub max_files: usize,
    pub level: LevelFilter,
    /// Lines queued before new ones are dropped.
    pub queue_capacity: usize,
    /// Also write every line to stderr (development builds).
    pub echo_stderr: bool,
}

impl DiagConfig {
    /// Defaults: `framecut.log`, 5 × 2 MiB, `Info`, a 4096-line queue, no stderr copy.
    pub fn new(dir: impl Into<PathBuf>) -> DiagConfig {
        DiagConfig {
            dir: dir.into(),
            file_stem: "framecut".into(),
            max_file_bytes: 2 * 1024 * 1024,
            max_files: 5,
            level: LevelFilter::Info,
            queue_capacity: 4096,
            echo_stderr: false,
        }
    }
}

/// Facts for the session header. OS-specific values come from the app.
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    pub app_name: String,
    pub app_version: String,
    /// e.g. "Windows 11 Pro 10.0.26300".
    pub os: String,
    /// Further `key: value` lines (GPU, decoders, power source …).
    pub details: Vec<(String, String)>,
}

impl SessionInfo {
    pub fn new(
        app_name: impl Into<String>,
        app_version: impl Into<String>,
        os: impl Into<String>,
    ) -> SessionInfo {
        SessionInfo {
            app_name: app_name.into(),
            app_version: app_version.into(),
            os: os.into(),
            details: Vec::new(),
        }
    }

    pub fn detail(mut self, key: impl Into<String>, value: impl Into<String>) -> SessionInfo {
        self.details.push((key.into(), value.into()));
        self
    }
}

struct Inner {
    config: DiagConfig,
    rotation: Rotation,
    logger: Logger,
    session_id: String,
    started: String,
    info: Mutex<SessionInfo>,
    marker: Mutex<SessionMarker>,
    panic_path: PathBuf,
    crashes: Mutex<Vec<PreviousCrash>>,
    dump_dirs: Mutex<Vec<(PathBuf, DumpFilter)>>,
    ended: AtomicBool,
    /// Held for the session by the instance that owns `framecut.log`.
    _instance_lock: Option<File>,
}

/// The diagnostics of one app session. Cheap to clone; share it freely.
///
/// Call [`Diagnostics::end_session`] on a clean quit. A session that never calls it is
/// reported as a crash at the next start, which is what a crash looks like.
#[derive(Clone)]
pub struct Diagnostics {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Diagnostics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Diagnostics")
            .field("dir", &self.inner.config.dir)
            .field("session", &self.inner.session_id)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Diagnostics {
    /// Opens the log folder, finds crashed earlier sessions, marks this one as running,
    /// starts the writer thread and writes the session header. Doesn't install anything
    /// process-wide; see [`Diagnostics::install_logger`] and
    /// [`Diagnostics::install_panic_hook`].
    pub fn start(config: DiagConfig, info: SessionInfo) -> io::Result<Diagnostics> {
        fs::create_dir_all(&config.dir)?;
        let sessions = config.dir.join("sessions");
        let pid = std::process::id();
        // One instance owns `framecut.log`; others (a second window, a test run) write
        // `framecut-<pid>.log` so their rotations don't collide.
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(config.dir.join(format!("{}.lock", config.file_stem)))?;
        // Only "another instance holds it" makes this one secondary: on a file system
        // without locks every start would otherwise open a new file that is never pruned.
        let primary = !matches!(lock_file.try_lock(), Err(fs::TryLockError::WouldBlock));
        let stem = if primary {
            writer::prune_other_instances(&config.dir, &config.file_stem, config.max_files);
            config.file_stem.clone()
        } else {
            format!("{}-{pid}", config.file_stem)
        };
        let rotation = Rotation {
            dir: config.dir.clone(),
            stem,
            max_file_bytes: config.max_file_bytes,
            max_files: config.max_files,
        };

        let now = SystemTime::now();
        // `<ms>-<pid>`, with a counter when one process starts several sessions (tests).
        static STARTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = STARTED.fetch_add(1, Ordering::Relaxed);
        let session_id = match n {
            0 => format!("{}-{pid}", time::unix_millis(now)),
            n => format!("{}-{pid}-{n}", time::unix_millis(now)),
        };
        let started = time::Utc::of(now).iso();
        let crashes = crash::collect(&sessions, &session_id);
        let marker_text = format!(
            "started={started}\napp={} {}\nbuild={} ({})\nos={}\n",
            info.app_name,
            info.app_version,
            build_id(),
            build_profile(),
            info.os
        );
        let marker = SessionMarker::create(&sessions, &session_id, &marker_text)?;
        let panic_path = marker.panic_path();
        let logger = Logger::start(
            rotation.clone(),
            config.level,
            config.queue_capacity,
            config.echo_stderr,
        )?;

        let diag = Diagnostics {
            inner: Arc::new(Inner {
                config,
                rotation,
                logger,
                session_id,
                started,
                info: Mutex::new(info),
                marker: Mutex::new(marker),
                panic_path,
                crashes: Mutex::new(crashes),
                dump_dirs: Mutex::new(Vec::new()),
                ended: AtomicBool::new(false),
                _instance_lock: primary.then_some(lock_file),
            }),
        };
        diag.write_header();
        Ok(diag)
    }

    fn write_header(&self) {
        let i = &self.inner;
        let info = lock(&i.info);
        let l = &i.logger;
        l.write_line(format!(
            "==== {} {} · build {} ({}) · session {} · started {}",
            info.app_name,
            info.app_version,
            build_id(),
            build_profile(),
            i.session_id,
            i.started
        ));
        l.write_line(format!("os: {}", info.os));
        for (k, v) in &info.details {
            l.write_line(format!("{k}: {v}"));
        }
        for c in lock(&i.crashes).iter() {
            let how = match c.kind {
                CrashKind::Panic(_) => "panicked",
                CrashKind::Unclean => "ended without a clean exit",
            };
            l.write_line(format!(
                "{} WARN  [{}] fc_diag: previous session {} {how}",
                time::now_iso(),
                thread_name(),
                c.session
            ));
        }
    }

    /// Makes this the `log` crate's logger and sets the maximum level. Fails if another
    /// logger was installed first.
    pub fn install_logger(&self) -> Result<(), log::SetLoggerError> {
        let logger: &'static Logger = Box::leak(Box::new(self.inner.logger.clone()));
        log::set_logger(logger)?;
        log::set_max_level(self.inner.config.level);
        Ok(())
    }

    /// Installs a panic hook that writes the panic and a backtrace to the session's panic
    /// file (synchronously) and to the log (flushed, at most 2 s), then calls the hook that
    /// was installed before.
    pub fn install_panic_hook(&self) {
        let diag = self.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            thread_local! {
                static IN_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            }
            if !IN_HOOK.with(|f| f.replace(true)) {
                let payload = info.payload();
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "(non-text panic payload)".to_owned());
                let location = info
                    .location()
                    .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                    .unwrap_or_else(|| "unknown location".to_owned());
                let backtrace = std::backtrace::Backtrace::force_capture();
                diag.record_panic(&message, &location, &backtrace.to_string());
                IN_HOOK.with(|f| f.set(false));
            }
            previous(info);
        }));
    }

    /// Writes a panic report: to the panic file first (it must survive an abort), then to
    /// the log, flushed with a bounded wait.
    pub(crate) fn record_panic(&self, message: &str, location: &str, backtrace: &str) {
        let i = &self.inner;
        let text = format!(
            "==== panic in thread '{}' at {location} · {} · build {} · session {}\n{message}\n\nbacktrace:\n{backtrace}",
            thread_name(),
            time::now_iso(),
            build_id(),
            i.session_id,
        );
        if let Err(e) = crash::append_panic(&i.panic_path, &text) {
            // Not `eprintln!`: it panics when stderr is gone, and a panic in the hook aborts.
            let _ = writeln!(std::io::stderr(), "framecut: cannot record the panic: {e}");
        }
        i.logger.write_line(format!(
            "{} ERROR [{}] panic: {text}",
            time::now_iso(),
            thread_name()
        ));
        i.logger.flush_timeout(Duration::from_secs(2));
    }

    /// The log handle, for code that writes raw lines.
    pub fn logger(&self) -> &Logger {
        &self.inner.logger
    }

    /// This session's id, `<unix ms>-<pid>`.
    pub fn session_id(&self) -> &str {
        &self.inner.session_id
    }

    /// The log folder.
    pub fn dir(&self) -> &Path {
        &self.inner.config.dir
    }

    /// The current log file of this instance.
    pub fn log_path(&self) -> PathBuf {
        self.inner.rotation.path(0)
    }

    /// Adds or replaces a session detail (the GPU once the device exists, decoders, …),
    /// logs it, and keeps it for the bundle's `session.txt`.
    pub fn set_detail(&self, key: &str, value: &str) {
        {
            let mut info = lock(&self.inner.info);
            match info.details.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = value.to_owned(),
                None => info.details.push((key.to_owned(), value.to_owned())),
            }
        }
        self.inner.logger.write_line(format!(
            "{} INFO  [{}] session: {key}: {value}",
            time::now_iso(),
            thread_name()
        ));
    }

    /// Earlier sessions that ended without a clean exit and haven't been dismissed, newest
    /// first. The app offers to save a report when this isn't empty.
    pub fn previous_crashes(&self) -> Vec<PreviousCrash> {
        lock(&self.inner.crashes).clone()
    }

    /// Forgets the reported crashes (the user saved the report or declined).
    pub fn dismiss_previous_crashes(&self) -> io::Result<()> {
        let mut crashes = lock(&self.inner.crashes);
        crash::dismiss(&self.inner.config.dir.join("sessions"), &crashes)?;
        crashes.clear();
        Ok(())
    }

    /// Registers a folder native crash dumps are written to, and the test that picks this
    /// program's dumps out of it ([`DumpFilter`]; other programs may write to the same
    /// folder). Bundles include its newest dumps the filter accepts when asked to
    /// ([`BundleOptions::include_crash_dumps`]). Registering a folder again replaces its
    /// filter.
    pub fn add_crash_dump_dir(&self, dir: impl Into<PathBuf>, is_ours: DumpFilter) {
        bundle::add_dump_dir(&mut lock(&self.inner.dump_dirs), dir.into(), is_ours);
    }

    /// This program's dumps (by each folder's filter) in the registered folders, written at
    /// or after `unix_ms` (a crashed session's [`PreviousCrash::started_unix_ms`]), newest
    /// first.
    pub fn crash_dumps_since(&self, unix_ms: u64) -> Vec<PathBuf> {
        let since = SystemTime::UNIX_EPOCH + Duration::from_millis(unix_ms);
        crash::newest_files(&lock(&self.inner.dump_dirs), Some(since), 16)
    }

    /// Waits until everything logged so far is on disk, at most `timeout`.
    pub fn flush(&self, timeout: Duration) -> bool {
        self.inner.logger.flush_timeout(timeout)
    }

    /// A clean exit: notes it, flushes the log (at most 2 s), stops the writer and removes the
    /// session marker. Idempotent. Logging after it is ignored.
    pub fn end_session(&self) {
        if self.inner.ended.swap(true, Ordering::SeqCst) {
            return;
        }
        let l = &self.inner.logger;
        l.write_line(format!(
            "{} INFO  [{}] fc_diag: session {} ended cleanly",
            time::now_iso(),
            thread_name(),
            self.inner.session_id
        ));
        l.stop(Duration::from_secs(2));
        lock(&self.inner.marker).end();
    }

    /// The end of a session that can't go on, for `why`: notes it like a panic, so the next start
    /// finds a crashed session and its report the reason. Flushes the log (at most 2 s) and stops
    /// the writer; the session then doesn't end cleanly any more.
    pub fn end_failed(&self, why: &str) {
        let i = &self.inner;
        if i.ended.swap(true, Ordering::SeqCst) {
            return;
        }
        let text = format!(
            "==== gave up · {} · build {} · session {}\n{why}",
            time::now_iso(),
            build_id(),
            i.session_id,
        );
        if let Err(e) = crash::append_panic(&i.panic_path, &text) {
            let _ = writeln!(
                std::io::stderr(),
                "framecut: cannot record the failure: {e}"
            );
        }
        i.logger.write_line(format!(
            "{} ERROR [{}] {why}",
            time::now_iso(),
            thread_name()
        ));
        i.logger.stop(Duration::from_secs(2));
    }

    /// A bundle with this session's details, the logs of every instance, and the reports of
    /// crashed sessions; dump folders registered with [`Diagnostics::add_crash_dump_dir`].
    /// Add settings, machine information and bench summaries, then
    /// [`Bundle::write_zip`] it off the UI thread.
    pub fn bundle(&self) -> Bundle {
        self.flush(Duration::from_secs(2));
        let i = &self.inner;
        let info = lock(&i.info).clone();
        let mut b = Bundle::new(format!("{} diagnostic report", info.app_name));
        let mut s = format!(
            "app: {} {}\nbuild: {} ({})\nsession: {}\nstarted: {}\nos: {}\n",
            info.app_name,
            info.app_version,
            build_id(),
            build_profile(),
            i.session_id,
            i.started,
            info.os
        );
        for (k, v) in &info.details {
            s.push_str(&format!("{k}: {v}\n"));
        }
        b.add_text("session.txt", s);

        // Logs: this set and those of other instances, newest first.
        let mut logs = i.rotation.existing();
        logs.reverse();
        let primary = Rotation {
            stem: i.config.file_stem.clone(),
            ..i.rotation.clone()
        };
        for p in primary.existing().into_iter().rev() {
            if !logs.contains(&p) {
                logs.push(p);
            }
        }
        let prefix = format!("{}-", i.config.file_stem);
        if let Ok(entries) = fs::read_dir(&i.config.dir) {
            let mut others: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().is_some_and(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with(&prefix) && n.ends_with(".log")
                    })
                })
                .filter(|p| !logs.contains(p))
                .collect();
            others.sort();
            logs.extend(others);
        }
        for p in logs {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            b.add_text_file(&format!("logs/{name}"), p);
        }

        let sessions = i.config.dir.join("sessions");
        for c in lock(&i.crashes).iter() {
            let mut text = format!("session {}\n{}\n", c.session, c.details);
            match &c.kind {
                CrashKind::Panic(p) => text.push_str(p),
                CrashKind::Unclean => text.push_str(
                    "No clean exit and no panic: a native crash, a forced quit or a power loss.\n",
                ),
            }
            b.add_text(&format!("crashes/{}.txt", c.session), text);
        }
        // This session's own panics, if any (a report saved from a panic handler).
        b.add_text_file(
            &format!("crashes/{}.panic.txt", i.session_id),
            sessions.join(format!("{}.panic", i.session_id)),
        );
        for (d, is_ours) in lock(&i.dump_dirs).iter() {
            b.add_crash_dump_dir(d, *is_ours);
        }
        b
    }
}

fn thread_name() -> String {
    std::thread::current().name().unwrap_or("?").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    fn config(dir: &Path) -> DiagConfig {
        DiagConfig {
            max_file_bytes: 64 * 1024,
            max_files: 3,
            ..DiagConfig::new(dir)
        }
    }

    fn info() -> SessionInfo {
        SessionInfo::new("Framecut", "0.1.0", "TestOS 1.0").detail("gpu", "Example GPU")
    }

    #[test]
    fn build_id_is_embedded() {
        assert!(!build_id().is_empty());
        assert!(!build_profile().is_empty());
    }

    #[test]
    fn header_and_clean_exit() {
        let dir = TestDir::new("session");
        let d = Diagnostics::start(config(dir.path()), info()).unwrap();
        d.set_detail("decoders", "hw:test");
        d.logger().write_line("hello");
        assert!(d.flush(Duration::from_secs(5)));
        let log = fs::read_to_string(d.log_path()).unwrap();
        assert!(log.contains("==== Framecut 0.1.0 · build "), "{log}");
        assert!(log.contains("os: TestOS 1.0"));
        assert!(log.contains("gpu: Example GPU"));
        assert!(log.contains("session: decoders: hw:test"));
        assert!(log.contains("hello"));
        d.end_session();
        d.end_session();
        let log = fs::read_to_string(d.log_path()).unwrap();
        assert!(log.contains("ended cleanly"));
        // Nothing to report next time.
        let next = Diagnostics::start(config(dir.path()), info()).unwrap();
        assert!(next.previous_crashes().is_empty());
        next.end_session();
    }

    #[test]
    fn a_panicked_session_is_reported_next_time_and_bundled() {
        let dir = TestDir::new("panic");
        let d = Diagnostics::start(config(dir.path()), info()).unwrap();
        d.record_panic("index out of bounds", "src/x.rs:1:2", "  0: frame");
        let crashed = d.session_id().to_owned();
        drop(d); // no end_session: the process "died"

        let next = Diagnostics::start(config(dir.path()), info()).unwrap();
        let crashes = next.previous_crashes();
        assert_eq!(crashes.len(), 1);
        assert_eq!(crashes[0].session, crashed);
        match &crashes[0].kind {
            CrashKind::Panic(t) => {
                assert!(t.contains("index out of bounds") && t.contains("src/x.rs:1:2"));
                assert!(t.contains("backtrace:\n  0: frame"));
            }
            other => panic!("{other:?}"),
        }
        assert!(next.flush(Duration::from_secs(5)));
        let log = fs::read_to_string(next.log_path()).unwrap();
        assert!(log.contains("ERROR") && log.contains("index out of bounds"));
        assert!(log.contains(&format!("previous session {crashed} panicked")));

        let dumps = dir.path().join("dumps");
        fs::create_dir_all(&dumps).unwrap();
        fs::write(dumps.join("framecut.dmp"), b"MDMP").unwrap();
        // Another program's dump in the same folder is never ours.
        fs::write(dumps.join("other.exe.7.dmp"), b"MDMP").unwrap();
        fn ours(path: &Path) -> bool {
            path.file_name().is_some_and(|n| n == "framecut.dmp")
        }
        next.add_crash_dump_dir(dumps.as_path(), |_| false);
        assert!(
            next.crash_dumps_since(0).is_empty(),
            "the filter knows none"
        );
        next.add_crash_dump_dir(dumps.as_path(), ours);
        assert_eq!(
            next.crash_dumps_since(crashes[0].started_unix_ms),
            [dumps.join("framecut.dmp")]
        );

        let dest = dir.path().join("report.zip");
        let options = BundleOptions {
            include_crash_dumps: true,
            ..BundleOptions::default()
        };
        let report = next.bundle().write_zip(&dest, &options).unwrap();
        assert!(report.files.contains(&"session.txt".to_owned()));
        assert!(report.files.contains(&"logs/framecut.log".to_owned()));
        assert!(report.files.contains(&format!("crashes/{crashed}.txt")));
        assert!(
            report
                .files
                .contains(&"crash-dumps/framecut.dmp".to_owned())
        );
        assert!(!report.files.iter().any(|f| f.contains("other")));

        next.dismiss_previous_crashes().unwrap();
        assert!(next.previous_crashes().is_empty());
        next.end_session();
        let third = Diagnostics::start(config(dir.path()), info()).unwrap();
        assert!(third.previous_crashes().is_empty());
        third.end_session();
    }

    #[test]
    fn a_session_that_gave_up_is_reported_next_time_with_its_reason() {
        let dir = TestDir::new("gave-up");
        let d = Diagnostics::start(config(dir.path()), info()).unwrap();
        d.end_failed("no graphics device");
        d.end_session(); // too late to call it clean
        let log = fs::read_to_string(d.log_path()).unwrap();
        assert!(log.contains("no graphics device"), "{log}");
        assert!(!log.contains("ended cleanly"), "{log}");
        drop(d);
        let next = Diagnostics::start(config(dir.path()), info()).unwrap();
        match next.previous_crashes().as_slice() {
            [c] => assert!(
                matches!(&c.kind, CrashKind::Panic(t) if t.contains("no graphics device")),
                "{c:?}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_second_instance_logs_to_its_own_file() {
        let dir = TestDir::new("second");
        let a = Diagnostics::start(config(dir.path()), info()).unwrap();
        let b = Diagnostics::start(config(dir.path()), info()).unwrap();
        assert_ne!(a.log_path(), b.log_path());
        // A live instance isn't a crash.
        assert!(b.previous_crashes().is_empty());
        b.logger().write_line("from b");
        b.flush(Duration::from_secs(5));
        let files = a.bundle().render(&BundleOptions::default()).0;
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"logs/framecut.log"));
        assert!(
            names.iter().any(|n| n.starts_with("logs/framecut-")),
            "{names:?}"
        );
        a.end_session();
        b.end_session();
    }

    #[test]
    fn level_parsing() {
        assert_eq!(
            "debug".parse::<LevelFilter>().ok(),
            Some(LevelFilter::Debug)
        );
        assert_eq!(level_from_env("FC_DIAG_SURELY_UNSET_VARIABLE"), None);
    }
}
