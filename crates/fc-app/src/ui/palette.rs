//! Command palette: type to filter every command, Enter to run, Esc to close.
//!
//! The query is a [`TextInput`], so it has the caret, clipboard, undo and input method (IME) of
//! every other text field. It keeps the keyboard while the arrows move through the commands.

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, Role, Styled, Subscription, Window, div, prelude::*, px,
};

use crate::commands::{self, COMMANDS, fuzzy_score};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::ui::text_input::{Confirm, TextInput, TextInputEvent, TextModel};
use crate::ui::{TEXT_XS, icon, keycap};
use crate::workspace::Workspace;

const MAX_ROWS: usize = 14;
const TOP: f32 = 72.0;
const INPUT_H: f32 = 42.0;
const ROW_H: f32 = 30.0;
const ROW_GAP: f32 = 1.0;
const FOOTER_H: f32 = 28.0;
/// Far longer than any command's name.
const QUERY_CHARS: usize = 100;

/// The open palette.
pub struct PaletteState {
    input: Entity<TextInput>,
    focus: FocusHandle,
    /// The row Enter runs, among the matches.
    selected: usize,
    _events: Subscription,
}

impl PaletteState {
    pub fn focus(&self) -> &FocusHandle {
        &self.focus
    }
}

/// Rows shown in a window `height` high: a small window, or a large one at 200 % scaling, has
/// room for fewer, and the last must not be cut off.
fn rows_that_fit(height: f32) -> usize {
    // The panel's border, the list's padding and a margin below.
    let rest = TOP + INPUT_H + FOOTER_H + 2.0 + 8.0 + 12.0;
    (((height - rest) / (ROW_H + ROW_GAP)) as usize).clamp(3, MAX_ROWS)
}

/// The row after the arrow that `Step(up)` stands for, of `rows`.
fn beside(selected: usize, up: i32, rows: usize) -> usize {
    let last = rows.saturating_sub(1);
    if up > 0 {
        selected.saturating_sub(1).min(last)
    } else {
        (selected + 1).min(last)
    }
}

impl Workspace {
    pub fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_some() {
            self.close_palette(window, cx);
            return;
        }
        // A dialog has the keyboard to itself until it is answered.
        if self.report.is_some() || self.bin.dialog.is_some() {
            return;
        }
        self.menu = None;
        let input = cx.new(|cx| {
            let model = TextModel::new("", false).with_max_chars(QUERY_CHARS);
            let mut input = TextInput::new(model, window, cx).bare().named("Command");
            input.set_placeholder("Type a command\u{2026}", cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            this.palette_input_event(event, window, cx)
        });
        let focus = input.focus_handle(cx);
        window.focus(&focus, cx);
        self.palette = Some(PaletteState {
            input,
            focus,
            selected: 0,
            _events: events,
        });
        cx.notify();
    }

    /// Indices into [`COMMANDS`] matching the query, best first.
    fn palette_matches(&self, cx: &App) -> Vec<usize> {
        let query = self
            .palette
            .as_ref()
            .map_or("", |p| p.input.read(cx).text());
        let mut scored: Vec<(u32, usize)> = COMMANDS
            .iter()
            .enumerate()
            .filter_map(|(i, c)| fuzzy_score(c.label, query).map(|s| (s, i)))
            .collect();
        if !query.is_empty() {
            scored.sort_by_key(|&(s, i)| (s, i));
        }
        scored.into_iter().map(|(_, i)| i).collect()
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        window.focus(&self.editor_focus, cx);
        cx.notify();
    }

    fn run_command(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_palette(window, cx);
        if let Some(cmd) = COMMANDS.get(index) {
            let run = self.chosen_on_this_page((cmd.action)().name(), cmd.run);
            run(self, window, cx);
        }
    }

    fn palette_input_event(
        &mut self,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self.palette_matches(cx).len();
        let Some(state) = self.palette.as_mut() else {
            return;
        };
        match event {
            TextInputEvent::Changed => state.selected = 0,
            TextInputEvent::Step(up) => state.selected = beside(state.selected, *up, matches),
            TextInputEvent::Cancel => self.close_palette(window, cx),
            // The window lost the keyboard: nothing was chosen. Enter goes to `run_selected`.
            TextInputEvent::Commit(_) => {}
        }
        cx.notify();
    }

    /// Enter runs the selected command.
    fn run_selected(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let selected = self.palette.as_ref().map_or(0, |p| p.selected);
        if let Some(&i) = self.palette_matches(cx).get(selected) {
            self.run_command(i, window, cx);
        }
    }

    /// `height`: the window's.
    pub fn render_palette(
        &mut self,
        height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.palette.as_ref()?;
        let mac = self.is_mac(cx);
        let matches = self.palette_matches(cx);
        let selected = state.selected.min(matches.len().saturating_sub(1));
        // Keep the selected row visible.
        let shown = rows_that_fit(height);
        let first = selected.saturating_sub(shown - 1);
        let rows = matches
            .iter()
            .enumerate()
            .skip(first)
            .take(shown)
            .map(|(pos, &i)| {
                let cmd = &COMMANDS[i];
                let active = pos == selected;
                let hover = theme.hover;
                div()
                    .id(("palette-row", i))
                    .role(Role::ListBoxOption)
                    .aria_label(cmd.label)
                    .aria_selected(active)
                    .aria_position_in_set(pos + 1)
                    .aria_size_of_set(matches.len())
                    .when_some(commands::shortcut(cmd, mac), |d, k| d.aria_keyshortcuts(k))
                    .relative()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .h(px(ROW_H))
                    .mx_1()
                    .px_2p5()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .map(|d| {
                        if active {
                            d.bg(theme.accent_soft)
                        } else {
                            d.hover(move |s| s.bg(hover))
                        }
                    })
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(if active { theme.text } else { theme.text_muted })
                            .child(cmd.label),
                    )
                    .children(commands::shortcut(cmd, mac).map(|k| keycap(k, theme)))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.run_command(i, window, cx)),
                    )
            })
            .collect::<Vec<_>>();
        let empty = matches.is_empty();
        let count = matches.len();
        // Screen readers follow the keyboard, which stays in the field.
        let chosen = matches
            .get(selected)
            .map_or("No matching command".into(), |&i| {
                format!("{}, {} of {count}", COMMANDS[i].label, selected + 1).into()
            });
        state
            .input
            .update(cx, |input, _| input.set_description(Some(chosen)));
        let input = div()
            .h(px(INPUT_H))
            .flex()
            .items_center()
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(icon(Icon::Search, 15., theme.text_dim))
            .child(div().flex_1().min_w_0().child(state.input.clone()))
            .child(
                div()
                    .flex_none()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .child(format!(
                        "{count} {}",
                        if count == 1 { "command" } else { "commands" }
                    )),
            );
        let palette = div()
            .id("palette")
            .role(Role::Dialog)
            .aria_label("Command palette")
            .key_context("Palette")
            .capture_action(cx.listener(Self::run_selected))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .w(px(580.))
            .max_w_full()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .border_1()
            .border_color(theme.border)
            .rounded(px(8.))
            .shadow_lg()
            .overflow_hidden()
            .child(input)
            .child(
                div()
                    .id("palette-rows")
                    .role(Role::ListBox)
                    .aria_label("Commands")
                    .py_1()
                    .flex()
                    .flex_col()
                    .gap(px(ROW_GAP))
                    .children(rows)
                    .when(empty, |d| {
                        d.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_color(theme.text_dim)
                                .child("No matching command"),
                        )
                    }),
            )
            .child(
                div()
                    .h(px(FOOTER_H))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .border_t_1()
                    .border_color(theme.border_soft)
                    .bg(theme.bar)
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .child(keycap("\u{2191}\u{2193}", theme))
                    .child("to move")
                    .child(div().w(px(6.)))
                    .child(keycap("Enter", theme))
                    .child("to run")
                    .child(div().w(px(6.)))
                    .child(keycap("Esc", theme))
                    .child("to close"),
            );
        Some(
            div()
                .id("palette-backdrop")
                .absolute()
                .inset_0()
                // A click beside the palette closes it, and reaches nothing under it.
                .occlude()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(TOP))
                .bg(gpui::black().opacity(if theme.dark { 0.3 } else { 0.14 }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.close_palette(window, cx)
                    }),
                )
                .child(palette)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_stay_on_the_rows() {
        assert_eq!(beside(0, 1, 5), 0);
        assert_eq!(beside(3, 1, 5), 2);
        assert_eq!(beside(3, -1, 5), 4);
        assert_eq!(beside(4, -1, 5), 4);
        assert_eq!(beside(0, -1, 0), 0, "nothing matches");
    }

    #[test]
    fn the_last_row_is_never_below_the_window() {
        assert_eq!(rows_that_fit(900.0), MAX_ROWS);
        assert_eq!(rows_that_fit(600.0), MAX_ROWS);
        // 1920x1080 at 200 %, maximized: about 460 left.
        assert_eq!(rows_that_fit(460.0), 9);
        for h in 280..1200 {
            let n = rows_that_fit(h as f32) as f32;
            assert!(
                TOP + INPUT_H + n * (ROW_H + ROW_GAP) + FOOTER_H <= h as f32,
                "{h}"
            );
        }
    }
}
