//! Color page commands: slider drags with a live preview, the LUT picker, reset and the
//! before/after comparison. The grade model itself is in `grade.rs`.
//!
//! While a slider is dragged, every move goes to the engine as a preview: the next frame it
//! shows has it, playing or paused, and nothing is decoded again. Releasing the slider applies
//! one edit, which reloads the timeline into the engine, and then ends the preview. Comparing
//! leaves the timeline alone too: the engine shows it without its grades.

use fc_core::{ClipId, Time};
use fc_playback::grade::{GradeParams, LutCache};
use fc_timeline::{Clip, TrackKind};
use gpui::{Context, PathPromptOptions, Pixels, Window};

use crate::grade::{self, GradeField};
use crate::ui::value_field::ValueSpec;
use crate::workspace::{Page, Workspace};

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
            self.change_grade(cx, |g| field.set(g, field.neutral()));
            self.cancel_grade_drag();
            return;
        }
        let Some(clip) = self.grade_target_clip() else {
            self.show_message("Select a video clip to grade", true, cx);
            return;
        };
        // Grading while comparing would preview nothing; show the grade again.
        self.set_grade_bypass(false);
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
        self.set_grade_bypass(false);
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
        // Once the engine has the edit, so the picture goes from the last move straight to it.
        self.cancel_grade_drag();
        cx.notify();
    }

    /// Ends a drag without an edit: the picture shows the grade the clip has.
    pub(crate) fn cancel_grade_drag(&mut self) {
        self.grade.drag = None;
        if let Some(hub) = &self.hub {
            hub.end_grade_preview();
        }
    }

    pub(crate) fn set_grade_bypass(&mut self, bypass: bool) {
        self.grade.bypass = bypass;
        if let Some(hub) = &self.hub {
            hub.set_grade_bypass(bypass);
        }
    }

    /// Shows the clip being graded with the live grade.
    fn preview_grade(&self) {
        if let (Some(d), Some(hub)) = (&self.grade.drag, &self.hub) {
            hub.preview_grade(d.clip, &d.live);
        }
    }

    /// Changes the target clip's grade as one undo step.
    pub fn change_grade(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut GradeParams)) {
        match self.grade_target_clip() {
            Some(clip) => self.change_grade_of(&clip, cx, change),
            None => self.show_message("Select a video clip to grade", true, cx),
        }
    }

    fn change_grade_of(
        &mut self,
        clip: &Clip,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut GradeParams),
    ) {
        let mut g = grade::clip_grade(clip);
        change(&mut g);
        if let Some(edit) = grade::grade_edit(clip, &g) {
            self.apply_edit(edit, cx);
        }
    }

    pub fn choose_lut(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // The clip it was asked for: while the picker is open, playback goes on to others.
        let Some(target) = self.grade_target() else {
            self.show_message("Select a video clip to grade", true, cx);
            return;
        };
        let project = self.file.id();
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use LUT".into()),
        });
        cx.spawn(async move |this, cx| {
            let chosen = chosen.await;
            let paths = this.update(cx, |this, cx| this.picked(chosen, cx));
            if let Ok(Some(paths)) = paths
                && let Some(path) = paths.into_iter().next()
            {
                // Check the file before it goes into the project: the engine skips unreadable
                // LUTs.
                let file = path.clone();
                let readable = cx
                    .background_executor()
                    .spawn(async move { LutCache::default().get(&file).is_some() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if readable {
                        this.lut_was_read(&path, cx);
                        let clip = (this.file.id() == project)
                            .then(|| this.sequence().clip(target).cloned())
                            .flatten();
                        match clip {
                            Some(clip) => this.change_grade_of(&clip, cx, |g| g.lut = Some(path)),
                            None => this.show_message("The clip for that LUT is gone", true, cx),
                        }
                    } else {
                        let text = format!("{} is not a 3D .cube LUT", path.display());
                        this.show_message(text, true, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn clear_lut(&mut self, cx: &mut Context<Self>) {
        self.change_grade(cx, |g| g.lut = None);
    }

    pub fn set_lut_input(&mut self, input: &'static str, cx: &mut Context<Self>) {
        self.change_grade(cx, |g| g.lut_input = input.to_string());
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
        self.cancel_grade_drag();
        self.set_grade_bypass(!self.grade.bypass);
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
