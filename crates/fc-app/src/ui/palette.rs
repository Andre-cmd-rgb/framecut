//! Command palette: type to filter every command, Enter to run, Esc to close.

use gpui::{
    AnyElement, Context, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement,
    Styled, Window, div, prelude::*, px,
};

use crate::commands::{self, COMMANDS, fuzzy_score};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::ui::{TEXT_XS, icon, keycap};
use crate::workspace::Workspace;

const MAX_ROWS: usize = 14;

impl Workspace {
    /// Indices into [`COMMANDS`] matching the query, best first.
    pub fn palette_matches(&self) -> Vec<usize> {
        let query = self.palette.as_ref().map_or("", |p| p.query.as_str());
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
            (cmd.run)(self, window, cx);
        }
    }

    fn palette_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.palette.as_mut() else {
            return;
        };
        let m = &e.keystroke.modifiers;
        match e.keystroke.key.as_str() {
            "escape" => self.close_palette(window, cx),
            "enter" => {
                let matches = self.palette_matches();
                let selected = self.palette.as_ref().map_or(0, |p| p.selected);
                if let Some(&i) = matches.get(selected) {
                    self.run_command(i, window, cx);
                }
            }
            "up" => {
                state.selected = state.selected.saturating_sub(1);
                cx.notify();
            }
            "down" => {
                let n = self.palette_matches().len();
                if let Some(state) = self.palette.as_mut() {
                    state.selected = (state.selected + 1).min(n.saturating_sub(1));
                }
                cx.notify();
            }
            "backspace" => {
                state.query.pop();
                state.selected = 0;
                cx.notify();
            }
            _ => {
                if m.control || m.platform || (m.alt && !e.prefer_character_input) {
                    return;
                }
                if let Some(ch) = e.keystroke.key_char.as_deref()
                    && !ch.chars().any(char::is_control)
                {
                    state.query.push_str(ch);
                    state.selected = 0;
                    cx.notify();
                }
            }
        }
        cx.stop_propagation();
    }

    pub fn render_palette(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.palette.as_ref()?;
        let mac = self.is_mac(cx);
        let matches = self.palette_matches();
        let selected = state.selected.min(matches.len().saturating_sub(1));
        // Keep the selected row visible.
        let first = selected.saturating_sub(MAX_ROWS - 1);
        let rows = matches
            .iter()
            .enumerate()
            .skip(first)
            .take(MAX_ROWS)
            .map(|(pos, &i)| {
                let cmd = &COMMANDS[i];
                let active = pos == selected;
                let hover = theme.hover;
                div()
                    .id(("palette-row", i))
                    .relative()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .h(px(30.))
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.run_command(i, window, cx);
                        }),
                    )
            })
            .collect::<Vec<_>>();
        let empty = matches.is_empty();
        let count = matches.len();
        let query = state.query.clone();
        let input = div()
            .h(px(42.))
            .flex()
            .items_center()
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(icon(Icon::Search, 15., theme.text_dim))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(1.))
                    .child(if query.is_empty() {
                        div()
                            .text_color(theme.text_dim)
                            .child("Type a command\u{2026}")
                    } else {
                        div().child(query)
                    })
                    // The caret sits after the text, where typing goes.
                    .when(!state.query.is_empty(), |d| {
                        d.child(div().w(px(1.)).h(px(16.)).bg(theme.accent))
                    }),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .child(format!(
                        "{count} {}",
                        if count == 1 { "command" } else { "commands" }
                    )),
            );
        let palette = div()
            .id("palette")
            .key_context("Palette")
            .track_focus(&self.palette_focus)
            .on_key_down(cx.listener(Self::palette_key))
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
                    .py_1()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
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
                    .h(px(28.))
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
                .flex()
                .flex_col()
                .items_center()
                .pt(px(72.))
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
