//! What is wrong with the media and colors of a sequence: missing, unreadable or replaced
//! sources, colors Framecut can't convert or only guesses, and LUT files that are gone.
//!
//! [`Workspace::media_problems`] is asked before an export: a file that disappeared or was
//! replaced since the project was opened is noticed then, off the UI thread. Problems that
//! would make the export wrong block it; a guess is only said.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use fc_catalog::{ExportGate, FileStamp, Importer, SavedSource, SourceCheck, SourceIdentity};
use fc_color::{CubeError, CubeLut};
use fc_core::{ClipId, MediaId, Time};
use fc_timeline::{Edit, Project, Sequence, TrackKind};
use gpui::{Context, PathPromptOptions, Task, Window};

use crate::alerts::AlertKind;
use crate::imports::display_name;
use crate::media::SourceState;
use crate::workspace::{Workspace, one_step};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProblemKind {
    /// The source is missing, can't be read, or another file has taken its place.
    Source,
    /// Its colors can't be converted, or are only assumed.
    Color,
    /// The LUT file of a grade is missing or can't be used.
    Lut,
}

/// One thing wrong with what a sequence shows or plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProblem {
    pub kind: ProblemKind,
    /// The source; `None` for a LUT.
    pub media: Option<MediaId>,
    /// The first clip on the timeline it shows in.
    pub clip: ClipId,
    /// The file's name.
    pub name: String,
    /// The export would be wrong or fail: it must not start.
    pub blocks: bool,
    /// What is wrong and what to do, in a sentence or two.
    pub text: String,
}

/// What a sequence shows and plays, as far as files matter: muted tracks and generators don't.
#[derive(Debug, Default)]
struct Used {
    /// Sources in the order they first appear, each with its first clip and whether its
    /// picture is used.
    media: Vec<(MediaId, ClipId, bool)>,
    /// LUTs with the first clip each is on.
    luts: Vec<(PathBuf, ClipId)>,
}

fn used(seq: &Sequence) -> Used {
    let mut clips: Vec<(Time, TrackKind, &fc_timeline::Clip)> = seq
        .tracks()
        .filter(|t| !t.flags().muted)
        .flat_map(|t| t.clips().iter().map(|c| (c.timeline_start, t.kind(), c)))
        .collect();
    clips.sort_by_key(|(start, kind, _)| (*start, *kind == TrackKind::Audio));
    let mut out = Used::default();
    let mut at: HashMap<MediaId, usize> = HashMap::new();
    for (_, kind, clip) in clips {
        let picture = kind == TrackKind::Video;
        if !clip.is_generator() {
            let i = *at.entry(clip.media).or_insert_with(|| {
                out.media.push((clip.media, clip.id, false));
                out.media.len() - 1
            });
            out.media[i].2 |= picture;
        }
        if picture
            && let Some(lut) = lut_of(clip)
            && !out.luts.iter().any(|(p, _)| *p == lut)
        {
            out.luts.push((lut, clip.id));
        }
    }
    out
}

fn lut_of(clip: &fc_timeline::Clip) -> Option<PathBuf> {
    crate::grade::is_graded(clip)
        .then(|| crate::grade::clip_grade(clip).lut)
        .flatten()
}

/// Every LUT file the project's grades use, with the clips that use it (sequence and clip).
pub fn lut_users(project: &Project) -> BTreeMap<PathBuf, Vec<(usize, ClipId)>> {
    let mut out: BTreeMap<PathBuf, Vec<(usize, ClipId)>> = BTreeMap::new();
    for (i, seq) in project.sequences().iter().enumerate() {
        for clip in seq.tracks().flat_map(|t| t.clips()) {
            if let Some(lut) = lut_of(clip) {
                out.entry(lut).or_default().push((i, clip.id));
            }
        }
    }
    out
}

/// Why the LUT at `path` can't be used, as the rest of a sentence about it. Reads the file.
fn lut_problem(path: &Path) -> Option<&'static str> {
    match CubeLut::load(path) {
        Ok(CubeLut::ThreeD(_)) => None,
        Ok(CubeLut::OneD(_)) => Some("holds a 1D LUT, and Framecut uses 3D ones"),
        Err(CubeError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Some("is missing")
        }
        Err(CubeError::Io { .. }) => Some("can't be read"),
        Err(_) => Some("is not a .cube LUT"),
    }
}

/// What the source at `path` is now. Reads the file.
fn state_now(importer: &Importer, path: &Path, identity: Option<&SourceIdentity>) -> SourceState {
    let Some(identity) = identity else {
        return if path.is_file() {
            SourceState::Ready
        } else {
            SourceState::Missing
        };
    };
    match importer.check_source(path, identity) {
        SourceCheck::Same(_) | SourceCheck::Unverified(_) => SourceState::Ready,
        SourceCheck::Changed { differences, .. } => SourceState::Changed(differences),
        SourceCheck::Missing => SourceState::Missing,
        SourceCheck::Unreadable(e) => {
            log::warn!("cannot check {}: {e}", path.display());
            SourceState::Unreadable("it can't be opened".to_string())
        }
    }
}

/// A source to check, with what is known without reading it.
struct Look {
    media: MediaId,
    clip: ClipId,
    name: String,
    path: PathBuf,
    identity: Option<SourceIdentity>,
    /// Its file's size and time when it was read, if it is in use.
    stamp: Option<FileStamp>,
    state: SourceState,
    /// What is uncertain about its colors, and whether an export must stop for it.
    color: Option<(String, bool)>,
}

/// What was found, and the state of sources that were thought to be in order.
#[derive(Debug, Default)]
struct Found {
    problems: Vec<MediaProblem>,
    states: Vec<(MediaId, SourceState)>,
}

fn find(importer: &Importer, sources: Vec<Look>, luts: Vec<(PathBuf, ClipId)>) -> Found {
    let mut out = Vec::new();
    let mut states = Vec::new();
    for look in sources {
        let state = match look.state {
            // Its size and time say so in one look; only a file that differs is compared.
            SourceState::Ready
                if look.stamp.is_some() && FileStamp::read(&look.path).ok() == look.stamp =>
            {
                SourceState::Ready
            }
            SourceState::Ready => {
                let now = state_now(importer, &look.path, look.identity.as_ref());
                if now != SourceState::Ready {
                    states.push((look.media, now.clone()));
                }
                now
            }
            known => known,
        };
        // Nothing can be exported from it yet, and its colors aren't known.
        let text = match state {
            SourceState::Checking => Some(format!(
                "{} is still being read. Try again in a moment.",
                look.name
            )),
            _ => state.explanation(&look.name),
        };
        if let Some(text) = text {
            out.push(MediaProblem {
                kind: ProblemKind::Source,
                media: Some(look.media),
                clip: look.clip,
                name: look.name,
                blocks: true,
                text,
            });
        } else if let Some((text, blocks)) = look.color {
            out.push(MediaProblem {
                kind: ProblemKind::Color,
                media: Some(look.media),
                clip: look.clip,
                name: look.name,
                blocks,
                text,
            });
        }
    }
    for (path, clip) in luts {
        if let Some(why) = lut_problem(&path) {
            let name = display_name(&path);
            out.push(MediaProblem {
                kind: ProblemKind::Lut,
                media: None,
                clip,
                text: format!(
                    "The LUT {name} {why}, so its clips would look different. Choose the file \
                     again or remove it from their grades."
                ),
                name,
                blocks: true,
            });
        }
    }
    Found {
        problems: out,
        states,
    }
}

#[allow(
    dead_code,
    reason = "Deliver asks before an export (lane `deliver`), and offers the solution"
)]
impl Workspace {
    /// Everything wrong with the sources, colors and LUTs sequence `seq` uses now, in timeline
    /// order (LUTs last). Files are read off this thread; the answer is about the project as it
    /// was when asked.
    pub fn media_problems(&self, seq: usize, cx: &Context<Self>) -> Task<Vec<MediaProblem>> {
        let Some(sequence) = self.project.sequence(seq) else {
            return Task::ready(Vec::new());
        };
        let used = used(sequence);
        let looks: Vec<Look> = used
            .media
            .iter()
            .filter_map(|&(media, clip, picture)| {
                let m = self.project.media_ref(media)?;
                let item = self.media_item(media)?;
                let entry = self.library.catalog.get(media);
                let gate =
                    entry.map(|e| e.profile_diagnosis(self.library.profiles()).export_gate());
                Some(Look {
                    media,
                    clip,
                    name: item.name.clone(),
                    path: m.path.clone(),
                    identity: SavedSource::from_metadata(&m.metadata).identity,
                    stamp: entry.map(|e| e.original.stamp),
                    state: item.state.clone(),
                    color: item
                        .color
                        .as_ref()
                        .filter(|_| picture)
                        .map(|c| (c.text.clone(), gate == Some(ExportGate::Block))),
                })
            })
            .collect();
        let importer = self.library.importer().clone();
        let file = self.file.id();
        let looking = cx
            .background_executor()
            .spawn(async move { find(&importer, looks, used.luts) });
        cx.spawn(async move |this, cx| {
            let found = looking.await;
            if !found.states.is_empty() {
                // The browser says so too, and nothing plays from the wrong file any more.
                let _ = this.update(cx, |this, cx| {
                    if this.file.id() == file {
                        this.sources_failed(found.states, cx);
                    }
                });
            }
            found.problems
        })
    }

    /// Opens what solves `problem`: the relink review, the input profile dialog or the picker
    /// for its LUT.
    pub fn solve_problem(
        &mut self,
        problem: &MediaProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (problem.kind, problem.media) {
            (ProblemKind::Source, Some(media)) => {
                let state = self.media_item(media).map(|m| &m.state);
                let text = match state {
                    Some(s) if s.is_offline() => {
                        self.relink_source(media, window, cx);
                        return;
                    }
                    Some(SourceState::Checking) => "is still being read",
                    Some(_) => "can be used again",
                    None => "is not in the project any more",
                };
                self.show_message(format!("{} {text}", problem.name), false, cx);
            }
            (ProblemKind::Color, Some(media)) => {
                self.choose_profile_for(vec![media], window, cx);
            }
            _ => {
                let mut sequences = self.project.sequences().iter();
                let clip = sequences.find_map(|s| s.clip(problem.clip));
                let lut = clip.and_then(lut_of);
                if let Some(path) = lut {
                    self.replace_lut(path, cx);
                }
            }
        }
    }
}

impl Workspace {
    // ----- LUT files ------------------------------------------------------------------------

    /// Looks off this thread whether the LUT files of the project's grades are there, and
    /// shows an alert for the first that isn't. Asked when a project opens and when a LUT was
    /// chosen again.
    pub(crate) fn check_luts(&mut self, cx: &mut Context<Self>) {
        let users = lut_users(&self.project);
        if users.is_empty() {
            self.bin.missing_lut = None;
            if self.alerts.clear(AlertKind::MissingLut) {
                cx.notify();
            }
            return;
        }
        let looking = cx.background_executor().spawn(async move {
            users
                .into_iter()
                .find_map(|(path, clips)| Some((lut_problem(&path)?, path, clips.len())))
        });
        self.bin.lut_task = Some(cx.spawn(async move |this, cx| {
            let missing = looking.await;
            let _ = this.update(cx, |this, cx| {
                match missing {
                    Some((why, path, clips)) => {
                        this.alerts
                            .set(AlertKind::MissingLut, missing_lut_text(&path, why, clips));
                        this.bin.missing_lut = Some(path);
                    }
                    None => {
                        this.alerts.clear(AlertKind::MissingLut);
                        if this.bin.missing_lut.take().is_some() {
                            // It is there again: the pictures are drawn with it.
                            this.refresh_resolver(None);
                        }
                    }
                }
                cx.notify();
            });
        }));
    }

    /// The alert's action: chooses the missing LUT's file again.
    pub fn replace_missing_lut(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        match self.bin.missing_lut.clone() {
            Some(path) => self.replace_lut(path, cx),
            None => self.show_message("No LUT is missing", false, cx),
        }
    }

    /// Asks for the file to use for the LUT `old` on every clip that has it.
    fn replace_lut(&mut self, old: PathBuf, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use LUT".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(new) = paths.into_iter().next() else {
                return;
            };
            let target = new.clone();
            let problem = cx
                .background_executor()
                .spawn(async move { lut_problem(&target) })
                .await;
            let _ = this.update(cx, |this, cx| match problem {
                Some(why) => {
                    this.show_message(format!("{} {why}", display_name(&new)), true, cx);
                }
                None => this.use_lut_instead(&old, &new, cx),
            });
        })
        .detach();
    }

    fn use_lut_instead(&mut self, old: &Path, new: &Path, cx: &mut Context<Self>) {
        self.commit_title_draft(cx);
        let mut changed = 0;
        for (seq, edit) in lut_edits(&self.project, old, new) {
            match self.project.apply(seq, edit) {
                Ok(_) => changed += 1,
                Err(e) => {
                    self.show_message(format!("LUT not changed: {e}"), true, cx);
                    break;
                }
            }
        }
        if changed > 0 {
            self.after_project_change(cx);
            self.show_message(format!("Using the LUT {}", display_name(new)), false, cx);
        }
        self.check_luts(cx);
    }
}

fn missing_lut_text(path: &Path, why: &str, clips: usize) -> String {
    let name = display_name(path);
    match clips {
        1 => format!("The LUT {name} {why}, so 1 clip shows without it."),
        n => format!("The LUT {name} {why}, so {n} clips show without it."),
    }
}

/// One edit per sequence that puts the LUT `new` in place of `old` on every clip.
fn lut_edits(project: &Project, old: &Path, new: &Path) -> Vec<(usize, Edit)> {
    let users = lut_users(project).remove(old).unwrap_or_default();
    let sequences: HashSet<usize> = users.iter().map(|(s, _)| *s).collect();
    let mut sequences: Vec<usize> = sequences.into_iter().collect();
    sequences.sort_unstable();
    sequences
        .into_iter()
        .filter_map(|index| {
            let seq = project.sequence(index)?;
            let edits = users
                .iter()
                .filter(|(s, _)| *s == index)
                .filter_map(|(_, clip)| {
                    let clip = seq.clip(*clip)?;
                    let mut grade = crate::grade::clip_grade(clip);
                    grade.lut = Some(new.to_path_buf());
                    crate::grade::grade_edit(clip, &grade)
                })
                .collect();
            Some((index, one_step(edits)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{SampleClip, TempDir, importer, write_clip};
    use fc_timeline::TrackFlags;

    fn cube(path: &Path) {
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for i in 0..8 {
            text.push_str(&format!("{} {} {}\n", i & 1, (i >> 1) & 1, (i >> 2) & 1));
        }
        std::fs::write(path, text).unwrap();
    }

    fn with_lut(p: &mut Project, clip: ClipId, lut: &Path) {
        let c = p.sequence(0).unwrap().clip(clip).unwrap();
        let mut grade = crate::grade::clip_grade(c);
        grade.lut = Some(lut.to_path_buf());
        let edit = crate::grade::grade_edit(c, &grade).unwrap();
        p.apply(0, edit).unwrap();
    }

    /// One LUT on two clips is one undo step to replace, and its file is judged by content.
    #[test]
    fn a_missing_lut_is_named_and_replaced_everywhere() {
        let dir = TempDir::new("lut");
        let (old, new, not) = (
            dir.path().join("Old.cube"),
            dir.path().join("New.cube"),
            dir.path().join("Notes.txt"),
        );
        cube(&new);
        std::fs::write(&not, "hello").unwrap();
        assert_eq!(lut_problem(&new), None);
        assert_eq!(lut_problem(&old), Some("is missing"));
        assert_eq!(lut_problem(&not), Some("is not a .cube LUT"));

        let mut p = crate::demo::demo().project;
        let v1: Vec<ClipId> = {
            let seq = p.sequence(0).unwrap();
            let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
            v1.clips().iter().map(|c| c.id).collect()
        };
        with_lut(&mut p, v1[0], &old);
        with_lut(&mut p, v1[2], &old);
        assert_eq!(lut_users(&p)[&old].len(), 2);
        assert_eq!(used(p.sequence(0).unwrap()).luts, [(old.clone(), v1[0])]);

        let mut edits = lut_edits(&p, &old, &new);
        assert_eq!(edits.len(), 1);
        p.apply(0, edits.remove(0).1).unwrap();
        let users = lut_users(&p);
        assert!(!users.contains_key(&old) && users[&new].len() == 2);
        assert!(p.undo());
        assert_eq!(lut_users(&p)[&old].len(), 2, "one step");
        assert!(missing_lut_text(&old, "is missing", 2).contains("2 clips show"));
    }

    #[test]
    fn only_what_is_shown_or_played_counts() {
        let mut p = crate::demo::demo().project;
        let all = used(p.sequence(0).unwrap());
        // Five shots, two cutaways and the music, which has no picture on the timeline.
        assert_eq!(all.media.len(), 8);
        assert_eq!(all.media.iter().filter(|m| !m.2).count(), 1);
        let music = p.sequence(0).unwrap().tracks_of(TrackKind::Audio);
        let track = music.last().unwrap().id();
        let flags = TrackFlags {
            muted: true,
            ..TrackFlags::default()
        };
        p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
        assert_eq!(used(p.sequence(0).unwrap()).media.len(), 7);
    }

    /// Files are looked at when asked: one deleted or replaced after the project was opened is
    /// found, and it is said before its colors are.
    #[test]
    fn files_are_checked_when_asked() {
        let dir = TempDir::new("problems");
        let path = dir.path().join("Coast.mov");
        let sample = SampleClip {
            frames: 3,
            ..SampleClip::default()
        };
        write_clip(&path, &sample);
        let clip = importer().relink_clip(&path).unwrap();
        let mut p = Project::new();
        let id = p.add_media(&path);
        let look = |color| Look {
            media: id,
            clip: ClipId(1),
            name: "Coast".into(),
            path: path.clone(),
            identity: clip.original.identity().cloned(),
            stamp: Some(clip.original.stamp),
            state: SourceState::Ready,
            color,
        };
        let check = |color| find(&importer(), vec![look(color)], Vec::new()).problems;
        assert!(check(None).is_empty());
        let guess = check(Some(("Only assumed.".to_string(), false)));
        assert!(guess[0].kind == ProblemKind::Color && !guess[0].blocks);

        let other = SampleClip {
            frames: 7,
            rgb: [0.9, 0.1, 0.2],
            ..sample
        };
        write_clip(&path, &other);
        let replaced = check(Some(("Only assumed.".to_string(), false)));
        assert_eq!(replaced.len(), 1);
        assert!(replaced[0].kind == ProblemKind::Source && replaced[0].blocks);
        assert!(
            replaced[0].text.contains("Another file"),
            "{}",
            replaced[0].text
        );

        std::fs::remove_file(&path).unwrap();
        assert!(check(None)[0].text.contains("not where it was"));
        let found = find(&importer(), vec![look(None)], Vec::new());
        assert_eq!(found.states, [(id, SourceState::Missing)], "news");

        // Its colors aren't known yet, and an export has nothing to read it with.
        let reading = Look {
            state: SourceState::Checking,
            ..look(None)
        };
        let found = find(&importer(), vec![reading], Vec::new());
        assert!(found.states.is_empty() && found.problems[0].blocks);
        assert!(found.problems[0].text.contains("still being read"));
    }
}
