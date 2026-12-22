//! Values from the keyboard. Sliders and value fields are stops for Tab: arrows step, `Home`
//! and `End` go to a slider's ends, `Enter` types a value.
//!
//! A held key previews live, as a drag does, and is applied when it is let go. Presses on one
//! value that follow each other within a second are one undo step: each takes the place of the
//! change before it. So does the double click that resets a slider, whose first click already
//! moved it. Nothing runs in between: the time is compared with the next press.

use std::time::{Duration, Instant};

use fc_timeline::Project;
use gpui::{
    AccessibleAction, Action, App, Context, Div, KeyBinding, Role, SharedString, Stateful, Window,
    actions, prelude::*,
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
#[derive(Debug, Clone, Copy)]
pub struct Held {
    pub key: ValueKey,
    start: f64,
    /// Several clips had different values, so any value is a change.
    mixed: bool,
}

/// The state of the project when something was done to `key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Moment {
    key: ValueKey,
    file: u64,
    generation: u64,
}

/// What the next press or click on the same value may take the place of.
#[derive(Debug, Default)]
pub struct ValueKeys {
    held: Option<Held>,
    /// The last change made with keys, and when.
    last: Option<(Moment, Instant)>,
    /// The first press of what may become a double click on a slider.
    pressed: Option<Moment>,
}

impl ValueKeys {
    /// Forgets the held key's change: the project changed under it, which ended its preview.
    /// A grade's preview is its own drag, which goes on.
    pub fn drop_held(&mut self) {
        self.held.take_if(|h| !matches!(h.key, ValueKey::Grade(_)));
    }

    /// Whether a change made at `now`, with the project as in `at`, belongs to the last one.
    fn continues(&self, at: Moment, now: Instant) -> bool {
        self.last
            .is_some_and(|(m, t)| m == at && now.saturating_duration_since(t) < BURST)
    }

    /// Whether the press before this one, on the same slider, made the only change since.
    fn first_click_moved(&mut self, at: Moment) -> bool {
        self.pressed.take().is_some_and(|p| {
            p == Moment {
                generation: at.generation.wrapping_sub(1),
                ..at
            }
        })
    }
}

/// How a change made in place of the last edit ended.
#[derive(Debug, PartialEq, Eq)]
enum Replaced {
    /// It is the last edit now.
    Applied,
    /// It leads back to before the last edit, which is gone.
    TakenBack,
    /// It could not be made: the last edit stands.
    Refused,
}

/// Settles a change made after undoing the last edit, when the project was at `undone`.
/// `reached`: the value is what the change asked for.
fn settle(project: &mut Project, undone: u64, reached: bool) -> Replaced {
    if project.revision() != undone {
        Replaced::Applied
    } else if reached {
        project.clear_redo();
        Replaced::TakenBack
    } else {
        project.redo();
        Replaced::Refused
    }
}

impl Workspace {
    fn moment(&self, key: ValueKey) -> Moment {
        Moment {
            key,
            file: self.file.id(),
            generation: self.file.generation(),
        }
    }

    /// A key press on `key`: shows the new value, which is applied when the key is let go.
    pub(crate) fn step_by_key(&mut self, key: ValueKey, step: Step, cx: &mut Context<Self>) {
        if self.values.keys.held.is_some_and(|h| h.key != key) {
            self.end_key_steps(cx);
        }
        let Some((spec, value)) = self.value_of(key) else {
            self.say_why_blocked(key, cx);
            return;
        };
        let mixed = self.value_mixed(key);
        let next = step.from(&spec, value);
        if next == value && !mixed {
            return;
        }
        if self.values.keys.held.is_none() {
            // The mouse is changing a value already.
            let dragging = self.values.scrub.is_some()
                || self.levels.drag.is_some()
                || self.grade.drag.is_some();
            if dragging || !self.begin_value_preview(key, cx) {
                return;
            }
            self.values.keys.held = Some(Held {
                key,
                start: value,
                mixed,
            });
        }
        self.preview_value(key, next, cx);
        cx.notify();
    }

    /// The key was let go, or something else is about to happen: what it changed becomes an
    /// edit, one undo step with the presses just before it.
    pub(crate) fn end_key_steps(&mut self, cx: &mut Context<Self>) {
        let Some(held) = self.values.keys.held.take() else {
            return;
        };
        let key = held.key;
        let value = self.value_of(key).map_or(held.start, |(_, v)| v);
        if value == held.start && !held.mixed {
            self.end_value_preview(key, false, cx);
            return;
        }
        let now = Instant::now();
        let apply = |this: &mut Self, cx: &mut Context<Self>| this.end_value_preview(key, true, cx);
        if self.values.keys.continues(self.moment(key), now) {
            self.in_place_of_last(key, value, cx, apply);
        } else {
            apply(self, cx);
        }
        self.values.keys.last = Some((self.moment(key), now));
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

    /// Makes `change`, which sets `key` to `value`, as if the last edit had never been made.
    fn in_place_of_last(
        &mut self,
        key: ValueKey,
        value: f64,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Self, &mut Context<Self>),
    ) {
        if !self.project.undo() {
            change(self, cx);
            return;
        }
        let undone = self.project.revision();
        change(self, cx);
        let reached = self
            .value_of(key)
            .is_some_and(|(spec, v)| (v - value).abs() < spec.fine * 0.5);
        match settle(&mut self.project, undone, reached) {
            Replaced::Applied => {}
            Replaced::TakenBack => self.after_project_change(cx),
            // The viewer may have been given the project without its last edit.
            Replaced::Refused => {
                self.reload_timeline_program();
                cx.notify();
            }
        }
    }

    /// The first press on a slider, before it moves.
    pub(crate) fn slider_pressed(&mut self, key: ValueKey) {
        self.values.keys.pressed = Some(self.moment(key));
    }

    /// A double click on a slider: back to its default, in one undo step with what the first
    /// click did.
    pub(crate) fn reset_slider(&mut self, key: ValueKey, cx: &mut Context<Self>) {
        let at = self.moment(key);
        let moved = self.values.keys.first_click_moved(at);
        let Some((spec, _)) = self.value_of(key) else {
            return;
        };
        let reset = |this: &mut Self, cx: &mut Context<Self>| this.reset_value(key, cx);
        if moved {
            self.in_place_of_last(key, spec.default, cx, reset);
        } else {
            reset(self, cx);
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
    use crate::levels::{LevelField, reset_levels, set_level};
    use crate::ui::focus::keymap::does;
    use fc_core::{FrameRate, Time};
    use fc_timeline::{Edit, NewClip, TrackKind};

    const KEY: ValueKey = ValueKey::Level(LevelField::Opacity);

    fn at(generation: u64) -> Moment {
        Moment {
            key: KEY,
            file: 1,
            generation,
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
        // Play is never one key away from a value.
        assert_eq!(does("space", &slider), None);
        assert_eq!(does("space", &field), None);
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
    fn a_burst_ends_with_a_pause_another_value_and_any_other_change() {
        let now = Instant::now();
        let keys = ValueKeys {
            last: Some((at(5), now)),
            ..ValueKeys::default()
        };
        assert!(keys.continues(at(5), now + Duration::from_millis(400)));
        assert!(!keys.continues(at(5), now + BURST));
        assert!(!keys.continues(at(6), now));
        let other = ValueKey::Level(LevelField::Gain);
        assert!(!keys.continues(
            Moment {
                key: other,
                ..at(5)
            },
            now
        ));
        assert!(!keys.continues(Moment { file: 2, ..at(5) }, now));
        assert!(!ValueKeys::default().continues(at(5), now));
    }

    #[test]
    fn a_double_click_replaces_only_what_its_first_click_did() {
        let pressed = |generation| ValueKeys {
            pressed: Some(at(generation)),
            ..ValueKeys::default()
        };
        assert!(pressed(5).first_click_moved(at(6)));
        // The first click hit the value it had, or something else changed too.
        assert!(!pressed(5).first_click_moved(at(5)));
        assert!(!pressed(5).first_click_moved(at(7)));
        // A third click has nothing more to replace.
        let mut keys = pressed(5);
        assert!(keys.first_click_moved(at(6)));
        assert!(!keys.first_click_moved(at(6)));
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
                    start: 0.0,
                    mixed: false,
                }),
                ..ValueKeys::default()
            };
            keys.drop_held();
            assert_eq!(keys.held.is_some(), stays, "{key:?}");
        }
    }

    #[test]
    fn replacing_the_last_edit_leaves_one_step_or_none() {
        let mut p = Project::new();
        let media = p.add_media("a.mov");
        let seq = p.add_sequence("Main", FrameRate::FPS_24);
        let add = Edit::AddTrack {
            kind: TrackKind::Video,
            index: None,
        };
        let track = p.apply(seq, add).unwrap().track.unwrap();
        let clip = NewClip::new(media, Time::ZERO, Time::from_secs_int(10));
        let append = Edit::Append {
            tracks: vec![track],
            clip,
        };
        let clips = p.apply(seq, append).unwrap().clips;
        let opacity = |p: &Project| p.sequence(seq).unwrap().clip(clips[0]).unwrap().opacity();
        let set = |p: &mut Project, value: f64| {
            let edit = set_level(p.sequence(seq).unwrap(), &clips, LevelField::Opacity, value);
            if let Some(edit) = edit {
                p.apply(seq, edit).unwrap();
            }
        };

        // A step up, and another right after it.
        set(&mut p, 70.0);
        assert!(p.undo());
        let undone = p.revision();
        set(&mut p, 60.0);
        assert_eq!(settle(&mut p, undone, true), Replaced::Applied);
        assert_eq!(opacity(&p).value, 0.6);
        assert!(p.undo());
        assert_eq!(opacity(&p).value, 1.0, "both were one step");

        // The first click of a double click moves the slider, the second resets it: as if
        // nothing had happened.
        set(&mut p, 30.0);
        assert!(p.undo());
        let undone = p.revision();
        let reset = reset_levels(p.sequence(seq).unwrap(), &clips, &[LevelField::Opacity]);
        assert!(reset.is_none());
        assert_eq!(settle(&mut p, undone, true), Replaced::TakenBack);
        assert_eq!(opacity(&p).value, 1.0);
        assert!(!p.redo(), "the click can't come back");
        assert_eq!(p.undo_label(), Some("Append"));

        // Refused: what was there before stays.
        set(&mut p, 30.0);
        assert!(p.undo());
        let undone = p.revision();
        assert_eq!(settle(&mut p, undone, false), Replaced::Refused);
        assert_eq!(opacity(&p).value, 0.3);
    }
}
