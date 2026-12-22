//! What the dialogs about media share: the panel over a dimmed window, and rows that choose one
//! of several things. Like the command palette and the report dialog, a click outside closes
//! them; each handles its own keys.

use gpui::{
    AnyElement, Context, Div, FontWeight, MouseButton, MouseDownEvent, Role, SharedString,
    Stateful, div, prelude::*, px,
};

use crate::theme::Theme;
use crate::ui::focus::Control;
use crate::ui::{TEXT, TEXT_SMALL};
use crate::workspace::Workspace;

/// A dialog's panel, `width` wide where the window has room, without its handlers.
pub fn panel(id: &'static str, title: &'static str, width: f32, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .role(Role::Dialog)
        .aria_label(title)
        .w(px(width))
        .max_w_full()
        .max_h_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .bg(theme.panel)
        .border_1()
        .border_color(theme.border)
        .rounded(px(8.))
        .shadow_lg()
        .text_size(px(TEXT_SMALL))
        .child(
            div()
                .flex_none()
                .text_size(px(TEXT))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
}

/// `panel` over the dimmed window; a click outside closes the media dialog.
pub fn over_window(panel: Stateful<Div>, theme: &Theme, cx: &mut Context<Workspace>) -> AnyElement {
    div()
        .id("media-dialog-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .flex_col()
        .items_center()
        .px_4()
        .pt(px(64.))
        .pb(px(24.))
        .bg(gpui::black().opacity(if theme.dark { 0.3 } else { 0.14 }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, window, cx| this.close_media_dialog(window, cx)),
        )
        .child(panel)
        .into_any_element()
}

/// One of several choices: a round mark, a label and a line explaining it.
pub fn choice(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    detail: impl IntoElement,
    chosen: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.hover;
    let label = label.into();
    let mark = div()
        .size(px(14.))
        .mt(px(2.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(if chosen { theme.accent } else { theme.text_dim })
        .when(chosen, |d| {
            d.child(div().size(px(6.)).rounded_full().bg(theme.accent))
        });
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_start()
        .gap_2()
        .px_2()
        .py_1p5()
        .rounded(px(4.))
        .cursor_pointer()
        .control(Role::RadioButton, label.clone(), theme.accent_text)
        .aria_toggled(gpui::Toggled::from(chosen))
        .map(|d| {
            if chosen {
                d.bg(theme.accent_soft)
            } else {
                d.hover(move |s| s.bg(hover))
            }
        })
        .child(mark)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_color(theme.text).child(label))
                .child(detail),
        )
}
