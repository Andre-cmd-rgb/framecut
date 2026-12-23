//! Copying, cutting, pasting and duplicating clips on the timeline.
//!
//! A copy holds the clips as `fc-timeline`'s [`Clipping`] and what the project knows of the
//! files they play. It is kept by Framecut itself and outlives the project it was made in.
//!
//! A paste starts at the playhead, over what is there or pushing it right, as placing a clip
//! from the media browser does, and leaves the playhead at the end of what it placed. The clips
//! go to the tracks they came from. Where one of those is locked, all of a kind move together to
//! the first tracks that aren't, sound with its picture; tracks that don't exist are added. In
//! another project the clips play that project's own sources where it has the same files; the
//! others are added to it as they were known, and read as when a project opens, so a file that
//! isn't there can be relinked.

use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use fc_catalog::{IdentityCheck, SavedSource, SourceIdentity};
use fc_core::{ClipId, FrameRate, MediaId, Time, TrackId};
use fc_timeline::{
    Clip, Clipping, Created, Edit, MediaRef, Placement, Project, Sequence, Track, TrackKind,
};
use gpui::{Context, Window};

use crate::append::placed_at;
use crate::commands::{self, command_for};
use crate::names::{list, track_label};
use crate::notice::Notice;
use crate::selection::with_partners;
use crate::timecode::rate_label;
use crate::transitions::removed_text;
use crate::ui::menu::{MenuItem, MenuRow};
use crate::workspace::{Workspace, one_step};

/// Clips to paste.
#[derive(Debug, Clone)]
pub struct CopiedClips {
    clipping: Clipping,
    /// The project they were copied in ([`crate::project_file::ProjectFile::id`]).
    project: u64,
    /// The files they play, as that project knew them.
    media: Vec<MediaRef>,
    /// What messages call them.
    name: String,
}

/// Where a paste goes from a time on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// Over what is there.
    Overwrite,
    /// Pushing what is there right.
    Insert,
}

/// What decides the frame rate of the timeline a paste goes to.
#[derive(Debug, Clone, Copy)]
struct Rate {
    /// It takes that of the first shot placed on it ([`Workspace::takes_first_rate`]).
    first_shot_sets: bool,
    /// The one a title or music gives it, from the clips in the browser
    /// ([`Workspace::rate_from_first`]).
    browser: Option<FrameRate>,
}

/// The tracks each of [`Clipping::tracks`] goes to; `None` is a new one.
#[derive(Debug, Default, PartialEq, Eq)]
struct Targets {
    tracks: Vec<Option<TrackId>>,
    /// The tracks they would have gone to, but which are locked.
    locked: Vec<TrackId>,
}

impl Targets {
    /// The tracks of `seq` for `clipping`, or why there are none. `home`: it was copied in this
    /// project, whose tracks may have been added or removed since.
    fn new(seq: &Sequence, clipping: &Clipping, home: bool) -> Result<Targets, String> {
        let mut out = Targets::default();
        // How far the pictures are from the tracks they came from: their sound goes with them.
        let mut moved = 0;
        // Pictures come first in a sequence, so also here.
        for kind in [TrackKind::Video, TrackKind::Audio] {
            let from: Vec<_> = (clipping.tracks().iter())
                .filter(|t| t.kind() == kind)
                .collect();
            let here: Vec<&Track> = seq.tracks_of(kind).collect();
            let still_there = |id| here.iter().position(|t| t.id() == id).filter(|_| home);
            let numbers: Vec<usize> = (from.iter().map(|t| still_there(t.id())))
                .collect::<Option<_>>()
                .unwrap_or_else(|| from.iter().map(|t| t.number()).collect());
            let Some(&lowest) = numbers.iter().min() else {
                continue;
            };
            let at = |base: usize| numbers.iter().map(move |n| base + n - lowest);
            let is_locked = |i: &usize| here.get(*i).is_some_and(|t| t.flags().locked);
            let open = |base: &usize| !at(*base).any(|i| is_locked(&i));
            let there = |base: &usize| at(*base).all(|i| i < here.len()) && open(base);
            let base = (Some(lowest + moved).filter(there))
                .or(Some(lowest).filter(open))
                .or_else(|| (lowest + 1..here.len()).find(there))
                .or_else(|| (0..lowest).find(there))
                .ok_or_else(|| no_track(kind, numbers.len(), &here))?;
            if kind == TrackKind::Video {
                moved = base.saturating_sub(lowest);
            }
            if base != lowest {
                let locked = at(lowest).filter(is_locked);
                out.locked.extend(locked.map(|i| here[i].id()));
            }
            out.tracks
                .extend(at(base).map(|i| here.get(i).map(|t| t.id())));
        }
        Ok(out)
    }

    /// Where the clips went, for the message about it, if not to the tracks they came from.
    /// `before` is the sequence without them, `seq` with them on `tracks`.
    fn text(&self, before: &Sequence, seq: &Sequence, tracks: &[TrackId]) -> String {
        let labels = |ids: &[TrackId]| {
            let labels: Vec<String> = ids.iter().map(|t| track_label(seq, *t)).collect();
            list(&labels)
        };
        let new: Vec<TrackId> = (tracks.iter().copied())
            .filter(|t| before.track(*t).is_none())
            .collect();
        let on_new = |lead: &str| match new.as_slice() {
            [] => String::new(),
            [one] => format!("{lead} new track {}", track_label(seq, *one)),
            many => format!("{lead} new tracks {}", labels(many)),
        };
        if self.locked.is_empty() {
            return on_new(" on");
        }
        let are = match self.locked.len() {
            1 => "is",
            _ => "are",
        };
        let (on, new, locked) = (labels(tracks), on_new(" with"), labels(&self.locked));
        format!(" on {on}{new}, since {locked} {are} locked")
    }
}

/// Why clips of `count` tracks of `kind` fit on none of `here`.
fn no_track(kind: TrackKind, count: usize, here: &[&Track]) -> String {
    let kind = match kind {
        TrackKind::Video => "video",
        TrackKind::Audio => "audio",
    };
    if here.iter().all(|t| t.flags().locked) {
        format!("every {kind} track is locked")
    } else {
        format!("it takes {count} {kind} tracks one above the other that aren't locked")
    }
}

/// What the catalog noted of the file `media` was made from.
fn saved_identity(media: &MediaRef) -> Option<SourceIdentity> {
    SavedSource::from_metadata(&media.metadata).identity
}

/// The sources of a project, to find files of another one among them.
struct Sources<'a> {
    all: Vec<(&'a MediaRef, Option<SourceIdentity>)>,
    /// Those at each path, and with each content, by their places in `all`.
    at_path: HashMap<&'a Path, Vec<usize>>,
    with_content: HashMap<String, Vec<usize>>,
}

impl<'a> Sources<'a> {
    fn new(project: &'a Project) -> Sources<'a> {
        let mut out = Sources {
            all: Vec::new(),
            at_path: HashMap::new(),
            with_content: HashMap::new(),
        };
        for (i, m) in project.media().iter().enumerate() {
            let identity = saved_identity(m);
            out.at_path.entry(&m.path).or_default().push(i);
            if let Some(id) = &identity {
                let same = out.with_content.entry(id.slices.clone()).or_default();
                same.push(i);
            }
            out.all.push((m, identity));
        }
        out
    }

    /// The source that is the file `media` of another project: at the same path, unless it is
    /// known to be another file, or with the same content.
    fn same(&self, media: &MediaRef) -> Option<MediaId> {
        let own = saved_identity(media);
        let check = |i: usize| own.as_ref().map(|own| own.check(self.all[i].1.as_ref()));
        let at_path = self.at_path.get(media.path.as_path()).into_iter().flatten();
        let mut at_path =
            at_path.filter(|i| !matches!(check(**i), Some(IdentityCheck::Changed(_))));
        let found = at_path.next().or_else(|| {
            let own = own.as_ref()?;
            let mut alike = self.with_content.get(&own.slices)?.iter();
            alike.find(|i| {
                // Files of sound can look alike without being the same.
                let sure = own.is_distinctive()
                    || self.all[**i].0.path.file_name() == media.path.file_name();
                sure && check(**i) == Some(IdentityCheck::Same)
            })
        })?;
        Some(self.all[*found].0.id())
    }
}

/// A paste, worked out before anything changes.
struct Paste {
    edit: Edit,
    targets: Targets,
    /// The project with sources the clips need and it didn't have, and those.
    with_sources: Option<(Project, Vec<MediaId>)>,
    /// The clips it replaces, whole or in part.
    over: Vec<ClipId>,
    /// The rate it gives a timeline without shots.
    new_rate: Option<FrameRate>,
}

impl CopiedClips {
    /// What pasting them at `at` on `seq` of `project`, opened as `file`, does.
    fn paste(
        &self,
        (project, file, seq): (&Project, u64, &Sequence),
        rate: Rate,
        how: How,
        at: Time,
    ) -> Result<Paste, String> {
        let (own, here) = (self.clipping.frame_rate(), seq.frame_rate());
        let new_rate = if self.clipping.frame_rate_is_free() {
            rate.browser
        } else if own == here {
            None
        } else if rate.first_shot_sets {
            Some(own)
        } else {
            return Err(format!(
                "the clips are cut to {} and this timeline is {}, so they would start and end \
                 between its frames",
                rate_label(own),
                rate_label(here)
            ));
        };
        let clipping = (self.clipping.clone())
            .at_frame_rate(new_rate.unwrap_or(here), &self.media)
            .map_err(|e| e.to_string())?;
        // Titles and sound that are there move to the new rate's frames in the same step.
        let moved = new_rate.and_then(|rate| seq.at_frame_rate(rate, project.media()).ok());
        let seq = moved.as_ref().unwrap_or(seq);

        let home = self.project == file;
        let targets = Targets::new(seq, &clipping, home)?;

        let own: HashSet<MediaId> = (project.media().iter().filter(|_| home))
            .map(MediaRef::id)
            .collect();
        let sources = LazyCell::new(|| Sources::new(project));
        let mut media = HashMap::new();
        let mut with_sources: Option<(Project, Vec<MediaId>)> = None;
        for m in &self.media {
            let here = match own.contains(&m.id()) {
                true => Some(m.id()),
                false => sources.same(m),
            };
            let id = here.unwrap_or_else(|| {
                let (project, added) =
                    with_sources.get_or_insert_with(|| (project.clone(), Vec::new()));
                let id = project.add_media_from(m);
                added.push(id);
                id
            });
            media.insert(m.id(), id);
        }

        let at = placed_at(at, here, new_rate);
        let placement = match how {
            How::Overwrite => Placement::Overwrite(at),
            How::Insert => Placement::Insert(at),
        };
        let over = match how {
            How::Overwrite => under(seq, &clipping, &targets.tracks, at),
            How::Insert => Vec::new(),
        };
        let paste = Edit::Paste {
            clipping: Arc::new(clipping.with_media(&media)),
            tracks: targets.tracks.clone(),
            placement,
        };
        let first = new_rate.map(|rate| Edit::SetFrameRate { rate });
        let edits = first.into_iter().chain([paste]).collect();
        Ok(Paste {
            edit: one_step(edits).ok_or("there is nothing to paste")?,
            targets,
            with_sources,
            over,
            new_rate,
        })
    }
}

/// The clips of `seq` that `clipping` pasted at `at` on `tracks` would cover, whole or in part.
fn under(seq: &Sequence, clipping: &Clipping, tracks: &[Option<TrackId>], at: Time) -> Vec<ClipId> {
    let mut out = Vec::new();
    for (from, to) in clipping.tracks().iter().zip(tracks) {
        let Some(track) = to.and_then(|t| seq.track(t)) else {
            continue;
        };
        let covered = |c: &&Clip| {
            let new = from.clips();
            let i = new.partition_point(|new| at + new.timeline_end() <= c.timeline_start);
            new.get(i)
                .is_some_and(|new| at + new.timeline_start < c.timeline_end())
        };
        out.extend(track.clips().iter().filter(covered).map(|c| c.id));
    }
    out
}

/// Each clip once that a person would count: a picture and its sound are one.
fn shots<'a>(clips: impl Iterator<Item = &'a Clip>) -> Vec<&'a Clip> {
    let mut groups = HashSet::new();
    clips
        .filter(|c| c.link.is_none_or(|g| groups.insert(g)))
        .collect()
}

/// Where a duplicate of `clipping`, whose first clip starts at `start`, goes: right after what
/// it was copied from, where there is room; else what is there moves right.
fn duplicate(seq: &Sequence, clipping: Clipping, start: Time) -> (Edit, How) {
    let tracks: Vec<_> = clipping.tracks().iter().map(|t| Some(t.id())).collect();
    let at = start + clipping.duration();
    let (how, placement) = if under(seq, &clipping, &tracks, at).is_empty() {
        (How::Overwrite, Placement::Overwrite(at))
    } else {
        (How::Insert, Placement::Insert(at))
    };
    let edit = Edit::Paste {
        clipping: Arc::new(clipping),
        tracks,
        placement,
    };
    (edit, how)
}

impl Workspace {
    /// The selected clips as a copy, or says why there is none (`verb` what?).
    fn copied(&mut self, verb: &str, cx: &mut Context<Self>) -> Option<CopiedClips> {
        // A title is copied with the text that is being typed.
        self.commit_title_draft(cx);
        let selected = self.selection.clips();
        let clips = with_partners(self.sequence(), self.tl.linked, selected);
        if clips.is_empty() {
            self.show_message(format!("Select the clips to {verb} first"), true, cx);
            return None;
        }
        let seq = self.sequence();
        let clipping = match seq.copy_clips(&clips) {
            Ok(clipping) => clipping,
            Err(e) => {
                self.show_message(format!("Cannot {verb} these clips: {e}"), true, cx);
                return None;
            }
        };
        let media: Vec<MediaRef> = (clipping.media().iter())
            .filter_map(|id| self.project.media_ref(*id).cloned())
            .collect();
        Some(CopiedClips {
            project: self.file.id(),
            name: self.shots_called(&clips),
            clipping: clipping.with_lengths(&media),
            media,
        })
    }

    /// One clip by its name, several by their number, a picture and its sound as one.
    fn shots_called(&self, clips: &[ClipId]) -> String {
        let clips = self.sequence().clips_of(clips);
        match shots(clips.into_iter().map(|(_, c)| c)).as_slice() {
            [one] => self.clip_name(one),
            many => format!("{} clips", many.len()),
        }
    }

    pub fn copy_clips(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(copied) = self.copied("copy", cx) {
            self.show_message(format!("Copied {}", copied.name), false, cx);
            self.copied_clips = Some(copied);
        }
    }

    /// Copies the selected clips and deletes them, leaving a gap.
    pub fn cut_clips(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.selection.clips().is_empty() && self.held_keys.holds::<commands::CutClips>() {
            return;
        }
        let Some(copied) = self.copied("cut", cx) else {
            return;
        };
        let edit = Edit::Delete {
            clips: copied.clipping.clips().map(|c| c.id).collect(),
            with_linked: false,
        };
        // Refused (a locked track), what was copied before is still there to paste.
        let Some(created) = self.apply_edit_as(Some("Cut"), edit, cx) else {
            return;
        };
        self.selection.clear();
        self.say_done(format!("Cut {}", copied.name), &created, cx);
        self.copied_clips = Some(copied);
    }

    /// Pastes the copied clips at the playhead, over what is there.
    pub fn paste_clips(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.paste_at_playhead(How::Overwrite, cx);
    }

    /// Pastes the copied clips at the playhead, pushing later clips right.
    pub fn paste_insert(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.paste_at_playhead(How::Insert, cx);
    }

    fn paste_at_playhead(&mut self, how: How, cx: &mut Context<Self>) {
        let Some(copied) = self.copied_clips.clone() else {
            let keys = command_for::<commands::CopyClips>()
                .and_then(|c| commands::shortcut(c, self.is_mac(cx)))
                .unwrap_or_default();
            let text = format!("No clips are copied. Select some and copy them ({keys})");
            self.show_message(text, true, cx);
            return;
        };
        self.commit_title_draft(cx);
        let at = self.placing_time();
        let here = (&self.project, self.file.id(), self.sequence());
        let browser = self.rate_from_first(&[]);
        let rate = Rate {
            first_shot_sets: self.takes_first_rate(),
            browser: browser.as_ref().map(|(rate, _)| *rate),
        };
        let paste = match copied.paste(here, rate, how, at) {
            Ok(paste) => paste,
            Err(why) => {
                self.show_message(format!("Cannot paste {}: {why}", copied.name), true, cx);
                return;
            }
        };
        let over = match paste.over.as_slice() {
            [] => String::new(),
            clips => format!(" over {}", self.shots_called(clips)),
        };
        let before = self.sequence().clone();
        let (had, added) = match paste.with_sources {
            Some((project, added)) => {
                let had = std::mem::replace(&mut self.project, project);
                (Some(had), added)
            }
            None => (None, Vec::new()),
        };
        let Some(created) = self.apply_edit(paste.edit, cx) else {
            // Its new sources aren't needed.
            if let Some(had) = had {
                self.project = had;
            }
            return;
        };
        if !added.is_empty() {
            self.read_again(&added, cx);
        }
        self.show_placed(created.clips.clone(), cx);

        let seq = self.sequence();
        // Track by track, as the clips were made.
        let made = seq.clips_of(&created.clips);
        let mut tracks: Vec<TrackId> = made.iter().map(|(t, _)| t.id()).collect();
        tracks.dedup();
        let on = paste.targets.text(&before, seq, &tracks);
        let verb = match how {
            How::Overwrite => "Pasted",
            How::Insert => "Inserted",
        };
        let mut text = format!("{verb} {}{over}{on}", copied.name);
        match added.as_slice() {
            [] => {}
            [one] => {
                let name = self.media_item(*one).map(|m| m.name.clone());
                let name = name.unwrap_or_else(|| "its file".into());
                text.push_str(&format!(" \u{b7} {name} is in the media browser now"));
            }
            many => text.push_str(&format!(
                " \u{b7} {} files are in the media browser now",
                many.len()
            )),
        }
        if let Some(rate) = paste.new_rate {
            let like = match browser {
                Some((_, name)) if copied.clipping.frame_rate_is_free() => name,
                _ => "the clips".into(),
            };
            text.push_str(&format!(
                " \u{b7} the timeline is {} now, like {like}",
                rate_label(rate)
            ));
        }
        self.say_done(text, &created, cx);
        if self.file.id() != copied.project {
            self.check_luts(cx);
        }
    }

    /// Copies the selected clips right after themselves, on the same tracks. Later clips there
    /// move right if there is no room. What was copied before stays to be pasted.
    pub fn duplicate_clips(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(copied) = self.copied("duplicate", cx) else {
            return;
        };
        let seq = self.sequence();
        let ids: Vec<ClipId> = copied.clipping.clips().map(|c| c.id).collect();
        let clips = seq.clips_of(&ids);
        let Some(start) = clips.iter().map(|(_, c)| c.timeline_start).min() else {
            return;
        };
        let (edit, how) = duplicate(seq, copied.clipping, start);
        let Some(created) = self.apply_edit_as(Some("Duplicate"), edit, cx) else {
            return;
        };
        self.show_placed(created.clips.clone(), cx);
        let moved = match how {
            How::Overwrite => "",
            How::Insert => " and moved later clips right",
        };
        self.say_done(format!("Duplicated {}{moved}", copied.name), &created, cx);
    }

    /// Says what an edit did, with the transitions it took along, and offers to undo it.
    fn say_done(&mut self, mut text: String, created: &Created, cx: &mut Context<Self>) {
        if let Some(removed) = removed_text(created) {
            text.push_str(&format!(" \u{b7} {removed}"));
        }
        let notice = Notice::info(text).with_action("Undo", Workspace::undo);
        self.show_notice(notice, cx);
    }

    /// The rows about copying in a clip's menu.
    pub(crate) fn copy_menu_rows(&self, mac: bool) -> Vec<MenuRow> {
        let row = |label: &'static str, cmd| MenuItem::command(label, cmd, mac);
        let paste = row("Paste at playhead", command_for::<commands::PasteClips>());
        let paste = match self.copied_clips {
            Some(_) => paste,
            None => paste.disabled("Copy or cut clips first"),
        };
        [
            row("Cut", command_for::<commands::CutClips>()),
            row("Copy", command_for::<commands::CopyClips>()),
            paste,
            row("Duplicate", command_for::<commands::DuplicateClips>()),
        ]
        .map(MenuRow::Item)
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::demo;
    use fc_timeline::TrackFlags;
    use serde_json::json;

    fn seq(p: &Project) -> &Sequence {
        p.sequence(0).unwrap()
    }

    fn secs(n: i64) -> Time {
        Time::from_secs_int(n)
    }

    /// The clips of a track named as the timeline does (`V1`).
    fn on(p: &Project, label: &str) -> Vec<ClipId> {
        let track = seq(p)
            .tracks()
            .find(|t| track_label(seq(p), t.id()) == label);
        track.unwrap().clips().iter().map(|c| c.id).collect()
    }

    fn lock(p: &mut Project, label: &str) {
        let s = seq(p);
        let track = s.tracks().find(|t| track_label(s, t.id()) == label);
        let track = track.unwrap().id();
        let flags = TrackFlags {
            locked: true,
            ..TrackFlags::default()
        };
        p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
    }

    /// `clips` copied off `p`, opened as project 1.
    fn copy(p: &Project, clips: &[ClipId]) -> CopiedClips {
        let clipping = seq(p).copy_clips(clips).unwrap();
        let media = clipping.media();
        CopiedClips {
            media: media
                .iter()
                .map(|m| p.media_ref(*m).unwrap().clone())
                .collect(),
            project: 1,
            name: String::new(),
            clipping,
        }
    }

    /// A timeline whose rate is settled, and one that takes the first shot's.
    const SETTLED: Rate = Rate {
        first_shot_sets: false,
        browser: None,
    };
    const OPEN: Rate = Rate {
        first_shot_sets: true,
        browser: None,
    };

    /// Where the clips copied off `from` go on `to`, as labels (`new` for a new track), and
    /// the locked tracks they avoid.
    fn targets(
        from: &Project,
        clips: &[ClipId],
        to: &Project,
        home: bool,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let copied = copy(from, clips);
        let targets = Targets::new(seq(to), &copied.clipping, home)?;
        let label = |t: &TrackId| track_label(seq(to), *t);
        let tracks = targets.tracks.iter();
        Ok((
            tracks
                .map(|t| t.as_ref().map_or("new".into(), label))
                .collect(),
            targets.locked.iter().map(label).collect(),
        ))
    }

    /// The first shot with its sound, one from V2 and the music.
    fn picks(p: &Project) -> (Vec<ClipId>, ClipId, ClipId) {
        let shot = seq(p).linked(on(p, "V1")[0]);
        assert_eq!(shot.len(), 2);
        (shot, on(p, "V2")[0], on(p, "A2")[0])
    }

    #[test]
    fn a_paste_goes_to_the_tracks_the_clips_came_from() {
        let p = demo().project;
        let (shot, over, music) = picks(&p);
        let all = [shot.clone(), vec![over, music]].concat();
        let (tracks, locked) = targets(&p, &all, &p, true).unwrap();
        assert_eq!(tracks, ["V1", "V2", "A1", "A2"]);
        assert!(locked.is_empty());
        // Also when a track was put under them since.
        let mut under = p.clone();
        let kind = TrackKind::Video;
        let index = Some(0);
        under.apply(0, Edit::AddTrack { kind, index }).unwrap();
        assert_eq!(targets(&p, &shot, &under, true).unwrap().0, ["V2", "A1"]);
        // Another project has its own; what it lacks is added.
        assert_eq!(targets(&p, &shot, &under, false).unwrap().0, ["V1", "A1"]);
        let mut bare = Project::new();
        bare.add_sequence("S", FrameRate::FPS_24);
        let (tracks, _) = targets(&p, &all, &bare, false).unwrap();
        assert_eq!(tracks, ["new"; 4]);
        let empty = crate::demo::empty();
        let have = seq(&empty).tracks_of(TrackKind::Video).count();
        let (tracks, _) = targets(&p, &[over], &empty, false).unwrap();
        assert_eq!(tracks, [if have > 1 { "V2" } else { "new" }]);
    }

    #[test]
    fn a_locked_track_is_gone_around_with_the_sound_beside_its_picture() {
        let mut p = demo().project;
        let (shot, over, _) = picks(&p);
        lock(&mut p, "V1");
        let labels = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            targets(&p, &shot, &p, true),
            Ok((labels(&["V2", "A2"]), labels(&["V1"])))
        );
        // Two tracks stay in their order, and the second has no place above V2.
        let both = [shot[0], over];
        let why = targets(&p, &both, &p, true).unwrap_err();
        assert_eq!(
            why,
            "it takes 2 video tracks one above the other that aren't locked"
        );
        let kind = TrackKind::Video;
        p.apply(0, Edit::AddTrack { kind, index: None }).unwrap();
        assert_eq!(
            targets(&p, &both, &p, true),
            Ok((labels(&["V2", "V3"]), labels(&["V1"])))
        );
        // The sound's own neighbor is locked: it stays where it was.
        lock(&mut p, "A2");
        assert_eq!(targets(&p, &shot, &p, true).unwrap().0, ["V2", "A1"]);
        lock(&mut p, "A1");
        let why = targets(&p, &shot, &p, true).unwrap_err();
        assert_eq!(why, "every audio track is locked");
    }

    #[test]
    fn the_message_says_where_clips_went_when_not_where_they_came_from() {
        let mut p = demo().project;
        let (shot, _, _) = picks(&p);
        let said = |p: &mut Project| {
            let before = seq(p).clone();
            let copied = copy(p, &shot);
            let paste = copied.paste((p, 1, &before), SETTLED, How::Overwrite, secs(3));
            let paste = paste.unwrap();
            let made = p.apply(0, paste.edit).unwrap();
            let tracks: Vec<TrackId> = (made.clips.iter())
                .map(|c| seq(p).track_of(*c).unwrap().id())
                .collect();
            paste.targets.text(&before, seq(p), &tracks)
        };
        assert_eq!(said(&mut p), "");
        lock(&mut p, "V1");
        assert_eq!(said(&mut p), " on V2 and A2, since V1 is locked");
        let mut one = Project::new();
        one.add_sequence("S", FrameRate::FPS_24);
        let before = seq(&one).clone();
        let paste = copy(&p, &shot).paste((&one, 2, &before), OPEN, How::Insert, secs(0));
        let paste = paste.unwrap();
        let (mut one, _) = paste.with_sources.unwrap();
        let made = one.apply(0, paste.edit).unwrap();
        let tracks = made
            .clips
            .iter()
            .map(|c| seq(&one).track_of(*c).unwrap().id());
        let tracks: Vec<_> = tracks.collect();
        let text = paste.targets.text(&before, seq(&one), &tracks);
        assert_eq!(text, " on new tracks V1 and A1");
    }

    #[test]
    fn a_paste_says_what_it_replaces() {
        let p = demo().project;
        let (shot, over, _) = picks(&p);
        let paste = |clips: &[ClipId], how, at| {
            let copied = copy(&p, clips);
            copied
                .paste((&p, 1, seq(&p)), SETTLED, how, at)
                .unwrap()
                .over
        };
        let end = seq(&p).duration();
        assert!(paste(&shot, How::Overwrite, end).is_empty());
        assert!(paste(&shot, How::Insert, secs(0)).is_empty());
        // Where it was, over itself.
        let start = seq(&p).clip(shot[0]).unwrap().timeline_start;
        assert_eq!(paste(&shot, How::Overwrite, start), shot);
        // Between two clips of its track it covers nothing, whatever plays below.
        let after = seq(&p).clip(over).unwrap().timeline_end();
        let next = seq(&p).clip(on(&p, "V2")[1]).unwrap().timeline_start;
        assert!(next > after);
        let short = seq(&p).clip(over).unwrap().duration <= next - after;
        assert_eq!(paste(&[over], How::Overwrite, after).is_empty(), short);
    }

    /// What a paste into the project opened as 2 makes of it.
    fn into_other(copied: &CopiedClips, to: &Project) -> (Project, Vec<Clip>, Vec<MediaId>) {
        let paste = copied.paste((to, 2, seq(to)), OPEN, How::Overwrite, secs(1));
        let paste = paste.unwrap();
        let (mut p, added) = paste.with_sources.unwrap_or((to.clone(), Vec::new()));
        let made = p.apply(0, paste.edit).unwrap();
        let clips = made.clips.iter();
        let clips = clips.map(|c| seq(&p).clip(*c).unwrap().clone()).collect();
        (p, clips, added)
    }

    #[test]
    fn a_paste_into_another_project_brings_its_sources_along_once() {
        let p = demo().project;
        let (shot, over, _) = picks(&p);
        let copied = copy(&p, &[shot[0], shot[1], over]);
        let mut to = crate::demo::empty();
        to.add_media("other.mov");
        let (after, clips, added) = into_other(&copied, &to);
        assert_eq!(added.len(), 2, "picture and sound are one file");
        assert_eq!(after.media().len(), 3);
        for clip in &clips {
            let old = copied
                .clipping
                .clips()
                .find(|c| c.source_in == clip.source_in);
            let was = p.media_ref(old.unwrap().media).unwrap();
            let is = after.media_ref(clip.media).unwrap();
            assert_eq!((&is.path, is.duration), (&was.path, was.duration));
        }
        // Undone, the sources stay, as after an import, and the next paste finds them.
        let (_, _, added) = into_other(&copied, &after);
        assert!(added.is_empty());
    }

    /// The catalog's note of what a file is.
    fn identity(content: &str, picture: bool) -> serde_json::Value {
        let streams = match picture {
            true => json!([{"video": {"codec": "hevc", "width": 3840, "height": 2160}}]),
            false => json!([]),
        };
        json!({"framecut.catalog": {"identity": {
            "format": 1, "size": 1000, "slices": content, "streams": streams,
        }}})
    }

    #[test]
    fn another_project_s_own_file_is_used_only_if_it_is_the_same() {
        let source = |p: &mut Project, path: &str, metadata| {
            let id = p.add_media(path);
            p.media_mut(id).unwrap().metadata = metadata;
            id
        };
        let mut a = Project::new();
        let mine = source(&mut a, "a/shot.mov", identity("x", false));
        let mine = a.media_ref(mine).unwrap().clone();
        let same = |build: &dyn Fn(&mut Project) -> MediaId| {
            let mut b = Project::new();
            b.add_media("else.mov");
            let id = build(&mut b);
            Sources::new(&b).same(&mine) == Some(id)
        };
        assert!(saved_identity(&mine).is_some());
        // The same path, also when nothing is known of the file there yet.
        assert!(same(&|b| source(b, "a/shot.mov", identity("x", false))));
        assert!(same(&|b| b.add_media("a/shot.mov")));
        // Another file at the same path; the same file elsewhere, if its name says so too.
        assert!(!same(&|b| source(b, "a/shot.mov", identity("y", false))));
        assert!(same(&|b| source(b, "b/shot.mov", identity("x", false))));
        assert!(!same(&|b| source(b, "b/stem.mov", identity("x", false))));
        assert!(!same(&|b| b.add_media("b/shot.mov")));
    }

    /// A 25 fps timeline with a title over the first four seconds.
    fn titled() -> Project {
        let mut p = Project::new();
        p.add_sequence("S", FrameRate::FPS_25);
        let title = Edit::PlaceGeneratorOnNewTrack {
            index: None,
            placement: Placement::Append,
            generator: fc_timeline::Generator::solid_color([0.0; 3]),
            duration: FrameRate::FPS_25.time_of_frame(97),
        };
        p.apply(0, title).unwrap();
        p
    }

    #[test]
    fn shots_give_a_timeline_without_any_their_rate_and_another_refuses() {
        let p = demo().project;
        let (shot, _, _) = picks(&p);
        let copied = copy(&p, &shot);
        let to = titled();
        let end = seq(&to).duration();
        let paste = |rate| copied.paste((&to, 2, seq(&to)), rate, How::Overwrite, end);
        assert_eq!(
            paste(SETTLED).err().unwrap(),
            "the clips are cut to 24 fps and this timeline is 25 fps, so they would start and \
             end between its frames"
        );
        let paste = paste(OPEN).unwrap();
        assert_eq!(paste.new_rate, Some(FrameRate::FPS_24));
        // Right after the title, which moves to the new frames too.
        assert!(paste.over.is_empty());
        let (mut to, _) = paste.with_sources.unwrap();
        to.apply(0, paste.edit).unwrap();
        assert_eq!(seq(&to).frame_rate(), FrameRate::FPS_24);
        let on_v1 = on(&to, "V1");
        assert_eq!(on_v1.len(), 2);
        let [title, shot] = [on_v1[0], on_v1[1]].map(|c| seq(&to).clip(c).unwrap());
        assert_eq!(title.timeline_end(), shot.timeline_start);
        assert_eq!(to.undo_label(), Some("Paste"));
        assert!(to.undo());
        assert_eq!(seq(&to).frame_rate(), FrameRate::FPS_25);
        assert!(to.undo() && !to.undo(), "one step");
    }

    #[test]
    fn titles_and_music_go_onto_the_frames_of_any_timeline() {
        let p = demo().project;
        let (_, _, music) = picks(&p);
        let from = titled();
        let to = |rate, copied: &CopiedClips| {
            let paste = copied.paste((&p, 2, seq(&p)), rate, How::Insert, secs(0));
            let paste = paste.unwrap();
            let (mut p, _) = paste.with_sources.unwrap_or((p.clone(), Vec::new()));
            let made = p.apply(0, paste.edit).unwrap().clips[0];
            (paste.new_rate, seq(&p).clip(made).unwrap().clone())
        };
        let (rate, title) = to(SETTLED, &copy(&from, &on(&from, "V1")));
        assert_eq!(rate, None);
        assert_eq!(title.duration, FrameRate::FPS_24.time_of_frame(93));
        // Placed first, they follow the browser's first clip, as new ones do.
        let copied = copy(&p, &[music]);
        let browser = Rate {
            browser: Some(FrameRate::FPS_30),
            ..OPEN
        };
        let empty = crate::demo::empty();
        let paste = copied.paste((&empty, 2, seq(&empty)), browser, How::Overwrite, secs(0));
        assert_eq!(paste.unwrap().new_rate, Some(FrameRate::FPS_30));
        let paste = copied.paste((&empty, 2, seq(&empty)), OPEN, How::Overwrite, secs(0));
        assert_eq!(paste.unwrap().new_rate, None);
    }

    #[test]
    fn a_duplicate_goes_right_after_and_moves_later_clips_only_without_room() {
        let mut p = demo().project;
        let (shot, over, _) = picks(&p);
        let start = seq(&p).clip(shot[0]).unwrap().timeline_start;
        let clipping = seq(&p).copy_clips(&shot).unwrap();
        let length = clipping.duration();
        let end = seq(&p).duration();
        let (edit, how) = duplicate(seq(&p), clipping, start);
        assert_eq!(how, How::Insert);
        let made = p.apply(0, edit).unwrap();
        assert_eq!(on(&p, "V1")[1], made.clips[0]);
        assert_eq!(
            seq(&p).clip(made.clips[0]).unwrap().timeline_start,
            start + length
        );
        assert!(seq(&p).duration() >= end);
        let b_roll = seq(&p).clip(over).unwrap().timeline_start;

        let last = on(&p, "V1").pop().unwrap();
        let last = seq(&p).linked(last);
        let before = seq(&p).clip(last[0]).unwrap().clone();
        let clipping = seq(&p).copy_clips(&last).unwrap();
        let (edit, how) = duplicate(seq(&p), clipping, before.timeline_start);
        assert_eq!(how, How::Overwrite);
        let made = p.apply(0, edit).unwrap();
        let made = seq(&p).clip(made.clips[0]).unwrap();
        assert_eq!(made.timeline_start, before.timeline_end());
        assert_eq!(seq(&p).clip(last[0]), Some(&before));
        assert_eq!(seq(&p).clip(over).unwrap().timeline_start, b_roll);
    }

    #[test]
    fn a_picture_and_its_sound_count_as_one() {
        let p = demo().project;
        let (shot, over, music) = picks(&p);
        let all = [over, shot[0], shot[1], music].map(|c| seq(&p).clip(c).unwrap());
        assert_eq!(shots(all.into_iter()).len(), 3);
    }
}
