//! Imports in progress and what they could not read: the model behind the strip at the bottom
//! of the media browser (`ui/import_strip.rs`), and the commands that start them.
//!
//! An import runs entirely on the catalog's threads (looking for files, probing them, pairing
//! proxies); clips appear in the browser as they are read. A file that fails is listed by name
//! with a plain reason until it is read after all or the user dismisses it, never just counted.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use fc_catalog::{FailureKind, ImportSummary};
use fc_core::MediaId;
use futures::channel::oneshot::Canceled;
use gpui::{Context, PathPromptOptions, Window};

use crate::notice::Notice;
use crate::workspace::{Page, Workspace};

/// Why a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// The user added files or folders.
    Import,
    /// The project's own sources are read: it was opened, or some were looked for again.
    Sources,
}

/// One running job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportProgress {
    pub job: u64,
    pub purpose: Purpose,
    /// What is imported: a folder's or file's name, or how many items.
    pub source: String,
    /// How many clips there are, once every folder was looked through.
    total: Option<usize>,
    /// Clips read, and files that could not be.
    read: usize,
    /// New clips, and files the project already had (also as a copy elsewhere).
    added: usize,
    known: usize,
    /// How many of them end before they should.
    incomplete: usize,
    /// Files that were listed as failures.
    failed: usize,
    /// Copies of sources the project is missing: where they were found.
    pub found_lost: Vec<(MediaId, PathBuf)>,
    pub stopping: bool,
}

impl ImportProgress {
    /// `Importing Card 1: 12 of 40`.
    pub fn text(&self) -> String {
        if self.stopping {
            return format!("Stopping the import of {}\u{2026}", self.source);
        }
        // How far comes first: the media browser is narrow, and names can be long.
        let (doing, from) = match self.purpose {
            Purpose::Import => ("Importing", format!(" from {}", self.source)),
            Purpose::Sources => ("Reading the project's media:", String::new()),
        };
        match (self.total, self.read) {
            (None, 0) if self.purpose == Purpose::Import => {
                format!("Looking for clips in {}\u{2026}", self.source)
            }
            (None, 0) => "Reading the project's media\u{2026}".to_string(),
            (None, n) => format!("{doing} {n}{from}\u{2026}"),
            (Some(total), n) if n >= total => format!("Checking camera proxies{from}\u{2026}"),
            (Some(total), n) => format!("{doing} {n} of {total}{from}"),
        }
    }

    /// How far it is, from 0 to 1, once the number of clips is known.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.filter(|t| *t > 0)?;
        Some((self.read as f32 / total as f32).min(1.0))
    }
}

/// A file that could not be imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportFailure {
    pub path: PathBuf,
    /// Its file name, or the whole path of a folder or drive.
    pub name: String,
    /// Why, in plain words.
    pub reason: String,
}

/// Why a file could not be read, in plain words. `None`: it holds neither picture nor sound.
pub fn failure_reason(kind: Option<FailureKind>) -> &'static str {
    match kind {
        Some(FailureKind::NotFound) => "It is not there any more.",
        Some(FailureKind::Unreadable) => {
            "It can't be opened. Is its disk connected, and may you read it?"
        }
        Some(FailureKind::Unsupported) => "Framecut doesn't read this kind of file.",
        Some(FailureKind::Damaged) => "It is damaged or incomplete.",
        Some(FailureKind::NoLength) => {
            "It doesn't say when its pictures are shown. If it wasn't copied completely, copy it \
             again; otherwise convert it to MOV or MP4."
        }
        Some(FailureKind::Name) => {
            "Its name or a folder's has characters that can't be saved. Rename it and try again."
        }
        Some(FailureKind::Internal) => "Something went wrong while reading it. Try again.",
        None => "It has no picture or sound.",
    }
}

/// A file's name for messages: its last part, or the whole path of a drive.
pub fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// What an import of `paths` is called: the one item's name, or their number.
pub fn source_name(paths: &[PathBuf]) -> String {
    match paths {
        [one] => display_name(one),
        many => format!("{} items", many.len()),
    }
}

/// Every running job and every failure not dealt with yet, oldest first.
#[derive(Debug, Default)]
pub struct Imports {
    jobs: Vec<ImportProgress>,
    failures: Vec<ImportFailure>,
}

impl Imports {
    pub fn jobs(&self) -> &[ImportProgress] {
        &self.jobs
    }

    pub fn failures(&self) -> &[ImportFailure] {
        &self.failures
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty() && self.failures.is_empty()
    }

    /// Forgets everything: another project was opened.
    pub fn clear(&mut self) {
        *self = Imports::default();
    }

    pub fn started(&mut self, job: u64, purpose: Purpose, source: String) {
        self.jobs.push(ImportProgress {
            job,
            purpose,
            source,
            total: None,
            read: 0,
            added: 0,
            known: 0,
            incomplete: 0,
            failed: 0,
            found_lost: Vec::new(),
            stopping: false,
        });
    }

    fn job(&mut self, job: u64) -> Option<&mut ImportProgress> {
        self.jobs.iter_mut().find(|j| j.job == job)
    }

    pub fn purpose(&self, job: u64) -> Option<Purpose> {
        self.jobs.iter().find(|j| j.job == job).map(|j| j.purpose)
    }

    pub fn scanned(&mut self, job: u64, clips: usize) {
        if let Some(j) = self.job(job) {
            j.total = Some(clips);
        }
    }

    /// A clip of `job` was read: `added` new ones came into the project. One that is read after
    /// all is no failure any more.
    pub fn read(&mut self, job: u64, path: &Path, added: bool) {
        self.failures.retain(|f| f.path != path);
        if let Some(j) = self.job(job) {
            j.read += 1;
            if added {
                j.added += 1;
            } else {
                j.known += 1;
            }
        }
    }

    /// A clip that `job` read ends before it should.
    pub fn incomplete(&mut self, job: u64) {
        if let Some(j) = self.job(job) {
            j.incomplete += 1;
        }
    }

    /// `path` holds the footage of `media`, which the project is missing.
    pub fn found_lost(&mut self, job: u64, media: MediaId, path: PathBuf) {
        if let Some(j) = self.job(job) {
            j.found_lost.push((media, path));
        }
    }

    /// A file of `job` could not be read. The project's own sources say so themselves; other
    /// files are listed.
    pub fn failed(&mut self, job: u64, path: PathBuf, reason: &str) {
        let Some(j) = self.job(job) else {
            return;
        };
        j.read += 1;
        if j.purpose == Purpose::Sources {
            return;
        }
        j.failed += 1;
        let failure = ImportFailure {
            name: display_name(&path),
            path,
            reason: reason.to_string(),
        };
        match self.failures.iter_mut().find(|f| f.path == failure.path) {
            Some(f) => *f = failure,
            None => self.failures.push(failure),
        }
    }

    pub fn stopping(&mut self, job: u64) {
        if let Some(j) = self.job(job) {
            j.stopping = true;
        }
    }

    /// `job` ended: it no longer shows.
    pub fn finished(&mut self, job: u64) -> Option<ImportProgress> {
        let at = self.jobs.iter().position(|j| j.job == job)?;
        Some(self.jobs.remove(at))
    }

    pub fn dismiss(&mut self, path: &Path) {
        self.failures.retain(|f| f.path != path);
    }

    /// Takes every failure off the list, to try them again.
    pub fn take_failures(&mut self) -> Vec<PathBuf> {
        self.failures.drain(..).map(|f| f.path).collect()
    }
}

/// The status bar message for a finished import.
pub fn import_message(job: &ImportProgress, s: &ImportSummary) -> (String, bool) {
    let clips = |n: usize| match n {
        1 => "1 clip".to_string(),
        n => format!("{n} clips"),
    };
    let nothing = job.added == 0 && job.known == 0;
    let mut text = match (s.cancelled, job.added) {
        (true, 0) => format!("Import of {} stopped", job.source),
        (true, n) => format!("Import stopped: {} added from {}", clips(n), job.source),
        (false, 0) if job.known > 0 => {
            format!("Everything in {} is already in this project", job.source)
        }
        (false, 0) if job.failed + s.skipped > 0 => {
            format!("Nothing imported from {}", job.source)
        }
        (false, 0) => format!("No clips found in {}", job.source),
        (false, n) => format!("Imported {} from {}", clips(n), job.source),
    };
    if job.added > 0 {
        if job.known > 0 {
            text.push_str(&format!(" \u{b7} {} already here", job.known));
        }
        let checked = s.verified + s.not_usable;
        if s.proxies > 0 {
            text.push_str(&match s.proxies {
                1 => " \u{b7} 1 camera proxy".to_string(),
                n => format!(" \u{b7} {n} camera proxies"),
            });
            if s.deferred > 0 && checked < s.proxies {
                text.push_str(", checked when opened");
            }
        }
    }
    match job.incomplete {
        0 => {}
        1 => text.push_str(" \u{b7} 1 file is incomplete"),
        n => text.push_str(&format!(" \u{b7} {n} files are incomplete")),
    }
    if job.failed > 0 {
        text.push_str(&format!(" \u{b7} {} could not be used", job.failed));
    }
    (text, (nothing && !s.cancelled) || job.incomplete > 0)
}

impl Workspace {
    /// "Import files…": the system's file picker, which can't also pick folders on every
    /// system.
    pub fn import_files(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.prompt_import(true, cx);
    }

    /// "Import folder…": whole folders with everything below them.
    pub fn import_folder(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.prompt_import(false, cx);
    }

    fn prompt_import(&mut self, files: bool, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files,
            directories: !files,
            multiple: true,
            prompt: Some("Import".into()),
        });
        cx.spawn(async move |this, cx| {
            let chosen = chosen.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(paths) = this.picked(chosen, cx) {
                    this.import_paths(&paths, cx);
                }
            });
        })
        .detach();
    }

    /// What was chosen in a file picker; `None` when it was closed without a choice. One that
    /// failed (it didn't open, or gave something that is no file) is said in the status bar.
    pub(crate) fn picked<T>(
        &mut self,
        answer: Result<gpui::Result<Option<T>>, Canceled>,
        cx: &mut Context<Self>,
    ) -> Option<T> {
        match answer {
            Ok(Ok(chosen)) => chosen,
            Ok(Err(e)) => {
                log::warn!("the file picker failed: {e:#}");
                self.show_message(format!("The file picker didn't work: {e}"), true, cx);
                None
            }
            Err(Canceled) => None,
        }
    }

    /// Files dropped on the window: a project alone opens, anything else is imported.
    pub fn drop_paths(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        match paths {
            [one] if is_project_path(one) => {
                let path = one.clone();
                self.confirm_discard(
                    window,
                    cx,
                    Box::new(move |this, window, cx| this.open_project_at(path, window, cx)),
                );
            }
            _ => self.import_paths(paths, cx),
        }
    }

    /// Imports chosen folders and files through the catalog.
    pub fn import_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let source = source_name(paths);
        // The clips it brings are not in the Toolbox.
        self.toolbox.open = false;
        // Progress and failures show in the media browser; pages without it say what goes on.
        if self.page == Page::Edit && !self.layout.media_open {
            self.layout.media_open = true;
            self.save_settings();
        } else if !matches!(self.page, Page::Edit | Page::Media) {
            self.show_message(format!("Importing {source}\u{2026}"), false, cx);
        }
        let job = self.library.import(paths.to_vec());
        self.bin.imports.started(job, Purpose::Import, source);
        self.library_rev += 1;
        cx.notify();
    }

    /// Stops an import; what it read stays.
    pub fn cancel_import(&mut self, job: u64, cx: &mut Context<Self>) {
        self.library.cancel(job);
        self.bin.imports.stopping(job);
        self.library_rev += 1;
        cx.notify();
    }

    /// Stops every import.
    pub fn cancel_imports(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let running: Vec<u64> = self
            .bin
            .imports
            .jobs()
            .iter()
            .filter(|j| j.purpose == Purpose::Import)
            .map(|j| j.job)
            .collect();
        for job in running {
            self.cancel_import(job, cx);
        }
    }

    /// Reads the files that failed again (`None`: all of them).
    pub fn retry_import(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let paths = match path {
            Some(p) => {
                self.bin.imports.dismiss(&p);
                vec![p]
            }
            None => self.bin.imports.take_failures(),
        };
        self.import_paths(&paths, cx);
    }

    /// Takes failed files off the list (`None`: all of them).
    pub fn dismiss_failures(&mut self, path: Option<&Path>, cx: &mut Context<Self>) {
        match path {
            Some(p) => self.bin.imports.dismiss(p),
            None => {
                let _ = self.bin.imports.take_failures();
            }
        }
        self.library_rev += 1;
        cx.notify();
    }

    /// An import ended: says what came of it. If it met footage the project is missing, offers
    /// to relink that.
    pub(crate) fn import_ended(
        &mut self,
        job: ImportProgress,
        summary: &ImportSummary,
        cx: &mut Context<Self>,
    ) {
        if job.purpose == Purpose::Sources {
            return;
        }
        let (mut text, error) = import_message(&job, summary);
        let lost: HashSet<MediaId> = job
            .found_lost
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| self.media_item(*id).is_some_and(|m| m.state.is_offline()))
            .collect();
        if !lost.is_empty() {
            text.push_str(&match lost.len() {
                1 => " \u{b7} 1 of them is missing media".to_string(),
                n => format!(" \u{b7} {n} of them are missing media"),
            });
            for (id, path) in job.found_lost {
                if lost.contains(&id) {
                    self.bin.found.insert(id, path);
                }
            }
            let notice =
                Notice::info(text).with_action("Relink\u{2026}", Workspace::relink_missing);
            self.show_notice(notice, cx);
            return;
        }
        self.show_message(text, error, cx);
    }
}

/// Whether `path` names a Framecut project.
pub fn is_project_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("framecut"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn progress_says_where_an_import_is() {
        let mut i = Imports::default();
        i.started(1, Purpose::Import, source_name(&[p("/cards/Card 1")]));
        assert_eq!(i.jobs()[0].text(), "Looking for clips in Card 1\u{2026}");
        assert_eq!(i.jobs()[0].fraction(), None);
        i.read(1, &p("/cards/Card 1/a.mov"), true);
        assert_eq!(i.jobs()[0].text(), "Importing 1 from Card 1\u{2026}");
        i.scanned(1, 4);
        assert_eq!(i.jobs()[0].text(), "Importing 1 of 4 from Card 1");
        assert_eq!(i.jobs()[0].fraction(), Some(0.25));
        i.failed(1, p("/cards/Card 1/b.mov"), "It is damaged.");
        i.read(1, &p("/cards/Card 1/c.mov"), false);
        i.read(1, &p("/cards/Card 1/d.mov"), true);
        assert_eq!(
            i.jobs()[0].text(),
            "Checking camera proxies from Card 1\u{2026}"
        );
        i.stopping(1);
        assert!(i.jobs()[0].text().starts_with("Stopping"));
        let ended = i.finished(1).expect("the job");
        assert_eq!((ended.failed, i.finished(1)), (1, None));
        assert!(i.jobs().is_empty() && !i.is_empty(), "its failure stays");
    }

    #[test]
    fn failures_stay_listed_by_name_until_read_or_dismissed() {
        let mut i = Imports::default();
        i.started(1, Purpose::Import, "x".into());
        i.failed(
            1,
            p("/a/one.mov"),
            failure_reason(Some(FailureKind::Damaged)),
        );
        i.failed(1, p("/a/two.mov"), failure_reason(None));
        i.failed(
            1,
            p("/a/two.mov"),
            failure_reason(Some(FailureKind::NotFound)),
        );
        let names: Vec<&str> = i.failures().iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["one.mov", "two.mov"], "each file once");
        assert_eq!(i.failures()[1].reason, "It is not there any more.");
        // Read after all (a retry, or its folder imported again).
        i.started(2, Purpose::Import, "x".into());
        i.read(2, &p("/a/one.mov"), true);
        assert_eq!(i.failures().len(), 1);
        i.dismiss(&p("/a/two.mov"));
        assert!(i.failures().is_empty());
        // The project's own sources say it on the clip, not in this list.
        i.started(3, Purpose::Sources, String::new());
        i.failed(3, p("/a/one.mov"), "x");
        assert!(i.failures().is_empty());
        assert_eq!(i.purpose(3), Some(Purpose::Sources));
        assert_eq!(i.purpose(9), None);
    }

    #[test]
    fn messages_say_what_came_of_an_import() {
        let job = |added, known| ImportProgress {
            job: 1,
            purpose: Purpose::Import,
            source: "iphone".into(),
            total: None,
            read: added + known,
            added,
            known,
            incomplete: 0,
            failed: 0,
            found_lost: Vec::new(),
            stopping: false,
        };
        let s = ImportSummary {
            clips: 9,
            proxies: 9,
            verified: 2,
            deferred: 7,
            ..Default::default()
        };
        assert_eq!(
            import_message(&job(9, 0), &s).0,
            "Imported 9 clips from iphone \u{b7} 9 camera proxies, checked when opened"
        );
        let plain = ImportSummary::default();
        assert_eq!(
            import_message(&job(1, 2), &plain).0,
            "Imported 1 clip from iphone \u{b7} 2 already here"
        );
        assert_eq!(
            import_message(&job(0, 2), &plain),
            (
                "Everything in iphone is already in this project".to_string(),
                false
            )
        );
        let short = ImportProgress {
            incomplete: 1,
            ..job(2, 0)
        };
        assert_eq!(
            import_message(&short, &plain),
            (
                "Imported 2 clips from iphone \u{b7} 1 file is incomplete".to_string(),
                true
            )
        );
        // Also those the catalog could read but nothing can show, which only the list knows of.
        let failed = ImportProgress {
            failed: 2,
            ..job(0, 0)
        };
        assert_eq!(
            import_message(&failed, &plain),
            (
                "Nothing imported from iphone \u{b7} 2 could not be used".to_string(),
                true
            )
        );
        assert_eq!(
            import_message(&job(0, 0), &plain),
            ("No clips found in iphone".to_string(), true)
        );
        let stopped = ImportSummary {
            cancelled: true,
            ..Default::default()
        };
        assert_eq!(
            import_message(&job(3, 0), &stopped),
            (
                "Import stopped: 3 clips added from iphone".to_string(),
                false
            )
        );
    }

    #[test]
    fn a_project_is_told_from_media_by_its_name() {
        assert!(is_project_path(&p("/x/Trip.framecut")) && is_project_path(&p("T.FRAMECUT")));
        assert!(!is_project_path(&p("/x/Trip.mov")) && !is_project_path(&p("framecut")));
        assert_eq!(source_name(&[p("a"), p("b")]), "2 items");
        assert_eq!(display_name(&p("/")), "/");
    }
}
