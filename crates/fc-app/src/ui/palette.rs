//! Command palette: type to filter every command, Enter to run, Esc to close.

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement, Styled, Window, div, prelude::*, px,
};

use crate::commands::{self, COMMANDS, fuzzy_score};
use crate::theme::Theme;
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
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(28.))
                    .px_3()
                    .cursor_pointer()
                    .when(active, |d| d.bg(theme.accent_soft))
                    .hover(move |s| s.bg(hover))
                    .child(
                        div()
                            .text_color(if active { theme.text } else { theme.text_muted })
                            .child(cmd.label),
                    )
                    .children(commands::shortcut(cmd, mac).map(|k| {
                        div()
                            .px_1()
                            .rounded(px(2.))
                            .bg(theme.sunken)
                            .text_size(px(11.))
                            .text_color(theme.text_dim)
                            .child(k)
                    }))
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
        let query = state.query.clone();
        let input = div()
            .h(px(38.))
            .flex()
            .items_center()
            .px_3()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_color(theme.accent)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("›"),
            )
            .child(if query.is_empty() {
                div().text_color(theme.text_dim).child("Type a command…")
            } else {
                div().child(query)
            })
            .child(div().w(px(1.)).h(px(16.)).bg(theme.accent));
        let palette = div()
            .id("palette")
            .key_context("Palette")
            .track_focus(&self.palette_focus)
            .on_key_down(cx.listener(Self::palette_key))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .w(px(560.))
            .max_w_full()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .border_1()
            .border_color(theme.border)
            .rounded(px(6.))
            .shadow_lg()
            .overflow_hidden()
            .child(input)
            .child(
                div()
                    .py_1()
                    .flex()
                    .flex_col()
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
            );
        Some(
            div()
                .id("palette-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(64.))
                .bg(gpui::black().opacity(if theme.dark { 0.25 } else { 0.12 }))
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
