//! The queue of the Deliver page: a row per export, with how far it is and its buttons.

use gpui::{
    ClickEvent, Context, Div, FontWeight, MouseButton, ParentElement, Role, Stateful, Styled,
    Window, div, prelude::*, px, relative,
};

use crate::export_checks::Request;
use crate::export_queue::{Job, JobState, RowAction, detail, percent};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::ui::deliver::{QUEUE, RowDown, RowRemove, RowRun, RowUp, section, section_title};
use crate::ui::focus::{self, Control};
use crate::ui::{TEXT_SMALL, TEXT_XS, accent_text_button, button, icon, tooltip};
use crate::workspace::Workspace;

const ROW_H: f32 = 48.0;

impl Workspace {
    pub(crate) fn render_export_queue(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let queue = &self.deliver.queue;
        let title = div()
            .h(px(18.))
            .flex()
            .items_center()
            .justify_between()
            .child(section_title("QUEUE", theme))
            .when(queue.has_over(), |d| {
                d.child(
                    button("clear-exports", "Clear", theme)
                        .h(px(24.))
                        .text_size(px(TEXT_XS))
                        .tooltip(tooltip(
                            "Takes finished, failed and cancelled exports off the list",
                            None,
                        ))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.clear_exports(window, cx)),
                        ),
                )
            });
        let section = section(theme).border_b_0().child(title);
        if queue.jobs().is_empty() {
            return section.child(
                div()
                    .text_size(px(TEXT_SMALL))
                    .text_color(theme.text_dim)
                    .child("No exports yet."),
            );
        }
        let focused = self.deliver.queue_focus.is_focused(window);
        let current = self.export_row();
        let before = queue.active().map(Job::file_name);
        let rows: Vec<_> = queue
            .jobs()
            .iter()
            .map(|job| {
                let current = current == Some(job.id);
                self.render_export_row(job, before.as_deref(), current, focused, theme, cx)
            })
            .collect();
        section.child(
            div()
                .id("export-queue")
                .role(Role::List)
                .aria_label("Export queue")
                .flex()
                .flex_col()
                .gap_1()
                .children(rows),
        )
    }

    fn render_export_row(
        &self,
        job: &Job<Request>,
        before: Option<&str>,
        current: bool,
        focused: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = job.id;
        let key = id.number() as usize;
        let snapshot = &job.source.snapshot;
        // The project changed since (or another one is open): say what the export has in it.
        let stale =
            (snapshot.file, snapshot.generation) != (self.file.id(), self.file.generation());
        let text = detail(
            job.preset,
            &job.state,
            before,
            stale.then_some(snapshot.taken.as_str()),
        );
        let error = matches!(job.state, JobState::Failed(_));
        let glyph = match &job.state {
            JobState::WaitingForPower => Some((Icon::Clock, theme.text_dim)),
            JobState::Done(_) => Some((Icon::Check, theme.ok)),
            _ => None,
        };
        let warnings = match &job.state {
            JobState::Done(o) if !o.warnings.is_empty() => Some(o.warnings.join("\n")),
            _ => None,
        };
        let progress = match &job.state {
            JobState::Rendering(p) => Some(f32::from(percent(p)) / 100.0),
            JobState::Finishing => Some(1.0),
            _ => None,
        };
        let file = job.file_name();
        let name = format!("{file}, {text}");
        let line = div()
            .id(("export-detail", key))
            .flex_1()
            .min_w_0()
            .text_color(if error { theme.error } else { theme.text_dim })
            // Cut short in a narrow panel: all of it is in the tooltip.
            .tooltip(tooltip(text.clone(), None))
            .map(|d| {
                if error {
                    d.text_ellipsis().line_clamp(2)
                } else {
                    d.overflow_hidden().text_ellipsis().whitespace_nowrap()
                }
            })
            .child(text);
        let buttons = job.state.actions().iter().map(|&action| {
            let (name, label) = ((action.label(), key), action.label());
            let button = if action == RowAction::ShowInFolder {
                accent_text_button(name, label, theme)
            } else {
                button(name, label, theme)
            };
            button
                .h(px(24.))
                .text_size(px(TEXT_XS))
                // Every row has the same buttons.
                .aria_label(format!("{label} {file}"))
                .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                    // The button goes with what it did: the keyboard stays on the row.
                    if matches!(e, ClickEvent::Keyboard(_)) && action != RowAction::ShowInFolder {
                        this.focus_export_row(Some(id), window, cx);
                    }
                    this.export_action(id, action, cx)
                }))
        });
        div()
            .id(("export-row", key))
            .map(|d| {
                if current {
                    d.control(Role::ListItem, name, theme.accent_text)
                        .track_focus(&self.deliver.queue_focus)
                } else {
                    d.role(Role::ListItem).aria_label(name)
                }
            })
            // On the row and on its buttons.
            .key_context(format!("{} {QUEUE}", focus::CONTEXT).as_str())
            .on_action(cx.listener(move |this, _: &RowUp, window, cx| {
                this.step_export_row(id, false, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &RowDown, window, cx| {
                this.step_export_row(id, true, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &RowRun, window, cx| {
                this.export_row_key(id, false, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &RowRemove, window, cx| {
                this.export_row_key(id, true, window, cx)
            }))
            .relative()
            .min_h(px(ROW_H))
            .py_1()
            .pl_2p5()
            .pr_1()
            .flex()
            .items_center()
            .gap_1()
            .overflow_hidden()
            .rounded(px(4.))
            .border_1()
            .border_color(if current && focused {
                theme.accent
            } else {
                theme.border_soft
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.deliver.row = Some(id);
                    window.prevent_default();
                    window.focus(&this.deliver.queue_focus, cx);
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .id(("export-file", key))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(TEXT_SMALL))
                            .font_weight(FontWeight::MEDIUM)
                            .child(file.clone())
                            .tooltip(tooltip(job.output.display().to_string(), None)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(TEXT_XS))
                            .when_some(glyph, |d, (g, color)| d.child(icon(g, 11., color)))
                            .child(line)
                            .when_some(warnings, |d, text| {
                                d.child(
                                    div()
                                        .id(("export-warnings", key))
                                        .flex_none()
                                        .child(icon(Icon::Warning, 12., theme.accent_text))
                                        .tooltip(tooltip(text, None)),
                                )
                            }),
                    ),
            )
            .children(buttons)
            .when_some(progress, |d, done| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(px(2.))
                        .bg(theme.active)
                        .child(div().h_full().w(relative(done)).bg(theme.accent)),
                )
            })
    }
}
