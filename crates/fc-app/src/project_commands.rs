//! Project file commands: save, save as, open, autosave and the unsaved-changes prompt.
//!
//! Saves write a copy of the project on a background thread through `fc-timeline`'s safe
//! save, one at a time, and never on the UI thread, including the save the unsaved-changes
//! prompt asks for. A save replaces only the version of the file Framecut expects (see
//! `project_save.rs`): a file someone else changed is asked about, anything that is not a
//! Framecut project (a movie, a LUT, a damaged file) and the project's own source files are
//! never written. Opening reads and checks the file on a background thread too. Autosave is a
//! single timer that exists only while there are changes no copy holds yet (see
//! `project_file.rs`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use fc_timeline::{Expect, FileError, LoadLimits, Loaded, Project, ProjectId, SaveOptions, Saved};
use gpui::{Context, PathPromptOptions, PromptLevel, Window};

use crate::alerts::{self, AlertKind};
use crate::media::MediaItem;
use crate::project_file::{self, ProjectFile, Sidecar, Snapshot};
use crate::project_save::{self, AfterSave, PlatformFs, Problem, SaveTo};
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

    pub(crate) fn schedule_autosave(&mut self, cx: &mut Context<Self>) {
        if self.autosave_task.is_some() || !self.file.needs_autosave() {
            return;
        }
        self.autosave_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(project_file::autosave_delay())
                .await;
            let job = this
                .update(cx, |this, _| {
                    let Some(dir) = project_file::autosave_dir() else {
                        return Err("no folder for autosaved copies".to_string());
                    };
                    let path = this.file.autosave_path(&dir, this.project.id());
                    if !this.file.needs_autosave() {
                        return Ok(None);
                    }
                    // Only over the project's own copy, written by this session. A file an
                    // earlier session or another running Framecut left under this name (the
                    // recovery bar may offer it) moves aside first.
                    let own = this.file.has_copy()
                        && project_file::written_by(&path, project_file::session());
                    if !own && !this.keep_offered_copy(&path) {
                        return Err(format!(
                            "an earlier copy at {} can't be moved aside",
                            path.display()
                        ));
                    }
                    let sidecar = Sidecar::new(
                        Snapshot::of(&this.project),
                        this.file.path(),
                        this.file.name(),
                        this.file.on_disk(),
                        project_file::session(),
                    );
                    Ok(Some((
                        this.project.clone(),
                        path,
                        sidecar,
                        this.file.generation(),
                    )))
                })
                .unwrap_or(Ok(None));
            let (project, path, sidecar, generation) = match job {
                Ok(Some(job)) => job,
                Ok(None) => {
                    let _ = this.update(cx, |this, _| this.autosave_task = None);
                    return;
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.autosave_task = None;
                        this.autosave_failed(&e, cx);
                        // The same timer tries again.
                        this.schedule_autosave(cx);
                    });
                    return;
                }
            };
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { project_file::write_recovery(&project, &target, &sidecar) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.autosave_task = None;
                match result {
                    Ok(()) => {
                        this.autosave_written(&path, generation);
                        if this.alerts.clear(AlertKind::AutosaveFailed) {
                            cx.notify();
                        }
                    }
                    Err(e) => this.autosave_failed(&e, cx),
                }
                // Changes made while writing get their own autosave; after a failure the
                // same timer tries again.
                this.schedule_autosave(cx);
            });
        }));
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

    /// Autosave wrote the project as it was at `generation` to `copy`.
    fn autosave_written(&mut self, copy: &Path, generation: u64) {
        let own =
            project_file::autosave_dir().map(|d| self.file.autosave_path(&d, self.project.id()));
        if own.as_deref() != Some(copy) {
            // Saved under another name while the copy was written: the copy stays under the
            // old name for the next launch to offer, and this project gets one of its own.
            return;
        }
        self.file.autosaved(generation);
        // A save that finished meanwhile already holds all of it.
        if self.file.take_saved_copy()
            && let Some(saved) = self.file.last_save()
            && project_file::read_sidecar(copy).is_some_and(|s| {
                project_file::save_holds(&s, saved, saved.id, project_file::session())
            })
        {
            project_file::remove_recovery(copy);
        }
    }

    pub fn save_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.file.path().map(Path::to_path_buf) {
            Some(path) => self.write_project(path, SaveTo::Same, None, None, window, cx),
            None => self.save_project_as(window, cx),
        }
    }

    pub fn save_project_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_as_then(None, window, cx);
    }

    /// Asks where to save, saves there, then runs `then` if the save worked. A name without
    /// `.framecut` gets it, and a project already under the completed name is asked about.
    fn save_as_then(&mut self, then: Option<Then>, window: &mut Window, cx: &mut Context<Self>) {
        let chosen =
            cx.prompt_for_new_path(&self.project_dir(), Some(&self.file.suggested_file_name()));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(chosen))) = chosen.await {
                let (path, to) = project_save::save_as_target(chosen);
                let _ = this.update_in(cx, move |this, window, cx| {
                    this.write_project(path, to, None, then, window, cx)
                });
            }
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
                    if let Ok(Ok(Some(paths))) = chosen.await
                        && let Some(path) = paths.into_iter().next()
                    {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.open_project_at(path, window, cx)
                        });
                    }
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
            let result = Project::load_file(&target, &LoadLimits::DEFAULT);
            let backup = result.is_err() && Project::backup_path(&target).is_file();
            (result, backup)
        });
        self.open_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (result, backup) = reading.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                this.open_task = None;
                match result {
                    Ok(loaded) if (this.file.id(), this.file.generation()) == before => {
                        this.finish_open(path, loaded, window, cx)
                    }
                    Ok(loaded) => this.confirm_discard(
                        window,
                        cx,
                        Box::new(move |this, window, cx| {
                            this.finish_open(path, loaded, window, cx)
                        }),
                    ),
                    Err(e) => {
                        log::warn!("cannot open {}: {e}", path.display());
                        let problem = project_save::open_problem(&e, &path, backup);
                        this.show_problem(problem, window, cx);
                    }
                }
            });
        }));
    }

    /// Makes `loaded`, read from `path`, the open project. Its media is probed again through
    /// the catalog (cached probes make this instant); until then the browser lists the files
    /// by name. A recovery copy of it is offered in the recovery bar.
    fn finish_open(
        &mut self,
        path: PathBuf,
        loaded: Loaded,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Loaded { project, on_disk } = loaded;
        log::info!("opened {} ({} bytes)", path.display(), on_disk.size());
        let file = ProjectFile::loaded(path.clone(), on_disk);
        let name = file.name().to_string();
        let (present, total) = self.open_loaded_project(project, file, window, cx);
        let offline = total - present;
        if offline > 0 {
            self.show_message(
                format!("Opened {name}; {offline} source files are offline"),
                true,
                cx,
            );
        } else {
            self.show_message(format!("Opened {name}"), false, cx);
        }
        self.offer_copy_of_open_project(cx);
    }

    /// Makes `project`, loaded from disk, the open project with `file` as its file state, and
    /// imports its media. Returns how many of its media files are present, and of how many.
    pub(crate) fn open_loaded_project(
        &mut self,
        mut project: Project,
        file: ProjectFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (usize, usize) {
        if project.sequences().is_empty() {
            crate::demo::add_default_sequence(&mut project);
        }
        let media: Vec<MediaItem> = project
            .media()
            .iter()
            .map(|m| MediaItem {
                id: m.id(),
                name: project_file::name_of(&m.path),
                path: m.path.clone(),
                duration: m.duration,
                day: "Unknown".into(),
                proxy_status: if m.path.is_file() {
                    "Reading…".into()
                } else {
                    "Offline".into()
                },
                thumbnail: None,
            })
            .collect();
        // Only files: a media path that names a folder must not import the whole folder.
        let present: Vec<PathBuf> = media
            .iter()
            .filter(|m| m.path.is_file())
            .map(|m| m.path.clone())
            .collect();
        let total = media.len();
        self.replace_project(project, file, media, window, cx);
        self.library.import(&present);
        (present.len(), total)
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
                this.saved(done, result, then, window, cx);
                if let Some(next) = this.save_queue.pop_front() {
                    this.start_save(next, window, cx);
                }
            });
        }));
    }

    /// A save finished. Only a save of the project still open changes its file state; one of
    /// a project closed meanwhile is just reported. A failure is explained, and a file someone
    /// else changed (or a project under a name the user didn't confirm) is asked about: the
    /// answer saves again over it, `then` and all.
    fn saved(
        &mut self,
        done: SaveDone,
        result: Result<Saved, FileError>,
        then: Option<Then>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        match result {
            Ok(saved) => {
                if current {
                    // A Save As copy: the open project is the copy now.
                    self.project.set_id(id);
                    // The project's own recovery copy goes once the file holds what it does;
                    // a copy the recovery bar offers under the same name is not its own.
                    let dir = project_file::autosave_dir();
                    project_file::record_save(
                        &mut self.file,
                        generation,
                        path.clone(),
                        saved.on_disk,
                        (snapshot, was),
                        dir.as_deref(),
                        project_file::session(),
                    );
                    if !self.file.is_dirty() {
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
                self.show_message(format!("Saved {name}"), false, cx);
                // What the user asked to do next (quit, open or restore another project)
                // leaves this one behind, and the file holds it only as it was when the save
                // began: it goes ahead only if the open project is still the one saved and
                // nothing changed since. A change made while it was written is asked about
                // again, not lost.
                if let Some(then) = then {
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
    pub(crate) fn confirm_discard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: Then,
    ) {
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

    /// Saves (asking where for a new project), then runs `then` once the file is written. If
    /// the save fails or the user cancels the dialog, `then` never runs.
    fn save_then(&mut self, window: &mut Window, cx: &mut Context<Self>, then: Then) {
        match self.file.path().map(Path::to_path_buf) {
            Some(path) => self.write_project(path, SaveTo::Same, None, Some(then), window, cx),
            None => self.save_as_then(Some(then), window, cx),
        }
    }

    /// The window's close button: asks about unsaved changes, then quits.
    pub(crate) fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.file.is_dirty() {
            return true;
        }
        self.confirm_discard(window, cx, Box::new(|_, _, cx| cx.quit()));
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
fn write(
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
