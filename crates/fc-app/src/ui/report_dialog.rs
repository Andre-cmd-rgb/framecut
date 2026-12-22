//! The "Save diagnostic report" dialog: what the report holds and two choices, over a dimmed
//! window like the command palette. Enter saves, Esc or a click outside closes it.
//!
//! ```text
//! Save diagnostic report
//! The report holds Framecut's logs, details about this computer and session …
//! [ ] Include file names and folder paths
//!     Off: names of files and folders, your user name … are replaced with placeholders.
//! [ ] Include crash dumps
//!     2 found. They hold part of Framecut's memory when it crashed …
//!                                                     [Cancel] [Save report…]
//! ```

use gpui::{
    AnyElement, Context, Div, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Role,
    Stateful, Toggled, Window, div, prelude::*, px,
};

use crate::diagnostics::ReportDialog;
use crate::icons::Icon;
use crate::theme::Theme;
use crate::ui::focus::Control;
use crate::ui::{TEXT, TEXT_SMALL, TEXT_XS, button, icon, primary_button};
use crate::workspace::Workspace;

/// A checkbox with a label and a line explaining it. Inactive when `enabled` is false.
fn check_row(
    id: &'static str,
    label: &'static str,
    detail: String,
    on: bool,
    enabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.hover;
    let mark = div()
        .size(px(14.))
        .mt(px(2.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .border_1()
        .map(|d| {
            if on {
                d.border_color(theme.accent).bg(theme.accent)
            } else {
                d.border_color(theme.border)
            }
        })
        .when(on, |d| d.child(icon(Icon::Check, 11., theme.on_accent)));
    div()
        .id(id)
        .flex()
        .items_start()
        .gap_2()
        .px_2()
        .py_1p5()
        .rounded(px(4.))
        .when(enabled, |d| {
            d.cursor_pointer()
                .control(Role::CheckBox, label, theme.accent_text)
                .hover(move |s| s.bg(hover))
        })
        .role(Role::CheckBox)
        .aria_label(label)
        .aria_toggled(Toggled::from(on))
        .child(mark)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .min_w_0()
                .child(
                    div()
                        .text_color(if enabled { theme.text } else { theme.text_dim })
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.text_dim)
                        .child(detail),
                ),
        )
}

/// What the crash dump choice says.
fn dumps_detail(dialog: &ReportDialog, setting_on: bool) -> String {
    match (dialog.dumps, setting_on) {
        (0, true) => "None found.".to_string(),
        (0, false) => "None: crash dumps are off (Help: Write crash dumps).".to_string(),
        (1, _) => "1 found. It holds part of Framecut's memory when it crashed, which can \
                   include names and pictures from your projects."
            .to_string(),
        (n, _) => format!(
            "{n} found. They hold part of Framecut's memory when it crashed, which can \
             include names and pictures from your projects."
        ),
    }
}

impl Workspace {
    fn report_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match e.keystroke.key.as_str() {
            "escape" => self.close_report_dialog(window, cx),
            "enter" => self.save_report(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    pub fn render_report_dialog(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.report.clone()?;
        let names = check_row(
            "report-names",
            "Include file names and folder paths",
            "Off: names of files and folders, your user name, this computer's name and your \
             media's names are replaced with placeholders."
                .to_string(),
            dialog.include_names,
            true,
            theme,
        )
        .on_click(cx.listener(|this, _, _, cx| this.toggle_report_names(cx)));
        let dumps = check_row(
            "report-dumps",
            "Include crash dumps",
            dumps_detail(&dialog, self.crash_dumps),
            dialog.include_dumps,
            dialog.dumps > 0,
            theme,
        )
        .on_click(cx.listener(|this, _, _, cx| this.toggle_report_dumps(cx)));
        let panel = div()
            .id("report-dialog")
            .key_context("ReportDialog")
            .track_focus(&self.report_focus)
            .on_key_down(cx.listener(Self::report_key))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .role(Role::Dialog)
            .aria_label("Save diagnostic report")
            .w(px(520.))
            .max_w_full()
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
                    .text_size(px(TEXT))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Save diagnostic report"),
            )
            .child(div().text_color(theme.text_muted).child(
                "The report holds Framecut's logs, details about this computer and this \
                 session, and reports of crashes. It stays on this computer unless you send \
                 it to someone.",
            ))
            .child(div().flex().flex_col().gap_1().child(names).child(dumps))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("report-cancel", "Cancel", theme)
                            .role(Role::Button)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_report_dialog(window, cx)
                            })),
                    )
                    .child(
                        primary_button("report-save", None, "Save report\u{2026}", theme)
                            .role(Role::Button)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_report(window, cx)),
                            ),
                    ),
            );
        Some(
            div()
                .id("report-backdrop")
                .absolute()
                .inset_0()
                // The page behind takes no clicks, and so not the keyboard either.
                .occlude()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(96.))
                .bg(gpui::black().opacity(if theme.dark { 0.3 } else { 0.14 }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.close_report_dialog(window, cx)
                    }),
                )
                .child(panel)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dump_choice_says_what_there_is() {
        let none = ReportDialog::default();
        assert_eq!(dumps_detail(&none, true), "None found.");
        assert!(dumps_detail(&none, false).contains("crash dumps are off"));
        let two = ReportDialog {
            dumps: 2,
            ..ReportDialog::default()
        };
        assert!(dumps_detail(&two, true).starts_with("2 found."));
        let one = ReportDialog {
            dumps: 1,
            ..ReportDialog::default()
        };
        assert!(dumps_detail(&one, false).starts_with("1 found. It holds"));
    }
}
