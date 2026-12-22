//! Values from the keyboard. Sliders and value fields are stops for Tab: arrows step, `Home`
//! and `End` go to a slider's ends, `Enter` types a value.
//!
//! A held key previews live, as a drag does, and is applied when it is let go. Presses on one
//! value of the same clips that follow each other within a second are one undo step: each takes
//! the place of the change before it, as long as that is still the last thing that happened to
//! the project. So does the double click that resets a slider, whose first click already moved
//! it. Nothing runs in between: the time is compared with the next press.

use std::time::{Duration, Instant};

use fc_core::ClipId;
use fc_timeline::Project;
use gpui::{
    AccessibleAction, Action, App, Context, Div, KeyBinding, NoAction, Role, SharedString,
    Stateful, Window, actions, prelude::*,
};

use crate::theme::Theme;
use crate::ui::focus::{self, Control};
use crate::ui::value_field::{ValueKey, ValueSpec};
use crate::workspace::Workspace;

actions!(
    value_keys,
    [
        StepUp,
        StepDown,
        StepUpFine,
        StepDownFine,
        StepUpFar,
        StepDownFar,
        ToLowest,
        ToHighest,
        TypeValue
    ]
);

/// The key context of a value field, besides that of a control.
pub const FIELD: &str = "ValueField";
/// The key context of a slider, besides that of a control.
pub const SLIDER: &str = "Slider";
/// Steps a slider takes with Shift.
const FAR: i32 = 10;
/// Presses this close together are one change.
const BURST: Duration = Duration::from_secs(1);

/// Bound after `focus::key_bindings`, which takes Enter from the editor for every control.
pub fn key_bindings() -> Vec<KeyBinding> {
    let (field, slider) = (Some(FIELD), Some(SLIDER));
    vec![
        KeyBinding::new("up", StepUp, field),
        KeyBinding::new("down", StepDown, field),
        KeyBinding::new("shift-up", StepUpFine, field),
        KeyBinding::new("shift-down", StepDownFine, field),
        KeyBinding::new("enter", TypeValue, field),
        KeyBinding::new("right", StepUp, slider),
        KeyBinding::new("up", StepUp, slider),
        KeyBinding::new("left", StepDown, slider),
        KeyBinding::new("down", StepDown, slider),
        KeyBinding::new("shift-right", StepUpFar, slider),
        KeyBinding::new("shift-up", StepUpFar, slider),
        KeyBinding::new("shift-left", StepDownFar, slider),
        KeyBinding::new("shift-down", StepDownFar, slider),
        KeyBinding::new("home", ToLowest, slider),
        KeyBinding::new("end", ToHighest, slider),
        KeyBinding::new("enter", TypeValue, slider),
        // Meant for the value, they would delete the clip it is of.
        KeyBinding::new("delete", NoAction, field),
        KeyBinding::new("backspace", NoAction, field),
        KeyBinding::new("delete", NoAction, slider),
        KeyBinding::new("backspace", NoAction, slider),
    ]
}

/// What a key does to a value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    By(i32),
    Fine(i32),
    Lowest,
    Highest,
}

impl Step {
    fn from(self, spec: &ValueSpec, value: f64) -> f64 {
        match self {
            Step::By(steps) => spec.stepped(value, steps, false),
            Step::Fine(steps) => spec.stepped(value, steps, true),
            Step::Lowest => spec.min,
            Step::Highest => spec.max,
        }
    }
}

/// A key is down on `key`, whose change shows but isn't made yet.
#[derive(Debug, Clone)]
pub struct Held {
    pub key: ValueKey,
    /// The clips whose value it is, which stay the ones that change.
    clips: Vec<ClipId>,
    start: f64,
    /// As it shows now.
    value: f64,
    /// Several clips had different values, so any value is a change.
    mixed: bool,
    /// Went down within a second of the change before it.
    joins: bool,
}

/// A value, and the state of the project when something was done to it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Moment {
    key: ValueKey,
    /// The same control is about other clips once the selection, or for a grade the playhead,
    /// moved on.
    clips: Vec<ClipId>,
    file: u64,
    revision: u64,
}

/// What the next press or click on the same value may take the place of.
#[derive(Debug, Default)]
pub struct ValueKeys {
    held: Option<Held>,
    /// The last change made with keys, while it can be the project's last edit, and when.
    last: Option<(Moment, Instant)>,
    /// The slider the mouse is on.
    pressed: Option<ValueKey>,
    /// What a click on a slider changed, for the double click it may be the first half of.
    clicked: Option<Moment>,
}

impl ValueKeys {
    /// Forgets the held key's change: the project changed under it, which ended its preview.
    /// A grade's preview is its own drag, which goes on.
    pub fn drop_held(&mut self) {
        self.held.take_if(|h| !matches!(h.key, ValueKey::Grade(_)));
    }

    /// The next change is an undo step of its own, whatever it is: the project was saved.
    pub fn forget_last(&mut self) {
        (self.last, self.clicked) = (None, None);
    }

    /// Whether the last change was made to `at`, and nothing happened to the project since.
    fn is_last(&self, at: &Moment) -> bool {
        self.last.as_ref().is_some_and(|(m, _)| m == at)
    }

    /// Whether a key that goes down on `at` at `now` belongs to the last change.
    fn continues(&self, at: &Moment, now: Instant) -> bool {
        self.is_last(at)
            && self
                .last
                .as_ref()
                .is_some_and(|(_, t)| now.saturating_duration_since(*t) < BURST)
    }

    /// Notes how a change to `at` ended. One that left no edit leaves nothing to replace: the
    /// project's last edit is then something else the user did.
    fn ended(&mut self, at: Moment, ended: Ended, now: Instant) {
        self.last = (ended == Ended::Applied).then_some((at, now));
    }

    /// Whether the press before this one, on the same slider, made the last change.
    fn first_click_moved(&mut self, at: &Moment) -> bool {
        self.clicked.take().is_some_and(|c| c == *at)
    }
}

/// How a change to a value ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// It is the last edit now.
    Applied,
    /// It leads back to before the last edit, which is gone.
    TakenBack,
    /// Nothing changed: it was no change, or it could not be made. The last edit stands.
    Unchanged,
}

/// Makes `change`, and with `in_place` as if the last edit had never been made. `w` has the
/// project; `reached` says after the change whether the value is what it asked for.
fn make<W>(
    w: &mut W,
    project: impl Fn(&mut W) -> &mut Project,
    in_place: bool,
    change: impl FnOnce(&mut W),
    reached: impl FnOnce(&W) -> bool,
) -> Ended {
    let in_place = in_place && project(w).undo();
    let before = project(w).revision();
    change(w);
    if project(w).revision() != before {
        Ended::Applied
    } else if !in_place {
        Ended::Unchanged
    } else if reached(w) {
        project(w).clear_redo();
        Ended::TakenBack
    } else {
        project(w).redo();
        Ended::Unchanged
    }
}

impl Workspace {
    fn moment(&self, key: ValueKey) -> Moment {
        Moment {
            key,
            clips: self.value_clips(key),
            file: self.file.id(),
            revision: self.project.revision(),
        }
    }

    /// A key press on `key`: shows the new value, which is applied when the key is let go.
    pub(crate) fn step_by_key(&mut self, key: ValueKey, step: Step, cx: &mut Context<Self>) {
        self.step_from(key, step, None, cx);
    }

    /// The same from `typed`, what the value's text field says, when there is one.
    pub(super) fn step_from(
        &mut self,
        key: ValueKey,
        step: Step,
        typed: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        let clips = self.value_clips(key);
        let held = self.values.keys.held.as_ref();
        if held.is_some_and(|h| h.key != key || h.clips != clips) {
            self.end_key_steps(cx);
        }
        let Some((spec, value)) = self.value_of(key) else {
            self.say_why_blocked(key, cx);
            return;
        };
        let mixed = self.value_mixed(key);
        let next = step.from(&spec, typed.map_or(value, |v| spec.clamp(v)));
        if next == value && !mixed {
            return;
        }
        if self.values.keys.held.is_none() {
            // The mouse is changing a value already.
            let dragging = self.values.scrub.is_some()
                || self.levels.drag.is_some()
                || self.grade.drag.is_some();
            if dragging {
                return;
            }
            // What is typed in a title is a step of its own, before this one.
            self.commit_title_draft(cx);
            if !self.begin_value_preview(key, cx) {
                return;
            }
            let joins = self
                .values
                .keys
                .continues(&self.moment(key), Instant::now());
            self.values.keys.held = Some(Held {
                key,
                clips,
                start: value,
                value,
                mixed,
                joins,
            });
        }
        self.preview_value(key, next, cx);
        let shown = self.value_of(key).map(|(_, v)| v);
        if let (Some(held), Some(shown)) = (&mut self.values.keys.held, shown) {
            held.value = shown;
        }
        cx.notify();
    }

    /// The key was let go, or something else is about to happen: what it changed becomes an
    /// edit, one undo step with the presses just before it.
    pub(crate) fn end_key_steps(&mut self, cx: &mut Context<Self>) {
        let Some(held) = self.values.keys.held.take() else {
            return;
        };
        let key = held.key;
        if held.value == held.start && !held.mixed {
            self.end_value_preview(key, false, cx);
            return;
        }
        let at = self.moment(key);
        // Selected or played on to other clips meanwhile, it can't tell what became of these.
        let in_place = held.joins && at.clips == held.clips && self.values.keys.is_last(&at);
        let ended = self.make_change(key, held.value, in_place, cx, |this, cx| {
            this.end_value_preview(key, true, cx)
        });
        let at = Moment {
            clips: held.clips,
            ..self.moment(key)
        };
        self.values.keys.ended(at, ended, Instant::now());
    }

    /// Esc: the value goes back to what it was before the key went down. Returns whether one
    /// was down.
    pub(crate) fn cancel_key_steps(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(held) = self.values.keys.held.take() else {
            return false;
        };
        // A grade's picture is regraded only by its preview.
        self.preview_value(held.key, held.start, cx);
        self.end_value_preview(held.key, false, cx);
        cx.notify();
        true
    }

    /// Makes `change`, which sets `key` to `value`; with `in_place` as if the last edit had
    /// never been made.
    fn make_change(
        &mut self,
        key: ValueKey,
        value: f64,
        in_place: bool,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Self, &mut Context<Self>),
    ) -> Ended {
        let ended = make(
            self,
            |this| &mut this.project,
            in_place,
            |this| change(this, cx),
            |this| {
                this.value_of(key)
                    .is_some_and(|(spec, v)| (v - value).abs() < spec.fine * 0.5)
            },
        );
        match ended {
            Ended::TakenBack => self.after_project_change(cx),
            // The viewer may have been given the project without its last edit.
            Ended::Unchanged if in_place => {
                self.reload_timeline_program();
                cx.notify();
            }
            _ => {}
        }
        ended
    }

    /// The first press on a slider, before it moves.
    pub(crate) fn slider_pressed(&mut self, key: ValueKey) {
        let keys = &mut self.values.keys;
        (keys.pressed, keys.clicked) = (Some(key), None);
    }

    /// The mouse let go of what it dragged, when the project was at `before`.
    pub(crate) fn slider_released(&mut self, before: u64) {
        let Some(key) = self.values.keys.pressed.take() else {
            return;
        };
        if self.project.revision() != before {
            self.values.keys.clicked = Some(self.moment(key));
        }
    }

    /// A double click on a slider: back to its default, in one undo step with what the first
    /// click did.
    pub(crate) fn reset_slider(&mut self, key: ValueKey, cx: &mut Context<Self>) {
        let at = self.moment(key);
        let in_place = self.values.keys.first_click_moved(&at);
        if let Some((spec, _)) = self.value_of(key) {
            self.make_change(key, spec.default, in_place, cx, |this, cx| {
                this.reset_value(key, cx)
            });
        }
    }

    /// Enter: the value as text, to type another. The keyboard comes back here after it.
    fn type_value(&mut self, key: ValueKey, window: &mut Window, cx: &mut Context<Self>) {
        self.end_key_steps(cx);
        if self.value_of(key).is_some() {
            self.start_typing(key, window, cx);
        } else {
            self.say_why_blocked(key, cx);
        }
    }

    /// Says in the status bar why `key` can't be changed, as dragging it does.
    fn say_why_blocked(&mut self, key: ValueKey, cx: &mut Context<Self>) {
        if self.begin_value_preview(key, cx) {
            self.end_value_preview(key, false, cx);
        }
    }

    /// Makes `el`, which shows `key`, a stop for Tab with the keys of a `slider` or a field,
    /// and says to screen readers what it is and its value (`text` as it is drawn).
    pub(super) fn keyed_value(
        &self,
        el: Stateful<Div>,
        key: ValueKey,
        slider: bool,
        text: impl Into<SharedString>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (role, context) = if slider {
            (Role::Slider, SLIDER)
        } else {
            (Role::SpinButton, FIELD)
        };
        let el =
            el.control(role, self.value_name(key), theme.accent_text)
                .key_context(format!("{} {context}", focus::CONTEXT).as_str())
                .aria_value(text)
                .when_some(self.value_of(key), |d, (spec, value)| {
                    d.aria_numeric_value(value)
                        .aria_min_numeric_value(spec.min)
                        .aria_max_numeric_value(spec.max)
                        .aria_numeric_value_step(spec.step)
                })
                .on_action(cx.listener(move |this, _: &TypeValue, window, cx| {
                    this.type_value(key, window, cx)
                }));
        let el = keyed::<StepUp>(el, key, Step::By(1), cx);
        let el = keyed::<StepDown>(el, key, Step::By(-1), cx);
        let el = if slider {
            let el = keyed::<StepUpFar>(el, key, Step::By(FAR), cx);
            let el = keyed::<StepDownFar>(el, key, Step::By(-FAR), cx);
            let el = keyed::<ToLowest>(el, key, Step::Lowest, cx);
            keyed::<ToHighest>(el, key, Step::Highest, cx)
        } else {
            let el = keyed::<StepUpFine>(el, key, Step::Fine(1), cx);
            keyed::<StepDownFine>(el, key, Step::Fine(-1), cx)
        };
        // A screen reader asks for single steps, with no key to let go of.
        let by = |steps: i32| {
            let this = cx.weak_entity();
            move |_: Option<&_>, _: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| {
                    this.step_by_key(key, Step::By(steps), cx);
                    this.end_key_steps(cx);
                });
            }
        };
        el.on_a11y_action(AccessibleAction::Increment, by(1))
            .on_a11y_action(AccessibleAction::Decrement, by(-1))
    }
}

fn keyed<A: Action>(
    el: Stateful<Div>,
    key: ValueKey,
    step: Step,
    cx: &Context<Workspace>,
) -> Stateful<Div> {
    el.on_action(cx.listener(move |this, _: &A, _, cx| this.step_by_key(key, step, cx)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::levels::{LevelField, level, reset_levels, set_level};
    use crate::ui::focus::keymap::does;
    use fc_core::{FrameRate, Time, TrackId};
    use fc_timeline::{Edit, NewClip, TrackKind};

    const KEY: ValueKey = ValueKey::Level(LevelField::Opacity);
    const TAP: Duration = Duration::from_millis(200);

    /// A project with two shots, and the opacity of the one that is selected.
    struct Fake {
        project: Project,
        track: TrackId,
        shots: [ClipId; 2],
        selected: usize,
        file: u64,
        keys: ValueKeys,
        now: Instant,
    }

    impl Fake {
        fn new() -> Fake {
            let mut project = Project::new();
            let media = project.add_media("a.mov");
            project.add_sequence("Main", FrameRate::FPS_24);
            let add = Edit::AddTrack {
                kind: TrackKind::Video,
                index: None,
            };
            let track = project.apply(0, add).unwrap().track.unwrap();
            let shots = [0, 1].map(|_| {
                let append = Edit::Append {
                    tracks: vec![track],
                    clip: NewClip::new(media, Time::ZERO, Time::from_secs_int(10)),
                };
                project.apply(0, append).unwrap().clips[0]
            });
            Fake {
                project,
                track,
                shots,
                selected: 0,
                file: 1,
                keys: ValueKeys::default(),
                now: Instant::now(),
            }
        }

        fn clips(&self) -> Vec<ClipId> {
            vec![self.shots[self.selected]]
        }

        fn opacity_of(&self, shot: usize) -> Option<f64> {
            let seq = self.project.sequence(0).unwrap();
            level(seq, &[self.shots[shot]], LevelField::Opacity).map(|l| l.value)
        }

        fn opacity(&self) -> f64 {
            self.opacity_of(self.selected).unwrap()
        }

        fn moment(&self) -> Moment {
            Moment {
                key: KEY,
                clips: self.clips(),
                file: self.file,
                revision: self.project.revision(),
            }
        }

        fn apply(&mut self, edit: Option<Edit>) {
            if let Some(edit) = edit {
                let _ = self.project.apply(0, edit);
            }
        }

        fn make(&mut self, value: f64, in_place: bool, change: impl FnOnce(&mut Fake)) -> Ended {
            make(
                self,
                |f| &mut f.project,
                in_place,
                change,
                |f| f.opacity_of(f.selected) == Some(value),
            )
        }

        /// A key goes down, changes the value to `value` and is let go, a moment after the
        /// one before.
        fn press(&mut self, value: f64) -> Ended {
            self.press_with(value, |f| {
                let clips = f.clips();
                let seq = f.project.sequence(0).unwrap();
                f.apply(set_level(seq, &clips, LevelField::Opacity, value))
            })
        }

        fn press_with(&mut self, value: f64, change: impl FnOnce(&mut Fake)) -> Ended {
            self.now += TAP;
            let joins = self.keys.continues(&self.moment(), self.now);
            let ended = self.make(value, joins, change);
            self.keys.ended(self.moment(), ended, self.now);
            ended
        }

        /// One click on the slider, which goes to `value`.
        fn click(&mut self, value: f64) {
            self.keys.clicked = None;
            let clips = self.clips();
            let seq = self.project.sequence(0).unwrap();
            let edit = set_level(seq, &clips, LevelField::Opacity, value);
            let before = self.project.revision();
            self.apply(edit);
            if self.project.revision() != before {
                self.keys.clicked = Some(self.moment());
            }
        }

        /// The second click of a double click.
        fn reset(&mut self) -> Ended {
            let at = self.moment();
            let in_place = self.keys.first_click_moved(&at);
            self.make(100.0, in_place, |f| {
                let clips = f.clips();
                let seq = f.project.sequence(0).unwrap();
                f.apply(reset_levels(seq, &clips, &[LevelField::Opacity]))
            })
        }

        fn split(&mut self) {
            let split = Edit::Split {
                clip: self.shots[1],
                at: Time::from_secs_int(15),
                with_linked: false,
            };
            self.project.apply(0, split).unwrap();
        }

        fn count(&self) -> usize {
            let seq = self.project.sequence(0).unwrap();
            seq.track(self.track).unwrap().clips().len()
        }
    }

    #[test]
    fn sliders_and_fields_take_their_keys_from_the_editor() {
        let slider = ["Workspace", "Editor", "Control Slider"];
        let field = ["Workspace", "Editor", "Control ValueField"];
        for (key, on_slider, on_field) in [
            ("up", StepUp.name(), StepUp.name()),
            ("down", StepDown.name(), StepDown.name()),
            ("shift-up", StepUpFar.name(), StepUpFine.name()),
            ("shift-down", StepDownFar.name(), StepDownFine.name()),
            ("enter", TypeValue.name(), TypeValue.name()),
            ("escape", "controls::LeaveControl", "controls::LeaveControl"),
        ] {
            assert_eq!(does(key, &slider), Some(on_slider), "{key} on a slider");
            assert_eq!(does(key, &field), Some(on_field), "{key} on a field");
        }
        for (key, on_slider) in [
            ("right", StepUp.name()),
            ("left", StepDown.name()),
            ("shift-right", StepUpFar.name()),
            ("shift-left", StepDownFar.name()),
            ("home", ToLowest.name()),
            ("end", ToHighest.name()),
        ] {
            assert_eq!(does(key, &slider), Some(on_slider), "{key} on a slider");
            // A field leaves these to the timeline, as a button does.
            assert_eq!(does(key, &field), does(key, &["Workspace", "Editor"]));
        }
        // Playing, and deleting the clip, are never one key away from a value.
        for key in ["space", "delete", "backspace"] {
            assert_eq!(does(key, &slider), None, "{key} on a slider");
            assert_eq!(does(key, &field), None, "{key} on a field");
        }
    }

    #[test]
    fn steps_stop_at_the_ends() {
        let spec = ValueSpec {
            default: 0.0,
            min: -4.0,
            max: 4.0,
            step: 0.01,
            fine: 0.001,
        };
        assert_eq!(Step::By(1).from(&spec, 0.5), 0.51);
        assert_eq!(Step::By(-FAR).from(&spec, 0.5), 0.4);
        assert_eq!(Step::Fine(1).from(&spec, 0.5), 0.501);
        assert_eq!(Step::By(FAR).from(&spec, 3.95), 4.0);
        assert_eq!(Step::Lowest.from(&spec, 0.5), -4.0);
        assert_eq!(Step::Highest.from(&spec, 0.5), 4.0);
    }

    #[test]
    fn presses_right_after_each_other_are_one_step() {
        let mut f = Fake::new();
        for value in [99.0, 98.0, 97.0] {
            assert_eq!(f.press(value), Ended::Applied);
        }
        assert_eq!(f.opacity(), 97.0);
        assert!(f.project.undo());
        assert_eq!(f.opacity(), 100.0);
        assert_eq!(f.project.undo_label(), Some("Append"));
        // And one step forward again.
        assert!(f.project.redo());
        assert_eq!(f.opacity(), 97.0);
        assert!(!f.project.redo());
    }

    /// A press that leads back to where the burst began leaves no step. What is the last edit
    /// then was made elsewhere: the next press must not take its place.
    #[test]
    fn a_press_after_one_taken_back_leaves_the_edit_before_alone() {
        let mut f = Fake::new();
        f.split();
        assert_eq!(f.press(99.0), Ended::Applied);
        assert_eq!(f.press(100.0), Ended::TakenBack);
        assert_eq!((f.opacity(), f.count()), (100.0, 3));
        assert!(f.project.redo_label().is_none(), "99 % can't come back");

        assert_eq!(f.press(99.0), Ended::Applied);
        assert_eq!((f.opacity(), f.count()), (99.0, 3), "the split is there");
        assert!(f.project.undo());
        assert_eq!((f.opacity(), f.count()), (100.0, 3));
        assert_eq!(f.project.undo_label(), Some("Split"));
    }

    /// Nor may one that comes after a press without an edit of its own.
    #[test]
    fn a_press_after_one_without_an_edit_leaves_the_edit_before_alone() {
        let mut f = Fake::new();
        f.split();
        assert_eq!(f.press_with(99.0, |_| {}), Ended::Unchanged);
        assert_eq!(f.press(98.0), Ended::Applied);
        assert_eq!((f.opacity(), f.count()), (98.0, 3));
        assert!(f.project.undo());
        assert_eq!((f.opacity(), f.count()), (100.0, 3));
    }

    #[test]
    fn a_change_that_fails_leaves_the_last_one() {
        let mut f = Fake::new();
        assert_eq!(f.press(80.0), Ended::Applied);
        // The edit that would take its place is refused: no such clip.
        let ended = f.press_with(70.0, |f| {
            f.apply(Some(Edit::Delete {
                clips: vec![ClipId(9999)],
                with_linked: false,
            }));
        });
        assert_eq!(ended, Ended::Unchanged);
        assert_eq!(f.opacity(), 80.0);
        assert_eq!(f.press(60.0), Ended::Applied);
        assert!(f.project.undo());
        assert_eq!(f.opacity(), 80.0, "a step of its own");
        assert!(f.project.undo());
        assert_eq!(f.opacity(), 100.0);
    }

    /// Each of these between two presses makes them two steps.
    #[test]
    fn a_burst_ends_with_anything_else_that_happens() {
        type Between = fn(&mut Fake);
        let cases: [(&str, Between); 6] = [
            ("a pause", |f| f.now += BURST),
            ("a save", |f| f.keys.forget_last()),
            ("a clip that came in", |f| {
                f.project.add_media("b.mov");
            }),
            ("a proxy that was checked", |f| {
                let media = f.project.media()[0].id();
                f.project.media_mut(media).unwrap().proxy = Some("proxy/a.mov".into());
            }),
            ("an input profile chosen in a dialog", |f| {
                let mut m = f.project.media()[0].clone();
                m.metadata = "log".into();
                assert!(f.project.update_media("Input profile", vec![m]).unwrap());
            }),
            ("an edit elsewhere", Fake::split),
        ];
        for (name, between) in cases {
            let mut f = Fake::new();
            assert_eq!(f.press(80.0), Ended::Applied);
            between(&mut f);
            let label = f.project.undo_label();
            assert_eq!(f.press(70.0), Ended::Applied, "{name}");
            assert_eq!(f.opacity(), 70.0);
            assert!(f.project.undo());
            assert_eq!(f.opacity(), 80.0, "{name}");
            assert_eq!(f.project.undo_label(), label, "{name}");
        }
    }

    /// The same slider on another clip, selected or played on to within the second.
    #[test]
    fn presses_on_two_clips_are_two_steps() {
        let mut f = Fake::new();
        assert_eq!(f.press(80.0), Ended::Applied);
        f.selected = 1;
        assert_eq!(f.press(70.0), Ended::Applied);
        assert_eq!(f.opacity_of(0), Some(80.0), "the first clip keeps its own");
        assert_eq!(f.opacity_of(1), Some(70.0));
        assert!(f.project.undo());
        assert_eq!(
            (f.opacity_of(0), f.opacity_of(1)),
            (Some(80.0), Some(100.0))
        );
    }

    #[test]
    fn undo_and_redo_end_a_burst() {
        let mut f = Fake::new();
        assert_eq!(f.press(80.0), Ended::Applied);
        assert!(f.project.undo());
        assert_eq!(f.press(90.0), Ended::Applied);
        assert!(f.project.undo());
        assert_eq!(f.opacity(), 100.0);
        assert_eq!(f.project.undo_label(), Some("Append"), "nothing else went");
    }

    #[test]
    fn other_values_and_other_projects_are_never_the_last_one() {
        let now = Instant::now();
        let mut f = Fake::new();
        f.press(80.0);
        let at = f.moment();
        assert!(f.keys.is_last(&at));
        let other = ValueKey::Level(LevelField::Gain);
        assert!(!f.keys.is_last(&Moment {
            key: other,
            ..at.clone()
        }));
        assert!(!f.keys.is_last(&Moment {
            file: 2,
            ..at.clone()
        }));
        assert!(!ValueKeys::default().continues(&at, now));
    }

    #[test]
    fn a_double_click_takes_its_first_click_back() {
        // From the default: as if nothing had happened.
        let mut f = Fake::new();
        f.click(30.0);
        assert_eq!(f.reset(), Ended::TakenBack);
        assert_eq!(f.opacity(), 100.0);
        assert_eq!(f.project.undo_label(), Some("Append"));
        assert!(
            f.project.redo_label().is_none(),
            "the click can't come back"
        );
        // A third click has nothing more to replace.
        assert_eq!(f.reset(), Ended::Unchanged);
        assert_eq!(f.count(), 2);

        // From another value: one step, back to that.
        f.press(80.0);
        f.now += BURST;
        f.click(30.0);
        assert_eq!(f.reset(), Ended::Applied);
        assert_eq!(f.opacity(), 100.0);
        assert!(f.project.undo());
        assert_eq!(f.opacity(), 80.0);
    }

    /// The first click hit the value there was, so it made no edit: the last one is older, and
    /// stays also when a clip comes in between the clicks.
    #[test]
    fn a_double_click_replaces_nothing_its_first_click_did_not_do() {
        for import in [false, true] {
            let mut f = Fake::new();
            f.press(80.0);
            f.split();
            f.click(80.0);
            if import {
                f.project.add_media("b.mov");
            }
            assert_eq!(f.reset(), Ended::Applied);
            assert_eq!((f.opacity(), f.count()), (100.0, 3));
            assert!(f.project.undo());
            assert_eq!((f.opacity(), f.count()), (80.0, 3));
        }
        // It moved the slider, and then something else changed too.
        let mut f = Fake::new();
        f.click(30.0);
        f.split();
        assert_eq!(f.reset(), Ended::Applied);
        assert_eq!((f.opacity(), f.count()), (100.0, 3));
    }

    /// A change to the project ends the preview of a held key, except a grade's.
    #[test]
    fn a_change_to_the_project_ends_a_held_key() {
        for (key, stays) in [
            (KEY, false),
            (ValueKey::TitleSize(0), false),
            (ValueKey::Grade(crate::grade::GradeField::Tint), true),
        ] {
            let mut keys = ValueKeys {
                held: Some(Held {
                    key,
                    clips: Vec::new(),
                    start: 0.0,
                    value: 0.0,
                    mixed: false,
                    joins: false,
                }),
                ..ValueKeys::default()
            };
            keys.drop_held();
            assert_eq!(keys.held.is_some(), stays, "{key:?}");
        }
    }
}
