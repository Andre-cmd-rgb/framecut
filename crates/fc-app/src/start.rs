//! Starting: a new project, and the projects opened or saved lately (kept in the settings).

use std::path::{Path, PathBuf};

use fc_timeline::FileError;
use gpui::{Context, Window};

use crate::imports::is_project_path;
use crate::project_file::ProjectFile;
use crate::workspace::Workspace;

/// How many projects the settings remember.
const MAX_RECENT: usize = 8;

/// `recent` with `path` in front, once.
fn with_recent(recent: &[PathBuf], path: &Path) -> Vec<PathBuf> {
    std::iter::once(path)
        .chain(recent.iter().map(PathBuf::as_path).filter(|p| *p != path))
        .take(MAX_RECENT)
        .map(Path::to_path_buf)
        .collect()
}

/// What the paths Framecut was started with ask for: a project to open, or files and folders to
/// import. A project comes alone.
fn asked_for(paths: Vec<PathBuf>) -> (Option<PathBuf>, Vec<PathBuf>) {
    // Paths are saved with the project, so they can't depend on where Framecut was started.
    let mut paths: Vec<PathBuf> = paths
        .into_iter()
        .map(|p| std::path::absolute(&p).unwrap_or(p))
        .collect();
    match paths.iter().position(|p| is_project_path(p)) {
        Some(i) => {
            let project = paths.swap_remove(i);
            for p in &paths {
                log::warn!("not opened besides a project: {}", p.display());
            }
            (Some(project), Vec::new())
        }
        None => (None, paths),
    }
}

/// Whether opening `path` failed with `e` because the project was moved or deleted. Its folder
/// is still there then; without it, its disk may only be disconnected. Looks at the disk.
pub(crate) fn is_gone(e: &FileError, path: &Path) -> bool {
    matches!(e, FileError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound)
        && path.parent().is_some_and(Path::is_dir)
}

impl Workspace {
    /// Opens or imports what Framecut was started with (dropped on its icon, or named on the
    /// command line).
    pub(crate) fn open_at_start(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (project, media) = asked_for(paths);
        match project {
            Some(path) => self.open_project_at(path, window, cx),
            None => self.import_paths(&media, cx),
        }
    }

    /// Starts an empty project, after asking about unsaved changes of this one.
    pub fn new_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(
            window,
            cx,
            Box::new(|this, window, cx| {
                this.replace_project(
                    crate::demo::empty(),
                    ProjectFile::new("Untitled"),
                    Vec::new(),
                    window,
                    cx,
                );
            }),
        );
    }

    /// Opens a project from the list of recent ones.
    pub fn open_recent(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(
            window,
            cx,
            Box::new(move |this, window, cx| this.open_project_at(path, window, cx)),
        );
    }

    /// `path` was opened or saved: it goes to the front of the recent projects.
    pub(crate) fn remember_project(&mut self, path: &Path) {
        // The scripted UI bench leaves the user's list alone.
        if self.bin.recent.first().is_some_and(|p| p == path) || crate::ui_bench::requested() {
            return;
        }
        self.bin.recent = with_recent(&self.bin.recent, path);
        self.save_settings();
    }

    /// The project at `path` isn't there any more ([`is_gone`]): it leaves the list.
    pub(crate) fn forget_project(&mut self, path: &Path) {
        if self.bin.recent.iter().any(|p| p == path) {
            self.bin.recent.retain(|p| p != path);
            self.save_settings();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_projects_are_listed_once_latest_first() {
        let p = |n: usize| PathBuf::from(format!("/films/{n}.framecut"));
        let mut recent = Vec::new();
        for n in 0..12 {
            recent = with_recent(&recent, &p(n));
        }
        assert_eq!(recent.len(), MAX_RECENT);
        recent = with_recent(&recent, &p(9));
        assert_eq!(recent[..3], [p(9), p(11), p(10)]);
        assert_eq!(recent.iter().filter(|r| **r == p(9)).count(), 1);
    }

    #[test]
    fn a_project_is_opened_and_anything_else_imported() {
        let absolute = |s: &str| std::path::absolute(s).unwrap();
        let names = |n: &[&str]| n.iter().map(PathBuf::from).collect::<Vec<_>>();
        let (project, media) = asked_for(names(&["Card 1", "song.wav"]));
        assert_eq!(project, None);
        assert_eq!(media, [absolute("Card 1"), absolute("song.wav")]);
        let (project, media) = asked_for(names(&["Card 1", "Trip.framecut"]));
        assert_eq!(project, Some(absolute("Trip.framecut")));
        assert!(media.is_empty());
        assert_eq!(asked_for(Vec::new()), (None, Vec::new()));
    }

    #[test]
    fn only_a_project_that_is_gone_leaves_the_list() {
        let dir = crate::testing::TempDir::new("recent");
        let gone = |path: &Path| {
            let e = fc_timeline::Project::load(path).unwrap_err();
            is_gone(&e, path)
        };
        assert!(gone(&dir.path().join("Gone.framecut")));
        let bad = dir.path().join("Bad.framecut");
        std::fs::write(&bad, "not a project").unwrap();
        assert!(!gone(&bad), "it is there");
        let away = dir.path().join("Disk").join("Trip.framecut");
        assert!(!gone(&away), "its disk may come back");
    }
}
