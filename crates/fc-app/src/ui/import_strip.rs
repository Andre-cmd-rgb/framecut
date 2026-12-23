//! The strip at the bottom of the media browser: imports in progress, with Cancel, and the
//! files that could not be read, each with its reason (`imports.rs`).
//!
//! ```text
//! Importing 12 of 40 from Card 1                     [Cancel]
//! ━━━━━━━━━━━────────────────────
//! 2 not imported                     [Try again] [Dismiss]
//! Broken card.mov                                      ↺ ✕
//! It is damaged or incomplete.
//! ```

use gpui::{AnyElement, Context, FontWeight, Role, div, prelude::*, px};

use crate::icons::Icon;
use crate::imports::{ImportFailure, ImportProgress, Purpose};
use crate::theme::Theme;
use crate::ui::focus::Scrolls;
use crate::ui::{TEXT_SMALL, TEXT_XS, button, icon_button, tooltip};
use crate::workspace::Workspace;

/// The failure list scrolls past this height.
const FAILURES_H: f32 = 150.0;
/// More failures than this are only counted: a card with thousands of bad files is one problem.
const LISTED: usize = 60;

/// The failure list's heading. Short: the media browser is narrow, and each row says why.
fn failures_title(n: usize) -> String {
    format!("{n} not imported")
}

impl Workspace {
    fn import_job(
        &self,
        job: &ImportProgress,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = job.job;
        let text = job.text();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_1p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_h(px(22.))
                    .child(
                        div()
                            .id(("import-text", id))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(theme.text_muted)
                            .tooltip(tooltip(text.clone(), None))
                            .child(text),
                    )
                    // Reading the project's own media can't be cancelled: the clips would stay
                    // unknown.
                    .when(job.purpose == Purpose::Import && !job.stopping, |d| {
                        d.child(
                            button(("import-cancel", id), "Cancel", theme)
                                .h(px(22.))
                                .role(Role::Button)
                                .aria_label(format!("Cancel importing {}", job.source))
                                .tooltip(tooltip("Stop. Clips already imported stay.", None))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.cancel_import(id, cx)),
                                ),
                        )
                    }),
            )
            .child(div().h(px(3.)).rounded(px(1.5)).bg(theme.sunken).when_some(
                job.fraction(),
                |d, f| {
                    d.child(
                        div()
                            .h_full()
                            .w(gpui::relative(f))
                            .rounded(px(1.5))
                            .bg(theme.accent),
                    )
                },
            ))
            .into_any_element()
    }

    fn import_failure(
        &self,
        index: usize,
        failure: &ImportFailure,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (retry, dismiss) = (failure.path.clone(), failure.path.clone());
        div()
            .id(("import-failure", index))
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .pl_3()
            .pr_1p5()
            .py_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(failure.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.text_dim)
                            .child(failure.reason.clone()),
                    ),
            )
            .child(
                icon_button(("import-retry", index), Icon::Reset, theme)
                    .role(Role::Button)
                    .aria_label(format!("Try {} again", failure.name))
                    .tooltip(tooltip("Try again", None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.retry_import(Some(retry.clone()), cx)
                    })),
            )
            .child(
                icon_button(("import-dismiss", index), Icon::Close, theme)
                    .role(Role::Button)
                    .aria_label(format!("Dismiss {}", failure.name))
                    .tooltip(tooltip("Dismiss", None))
                    .on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.dismiss_failures(Some(&dismiss), cx)
                        }),
                    ),
            )
            .tooltip(tooltip(failure.path.display().to_string(), None))
            .into_any_element()
    }

    /// The strip, while there is something to say.
    pub(super) fn render_import_strip(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let imports = &self.bin.imports;
        if imports.is_empty() {
            return None;
        }
        let jobs: Vec<AnyElement> = imports
            .jobs()
            .iter()
            .map(|j| self.import_job(j, theme, cx))
            .collect();
        let failures = imports.failures();
        let listed: Vec<AnyElement> = failures
            .iter()
            .take(LISTED)
            .enumerate()
            .map(|(i, f)| self.import_failure(i, f, theme, cx))
            .collect();
        let more = failures.len().saturating_sub(LISTED);
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .bg(theme.bar)
                .border_t_1()
                .border_color(theme.border)
                .text_size(px(TEXT_SMALL))
                .children(jobs)
                .when(!failures.is_empty(), |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .pl_3()
                            .pr_1p5()
                            .py_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.error)
                                    .child(failures_title(failures.len())),
                            )
                            // A single file's own row has both.
                            .when(failures.len() > 1, |d| {
                                d.child(
                                    button("import-retry-all", "Try again", theme)
                                        .role(Role::Button)
                                        .aria_label("Try all of them again")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.retry_import(None, cx)
                                        })),
                                )
                                .child(
                                    button("import-dismiss-all", "Dismiss", theme)
                                        .role(Role::Button)
                                        .aria_label("Dismiss all of them")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dismiss_failures(None, cx)
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("import-failures")
                            .max_h(px(FAILURES_H))
                            .overflow_y_scroll()
                            .scrolls_to_controls(&self.bin.failures_scroll)
                            .flex()
                            .flex_col()
                            .pb_1()
                            .children(listed)
                            .when(more > 0, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .px_3()
                                        .py_1()
                                        .text_color(theme.text_dim)
                                        .child(format!("and {more} more")),
                                )
                            }),
                    )
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_are_counted_in_words() {
        assert_eq!(failures_title(1), "1 not imported");
        assert_eq!(failures_title(12), "12 not imported");
    }
}
