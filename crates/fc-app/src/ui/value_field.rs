//! The inspector's value box, made editable: drag left or right to scrub (one step per 2 px,
//! Shift for a tenth of that), double-click to type a value. A scrub previews live and applies
//! one change on release, so it is one undo step. The keys are in `value_keys.rs`.
//!
//! [`ValueScrub`] holds the drag arithmetic, which tests drive; the workspace owns which field
//! is scrubbed or typed into, and what a value means (see `grading.rs`).

use std::cell::RefCell;
use std::collections::HashMap;

use fc_core::ClipId;
use fc_timeline::TransitionId;
use gpui::{
    AnyElement, App, Context, CursorStyle, Div, Entity, FocusHandle, Focusable, MouseButton,
    MouseDownEvent, Pixels, Point, SharedString, Styled, Subscription, Window, div, prelude::*, px,
};

use crate::grade::GradeField;
use crate::levels::LevelField;
use crate::theme::{Theme, mono_font};
use crate::timecode::{copy_frames, parse_frames};
use crate::ui::TEXT_XS;
use crate::ui::text_input::{TextInput, TextInputEvent, TextModel};
use crate::ui::value_keys::{Step, ValueKeys};
use crate::workspace::Workspace;

/// Width and height of a value box.
pub const VALUE_W: f32 = 52.0;
pub const VALUE_H: f32 = 20.0;
/// Pointer travel per step while scrubbing.
pub const PX_PER_STEP: f32 = 2.0;
/// How strongly a value that can't be changed is drawn. Its focus ring is not dimmed.
pub(super) const BLOCKED: f32 = 0.6;
/// Around the box: easier to hit, and room for the focus ring.
const RIM: f32 = 2.0;

/// A value's range and step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValueSpec {
    pub default: f64,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    /// The step with Shift: usually a tenth.
    pub fine: f64,
}

impl ValueSpec {
    pub fn clamp(&self, v: f64) -> f64 {
        if v.is_finite() {
            v.clamp(self.min, self.max)
        } else {
            self.default
        }
    }

    /// `v` on the grid of `unit` (a step, or a fine step), without float noise.
    fn on_grid(v: f64, unit: f64) -> f64 {
        let steps = (v / unit).round();
        // Rounded to 1e-9 so 0.1 + 0.2 reads as 0.3 when compared or saved.
        (steps * unit * 1e9).round() / 1e9
    }

    /// `value` moved by `steps` steps (fine: small ones), on the grid and in range.
    pub fn stepped(&self, value: f64, steps: i32, fine: bool) -> f64 {
        let unit = if fine { self.fine } else { self.step };
        self.clamp(Self::on_grid(value + f64::from(steps) * unit, unit))
    }

    pub fn is_default(&self, value: f64) -> bool {
        (value - self.default).abs() < self.fine * 0.5
    }
}

/// One scrub of a value box, from mouse down to mouse up.
#[derive(Debug, Clone, PartialEq)]
pub struct ValueScrub {
    pub spec: ValueSpec,
    start: f64,
    /// Where the current stretch began: Shift pressed or released re-anchors, so switching
    /// to fine steps never jumps.
    anchor_x: f32,
    anchor_value: f64,
    fine: bool,
    value: f64,
}

impl ValueScrub {
    pub fn begin(spec: ValueSpec, value: f64, x: f32, fine: bool) -> ValueScrub {
        ValueScrub {
            spec,
            start: value,
            anchor_x: x,
            anchor_value: value,
            fine,
            value,
        }
    }

    /// The pointer is at `x`. Returns the new value when it changed.
    pub fn update(&mut self, x: f32, fine: bool) -> Option<f64> {
        if fine != self.fine {
            self.anchor_x = x;
            self.anchor_value = self.value;
            self.fine = fine;
        }
        let steps = ((x - self.anchor_x) / PX_PER_STEP).trunc() as i32;
        let next = self.spec.stepped(self.anchor_value, steps, fine);
        (next != self.value).then(|| {
            self.value = next;
            next
        })
    }

    #[cfg(test)]
    pub fn value(&self) -> f64 {
        self.value
    }

    /// The button was released: the value to apply, if it differs from where the scrub began.
    /// This is the scrub's only change to the project.
    pub fn finish(self) -> Option<f64> {
        (self.value != self.start).then_some(self.value)
    }
}

/// Parses a typed value: a number with an optional sign (`−` too), unit or `%`.
pub fn parse_number(text: &str) -> Option<f64> {
    let t = text
        .trim()
        .replace('\u{2212}', "-")
        .replace(',', ".")
        .trim_end_matches(|c: char| c.is_alphabetic() || c == '%' || c.is_whitespace())
        .to_string();
    let v: f64 = t.trim_start_matches('+').parse().ok()?;
    v.is_finite().then_some(v)
}

/// A value box: monospace, right-aligned, in the accent once its value is not the default.
/// `focused` draws the accent border; `active` (scrubbing) brightens the text.
pub fn value_box(
    value: impl Into<SharedString>,
    changed: bool,
    focused: bool,
    active: bool,
    theme: &Theme,
) -> Div {
    div()
        .w(px(VALUE_W))
        .h(px(VALUE_H))
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .px_1p5()
        .rounded(px(3.))
        .bg(theme.sunken)
        .border_1()
        .border_color(if focused || active {
            theme.accent
        } else {
            theme.border_soft
        })
        .font(mono_font())
        .text_size(px(TEXT_XS))
        .whitespace_nowrap()
        .overflow_hidden()
        .text_color(if active {
            theme.text
        } else if changed {
            theme.accent_text
        } else {
            theme.text_muted
        })
        .child(value.into())
}

/// What a value field edits. Each kind says what its value means in `value_of` and
/// `set_value`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueKey {
    Grade(GradeField),
    Level(LevelField),
    /// The text size of a title's row.
    TitleSize(usize),
    /// A transition's duration, in frames. It names the transition: a typed value is applied
    /// when a click elsewhere takes the keyboard, and that click may select another one.
    TransitionDuration(TransitionId),
}

impl ValueKey {
    fn id(self) -> usize {
        match self {
            ValueKey::Grade(f) => f as usize,
            ValueKey::Level(f) => 100 + f as usize,
            ValueKey::TitleSize(row) => 200 + row,
            ValueKey::TransitionDuration(_) => 300,
        }
    }

    /// The box's width: gains need room for their sign, decimals and unit.
    pub fn width(self) -> f32 {
        match self {
            ValueKey::Level(LevelField::Gain) => 70.0,
            _ => VALUE_W,
        }
    }
}

/// A value being typed into: the field shows a text input until `Enter`, `Esc` or a click
/// elsewhere.
pub struct Typing {
    pub key: ValueKey,
    pub input: Entity<TextInput>,
    /// Gets the keyboard back after `Enter` or `Esc`: the slider or field typing began on.
    back: FocusHandle,
    _events: Subscription,
}

/// Which value field is scrubbed or typed into, and what keys change.
#[derive(Default)]
pub struct ValueEdit {
    pub scrub: Option<(ValueKey, ValueScrub)>,
    pub typing: Option<Typing>,
    pub keys: ValueKeys,
    /// The fields' places in the Tab order, by [`ValueKey::id`].
    fields: RefCell<HashMap<usize, FocusHandle>>,
}

impl ValueEdit {
    /// Forgets a scrub: the project changed under it, which ends its preview. A grade's
    /// preview is its own drag, which goes on.
    pub fn drop_scrub(&mut self) {
        self.scrub
            .take_if(|(key, _)| !matches!(key, ValueKey::Grade(_)));
        self.keys.drop_held();
    }

    fn field(&self, key: ValueKey, cx: &App) -> FocusHandle {
        self.fields
            .borrow_mut()
            .entry(key.id())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }
}

impl Workspace {
    /// The value's range and its value now (the live one while it is scrubbed), or `None`
    /// when there is nothing to edit (no clip to grade).
    pub fn value_of(&self, key: ValueKey) -> Option<(ValueSpec, f64)> {
        match key {
            ValueKey::Grade(field) => self.grade_value(field),
            ValueKey::Level(field) => self
                .level(field)
                .filter(|l| l.blocked.is_none())
                .map(|l| (l.spec, l.value)),
            ValueKey::TitleSize(row) => self.title_size(row),
            ValueKey::TransitionDuration(id) => self.transition_duration(id),
        }
    }

    /// Several clips are selected and their values differ: setting any value, also the one
    /// `value_of` reports, changes something.
    pub(super) fn value_mixed(&self, key: ValueKey) -> bool {
        match key {
            ValueKey::Grade(_) | ValueKey::TitleSize(_) | ValueKey::TransitionDuration(_) => false,
            ValueKey::Level(field) => self.level(field).is_some_and(|l| l.mixed),
        }
    }

    /// The clips whose value `key` is now.
    pub(super) fn value_clips(&self, key: ValueKey) -> Vec<ClipId> {
        match key {
            ValueKey::Grade(_) => self.grade_target().into_iter().collect(),
            ValueKey::Level(field) => self.level_targets(field.kind()),
            ValueKey::TitleSize(_) => self.selection.first_clip().into_iter().collect(),
            // The key names it.
            ValueKey::TransitionDuration(_) => Vec::new(),
        }
    }

    /// What `key` is called where no label is drawn next to it, as for screen readers.
    pub(super) fn value_name(&self, key: ValueKey) -> String {
        match key {
            ValueKey::Grade(GradeField::LutStrength) => "LUT strength".into(),
            ValueKey::Grade(field) => field.label().into(),
            ValueKey::Level(field) => field.label().into(),
            ValueKey::TitleSize(row) => match self.title_row_label(row) {
                Some(label) => format!("{label}, text size"),
                None => "Text size".into(),
            },
            ValueKey::TransitionDuration(_) => "Duration".into(),
        }
    }

    fn value_text(&self, key: ValueKey, value: f64) -> String {
        match key {
            ValueKey::Grade(field) => field.display(value),
            ValueKey::Level(field) => field.text(value, self.rate()),
            ValueKey::TitleSize(_) => format!("{value:.1}%"),
            ValueKey::TransitionDuration(_) => copy_frames(value as i64, self.rate()),
        }
    }

    fn value_from_text(&self, key: ValueKey, text: &str) -> Option<f64> {
        match key {
            ValueKey::Grade(field) => field.parse_display(text),
            ValueKey::Level(field) => field.parse(text, self.rate()),
            ValueKey::TitleSize(_) => parse_number(text),
            ValueKey::TransitionDuration(_) => parse_frames(text, self.rate()).map(|n| n as f64),
        }
    }

    /// Sets the value as one undo step.
    pub fn set_value(&mut self, key: ValueKey, value: f64, cx: &mut Context<Self>) {
        match key {
            ValueKey::Grade(field) => self.change_grade(cx, |g| field.set(g, value)),
            ValueKey::Level(field) => self.set_level_value(field, value, cx),
            ValueKey::TitleSize(row) => self.set_title_size(row, value, cx),
            ValueKey::TransitionDuration(id) => self.set_transition_duration(id, value, cx),
        }
    }

    /// Puts the value back to its default as one undo step.
    pub(super) fn reset_value(&mut self, key: ValueKey, cx: &mut Context<Self>) {
        match key {
            // Every clip has its own default.
            ValueKey::Level(field) => self.reset_level_fields(&[field], cx),
            _ => {
                if let Some((spec, _)) = self.value_of(key) {
                    self.set_value(key, spec.default, cx);
                }
            }
        }
    }

    /// A mouse button went down at `at`: anywhere but in the field being typed into, that
    /// commits what is typed, to the clips it was typed for: the click may select others.
    pub(crate) fn end_value_typing_unless_at(
        &mut self,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_key_steps(cx);
        let Some(t) = &self.values.typing else {
            return;
        };
        let (key, input) = (t.key, t.input.read(cx));
        if !input.contains(at) {
            let text = input.text().to_string();
            self.commit_typing(key, &text, false, window, cx);
        }
    }

    /// Esc: drops the value being scrubbed. Returns whether there was one.
    pub(crate) fn cancel_scrub(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((key, scrub)) = self.values.scrub.take() else {
            return false;
        };
        // A grade's picture is regraded only by its preview.
        self.preview_value(key, scrub.start, cx);
        self.end_value_preview(key, false, cx);
        cx.notify();
        true
    }

    /// Starts the live preview of a scrub. Returns false when there is nothing to scrub.
    pub(super) fn begin_value_preview(&mut self, key: ValueKey, cx: &mut Context<Self>) -> bool {
        match key {
            ValueKey::Grade(field) => self.begin_grade_scrub(field, cx),
            ValueKey::Level(field) => self.begin_level(field, cx),
            ValueKey::TitleSize(_) => true,
            ValueKey::TransitionDuration(id) => self.sequence().transition(id).is_some(),
        }
    }

    pub(super) fn preview_value(&mut self, key: ValueKey, value: f64, cx: &mut Context<Self>) {
        match key {
            ValueKey::Grade(_) => self.grade_scrub_to(value),
            ValueKey::Level(_) => self.level_to(value, cx),
            ValueKey::TitleSize(row) => self.preview_title_size(row, value, cx),
            ValueKey::TransitionDuration(id) => self.preview_transition_duration(id, value, cx),
        }
    }

    /// Ends the live preview: applies it as one edit when `apply`, else drops it.
    pub(super) fn end_value_preview(&mut self, key: ValueKey, apply: bool, cx: &mut Context<Self>) {
        match key {
            ValueKey::Grade(_) => {
                if apply {
                    self.grade_drag_end(cx);
                } else {
                    self.grade.drag = None;
                }
            }
            ValueKey::Level(_) => self.end_level(apply, cx),
            ValueKey::TitleSize(_) if apply => self.commit_title_draft(cx),
            ValueKey::TitleSize(_) => self.drop_title_draft(cx),
            ValueKey::TransitionDuration(id) => self.end_transition_duration(id, apply, cx),
        }
    }

    /// Mouse down on a value box: a scrub starts; a double click types instead.
    pub fn value_mouse_down(
        &mut self,
        key: ValueKey,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if e.click_count >= 2 {
            self.values.scrub = None;
            self.start_typing(key, window, cx);
            return;
        }
        let Some((spec, value)) = self.value_of(key) else {
            return;
        };
        if !self.begin_value_preview(key, cx) {
            return;
        }
        let x = f32::from(e.position.x);
        self.values.scrub = Some((key, ValueScrub::begin(spec, value, x, e.modifiers.shift)));
        cx.notify();
    }

    pub fn value_scrub_move(&mut self, x: Pixels, shift: bool, cx: &mut Context<Self>) {
        let Some((key, scrub)) = self.values.scrub.as_mut() else {
            return;
        };
        let key = *key;
        if let Some(v) = scrub.update(f32::from(x), shift) {
            self.preview_value(key, v, cx);
            cx.notify();
        }
    }

    /// Mouse up: a scrub that changed the value applies it once; a click without a change
    /// gives the field the keyboard for `↑`/`↓`.
    pub fn value_scrub_end(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, scrub)) = self.values.scrub.take() else {
            return;
        };
        let changed = scrub.finish().is_some();
        self.end_value_preview(key, changed, cx);
        if !changed {
            window.focus(&self.values.field(key, cx), cx);
        }
        cx.notify();
    }

    pub(crate) fn start_typing(
        &mut self,
        key: ValueKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, value)) = self.value_of(key) else {
            return;
        };
        // Different values have no one text to start from.
        let text = if self.value_mixed(key) {
            String::new()
        } else {
            self.value_text(key, value)
        };
        let name = self.value_name(key);
        // From a double click, which left the keyboard with the editor, it goes to the field.
        let back = window
            .focused(cx)
            .filter(|f| *f != self.editor_focus)
            .unwrap_or_else(|| self.values.field(key, cx));
        let input = cx.new(|cx| {
            TextInput::new(TextModel::new(text, false), window, cx)
                .with_mono()
                .named(name)
        });
        let events = cx.subscribe_in(&input, window, move |this, _, event, window, cx| {
            this.typing_event(key, event, window, cx)
        });
        input.update(cx, |i, cx| i.focus_all(window, cx));
        self.values.typing = Some(Typing {
            key,
            input,
            back,
            _events: events,
        });
        cx.notify();
    }

    fn typing_event(
        &mut self,
        key: ValueKey,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self
            .values
            .typing
            .as_ref()
            .filter(|t| t.key == key)
            .map(|t| t.input.clone())
        else {
            return;
        };
        // Still focused: Enter or Esc. Not: a click elsewhere took the keyboard.
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        match event {
            TextInputEvent::Commit(text) => self.commit_typing(key, text, focused, window, cx),
            TextInputEvent::Cancel => {
                self.cancel_key_steps(cx);
                self.close_typing(focused, window, cx);
            }
            TextInputEvent::Step(steps) => {
                // From what is typed, once it is a value.
                let typed = Some(input.read(cx))
                    .filter(|i| i.model.is_changed())
                    .and_then(|i| self.value_from_text(key, i.text()));
                self.step_from(key, Step::By(*steps), typed, cx);
                if let Some((_, v)) = self.value_of(key) {
                    let text = self.value_text(key, v);
                    input.update(cx, |i, cx| {
                        let typed = 0..i.text().len();
                        i.model.replace(Some(typed), &text);
                        i.model.select_all();
                        i.set_invalid(false, cx);
                        cx.notify();
                    });
                }
            }
            TextInputEvent::Changed => input.update(cx, |i, cx| i.set_invalid(false, cx)),
        }
    }

    /// Sets what is typed into `key`'s field. `focused`: the field still has the keyboard.
    fn commit_typing(
        &mut self,
        key: ValueKey,
        text: &str,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_key_steps(cx);
        // Nothing typed over differing values: they stay.
        if text.trim().is_empty() && self.value_mixed(key) {
            self.close_typing(focused, window, cx);
            return;
        }
        match self.value_from_text(key, text) {
            Some(v) => {
                self.close_typing(focused, window, cx);
                if let Some((spec, old)) = self.value_of(key) {
                    let v = spec.clamp(v);
                    if v != old || self.value_mixed(key) {
                        self.set_value(key, v, cx);
                    }
                }
            }
            // Not a number: say so with the border and keep the field, or drop the text when
            // the user went elsewhere.
            None if focused => {
                if let Some(t) = &self.values.typing {
                    t.input.update(cx, |i, cx| i.set_invalid(true, cx));
                }
            }
            None => self.close_typing(false, window, cx),
        }
    }

    fn close_typing(&mut self, refocus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.values.typing.take() {
            if refocus {
                window.focus(&t.back, cx);
            }
            cx.notify();
        }
    }

    /// The value box for `key`: drag to scrub, double-click or `Enter` to type, `↑`/`↓` to
    /// step while it has the keyboard, which a click gives it too.
    pub fn render_value_field(
        &self,
        key: ValueKey,
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(t) = self.values.typing.as_ref().filter(|t| t.key == key) {
            return div()
                .w(px(key.width() + 8.))
                .flex_none()
                .child(t.input.clone())
                .into_any_element();
        }
        let Some((spec, value)) = self.value_of(key) else {
            return value_box("\u{2014}", false, false, false, theme)
                .w(px(key.width()))
                .opacity(BLOCKED)
                .into_any_element();
        };
        let focus = self.values.field(key, cx);
        let active = self.values.scrub.as_ref().is_some_and(|(k, _)| *k == key);
        let mixed = self.value_mixed(key);
        let text = if mixed {
            "Mixed".to_string()
        } else {
            self.value_text(key, value)
        };
        let shown = value_box(
            text.clone(),
            mixed || !spec.is_default(value),
            focus.is_focused(window),
            active,
            theme,
        )
        .w(px(key.width()));
        let field = rim(key)
            .child(shown)
            .cursor(CursorStyle::ResizeLeftRight)
            .tooltip(crate::ui::tooltip(
                "Drag to change (Shift for fine steps), double-click to type",
                None,
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    this.value_mouse_down(key, e, window, cx);
                    cx.stop_propagation();
                }),
            );
        self.keyed_value(field, key, false, text, theme, cx)
            .track_focus(&focus)
            .into_any_element()
    }

    /// A value box showing `text` that can't be changed now, because of `why`: a stop for Tab
    /// that says so.
    pub(super) fn render_blocked_value(
        &self,
        key: ValueKey,
        text: String,
        why: String,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shown = value_box(text.clone(), false, false, false, theme)
            .w(px(key.width()))
            .opacity(BLOCKED);
        self.keyed_value(rim(key).child(shown), key, false, text, theme, cx)
            .aria_description(why)
            .into_any_element()
    }
}

/// The space a value box is in: a little larger, so it is easier to hit.
fn rim(key: ValueKey) -> gpui::Stateful<Div> {
    div()
        .id(("value-field", key.id()))
        .flex_none()
        .p(px(RIM))
        .m(px(-RIM))
        .rounded(px(3. + RIM))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERCENT: ValueSpec = ValueSpec {
        default: 1.0,
        min: 0.0,
        max: 2.0,
        step: 0.01,
        fine: 0.001,
    };

    #[test]
    fn a_scrub_is_one_change_on_release() {
        let mut s = ValueScrub::begin(PERCENT, 1.0, 100.0, false);
        // Moves within one step change nothing.
        assert_eq!(s.update(101.0, false), None);
        // 10 px right is 5 steps.
        assert_eq!(s.update(110.0, false), Some(1.05));
        assert_eq!(s.update(111.0, false), None);
        assert_eq!(s.update(90.0, false), Some(0.95));
        // Back where it started: releasing applies nothing.
        assert_eq!(s.update(100.0, false), Some(1.0));
        assert_eq!(s.clone().finish(), None);
        // Many moves, one value on release.
        for x in 100..=310 {
            s.update(x as f32, false);
        }
        assert_eq!(s.value(), 2.0, "clamped at the top");
        assert_eq!(s.finish(), Some(2.0));
    }

    /// An undo in the middle of a scrub ends it: the next move must not start changing the
    /// clip again.
    #[test]
    fn a_change_to_the_project_ends_a_scrub() {
        let scrub = |key| ValueEdit {
            scrub: Some((key, ValueScrub::begin(PERCENT, 1.0, 0.0, false))),
            ..ValueEdit::default()
        };
        for (key, stays) in [
            (ValueKey::TitleSize(0), false),
            (ValueKey::Level(LevelField::Gain), false),
            (ValueKey::TransitionDuration(TransitionId(7)), false),
            (ValueKey::Grade(GradeField::Exposure), true),
        ] {
            let mut values = scrub(key);
            values.drop_scrub();
            assert_eq!(values.scrub.is_some(), stays, "{key:?}");
        }
    }

    #[test]
    fn shift_scrubs_in_tenths_without_jumping() {
        let mut s = ValueScrub::begin(PERCENT, 1.0, 0.0, false);
        assert_eq!(s.update(20.0, false), Some(1.1));
        // Shift pressed at 20 px: the value stays, then moves a tenth as fast.
        assert_eq!(s.update(20.0, true), None);
        assert_eq!(s.update(40.0, true), Some(1.11));
        // Released: coarse again from here.
        assert_eq!(s.update(40.0, false), None);
        assert_eq!(s.update(44.0, false), Some(1.13));
        assert_eq!(s.finish(), Some(1.13));
    }

    #[test]
    fn steps_typing_and_defaults() {
        assert_eq!(PERCENT.stepped(1.0, 1, false), 1.01);
        assert_eq!(PERCENT.stepped(1.0, -1, true), 0.999);
        assert_eq!(PERCENT.stepped(0.0, -1, false), 0.0);
        assert!(PERCENT.is_default(1.0));
        assert!(!PERCENT.is_default(1.01));
        assert_eq!(PERCENT.clamp(f64::NAN), 1.0);

        assert_eq!(parse_number("+0.50"), Some(0.5));
        assert_eq!(parse_number("\u{2212}1.25"), Some(-1.25));
        assert_eq!(parse_number(" 85% "), Some(85.0));
        assert_eq!(parse_number("-3.5 dB"), Some(-3.5));
        assert_eq!(parse_number("1,5"), Some(1.5));
        assert_eq!(parse_number("abc"), None);
        assert_eq!(parse_number(""), None);
        assert_eq!(parse_number("inf"), None);
    }
}
