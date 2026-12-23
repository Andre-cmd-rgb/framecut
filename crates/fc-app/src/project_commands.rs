//! Project file commands: save, save as, open, autosave and the unsaved-changes prompt.
//!
//! Saves write a copy of the project on a background thread through `fc-timeline`'s safe
//! save, one at a time, and never on the UI thread, including the save the unsaved-changes
//! prompt asks for. A save replaces only the version of the file Framecut expects (see
//! `project_save.rs`): a file someone else changed is asked about, anything that is not a
//! Framecut project (a movie, a LUT, a damaged file) and the project's own source files are
//! never written. Opening reads and checks the file on a background thread too, and looks
//! there which of its media files exist. Autosave is a single timer that exists only while
//! there are changes no copy holds yet (see `project_file.rs`); its write runs on a
//! background thread and always reports back, whatever the user did meanwhile.
//!
//! Closing the window, quitting and opening another project wait for a save being written.
//! When Framecut quits without the user having decided about unsaved changes (the operating
//! system ends the session), the changes go into the recovery copy first
//! ([`Workspace::write_recovery_at_quit`]).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use fc_timeline::{
    DiskVersion, Edit, Expect, FileError, LoadLimits, Loaded, Project, ProjectId, SaveOptions,
    Saved,
};
use gpui::{Context, PathPromptOptions, PromptLevel, Window};

use crate::alerts::{self, AlertKind};
use crate::notice::Notice;
use crate::project_file::{self, Copies, ProjectFile, Recovery, Sidecar, Snapshot};
use crate::project_save::{self, AfterSave, PlatformFs, Problem, SaveTo};
use crate::start::is_gone;
use crate::workspace::Workspace;

/// What to do after the user agreed to leave the current project.
pub type Then = Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

/// One save: the project as it was when the save was asked for.
pub(crate) struct SaveJob {
    /// With the identity the file gets: a new one for a Save As copy of a saved project.
    project: Project,
    path: PathBuf,
    to: SaveTo,
    /// The [`ProjectFile::id`] it belongs to.
    file: u64,
    generation: u64,
    /// The open project's identity when the save was asked for.
    was: ProjectId,
    /// The project's originals, proxies and LUTs, which the save must never write.
    protected: Vec<PathBuf>,
    /// Runs after the save worked (the unsaved-changes prompt's next step).
    then: Option<Then>,
}

/// Saves waiting for the one being written, oldest first.
pub(crate) type SaveQueue = VecDeque<SaveJob>;

impl Workspace {
    /// Records a change to the project and makes sure an autosave will follow.
    pub(crate) fn project_changed(&mut self, cx: &mut Context<Self>) {
        self.file.changed();
        self.schedule_autosave(cx);
    }

    /// The text being typed into a title changed, or it was committed or taken back
    /// (`typing` is false). A recovery copy holds it as far as it was typed, so typing alone
    /// makes an autosave follow, and a copy left with text taken back doesn't stay.
    pub(crate) fn typing_changed(&mut self, typing: bool, cx: &mut Context<Self>) {
        if typing {
            self.file.typed();
        } else {
            self.file.typing_ended();
            // A write under way looks at what it left when it ends.
            if self.autosave_writing.is_none()
                && let Some(dir) = project_file::autosave_dir()
            {
                let now = Snapshot::of(&self.project);
                let copy = self.file.autosave_path(&dir, now.id);
                let session = project_file::session();
                project_file::remove_saved_copy(&mut self.file, &copy, now, session);
            }
        }
        self.schedule_autosave(cx);
    }

    /// Starts the autosave timer, if there are changes no copy holds and neither a timer nor
    /// a write is under way.
    pub(crate) fn schedule_autosave(&mut self, cx: &mut Context<Self>) {
        if self.autosave_task.is_some()
            || self.autosave_writing.is_some()
            || !self.file.needs_autosave()
        {
            return;
        }
        self.autosave_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(project_file::autosave_delay())
                .await;
            let _ = this.update(cx, |this, cx| {
                this.autosave_task = None;
                this.autosave_now(cx);
            });
        }));
    }

    /// What autosave writes for the project as it is now, with the text being typed, and
    /// where. A file an earlier
    /// session or another running Framecut left under the copy's name (the recovery bar may
    /// offer it) moves aside first: autosave writes only over the project's own copy,
    /// written by this session.
    fn recovery_job(&mut self) -> Result<RecoveryJob, String> {
        let Some(dir) = project_file::autosave_dir() else {
            return Err("no folder for autosaved copies".to_string());
        };
        let copy = self.file.autosave_path(&dir, self.project.id());
        let own = self.file.has_copy() && project_file::written_by(&copy, project_file::session());
        if !own && !self.keep_offered_copy(&copy) {
            return Err(format!(
                "an earlier copy at {} can't be moved aside",
                copy.display()
            ));
        }
        // The typed text goes into the copy alone: committed or taken back, the project's
        // revision says whether a save holds the rest.
        let wrote = Snapshot::of(&self.project);
        let project = with_typed(&self.project, self.seq, self.typed_edit());
        let sidecar = Sidecar::new(
            wrote,
            self.file.path(),
            self.file.name(),
            self.file.on_disk(),
            project_file::session(),
        );
        Ok(RecoveryJob {
            project,
            sidecar,
            done: AutosaveDone {
                copy,
                file: self.file.id(),
                version: self.file.version(),
                wrote,
            },
        })
    }

    /// Writes the project's recovery copy on a background thread. Once the write has
    /// started it always reports back ([`Workspace::autosave_finished`]): saving, giving
    /// the changes up or opening another project meanwhile cancels the timer, never the
    /// look at what the write left.
    fn autosave_now(&mut self, cx: &mut Context<Self>) {
        if self.autosave_writing.is_some() || !self.file.needs_autosave() {
            return;
        }
        let RecoveryJob {
            project,
            sidecar,
            done,
        } = match self.recovery_job() {
            Ok(job) => job,
            Err(e) => {
                self.autosave_failed(&e, cx);
                // The same timer tries again.
                self.schedule_autosave(cx);
                return;
            }
        };
        self.autosave_writing = Some(done.file);
        let (writer, target) = (self.recovery_writer.clone(), done.copy.clone());
        let writing = cx
            .background_executor()
            .spawn(async move { writer.write(&project, &target, &sidecar) });
        cx.spawn(async move |this, cx| {
            let result = writing.await;
            let _ = this.update(cx, |this, cx| {
                this.autosave_writing = None;
                this.autosave_finished(result, done, cx);
                // Changes made while writing get their own autosave; after a failure the
                // same timer tries again.
                this.schedule_autosave(cx);
            });
        })
        .detach();
    }

    /// An autosave's write ended. The user went on working meanwhile, so what the copy is
    /// depends on what happened since it was asked for (see
    /// [`project_file::record_autosave`]).
    fn autosave_finished(
        &mut self,
        result: Result<bool, String>,
        done: AutosaveDone,
        cx: &mut Context<Self>,
    ) {
        let AutosaveDone {
            copy,
            file,
            version,
            wrote,
        } = done;
        let session = project_file::session();
        let open = self.file.id() == file;
        match result {
            // Framecut is quitting, and the last copy is written.
            Ok(false) => {}
            // Another project is open by now. This one was left only once the user had
            // saved its changes or given them up, so a copy of them is not one Framecut
            // closed on.
            Ok(true) if !open => project_file::remove_copy_of(&copy, wrote, session),
            Ok(true) => {
                let own = project_file::autosave_dir()
                    .map(|d| self.file.autosave_path(&d, self.project.id()));
                let safe = project_file::record_autosave(
                    &mut self.file,
                    version,
                    &copy,
                    wrote,
                    own.as_deref(),
                    session,
                );
                if safe && self.alerts.clear(AlertKind::AutosaveFailed) {
                    cx.notify();
                }
            }
            Err(e) if open => {
                // The copy this write was to replace is still there. A save that ended
                // meanwhile left it alone; it goes now if that save holds it.
                if let Some(dir) = project_file::autosave_dir()
                    && self.file.autosave_path(&dir, self.project.id()) == copy
                {
                    let now = Snapshot::of(&self.project);
                    project_file::remove_saved_copy(&mut self.file, &copy, now, session);
                }
                if self.file.needs_autosave() {
                    self.autosave_failed(&e, cx);
                } else {
                    log::warn!("autosave failed, with nothing left that needs a copy: {e}");
                }
            }
            Err(e) => log::warn!("autosave of a project closed meanwhile failed: {e}"),
        }
    }

    /// Autosave couldn't write a recovery copy: the changes are only in memory, which the
    /// alert bar says until an autosave or a save works (it tries again after the same
    /// delay).
    fn autosave_failed(&mut self, reason: &str, cx: &mut Context<Self>) {
        log::warn!("autosave failed: {reason}");
        if self.alerts.set(
            AlertKind::AutosaveFailed,
            alerts::autosave_failed_text(reason),
        ) {
            cx.notify();
        }
    }

    /// Framecut is quitting. If the user decided about the project's changes (saved them or
    /// chose "Don't Save"), there is nothing to do. If not (the operating system is ending
    /// the session, an installer is closing the app), the changes no recovery copy holds
    /// are written now, on this thread, before anything else shuts down: the next launch
    /// offers them back. One write of a project's size, well inside the few seconds the
    /// system allows.
    pub(crate) fn write_recovery_at_quit(&mut self) {
        // The scripted UI bench leaves the autosave folder alone.
        if !self.file.needs_autosave() || crate::ui_bench::requested() {
            return;
        }
        let Some(dir) = project_file::autosave_dir() else {
            log::error!("quitting with unsaved changes, and no folder for a copy of them");
            return;
        };
        let started = std::time::Instant::now();
        let session = project_file::session();
        let writer = self.recovery_writer.clone();
        // After an autosave in progress, which holds an older version of the project.
        let result = writer.last(|| {
            let own = self.file.autosave_path(&dir, self.project.id());
            // This session's copy there (also one an autosave has just written) is replaced.
            // Anyone else's moves aside; if it can't, this copy takes a name of its own
            // rather than not being written.
            let free = project_file::written_by(&own, session) || self.keep_offered_copy(&own);
            let copy = if free {
                own
            } else {
                project_file::free_aside_path(&own, std::time::SystemTime::now())
            };
            let sidecar = Sidecar::new(
                Snapshot::of(&self.project),
                self.file.path(),
                self.file.name(),
                self.file.on_disk(),
                session,
            );
            project_file::write_recovery(&self.project, &copy, &sidecar).map(|()| copy)
        });
        match result {
            Ok(copy) => {
                self.file.autosaved(self.file.generation());
                log::info!(
                    "quitting with unsaved changes: recovery copy written to {} in {} ms",
                    copy.display(),
                    started.elapsed().as_millis()
                );
            }
            Err(e) => log::error!("quitting with unsaved changes; no copy of them written: {e}"),
        }
    }

    pub fn save_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_title_draft(cx);
        match self.file.path().map(Path::to_path_buf) {
            Some(path) => self.write_project(path, SaveTo::Same, None, None, window, cx),
            None => self.save_project_as(window, cx),
        }
    }

    pub fn save_project_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_title_draft(cx);
        self.save_as_then(None, window, cx);
    }

    /// Asks where to save, saves there, then runs `then` if the save worked. A name without
    /// `.framecut` gets it, and a project already under the completed name is asked about.
    fn save_as_then(&mut self, then: Option<Then>, window: &mut Window, cx: &mut Context<Self>) {
        let chosen =
            cx.prompt_for_new_path(&self.project_dir(), Some(&self.file.suggested_file_name()));
        cx.spawn_in(window, async move |this, cx| {
            let chosen = chosen.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                if let Some(chosen) = this.picked(chosen, cx) {
                    let (path, to) = project_save::save_as_target(chosen);
                    this.write_project(path, to, None, then, window, cx);
                }
            });
        })
        .detach();
    }

    /// The identity a save to `path` gives the file: Save As of a saved project to another
    /// file makes a copy, a project of its own, so the two never claim each other's recovery
    /// copies. The first save of a new project, and a save to its own file, keep it.
    fn identity_for(&self, path: &Path, to: SaveTo) -> ProjectId {
        match (to, self.file.path()) {
            (SaveTo::Confirmed | SaveTo::Completed, Some(current)) if current != path => {
                ProjectId::new()
            }
            _ => self.project.id(),
        }
    }

    pub fn open_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(
            window,
            cx,
            Box::new(|_, window, cx| {
                let chosen = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("Open".into()),
                });
                cx.spawn_in(window, async move |this, cx| {
                    let chosen = chosen.await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        let paths = this.picked(chosen, cx).unwrap_or_default();
                        match paths.into_iter().next() {
                            Some(path) => this.open_project_at(path, window, cx),
                            None => this.stay_open(cx),
                        }
                    });
                })
                .detach();
            }),
        );
    }

    /// Opens the project at `path`: reads and checks it on a background thread (a movie or a
    /// file too large to be a project is refused after its first bytes), then makes it the
    /// open project. If the open project changed while the file was read, the unsaved-changes
    /// question is asked again first.
    pub fn open_project_at(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let before = (self.file.id(), self.file.generation());
        let target = path.clone();
        let reading = cx.background_executor().spawn(async move {
            let result = read_project(&target, true);
            let backup = result.is_err() && Project::backup_path(&target).is_file();
            let gone = result.as_ref().is_err_and(|e| is_gone(e, &target));
            (result, backup, gone)
        });
        self.open_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (result, backup, gone) = reading.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                this.open_task = None;
                // Text typed meanwhile is a change too.
                this.commit_title_draft(cx);
                match result {
                    Ok(opened) if (this.file.id(), this.file.generation()) == before => {
                        this.finish_open(path, opened, window, cx)
                    }
                    Ok(opened) => this.confirm_discard(
                        window,
                        cx,
                        Box::new(move |this, window, cx| {
                            this.finish_open(path, opened, window, cx)
                        }),
                    ),
                    Err(e) => {
                        log::warn!("cannot open {}: {e}", path.display());
                        if gone {
                            this.forget_project(&path);
                        }
                        this.stay_open(cx);
                        let problem = project_save::open_problem(&e, &path, backup);
                        this.show_problem(problem, window, cx);
                    }
                }
            });
        }));
    }

    /// Makes `opened`, read from `path`, the open project. Its media is probed again through
    /// the catalog (cached probes make this instant); until then the browser lists the files
    /// by name. A recovery copy of it is offered in the recovery bar.
    fn finish_open(
        &mut self,
        path: PathBuf,
        opened: Opened,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Opened {
            loaded: Loaded { project, on_disk },
            present,
            copy,
        } = opened;
        log::info!("opened {} ({} bytes)", path.display(), on_disk.size());
        self.remember_project(&path);
        let file = opened_file(path.clone(), on_disk, &project);
        let name = file.name().to_string();
        // Missing and replaced media have their own alert, with what to do about them.
        self.open_loaded_project(project, file, &present, window, cx);
        let dropped = self.project.dropped_transitions().len();
        self.show_notice(opened_notice(&name, dropped), cx);
        // A project that lost transitions to loading has unsaved changes from the start.
        self.schedule_autosave(cx);
        if let Some(copy) = copy {
            self.offer_copy_of_open_project(copy, cx);
        }
    }

    /// Makes `project`, loaded from disk, the open project with `file` as its file state, and
    /// imports its media. `present` says which of its media files are there, in
    /// [`Project::media`]'s order ([`read_project`] looked, off this thread).
    pub(crate) fn open_loaded_project(
        &mut self,
        mut project: Project,
        file: ProjectFile,
        present: &[bool],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if project.sequences().is_empty() {
            crate::demo::add_default_sequence(&mut project);
        }
        let media = Workspace::items_of(&project, present);
        self.replace_project(project, file, media, window, cx);
        self.read_checked_sources();
        self.check_luts(cx);
    }

    /// Saves the project as it is now to `path` on a background thread, then runs `then` if
    /// the save worked. `to` says how `path` was chosen; `id` is the identity the file gets
    /// (`None`: see [`Workspace::identity_for`]). A save asked for while another is writing
    /// waits for it.
    fn write_project(
        &mut self,
        path: PathBuf,
        to: SaveTo,
        id: Option<ProjectId>,
        then: Option<Then>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // What is saved stays a step to come back to.
        self.values.keys.forget_last();
        let mut project = self.project.clone();
        let was = project.id();
        project.set_id(id.unwrap_or_else(|| self.identity_for(&path, to)));
        let paired = self.library.catalog.entries().flat_map(|e| {
            std::iter::once(e.path().to_path_buf()).chain(e.proxy.as_ref().map(|p| p.path.clone()))
        });
        let protected = project_save::protected_paths(&self.project, paired);
        let job = SaveJob {
            project,
            path,
            to,
            file: self.file.id(),
            generation: self.file.generation(),
            was,
            protected,
            then,
        };
        if self.save_task.is_some() {
            self.save_queue.push_back(job);
        } else {
            self.start_save(job, window, cx);
        }
    }

    /// What a save of `job` may replace, decided when it starts: a plain Save replaces only
    /// the version the save before it wrote (or the open read).
    fn expect_for(&self, job: &SaveJob) -> Expect {
        let same_file = self.file.id() == job.file && self.file.path() == Some(job.path.as_path());
        project_save::expect_for(job.to, self.file.on_disk().filter(|_| same_file))
    }

    fn start_save(&mut self, job: SaveJob, window: &mut Window, cx: &mut Context<Self>) {
        let expect = self.expect_for(&job);
        let SaveJob {
            project,
            path,
            to,
            file,
            generation,
            was,
            protected,
            then,
        } = job;
        let snapshot = Snapshot::of(&project);
        self.save_task = Some(cx.spawn_in(window, async move |this, cx| {
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { write(&project, &target, expect, protected) })
                .await;
            let _ = this.update_in(cx, move |this, window, cx| {
                this.save_task = None;
                let done = SaveDone {
                    path,
                    to,
                    file,
                    generation,
                    was,
                    snapshot,
                };
                // A save the unsaved-changes question asked for goes on by itself.
                let leaving = then.is_some();
                let written = this.saved(done, result, then, window, cx);
                if let Some(next) = this.save_queue.pop_front() {
                    this.start_save(next, window, cx);
                } else {
                    // What waited for the saves (closing the window, opening another
                    // project) goes on now that the file holds what they wrote. After a
                    // save that failed it doesn't: the user reads why first.
                    let waiting = this.after_saves.take();
                    if written
                        && !leaving
                        && let Some(then) = waiting
                    {
                        this.confirm_discard(window, cx, then);
                    }
                }
            });
        }));
    }

    /// A save finished; returns whether the file was written. Only a save of the project
    /// still open changes its file state; one of a project closed meanwhile is just
    /// reported. A failure is explained, and a file someone else changed (or a project under
    /// a name the user didn't confirm) is asked about: the answer saves again over it, `then`
    /// and all.
    fn saved(
        &mut self,
        done: SaveDone,
        result: Result<Saved, FileError>,
        then: Option<Then>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let SaveDone {
            path,
            to,
            file,
            generation,
            was,
            snapshot,
        } = done;
        let id = snapshot.id;
        let current =
            self.file.id() == file && (self.project.id() == was || self.project.id() == id);
        let written = result.is_ok();
        match result {
            Ok(saved) => {
                if current {
                    // A Save As copy: the open project is the copy now.
                    self.project.set_id(id);
                    // Nor does its file hold transitions that no longer fit any more.
                    self.project.clear_dropped_transitions();
                    // The project's own recovery copy goes once the file holds what it does;
                    // a copy the recovery bar offers under the same name is not its own.
                    let dir = project_file::autosave_dir();
                    let copies = Copies {
                        dir: dir.as_deref(),
                        session: project_file::session(),
                        writing: self.autosave_writing == Some(file),
                    };
                    project_file::record_save(
                        &mut self.file,
                        generation,
                        path.clone(),
                        saved.on_disk,
                        (snapshot, was),
                        copies,
                    );
                    if !self.file.is_dirty() {
                        // Only the timer: a write under way reports back when it ends.
                        self.autosave_task = None;
                        // The changes are in the file: nothing is only in memory any more.
                        if self.alerts.clear(AlertKind::AutosaveFailed) {
                            cx.notify();
                        }
                    }
                    // Changes no copy holds any more get their own.
                    self.schedule_autosave(cx);
                }
                let name = project_file::name_of(&path);
                log::info!("saved {} ({} bytes)", path.display(), saved.on_disk.size());
                self.remember_project(&path);
                self.show_message(format!("Saved {name}"), false, cx);
                // What the user asked to do next (quit, open or restore another project)
                // leaves this one behind, and the file holds it only as it was when the save
                // began: it goes ahead only if the open project is still the one saved and
                // nothing changed since. A change made while it was written, or text typed, is
                // asked about again, not lost.
                if let Some(then) = then {
                    self.commit_title_draft(cx);
                    let now = Snapshot::of(&self.project);
                    let dirty = self.file.is_dirty();
                    match project_save::after_save((file, snapshot), (self.file.id(), now), dirty) {
                        AfterSave::Continue => then(self, window, cx),
                        AfterSave::AskAgain => self.confirm_discard(window, cx, then),
                        AfterSave::Drop => {}
                    }
                }
            }
            Err(e) => {
                log::warn!("save to {} stopped: {e}", path.display());
                let problem = project_save::save_problem(&e, &path, to);
                match problem.retry {
                    Some(answer) if current => {
                        self.show_message(problem.title.clone(), true, cx);
                        let question = window.prompt(
                            PromptLevel::Warning,
                            &problem.title,
                            Some(&problem.detail),
                            &[answer, "Cancel"],
                            cx,
                        );
                        cx.spawn_in(window, async move |this, cx| {
                            if let Ok(0) = question.await {
                                let _ = this.update_in(cx, move |this, window, cx| {
                                    this.write_project(
                                        path,
                                        SaveTo::Replace,
                                        Some(id),
                                        then,
                                        window,
                                        cx,
                                    )
                                });
                            }
                        })
                        .detach();
                    }
                    _ => self.show_problem(problem, window, cx),
                }
            }
        }
        written
    }

    /// Says why a save or an open didn't go ahead: in a dialog, since the user asked for it
    /// and is waiting, and in the status bar.
    pub(crate) fn show_problem(
        &mut self,
        problem: Problem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_message(problem.title.clone(), true, cx);
        let shown = window.prompt(
            PromptLevel::Critical,
            &problem.title,
            Some(&problem.detail),
            &["OK"],
            cx,
        );
        cx.spawn_in(window, async move |_, _| {
            let _ = shown.await;
        })
        .detach();
    }

    /// Runs `then` once the user has saved or discarded unsaved changes. Without changes it
    /// runs at once; if the user cancels, it never runs.
    ///
    /// While a save is being written it waits for it: the project still counts as changed
    /// until the file is there, and asking "Save changes?" about changes that are on their
    /// way to disk invites "Don't Save" and a quit that ends the write halfway. What the
    /// save leaves decides whether there is anything to ask.
    pub(crate) fn confirm_discard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: Then,
    ) {
        self.commit_title_draft(cx);
        // Let go of under the question, it would still be dropped.
        self.cancel_drag(cx);
        if self.save_task.is_some() {
            // One step waits; a later one takes its place.
            self.after_saves = Some(then);
            let text = format!("Finishing the save of {}\u{2026}", self.file.name());
            self.show_message(text, false, cx);
            return;
        }
        if !self.file.is_dirty() {
            then(self, window, cx);
            return;
        }
        let question = format!("Save changes to {}?", self.file.name());
        let answer = window.prompt(
            PromptLevel::Warning,
            &question,
            Some("Your changes are lost if you don't save them."),
            &["Save", "Don't Save", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let Ok(choice) = answer.await else { return };
            let _ = this.update_in(cx, move |this, window, cx| match choice {
                0 => this.save_then(window, cx, then),
                1 => {
                    this.forget_recovery_copy();
                    then(this, window, cx)
                }
                _ => {}
            });
        })
        .detach();
    }

    /// "Don't Save": the project's own recovery copy goes too, so a copy found at the next
    /// launch always means Framecut ended without the user deciding. A copy an earlier
    /// session or another running Framecut left under the same name (the recovery bar may
    /// offer it) is not this project's and stays until the user decides about it there.
    fn forget_recovery_copy(&mut self) {
        // The timer; a write under way looks at what it left when it ends, and deletes it.
        self.autosave_task = None;
        if self.file.take_copy()
            && let Some(dir) = project_file::autosave_dir()
        {
            let copy = self.file.autosave_path(&dir, self.project.id());
            if project_file::written_by(&copy, project_file::session()) {
                project_file::remove_recovery(&copy);
            }
        }
    }

    /// The project that was to take this one's place isn't opened. If the user gave this one's
    /// changes up for it, they are still open and unsaved: they get their recovery copy back.
    pub(crate) fn stay_open(&mut self, cx: &mut Context<Self>) {
        self.file.keep();
        self.autosave_now(cx);
    }

    /// Saves (asking where for a new project), then runs `then` once the file is written. If
    /// the save fails or the user cancels the dialog, `then` never runs.
    fn save_then(&mut self, window: &mut Window, cx: &mut Context<Self>, then: Then) {
        match self.file.path().map(Path::to_path_buf) {
            Some(path) => self.write_project(path, SaveTo::Same, None, Some(then), window, cx),
            None => self.save_as_then(Some(then), window, cx),
        }
    }

    /// The window's close button: asks about exports and unsaved changes, then quits. A save
    /// being written is finished first, also when nothing else is unsaved (a Save As).
    pub(crate) fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.commit_title_draft(cx);
        if !self.file.is_dirty() && self.save_task.is_none() && !self.exports_keep_open() {
            return true;
        }
        self.quit(window, cx);
        false
    }

    /// Where save dialogs start: the project's folder, else the user's videos or documents.
    fn project_dir(&self) -> PathBuf {
        self.file
            .path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(dirs::video_dir)
            .or_else(dirs::document_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// A copy of `project` with `typed`, the edit that would commit the text being typed. The
/// project itself gets no step to undo.
fn with_typed(project: &Project, seq: usize, typed: Option<Edit>) -> Project {
    let mut copy = project.clone();
    if let Some(typed) = typed
        && let Err(e) = copy.apply(seq, typed)
    {
        log::warn!("autosave leaves out the text being typed: {e}");
    }
    copy
}

/// What an autosave writes: the project as it is when the write is asked for.
struct RecoveryJob {
    project: Project,
    sidecar: Sidecar,
    done: AutosaveDone,
}

/// What a finished autosave was about, for [`Workspace::autosave_finished`].
struct AutosaveDone {
    copy: PathBuf,
    /// The [`ProjectFile::id`] it belongs to.
    file: u64,
    /// The [`ProjectFile::version`] the copy holds.
    version: u64,
    /// The project and revision the copy holds.
    wrote: Snapshot,
}

/// A project read from a file, with everything else opening it needs from the disk, so the
/// UI thread looks at none of it: footage may be on a drive or a network share that takes
/// seconds to answer.
pub(crate) struct Opened {
    pub loaded: Loaded,
    /// Which of the project's media files are there, in [`Project::media`]'s order.
    pub present: Vec<bool>,
    /// A recovery copy of the project that an earlier session left.
    pub copy: Option<Recovery>,
}

/// Reads and checks the project file at `path`, and looks which of its media files are
/// there; with `find_copy`, also for a recovery copy an earlier session left of it. Call it
/// off the UI thread.
pub(crate) fn read_project(path: &Path, find_copy: bool) -> Result<Opened, FileError> {
    let loaded = Project::load_file(path, &LoadLimits::DEFAULT)?;
    let present = loaded
        .project
        .media()
        .iter()
        .map(|m| m.path.is_file())
        .collect();
    let copy = find_copy
        .then(project_file::autosave_dir)
        .flatten()
        .and_then(|dir| {
            let name = project_file::name_of(path);
            let copy = project_file::autosave_path_for(&dir, &name, loaded.project.id());
            // Not this session's own, nor the safety net of another Framecut that has the
            // project open right now.
            project_file::recovery_for(&copy, false).filter(|r| {
                r.session != project_file::session()
                    && !project_file::session_is_running(&dir, &r.session)
            })
        });
    Ok(Opened {
        loaded,
        present,
        copy,
    })
}

/// The file state of `project`, just read from `path`: unsaved changes if loading left
/// something out ([`Project::dropped_transitions`]), as the file still holds it.
fn opened_file(path: PathBuf, on_disk: DiskVersion, project: &Project) -> ProjectFile {
    let mut file = ProjectFile::loaded(path, on_disk);
    if !project.dropped_transitions().is_empty() {
        file.changed();
    }
    file
}

/// What the status bar says about the project `name`, just opened, and the transitions that no
/// longer fitted.
fn opened_notice(name: &str, dropped: usize) -> Notice {
    let text = crate::recovery::dropped_transitions_text(dropped);
    if text.is_empty() {
        Notice::info(format!("Opened {name}"))
    } else {
        Notice::info(text).held(crate::notice::LONG_TIME)
    }
}

/// What a finished save was, for [`Workspace::saved`].
struct SaveDone {
    path: PathBuf,
    to: SaveTo,
    file: u64,
    generation: u64,
    was: ProjectId,
    /// The identity the file has now, and the revision it holds.
    snapshot: Snapshot,
}

/// Saves `project` to `path` if `expect` allows what is there, never over one of the
/// `protected` files. A file the user confirmed or is creating gets its folder made if it is
/// missing; a plain Save to a folder that went away asks first (the file is gone too).
pub(crate) fn write(
    project: &Project,
    path: &Path,
    expect: Expect,
    protected: Vec<PathBuf>,
) -> Result<Saved, FileError> {
    let fs = PlatformFs::protecting(protected);
    if !matches!(expect, Expect::Unchanged(_))
        && let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(|source| FileError::Io {
            action: "create the folder for",
            path: path.to_path_buf(),
            source,
        })?;
    }
    project.save_with(path, SaveOptions::new(expect).with_fs(&fs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    /// The recovery copy holds a title as far as it is typed; the project doesn't, and has
    /// nothing to undo.
    #[test]
    fn an_autosave_holds_the_text_being_typed() {
        use crate::titles::{Onto, Title, placement, read_title, title_generator};
        use fc_core::Time;
        use fc_titles::{Template, TitleSpec};

        let title = |text: &str| title_generator(&TitleSpec::new(Template::CenteredTitle, [text]));
        let text_in = |project: &Project| {
            let seq = project.sequence(0).unwrap();
            let clip = seq.tracks().flat_map(|t| t.clips()).next().unwrap();
            match read_title(clip.generator.as_ref().unwrap()) {
                Some(Title::Editable(spec)) => spec.lines[0].text.clone(),
                other => panic!("{other:?}"),
            }
        };
        let mut project = crate::demo::empty();
        let seq = project.sequence(0).unwrap();
        let second = Time::from_secs_int(1);
        let place = placement(seq, Onto::NewTrack, Time::ZERO, title("Fes"), second);
        let clip = project.apply(0, place).unwrap().clips[0];
        let before = (Snapshot::of(&project), project.undo_label());

        let generator = title("Fes, Mor");
        let typed = Edit::SetGenerator { clip, generator };
        let copy = with_typed(&project, 0, Some(typed));
        assert_eq!(text_in(&copy), "Fes, Mor");
        assert_eq!(text_in(&project), "Fes");
        assert_eq!((Snapshot::of(&project), project.undo_label()), before);
        assert_eq!(text_in(&with_typed(&project, 0, None)), "Fes");
        // Text for a title that is gone costs only the text.
        let gone = Edit::Delete {
            clips: vec![clip],
            with_linked: false,
        };
        let typed = Edit::SetGenerator {
            clip,
            generator: title("Fes, Mor"),
        };
        project.apply(0, gone).unwrap();
        let copy = with_typed(&project, 0, Some(typed));
        assert_eq!(copy.to_json().unwrap(), project.to_json().unwrap());
    }

    /// Opening a project looks which of its media files exist while it reads the file, off
    /// the UI thread: a folder under a media file's name is not that file, and something
    /// that is not a project is refused before anything else is looked at.
    #[test]
    fn reading_a_project_tells_which_media_is_there() {
        let dir = TempDir::new("read-project");
        let here = dir.path().join("A001.mov");
        std::fs::write(&here, b"movie").unwrap();
        let folder = dir.path().join("Folder.mov");
        std::fs::create_dir(&folder).unwrap();
        let mut project = crate::demo::empty();
        let _ = project.add_media(&here);
        let _ = project.add_media(dir.path().join("Gone.mov"));
        let _ = project.add_media(&folder);
        let path = dir.path().join("Trip.framecut");
        project.save(&path).unwrap();

        let opened = read_project(&path, false).unwrap();
        assert_eq!(opened.present, [true, false, false]);
        assert!(opened.copy.is_none(), "not looked for");
        assert_eq!(opened.loaded.project.id(), project.id());
        assert_eq!(opened.loaded.project.media().len(), 3);
        assert!(matches!(
            read_project(&here, false),
            Err(FileError::NotAProject(_))
        ));
    }

    /// A file with a transition that no longer fits opens without it, with unsaved changes,
    /// and says so; one that loads whole opens as saved.
    #[test]
    fn transitions_lost_on_open_are_reported_and_leave_unsaved_changes() {
        use fc_core::Time;
        use fc_timeline::{Edit, TrackKind, TransitionSpec};
        let mut project = crate::demo::demo().project;
        let v1 = project.sequence(0).unwrap();
        let clip = v1.tracks_of(TrackKind::Video).next().unwrap().clips()[0].id;
        project
            .apply(
                0,
                Edit::AddTransition {
                    clip,
                    transition: TransitionSpec::cross_dissolve(Time::from_secs_int(1)),
                    with_linked: true,
                },
            )
            .unwrap();
        let dir = TempDir::new("dropped-transitions");
        let path = dir.path().join("Trip.framecut");
        project.save(&path).unwrap();
        let whole = read_project(&path, false).unwrap().loaded;
        assert!(!opened_file(path.clone(), whole.on_disk, &whole.project).is_dirty());

        // The clips no longer meet, as after an edit by a build that knows no transitions.
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for track in json["sequences"][0]["tracks"].as_array_mut().unwrap() {
            let transitions = track.get_mut("transitions").and_then(|t| t.as_array_mut());
            for tr in transitions.into_iter().flatten() {
                tr["to"] = tr["from"].clone();
            }
        }
        std::fs::write(&path, json.to_string()).unwrap();
        let mut lost = read_project(&path, false).unwrap().loaded;
        assert_eq!(lost.project.dropped_transitions().len(), 2);
        assert!(opened_file(path.clone(), lost.on_disk, &lost.project).is_dirty());
        // Saved, the file no longer holds them: nothing left to report.
        lost.project.clear_dropped_transitions();
        assert!(lost.project.dropped_transitions().is_empty());

        assert_eq!(opened_notice("Trip", 0).text, "Opened Trip");
        let text = "2 transitions no longer fit their clips and were left out. Save to keep the \
                    project this way.";
        let notice = opened_notice("Trip", 2);
        assert_eq!(notice.text, text);
        assert!(!notice.is_error());
        assert_eq!(notice.lifetime(), crate::notice::LONG_TIME);
    }
}
