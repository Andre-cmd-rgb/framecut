//! The alert bar: one 32 px line per persistent problem (`alerts.rs`), under the top bar and
//! above the recovery bar. Not a dialog, it takes no focus; the page moves down while it shows.
//!
//! ```text
//! ⚠ Autosave failed, so your latest changes are only in memory. Save the project …   [Save] ✕
//! ⚠ Framecut closed unexpectedly the last time it ran. …        [Save report…] [Dismiss]
//! ```

use gpui::{AnyElement, Context, Div, Role, Stateful, div, prelude::*, px};

use crate::alerts::{Alert, AlertKind};
use crate::commands;
use crate::icons::Icon;
use crate::theme::Theme;
use crate::ui::{
    TEXT_SMALL, accent_button, accent_text_button, button, icon, icon_button, tooltip,
};
use crate::workspace::Workspace;

/// One alert's line.
pub const ALERT_H: f32 = 32.0;

impl Workspace {
    /// How much room the alerts take now (zero without any).
    pub fn alert_bar_height(&self) -> f32 {
        self.alerts.items().len() as f32 * (ALERT_H + 1.0)
    }

    /// The bars between the top bar and the page: alerts and the recovery bar.
    pub fn bars_height(&self) -> f32 {
        self.alert_bar_height() + self.recovery_bar_height()
    }

    /// The buttons that end an alert's line.
    fn alert_actions(&self, alert: &Alert, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let actions = div().flex().flex_none().items_center().gap_1();
        let mac = self.is_mac(cx);
        match alert.kind {
            AlertKind::AutosaveFailed => actions.child(
                accent_button("alert-save", Icon::Check, "Save", false, theme)
                    .role(Role::Button)
                    .aria_label("Save the project")
                    .tooltip(crate::ui::action_tooltip::<commands::SaveProject>(mac))
                    .on_click(cx.listener(|this, _, window, cx| this.save_project(window, cx))),
            ),
            AlertKind::MissingMedia => {
                actions
                    .child(
                        button("alert-look-again", "Look again", theme)
                            .role(Role::Button)
                            .aria_label("Look for the missing files again")
                            .tooltip(tooltip(
                                "Read the files again, for example after connecting a disk",
                                None,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.look_again_for_media(window, cx)
                            })),
                    )
                    .child(
                        accent_button("alert-relink", Icon::Link, "Relink\u{2026}", false, theme)
                            .role(Role::Button)
                            .aria_label("Relink missing media")
                            // Not over the review it opens.
                            .when(self.bin.dialog.is_none(), |b| {
                                b.tooltip(tooltip("Choose where the files are now", None))
                            })
                            .on_click(
                                cx.listener(|this, _, window, cx| this.relink_missing(window, cx)),
                            ),
                    )
            }
            AlertKind::MissingLut => actions.child(
                accent_button(
                    "alert-lut",
                    Icon::FolderOpen,
                    "Choose LUT\u{2026}",
                    false,
                    theme,
                )
                .role(Role::Button)
                .aria_label("Choose the missing LUT file")
                .tooltip(tooltip(
                    "Use another file on every clip with this LUT",
                    None,
                ))
                .on_click(cx.listener(|this, _, window, cx| this.replace_missing_lut(window, cx))),
            ),
            // Without an adapter for this system, trying again can't help.
            AlertKind::NoVideo if !self.can_retry_video() => actions,
            AlertKind::NoVideo => actions.child(
                accent_text_button("alert-video", "Try again", theme)
                    .role(Role::Button)
                    .aria_label("Try to show video again")
                    .tooltip(tooltip("Start the viewer again", None))
                    .on_click(cx.listener(|this, _, window, cx| this.retry_video(window, cx))),
            ),
            AlertKind::NoSound => actions.child(
                accent_text_button("alert-sound", "Try again", theme)
                    .role(Role::Button)
                    .aria_label("Look for a sound output again")
                    .tooltip(tooltip("Look for speakers or headphones again", None))
                    .on_click(cx.listener(|this, _, _, cx| this.retry_sound(cx))),
            ),
            // The next start tries again by itself.
            AlertKind::LateSound => actions,
            AlertKind::PreviousCrash => actions
                .child(
                    accent_button(
                        "alert-report",
                        Icon::Export,
                        "Save report\u{2026}",
                        false,
                        theme,
                    )
                    .role(Role::Button)
                    .aria_label("Save a diagnostic report")
                    .tooltip(crate::ui::action_tooltip::<commands::SaveDiagnosticReport>(
                        mac,
                    ))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_report_dialog(window, cx)),
                    ),
                )
                .child(
                    button("alert-dismiss", "Dismiss", theme)
                        .role(Role::Button)
                        .aria_label("Dismiss the crash notice")
                        .tooltip(tooltip("Don't report this crash again", None))
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_previous_crashes(cx))),
                ),
        }
    }

    /// The ✕ that hides an alert, for alerts that have one.
    fn alert_close(
        &self,
        kind: AlertKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let (label, tip) = match kind {
            AlertKind::AutosaveFailed => (
                "Hide the autosave warning",
                "Hide until autosave works again",
            ),
            AlertKind::MissingMedia => ("Hide the missing media", "Hide until all media is back"),
            AlertKind::MissingLut => ("Hide the missing LUT", "Hide until the LUT is back"),
            AlertKind::NoVideo => ("Hide the video warning", "Hide until video works again"),
            AlertKind::NoSound => ("Hide the sound warning", "Hide until sound works again"),
            AlertKind::LateSound => (
                "Hide the warning about gaps in the sound",
                "Hide until sound has played without gaps for a while",
            ),
            // Dismiss says what ✕ would.
            AlertKind::PreviousCrash => return None,
        };
        let close = icon_button(("alert-close", kind as usize), Icon::Close, theme)
            .role(Role::Button)
            .aria_label(label)
            .tooltip(tooltip(tip, None))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.alerts.hide(kind) {
                    cx.notify();
                }
            }));
        Some(close)
    }

    pub fn render_alert_bar(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.alerts.items().is_empty() {
            return None;
        }
        let alerts = self.alerts.items().to_vec();
        let lines = alerts.iter().map(|alert| {
            div()
                .id(("alert", alert.kind as usize))
                .h(px(ALERT_H))
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .border_b_1()
                .border_color(theme.border)
                .text_size(px(TEXT_SMALL))
                .role(Role::Alert)
                .child(icon(Icon::Warning, 14., theme.error))
                .child(
                    div()
                        .id(("alert-text", alert.kind as usize))
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(alert.text.clone())
                        .tooltip(tooltip(alert.text.clone(), None)),
                )
                .child(self.alert_actions(alert, theme, cx))
                .children(self.alert_close(alert.kind, theme, cx))
        });
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .bg(theme.bar)
                .children(lines.collect::<Vec<_>>())
                .into_any_element(),
        )
    }
}
