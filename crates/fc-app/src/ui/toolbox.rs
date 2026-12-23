//! The Toolbox in the media browser's panel (Edit page): a short list of what goes on the
//! timeline without a file ([`crate::toolbox`]), and the switch between it and the clips.
//!
//! The list is one stop for Tab, on its current row: ↑ and ↓ move to another, `Home` and `End`
//! to the first and the last. Enter or a double click runs the row's command; a row can also be
//! dragged onto the timeline (`timeline/tool_drag.rs`).

use gpui::{
    ClickEvent, Context, Div, FontWeight, KeyBinding, MouseButton, MouseDownEvent, Role, Toggled,
    Window, div, prelude::*, px,
};

use crate::commands;
use crate::icons::Icon;
use crate::theme::Theme;
use crate::toolbox::{GROUPS, Tool};
use crate::ui::focus::{
    self, Control, FirstInRow, LastInRow, NextInRow, PreviousInRow, ROW, Scrolls, show_focused_next,
};
use crate::ui::{
    TEXT_SMALL, TEXT_XS, command_tooltip, icon, keycap, panel_header, segment, segmented, tooltip,
};
use crate::workspace::{Page, Workspace};

/// The key context of the list, besides that of a control and of a row.
const TOOLS: &str = "Tools";
const ROW_H: f32 = 28.0;
/// Below this width the switch is icons only, as the import buttons are next to it, and the
/// rows leave their keys to the tooltip.
const WORDS_FROM: f32 = 210.0;

pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("up", PreviousInRow, Some(TOOLS)),
        KeyBinding::new("down", NextInRow, Some(TOOLS)),
    ]
}

impl Workspace {
    /// Opens the Toolbox with the keyboard on its list.
    pub fn show_toolbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(Page::Edit, window, cx);
        if !self.layout.media_open {
            self.layout.media_open = true;
            self.save_settings();
        }
        self.toolbox.open = true;
        window.focus(&self.toolbox.focus, cx);
        show_focused_next(window);
        cx.notify();
    }

    fn step_tool(&mut self, steps: isize, window: &Window, cx: &mut Context<Self>) {
        let to = self.toolbox.row.beside(steps);
        if to != self.toolbox.row {
            self.toolbox.row = to;
            show_focused_next(window);
            cx.notify();
        }
    }

    /// `[ Media | Toolbox ]`: what the panel shows on the Edit page, in place of its title.
    pub(super) fn browser_switch(&self, width: f32, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let choice = |id: &'static str, label: &'static str, glyph: Icon, toolbox: bool| {
            let active = self.toolbox.open == toolbox;
            let choice = if width < WORDS_FROM {
                let color = if active { theme.text } else { theme.text_muted };
                let hover = theme.hover;
                div()
                    .id(id)
                    .h(px(20.))
                    .w(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.))
                    .cursor_pointer()
                    .control(Role::RadioButton, label, theme.accent_text)
                    .aria_toggled(Toggled::from(active))
                    .map(|d| {
                        if active {
                            d.bg(theme.active)
                        } else {
                            d.hover(move |s| s.bg(hover))
                        }
                    })
                    .child(icon(glyph, 14., color))
                    .tooltip(tooltip(label, None))
            } else {
                segment(id, label, active, theme)
            };
            choice.on_click(cx.listener(move |this, _, _, cx| {
                this.toolbox.open = toolbox;
                cx.notify();
            }))
        };
        segmented(theme)
            .child(choice("browser-media", "Media", Icon::Film, false))
            .child(choice("browser-toolbox", "Toolbox", Icon::Transition, true))
    }

    /// The panel with the Toolbox in it, `width` wide.
    pub(super) fn render_toolbox(&self, width: f32, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mut list = div()
            .id("toolbox")
            .role(Role::List)
            .aria_label("Toolbox")
            .key_context(format!("{} {ROW} {TOOLS}", focus::CONTEXT).as_str())
            .scrolls_to_controls(&self.toolbox.scroll)
            .on_action(cx.listener(|this, _: &PreviousInRow, w, cx| this.step_tool(-1, w, cx)))
            .on_action(cx.listener(|this, _: &NextInRow, w, cx| this.step_tool(1, w, cx)))
            .on_action(cx.listener(|this, _: &FirstInRow, w, cx| this.step_tool(isize::MIN, w, cx)))
            .on_action(cx.listener(|this, _: &LastInRow, w, cx| this.step_tool(isize::MAX, w, cx)))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .pb_2();
        for (title, tools) in GROUPS {
            list = list.child(
                div()
                    .flex_none()
                    .px_3()
                    .pt_3()
                    .pb_1()
                    .text_size(px(TEXT_XS))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_dim)
                    .child(title.to_uppercase()),
            );
            for &tool in tools {
                list = list.child(self.tool_row(tool, width, theme, cx));
            }
        }
        list = list.child(
            div()
                .flex_none()
                .px_3()
                .pt_3()
                .text_size(px(TEXT_XS))
                .text_color(theme.text_dim)
                .child("Drag onto the timeline, or double-click to add at the playhead."),
        );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(panel_header(theme).child(self.browser_switch(width, theme, cx)))
            .child(list)
            .children(self.render_import_strip(theme, cx))
    }

    fn tool_row(
        &self,
        tool: Tool,
        width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mac = self.is_mac(cx);
        let command = tool.command();
        let hover = theme.hover;
        div()
            .id(("tool", tool as usize))
            .flex_none()
            .h(px(ROW_H))
            .mx_1()
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(4.))
            .cursor_pointer()
            .text_size(px(TEXT_SMALL))
            .hover(move |s| s.bg(hover))
            .map(|d| {
                if self.toolbox.row == tool {
                    d.control(Role::ListItem, tool.label(), theme.accent_text)
                        .track_focus(&self.toolbox.focus)
                } else {
                    d.role(Role::ListItem).aria_label(tool.label())
                }
            })
            .child(icon(tool.icon(), 14., theme.text_muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(tool.label()),
            )
            .children(
                command
                    .filter(|_| width >= WORDS_FROM)
                    .and_then(|c| commands::shortcut(c, mac))
                    .map(|keys| keycap(keys, theme)),
            )
            .tooltip(command_tooltip(command, mac))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.toolbox.row = tool;
                    this.hold_tool(tool, e, cx);
                }),
            )
            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                let pressed = matches!(e, ClickEvent::Keyboard(_)) || e.click_count() == 2;
                if let (true, Some(command)) = (pressed, command) {
                    (command.run)(this, window, cx);
                }
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::focus::keymap::does;
    use gpui::Action as _;

    /// The arrows go through the list, not to the timeline's cuts, and nothing else is taken
    /// from the editor.
    #[test]
    fn the_list_has_the_arrows() {
        let row = ["Workspace", "Editor", "Control Row Tools", focus::CONTEXT];
        assert_eq!(does("up", &row), Some(PreviousInRow.name()));
        assert_eq!(does("down", &row), Some(NextInRow.name()));
        assert_eq!(does("home", &row), Some(FirstInRow.name()));
        assert_eq!(does("end", &row), Some(LastInRow.name()));
        assert_eq!(does("enter", &row), None);
        assert_eq!(does("escape", &row), Some(focus::LeaveControl.name()));
        assert_eq!(does("s", &row), Some("Split at playhead"));
    }
}
