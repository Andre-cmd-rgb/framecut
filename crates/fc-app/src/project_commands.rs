//! Project file commands: save, save as, open, autosave and the unsaved-changes prompt.
//!
//! Saves write a copy of the project on a background thread through `fc-timeline`'s atomic
//! save, one at a time. Autosave is a single timer that exists only while there are changes
//! no copy holds yet (see `project_file.rs`).

use std::path::{Path, PathBuf};

use fc_timeline::Project;
use gpui::{Context, PathPromptOptions, PromptLevel, Window};

use crate::media::MediaItem;
use crate::project_file::{self, AUTOSAVE_DELAY, ProjectFile, with_extension};
use crate::workspace::Workspace;

/// What to do after the user agreed to leave the current project.
pub type Then = Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

impl Workspace {
    /// Records a change to the project and makes sure an autosave will follow.
    pub(crate) fn project_changed(&mut self, cx: &mut Context<Self>) {
        self.file.changed();
        self.schedule_autosave(cx);
    }

    fn schedule_autosave(&mut self, cx: &mut Context<Self>) {
        if self.autosave_task.is_some() || !self.file.needs_autosave() {
            return;
        }
        self.autosave_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            let job = this
                .update(cx, |this, _| {
                    let dir = project_file::autosave_dir()?;
                    this.file.needs_autosave().then(|| {
                        (
                            this.project.clone(),
                            this.file.autosave_path(&dir),
                            this.file.generation(),
                        )
                    })
                })
                .ok()
                .flatten();
            let Some((project, path, generation)) = job else {
                let _ = this.update(cx, |this, _| this.autosave_task = None);
                return;
            };
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { write(&project, &target) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.autosave_task = None;
                match result {
                    Ok(()) => this.file.autosaved(generation),
                    Err(e) => eprintln!("framecut: autosave to {} failed: {e}", path.display()),
                }
                // Changes made while writing get their own autosave.
                this.schedule_autosave(cx);
            });
        }));
    }

    pub fn save_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.file.path().map(Path::to_path_buf) {
            Some(path) => self.write_project(path, cx),
            None => self.save_project_as(window, cx),
        }
    }

    pub fn save_project_as(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let chosen =
            cx.prompt_for_new_path(&self.project_dir(), Some(&self.file.suggested_file_name()));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = chosen.await {
                let _ = this.update(cx, |this, cx| this.write_project(with_extension(path), cx));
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
    /// probes make this instant); until then the browser lists the files by name.
    pub fn open_project_at(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let mut project = match Project::load(&path) {
            Ok(p) => p,
            Err(e) => {
                self.show_message(format!("Cannot open {}: {e}", path.display()), true, cx);
                return;
            }
        };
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
                proxy_status: if m.path.exists() {
                    "Reading…".into()
                } else {
                    "Offline".into()
                },
                thumbnail: None,
            })
            .collect();
        let present: Vec<PathBuf> = media
            .iter()
            .filter(|m| m.path.exists())
            .map(|m| m.path.clone())
            .collect();
        let file = ProjectFile::opened(path);
        let name = file.name().to_string();
        self.replace_project(project, file, media, window, cx);
        self.library.import(&present);
        let offline = self.media.len() - present.len();
        if offline > 0 {
            self.show_message(
                format!("Opened {name}; {offline} source files are offline"),
                true,
                cx,
            );
        } else {
            self.show_message(format!("Opened {name}"), false, cx);
        }
    }

    /// Saves the project to `path` on a background thread. A save asked for while another is
    /// writing runs right after it.
    fn write_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.save_task.is_some() {
            self.save_again = Some(path);
            return;
        }
        let project = self.project.clone();
        let generation = self.file.generation();
        self.save_task = Some(cx.spawn(async move |this, cx| {
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { write(&project, &target) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.save_task = None;
                this.saved(generation, path, result, cx);
                if let Some(next) = this.save_again.take() {
                    this.write_project(next, cx);
                }
            });
        }));
    }

    fn saved(
        &mut self,
        generation: u64,
        path: PathBuf,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => {
                // The recovery copy of the old name is no longer needed.
                let old_recovery =
                    project_file::autosave_dir().map(|d| self.file.autosave_path(&d));
                self.file.saved(generation, path);
                if !self.file.is_dirty() {
                    self.autosave_task = None;
                    if let Some(p) = old_recovery {
                        let _ = std::fs::remove_file(p);
                    }
                }
                let name = self.file.name().to_string();
                self.show_message(format!("Saved {name}"), false, cx);
            }
            Err(e) => self.show_message(format!("Cannot save {}: {e}", path.display()), true, cx),
        }
    }

    /// Saves now, on this thread, for the unsaved-changes prompt. Returns whether it worked.
    fn save_blocking(&mut self, path: PathBuf, cx: &mut Context<Self>) -> bool {
        let generation = self.file.generation();
        let result = write(&self.project, &path);
        let ok = result.is_ok();
        self.saved(generation, path, result, cx);
        ok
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
                1 => then(this, window, cx),
                _ => {}
            });
        })
        .detach();
    }

    fn save_then(&mut self, window: &mut Window, cx: &mut Context<Self>, then: Then) {
        if let Some(path) = self.file.path().map(Path::to_path_buf) {
            if self.save_blocking(path, cx) {
                then(self, window, cx);
            }
            return;
        }
        let chosen =
            cx.prompt_for_new_path(&self.project_dir(), Some(&self.file.suggested_file_name()));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(path))) = chosen.await {
                let _ = this.update_in(cx, move |this, window, cx| {
                    if this.save_blocking(with_extension(path), cx) {
                        then(this, window, cx);
                    }
                });
            }
        })
        .detach();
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
