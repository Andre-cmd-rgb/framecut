//! The LUT files of the project's grades: noticing the ones that can't be used, and putting
//! another file in the place of one on every clip that has it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use fc_color::{CubeError, CubeLut};
use fc_core::ClipId;
use fc_timeline::{Edit, Project};
use gpui::{Context, PathPromptOptions, Window};

use crate::alerts::AlertKind;
use crate::imports::display_name;
use crate::workspace::{Workspace, one_step};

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
pub fn lut_problem(path: &Path) -> Option<&'static str> {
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

/// LUT files that can't be used, with why ([`lut_problem`]). Those that no grade uses any more
/// stay known: an undo can bring them back.
pub type BadLuts = BTreeMap<PathBuf, &'static str>;

/// The first of the `bad` LUTs that the project's grades use, why it can't be, and by how many
/// clips. Reads no file.
fn first_bad(bad: &BadLuts, project: &Project) -> Option<(PathBuf, &'static str, usize)> {
    if bad.is_empty() {
        return None;
    }
    let users = lut_users(project);
    let used = |(path, why): (&PathBuf, &&'static str)| {
        let clips = users.get(path)?.len();
        Some((path.clone(), *why, clips))
    };
    bad.iter().find_map(used)
}

impl Workspace {
    /// Looks off this thread whether the LUT files of the project's grades can be used, and
    /// shows an alert for the first that can't. Asked when a project opens, and when the user
    /// comes back to the window while one can't.
    pub(crate) fn check_luts(&mut self, cx: &mut Context<Self>) {
        let mut files: BTreeSet<PathBuf> = lut_users(&self.project).into_keys().collect();
        files.extend(self.bin.bad_luts.keys().cloned());
        if files.is_empty() {
            return;
        }
        let looking = cx.background_executor().spawn(async move {
            let problem = |path: PathBuf| lut_problem(&path).map(|why| (path, why));
            files.into_iter().filter_map(problem).collect::<BadLuts>()
        });
        self.bin.lut_task = Some(cx.spawn(async move |this, cx| {
            let bad = looking.await;
            let _ = this.update(cx, |this, cx| {
                let before = std::mem::replace(&mut this.bin.bad_luts, bad);
                if before
                    .keys()
                    .any(|path| !this.bin.bad_luts.contains_key(path))
                {
                    // It is there again: the pictures are drawn with it.
                    this.refresh_resolver(None);
                }
                this.follow_bad_luts(cx);
            });
        }));
    }

    /// Keeps the alert about a LUT that can't be used to what the project's grades use now.
    /// Called after every change to the project: it reads no file, and looks through the clips
    /// only while there is such a LUT.
    pub(crate) fn follow_bad_luts(&mut self, cx: &mut Context<Self>) {
        let changed = match first_bad(&self.bin.bad_luts, &self.project) {
            Some((path, why, clips)) => self
                .alerts
                .set(AlertKind::MissingLut, missing_lut_text(&path, why, clips)),
            None => self.alerts.clear(AlertKind::MissingLut),
        };
        if changed {
            cx.notify();
        }
    }

    /// The LUT `path` was just read and can be used: every clip that has it shows with it
    /// again. Returns whether it couldn't be used before.
    pub(crate) fn lut_was_read(&mut self, path: &Path, cx: &mut Context<Self>) -> bool {
        let back = self.bin.bad_luts.remove(path).is_some();
        if back {
            self.refresh_resolver(None);
            self.follow_bad_luts(cx);
        }
        back
    }

    /// The alert's action: chooses the missing LUT's file again.
    pub fn replace_missing_lut(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        match first_bad(&self.bin.bad_luts, &self.project) {
            Some((path, ..)) => self.replace_lut(path, cx),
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
            let chosen = chosen.await;
            let Ok(Some(paths)) = this.update(cx, |this, cx| this.picked(chosen, cx)) else {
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

    /// Puts `new`, which was just read and can be used, in the place of `old`. They are the
    /// same when the user put a missing file back.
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
        let back = self.lut_was_read(new, cx);
        if changed > 0 {
            self.after_project_change(cx);
        }
        if changed > 0 || back {
            self.show_message(format!("Using the LUT {}", display_name(new)), false, cx);
        }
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
    use crate::testing::TempDir;
    use fc_playback::grade::GradeParams;
    use fc_timeline::TrackKind;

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

    /// The alert is about grades as they are now: it goes with the last one that uses the
    /// file, comes back with an undo, and makes room for the next file. No file is read.
    #[test]
    fn the_alert_goes_with_the_last_grade_that_uses_the_file() {
        let (a, b) = (PathBuf::from("/luts/A.cube"), PathBuf::from("/luts/B.cube"));
        let mut p = crate::demo::demo().project;
        let clips: Vec<ClipId> = {
            let seq = p.sequence(0).unwrap();
            let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
            v1.clips().iter().map(|c| c.id).collect()
        };
        with_lut(&mut p, clips[0], &a);
        with_lut(&mut p, clips[1], &a);
        with_lut(&mut p, clips[2], &b);
        assert_eq!(first_bad(&BadLuts::new(), &p), None);
        let bad = BadLuts::from([(a.clone(), "is missing"), (b.clone(), "can't be read")]);
        assert_eq!(first_bad(&bad, &p), Some((a.clone(), "is missing", 2)));

        // One clip's grade is reset, the other clip is deleted.
        let clip = p.sequence(0).unwrap().clip(clips[0]).unwrap();
        let reset = crate::grade::grade_edit(clip, &GradeParams::default()).unwrap();
        p.apply(0, reset).unwrap();
        assert_eq!(first_bad(&bad, &p), Some((a.clone(), "is missing", 1)));
        let delete = Edit::Delete {
            clips: vec![clips[1]],
            with_linked: false,
        };
        p.apply(0, delete).unwrap();
        assert_eq!(first_bad(&bad, &p), Some((b, "can't be read", 1)));
        assert!(p.undo());
        assert_eq!(first_bad(&bad, &p), Some((a, "is missing", 1)));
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

        let mut edits = lut_edits(&p, &old, &new);
        assert_eq!(edits.len(), 1);
        p.apply(0, edits.remove(0).1).unwrap();
        let users = lut_users(&p);
        assert!(!users.contains_key(&old) && users[&new].len() == 2);
        assert!(p.undo());
        assert_eq!(lut_users(&p)[&old].len(), 2, "one step");
        assert!(missing_lut_text(&old, "is missing", 2).contains("2 clips show"));
    }
}
