//! Startup recovery: offers back the recovery copies autosave left when Framecut ended
//! without the user deciding about unsaved changes.
//!
//! The listing runs on a background thread at startup; the window never waits for it. The bar
//! it fills (see `ui/recovery_bar.rs`) takes no focus and asks nothing: Restore opens the copy
//! as the original file with unsaved changes, Discard renames the copy aside (undoable until
//! the bar closes), and ✕ hides the bar for this session.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fc_timeline::Project;
use gpui::{Context, Task, Window};

use crate::project_file::{self, ProjectFile, Recovery};
use crate::workspace::Workspace;

/// One copy in the bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryRow {
    pub recovery: Recovery,
    /// `today 14:32`, worked out when the copy was listed.
    pub time: String,
    /// Discarded in this session: the row offers Undo until the bar closes.
    pub discarded: bool,
}

/// The recovery bar's state.
#[derive(Default)]
pub struct RecoveryBar {
    pub rows: Vec<RecoveryRow>,
    /// Hidden for this session; the copies are kept for the next launch.
    pub hidden: bool,
    /// The several-projects bar shows its rows.
    pub expanded: bool,
    /// The bar is about a project just opened that has a newer copy.
    pub opened: bool,
    listing: Option<Task<()>>,
}

impl RecoveryBar {
    pub fn visible(&self) -> bool {
        !self.hidden && !self.rows.is_empty()
    }

    /// Rows not discarded.
    pub fn live(&self) -> usize {
        self.rows.iter().filter(|r| !r.discarded).count()
    }

    /// The first row that can be restored or discarded (what the commands act on).
    pub fn first_live(&self) -> Option<usize> {
        self.rows.iter().position(|r| !r.discarded)
    }

    /// Whether `copy` is offered in the bar (so "Don't Save" must not delete it).
    pub fn offers(&self, copy: &Path) -> bool {
        self.rows
            .iter()
            .any(|r| !r.discarded && r.recovery.copy == copy)
    }

    /// Adds rows for copies not listed yet.
    fn merge(&mut self, rows: Vec<RecoveryRow>) {
        for row in rows {
            if !self
                .rows
                .iter()
                .any(|r| r.recovery.copy == row.recovery.copy)
            {
                self.rows.push(row);
            }
        }
        if self.rows.len() > 1 {
            self.opened = false;
        }
    }

    /// ✕: hides the bar; discarded rows can no longer be undone and leave it.
    pub fn close(&mut self) {
        self.hidden = true;
        self.expanded = false;
        self.rows.retain(|r| !r.discarded);
    }
}

/// Rows for `list`, with times as the bar says them.
fn rows_for(list: Vec<Recovery>) -> Vec<RecoveryRow> {
    let tz = jiff::tz::TimeZone::system();
    let now = SystemTime::now();
    list.into_iter()
        .map(|recovery| RecoveryRow {
            time: project_file::autosaved_label(recovery.autosaved, now, &tz),
            recovery,
            discarded: false,
        })
        .collect()
}

/// The text of a notice about transitions loading dropped (none: empty).
pub fn dropped_transitions_text(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "1 transition no longer fit its clips and was left out. Save to keep the project \
              this way."
            .to_string(),
        n => format!(
            "{n} transitions no longer fit their clips and were left out. Save to keep the \
             project this way."
        ),
    }
}

impl Workspace {
    /// Lists recovery copies on a background thread and shows the bar if there are any.
    pub(crate) fn list_recoveries(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = project_file::autosave_dir() else {
            return;
        };
        let listing = cx
            .background_executor()
            .spawn(async move { rows_for(project_file::list_recoveries(&dir)) });
        self.recovery.listing = Some(cx.spawn(async move |this, cx| {
            let rows = listing.await;
            let _ = this.update(cx, |this, cx| {
                this.recovery.listing = None;
                let empty = rows.is_empty();
                this.recovery.merge(rows);
                if !empty {
                    cx.notify();
                }
            });
        }));
    }

    /// Autosave is about to write `copy`: a copy the bar still offers there (an earlier
    /// session's, of a project with the same name or the one just opened) moves aside first,
    /// so autosave never overwrites changes the user hasn't decided about. Returns whether
    /// `copy` is free to write.
    pub(crate) fn keep_offered_copy(&mut self, copy: &Path) -> bool {
        let Some(row) = self
            .recovery
            .rows
            .iter_mut()
            .find(|r| r.recovery.copy == copy)
        else {
            return true;
        };
        let aside = project_file::aside_path(copy, SystemTime::now());
        match project_file::move_recovery(copy, &aside) {
            Ok(()) => {
                row.recovery.copy = aside;
                true
            }
            Err(e) => {
                eprintln!(
                    "framecut: cannot move the autosaved copy {} aside: {e}",
                    copy.display()
                );
                false
            }
        }
    }

    /// After opening `path`: a recovery copy newer than the file is offered in the bar.
    pub(crate) fn offer_newer_copy(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(dir) = project_file::autosave_dir() else {
            return;
        };
        let copy = ProjectFile::opened(path.to_path_buf()).autosave_path(&dir);
        let Some(recovery) = project_file::recovery_for(&copy, false) else {
            return;
        };
        // Copies of other projects already in the bar stay listed.
        self.recovery.merge(rows_for(vec![recovery]));
        self.recovery.opened = self.recovery.rows.len() == 1;
        self.recovery.hidden = false;
        cx.notify();
    }

    /// Restore: after the unsaved-changes question, opens the copy as its original file with
    /// unsaved changes. The user's file is untouched until they save.
    pub fn restore_recovery_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.recovery.rows.get(index) else {
            return;
        };
        if row.discarded || row.recovery.problem.is_some() {
            return;
        }
        let recovery = row.recovery.clone();
        self.confirm_discard(
            window,
            cx,
            Box::new(move |this, window, cx| this.restore_now(recovery, window, cx)),
        );
    }

    fn restore_now(&mut self, recovery: Recovery, window: &mut Window, cx: &mut Context<Self>) {
        // Autosave may have moved the copy aside while the unsaved-changes question was open.
        let mut recovery = recovery;
        if let Some(row) = self.recovery.rows.iter().find(|r| {
            r.recovery.original == recovery.original
                && r.recovery.name == recovery.name
                && r.recovery.autosaved == recovery.autosaved
        }) {
            recovery.copy = row.recovery.copy.clone();
        }
        let project = match Project::load(&recovery.copy) {
            Ok(p) => p,
            Err(e) => {
                let problem = e.to_string();
                if let Some(row) = self
                    .recovery
                    .rows
                    .iter_mut()
                    .find(|r| r.recovery.copy == recovery.copy)
                {
                    row.recovery.problem = Some(problem.clone());
                }
                self.show_message(
                    format!("Can't restore {}: {problem}", recovery.name),
                    true,
                    cx,
                );
                return;
            }
        };
        self.recovery
            .rows
            .retain(|r| r.recovery.copy != recovery.copy);
        let file = ProjectFile::restored(recovery.original.clone(), &recovery.name);
        // The copy now belongs to the open project: under its autosave name, saving or "Don't
        // Save" deletes it as it would the project's own.
        if let Some(dir) = project_file::autosave_dir() {
            let own = file.autosave_path(&dir);
            if own != recovery.copy && self.keep_offered_copy(&own) {
                let _ = project_file::move_recovery(&recovery.copy, &own);
            }
        }
        let dropped = project.dropped_transitions().len();
        self.open_loaded_project(project, file, window, cx);
        let mut text = format!(
            "Restored the autosaved copy of {}. Save to keep it.",
            recovery.name
        );
        if dropped > 0 {
            text.push(' ');
            text.push_str(&dropped_transitions_text(dropped));
        }
        self.show_notice(
            crate::notice::Notice::info(text).held(crate::notice::LONG_TIME),
            cx,
        );
    }

    /// Discard: renames the copy aside; the row offers Undo until the bar closes.
    pub fn discard_recovery_at(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.recovery.rows.get_mut(index) else {
            return;
        };
        if row.discarded {
            return;
        }
        match project_file::discard_recovery(&row.recovery.copy) {
            Ok(()) => row.discarded = true,
            Err(e) => {
                let name = row.recovery.name.clone();
                self.show_message(
                    format!("Can't discard the autosaved copy of {name}: {e}"),
                    true,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub fn undo_discard_at(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.recovery.rows.get_mut(index) else {
            return;
        };
        if !row.discarded {
            return;
        }
        match project_file::undo_discard(&row.recovery.copy) {
            Ok(()) => row.discarded = false,
            Err(e) => {
                let name = row.recovery.name.clone();
                self.show_message(
                    format!("Can't bring back the autosaved copy of {name}: {e}"),
                    true,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub fn close_recovery_bar(&mut self, cx: &mut Context<Self>) {
        self.recovery.close();
        cx.notify();
    }

    pub fn toggle_recovery_rows(&mut self, cx: &mut Context<Self>) {
        self.recovery.expanded = !self.recovery.expanded;
        cx.notify();
    }

    // ----- Commands ------------------------------------------------------------------------

    pub fn restore_recovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.recovery.first_live() {
            Some(i) if self.recovery.rows[i].recovery.problem.is_none() => {
                self.restore_recovery_at(i, window, cx)
            }
            Some(i) => {
                let name = self.recovery.rows[i].recovery.name.clone();
                self.show_message(
                    format!("The autosaved copy of {name} can't be read; it can only be discarded."),
                    true,
                    cx,
                );
            }
            None => self.show_message("No autosaved copies to restore.", false, cx),
        }
    }

    pub fn discard_recovery(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        match self.recovery.first_live() {
            Some(i) => {
                self.recovery.hidden = false;
                self.discard_recovery_at(i, cx);
            }
            None => self.show_message("No autosaved copies to discard.", false, cx),
        }
    }

    /// Reopens a hidden bar; with nothing in it, looks in the autosave folder again.
    pub fn show_recoveries(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.recovery.hidden = false;
        if self.recovery.rows.is_empty() {
            let Some(dir) = project_file::autosave_dir() else {
                return;
            };
            let listing = cx
                .background_executor()
                .spawn(async move { rows_for(project_file::list_recoveries(&dir)) });
            self.recovery.listing = Some(cx.spawn(async move |this, cx| {
                let rows = listing.await;
                let _ = this.update(cx, |this, cx| {
                    this.recovery.listing = None;
                    if rows.is_empty() {
                        this.show_message("No autosaved copies to restore.", false, cx);
                    }
                    this.recovery.merge(rows);
                    cx.notify();
                });
            }));
        }
        cx.notify();
    }
}

/// The original file of a recovery row for display: its path, or "never saved".
pub fn original_label(original: Option<&PathBuf>) -> String {
    original.map_or_else(|| "never saved".to_string(), |p| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn row(name: &str, discarded: bool) -> RecoveryRow {
        RecoveryRow {
            recovery: Recovery {
                copy: PathBuf::from(format!("C:/a/{name}.framecut")),
                original: None,
                name: name.to_string(),
                autosaved: UNIX_EPOCH,
                saved: None,
                problem: None,
            },
            time: "today 14:32".into(),
            discarded,
        }
    }

    #[test]
    fn the_bar_tracks_live_and_discarded_rows() {
        let mut bar = RecoveryBar::default();
        assert!(!bar.visible());
        bar.merge(vec![row("Trip", false), row("Wedding", true)]);
        assert!(bar.visible());
        assert_eq!(bar.live(), 1);
        assert_eq!(bar.first_live(), Some(0));
        assert!(bar.offers(Path::new("C:/a/Trip.framecut")));
        assert!(!bar.offers(Path::new("C:/a/Wedding.framecut")), "discarded");
        // A second listing adds only what is new.
        bar.merge(vec![row("Trip", false), row("Untitled", false)]);
        assert_eq!(bar.rows.len(), 3);
        // Closing hides it and forgets what was discarded.
        bar.close();
        assert!(!bar.visible());
        assert_eq!(bar.rows.len(), 2);
        bar.hidden = false;
        assert!(bar.visible());
    }

    #[test]
    fn dropped_transition_copy() {
        assert_eq!(dropped_transitions_text(0), "");
        assert_eq!(
            dropped_transitions_text(1),
            "1 transition no longer fit its clips and was left out. Save to keep the project \
             this way."
        );
        assert!(dropped_transitions_text(3).starts_with("3 transitions no longer fit their clips"));
        assert_eq!(original_label(None), "never saved");
    }
}
