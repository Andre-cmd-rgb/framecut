//! Color page commands: slider drags with a live preview, the LUT picker, reset and the
//! before/after comparison. The grade model itself is in `grade.rs`.
//!
//! While a slider is dragged and the timeline is paused on the graded clip, the frame on
//! screen is regraded directly (no decode, coalesced to the display rate by the surface).
//! Releasing the slider applies one edit, which reloads the timeline into the engine.

use fc_core::{ClipId, Time};
use fc_playback::SourceResolver;
use fc_playback::grade::GradeParams;
use fc_render::{OutputEncoding, RenderLook};
use fc_timeline::{Clip, TrackKind};
use gpui::{Context, PathPromptOptions, Pixels, Window};

use crate::grade::{self, GradeField};
use crate::ui::value_field::ValueSpec;
use crate::workspace::{Page, ViewerMode, Workspace};

impl Workspace {
    /// The clip the Color inspector grades: the first selected video clip, else on the Color
    /// page the top video clip under the playhead.
    pub fn grade_target(&self) -> Option<ClipId> {
        let seq = self.sequence();
        let is_video = |id: &ClipId| {
            seq.track_of(*id)
                .is_some_and(|t| t.kind() == TrackKind::Video)
                // Titles and colors are drawn over the graded picture, never graded.
                && seq.clip(*id).is_some_and(|c| !c.is_generator())
        };
        self.selection
            .clips()
            .iter()
            .copied()
            .find(is_video)
            .or_else(|| {
                (self.page == Page::Color)
                    .then(|| seq.at(self.playhead).video.first().map(|l| l.clip))
                    .flatten()
            })
    }

    /// The Color page opens on the shot it grades: when the viewer stands elsewhere, the
    /// sliders would change a picture nobody sees.
    pub(crate) fn show_grade_target(&mut self, cx: &mut Context<Self>) {
        let paused = self.timeline_rate.is_zero();
        let Some(clip) = self.grade_target_clip().filter(|_| paused) else {
            return;
        };
        if let Some(start) = place_to_grade(&clip, self.playhead) {
            self.seek_timeline(start, cx);
            let width = f64::from(f32::from(self.tl.lanes.get().size.width));
            if width > 0.0 {
                self.tl.scale.reveal(start, width);
            }
        }
    }

    fn grade_target_clip(&self) -> Option<Clip> {
        self.grade_target()
            .and_then(|id| self.sequence().clip(id).cloned())
    }

    /// The input profile the target clip is decoded with, for the inspector.
    pub fn grade_input_profile(&self) -> Option<String> {
        let clip = self.grade_target_clip()?;
        let entry = self.library.catalog.get(clip.media)?;
        let id = entry.input_profile()?;
        Some(
            self.library
                .profiles()
                .get(id)
                .map_or_else(|| id.to_string(), |p| p.name.clone()),
        )
    }

    fn slider_fraction(&self, field: GradeField, x: Pixels) -> f64 {
        let Some(b) = self.grade_sliders.borrow().get(&field).copied() else {
            return f64::from(field.fraction(field.neutral()));
        };
        let width = f32::from(b.size.width);
        if width <= 0.0 {
            return f64::from(field.fraction(field.neutral()));
        }
        f64::from((f32::from(x - b.origin.x) / width).clamp(0.0, 1.0))
    }

    /// Mouse down on a grade slider. A double click resets it.
    pub fn begin_grade_drag(
        &mut self,
        field: GradeField,
        x: Pixels,
        click_count: usize,
        cx: &mut Context<Self>,
    ) {
        if click_count >= 2 {
            self.grade.drag = None;
            self.change_grade(cx, |g| field.set(g, field.neutral()));
            return;
        }
        let Some(clip) = self.grade_target_clip() else {
            self.show_message("Select a video clip to grade", true, cx);
            return;
        };
        if self.grade.bypass {
            // Grading while comparing would preview nothing; show the grade again.
            self.grade.bypass = false;
            self.reload_timeline_program();
        }
        let fraction = self.slider_fraction(field, x);
        self.grade.begin(&clip, field, fraction);
        self.preview_grade();
        cx.notify();
    }

    pub fn grade_drag_move(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(field) = self.grade.drag.as_ref().map(|d| d.field) else {
            return;
        };
        let fraction = self.slider_fraction(field, x);
        if self.grade.drag_to(fraction).is_some() {
            self.preview_grade();
            cx.notify();
        }
    }

    /// A grade value for its value field: range, neutral and step (0.01, the precision values
    /// are saved at), and the value shown now.
    pub fn grade_value(&self, field: GradeField) -> Option<(ValueSpec, f64)> {
        let clip = self.grade_target_clip()?;
        let (min, max) = field.range();
        let spec = ValueSpec {
            default: field.neutral(),
            min,
            max,
            step: 0.01,
            fine: 0.001,
        };
        Some((spec, field.get(&self.grade.shown(&clip))))
    }

    /// A value field starts scrubbing `field`: the live grade previews like a slider drag.
    pub fn begin_grade_scrub(&mut self, field: GradeField, cx: &mut Context<Self>) -> bool {
        let Some(clip) = self.grade_target_clip() else {
            self.show_message("Select a video clip to grade", true, cx);
            return false;
        };
        if self.grade.bypass {
            self.grade.bypass = false;
            self.reload_timeline_program();
        }
        let value = field.get(&grade::clip_grade(&clip));
        self.grade.begin_at(&clip, field, value);
        true
    }

    pub fn grade_scrub_to(&mut self, value: f64) {
        if self.grade.set_live(value) {
            self.preview_grade();
        }
    }

    /// Mouse up: the whole drag becomes one undo step.
    pub fn grade_drag_end(&mut self, cx: &mut Context<Self>) {
        let seq = self
            .project
            .sequence(self.seq)
            .expect("the open sequence exists");
        if let Some(edit) = self.grade.finish(seq) {
            self.apply_edit(edit, cx);
        }
        cx.notify();
    }

    /// Regrades the frame on screen with the live grade, when it shows the dragged clip.
    fn preview_grade(&self) {
        let Some(d) = &self.grade.drag else { return };
        let paused = self.timeline_rate.is_zero();
        if self.effective_viewer() != ViewerMode::Timeline || !paused {
            return;
        }
        let Some(layer) = self.sequence().at(self.playhead).video.first().copied() else {
            return;
        };
        if layer.clip != d.clip {
            return;
        }
        let Some(src) = self.resolver.preview(layer.media, self.power.preview) else {
            return;
        };
        self.surface.regrade(RenderLook {
            color: src.color,
            grade: self.luts.settings(&d.live),
            rotation: src.rotation,
            pixel_aspect: src.pixel_aspect,
            // The viewer is an sRGB desktop monitor, like the engine's frames (export alone
            // writes the Rec.709 signal).
            output: OutputEncoding::Rec709OnSrgbDisplay,
        });
    }

    /// Changes the target clip's grade as one undo step.
    pub fn change_grade(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut GradeParams)) {
        let Some(clip) = self.grade_target_clip() else {
            self.show_message("Select a video clip to grade", true, cx);
            return;
        };
        let mut g = grade::clip_grade(&clip);
        change(&mut g);
        if let Some(edit) = grade::grade_edit(&clip, &g) {
            self.apply_edit(edit, cx);
        }
    }

    pub fn choose_lut(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.grade_target().is_none() {
            self.show_message("Select a video clip to grade", true, cx);
            return;
        }
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use LUT".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| this.use_lut(path, cx));
            }
        })
        .detach();
    }

    fn use_lut(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        // Check the file before it goes into the project: the engine skips unreadable LUTs.
        if self.luts.get(&path).is_none() {
            self.show_message(
                format!("{} is not a 3D .cube LUT", path.display()),
                true,
                cx,
            );
            return;
        }
        self.change_grade(cx, |g| g.lut = Some(path));
    }

    pub fn clear_lut(&mut self, cx: &mut Context<Self>) {
        self.change_grade(cx, |g| g.lut = None);
    }

    pub fn set_lut_input(&mut self, input: &'static str, cx: &mut Context<Self>) {
        self.change_grade(cx, |g| g.lut_input = input.to_string());
    }

    pub fn reset_grade(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.change_grade(cx, |g| *g = GradeParams::default());
    }

    /// Puts `fields` back to neutral, as one undo step.
    pub fn reset_grade_fields(&mut self, fields: &[GradeField], cx: &mut Context<Self>) {
        self.change_grade(cx, |g| {
            for f in fields {
                f.set(g, f.neutral());
            }
        });
    }

    pub fn reset_balance(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.reset_grade_fields(&GradeField::BALANCE, cx);
    }

    pub fn reset_look(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.reset_grade_fields(&GradeField::LOOK, cx);
    }

    /// Before/after: shows the timeline without grades, or with them again.
    pub fn toggle_grade_bypass(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.grade.bypass = !self.grade.bypass;
        self.grade.drag = None;
        self.reload_timeline_program();
        let text = if self.grade.bypass {
            "Showing the source without grades"
        } else {
            "Showing grades"
        };
        self.show_message(text, false, cx);
    }
}

/// Where the playhead goes to see `clip` while it is graded; `None` when it is on it.
fn place_to_grade(clip: &Clip, playhead: Time) -> Option<Time> {
    (!clip.contains(playhead)).then_some(clip.timeline_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_playhead_moves_only_to_a_shot_it_is_not_on() {
        let p = crate::demo::demo().project;
        let v1 = p.sequence(0).unwrap().tracks_of(TrackKind::Video).next();
        let clip = v1.unwrap().clips()[1].clone();
        let (start, end) = (clip.timeline_start, clip.timeline_end());
        let frame = p.sequence(0).unwrap().frame_rate().time_of_frame(1);
        for on_it in [start, start + frame, end - frame] {
            assert_eq!(place_to_grade(&clip, on_it), None);
        }
        for elsewhere in [Time::ZERO, start - frame, end, end + frame] {
            assert_eq!(place_to_grade(&clip, elsewhere), Some(start));
        }
    }
}
