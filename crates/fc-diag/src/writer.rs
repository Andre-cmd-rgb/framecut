//! The log writer: callers format a line and hand it to a bounded queue; one thread writes
//! it to size-capped rotating files.
//!
//! Logging never blocks the caller: when the queue is full the line is dropped and counted,
//! and the writer notes how many were lost. The writer sleeps in a blocking receive while
//! nothing is logged (no timers, no polling) and flushes its buffer each time the queue runs
//! empty, so a burst costs one write.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use log::{LevelFilter, Log, Metadata, Record};

use crate::time::now_iso;

pub(crate) enum Msg {
    Line(String),
    Flush(SyncSender<()>),
    Stop,
    #[cfg(test)]
    Pause(Receiver<()>),
}

/// Rotation limits for one set of log files.
#[derive(Debug, Clone)]
pub(crate) struct Rotation {
    pub dir: PathBuf,
    pub stem: String,
    pub max_file_bytes: u64,
    pub max_files: usize,
}

impl Rotation {
    /// `stem.log` for the current file, `stem.N.log` for older ones (1 = newest).
    pub fn path(&self, index: usize) -> PathBuf {
        if index == 0 {
            self.dir.join(format!("{}.log", self.stem))
        } else {
            self.dir.join(format!("{}.{index}.log", self.stem))
        }
    }

    /// Existing files of this set, oldest first.
    pub fn existing(&self) -> Vec<PathBuf> {
        (0..self.max_files.max(1))
            .rev()
            .map(|i| self.path(i))
            .filter(|p| p.is_file())
            .collect()
    }
}

/// Appends lines to `stem.log`, rotating it when the next line would pass the cap.
pub(crate) struct RotatingFile {
    rotation: Rotation,
    file: Option<BufWriter<File>>,
    size: u64,
    failed: bool,
}

impl RotatingFile {
    pub fn new(rotation: Rotation) -> RotatingFile {
        RotatingFile {
            rotation,
            file: None,
            size: 0,
            failed: false,
        }
    }

    /// Opens `stem.log`, appending, or emptied when `start_over`. Makes the folder again if
    /// it was removed while running (a cleanup tool), so logging recovers.
    fn open(&mut self, start_over: bool) -> io::Result<()> {
        let path = self.rotation.path(0);
        let open = || {
            let mut o = OpenOptions::new();
            o.create(true);
            if start_over {
                o.write(true).truncate(true);
            } else {
                o.append(true);
            }
            o.open(&path)
        };
        let file = match open() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&self.rotation.dir)?;
                open()?
            }
            other => other?,
        };
        self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(BufWriter::with_capacity(64 * 1024, file));
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut f) = self.file.take() {
            f.flush()?;
        }
        let n = self.rotation.max_files.max(1);
        if n == 1 {
            fs::remove_file(self.rotation.path(0)).or_else(not_found_ok)?;
        } else {
            fs::remove_file(self.rotation.path(n - 1)).or_else(not_found_ok)?;
            for i in (0..n - 1).rev() {
                let from = self.rotation.path(i);
                if from.exists() {
                    fs::rename(&from, self.rotation.path(i + 1))?;
                }
            }
        }
        self.size = 0;
        Ok(())
    }

    pub fn write_line(&mut self, line: &str) {
        let cap = self.rotation.max_file_bytes.max(256);
        let line = truncate(line, cap as usize);
        let len = line.len() as u64;
        let result = (|| {
            if self.file.is_none() {
                self.open(false)?;
            }
            if self.size > 0 && self.size + len > cap {
                match self.rotate() {
                    Ok(()) => self.open(false)?,
                    Err(e) => {
                        // A program holds an older file without sharing it (a viewer that
                        // follows the log, a scanner). Retrying on every line would lose
                        // every line; start this file over instead, which keeps the cap.
                        self.open(true)?;
                        let note = format!(
                            "{} WARN  [fc-diag-log] fc_diag: cannot rotate the log ({e}); \
                             started this file over\n",
                            now_iso()
                        );
                        if note.len() as u64 + len <= cap {
                            let f = self.file.as_mut().expect("opened above");
                            f.write_all(note.as_bytes())?;
                            self.size += note.len() as u64;
                        }
                    }
                }
            }
            let f = self.file.as_mut().expect("opened above");
            f.write_all(line.as_bytes())?;
            self.size += len;
            Ok::<(), io::Error>(())
        })();
        self.report(result, false);
    }

    pub fn flush(&mut self) {
        let result = match self.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        };
        self.report(result, true);
    }

    /// Says once on stderr that logging failed; the next line tries a fresh file. Only a
    /// successful flush counts as recovered: buffered writes succeed even on a full disk.
    fn report(&mut self, result: io::Result<()>, flushed: bool) {
        match result {
            Ok(()) => {
                if flushed && self.file.is_some() {
                    self.failed = false;
                }
            }
            Err(e) => {
                self.file = None;
                if !self.failed {
                    // `eprintln!` panics when stderr is gone (a closed pipe); this runs on the
                    // writer thread, which must outlive any stderr.
                    let _ = writeln!(
                        io::stderr(),
                        "framecut: cannot write the log in {}: {e}",
                        self.rotation.dir.display()
                    );
                }
                self.failed = true;
            }
        }
    }
}

fn not_found_ok(e: io::Error) -> io::Result<()> {
    if e.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(e)
    }
}

/// Cuts `s` to at most `max` bytes on a character boundary, keeping a final newline.
fn truncate(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max.saturating_sub(5);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} ...\n", &s[..end]).into()
}

/// State shared by every [`Logger`] handle and the writer thread.
pub(crate) struct Shared {
    tx: SyncSender<Msg>,
    dropped: Arc<AtomicU64>,
    level: LevelFilter,
    writer: OnceLock<ThreadId>,
}

/// A `log::Log` that queues lines for the writer thread. Cheap to clone.
#[derive(Clone)]
pub struct Logger {
    pub(crate) shared: Arc<Shared>,
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logger")
            .field("level", &self.shared.level)
            .field("dropped", &self.shared.dropped.load(Ordering::Relaxed))
            .finish()
    }
}

impl Logger {
    /// Starts the writer thread for `rotation`.
    pub(crate) fn start(
        rotation: Rotation,
        level: LevelFilter,
        queue: usize,
        echo_stderr: bool,
    ) -> io::Result<Logger> {
        let (tx, rx) = mpsc::sync_channel(queue.max(16));
        let dropped = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(Shared {
            tx,
            dropped: Arc::clone(&dropped),
            level,
            writer: OnceLock::new(),
        });
        let file = RotatingFile::new(rotation);
        let handle = thread::Builder::new()
            .name("fc-diag-log".into())
            .spawn(move || run(rx, file, &dropped, echo_stderr))?;
        let _ = shared.writer.set(handle.thread().id());
        Ok(Logger { shared })
    }

    /// The most detailed level this logger keeps.
    pub fn level(&self) -> LevelFilter {
        self.shared.level
    }

    /// Queues one raw line (a newline is added if missing). Never blocks.
    pub fn write_line(&self, line: impl Into<String>) {
        let mut line = line.into();
        if !line.ends_with('\n') {
            line.push('\n');
        }
        self.send(Msg::Line(line));
    }

    fn send(&self, msg: Msg) -> bool {
        match self.shared.tx.try_send(msg) {
            Ok(()) => true,
            Err(TrySendError::Full(Msg::Line(_))) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(_) => false,
        }
    }

    /// Lines dropped because the queue was full and not yet noted in the log.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// Waits until everything queued so far is on disk, at most `timeout`. Returns false on
    /// timeout, when the queue is full, or when called on the writer thread itself.
    pub fn flush_timeout(&self, timeout: Duration) -> bool {
        if self.shared.writer.get() == Some(&thread::current().id()) {
            return false;
        }
        let deadline = Instant::now() + timeout;
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let mut msg = Msg::Flush(ack_tx);
        // A full queue drains quickly unless the disk hangs; retry briefly instead of blocking.
        loop {
            match self.shared.tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Full(m)) if Instant::now() < deadline => {
                    msg = m;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return false,
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        ack_rx.recv_timeout(left).is_ok()
    }

    /// Writes what is queued and stops the writer thread. Later lines are ignored.
    pub(crate) fn stop(&self, timeout: Duration) {
        self.flush_timeout(timeout);
        let _ = self.shared.tx.try_send(Msg::Stop);
    }

    #[cfg(test)]
    pub(crate) fn pause(&self) -> SyncSender<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.shared.tx.send(Msg::Pause(rx)).unwrap();
        tx
    }
}

fn run(rx: Receiver<Msg>, mut file: RotatingFile, dropped: &AtomicU64, echo: bool) {
    let mut acks = Vec::new();
    let mut stop = false;
    while let Ok(first) = rx.recv() {
        let mut next = Some(first);
        while let Some(msg) = next.take() {
            match msg {
                Msg::Line(line) => {
                    if echo {
                        let _ = io::stderr().write_all(line.as_bytes());
                    }
                    file.write_line(&line);
                }
                Msg::Flush(ack) => acks.push(ack),
                Msg::Stop => stop = true,
                #[cfg(test)]
                Msg::Pause(until) => {
                    let _ = until.recv();
                }
            }
            if !stop {
                next = rx.try_recv().ok();
            }
        }
        let lost = dropped.swap(0, Ordering::Relaxed);
        if lost > 0 {
            file.write_line(&format!(
                "{} WARN  [fc-diag-log] fc_diag: {lost} log messages dropped (queue full)\n",
                now_iso()
            ));
        }
        file.flush();
        for ack in acks.drain(..) {
            let _ = ack.try_send(());
        }
        if stop {
            break;
        }
    }
}

/// Formats a record as one line:
/// `2026-12-18T10:22:33.123Z INFO  [main] fc_app::workspace: message`
pub(crate) fn format_record(record: &Record<'_>) -> String {
    let thread = thread::current();
    let name = thread.name().unwrap_or("?");
    let mut line = format!(
        "{} {:<5} [{name}] {}: {}",
        now_iso(),
        record.level(),
        record.target(),
        record.args()
    );
    line.push('\n');
    line
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.shared.level
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            self.send(Msg::Line(format_record(record)));
        }
    }

    fn flush(&self) {
        self.flush_timeout(Duration::from_secs(2));
    }
}

/// Removes files `stem-*.log` (logs of other instances) beyond the newest `keep`.
pub(crate) fn prune_other_instances(dir: &Path, stem: &str, keep: usize) {
    let prefix = format!("{stem}-");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with(&prefix) && name.ends_with(".log")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    found.sort_by_key(|e| std::cmp::Reverse(e.0));
    for (_, path) in found.into_iter().skip(keep) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rotation(dir: &Path, max_file_bytes: u64, max_files: usize) -> Rotation {
        Rotation {
            dir: dir.to_owned(),
            stem: "framecut".into(),
            max_file_bytes,
            max_files,
        }
    }

    #[test]
    fn rotates_and_caps_the_number_of_files() {
        let dir = crate::testdir::TestDir::new("rotate");
        let r = rotation(dir.path(), 1000, 3);
        let mut f = RotatingFile::new(r.clone());
        for i in 0..100 {
            f.write_line(&format!("line {i:04} {}\n", "x".repeat(80)));
        }
        f.flush();
        assert!(r.path(0).is_file());
        assert!(r.path(1).is_file());
        assert!(r.path(2).is_file());
        assert!(!r.path(3).exists());
        for p in r.existing() {
            let len = fs::metadata(&p).unwrap().len();
            assert!(len <= 1000, "{} is {len} bytes", p.display());
        }
        // The newest line is in the current file, older ones moved to .1 and .2.
        let current = fs::read_to_string(r.path(0)).unwrap();
        assert!(current.contains("line 0099"));
        let older = fs::read_to_string(r.path(2)).unwrap();
        assert!(!older.contains("line 0099"));
        // Rotation keeps order: every line of .2 is older than every line of .1.
        let first_of = |p: PathBuf| -> u32 {
            let s = fs::read_to_string(p).unwrap();
            s[5..9].parse().unwrap()
        };
        assert!(first_of(r.path(2)) < first_of(r.path(1)));
        assert!(first_of(r.path(1)) < first_of(r.path(0)));
    }

    #[test]
    fn appends_to_an_existing_file_and_respects_its_size() {
        let dir = crate::testdir::TestDir::new("append");
        let r = rotation(dir.path(), 300, 2);
        fs::write(r.path(0), "x".repeat(250) + "\n").unwrap();
        let mut f = RotatingFile::new(r.clone());
        f.write_line(&"y".repeat(99));
        f.flush();
        assert!(fs::read_to_string(r.path(1)).unwrap().starts_with("xxx"));
        assert!(fs::read_to_string(r.path(0)).unwrap().starts_with("yyy"));
    }

    #[test]
    fn single_file_rotation_truncates() {
        let dir = crate::testdir::TestDir::new("single");
        let r = rotation(dir.path(), 300, 1);
        let mut f = RotatingFile::new(r.clone());
        for _ in 0..10 {
            f.write_line(&format!("{}\n", "z".repeat(99)));
        }
        f.flush();
        assert!(fs::metadata(r.path(0)).unwrap().len() <= 300);
        assert!(!r.path(1).exists());
    }

    #[test]
    fn a_failing_rotation_starts_the_file_over_instead_of_losing_lines() {
        let dir = crate::testdir::TestDir::new("stuck");
        let r = rotation(dir.path(), 1000, 3);
        // The oldest file can't be removed (here a folder; in life a program holding it).
        fs::create_dir_all(r.path(2).join("held")).unwrap();
        let mut f = RotatingFile::new(r.clone());
        for i in 0..100 {
            f.write_line(&format!("line {i:04} {}\n", "x".repeat(80)));
        }
        f.flush();
        let current = fs::read_to_string(r.path(0)).unwrap();
        assert!(current.contains("line 0099"), "{current}");
        assert!(current.contains("cannot rotate the log"), "{current}");
        assert!(current.len() <= 1000, "{} bytes", current.len());
        assert!(r.path(2).is_dir());
    }

    #[test]
    fn logging_recovers_when_the_folder_is_removed() {
        let dir = crate::testdir::TestDir::new("removed");
        let sub = dir.path().join("logs");
        fs::create_dir_all(&sub).unwrap();
        let r = rotation(&sub, 1 << 20, 2);
        let mut f = RotatingFile::new(r.clone());
        f.write_line("before\n");
        f.flush();
        drop(f); // a running writer keeps its handle; removal works once it is closed
        fs::remove_dir_all(&sub).unwrap();
        let mut f = RotatingFile::new(r.clone());
        f.write_line("after\n");
        f.flush();
        assert_eq!(fs::read_to_string(r.path(0)).unwrap(), "after\n");
    }

    #[test]
    fn overlong_lines_are_cut_on_a_char_boundary() {
        let s = format!("{}\n", "é".repeat(400));
        let t = truncate(&s, 300);
        assert!(t.len() <= 300);
        assert!(t.ends_with(" ...\n"));
    }

    #[test]
    fn many_threads_never_block_even_when_the_writer_stalls() {
        let dir = crate::testdir::TestDir::new("threads");
        let logger = Logger::start(
            rotation(dir.path(), 2 * 1024 * 1024, 5),
            LevelFilter::Trace,
            64,
            false,
        )
        .unwrap();
        // Stall the writer: the queue fills and further lines must be dropped, not wait.
        let release = logger.pause();
        let start = std::time::Instant::now();
        let threads: Vec<_> = (0..16)
            .map(|t| {
                let l = logger.clone();
                thread::spawn(move || {
                    for i in 0..2000 {
                        l.write_line(format!("thread {t} line {i}"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "logging took {elapsed:?}"
        );
        assert!(logger.dropped() > 0);
        release.send(()).unwrap();
        assert!(logger.flush_timeout(Duration::from_secs(10)));
        let text = fs::read_to_string(dir.path().join("framecut.log")).unwrap();
        let written = text.lines().filter(|l| l.starts_with("thread ")).count();
        assert!(written >= 64, "{written} lines written");
        assert!(text.contains("log messages dropped"));
        logger.stop(Duration::from_secs(5));
    }

    #[test]
    fn many_threads_all_lines_arrive_when_the_queue_keeps_up() {
        let dir = crate::testdir::TestDir::new("arrive");
        let logger = Logger::start(
            rotation(dir.path(), 64 * 1024 * 1024, 2),
            LevelFilter::Trace,
            1 << 16,
            false,
        )
        .unwrap();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let l = logger.clone();
                thread::spawn(move || {
                    for i in 0..1000 {
                        l.write_line(format!("t{t} {i}"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert!(logger.flush_timeout(Duration::from_secs(10)));
        let text = fs::read_to_string(dir.path().join("framecut.log")).unwrap();
        assert_eq!(text.lines().count(), 8000);
        logger.stop(Duration::from_secs(5));
    }
}
