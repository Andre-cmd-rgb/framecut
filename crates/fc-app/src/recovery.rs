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

use crate::project_commands::{Opened, read_project};
use crate::project_file::{self, ProjectFile, Recovery, Sidecar, Snapshot};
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

impl RecoveryRow {
    /// What the bar says about this copy when it is the only one. `opened`: the bar is about
    /// the project just opened. A copy that can't be read adds its reason after this.
    pub fn sentence(&self, opened: bool) -> String {
        let (name, time) = (&self.recovery.name, &self.time);
        if self.discarded {
            format!("Discarded the autosaved copy of {name}.")
        } else if self.recovery.problem.is_some() {
            format!("Framecut closed with unsaved changes to {name}.")
        } else if self.recovery.older_than_saved() {
            // Not "unsaved changes": the file was written since, and may hold more.
            format!("An autosaved copy of {name} from {time} is older than the saved file.")
        } else if opened {
            format!("{name} has autosaved changes from {time} that were never saved.")
        } else {
            format!("Framecut closed with unsaved changes to {name}. Autosaved {time}.")
        }
    }

    /// When the copy was autosaved, as its row says it when several are listed.
    pub fn when(&self) -> String {
        if self.recovery.older_than_saved() {
            format!("{} \u{b7} older than the file", self.time)
        } else {
            self.time.clone()
        }
    }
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
    /// Lists recovery copies on a background thread and shows the bar if there are any. With
    /// `say_none`, says so when there are none (the command that asks for the list).
    pub(crate) fn list_recoveries(&mut self, say_none: bool, cx: &mut Context<Self>) {
        let Some(dir) = project_file::autosave_dir() else {
            return;
        };
        // Copies this session wrote are not ones Framecut closed on.
        let listing = cx.background_executor().spawn({
            let dir = dir.clone();
            async move { rows_for(project_file::list_recoveries(&dir, project_file::session())) }
        });
        self.recovery.listing = Some(cx.spawn(async move |this, cx| {
            let mut rows = listing.await;
            let _ = this.update(cx, |this, cx| {
                this.recovery.listing = None;
                // The open project's own copy (a restored one, adopted) is not one Framecut
                // closed on: it is deleted when the project is saved, and must not be offered
                // or discarded meanwhile.
                if this.file.has_copy() {
                    let own = this.file.autosave_path(&dir, this.project.id());
                    rows.retain(|r| r.recovery.copy != own);
                }
                let empty = rows.is_empty();
                this.recovery.merge(rows);
                if empty && say_none {
                    this.show_message("No autosaved copies to restore.", false, cx);
                } else if !empty {
                    cx.notify();
                }
            });
        }));
    }

    /// `copy` is about to be written (by autosave) or taken (by a restore) as the open
    /// project's own, and is not yet: a file already there is an earlier session's copy
    /// (of a project with the same name, or of the file just opened) and moves aside first,
    /// with its row if the bar offers it, so changes the user hasn't decided about are never
    /// overwritten. Returns whether `copy` is free to write.
    pub(crate) fn keep_offered_copy(&mut self, copy: &Path) -> bool {
        let row = self
            .recovery
            .rows
            .iter_mut()
            .find(|r| r.recovery.copy == copy);
        // A discarded row's files have other names; they move with it, for its Undo.
        if row.is_none() && !copy.exists() {
            return true;
        }
        // Never the name of a copy moved aside before: that one is still the user's to
        // decide about.
        let aside = project_file::free_aside_path(copy, SystemTime::now());
        match project_file::move_recovery(copy, &aside) {
            Ok(()) => {
                project_file::drop_older_asides(copy, &aside);
                if let Some(row) = row {
                    row.recovery.copy = aside;
                }
                true
            }
            Err(e) => {
                log::warn!(
                    "cannot move the autosaved copy {} aside: {e}",
                    copy.display()
                );
                false
            }
        }
    }

    /// After opening a project: `recovery`, a copy of it that an earlier session left (it
    /// ended without the user deciding about its changes), is offered in the bar. The copy
    /// was looked up while the project was read, off this thread.
    pub(crate) fn offer_copy_of_open_project(
        &mut self,
        recovery: Recovery,
        cx: &mut Context<Self>,
    ) {
        // Copies of other projects already in the bar stay listed.
        self.recovery.merge(rows_for(vec![recovery]));
        self.recovery.opened = self.recovery.rows.len() == 1;
        self.recovery.hidden = false;
        cx.notify();
    }

    /// Restore: after the unsaved-changes question, opens the copy as its original file with
    /// unsaved changes. The user's file is untouched until they save.
    pub fn restore_recovery_at(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    /// Reads the copy on a background thread (and looks there which of its media files
    /// exist), then makes it the open project. If the open project changed while the copy
    /// was read, the unsaved-changes question is asked again.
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
        let before = (self.file.id(), self.file.generation());
        let copy = recovery.copy.clone();
        let reading = cx
            .background_executor()
            .spawn(async move { read_project(&copy, false) });
        self.open_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = reading.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                this.open_task = None;
                // Text typed meanwhile is a change too.
                this.commit_title_draft(cx);
                match result {
                    Ok(opened) if (this.file.id(), this.file.generation()) == before => {
                        this.finish_restore(recovery, opened, window, cx)
                    }
                    Ok(opened) => this.confirm_discard(
                        window,
                        cx,
                        Box::new(move |this, window, cx| {
                            this.finish_restore(recovery, opened, window, cx)
                        }),
                    ),
                    Err(e) => {
                        this.stay_open(cx);
                        this.restore_failed(&recovery, &e.to_string(), cx)
                    }
                }
            });
        }));
    }

    /// The copy can't be read: its row says why, and so does the status bar.
    fn restore_failed(&mut self, recovery: &Recovery, problem: &str, cx: &mut Context<Self>) {
        if let Some(row) = self
            .recovery
            .rows
            .iter_mut()
            .find(|r| r.recovery.copy == recovery.copy)
        {
            row.recovery.problem = Some(problem.to_string());
        }
        self.show_message(
            format!("Can't restore {}: {problem}", recovery.name),
            true,
            cx,
        );
    }

    fn finish_restore(
        &mut self,
        recovery: Recovery,
        opened: Opened,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (project, present) = (opened.loaded.project, opened.present);
        // The copy now belongs to the open project: under its autosave name, saving or "Don't
        // Save" deletes it as it would the project's own. If it can't be put there, it stays
        // in the bar as it is, and the project autosaves a copy of its own. A save still
        // expects the original as the copy's session last saw it.
        let mut file = ProjectFile::restored(
            recovery.original.clone(),
            &recovery.name,
            recovery.original_version,
        );
        let owned = project_file::autosave_dir().is_some_and(|dir| {
            let own = file.autosave_path(&dir, project.id());
            self.adopt_copy(&recovery.copy, &own, &project, &recovery)
        });
        if owned {
            self.recovery
                .rows
                .retain(|r| r.recovery.copy != recovery.copy);
            // It already holds the project as restored.
            file.autosaved(file.generation());
        }
        let dropped = project.dropped_transitions().len();
        self.open_loaded_project(project, file, &present, window, cx);
        if !owned {
            self.schedule_autosave(cx);
        }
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

    /// Puts the restored `copy` (of `recovery`, read as `project`) under `own`, the autosave
    /// name of the project it becomes, and makes it this session's: its sidecar names this
    /// session and the restored project's revision, so a save that holds it deletes it.
    /// Another copy already there moves aside first (see [`Workspace::keep_offered_copy`]).
    /// Returns whether the copy is at `own` now.
    fn adopt_copy(
        &mut self,
        copy: &Path,
        own: &Path,
        project: &Project,
        recovery: &Recovery,
    ) -> bool {
        if copy != own {
            if !self.keep_offered_copy(own) {
                return false;
            }
            // The copy and its sidecar move together or not at all.
            if project_file::move_recovery(copy, own).is_err() || !own.exists() {
                return false;
            }
        }
        // If this fails the copy keeps the earlier session's sidecar: autosave then moves it
        // aside rather than replace it, and no save deletes it. Lossless either way.
        let sidecar = Sidecar::new(
            Snapshot::of(project),
            recovery.original.as_deref(),
            &recovery.name,
            recovery.original_version,
            project_file::session(),
        );
        let _ = project_file::write_sidecar(own, &sidecar);
        // The copy is this running session's now: other Framecuts must not offer it.
        if let Some(dir) = own.parent() {
            self.recovery_writer
                .hold_session(dir, project_file::session());
        }
        true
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
                    format!(
                        "The autosaved copy of {name} can't be read; it can only be discarded."
                    ),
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
            self.list_recoveries(true, cx);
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
                original_version: None,
                session: String::new(),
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

    /// A copy older than its saved file is offered like any other (nothing is deleted for its
    /// age), but the bar doesn't call it unsaved changes: the file may hold more.
    #[test]
    fn the_bar_says_what_a_copy_is() {
        use std::time::Duration;
        let hour = Duration::from_secs(3600);
        let mut trip = row("Trip", false);
        assert_eq!(
            trip.sentence(false),
            "Framecut closed with unsaved changes to Trip. Autosaved today 14:32."
        );
        assert_eq!(
            trip.sentence(true),
            "Trip has autosaved changes from today 14:32 that were never saved."
        );
        assert_eq!(trip.when(), "today 14:32");
        // Saved before the copy was written: still unsaved changes.
        trip.recovery.autosaved = UNIX_EPOCH + 2 * hour;
        trip.recovery.saved = Some(UNIX_EPOCH + hour);
        assert!(
            trip.sentence(false)
                .starts_with("Framecut closed with unsaved changes")
        );
        // The file was written after the copy.
        trip.recovery.saved = Some(UNIX_EPOCH + 3 * hour);
        for opened in [false, true] {
            assert_eq!(
                trip.sentence(opened),
                "An autosaved copy of Trip from today 14:32 is older than the saved file."
            );
        }
        assert_eq!(trip.when(), "today 14:32 \u{b7} older than the file");
        trip.recovery.problem = Some("not a project".into());
        assert_eq!(
            trip.sentence(false),
            "Framecut closed with unsaved changes to Trip."
        );
        trip.discarded = true;
        assert_eq!(trip.sentence(true), "Discarded the autosaved copy of Trip.");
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
