//! The media browser's state beyond the clips themselves (imports, the selection of several
//! clips, the relink and input profile dialogs), and what happens to the project's sources
//! when the catalog reports: new clips, files that are missing or were replaced, thumbnails.
//!
//! A source with a problem stays in the browser with its problem named; nothing plays or is
//! shown for it until the user relinks it, and an alert says how many there are.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use fc_catalog::{ImportEvent, SkipReason, ThumbnailEvent};
use fc_core::{MediaId, Time};
use gpui::{Context, FocusHandle, Modifiers, RenderImage, ScrollHandle, Task, Window};

use crate::alerts::AlertKind;
use crate::images::{Picture, render_image};
use crate::imports::{Imports, Purpose, failure_reason};
use crate::library::{self, Arrival, Footage, LibraryEvent, ON_DEMAND, Reconciled};
use crate::lut_files::BadLuts;
use crate::media::{MediaItem, SourceState};
use crate::profiles::ProfileDialog;
use crate::relink::{RelinkReview, needs_of};
use crate::transport::Transport as _;
use crate::workspace::{ViewerMode, Workspace};

/// A dialog about the project's media.
#[derive(Debug)]
pub enum MediaDialog {
    Relink(RelinkReview),
    Profile(ProfileDialog),
}

/// See the module's documentation.
pub struct MediaBin {
    pub imports: Imports,
    /// Clips selected besides the one in the source viewer.
    also: Vec<MediaId>,
    /// The user chose the selected clip. Until then it is the browser's first one, whichever
    /// is read first.
    chosen: bool,
    pub dialog: Option<MediaDialog>,
    pub dialog_focus: FocusHandle,
    /// The dialog's search, or the files it reads.
    pub(crate) dialog_task: Option<Task<()>>,
    /// Where an import met the footage of missing sources.
    pub(crate) found: HashMap<MediaId, PathBuf>,
    pub scroll: ScrollHandle,
    /// Of the open dialog, the files that were not imported and the recent projects.
    pub(crate) dialog_scroll: ScrollHandle,
    pub(crate) failures_scroll: ScrollHandle,
    pub(crate) recent_scroll: ScrollHandle,
    /// The browser's lines as they were last drawn.
    pub(crate) lines: Option<crate::ui::media_browser::BrowserLines>,
    /// The keyboard's place in the browser (`ui/media_keys.rs`).
    pub focus: FocusHandle,
    /// Projects opened or saved lately, latest first.
    pub recent: Vec<PathBuf>,
    /// The LUT files of the project's grades that can't be used, and the look for them.
    pub(crate) bad_luts: BadLuts,
    pub(crate) lut_task: Option<Task<()>>,
    /// Looks whether the project's files changed on disk (`sources.rs`).
    pub(crate) look_task: Option<Task<()>>,
}

impl MediaBin {
    pub fn new(recent: Vec<PathBuf>, cx: &mut Context<Workspace>) -> MediaBin {
        MediaBin {
            imports: Imports::default(),
            also: Vec::new(),
            chosen: false,
            dialog: None,
            dialog_focus: cx.focus_handle(),
            dialog_task: None,
            found: HashMap::new(),
            scroll: ScrollHandle::new(),
            dialog_scroll: ScrollHandle::new(),
            failures_scroll: ScrollHandle::new(),
            recent_scroll: ScrollHandle::new(),
            lines: None,
            focus: cx.focus_handle().tab_stop(true),
            recent,
            bad_luts: BadLuts::new(),
            lut_task: None,
            look_task: None,
        }
    }

    /// Forgets what belonged to the project before.
    pub(crate) fn clear(&mut self) {
        self.imports.clear();
        self.also.clear();
        self.chosen = false;
        self.dialog = None;
        self.dialog_task = None;
        self.found.clear();
        self.scroll.set_offset(Default::default());
        self.bad_luts.clear();
        self.lut_task = None;
        self.look_task = None;
    }

    /// One clip is selected on its own again.
    pub(crate) fn select_one(&mut self) {
        self.also.clear();
        self.chosen = true;
    }

    pub fn is_also_selected(&self, id: MediaId) -> bool {
        self.also.contains(&id)
    }

    /// The other selected clips, for the browser's key.
    pub fn also_selected(&self) -> &[MediaId] {
        &self.also
    }
}

/// The selection after a click on `clicked` with modifiers, as the clip in the source viewer
/// (on the Color page the shot being graded) and the others. `order` is the panel's.
pub(crate) fn click<T: Copy + PartialEq>(
    order: &[T],
    primary: Option<T>,
    also: &[T],
    clicked: T,
    range: bool,
) -> (Option<T>, Vec<T>) {
    let place = |id: T| order.iter().position(|o| *o == id);
    if range {
        let (Some(from), Some(to)) = (primary.and_then(place), place(clicked)) else {
            return (Some(clicked), Vec::new());
        };
        let span = &order[from.min(to)..=from.max(to)];
        let others = span.iter().copied().filter(|id| Some(*id) != primary);
        return (primary, others.collect());
    }
    let mut others: Vec<T> = also.to_vec();
    if primary == Some(clicked) {
        // The next selected clip takes its place; the last one stays.
        let next = (!others.is_empty()).then(|| others.remove(0));
        return (next.or(primary), others);
    }
    match others.iter().position(|id| *id == clicked) {
        Some(i) => {
            others.remove(i);
        }
        None => others.push(clicked),
    }
    (primary.or(Some(clicked)), others)
}

/// What the alert says about sources with a problem; `None` without any.
fn missing_text(names: &[&str]) -> Option<String> {
    Some(match names {
        [] => return None,
        [one] => {
            format!("{one} is missing or was replaced, so it isn't shown, played or exported.")
        }
        [a, b] => format!(
            "{a} and {b} are missing or were replaced, so they aren't shown, played or exported."
        ),
        [a, b, rest @ ..] => format!(
            "{a}, {b} and {} more source files are missing or were replaced, so they aren't \
             shown, played or exported.",
            rest.len()
        ),
    })
}

impl Workspace {
    /// Every clip selected in the media browser, in its order.
    pub fn chosen_media(&self) -> Vec<MediaId> {
        self.media
            .iter()
            .map(|m| m.id)
            .filter(|id| self.selected_media == Some(*id) || self.bin.is_also_selected(*id))
            .collect()
    }

    /// A click on a clip in the browser: with Shift everything up to it is selected, with
    /// Ctrl (Cmd on macOS) it is added or removed.
    pub fn click_media(&mut self, id: MediaId, modifiers: Modifiers, cx: &mut Context<Self>) {
        if !modifiers.shift && !modifiers.secondary(cx) {
            self.select_media(id, cx);
            return;
        }
        let order = self.browser_order();
        let (primary, also) = click(
            &order,
            self.selected_media,
            &self.bin.also,
            id,
            modifiers.shift,
        );
        if let Some(p) = primary {
            self.select_media(p, cx);
        }
        self.bin.also = also;
        cx.notify();
    }

    /// Selects every clip in the browser. The one in the source viewer stays there.
    pub fn select_all_media(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let order = self.browser_order();
        let Some(first) = self.selected_media.or(order.first().copied()) else {
            return;
        };
        self.select_media(first, cx);
        self.bin.also = order.into_iter().filter(|id| *id != first).collect();
        cx.notify();
    }

    /// Clips as the browser shows them: day by day.
    pub(crate) fn browser_order(&self) -> Vec<MediaId> {
        crate::media::group_by_day(&self.media)
            .into_iter()
            .flat_map(|(_, indices)| indices)
            .map(|i| self.media[i].id)
            .collect()
    }

    /// Opens the folder the selected clip is in, with the file selected.
    pub fn show_media_in_folder(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        match self.selected_item() {
            Some(m) => cx.reveal_path(&m.path.clone()),
            None => self.show_message("Select a clip in the media browser first", true, cx),
        }
    }

    pub(crate) fn open_media_dialog(
        &mut self,
        dialog: MediaDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.bin.dialog = Some(dialog);
        self.bin.dialog_scroll = ScrollHandle::new();
        self.bin.dialog_task = None;
        window.focus(&self.bin.dialog_focus, cx);
        cx.notify();
    }

    pub fn close_media_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bin.dialog = None;
        self.bin.dialog_task = None;
        window.focus(&self.editor_focus, cx);
        cx.notify();
    }

    // ----- Pictures ----------------------------------------------------------------------

    /// The media's poster frame. One that isn't in memory is asked for; the slot that shows it
    /// promotes the request once it is on screen.
    pub fn thumbnail_image(&mut self, id: MediaId) -> Option<Arc<RenderImage>> {
        match self.thumbnails.get(id) {
            Picture::Ready(image) => Some(image),
            Picture::Failed => None,
            Picture::Absent => {
                self.request_poster(id);
                None
            }
        }
    }

    fn request_poster(&mut self, id: MediaId) {
        let has_picture = self
            .library
            .catalog
            .get(id)
            .is_some_and(|e| e.video().is_some());
        if has_picture && !self.library.request_thumbnail(id) {
            self.thumbnails.insert(id, None);
        }
    }

    /// Forgets the pictures of `id`: another file, or its colors are read another way.
    pub(crate) fn drop_pictures(&mut self, id: MediaId) {
        self.library.cancel_pictures(id);
        self.thumbnails.remove(id);
        self.head_frames.retain(|k| k.0 != id);
        self.library_rev += 1;
    }

    /// A poster or a frame at a clip's in point arrived. Returns whether a panel shows it: one
    /// made ahead of time redraws nothing.
    fn take_picture(&mut self, event: ThumbnailEvent) -> bool {
        let (ticket, media, picture) = match event {
            ThumbnailEvent::Ready {
                ticket,
                media,
                thumbnail,
                ..
            } => (ticket, media, render_image(&thumbnail)),
            ThumbnailEvent::Failed {
                ticket,
                media,
                error,
            } => {
                log::warn!("no thumbnail for {media}: {error}");
                (ticket, media, None)
            }
        };
        if let Some(key) = self.library.head_frame_finished(ticket) {
            return self.head_frames.arrive(key, picture);
        }
        self.library.thumbnail_finished(media, ticket) && self.thumbnails.arrive(media, picture)
    }

    // ----- Reports from the catalog ---------------------------------------------------------

    /// Takes a batch of catalog reports: new and refreshed clips, files that could not be read,
    /// proxy checks, thumbnails and finished imports.
    pub(crate) fn apply_library_events(
        &mut self,
        events: Vec<LibraryEvent>,
        cx: &mut Context<Self>,
    ) {
        let mut batch = Batch::default();
        // Results of an import or a check may change what is shown; stale ones change nothing.
        let mut redraw = false;
        // A picture changes only the panels that show it (`ImageCache::arrivals`).
        let mut pictures = false;
        for event in events {
            match event {
                LibraryEvent::Import { generation, .. } if !self.library.is_current(generation) => {
                }
                LibraryEvent::Import { job, event, .. } => {
                    redraw = true;
                    self.apply_import(job, event, &mut batch, cx);
                }
                LibraryEvent::Thumbnail(t) => pictures |= self.take_picture(t),
            }
        }
        for id in &batch.changed {
            if let Some(entry) = self.library.catalog.get(*id) {
                batch.edited |= library::sync_media_ref(&mut self.project, entry);
            }
            self.catalog_changed(*id);
        }
        if batch.edited {
            self.project_changed(cx);
        }
        if !batch.changed.is_empty() {
            self.settle_sources(&batch.changed, cx);
        } else if redraw || pictures {
            self.library_rev += u64::from(redraw);
            cx.notify();
        }
    }

    fn apply_import(
        &mut self,
        job: u64,
        event: ImportEvent,
        batch: &mut Batch,
        cx: &mut Context<Self>,
    ) {
        match event {
            ImportEvent::Clip { clip, .. } => {
                let path = clip.path().to_path_buf();
                let used = || {
                    let same = self.media.iter().filter(|m| m.path == path);
                    needs_of(&self.project, &same.map(|m| m.id).collect::<Vec<_>>())
                };
                if let Some(reason) = library::unusable(&clip.original, used) {
                    log::warn!("cannot use {}: {reason}", path.display());
                    let state = SourceState::Unreadable(reason.clone());
                    return self.file_refused(job, path, state, &reason, batch);
                }
                if clip.original.description.cut_off().is_some() {
                    log::warn!("{} ends before it should", path.display());
                    self.bin.imports.incomplete(job);
                }
                let adding = self.bin.imports.purpose(job) == Some(Purpose::Import);
                let footage = batch
                    .footage
                    .get_or_insert_with(|| Footage::of(&self.project));
                let arrivals = self
                    .library
                    .add_clip(&mut self.project, footage, *clip, adding);
                let mut added = false;
                for arrival in arrivals {
                    match arrival {
                        Arrival::New(id) => {
                            added = true;
                            batch.edited = true;
                            self.waves.file_read(id);
                            batch.changed.insert(id);
                        }
                        Arrival::Known(id) => {
                            self.waves.file_read(id);
                            batch.changed.insert(id);
                        }
                        Arrival::Changed(id, differences) => {
                            self.source_failed(id, SourceState::Changed(differences));
                            batch.changed.insert(id);
                        }
                        Arrival::Copy { of, path } => self.bin.imports.found_lost(job, of, path),
                    }
                }
                self.bin.imports.read(job, &path, added);
            }
            ImportEvent::Verified { original, pairing } => {
                if let Some(id) = self.library.catalog.set_verified(*original, *pairing) {
                    self.library.verification_done(id);
                    batch.changed.insert(id);
                }
            }
            ImportEvent::Failed { path, kind, error } => {
                log::warn!("cannot read {}: {error}", path.display());
                self.file_failed(job, path, Some(kind), batch);
            }
            ImportEvent::Skipped { path, reason } => match reason {
                SkipReason::NotMedia => self.file_failed(job, path, None, batch),
                SkipReason::OrphanProxy => {
                    log::info!("{} is a proxy without its original", path.display());
                }
            },
            ImportEvent::ScanFinished { clips } => self.bin.imports.scanned(job, clips),
            ImportEvent::Finished(summary) if job != ON_DEMAND => {
                self.library.job_finished(job);
                if let Some(progress) = self.bin.imports.finished(job) {
                    if progress.purpose == Purpose::Sources {
                        self.end_checks(batch);
                    }
                    self.import_ended(progress, &summary, cx);
                }
            }
            ImportEvent::Finished(_) => {}
        }
    }

    /// `path` could not be read (`kind`: why; `None`: it holds no picture or sound): the
    /// project's sources there say so, an import lists it.
    fn file_failed(
        &mut self,
        job: u64,
        path: PathBuf,
        kind: Option<fc_catalog::FailureKind>,
        batch: &mut Batch,
    ) {
        let reason = failure_reason(kind);
        let state = match kind {
            Some(fc_catalog::FailureKind::NotFound) => SourceState::Missing,
            _ => SourceState::Unreadable(reason.to_string()),
        };
        self.file_refused(job, path, state, reason, batch);
    }

    /// Nothing of the file at `path` can be used, for `reason`: the project's sources there
    /// become `state`, an import lists it.
    fn file_refused(
        &mut self,
        job: u64,
        path: PathBuf,
        state: SourceState,
        reason: &str,
        batch: &mut Batch,
    ) {
        let ids: Vec<MediaId> = self
            .media
            .iter()
            .filter(|m| m.path == path)
            .map(|m| m.id)
            .collect();
        for id in ids {
            self.source_failed(id, state.clone());
            batch.changed.insert(id);
        }
        self.bin.imports.failed(job, path, reason);
    }

    /// The source `id` can't be used, as `state` says: nothing of it plays or shows any more.
    fn source_failed(&mut self, id: MediaId, state: SourceState) {
        self.library.forget(id);
        self.drop_pictures(id);
        if let Some(item) = self.media.iter_mut().find(|m| m.id == id) {
            item.state = state;
            item.incomplete = None;
            item.proxy_status.clear();
            item.color = None;
        }
    }

    /// Adds or refreshes the browser's item for a catalog entry, and has its poster made.
    pub(crate) fn catalog_changed(&mut self, id: MediaId) {
        let Some(entry) = self.library.catalog.get(id) else {
            return;
        };
        let item = library::media_item(entry, self.library.profiles());
        match self.media.iter_mut().find(|m| m.id == id) {
            Some(existing) => *existing = item,
            None => self.media.push(item),
        }
        if !self.thumbnails.contains(id) {
            self.request_poster(id);
        }
    }

    /// `changed` sources are read another way or have a new state: the browser, the engine and
    /// the alert follow.
    pub(crate) fn settle_sources(&mut self, changed: &HashSet<MediaId>, cx: &mut Context<Self>) {
        let catalog = &self.library.catalog;
        self.media.sort_by_cached_key(|m| {
            (
                m.day.clone(),
                library::recording_order(catalog.get(m.id), &m.name),
            )
        });
        self.refresh_resolver(Some(changed));
        self.refresh_media_alert();
        self.review_changed_sources(changed, cx);
        let first = self.media.first().map(|m| m.id);
        let moved =
            self.selected_media != first && (self.selected_media.is_none() || !self.is_in_use());
        if moved {
            self.selected_media = first;
        }
        if moved || self.selected_media.is_some_and(|id| changed.contains(&id)) {
            self.reload_source_program(cx);
        }
        cx.notify();
    }

    /// The last job that read the project's sources ended: one it said nothing about (its
    /// thread failed, or the system knows its path by another spelling) can't be used. Without
    /// this it would be "being read" for good.
    fn end_checks(&mut self, batch: &mut Batch) {
        let jobs = self.bin.imports.jobs();
        if jobs.iter().any(|j| j.purpose == Purpose::Sources) {
            return;
        }
        for id in unanswered(&self.media, &batch.changed) {
            let why = failure_reason(Some(fc_catalog::FailureKind::Internal));
            self.source_failed(id, SourceState::Unreadable(why.to_string()));
            batch.changed.insert(id);
        }
    }

    /// Takes sources that left the project out of the browser.
    fn leave_browser(&mut self, gone: &[MediaId], cx: &mut Context<Self>) {
        self.media.retain(|m| !gone.contains(&m.id));
        self.bin.also.retain(|id| !gone.contains(id));
        if self.selected_media.is_some_and(|id| gone.contains(&id)) {
            // The next selected clip takes its place, else the browser's first one.
            let also = &mut self.bin.also;
            self.selected_media = (!also.is_empty()).then(|| also.remove(0));
            self.source_transport.pause();
            self.source_time = Time::ZERO;
            if self.selected_media.is_none() {
                self.bin.chosen = false;
                self.selected_media = self.media.first().map(|m| m.id);
            }
            self.reload_source_program(cx);
            self.source_transport.seek(Time::ZERO);
        }
    }

    /// Whether the user chose the clip in the source viewer, or marked or played it.
    fn is_in_use(&self) -> bool {
        self.bin.chosen
            || self
                .selected_media
                .is_some_and(|id| self.marks.contains_key(&id))
            || self.live_time(ViewerMode::Source) != Time::ZERO
    }

    /// The alert about sources with a problem, or none.
    pub(crate) fn refresh_media_alert(&mut self) {
        let names: Vec<&str> = self
            .media
            .iter()
            .filter(|m| m.state.is_offline())
            .map(|m| m.name.as_str())
            .collect();
        match missing_text(&names) {
            Some(text) => self.alerts.set(AlertKind::MissingMedia, text),
            None => self.alerts.clear(AlertKind::MissingMedia),
        };
    }

    // ----- The project's sources ------------------------------------------------------------

    /// Browser items for a project just read from disk. `present` says which files are there,
    /// in [`fc_timeline::Project::media`]'s order.
    pub(crate) fn items_of(project: &fc_timeline::Project, present: &[bool]) -> Vec<MediaItem> {
        project
            .media()
            .iter()
            .enumerate()
            .map(|(i, m)| MediaItem {
                duration: m.duration,
                state: if present.get(i).copied().unwrap_or(false) {
                    SourceState::Checking
                } else {
                    SourceState::Missing
                },
                ..MediaItem::new(m.id(), &m.path)
            })
            .collect()
    }

    /// Reads the sources that are being checked, looking at their content again: a file that
    /// was replaced while the project was closed is noticed and not used.
    pub(crate) fn read_checked_sources(&mut self) {
        // Only files: a media path that names a folder must not import the whole folder
        // (`read_project` looked).
        let files: Vec<PathBuf> = self
            .media
            .iter()
            .filter(|m| m.state == SourceState::Checking)
            .map(|m| m.path.clone())
            .collect();
        if let Some(job) = self.library.read_sources(files) {
            self.bin
                .imports
                .started(job, Purpose::Sources, String::new());
            self.library_rev += 1;
        }
    }

    /// Reads `ids` again at the paths the project has for them. One without a place in the
    /// browser (its removal was undone) gets it back.
    pub(crate) fn read_again(&mut self, ids: &[MediaId], cx: &mut Context<Self>) {
        let mut files = Vec::new();
        let changed: HashSet<MediaId> = ids.iter().copied().collect();
        for id in ids {
            let Some(m) = self.project.media_ref(*id) else {
                continue;
            };
            let (path, duration) = (m.path.clone(), m.duration);
            files.push(path.clone());
            match self.media.iter_mut().find(|m| m.id == *id) {
                Some(item) => {
                    item.name = crate::project_file::name_of(&path);
                    item.path = path;
                    item.state = SourceState::Checking;
                    item.incomplete = None;
                    item.proxy_status.clear();
                }
                None => self.media.push(MediaItem {
                    duration,
                    state: SourceState::Checking,
                    ..MediaItem::new(*id, path)
                }),
            }
        }
        if let Some(job) = self.library.read_sources(files) {
            self.bin
                .imports
                .started(job, Purpose::Sources, String::new());
        }
        self.settle_sources(&changed, cx);
    }

    /// The project's references to the sources `ids` changed (a new input profile, a removal,
    /// an undo or a redo of one or of a relink): what is read from them follows.
    pub(crate) fn sources_changed(&mut self, ids: &[MediaId], cx: &mut Context<Self>) {
        let done = self.library.reconcile(&mut self.project, ids);
        if done == Reconciled::default() {
            return;
        }
        for id in &done.changed {
            self.drop_pictures(*id);
            self.catalog_changed(*id);
        }
        for id in done.reread.iter().chain(&done.gone) {
            self.drop_pictures(*id);
        }
        if !done.gone.is_empty() {
            self.leave_browser(&done.gone, cx);
        }
        if done.reread.is_empty() {
            let mut touched = done.changed;
            touched.extend(done.gone);
            self.settle_sources(&touched, cx);
        } else {
            self.read_again(&done.reread, cx);
        }
        self.project_changed(cx);
    }

    /// Whether the project has nothing in it yet: no media and no clips.
    pub fn is_blank(&self) -> bool {
        self.media.is_empty() && self.project.sequences().iter().all(crate::append::is_empty)
    }
}

/// Sources still being read, except those `answered` by the reports at hand (their items are
/// brought up to date after them).
fn unanswered(media: &[MediaItem], answered: &HashSet<MediaId>) -> Vec<MediaId> {
    media
        .iter()
        .filter(|m| m.state == SourceState::Checking && !answered.contains(&m.id))
        .map(|m| m.id)
        .collect()
}

/// What one batch of reports did.
#[derive(Default)]
struct Batch {
    /// Sources to refresh everywhere.
    changed: HashSet<MediaId>,
    /// The project changed in a way worth saving.
    edited: bool,
    footage: Option<Footage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_nothing_was_said_about_are_not_read_for_good() {
        let item = |id, state| MediaItem {
            state,
            ..MediaItem::new(MediaId(id), "a.mov")
        };
        let media = [
            item(1, SourceState::Ready),
            item(2, SourceState::Checking),
            item(3, SourceState::Missing),
            item(4, SourceState::Checking),
        ];
        // 4 was read in this batch; its item isn't refreshed yet.
        let left = unanswered(&media, &HashSet::from([MediaId(4)]));
        assert_eq!(left, [MediaId(2)]);
    }

    #[test]
    fn clicks_with_modifiers_select_ranges_and_toggle() {
        let ids: Vec<MediaId> = (1..=5).map(MediaId).collect();
        let id = |n: u64| MediaId(n);
        // Shift: everything between the clip in the viewer and the click.
        let (p, also) = click(&ids, Some(id(2)), &[], id(4), true);
        assert_eq!((p, also), (Some(id(2)), vec![id(3), id(4)]));
        let (_, also) = click(&ids, Some(id(4)), &[id(5)], id(2), true);
        assert_eq!(also, vec![id(2), id(3)], "a new range replaces the old one");
        // Ctrl: adds, removes, and hands the viewer on when its own clip goes.
        let (p, also) = click(&ids, Some(id(1)), &[], id(3), false);
        assert_eq!((p, &also), (Some(id(1)), &vec![id(3)]));
        let (_, none) = click(&ids, p, &also, id(3), false);
        assert!(none.is_empty());
        let (p, also) = click(&ids, Some(id(1)), &[id(3), id(5)], id(1), false);
        assert_eq!((p, also), (Some(id(3)), vec![id(5)]));
        let (p, also) = click(&ids, Some(id(1)), &[], id(1), false);
        assert_eq!((p, also), (Some(id(1)), vec![]), "one clip stays selected");
        assert_eq!(click(&ids, None, &[], id(2), true), (Some(id(2)), vec![]));
    }

    #[test]
    fn the_alert_names_what_is_missing() {
        assert_eq!(missing_text(&[]), None);
        assert!(missing_text(&["Coast"]).unwrap().starts_with("Coast is"));
        assert!(
            missing_text(&["A", "B"])
                .unwrap()
                .starts_with("A and B are")
        );
        assert!(
            missing_text(&["A", "B", "C", "D"])
                .unwrap()
                .starts_with("A, B and 2 more")
        );
    }
}
