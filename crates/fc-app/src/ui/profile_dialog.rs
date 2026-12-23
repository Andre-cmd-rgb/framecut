//! The "Input profile" dialog: how the colors of the selected clips are read (`profiles.rs`).
//! `↑`/`↓` choose, Enter applies, Esc or a click outside closes it.
//!
//! ```text
//! Input profile
//! Phone sunset HLG
//! ⚠ It is HDR (HLG), which Framecut can't convert yet. …
//! (•) Automatic   HDR: no profile fits, export stops
//! ( ) Apple Log   …
//! ( ) Rec.709     …
//!                                      [Cancel] [Use profile]
//! ```

use gpui::{AnyElement, Context, FontWeight, KeyDownEvent, Role, Window, div, prelude::*, px};

use crate::media_bin::MediaDialog;
use crate::theme::Theme;
use crate::ui::focus::Scrolls;
use crate::ui::{TEXT_XS, button, dialog, primary_button};
use crate::workspace::Workspace;

/// The first sentence of a profile's description, which is enough to tell profiles apart: what
/// follows is where its numbers come from.
pub fn short_description(text: &str) -> String {
    const LONG: usize = 180;
    let sentence = text.match_indices(". ").find_map(|(i, _)| {
        // Not the dot of an abbreviation, as in "Rec. 709".
        let next = text[i + 2..].chars().next()?;
        next.is_uppercase().then(|| &text[..=i])
    });
    let sentence = sentence.unwrap_or(text).trim();
    match sentence.char_indices().nth(LONG) {
        Some((at, _)) => format!("{}\u{2026}", sentence[..at].trim_end()),
        None => sentence.to_string(),
    }
}

impl Workspace {
    fn profile_dialog_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(MediaDialog::Profile(dialog)) = &mut self.bin.dialog else {
            return;
        };
        match e.keystroke.key.as_str() {
            "up" => dialog.move_selection(false),
            "down" => dialog.move_selection(true),
            "escape" => self.close_media_dialog(window, cx),
            "enter" => self.apply_input_profile(window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn select_profile(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(MediaDialog::Profile(dialog)) = &mut self.bin.dialog {
            dialog.selected = index;
            cx.notify();
        }
    }

    pub(super) fn render_profile_dialog(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(MediaDialog::Profile(state)) = &self.bin.dialog else {
            return None;
        };
        let options = state.options.iter().enumerate().map(|(i, o)| {
            let mut detail = short_description(&o.detail);
            if o.current {
                detail = format!("In use \u{b7} {detail}");
            }
            dialog::choice(
                ("profile", i),
                o.name.clone(),
                div()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .child(detail),
                i == state.selected,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.select_profile(i, cx)))
        });
        let panel = dialog::panel("profile-dialog", "Input profile", 460., theme)
            .key_context("MediaDialog")
            .track_focus(&self.bin.dialog_focus)
            .on_key_down(cx.listener(Self::profile_dialog_key))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_weight(FontWeight::MEDIUM)
                            .child(state.subject.clone()),
                    )
                    .child(div().text_color(theme.text_muted).child(
                        state.note.clone().unwrap_or_else(|| {
                            "How the camera recorded the colors. It changes the preview and \
                                 every export."
                                .to_string()
                        }),
                    )),
            )
            .child(
                div()
                    .id("profile-options")
                    .role(Role::RadioGroup)
                    .aria_label("Input profile")
                    .min_h_0()
                    .overflow_y_scroll()
                    .scrolls_to_controls(&self.bin.dialog_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(options),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("profile-cancel", "Cancel", theme)
                            .role(Role::Button)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_media_dialog(window, cx)
                            })),
                    )
                    .child(
                        primary_button("profile-apply", None, "Use profile", theme)
                            .role(Role::Button)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_input_profile(window, cx)
                            })),
                    ),
            );
        Some(dialog::over_window(panel, theme, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_are_their_first_sentence() {
        let apple = "iPhone 15 Pro and later log recording. Curve from Apple's paper (2023): \
                     https://example.com/a.pdf";
        assert_eq!(
            short_description(apple),
            "iPhone 15 Pro and later log recording."
        );
        assert_eq!(short_description("Rec. 709 video."), "Rec. 709 video.");
        assert_eq!(short_description("One line"), "One line");
        let cut = short_description(&"word ".repeat(80));
        assert!(cut.ends_with('\u{2026}') && cut.chars().count() <= 181);
    }
}
