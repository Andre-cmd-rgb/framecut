//! Project file commands: save, save as, open, autosave and the unsaved-changes prompt.
//!
//! Saves write a copy of the project on a background thread through `fc-timeline`'s atomic
//! save, one at a time (two writes to one file at once would share its temporary file), and
//! never on the UI thread, including the save the unsaved-changes prompt asks for. Autosave is
//! a single timer that exists only while there are changes no copy holds yet (see
//! `project_file.rs`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use fc_timeline::Project;
use gpui::{Context, PathPromptOptions, PromptLevel, Window};

use crate::media::MediaItem;
use crate::project_file::{self, AUTOSAVE_DELAY, ProjectFile, with_extension};
use crate::workspace::Workspace;

/// What to do after the user agreed to leave the current project.
pub type Then = Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

/// One save: the project as it was when the save was asked for.
pub(crate) struct SaveJob {
    project: Project,
    path: PathBuf,
    /// The [`ProjectFile::id`] it belongs to.
    file: u64,
    generation: u64,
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
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            let job = this
                .update(cx, |this, _| {
                    let dir = project_file::autosave_dir()?;
                    let path = this.file.autosave_path(&dir);
                    if !this.file.needs_autosave() {
                        return None;
                    }
                    // Only over the project's own copy. A file an earlier session left under
                    // this name (the recovery bar offers it) moves aside first.
                    let free = this.file.has_copy() || this.keep_offered_copy(&path);
                    free.then(|| {
                        (
                            this.project.clone(),
                            path,
                            this.file.path().map(Path::to_path_buf),
                            this.file.name().to_string(),
                            this.file.generation(),
                        )
                    })
                })
                .ok()
                .flatten();
            let Some((project, path, original, name, generation)) = job else {
                let _ = this.update(cx, |this, _| this.autosave_task = None);
                return;
            };
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    project_file::write_recovery(&project, &target, original.as_deref(), &name)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.autosave_task = None;
                match result {
                    Ok(()) => this.autosave_written(&path, generation),
                    Err(e) => eprintln!("framecut: autosave to {} failed: {e}", path.display()),
                }
                // Changes made while writing get their own autosave.
                this.schedule_autosave(cx);
            });
        }));
    }

    /// Autosave wrote the project as it was at `generation` to `copy`.
    fn autosave_written(&mut self, copy: &Path, generation: u64) {
        let own = project_file::autosave_dir().map(|d| self.file.autosave_path(&d));
        if own.as_deref() != Some(copy) {
            // Saved under another name while the copy was written: the copy stays under the
            // old name for the next launch to offer, and this project gets one of its own.
            return;
        }
        self.file.autosaved(generation);
        // A save that finished meanwhile already holds all of it.
        if self.file.take_saved_copy() {
            project_file::remove_recovery(copy);
        }
    }

    pub fn save_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.file.path().map(Path::to_path_buf) {
            Some(path) => self.write_project(path, None, window, cx),
            None => self.save_project_as(window, cx),
        }
    }

    pub fn save_project_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_as_then(None, window, cx);
    }

    /// Asks where to save, saves there, then runs `then` if the save worked.
    fn save_as_then(&mut self, then: Option<Then>, window: &mut Window, cx: &mut Context<Self>) {
        let chosen =
            cx.prompt_for_new_path(&self.project_dir(), Some(&self.file.suggested_file_name()));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(path))) = chosen.await {
                let _ = this.update_in(cx, move |this, window, cx| {
                    this.write_project(with_extension(path), then, window, cx)
                });
            }
        })
        .detach();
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

    /// Opens the project at `path`. Its media is probed again through the catalog (cached
    /// probes make this instant); until then the browser lists the files by name. A recovery
    /// copy newer than the file is offered in the recovery bar.
    pub fn open_project_at(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let project = match Project::load(&path) {
            Ok(p) => p,
            Err(e) => {
                self.show_message(format!("Cannot open {}: {e}", path.display()), true, cx);
                return;
            }
        };
        let file = ProjectFile::opened(path.clone());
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
        self.offer_copy_of(&path, cx);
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
    /// the save worked. A save asked for while another is writing waits for it.
    fn write_project(
        &mut self,
        path: PathBuf,
        then: Option<Then>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let job = SaveJob {
            project: self.project.clone(),
            path,
            file: self.file.id(),
            generation: self.file.generation(),
            then,
        };
        if self.save_task.is_some() {
            self.save_queue.push_back(job);
        } else {
            self.start_save(job, window, cx);
        }
    }

    fn start_save(&mut self, job: SaveJob, window: &mut Window, cx: &mut Context<Self>) {
        let SaveJob {
            project,
            path,
            file,
            generation,
            then,
        } = job;
        self.save_task = Some(cx.spawn_in(window, async move |this, cx| {
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { write(&project, &target) })
                .await;
            let _ = this.update_in(cx, move |this, window, cx| {
                this.save_task = None;
                let ok = this.saved(file, generation, path, result, cx);
                if let Some(next) = this.save_queue.pop_front() {
                    this.start_save(next, window, cx);
                }
                // What the user asked to do next (quit, open or restore another project) leaves
                // this one behind, and the file holds it only as it was when the save began. A
                // change made while it was written is asked about again, not lost.
                if ok && let Some(then) = then {
                    this.confirm_discard(window, cx, then);
                }
            });
        }));
    }

    /// A save finished. Only a save of the project still open changes its file state; one of
    /// a project closed meanwhile is just reported. Returns whether it worked.
    fn saved(
        &mut self,
        file: u64,
        generation: u64,
        path: PathBuf,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) -> bool {
        match result {
            Ok(()) => {
                if self.file.id() == file {
                    // The project's own recovery copy goes once the file holds what it does;
                    // a copy the recovery bar offers under the same name is not its own.
                    let dir = project_file::autosave_dir();
                    project_file::record_save(
                        &mut self.file,
                        generation,
                        path.clone(),
                        dir.as_deref(),
                    );
                    if !self.file.is_dirty() {
                        self.autosave_task = None;
                    }
                    // Changes no copy holds any more get their own.
                    self.schedule_autosave(cx);
                }
                let name = project_file::name_of(&path);
                self.show_message(format!("Saved {name}"), false, cx);
                true
            }
            Err(e) => {
                self.show_message(format!("Cannot save {}: {e}", path.display()), true, cx);
                false
            }
        }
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
    /// session left under the same name (the recovery bar offers it) is not this project's
    /// and stays until the user decides about it there.
    fn forget_recovery_copy(&mut self) {
        self.autosave_task = None;
        if self.file.take_copy()
            && let Some(dir) = project_file::autosave_dir()
        {
            project_file::remove_recovery(&self.file.autosave_path(&dir));
        }
    }

    /// Saves (asking where for a new project), then runs `then` once the file is written. If
    /// the save fails or the user cancels the dialog, `then` never runs.
    fn save_then(&mut self, window: &mut Window, cx: &mut Context<Self>, then: Then) {
        match self.file.path().map(Path::to_path_buf) {
            Some(path) => self.write_project(path, Some(then), window, cx),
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

/// Writes `project` atomically, creating the folder if needed.
fn write(project: &Project, path: &Path) -> Result<(), String> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    project.save(path).map_err(|e| e.to_string())
}
