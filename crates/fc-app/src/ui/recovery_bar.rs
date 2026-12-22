//! The recovery bar: a 32 px strip between the top bar and the page that offers back
//! autosaved copies. Not a dialog, it takes no focus; the page moves down while it shows.
//!
//! ```text
//! 🕓 Framecut closed with unsaved changes to Trip. Autosaved today 14:32.   [Restore] [Discard] ✕
//! 🕓 3 projects have autosaved changes that were never saved.                       [Review ▾] ✕
//! ```

use gpui::{AnyElement, Context, Div, FontWeight, Role, Stateful, div, prelude::*, px};

use crate::commands;
use crate::icons::Icon;
use crate::recovery::{RecoveryRow, original_label};
use crate::theme::Theme;
use crate::ui::{TEXT_SMALL, accent_button, button, icon, icon_button, tooltip};
use crate::workspace::Workspace;

/// The bar's own line.
pub const BAR_H: f32 = 32.0;
/// A copy's row when several are listed.
pub const ROW_H: f32 = 30.0;
/// Rows shown before the list scrolls.
const MAX_ROWS: usize = 5;

impl Workspace {
    /// How much room the bar takes now (zero when hidden).
    pub fn recovery_bar_height(&self) -> f32 {
        let bar = &self.recovery;
        if !bar.visible() {
            return 0.0;
        }
        let rows = if bar.rows.len() > 1 && bar.expanded {
            bar.rows.len().min(MAX_ROWS) as f32 * ROW_H + 1.0
        } else {
            0.0
        };
        BAR_H + 1.0 + rows
    }

    // Each button says to a screen reader which copy it acts on: several rows hold the same
    // three words.

    fn restore_button(
        &self,
        i: usize,
        name: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mac = self.is_mac(cx);
        accent_button(("recovery-restore", i), Icon::Undo, "Restore", false, theme)
            .role(Role::Button)
            .aria_label(format!("Restore the autosaved copy of {name}"))
            .tooltip(crate::ui::action_tooltip::<commands::RestoreRecovery>(mac))
            .on_click(
                cx.listener(move |this, _, window, cx| this.restore_recovery_at(i, window, cx)),
            )
    }

    fn discard_button(
        &self,
        i: usize,
        name: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mac = self.is_mac(cx);
        button(("recovery-discard", i), "Discard", theme)
            .role(Role::Button)
            .aria_label(format!("Discard the autosaved copy of {name}"))
            .tooltip(crate::ui::action_tooltip::<commands::DiscardRecovery>(mac))
            .on_click(cx.listener(move |this, _, _, cx| this.discard_recovery_at(i, cx)))
    }

    fn undo_discard_button(
        &self,
        i: usize,
        name: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let accent = theme.accent_text;
        button(("recovery-undo", i), "Undo", theme)
            .role(Role::Button)
            .aria_label(format!("Bring back the autosaved copy of {name}"))
            .text_color(accent)
            .hover(move |s| s.text_color(accent))
            .on_click(cx.listener(move |this, _, _, cx| this.undo_discard_at(i, cx)))
    }

    /// The buttons that end a row: Restore and Discard; Discard alone for a copy that can't be
    /// read; Undo once discarded.
    fn row_actions(
        &self,
        i: usize,
        row: &RecoveryRow,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let actions = div().flex().flex_none().items_center().gap_1();
        let name = row.recovery.name.as_str();
        if row.discarded {
            return actions.child(self.undo_discard_button(i, name, theme, cx));
        }
        actions
            .when(row.recovery.problem.is_none(), |d| {
                d.child(self.restore_button(i, name, theme, cx))
            })
            .child(self.discard_button(i, name, theme, cx))
    }

    fn close_button(&self, theme: &Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        icon_button("recovery-close", Icon::Close, theme)
            .role(Role::Button)
            .aria_label("Hide the recovery bar")
            .tooltip(tooltip("Hide for now. The copies are kept.", None))
            .on_click(cx.listener(|this, _, _, cx| this.close_recovery_bar(cx)))
    }

    pub fn render_recovery_bar(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.recovery.visible() {
            return None;
        }
        let rows = self.recovery.rows.clone();
        let line = div()
            .h(px(BAR_H))
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .text_size(px(TEXT_SMALL))
            .child(icon(Icon::Clock, 14., theme.accent_text));
        let text = |s: String| {
            div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(s)
        };
        let line = if let [row] = rows.as_slice() {
            let problem = row.recovery.problem.as_ref().filter(|_| !row.discarded);
            line.child(text(row.sentence(self.recovery.opened)))
                .children(
                    problem.map(|p| text(format!("Can't be read: {p}")).text_color(theme.error)),
                )
                .child(div().flex_1())
                .child(self.row_actions(0, row, theme, cx))
        } else {
            let live = self.recovery.live();
            let summary = match live {
                0 => format!("Discarded {} autosaved copies.", rows.len()),
                1 => "1 project has autosaved changes that were never saved.".to_string(),
                n => format!("{n} projects have autosaved changes that were never saved."),
            };
            let expanded = self.recovery.expanded;
            line.child(text(summary)).child(div().flex_1()).child(
                button(
                    "recovery-review",
                    if expanded {
                        "Review \u{25b4}"
                    } else {
                        "Review \u{25be}"
                    },
                    theme,
                )
                .role(Role::Button)
                .aria_label("Review the autosaved copies")
                .aria_expanded(expanded)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_recovery_rows(cx))),
            )
        }
        .child(self.close_button(theme, cx));

        let list = (rows.len() > 1 && self.recovery.expanded).then(|| {
            let items = rows.iter().enumerate().map(|(i, row)| {
                let r = &row.recovery;
                let base = div()
                    .h(px(ROW_H))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .border_t_1()
                    .border_color(theme.border_soft)
                    .text_size(px(TEXT_SMALL));
                let base = if row.discarded {
                    base.child(
                        text(format!("Discarded the autosaved copy of {}.", r.name))
                            .flex_1()
                            .text_color(theme.text_muted),
                    )
                } else {
                    base.child(
                        div()
                            .w(px(140.))
                            .flex_none()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_weight(FontWeight::MEDIUM)
                            .child(r.name.clone()),
                    )
                    .child(
                        text(original_label(r.original.as_ref()))
                            .flex_1()
                            .text_color(theme.text_dim),
                    )
                    .child(match &r.problem {
                        Some(p) => text(format!("Can't be read: {p}"))
                            .max_w(px(260.))
                            .text_color(theme.error),
                        None => text(row.when()).flex_none().text_color(theme.text_muted),
                    })
                };
                base.child(self.row_actions(i, row, theme, cx))
            });
            div()
                .id("recovery-rows")
                .max_h(px(MAX_ROWS as f32 * ROW_H))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(items.collect::<Vec<_>>())
        });

        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .bg(theme.bar)
                .border_b_1()
                .border_color(theme.border)
                .child(line)
                .children(list)
                .into_any_element(),
        )
    }
}
