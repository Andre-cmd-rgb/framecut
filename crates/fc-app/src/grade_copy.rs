//! Copying a clip's grade onto other clips, on the timeline and on the Color page's strip.
//!
//! What is copied is the grade operation as the clip stores it, so fields a newer build added
//! to it come along. The input profile stays behind: it says how a file was recorded, and
//! belongs to the media, not to the look. A paste or a reset changes every selected video clip
//! as one undo step; without one selected, the shot the Color page grades.

use fc_core::{ClipId, TrackId};
use fc_playback::grade::{GRADE_KIND, GradeParams};
use fc_timeline::{Clip, Edit, Operation, Sequence, Track, TrackKind};
use gpui::{Context, Window};

use crate::commands::{self, command_for};
use crate::grade::{grade_edit, is_graded};
use crate::names::{list, track_label};
use crate::notice::Notice;
use crate::ui::menu::{MenuItem, MenuRow};
use crate::workspace::{Page, Workspace, one_step};

/// A grade to paste, and the clip it came from as messages name it. It outlives the project it
/// was copied in: a grade names nothing of its project, only its LUT's file.
#[derive(Debug, Clone, PartialEq)]
pub struct CopiedGrade {
    grade: Operation,
    from: String,
    /// That project ([`crate::project_file::ProjectFile::id`]).
    project: u64,
}

impl CopiedGrade {
    /// The grade in effect on `clip` (the last one), if it has one.
    fn of(clip: &Clip, name: String, project: u64) -> Option<CopiedGrade> {
        let grade = clip.operations.iter().rfind(|o| o.kind == GRADE_KIND)?;
        Some(CopiedGrade {
            grade: grade.clone(),
            from: name,
            project,
        })
    }

    /// The edit that gives `clip` this grade in place of its own, or `None` if it has it.
    fn edit(&self, clip: &Clip) -> Option<Edit> {
        let mut operations = clip.operations.to_vec();
        let mut grade = self.grade.clone();
        match operations.iter().rposition(|o| o.kind == GRADE_KIND) {
            Some(i) => {
                grade.id = operations[i].id;
                operations[i] = grade;
            }
            None => {
                grade.id = operations.iter().map(|o| o.id).max().map_or(1, |m| m + 1);
                operations.push(grade);
            }
        }
        (operations != clip.operations).then_some(Edit::SetOperations {
            clip: clip.id,
            operations,
        })
    }
}

/// The clips a grade is pasted onto or reset on.
#[derive(Debug, Default, PartialEq)]
struct Targets {
    clips: Vec<ClipId>,
    /// Tracks that hold more of them, but are locked.
    locked: Vec<TrackId>,
}

impl Targets {
    /// The video clips of `selected`, else `current` (what the Color page grades).
    fn new(seq: &Sequence, selected: &[ClipId], current: Option<ClipId>) -> Targets {
        let mut targets = Targets::default();
        let mut add = |track: &Track, clip: &Clip| {
            // Titles and colors are drawn over the graded picture, never graded.
            if track.kind() != TrackKind::Video || clip.is_generator() {
                return false;
            }
            if !track.flags().locked {
                targets.clips.push(clip.id);
            } else if !targets.locked.contains(&track.id()) {
                targets.locked.push(track.id());
            }
            true
        };
        let mut any = false;
        for (track, clip) in seq.clips_of(selected) {
            any |= add(track, clip);
        }
        if let Some(id) = current.filter(|_| !any) {
            for (track, clip) in seq.clips_of(&[id]) {
                add(track, clip);
            }
        }
        targets
    }

    fn is_empty(&self) -> bool {
        self.clips.is_empty() && self.locked.is_empty()
    }

    fn clips<'a>(&self, seq: &'a Sequence) -> impl Iterator<Item = &'a Clip> {
        seq.clips_of(&self.clips).into_iter().map(|(_, c)| c)
    }

    /// Those of them that `edit` changes, and its edits.
    fn changed<'a>(
        &self,
        seq: &'a Sequence,
        edit: impl Fn(&Clip) -> Option<Edit>,
    ) -> (Vec<&'a Clip>, Vec<Edit>) {
        let changes = self.clips(seq).filter_map(|c| Some((c, edit(c)?)));
        changes.unzip()
    }

    /// `V1 is locked`, `V1 and V3 are locked`; `None` when none is.
    fn locked_text(&self, seq: &Sequence) -> Option<String> {
        let labels: Vec<String> = self.locked.iter().map(|t| track_label(seq, *t)).collect();
        match labels.len() {
            0 => None,
            1 => Some(format!("{} is locked", list(&labels))),
            _ => Some(format!("{} are locked", list(&labels))),
        }
    }
}

impl Workspace {
    /// What pasting or resetting a grade changes now.
    fn grade_targets(&self) -> Targets {
        Targets::new(self.sequence(), self.selection.clips(), self.grade_target())
    }

    /// The clip a grade is copied from: the one the Color inspector shows.
    fn grade_source(&self) -> Option<&Clip> {
        self.sequence().clip(self.grade_target()?)
    }

    pub fn copy_grade(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.grade_source() else {
            let text = match self.page {
                Page::Color => "Move the playhead over a video clip to copy its grade",
                _ => "Select a video clip to copy its grade",
            };
            self.show_message(text, true, cx);
            return;
        };
        let name = self.clip_name(clip);
        match CopiedGrade::of(clip, name.clone(), self.file.id()) {
            Some(grade) => {
                self.copied_grade = Some(grade);
                self.show_message(format!("Copied the grade of {name}"), false, cx);
            }
            None => self.show_message(format!("{name} has no grade to copy"), true, cx),
        }
    }

    /// Gives every selected video clip, else the shot being graded, the copied grade.
    pub fn paste_grade(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(copied) = self.copied_grade.clone() else {
            let keys = command_for::<commands::CopyGrade>()
                .and_then(|c| commands::shortcut(c, self.is_mac(cx)))
                .unwrap_or_default();
            let text = format!("No grade is copied. Copy one from a graded clip ({keys})");
            self.show_message(text, true, cx);
            return;
        };
        let pasted = self.change_grades(
            "Paste grade",
            |clip| copied.edit(clip),
            &format!("Pasted the grade of {} onto", copied.from),
            |n| match n {
                1 => "already has this grade",
                _ => "already have this grade",
            },
            cx,
        );
        if pasted && self.file.id() != copied.project {
            self.check_luts(cx);
        }
    }

    /// Takes the grade off every selected video clip, else the shot being graded.
    pub fn reset_grade(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.change_grades(
            "Reset grade",
            |clip| grade_edit(clip, &GradeParams::default()),
            "Reset the grade of",
            |n| match n {
                1 => "has no grade to reset",
                _ => "have no grade to reset",
            },
            cx,
        );
    }

    /// Changes the grade of the clips meant as one undo step called `label` and says what was
    /// done: `done` before what the clips are called, or `unchanged` after it when `edit`
    /// changes none. Returns whether it changed any.
    fn change_grades(
        &mut self,
        label: &'static str,
        edit: impl Fn(&Clip) -> Option<Edit>,
        done: &str,
        unchanged: impl Fn(usize) -> &'static str,
        cx: &mut Context<Self>,
    ) -> bool {
        let targets = self.grade_targets();
        let seq = self.sequence();
        let locked = targets.locked_text(seq);
        if targets.clips.is_empty() {
            let text = match locked {
                Some(locked) => format!("{locked}. Unlock to change its grades"),
                None if self.selection.clips().is_empty() => match self.page {
                    Page::Color => "Move the playhead over a video clip to grade it".into(),
                    _ => "Select the video clips to grade".into(),
                },
                None => "Only video clips have a grade, not titles, colors or sound".into(),
            };
            self.show_message(text, true, cx);
            return false;
        }
        let left_alone = locked.map_or(String::new(), |l| format!("; {l} and left as before"));
        let (changed, edits) = targets.changed(seq, edit);
        let Some(step) = one_step(edits) else {
            if self.held_keys.holds::<commands::PasteGrade>() {
                return false;
            }
            let all: Vec<&Clip> = targets.clips(seq).collect();
            let text = format!("{} {}{left_alone}", self.called(&all), unchanged(all.len()));
            self.show_message(text, false, cx);
            return false;
        };
        let text = format!("{done} {}{left_alone}", self.called(&changed));
        // Comparing with the ungraded picture would hide the change.
        self.set_grade_bypass(false);
        let done = self.apply_edit_as(Some(label), step, cx).is_some();
        if done {
            let notice = Notice::info(text).with_action("Undo", Workspace::undo);
            self.show_notice(notice, cx);
        }
        done
    }

    /// One clip by its name, several by their number.
    fn called(&self, clips: &[&Clip]) -> String {
        match clips {
            [one] => self.clip_name(one),
            many => format!("{} clips", many.len()),
        }
    }

    /// The rows about grades in a clip's or a shot's menu.
    pub(crate) fn grade_menu_rows(&self, mac: bool) -> Vec<MenuRow> {
        let row = |label: &'static str, cmd, why: Option<&'static str>| {
            let item = MenuItem::command(label, cmd, mac);
            MenuRow::Item(match why {
                Some(why) => item.disabled(why),
                None => item,
            })
        };
        const NOT_VIDEO: &str = "Only video clips have a grade";
        let targets = self.grade_targets();
        let source = self.grade_source();
        let seq = self.sequence();
        let any_graded = targets.clips(seq).any(is_graded);
        let locked = targets.clips.is_empty().then_some("The track is locked");
        vec![
            row(
                "Copy grade",
                command_for::<commands::CopyGrade>(),
                match source {
                    None => Some(NOT_VIDEO),
                    Some(clip) => (!is_graded(clip)).then_some("This clip has no grade to copy"),
                },
            ),
            row(
                "Paste grade",
                command_for::<commands::PasteGrade>(),
                if targets.is_empty() {
                    Some(NOT_VIDEO)
                } else if self.copied_grade.is_none() {
                    Some("Copy the grade of another clip first")
                } else {
                    locked
                },
            ),
            row(
                "Reset grade",
                command_for::<commands::ResetGrade>(),
                if targets.is_empty() {
                    Some(NOT_VIDEO)
                } else {
                    locked.or((!any_graded).then_some("There is no grade to reset"))
                },
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::demo;
    use crate::grade::clip_grade;
    use fc_core::Time;
    use fc_playback::grade::GRADE_VERSION;
    use fc_timeline::{Generator, Placement, Project, TrackFlags, TrackKind};
    use serde_json::json;

    fn seq(p: &Project) -> &Sequence {
        p.sequence(0).unwrap()
    }

    /// The clips of track `n` of `kind`, and the track.
    fn track(p: &Project, kind: TrackKind, n: usize) -> (TrackId, Vec<ClipId>) {
        let t = seq(p).tracks_of(kind).nth(n).unwrap();
        (t.id(), t.clips().iter().map(|c| c.id).collect())
    }

    fn set(p: &mut Project, clip: ClipId, operations: Vec<Operation>) {
        p.apply(0, Edit::SetOperations { clip, operations })
            .unwrap();
    }

    fn operations(p: &Project, clip: ClipId) -> Vec<Operation> {
        seq(p).clip(clip).unwrap().operations.to_vec()
    }

    fn lock(p: &mut Project, track: TrackId) {
        let flags = TrackFlags {
            locked: true,
            ..Default::default()
        };
        p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
    }

    /// The demo with a grade on the first shot, written by a newer build, and that grade.
    fn graded() -> (Project, Vec<ClipId>, CopiedGrade) {
        let mut p = demo().project;
        let (_, shots) = track(&p, TrackKind::Video, 0);
        let params = json!({ "exposure": 1.5, "contrast": 1.2, "highlights": 0.3 });
        let grade = Operation::new(7, GRADE_KIND, GRADE_VERSION, params);
        set(&mut p, shots[0], vec![grade]);
        let from = seq(&p).clip(shots[0]).unwrap();
        let copied = CopiedGrade::of(from, "Arrival".into(), 1).unwrap();
        (p, shots, copied)
    }

    #[test]
    fn a_grade_goes_onto_every_selected_clip_as_one_step() {
        let (mut p, shots, copied) = graded();
        // One clip has other effects around a grade of its own, one has none.
        let blur = Operation::new(3, "future.blur", 2, json!({ "radius": 2.5 }));
        let own = Operation::new(4, GRADE_KIND, GRADE_VERSION, json!({ "tint": 0.5 }));
        let grain = Operation::new(9, "future.grain", 1, json!({}));
        set(
            &mut p,
            shots[1],
            vec![blur.clone(), own.clone(), grain.clone()],
        );
        let before = p.clone();

        let targets = Targets::new(seq(&p), &shots[1..], None);
        assert_eq!(targets.clips, shots[1..]);
        let (changed, edits) = targets.changed(seq(&p), |c| copied.edit(c));
        assert_eq!(changed.len(), shots.len() - 1);
        p.apply(0, one_step(edits).unwrap()).unwrap();

        // The other effects stay where they are; the grade is the whole one that was copied.
        let there = operations(&p, shots[1]);
        assert_eq!([&there[0], &there[2]], [&blur, &grain]);
        assert_eq!((there[1].id, &there[1].params), (4, &copied.grade.params));
        for id in &shots {
            let clip = seq(&p).clip(*id).unwrap();
            assert_eq!(clip_grade(clip).exposure, 1.5);
            assert_eq!(
                clip_grade(clip).tint,
                0.0,
                "nothing of the old grade is left"
            );
            assert!(
                clip.operations
                    .iter()
                    .any(|o| o.params["highlights"] == 0.3)
            );
        }
        // Once more changes nothing.
        assert!(targets.changed(seq(&p), |c| copied.edit(c)).1.is_empty());
        // One undo takes it off all of them.
        assert!(p.undo());
        assert_eq!(seq(&p), seq(&before));
    }

    #[test]
    fn a_reset_takes_the_grade_off_every_clip_and_leaves_the_rest() {
        let (mut p, shots, copied) = graded();
        let blur = Operation::new(3, "future.blur", 2, json!({}));
        set(&mut p, shots[1], vec![blur.clone(), copied.grade.clone()]);
        let targets = Targets::new(seq(&p), &shots, None);
        let reset = |c: &Clip| grade_edit(c, &GradeParams::default());
        let (_, edits) = targets.changed(seq(&p), reset);
        // Only the two that have one.
        assert_eq!(edits.len(), 2);
        p.apply(0, one_step(edits).unwrap()).unwrap();
        assert!(!shots.iter().any(|id| is_graded(seq(&p).clip(*id).unwrap())));
        assert_eq!(operations(&p, shots[1]), [blur]);
        assert!(targets.changed(seq(&p), reset).1.is_empty());
    }

    #[test]
    fn an_ungraded_clip_has_nothing_to_copy() {
        let (p, shots, _) = graded();
        let clip = seq(&p).clip(shots[1]).unwrap();
        assert_eq!(CopiedGrade::of(clip, "Market".into(), 1), None);
    }

    #[test]
    fn only_video_clips_on_open_tracks_are_graded() {
        let (mut p, shots, _) = graded();
        let (v2, over) = track(&p, TrackKind::Video, 1);
        let (_, sound) = track(&p, TrackKind::Audio, 0);
        let title = p
            .apply(
                0,
                Edit::PlaceGenerator {
                    tracks: vec![v2],
                    placement: Placement::Append,
                    generator: Generator::solid_color([0.0; 3]),
                    duration: Time::from_secs_int(2),
                },
            )
            .unwrap()
            .clips[0];

        // The linked sound of a selected shot is selected too.
        let selected = [sound[0], shots[0], title, over[0]];
        let targets = Targets::new(seq(&p), &selected, Some(shots[2]));
        assert_eq!(targets.clips, [shots[0], over[0]]);
        assert_eq!(targets.locked_text(seq(&p)), None);

        // Nothing to grade is selected: the shot the Color page is on, if it is.
        let none = [sound[0], title];
        assert_eq!(
            Targets::new(seq(&p), &none, Some(shots[2])).clips,
            [shots[2]]
        );
        assert!(Targets::new(seq(&p), &none, None).is_empty());

        // A locked track's clips stay as they are, and the message says which track it is.
        lock(&mut p, v2);
        let targets = Targets::new(seq(&p), &selected, Some(shots[2]));
        assert_eq!(targets.clips, [shots[0]]);
        assert_eq!(
            targets.locked_text(seq(&p)).as_deref(),
            Some("V2 is locked")
        );
        let (v1, _) = track(&p, TrackKind::Video, 0);
        lock(&mut p, v1);
        let targets = Targets::new(seq(&p), &selected, Some(shots[2]));
        assert!(targets.clips.is_empty() && !targets.is_empty());
        assert_eq!(
            targets.locked_text(seq(&p)).as_deref(),
            Some("V1 and V2 are locked")
        );
    }
}
