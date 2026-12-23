//! The relink review (`relink.rs`): each source with a problem and the files that may be it.
//! An identical file is preselected; any other says how it differs. Enter relinks what is
//! chosen, Esc or a click outside closes the review and changes nothing.
//!
//! ```text
//! Relink media
//! Harbor morning.mov                                      [Choose file…]
//! Missing from /Volumes/Card 1
//! (•) /Volumes/Archive/Card 1    The same file
//! ( ) /Volumes/Old               Another file: 0:03 long instead of 0:04
//!
//! [Search a folder…]  Found 1 file in Archive.     [Cancel] [Relink 1 file]
//! ```

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, KeyDownEvent, Role, Window, div, prelude::*, px,
};

use crate::icons::Icon;
use crate::media_bin::MediaDialog;
use crate::names::short_folder;
use crate::relink::{RelinkOption, RelinkRow};
use crate::theme::Theme;
use crate::ui::{TEXT_XS, button, dialog, labeled_button, primary_button, tooltip};
use crate::workspace::Workspace;

/// What the button that relinks says.
fn relink_label(chosen: usize, applying: bool) -> String {
    match (applying, chosen) {
        (true, _) => "Relinking\u{2026}".to_string(),
        (false, 0) => "Relink".to_string(),
        (false, 1) => "Relink 1 file".to_string(),
        (false, n) => format!("Relink {n} files"),
    }
}

/// An option's label: its folder, after its name when that is another one than the source's.
fn option_label(option: &RelinkOption, source: &str) -> String {
    let folder = option
        .path
        .parent()
        .map_or_else(String::new, |p| short_folder(p, 4));
    let name = crate::imports::display_name(&option.path);
    if name == source {
        folder
    } else {
        format!("{name} in {folder}")
    }
}

impl Workspace {
    fn relink_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match e.keystroke.key.as_str() {
            "escape" => self.close_media_dialog(window, cx),
            "enter" => self.apply_relink(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn relink_row(
        &self,
        row: &RelinkRow,
        searching: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let media = row.media;
        let options = row.options.iter().enumerate().map(|(i, o)| {
            dialog::choice(
                ("relink-option", media.0 * 1000 + i as u64),
                option_label(o, &row.name),
                div()
                    .text_size(px(TEXT_XS))
                    .text_color(if o.identical {
                        theme.ok
                    } else {
                        theme.text_muted
                    })
                    .child(o.note.clone()),
                row.chosen == Some(i),
                theme,
            )
            .tooltip(tooltip(o.path.display().to_string(), None))
            .on_click(cx.listener(move |this, _, _, cx| this.choose_relink_option(media, i, cx)))
        });
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .py_2()
            .border_t_1()
            .border_color(theme.border_soft)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(row.name.clone()),
                            )
                            .child(
                                div()
                                    .id(("relink-problem", media.0))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_size(px(TEXT_XS))
                                    .text_color(theme.text_dim)
                                    .tooltip(tooltip(row.was.display().to_string(), None))
                                    .child(row.problem.clone()),
                            ),
                    )
                    .child(
                        button(("relink-choose", media.0), "Choose file\u{2026}", theme)
                            .role(Role::Button)
                            .aria_label(format!("Choose the file for {}", row.name))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose_relink_file(media, cx)
                            })),
                    ),
            )
            .children(options)
            .when(row.options.is_empty() && !searching, |d| {
                d.child(
                    div()
                        .px_2()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.text_dim)
                        .child(match row.incomplete {
                            true => {
                                "No whole copy found yet. Search the folder or disk it may be on."
                            }
                            false => "Not found yet. Search the folder or disk it may be on.",
                        }),
                )
            })
            .when_some(row.error.clone(), |d, e| {
                d.child(
                    div()
                        .px_2()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.error)
                        .child(e),
                )
            })
    }

    pub(super) fn render_relink_dialog(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(MediaDialog::Relink(review)) = &self.bin.dialog else {
            return None;
        };
        let searching = review.is_searching();
        // Every file came back by itself.
        let done = review.rows.is_empty();
        let chosen = review.chosen().len();
        let ready = chosen > 0 && !review.applying;
        let rows: Vec<_> = review
            .rows
            .iter()
            .map(|r| self.relink_row(r, searching, theme, cx).into_any_element())
            .collect();
        let status = if searching {
            Some("Searching\u{2026}".to_string())
        } else {
            review.message.clone()
        };
        let tip = "Look in a folder and everything below it for all files not found yet";
        let label = "Search a folder\u{2026}";
        let search = labeled_button("relink-search", Icon::Search, label, theme)
            .role(Role::Button)
            .tooltip(tooltip(tip, None))
            .on_click(cx.listener(|this, _, _, cx| this.search_relink_folder(cx)));
        let panel = dialog::panel("relink-dialog", "Relink media", 620., theme)
            .key_context("MediaDialog")
            .track_focus(&self.bin.dialog_focus)
            .on_key_down(cx.listener(Self::relink_key))
            .when(!done, |d| {
                d.child(div().flex_none().text_color(theme.text_muted).child(
                    "Choose the file for each clip. Your edits, marks and color stay as they are.",
                ))
            })
            .child(
                div()
                    .id("relink-rows")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(!done, |d| d.child(search))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.text_dim)
                            .children(status),
                    )
                    .when(searching, |d| {
                        d.child(
                            button("relink-stop", "Stop", theme)
                                .role(Role::Button)
                                .aria_label("Stop searching")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.stop_relink_search(cx)),
                                ),
                        )
                    })
                    .child(
                        button(
                            "relink-cancel",
                            if done { "Close" } else { "Cancel" },
                            theme,
                        )
                        .role(Role::Button)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_media_dialog(window, cx)),
                        ),
                    )
                    .when(!done, |d| {
                        d.child(
                            primary_button(
                                "relink-apply",
                                None,
                                relink_label(chosen, review.applying),
                                theme,
                            )
                            .role(Role::Button)
                            .when(!ready, |d| d.opacity(0.5).cursor_default())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.apply_relink(window, cx)),
                            ),
                        )
                    }),
            );
        Some(dialog::over_window(panel, theme, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn options_say_where_and_under_what_name() {
        let folder: std::path::PathBuf = ["disk", "Card 1"].iter().collect();
        let option = |name: &str| RelinkOption {
            path: folder.join(name),
            identical: true,
            longer: false,
            note: String::new(),
        };
        let place = folder.display().to_string();
        assert_eq!(option_label(&option("a.mov"), "a.mov"), place);
        assert_eq!(
            option_label(&option("b.mov"), "a.mov"),
            format!("b.mov in {place}")
        );
        assert!(Path::new(&place).ends_with("Card 1"));
        assert_eq!(relink_label(0, false), "Relink");
        assert_eq!(relink_label(2, false), "Relink 2 files");
        assert_eq!(relink_label(2, true), "Relinking\u{2026}");
    }
}
