//! The inspector's level controls: opacity and fades in the Cut tab, gain and fades in the
//! Audio tab. What they act on and what they change is in `levels.rs`.

use std::rc::Rc;

use gpui::{
    AnyElement, Context, CursorStyle, Div, IntoElement, MouseButton, MouseDownEvent, Window,
    canvas, div, prelude::*, px,
};

use crate::commands::{self, Command, command_for};
use crate::icons::Icon;
use crate::levels::{Level, LevelField};
use crate::theme::Theme;
use crate::ui::inspector::{LABEL_W, note, section_with, slider_body};
use crate::ui::value_field::{ValueKey, value_box};
use crate::ui::{TEXT_SMALL, command_tooltip, icon_button, tooltip};
use crate::workspace::Workspace;

impl Workspace {
    /// Opacity and fades of the selected pictures, or `None` when only sound is selected.
    pub(super) fn render_composite(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let opacity = self.level(LevelField::Opacity)?;
        let changed = self.levels_changed(&LevelField::VIDEO);
        let reset = (changed && opacity.blocked.is_none()).then(|| {
            icon_button("composite-reset", Icon::Reset, theme)
                .size(px(20.))
                .tooltip(tooltip("Reset opacity and fades", None))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reset_level_fields(&LevelField::VIDEO, cx);
                }))
                .into_any_element()
        });
        Some(
            section_with("Composite", reset, theme)
                .child(self.level_row(LevelField::Opacity, opacity, theme, window, cx))
                .children(self.fade_rows(
                    [LevelField::VideoFadeIn, LevelField::VideoFadeOut],
                    theme,
                    window,
                    cx,
                )),
        )
    }

    /// The Audio tab: gain and fades of the selected clips' sound.
    pub(super) fn render_audio_tab(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(gain) = self.level(LevelField::Gain) else {
            return note("Select a clip with sound to set its level.", theme).into_any_element();
        };
        let open = gain.blocked.is_none();
        const FADES: [LevelField; 2] = [LevelField::AudioFadeIn, LevelField::AudioFadeOut];
        let reset_gain = (open && gain.changed).then(|| {
            self.reset_button(
                "gain-reset",
                command_for::<commands::ResetGain>(),
                theme,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| this.reset_gain(window, cx)))
            .into_any_element()
        });
        let reset_fades = (open && self.levels_changed(&FADES)).then(|| {
            icon_button("fades-reset", Icon::Reset, theme)
                .size(px(20.))
                .tooltip(tooltip("Remove the fades", None))
                .on_click(cx.listener(|this, _, _, cx| this.reset_level_fields(&FADES, cx)))
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .child(
                section_with("Level", reset_gain, theme).child(self.level_row(
                    LevelField::Gain,
                    gain,
                    theme,
                    window,
                    cx,
                )),
            )
            .child(
                section_with("Fades", reset_fades, theme)
                    .children(self.fade_rows(FADES, theme, window, cx)),
            )
            .into_any_element()
    }

    pub(super) fn fade_rows(
        &self,
        fields: [LevelField; 2],
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        fields
            .into_iter()
            .filter_map(|f| Some((f, self.level(f)?)))
            .map(|(f, level)| self.level_row(f, level, theme, window, cx))
            .collect()
    }

    fn levels_changed(&self, fields: &[LevelField]) -> bool {
        fields
            .iter()
            .filter_map(|f| self.level(*f))
            .any(|l| l.changed)
    }

    fn reset_button(
        &self,
        id: &'static str,
        command: Option<&'static Command>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        icon_button(id, Icon::Reset, theme)
            .size(px(20.))
            .tooltip(command_tooltip(command, self.is_mac(cx)))
    }

    /// A label, a slider (opacity and gain) and the value. Shown dimmed, with the reason in a
    /// tooltip, when it can't be changed.
    fn level_row(
        &self,
        field: LevelField,
        level: Level,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let blocked = level.blocked.as_ref().map(|b| self.level_blocked_text(b));
        let has_slider = field.edge().is_none();
        let live = self.levels.drag.as_ref().is_some_and(|d| d.field == field);
        let label = div()
            .id(("level-label", field as usize))
            .w(px(LABEL_W))
            .flex_none()
            .text_color(if level.changed || live {
                theme.text
            } else {
                theme.text_muted
            })
            .child(field.label());
        // Double-click the label: back to what a new clip has, as on the slider.
        let label = if blocked.is_none() {
            label.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    if e.click_count >= 2 {
                        this.reset_level_fields(&[field], cx);
                    }
                }),
            )
        } else {
            label
        };
        let value = match &blocked {
            Some(_) if level.has_value() => {
                value_box(self.level_text(field, &level), false, false, false, theme)
                    .w(px(ValueKey::Level(field).width()))
                    .into_any_element()
            }
            Some(_) => value_box("\u{2014}", false, false, false, theme)
                .w(px(ValueKey::Level(field).width()))
                .into_any_element(),
            None => self.render_value_field(ValueKey::Level(field), window, theme, cx),
        };
        let row = div()
            .id(("level-row", field as usize))
            .flex()
            .items_center()
            .gap_2()
            .h(px(if has_slider { 28. } else { 24. }))
            .text_size(px(TEXT_SMALL))
            .child(label)
            .map(|d| {
                if has_slider {
                    d.child(self.level_slider(field, &level, live, blocked.is_none(), theme, cx))
                } else {
                    d.child(div().flex_1())
                }
            })
            .child(value);
        match blocked {
            Some(why) => row.opacity(0.6).tooltip(tooltip(why, None)),
            None => row,
        }
        .into_any_element()
    }

    fn level_slider(
        &self,
        field: LevelField,
        level: &Level,
        live: bool,
        enabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let at = field.fraction(level.value) as f32;
        let neutral = field.fraction(level.spec.default) as f32;
        let track = div()
            .id(("level-slider", field as usize))
            .flex_1()
            .h(px(18.))
            .relative();
        let body = slider_body(None, at, neutral, live, theme);
        if !enabled {
            return track.child(body).into_any_element();
        }
        let cells = Rc::clone(&self.levels.sliders);
        track
            .cursor(CursorStyle::ResizeLeftRight)
            .child(
                canvas(
                    move |b, _, _| {
                        cells.borrow_mut().insert(field, b);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(body)
            .tooltip(tooltip(
                format!("{}: drag to change, double-click to reset", field.label()),
                None,
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.level_slider_down(field, e.position.x, e.click_count, cx);
                    cx.stop_propagation();
                }),
            )
            .into_any_element()
    }
}
