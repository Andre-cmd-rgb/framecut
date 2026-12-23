//! Relinking: pointing the project's sources at files that moved, were renamed or replaced.
//!
//! The review (`ui/relink_dialog.rs`) lists each source with a problem and the files that may
//! be it. Framecut looks for them where they are likely to be: in the old folder, and where the
//! same folders are found again next to the project or next to a source that was found. The user
//! can search any folder or pick a file. An identical file is preselected; any other says how it
//! differs and is used only when the user chooses it. Everything that reads files runs off the
//! UI thread.
//!
//! Relinking keeps each source's [`MediaId`], so nothing on the timeline changes; it is one undo
//! step however many sources it is for. A file that lacks a picture, sound or length the
//! timeline uses is refused with the reason.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fc_catalog::{
    CatalogError, ImportedClip, Importer, LostSource, MatchQuality, RelinkCandidate, SavedSource,
    SourceCheck, StreamSignature,
};
use fc_core::{MediaId, Rational, Time};
use fc_timeline::{MediaRef, Project, TrackKind};
use gpui::{Context, PathPromptOptions, Window};

use crate::imports::display_name;
use crate::library;
use crate::media::{MediaItem, SourceState, differences_text};
use crate::media_bin::MediaDialog;
use crate::names::short_folder;
use crate::notice::Notice;
use crate::timecode::short_duration;
use crate::workspace::Workspace;

/// How far past its end a clip may already reach into a source before a shorter file is
/// refused: files measured by an older build may be a frame longer than they are now.
fn length_slack() -> Time {
    Time::from_seconds(Rational::new(1, 10))
}

/// Folder names kept from an old path when looking for the same folders elsewhere.
const MAX_KEPT_FOLDERS: usize = 5;

/// What the timeline uses of a source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceNeeds {
    pub video: bool,
    pub audio: bool,
    /// The last source time a clip shows or plays.
    pub until: Time,
}

/// What every sequence uses of the project's sources. Sound counts only where the source is
/// known to have some (a silent clip may lie on an audio track).
pub fn source_needs(project: &Project) -> HashMap<MediaId, SourceNeeds> {
    let mut needs: HashMap<MediaId, SourceNeeds> = HashMap::new();
    for seq in project.sequences() {
        for track in seq.tracks() {
            for clip in track.clips().iter().filter(|c| !c.is_generator()) {
                let n = needs.entry(clip.media).or_insert(SourceNeeds {
                    video: false,
                    audio: false,
                    until: Time::ZERO,
                });
                match track.kind() {
                    TrackKind::Video => n.video = true,
                    TrackKind::Audio => n.audio = true,
                }
                n.until = n.until.max(clip.source_out());
            }
        }
    }
    for m in project.media() {
        if let Some(n) = needs.get_mut(&m.id()).filter(|n| n.audio) {
            n.audio = SavedSource::from_metadata(&m.metadata)
                .identity
                .is_some_and(|i| {
                    i.streams
                        .iter()
                        .any(|s| matches!(s, StreamSignature::Audio { .. }))
                });
        }
    }
    needs
}

/// What the timeline uses of any of `sources`, which are one file; `None` if there are none.
pub fn needs_of(project: &Project, sources: &[MediaId]) -> Option<SourceNeeds> {
    if sources.is_empty() {
        return None;
    }
    let needs = source_needs(project);
    let used = sources.iter().filter_map(|id| needs.get(id));
    Some(used.fold(SourceNeeds::default(), |a, b| SourceNeeds {
        video: a.video || b.video,
        audio: a.audio || b.audio,
        until: a.until.max(b.until),
    }))
}

/// Why `clip` can't stand in for a source the timeline uses as `needs` says.
fn misfit(clip: &ImportedClip, needs: &SourceNeeds) -> Option<String> {
    if needs.video && clip.original.video().is_none() {
        return Some("It has no picture, and the timeline shows this clip's.".to_string());
    }
    if needs.audio && clip.original.description.audio().is_none() {
        return Some("It has no sound, and the timeline plays this clip's.".to_string());
    }
    let length = clip.original.duration()?;
    (needs.until > length + length_slack()).then(|| {
        let [needed, there] = [needs.until, length].map(short_duration);
        if needed == there {
            let missing = (needs.until - length).as_secs_f64();
            return format!(
                "It is too short: the timeline uses {missing:.1} s more of this clip than it has."
            );
        }
        format!(
            "It is too short: the timeline uses this clip up to {needed}, and the file ends at \
             {there}."
        )
    })
}

/// A file that may be the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkOption {
    pub path: PathBuf,
    /// Its content is the source's.
    pub identical: bool,
    /// It also has what the source lacks, a copy that stopped halfway.
    pub longer: bool,
    /// How it compares, in plain words.
    pub note: String,
}

impl RelinkOption {
    fn of(c: &RelinkCandidate) -> RelinkOption {
        let note = match c.quality {
            MatchQuality::Exact => "The same file".to_string(),
            MatchQuality::Renamed => "The same file, renamed".to_string(),
            MatchQuality::Longer => LONGER.to_string(),
            MatchQuality::Alike => ALIKE.to_string(),
            MatchQuality::NameOnly => UNCONFIRMED.to_string(),
            MatchQuality::Different => {
                format!("Another file: {}", differences_text(&c.differences))
            }
        };
        RelinkOption {
            path: c.path.clone(),
            identical: c.is_identical() || c.quality == MatchQuality::Longer,
            longer: c.quality == MatchQuality::Longer,
            note,
        }
    }
}

const UNCONFIRMED: &str =
    "Same name. The project can't tell whether it is the same file: check it.";
const LONGER: &str = "The same file, and more of it than before";
const ALIKE: &str = "Another name, but as long and with the same start and end: listen to it.";

/// One source with a problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkRow {
    pub media: MediaId,
    /// Its file name.
    pub name: String,
    /// Where it was.
    pub was: PathBuf,
    /// What is wrong, and where it was in short.
    pub problem: String,
    lost: LostSource,
    /// Files that may be it, identical ones first.
    pub options: Vec<RelinkOption>,
    pub chosen: Option<usize>,
    /// Why the file last chosen can't be used.
    pub error: Option<String>,
    /// Its file is in use as it is, so that same file is no answer.
    in_use: bool,
    /// Its file ends before it should: another copy of just as much is no answer either.
    pub incomplete: bool,
}

impl RelinkRow {
    pub fn new(media: &MediaRef, state: &SourceState) -> RelinkRow {
        let saved = SavedSource::from_metadata(&media.metadata);
        let folder = media
            .path
            .parent()
            .map_or_else(String::new, |p| short_folder(p, 4));
        let (problem, options) = match state {
            SourceState::Missing => (format!("Missing from {folder}"), Vec::new()),
            SourceState::Unreadable(why) => (why.clone(), Vec::new()),
            SourceState::Changed(d) => (
                format!("Another file has taken its place in {folder}"),
                vec![RelinkOption {
                    path: media.path.clone(),
                    identical: false,
                    longer: false,
                    note: format!("The file there now: {}", differences_text(d)),
                }],
            ),
            SourceState::Ready | SourceState::Checking => (format!("Now in {folder}"), Vec::new()),
        };
        RelinkRow {
            media: media.id(),
            name: display_name(&media.path),
            was: media.path.clone(),
            problem,
            lost: saved.lost(media.id(), &media.path),
            options,
            chosen: None,
            error: None,
            in_use: *state == SourceState::Ready,
            incomplete: false,
        }
    }

    /// The row of `media` as the browser has it.
    fn of(media: &MediaRef, item: &MediaItem) -> RelinkRow {
        let mut row = RelinkRow::new(media, &item.state);
        if item.incomplete.is_some() {
            row.incomplete = true;
            row.problem = item.problem().unwrap_or(row.problem);
        }
        row
    }

    /// What to say while there is no file to offer. A file that is fine needs none.
    pub fn none_found(&self) -> Option<&'static str> {
        match (self.incomplete, self.in_use) {
            (true, _) => Some("No whole copy found yet. Search the folder or disk it may be on."),
            (false, false) => Some("Not found yet. Search the folder or disk it may be on."),
            (false, true) => None,
        }
    }

    /// Whether `option` would change nothing about what is wrong.
    fn is_pointless(&self, option: &RelinkOption) -> bool {
        let same = option.identical && !option.longer;
        same && (self.incomplete || self.in_use && option.path == self.was)
    }

    /// Adds `option` unless its file is listed already (identical files go first). Returns
    /// where it is. One that is listed as another file and turned out to be the source moves up.
    fn offer(&mut self, option: RelinkOption) -> usize {
        if let Some(i) = self.options.iter().position(|o| o.path == option.path) {
            if self.options[i].identical || !option.identical {
                return i;
            }
            self.options.remove(i);
            let was_chosen = self.chosen == Some(i);
            self.chosen = self.chosen.filter(|_| !was_chosen);
            if let Some(c) = self.chosen.as_mut().filter(|c| **c > i) {
                *c -= 1;
            }
            let at = self.offer(option);
            if was_chosen {
                self.chosen = Some(at);
            }
            return at;
        }
        let at = if option.identical {
            self.options.iter().take_while(|o| o.identical).count()
        } else {
            self.options.len()
        };
        self.options.insert(at, option);
        if let Some(c) = self.chosen.as_mut().filter(|c| **c >= at) {
            *c += 1;
        }
        at
    }

    fn has_identical(&self) -> bool {
        self.options.iter().any(|o| o.identical)
    }

    /// Preselects the best identical file, if the user chose none.
    fn preselect(&mut self) {
        if self.chosen.is_none() {
            self.chosen = self.options.iter().position(|o| o.identical);
        }
    }
}

/// The relink review. Closing it stops its search.
#[derive(Debug)]
pub struct RelinkReview {
    pub rows: Vec<RelinkRow>,
    /// A search is running; setting the flag stops it.
    searching: Option<Arc<AtomicBool>>,
    /// The chosen files are being read.
    pub applying: bool,
    /// What the last search came to.
    pub message: Option<String>,
}

impl RelinkReview {
    pub fn new(rows: Vec<RelinkRow>) -> RelinkReview {
        RelinkReview {
            rows,
            searching: None,
            applying: false,
            message: None,
        }
    }

    pub fn is_searching(&self) -> bool {
        self.searching.is_some()
    }

    fn row(&mut self, media: MediaId) -> Option<&mut RelinkRow> {
        self.rows.iter_mut().find(|r| r.media == media)
    }

    /// The sources in `changed` have a new state. A row whose file can be used again (its disk
    /// was connected) goes; another says what is wrong with its file now. Returns whether to
    /// look for files again, as one of them may have been put in place.
    fn sources_changed(
        &mut self,
        changed: &HashSet<MediaId>,
        media: &[MediaItem],
        project: &Project,
    ) -> bool {
        let before = self.rows.len();
        let mut again = false;
        self.rows.retain_mut(|row| {
            if !changed.contains(&row.media) {
                return true;
            }
            let item = media.iter().find(|m| m.id == row.media);
            let Some((item, source)) = item.zip(project.media_ref(row.media)) else {
                return false;
            };
            if item.state == SourceState::Checking {
                return true;
            }
            let now = RelinkRow::of(source, item);
            if now.in_use && !now.incomplete && !row.in_use {
                return false;
            }
            row.problem = now.problem;
            (row.in_use, row.incomplete) = (now.in_use, now.incomplete);
            for option in now.options {
                row.offer(option);
            }
            again |= (!row.in_use || row.incomplete) && !row.has_identical();
            true
        });
        if self.rows.is_empty() && before > 0 {
            self.stop_search();
            self.message = Some(match before {
                1 => "The file is back and in use again.".to_string(),
                _ => "The files are back and in use again.".to_string(),
            });
        }
        again
    }

    /// Sources no identical file was found for yet.
    fn unsolved(&self) -> Vec<LostSource> {
        self.rows
            .iter()
            .filter(|r| !r.has_identical())
            .map(|r| r.lost.clone())
            .collect()
    }

    /// Chooses option `index` for `media`; again, chooses none.
    pub fn choose(&mut self, media: MediaId, index: usize) {
        if let Some(row) = self.row(media).filter(|r| index < r.options.len()) {
            row.chosen = (row.chosen != Some(index)).then_some(index);
            row.error = None;
        }
    }

    /// The sources and the files chosen for them.
    pub fn chosen(&self) -> Vec<(MediaId, RelinkOption)> {
        self.rows
            .iter()
            .filter_map(|r| Some((r.media, r.options.get(r.chosen?)?.clone())))
            .collect()
    }

    fn stop_search(&mut self) {
        if let Some(cancel) = self.searching.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl Drop for RelinkReview {
    fn drop(&mut self) {
        self.stop_search();
    }
}

/// Where a file that was at `old` may be if its folders moved as a whole: its last few folder
/// names below each of `bases`, longest first.
pub fn moved_paths(old: &Path, bases: &[PathBuf]) -> Vec<PathBuf> {
    let names: Vec<_> = old
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n),
            _ => None,
        })
        .collect();
    let mut out: Vec<PathBuf> = Vec::new();
    for base in bases {
        for keep in (1..=names.len().min(MAX_KEPT_FOLDERS + 1)).rev() {
            let mut path = base.clone();
            path.extend(&names[names.len() - keep..]);
            if path != old && !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The folders to look for moved files below: those above `found`, nearest first, and the
/// project's.
fn bases(found: &[PathBuf], project: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let above = |p: &Path| -> Vec<PathBuf> {
        p.ancestors()
            .skip(1)
            .take(MAX_KEPT_FOLDERS)
            .map(Path::to_path_buf)
            .collect()
    };
    for p in found.iter().map(PathBuf::as_path).chain(project) {
        for b in above(p) {
            if !out.contains(&b) {
                out.push(b);
            }
        }
    }
    out
}

/// How the file at `path` compares with `lost`. An error says why it can't be used.
fn look_at(
    importer: &Importer,
    lost: &LostSource,
    path: &Path,
) -> Result<Option<RelinkOption>, String> {
    let option = |identical, note: String| {
        Ok(Some(RelinkOption {
            path: path.to_path_buf(),
            identical,
            longer: false,
            note,
        }))
    };
    let Some(identity) = &lost.identity else {
        return match path.is_file() {
            true => option(false, UNCONFIRMED.to_string()),
            false => Ok(None),
        };
    };
    match importer.check_source(path, identity) {
        SourceCheck::Same(_) if path.file_name() == lost.path.file_name() => {
            option(true, "The same file".to_string())
        }
        SourceCheck::Same(_) if identity.is_distinctive() => {
            option(true, "The same file, renamed".to_string())
        }
        SourceCheck::Same(_) => option(false, ALIKE.to_string()),
        SourceCheck::Unverified(_) => option(false, UNCONFIRMED.to_string()),
        SourceCheck::Changed {
            probe_error: Some(e),
            ..
        } => {
            log::warn!("{} can't be used: {e}", path.display());
            Err("Framecut can't read that file.".to_string())
        }
        SourceCheck::Changed { .. } if identity.is_start_of(path).unwrap_or(false) => {
            Ok(Some(RelinkOption {
                path: path.to_path_buf(),
                identical: true,
                longer: true,
                note: LONGER.to_string(),
            }))
        }
        SourceCheck::Changed { differences, .. } => option(
            false,
            format!("Another file: {}", differences_text(&differences)),
        ),
        SourceCheck::Missing => Ok(None),
        SourceCheck::Unreadable(e) => Err(format!("It can't be opened: {e}")),
    }
}

/// Looks for `lost` where they may have moved together with the files in `near`, then in their
/// old folders. Reads files: runs off the UI thread.
pub(crate) fn search_likely(
    importer: &Importer,
    lost: &[LostSource],
    near: &[PathBuf],
    project: Option<&Path>,
    cancelled: &AtomicBool,
) -> Vec<(MediaId, RelinkOption)> {
    let bases = bases(near, project);
    let mut found = Vec::new();
    let mut unsolved: Vec<LostSource> = Vec::new();
    for l in lost {
        if cancelled.load(Ordering::Acquire) {
            return Vec::new();
        }
        // Copied again where it was, after a copy that stopped halfway.
        if let Ok(Some(option)) = look_at(importer, l, &l.path)
            && option.longer
        {
            found.push((l.media, option));
            continue;
        }
        let mut same = false;
        for path in moved_paths(&l.path, &bases) {
            if cancelled.load(Ordering::Acquire) {
                return Vec::new();
            }
            if !path.is_file() {
                continue;
            }
            if let Ok(Some(option)) = look_at(importer, l, &path) {
                same |= option.identical;
                found.push((l.media, option));
                if same {
                    break;
                }
            }
        }
        if !same {
            unsolved.push(l.clone());
        }
    }
    // Renamed in place, or moved into a folder below. Files next to a source that was found
    // are looked at too: a card copied into one folder.
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in unsolved.iter().map(|l| &l.path).chain(near) {
        if let Some(dir) = path.parent()
            && !roots.iter().any(|r| r == dir)
            && dir.is_dir()
        {
            roots.push(dir.to_path_buf());
        }
    }
    if !unsolved.is_empty() && !roots.is_empty() {
        match importer.find_relink_candidates(&unsolved, &roots, cancelled) {
            Ok(proposals) => found.extend(proposals.iter().flat_map(|p| {
                p.candidates
                    .iter()
                    .map(|c| (p.media, RelinkOption::of(c)))
                    .collect::<Vec<_>>()
            })),
            Err(CatalogError::Cancelled) => return Vec::new(),
            Err(e) => log::warn!("cannot look for missing media: {e}"),
        }
    }
    found
}

/// `media` pointed at `clip`, whose identity the user accepted: keeps the ID and the choices
/// made for it.
pub fn relinked(media: &MediaRef, clip: &ImportedClip) -> MediaRef {
    let mut m = media.clone();
    let saved = SavedSource {
        overrides: SavedSource::from_metadata(&m.metadata).overrides,
        identity: clip.original.identity().cloned(),
    };
    if let Some(all) = m.metadata.as_object_mut() {
        // The old identity must not stay when the new file has none.
        all.remove(SavedSource::METADATA_KEY);
    }
    saved.write_metadata(&mut m.metadata);
    m.path = clip.path().to_path_buf();
    m.duration = clip.original.duration();
    m.proxy = None;
    m
}

impl Workspace {
    /// Opens the review for every missing, unreadable or changed source; without any, for the
    /// clips selected in the media browser (to use another file for them).
    pub fn relink_media(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let offline: Vec<MediaId> = self
            .media
            .iter()
            .filter(|m| m.state.is_offline())
            .map(|m| m.id)
            .collect();
        let media = if offline.is_empty() {
            self.chosen_media()
        } else {
            offline
        };
        self.review_relink(media, window, cx);
    }

    /// The action of notices and alerts about missing media.
    pub fn relink_missing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.relink_media(window, cx);
    }

    /// Opens the review for the clips selected in the media browser.
    pub fn relink_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let media = self.chosen_media();
        self.review_relink(media, window, cx);
    }

    fn review_relink(&mut self, media: Vec<MediaId>, window: &mut Window, cx: &mut Context<Self>) {
        let rows: Vec<RelinkRow> = media
            .iter()
            .filter_map(|id| Some((self.project.media_ref(*id)?, self.media_item(*id)?)))
            .map(|(m, item)| RelinkRow::of(m, item))
            .collect();
        if rows.is_empty() {
            self.show_message("Select a clip in the media browser first", true, cx);
            return;
        }
        let any_broken = media.iter().any(|id| {
            self.media_item(*id)
                .is_some_and(|m| m.state.is_offline() || m.incomplete.is_some())
        });
        self.open_media_dialog(MediaDialog::Relink(RelinkReview::new(rows)), window, cx);
        if any_broken {
            self.search_near_sources(cx);
        }
    }

    /// The review follows the sources in `changed`, which have a new state.
    pub(crate) fn review_changed_sources(
        &mut self,
        changed: &HashSet<MediaId>,
        cx: &mut Context<Self>,
    ) {
        let Some(MediaDialog::Relink(review)) = &mut self.bin.dialog else {
            return;
        };
        let again = review.sources_changed(changed, &self.media, &self.project);
        // A search that is running looks at the files as they are now, or was asked for.
        if again && !review.is_searching() {
            self.search_near_sources(cx);
        }
    }

    /// Looks where missing sources are likely to be, starting next to those that are there.
    fn search_near_sources(&mut self, cx: &mut Context<Self>) {
        let mut near: Vec<PathBuf> = self.bin.found.values().cloned().collect();
        // One file of each folder with sources that are there says where the others may be.
        let mut dirs: HashSet<PathBuf> = HashSet::new();
        for m in self.media.iter().filter(|m| m.state == SourceState::Ready) {
            if let Some(dir) = m.path.parent()
                && dirs.len() < 16
                && dirs.insert(dir.to_path_buf())
            {
                near.push(m.path.clone());
            }
        }
        self.search_likely_places(near, cx);
    }

    fn review(&mut self) -> Option<&mut RelinkReview> {
        match &mut self.bin.dialog {
            Some(MediaDialog::Relink(r)) => Some(r),
            _ => None,
        }
    }

    /// Looks where missing sources are likely to be, off the UI thread. `near`: files that were
    /// found.
    fn search_likely_places(&mut self, near: Vec<PathBuf>, cx: &mut Context<Self>) {
        let project = self.file.path().map(Path::to_path_buf);
        self.search_with(cx, move |importer, lost, cancel| {
            let found = search_likely(importer, lost, &near, project.as_deref(), cancel);
            Ok((found, None))
        });
    }

    /// Asks for a folder and looks for the missing sources in it and below.
    pub fn search_relink_folder(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Search".into()),
        });
        cx.spawn(async move |this, cx| {
            let chosen = chosen.await;
            let _ = this.update(cx, |this, cx| {
                let paths = this.picked(chosen, cx).unwrap_or_default();
                if let Some(dir) = paths.into_iter().next() {
                    let name = display_name(&dir);
                    this.search_with(cx, move |importer, lost, cancel| {
                        let proposals = importer.find_relink_candidates(lost, &[dir], cancel)?;
                        let found = proposals.iter().flat_map(|p| {
                            p.candidates
                                .iter()
                                .map(|c| (p.media, RelinkOption::of(c)))
                                .collect::<Vec<_>>()
                        });
                        Ok((found.collect(), Some(name)))
                    });
                }
            });
        })
        .detach();
    }

    /// Runs one search over the sources without an identical file, in place of the one before.
    fn search_with(
        &mut self,
        cx: &mut Context<Self>,
        search: impl FnOnce(&Importer, &[LostSource], &AtomicBool) -> SearchResult + Send + 'static,
    ) {
        let importer = self.library.importer().clone();
        // The files that were chosen are being read; a search would take the place of that.
        let Some(review) = self.review().filter(|r| !r.applying) else {
            return;
        };
        review.stop_search();
        let lost = review.unsolved();
        if lost.is_empty() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        review.searching = Some(Arc::clone(&cancel));
        review.message = None;
        let flag = Arc::clone(&cancel);
        let searching = cx
            .background_executor()
            .spawn(async move { search(&importer, &lost, &flag) });
        self.bin.dialog_task = Some(cx.spawn(async move |this, cx| {
            let result = searching.await;
            let _ = this.update(cx, |this, cx| {
                let Some(review) = this.review() else {
                    return;
                };
                if !review
                    .searching
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(s, &cancel))
                {
                    return;
                }
                review.searching = None;
                match result {
                    Ok((found, place)) => review.search_ended(found, place.as_deref()),
                    Err(CatalogError::Cancelled) => {}
                    Err(e) => {
                        log::warn!("cannot search for missing media: {e}");
                        review.message = Some(format!("The search failed: {e}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn stop_relink_search(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = self.review() {
            review.stop_search();
            cx.notify();
        }
    }

    /// Asks for the file to use for `media`, whatever it is; the review says how it compares.
    pub fn choose_relink_file(&mut self, media: MediaId, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use file".into()),
        });
        cx.spawn(async move |this, cx| {
            let chosen = chosen.await;
            let Ok(Some(paths)) = this.update(cx, |this, cx| this.picked(chosen, cx)) else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let Ok(Some((importer, lost))) = this.update(cx, |this, _| {
                let importer = this.library.importer().clone();
                Some((importer, this.review()?.row(media)?.lost.clone()))
            }) else {
                return;
            };
            let target = path.clone();
            let looked = cx
                .background_executor()
                .spawn(async move { look_at(&importer, &lost, &target) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(row) = this.review().and_then(|r| r.row(media)) else {
                    return;
                };
                match looked {
                    Ok(Some(option)) => {
                        let at = row.offer(option);
                        row.chosen = Some(at);
                        row.error = None;
                        // The others may have moved with it.
                        this.search_likely_places(vec![path], cx);
                    }
                    Ok(None) => row.error = Some("That file is not there any more.".to_string()),
                    Err(e) => row.error = Some(format!("{}: {e}", display_name(&path))),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn choose_relink_option(&mut self, media: MediaId, index: usize, cx: &mut Context<Self>) {
        if let Some(review) = self.review() {
            review.choose(media, index);
            cx.notify();
        }
    }

    /// Reads the chosen files and points their sources at them, as one undo step. Files that
    /// don't fit what the timeline uses stay in the review with the reason.
    pub fn apply_relink(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let importer = self.library.importer().clone();
        let mut needs = source_needs(&self.project);
        let file = self.file.id();
        let Some(review) = self.review() else {
            return;
        };
        let chosen = review.chosen();
        if chosen.is_empty() || review.applying {
            return;
        }
        review.stop_search();
        review.applying = true;
        cx.notify();
        let reading = cx.background_executor().spawn(async move {
            chosen
                .into_iter()
                .map(|(id, option)| {
                    let used = needs.remove(&id);
                    let needs = used.filter(|_| !option.identical);
                    let read =
                        match importer.relink_clip(&option.path) {
                            Ok(clip) => match library::unusable(&clip.original, || {
                                // Another photo is a new one.
                                (option.identical || !clip.original.description.photo)
                                    .then(|| used.unwrap_or_default())
                            })
                            .or_else(|| needs.and_then(|n| misfit(&clip, &n)))
                            {
                                Some(why) => Err(why),
                                None => Ok(clip),
                            },
                            Err(e) => {
                                log::warn!("cannot relink to {}: {e}", option.path.display());
                                Err(crate::imports::failure_reason(Some(
                                    fc_catalog::FailureKind::of(&e),
                                ))
                                .to_string())
                            }
                        };
                    (id, read)
                })
                .collect::<Vec<_>>()
        });
        self.bin.dialog_task = Some(cx.spawn_in(window, async move |this, cx| {
            let read = reading.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.file.id() == file {
                    this.finish_relink(read, window, cx);
                }
            });
        }));
    }

    fn finish_relink(
        &mut self,
        read: Vec<(MediaId, Result<ImportedClip, String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut clips: Vec<(MediaId, ImportedClip)> = Vec::new();
        if let Some(review) = self.review() {
            review.applying = false;
            for (id, result) in read {
                match result {
                    Ok(clip) => clips.push((id, clip)),
                    Err(why) => {
                        if let Some(row) = review.row(id) {
                            row.error = Some(why);
                            row.chosen = None;
                        }
                    }
                }
            }
            let done: HashSet<MediaId> = clips.iter().map(|(id, _)| *id).collect();
            review.rows.retain(|r| !done.contains(&r.media));
        }
        let left = self.review().map_or(0, |r| r.rows.len());
        if self.use_files(clips, cx) && left == 0 {
            self.close_media_dialog(window, cx);
        }
        cx.notify();
    }

    /// Points sources at `clips`, files that were just read, as one undo step. Returns whether
    /// it worked.
    fn use_files(&mut self, clips: Vec<(MediaId, ImportedClip)>, cx: &mut Context<Self>) -> bool {
        self.commit_title_draft(cx);
        let refs: Vec<MediaRef> = clips
            .iter()
            .filter_map(|(id, clip)| Some(relinked(self.project.media_ref(*id)?, clip)))
            .collect();
        if refs.is_empty() {
            return false;
        }
        let count = refs.len();
        let name = display_name(&refs[0].path);
        if let Err(e) = self.project.update_media("Relink media", refs) {
            self.show_message(format!("Not relinked: {e}"), true, cx);
            return false;
        }
        let ids: HashSet<MediaId> = clips.iter().map(|(id, _)| *id).collect();
        for (id, clip) in clips {
            self.bin.found.remove(&id);
            let saved = self
                .project
                .media_ref(id)
                .map(|m| SavedSource::from_metadata(&m.metadata))
                .unwrap_or_default();
            self.library.place(id, clip, saved);
            self.drop_pictures(id);
            if let Some(entry) = self.library.catalog.get(id) {
                crate::library::sync_media_ref(&mut self.project, entry);
            }
            self.catalog_changed(id);
            // Its proxy, if one lies beside it, was checked against another file.
            self.library.verify_on_demand(id);
        }
        self.settle_sources(&ids, cx);
        self.project_changed(cx);
        let text = match count {
            1 => format!("Relinked {name}"),
            n => format!("Relinked {n} clips"),
        };
        self.show_notice(Notice::info(text).with_action("Undo", Workspace::undo), cx);
        true
    }

    /// Looks again for sources that were missing: a disk was connected, a file put back.
    pub fn look_again_for_media(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let offline: Vec<MediaId> = self
            .media
            .iter()
            .filter(|m| m.state.is_offline())
            .map(|m| m.id)
            .collect();
        if offline.is_empty() {
            self.show_message("No media is missing", false, cx);
            return;
        }
        self.read_again(&offline, cx);
    }
}

type SearchResult = Result<(Vec<(MediaId, RelinkOption)>, Option<String>), CatalogError>;

impl RelinkReview {
    /// A search ended. `place`: the folder the user asked to search.
    fn search_ended(&mut self, found: Vec<(MediaId, RelinkOption)>, place: Option<&str>) {
        let mut solved: HashSet<MediaId> = HashSet::new();
        let mut similar: HashSet<MediaId> = HashSet::new();
        for (id, option) in found {
            let Some(row) = self.row(id).filter(|r| !r.is_pointless(&option)) else {
                continue;
            };
            if option.identical {
                solved.insert(id);
            } else {
                similar.insert(id);
            }
            row.offer(option);
            row.preselect();
        }
        similar.retain(|id| !solved.contains(id));
        let files = |n: usize| match n {
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        };
        self.message = match (place, solved.len(), similar.len()) {
            (Some(p), 0, 0) => Some(format!("Nothing found in {p}.")),
            (Some(p), 0, n) => Some(format!(
                "Found {} in {p} that may not be the same.",
                files(n)
            )),
            (Some(p), n, _) => Some(format!("Found {} in {p}.", files(n))),
            (None, _, _) => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{SampleClip, TempDir, importer, write_clip, write_music};
    use fc_core::FrameRate;
    use fc_timeline::{Edit, NewClip};

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// A project that knows the clip at `path` as Framecut saves it.
    fn project_with(path: &Path) -> (Project, MediaId) {
        let clip = importer().import_clip(path, None).unwrap();
        let mut project = Project::new();
        let id = project.add_media(clip.path());
        let known = relinked(project.media_ref(id).unwrap(), &clip);
        *project.media_mut(id).unwrap() = known;
        (project, id)
    }

    fn clip(frames: i64, rgb: [f32; 3]) -> SampleClip {
        SampleClip {
            frames,
            rgb,
            ..SampleClip::default()
        }
    }

    #[test]
    fn moved_folders_are_looked_for_below_their_new_parents() {
        let old = p("/old/Trip/Card 1/A001.mov");
        let bases = bases(
            &[p("/new/Trip/Card 2/B.mov")],
            Some(&p("/films/Trip.framecut")),
        );
        assert_eq!(bases[0], p("/new/Trip/Card 2"));
        assert!(bases.contains(&p("/films")));
        let tried = moved_paths(&old, &bases);
        assert!(tried.contains(&p("/new/Trip/Card 1/A001.mov")));
        assert!(tried.contains(&p("/films/A001.mov")));
        assert!(
            !moved_paths(&old, &[p("/old/Trip")]).contains(&old),
            "not where it is missing"
        );
    }

    #[test]
    fn an_identical_file_is_preselected_and_others_are_explained() {
        let dir = TempDir::new("relink-search");
        let old = dir.path().join("old/Card 1/Coast.mov");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        write_clip(&old, &clip(4, [0.2, 0.4, 0.6]));
        let (project, id) = project_with(&old);
        let row = RelinkRow::new(project.media_ref(id).unwrap(), &SourceState::Missing);
        assert!(row.problem.starts_with("Missing from"));

        // The card moved as a whole; next to it another clip has the same name.
        let new = dir.path().join("new/Card 1/Coast.mov");
        let other = dir.path().join("new/Coast.mov");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::rename(&old, &new).unwrap();
        write_clip(&other, &clip(9, [0.9, 0.1, 0.1]));
        let project_file = dir.path().join("new/Trip.framecut");
        let run = |near: &[PathBuf]| {
            search_likely(
                &importer(),
                std::slice::from_ref(&row.lost),
                near,
                Some(&project_file),
                &AtomicBool::new(false),
            )
        };
        let found = run(&[]);
        let mut review = RelinkReview::new(vec![row.clone()]);
        review.search_ended(found, None);
        assert_eq!(review.chosen()[0].1.path, new);
        assert_eq!(review.chosen()[0].1.note, "The same file");
        assert!(review.unsolved().is_empty());

        // Without it, the other one is offered with what differs, and not chosen.
        std::fs::remove_file(&new).unwrap();
        let mut review = RelinkReview::new(vec![row.clone()]);
        review.search_ended(run(&[]), Some("new"));
        assert!(review.chosen().is_empty());
        let option = &review.rows[0].options[0];
        assert_eq!(option.path, other);
        assert!(option.note.starts_with("Another file: "), "{}", option.note);
        assert!(review.message.as_ref().unwrap().contains("may not be"));
        review.choose(id, 0);
        assert_eq!(review.chosen().len(), 1, "the user may still choose it");
        review.choose(id, 0);
        assert!(review.chosen().is_empty());
    }

    /// A copy that stopped halfway, copied again where it was: the whole file is found and
    /// chosen, whether Framecut still uses the half (`Ready`) or has noticed that the file is
    /// another one.
    #[test]
    fn a_file_copied_again_in_place_is_taken_for_the_half_it_was() {
        let dir = TempDir::new("relink-whole");
        let path = dir.path().join("Card/Coast.mov");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_clip(&path, &clip(48, [0.2, 0.4, 0.6]));
        let whole = std::fs::read(&path).unwrap();
        std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        let (project, id) = project_with(&path);
        let media = project.media_ref(id).unwrap();
        let half = importer().relink_clip(&path).unwrap().original;
        let mut item = MediaItem::new(id, &path);
        item.incomplete = crate::library::incomplete(&half);
        assert!(item.incomplete.is_some());

        let search = |row: &RelinkRow| {
            let lost = std::slice::from_ref(&row.lost);
            let found = search_likely(&importer(), lost, &[], None, &AtomicBool::new(false));
            let mut review = RelinkReview::new(vec![row.clone()]);
            review.search_ended(found, None);
            review
        };
        let row = RelinkRow::of(media, &item);
        assert!(row.problem.contains("is incomplete"), "{}", row.problem);
        // Not itself, nor another copy of only that much.
        std::fs::copy(&path, dir.path().join("Card/Copy.mov")).unwrap();
        assert_eq!(search(&row).rows[0].options, []);

        // Something else is no answer to choose without asking.
        write_clip(&path, &clip(72, [0.9, 0.1, 0.1]));
        assert_eq!(search(&row).chosen(), []);

        std::fs::write(&path, &whole).unwrap();
        item.incomplete = None;
        item.state = SourceState::Changed(Vec::new());
        for row in [row, RelinkRow::of(media, &item)] {
            let review = search(&row);
            let chosen = review.chosen();
            assert_eq!(chosen.len(), 1);
            assert_eq!(chosen[0].1.path, path);
            assert_eq!(chosen[0].1.note, LONGER);
            assert_eq!(review.rows[0].options.len(), 1, "listed once");
        }
        let now = relinked(media, &importer().relink_clip(&path).unwrap());
        assert_eq!(now.duration, Some(Time::from_secs_int(2)));
        assert!(media.duration.unwrap() < Time::from_secs_int(2));

        // The whole file in another folder is found by its name.
        std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        let backup = dir.path().join("Card/Backup/Coast.mov");
        std::fs::create_dir_all(backup.parent().unwrap()).unwrap();
        std::fs::write(&backup, &whole).unwrap();
        item.incomplete = crate::library::incomplete(&half);
        item.state = SourceState::Ready;
        let chosen = search(&RelinkRow::of(media, &item)).chosen();
        assert_eq!((chosen.len(), &chosen[0].1.path), (1, &backup));
    }

    #[test]
    fn an_open_review_follows_its_sources() {
        let dir = TempDir::new("relink-follows");
        let path = dir.path().join("Coast.mov");
        write_clip(&path, &clip(24, [0.2, 0.4, 0.6]));
        let (project, id) = project_with(&path);
        let source = project.media_ref(id).unwrap();
        let changed = HashSet::from([id]);
        let mut item = MediaItem::new(id, &path);
        let open = |item: &MediaItem| RelinkReview::new(vec![RelinkRow::of(source, item)]);

        item.state = SourceState::Missing;
        let mut review = open(&item);
        let missing = review.rows[0].problem.clone();
        // Not while it is being read, nor for another source.
        item.state = SourceState::Checking;
        assert!(!review.sources_changed(&changed, std::slice::from_ref(&item), &project));
        assert_eq!(review.rows[0].problem, missing);
        item.state = SourceState::Ready;
        assert!(!review.sources_changed(&HashSet::new(), std::slice::from_ref(&item), &project));
        assert_eq!((review.rows.len(), &review.message), (1, &None));
        assert!(review.rows[0].none_found().is_some());

        // Another file has taken its place: that is said, it can be chosen, and the source is
        // looked for once more.
        item.state = SourceState::Changed(Vec::new());
        assert!(review.sources_changed(&changed, std::slice::from_ref(&item), &project));
        assert_ne!(review.rows[0].problem, missing);
        assert_eq!(review.rows[0].options.len(), 1);
        // Back as it was.
        item.state = SourceState::Ready;
        assert!(!review.sources_changed(&changed, std::slice::from_ref(&item), &project));
        assert!(review.rows.is_empty());
        assert!(review.message.as_ref().unwrap().contains("is back"));

        // A review of a file that is fine, to use another one, stays.
        let mut review = open(&item);
        assert!(!review.sources_changed(&changed, std::slice::from_ref(&item), &project));
        assert_eq!(review.rows.len(), 1);
        assert_eq!(review.rows[0].none_found(), None, "nothing is missing");
        // Removed from the project.
        assert!(!review.sources_changed(&changed, &[], &project));
        assert!(review.rows.is_empty());
    }

    #[test]
    fn a_choice_survives_better_files_arriving() {
        let dir = TempDir::new("relink-order");
        let path = dir.path().join("a.mov");
        write_clip(&path, &clip(2, [0.5; 3]));
        let (project, id) = project_with(&path);
        let changed = SourceState::Changed(Vec::new());
        let mut row = RelinkRow::new(project.media_ref(id).unwrap(), &changed);
        assert!(row.options[0].note.starts_with("The file there now"));
        assert_eq!(row.chosen, None, "never without asking");
        row.chosen = Some(0);
        let option = |path: &str, identical| RelinkOption {
            path: p(path),
            identical,
            longer: false,
            note: String::new(),
        };
        assert_eq!(row.offer(option("/x/same.mov", true)), 0);
        row.preselect();
        assert_eq!(row.options[row.chosen.unwrap()].path, path);
        assert_eq!(row.offer(option("/x/same.mov", true)), 0, "listed once");
        assert_eq!(row.options.len(), 2);
    }

    #[test]
    fn a_file_must_have_what_the_timeline_uses() {
        let dir = TempDir::new("relink-fit");
        let [long, short, silent, music] =
            ["long.mov", "short.mov", "silent.mov", "music.wav"].map(|n| dir.path().join(n));
        write_clip(&long, &clip(48, [0.3; 3]));
        write_clip(&short, &clip(12, [0.3; 3]));
        write_clip(
            &silent,
            &SampleClip {
                sound: false,
                ..clip(48, [0.3; 3])
            },
        );
        write_music(&music, 3);
        let (mut project, id) = project_with(&long);
        let seq = project.add_sequence("S", FrameRate::FPS_24);
        let tracks = [TrackKind::Video, TrackKind::Audio].map(|kind| {
            project
                .apply(seq, Edit::AddTrack { kind, index: None })
                .unwrap()
                .track
                .unwrap()
        });
        let half = Time::from_seconds(Rational::new(1, 2));
        let new = NewClip::new(id, half, Time::from_secs_int(1));
        let append = Edit::Append {
            tracks: tracks.to_vec(),
            clip: new,
        };
        project.apply(seq, append).unwrap();
        let needs = source_needs(&project)[&id];
        assert_eq!(needs_of(&project, &[id]), Some(needs));
        assert_eq!(needs_of(&project, &[]), None, "a file it doesn't have");
        assert_eq!(
            needs,
            SourceNeeds {
                video: true,
                audio: true,
                until: Time::from_seconds(Rational::new(3, 2))
            }
        );
        let read = |p: &Path| importer().relink_clip(p).unwrap();
        assert_eq!(misfit(&read(&long), &needs), None);
        let why = misfit(&read(&short), &needs).unwrap();
        assert!(
            why.contains("up to 0:02, and the file ends at 0:01"),
            "{why}"
        );
        // Lengths that read the same say nothing.
        let little = SourceNeeds {
            until: Time::from_seconds(Rational::new(7, 10)),
            ..needs
        };
        let why = misfit(&read(&short), &little).unwrap();
        assert!(why.contains("0.2 s more"), "{why}");
        assert!(misfit(&read(&silent), &needs).unwrap().contains("no sound"));
        assert!(
            misfit(&read(&music), &needs)
                .unwrap()
                .contains("no picture")
        );
    }

    /// Relinking keeps the ID and the user's choices, takes the new file's identity, and one
    /// undo puts everything back.
    #[test]
    fn relinking_is_one_undo_step_that_keeps_choices() {
        let dir = TempDir::new("relink-apply");
        let (a, b) = (dir.path().join("a.mov"), dir.path().join("b.mov"));
        write_clip(&a, &clip(4, [0.1, 0.2, 0.3]));
        write_clip(&b, &clip(6, [0.3, 0.2, 0.1]));
        let (mut project, id) = project_with(&a);
        let chosen = crate::profiles::with_profile(project.media_ref(id).unwrap(), Some("rec709"));
        *project.media_mut(id).unwrap() = chosen;
        let before = project.media_ref(id).unwrap().clone();

        let new = importer().relink_clip(&b).unwrap();
        let after = relinked(&before, &new);
        assert_eq!((after.id(), after.path.as_path()), (id, new.path()));
        let saved = SavedSource::from_metadata(&after.metadata);
        assert_eq!(saved.overrides.input_profile.as_deref(), Some("rec709"));
        assert_eq!(saved.identity.as_ref(), new.original.identity());
        assert!(project.update_media("Relink media", vec![after]).unwrap());
        assert!(project.undo());
        assert_eq!(project.media_ref(id).unwrap(), &before);
    }
}
