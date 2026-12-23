//! The Color inspector's model: a clip's grade as slider values, saved on the clip as one
//! versioned `framecut.grade` operation (see `fc_playback::grade`).
//!
//! A slider drag changes only live values, which the viewer previews by regrading the frame on
//! screen; releasing the slider applies one [`Edit::SetOperations`], so each drag is one undo
//! step. Other operations on the clip, including ones this build does not know, keep their
//! order and contents, and so do fields of the grade a newer build added.

use fc_core::ClipId;
use fc_playback::grade::{GRADE_KIND, GRADE_VERSION, GradeParams};
use fc_timeline::{Clip, Edit, Operation, Project, Sequence};
use serde_json::Value;

/// One slider of the grade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GradeField {
    Exposure,
    Temperature,
    Tint,
    Contrast,
    Saturation,
    LutStrength,
}

impl GradeField {
    pub const BALANCE: [GradeField; 3] = [
        GradeField::Exposure,
        GradeField::Temperature,
        GradeField::Tint,
    ];
    pub const LOOK: [GradeField; 2] = [GradeField::Contrast, GradeField::Saturation];

    pub fn label(self) -> &'static str {
        match self {
            GradeField::Exposure => "Exposure",
            GradeField::Temperature => "Temperature",
            GradeField::Tint => "Tint",
            GradeField::Contrast => "Contrast",
            GradeField::Saturation => "Saturation",
            GradeField::LutStrength => "Strength",
        }
    }

    /// Slider range.
    pub fn range(self) -> (f64, f64) {
        match self {
            GradeField::Exposure => (-4.0, 4.0),
            GradeField::Temperature | GradeField::Tint => (-1.0, 1.0),
            GradeField::Contrast => (0.5, 1.5),
            GradeField::Saturation => (0.0, 2.0),
            GradeField::LutStrength => (0.0, 1.0),
        }
    }

    pub fn get(self, p: &GradeParams) -> f64 {
        match self {
            GradeField::Exposure => p.exposure,
            GradeField::Temperature => p.temperature,
            GradeField::Tint => p.tint,
            GradeField::Contrast => p.contrast,
            GradeField::Saturation => p.saturation,
            GradeField::LutStrength => p.lut_strength,
        }
    }

    pub fn set(self, p: &mut GradeParams, value: f64) {
        let (lo, hi) = self.range();
        let v = if value.is_finite() {
            value.clamp(lo, hi)
        } else {
            self.neutral()
        };
        match self {
            GradeField::Exposure => p.exposure = v,
            GradeField::Temperature => p.temperature = v,
            GradeField::Tint => p.tint = v,
            GradeField::Contrast => p.contrast = v,
            GradeField::Saturation => p.saturation = v,
            GradeField::LutStrength => p.lut_strength = v,
        }
    }

    /// The value that changes nothing.
    pub fn neutral(self) -> f64 {
        self.get(&GradeParams::default())
    }

    /// Where `value` sits on the slider, 0 to 1.
    pub fn fraction(self, value: f64) -> f32 {
        let (lo, hi) = self.range();
        ((value - lo) / (hi - lo)).clamp(0.0, 1.0) as f32
    }

    /// The value at slider position `fraction`, in steps of 0.01 (so saved values stay
    /// readable), snapping to neutral within 1.5% of the slider.
    pub fn value_at(self, fraction: f64) -> f64 {
        let (lo, hi) = self.range();
        let f = fraction.clamp(0.0, 1.0);
        let neutral = self.neutral();
        if (f - f64::from(self.fraction(neutral))).abs() < 0.015 {
            return neutral;
        }
        ((lo + f * (hi - lo)) * 100.0).round() / 100.0
    }

    /// The value as the inspector shows it.
    pub fn display(self, value: f64) -> String {
        match self {
            GradeField::Exposure => signed(value, 2),
            GradeField::Temperature | GradeField::Tint => signed(value * 100.0, 0),
            GradeField::Contrast | GradeField::Saturation | GradeField::LutStrength => {
                format!("{:.0}%", value * 100.0)
            }
        }
    }
}

impl GradeField {
    /// A typed value, read the way [`GradeField::display`] writes it: exposure in stops,
    /// temperature and tint in hundredths, the rest in percent.
    pub fn parse_display(self, text: &str) -> Option<f64> {
        let v = crate::ui::value_field::parse_number(text)?;
        Some(match self {
            GradeField::Exposure => v,
            _ => v / 100.0,
        })
    }
}

fn signed(v: f64, decimals: usize) -> String {
    let v = if v.abs() < 0.5 * 10f64.powi(-(decimals as i32)) {
        0.0
    } else {
        v
    };
    if v > 0.0 {
        format!("+{v:.decimals$}")
    } else if v < 0.0 {
        format!("\u{2212}{:.decimals$}", -v)
    } else {
        format!("{:.decimals$}", 0.0)
    }
}

/// How a LUT reads the picture (`GradeParams::lut_input`).
pub const LUT_INPUT_LOG: &str = "log";
pub const LUT_INPUT_DISPLAY: &str = "display";

/// The grade saved on `clip`, or the neutral grade.
pub fn clip_grade(clip: &Clip) -> GradeParams {
    GradeParams::from_operations(&clip.operations).unwrap_or_default()
}

/// Whether `clip` carries a grade. Cheap enough to ask on every redraw: a neutral grade has no
/// operation ([`with_grade`] removes it), so this reads no parameters.
pub fn is_graded(clip: &Clip) -> bool {
    clip.operations.iter().any(|o| o.kind == GRADE_KIND)
}

/// `ops` with the grade set to `grade`: the grade operation in effect (the last one) is
/// updated in place, keeping its id and any fields this build does not know; a neutral grade
/// removes it; a first grade is added with a new id.
pub fn with_grade(ops: &[Operation], grade: &GradeParams) -> Vec<Operation> {
    let neutral = *grade == GradeParams::default();
    let current = ops.iter().rposition(|o| o.kind == GRADE_KIND);
    let mut out = ops.to_vec();
    match (current, neutral) {
        (Some(i), true) => {
            out.remove(i);
        }
        (Some(i), false) => {
            let known = serde_json::to_value(grade).expect("grade params serialize");
            let op = &mut out[i];
            match (&mut op.params, known) {
                (Value::Object(old), Value::Object(new)) => old.extend(new),
                (params, known) => *params = known,
            }
            op.version = op.version.max(GRADE_VERSION);
        }
        (None, true) => {}
        (None, false) => {
            let id = ops.iter().map(|o| o.id).max().map_or(1, |m| m + 1);
            out.push(grade.to_operation(id));
        }
    }
    out
}

/// The edit that gives `clip` the grade `grade`, or `None` if it already has it.
pub fn grade_edit(clip: &Clip, grade: &GradeParams) -> Option<Edit> {
    let operations = with_grade(&clip.operations, grade);
    (operations != clip.operations).then_some(Edit::SetOperations {
        clip: clip.id,
        operations,
    })
}

/// `project`'s sequence `seq` with every grade left out, for comparing against the source.
/// Works on a copy; the project is not changed.
pub fn without_grades(project: &Project, seq: usize) -> Option<Sequence> {
    let graded: Vec<(ClipId, Vec<Operation>)> = project
        .sequence(seq)?
        .tracks()
        .flat_map(|t| t.clips())
        .filter(|c| c.operations.iter().any(|o| o.kind == GRADE_KIND))
        .map(|c| {
            let ops = c
                .operations
                .iter()
                .filter(|o| o.kind != GRADE_KIND)
                .cloned()
                .collect();
            (c.id, ops)
        })
        .collect();
    if graded.is_empty() {
        return project.sequence(seq).cloned();
    }
    let mut copy = project.clone();
    for (clip, operations) in graded {
        // Locked tracks refuse edits; their clips keep their grade in the comparison.
        let _ = copy.apply(seq, Edit::SetOperations { clip, operations });
    }
    copy.sequence(seq).cloned()
}

/// A slider being dragged.
#[derive(Debug, Clone, PartialEq)]
pub struct GradeDrag {
    pub clip: ClipId,
    pub field: GradeField,
    /// The live grade: shown in the inspector and previewed in the viewer.
    pub live: GradeParams,
}

/// The inspector's grade state between renders.
#[derive(Debug, Default)]
pub struct GradeEditor {
    pub drag: Option<GradeDrag>,
    /// Show the picture without its grade (before / after).
    pub bypass: bool,
}

impl GradeEditor {
    /// Starts dragging `field` of `clip`'s grade at slider position `fraction`.
    pub fn begin(&mut self, clip: &Clip, field: GradeField, fraction: f64) -> &GradeParams {
        let mut live = clip_grade(clip);
        field.set(&mut live, field.value_at(fraction));
        self.drag = Some(GradeDrag {
            clip: clip.id,
            field,
            live,
        });
        &self.drag.as_ref().expect("just set").live
    }

    /// Starts changing `field` of `clip`'s grade from `value` (a value field's scrub).
    pub fn begin_at(&mut self, clip: &Clip, field: GradeField, value: f64) {
        let mut live = clip_grade(clip);
        field.set(&mut live, value);
        self.drag = Some(GradeDrag {
            clip: clip.id,
            field,
            live,
        });
    }

    /// Sets the dragged field to `value`. Returns whether it changed.
    pub fn set_live(&mut self, value: f64) -> bool {
        let Some(d) = self.drag.as_mut() else {
            return false;
        };
        let before = d.field.get(&d.live);
        d.field.set(&mut d.live, value);
        d.field.get(&d.live) != before
    }

    /// Moves the dragged slider. Returns the new live grade if it changed.
    pub fn drag_to(&mut self, fraction: f64) -> Option<&GradeParams> {
        let d = self.drag.as_mut()?;
        let before = d.field.get(&d.live);
        let value = d.field.value_at(fraction);
        if value == before {
            return None;
        }
        d.field.set(&mut d.live, value);
        Some(&d.live)
    }

    /// Ends the drag: the edit to apply (one undo step), or `None` if nothing changed or the
    /// clip is gone.
    pub fn finish(&mut self, seq: &Sequence) -> Option<Edit> {
        let d = self.drag.take()?;
        grade_edit(seq.clip(d.clip)?, &d.live)
    }

    /// The grade to show for `clip`: the live one while its slider is dragged.
    pub fn shown(&self, clip: &Clip) -> GradeParams {
        match &self.drag {
            Some(d) if d.clip == clip.id => d.live.clone(),
            _ => clip_grade(clip),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{FrameRate, Time};
    use fc_timeline::{NewClip, TrackKind};
    use std::path::PathBuf;

    /// A project with one graded-nothing clip that carries an operation from a newer build.
    fn project() -> (Project, ClipId) {
        let mut p = Project::new();
        let media = p.add_media("a.mov");
        p.media_mut(media).unwrap().duration = Some(Time::from_secs_int(10));
        let seq = p.add_sequence("S", FrameRate::FPS_24);
        let v = p
            .apply(
                seq,
                Edit::AddTrack {
                    kind: TrackKind::Video,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        let created = p
            .apply(
                seq,
                Edit::Append {
                    tracks: vec![v],
                    clip: NewClip::new(media, Time::ZERO, Time::from_secs_int(4)),
                },
            )
            .unwrap();
        let clip = created.clips[0];
        let future = Operation::new(5, "future.blur", 3, serde_json::json!({ "radius": 2.5 }));
        p.apply(
            seq,
            Edit::SetOperations {
                clip,
                operations: vec![future],
            },
        )
        .unwrap();
        (p, clip)
    }

    fn clip(p: &Project, id: ClipId) -> &Clip {
        p.sequence(0).unwrap().clip(id).unwrap()
    }

    fn undo_depth(p: &Project) -> usize {
        let mut copy = p.clone();
        let mut n = 0;
        while copy.undo() {
            n += 1;
        }
        n
    }

    #[test]
    fn a_drag_is_one_undo_step_and_round_trips_through_the_clip() {
        let (mut p, id) = project();
        let mut editor = GradeEditor::default();
        let steps_before = undo_depth(&p);

        // Drag exposure through several positions; the project does not change meanwhile.
        let field = GradeField::Exposure;
        editor.begin(clip(&p, id), field, 0.5);
        for f in [0.55, 0.6, 0.65, 0.625] {
            editor.drag_to(f);
        }
        assert_eq!(clip_grade(clip(&p, id)), GradeParams::default());
        let live = editor.shown(clip(&p, id));
        assert_eq!(live.exposure, 1.0);

        let edit = editor.finish(p.sequence(0).unwrap()).expect("changed");
        assert!(editor.drag.is_none());
        p.apply(0, edit).unwrap();
        assert_eq!(undo_depth(&p), steps_before + 1);

        // Back out of the clip, through the inspector model, equal to what was dragged.
        let saved = clip(&p, id);
        assert_eq!(clip_grade(saved), live);
        assert_eq!(editor.shown(saved), live);
        // The newer build's operation is untouched and stays first.
        assert_eq!(saved.operations.len(), 2);
        assert_eq!(saved.operations[0].kind, "future.blur");
        assert_eq!(saved.operations[1].kind, GRADE_KIND);
        assert_eq!(saved.operations[1].id, 6);

        // Survives a save and load.
        let loaded = Project::from_json(&p.to_json().unwrap()).unwrap();
        assert_eq!(clip_grade(clip(&loaded, id)), live);

        // A second drag updates the same operation; undo restores the first grade.
        editor.begin(clip(&p, id), GradeField::Saturation, 0.25);
        let edit = editor.finish(p.sequence(0).unwrap()).unwrap();
        p.apply(0, edit).unwrap();
        let g = clip_grade(clip(&p, id));
        assert_eq!((g.exposure, g.saturation), (1.0, 0.5));
        assert_eq!(clip(&p, id).operations[1].id, 6);
        assert!(p.undo());
        assert_eq!(clip_grade(clip(&p, id)), live);
    }

    #[test]
    fn a_drag_back_to_where_it_started_changes_nothing() {
        let (p, id) = project();
        let mut editor = GradeEditor::default();
        editor.begin(clip(&p, id), GradeField::Tint, 0.9);
        editor.drag_to(0.5);
        assert!(editor.finish(p.sequence(0).unwrap()).is_none());
    }

    #[test]
    fn neutral_removes_the_grade_and_unknown_fields_survive_updates() {
        let (mut p, id) = project();
        let lut = GradeParams {
            lut: Some(PathBuf::from("media/luts/Cinema Teal.cube")),
            lut_input: LUT_INPUT_DISPLAY.into(),
            lut_strength: 0.75,
            ..Default::default()
        };
        assert!(!is_graded(clip(&p, id)), "only another build's operation");
        p.apply(0, grade_edit(clip(&p, id), &lut).unwrap()).unwrap();
        assert_eq!(clip_grade(clip(&p, id)), lut);
        assert!(is_graded(clip(&p, id)));

        // A newer build added a field to the grade; editing keeps it.
        let mut ops = clip(&p, id).operations.to_vec();
        ops[1].params["highlights"] = serde_json::json!(0.3);
        p.apply(
            0,
            Edit::SetOperations {
                clip: id,
                operations: ops,
            },
        )
        .unwrap();
        let mut warmer = lut.clone();
        warmer.temperature = 0.2;
        p.apply(0, grade_edit(clip(&p, id), &warmer).unwrap())
            .unwrap();
        let op = &clip(&p, id).operations[1];
        assert_eq!(op.params["highlights"], serde_json::json!(0.3));
        assert_eq!(clip_grade(clip(&p, id)), warmer);

        // Neutral: the operation goes, the unknown one stays.
        p.apply(
            0,
            grade_edit(clip(&p, id), &GradeParams::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(clip(&p, id).operations.len(), 1);
        assert!(
            !is_graded(clip(&p, id)),
            "the strip's dot goes with the grade"
        );
        assert!(grade_edit(clip(&p, id), &GradeParams::default()).is_none());
    }

    #[test]
    fn bypass_copy_has_no_grades_and_leaves_the_project_alone() {
        let (mut p, id) = project();
        let g = GradeParams {
            exposure: 1.0,
            ..Default::default()
        };
        p.apply(0, grade_edit(clip(&p, id), &g).unwrap()).unwrap();
        let plain = without_grades(&p, 0).unwrap();
        assert!(GradeParams::from_operations(&plain.clip(id).unwrap().operations).is_none());
        assert_eq!(plain.clip(id).unwrap().operations.len(), 1);
        assert_eq!(clip_grade(clip(&p, id)), g);
        assert_eq!(p.undo_label(), Some("Change effects"));
    }

    #[test]
    fn slider_values() {
        let e = GradeField::Exposure;
        assert_eq!(e.value_at(0.5), 0.0);
        assert_eq!(e.value_at(0.509), 0.0, "snaps to neutral");
        assert_eq!(e.value_at(0.75), 2.0);
        assert_eq!(e.value_at(1.7), 4.0);
        assert_eq!(e.fraction(-4.0), 0.0);
        assert_eq!(e.display(0.5), "+0.50");
        assert_eq!(e.display(-0.25), "\u{2212}0.25");
        assert_eq!(e.display(-0.001), "0.00");
        assert_eq!(GradeField::Temperature.display(-0.12), "\u{2212}12");
        assert_eq!(GradeField::Saturation.display(1.0), "100%");
        assert_eq!(GradeField::Contrast.neutral(), 1.0);
        assert_eq!(GradeField::Contrast.value_at(0.5), 1.0);
        let mut p = GradeParams::default();
        GradeField::Saturation.set(&mut p, 9.0);
        assert_eq!(p.saturation, 2.0);
        GradeField::Tint.set(&mut p, f64::NAN);
        assert_eq!(p.tint, 0.0);
    }

    /// A value field types values the way the inspector shows them.
    #[test]
    fn typed_values_read_as_shown() {
        for (field, value) in [
            (GradeField::Exposure, -0.25),
            (GradeField::Temperature, 0.12),
            (GradeField::Tint, -0.4),
            (GradeField::Saturation, 1.35),
            (GradeField::LutStrength, 0.8),
        ] {
            let shown = field.display(value);
            let back = field.parse_display(&shown).unwrap();
            assert!((back - value).abs() < 1e-9, "{field:?}: {shown} -> {back}");
        }
        assert_eq!(GradeField::Contrast.parse_display("120"), Some(1.2));
        assert_eq!(GradeField::Exposure.parse_display("1"), Some(1.0));
        assert_eq!(GradeField::Exposure.parse_display("bright"), None);

        // A scrub from a value field: one live change, one edit with it.
        let (project, clip) = project();
        let seq = project.sequence(0).unwrap();
        let c = seq.clip(clip).unwrap();
        let mut editor = GradeEditor::default();
        editor.begin_at(c, GradeField::Exposure, 0.0);
        assert!(!editor.set_live(0.0));
        assert!(editor.set_live(0.5));
        let edit = editor.finish(seq).expect("one edit");
        assert!(matches!(edit, Edit::SetOperations { .. }));
        assert!(editor.drag.is_none());
    }
}
