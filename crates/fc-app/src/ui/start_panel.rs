//! What the viewer shows while the project has nothing in it: how to begin, and the projects
//! opened lately (`start.rs`). The viewer stays dark in both themes, so this does too.

use gpui::{
    AnyElement, Context, Div, FontWeight, Role, SharedString, Stateful, div, prelude::*, px,
};

use crate::commands;
use crate::icons::Icon;
use crate::names::short_folder;
use crate::theme::Theme;
use crate::ui::focus::{Control, Scrolls};
use crate::ui::{TEXT, TEXT_SMALL, TEXT_XS, action_tooltip, icon, primary_button, tooltip};
use crate::workspace::Workspace;

const WIDTH: f32 = 448.0;

/// A quiet button on the viewer's dark ground.
fn dark_button(
    id: &'static str,
    glyph: Icon,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    let label = label.into();
    let (line, bright) = (theme.viewer_text.opacity(0.22), theme.viewer_text);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .h(px(28.))
        .px_2p5()
        .rounded(px(4.))
        .border_1()
        .border_color(line)
        .text_size(px(TEXT_SMALL))
        .text_color(bright)
        .whitespace_nowrap()
        .cursor_pointer()
        .control(Role::Button, label.clone(), theme.viewer_text)
        .hover(move |s| s.bg(bright.opacity(0.1)))
        .child(icon(glyph, 14., theme.viewer_text_dim))
        .child(label)
}

impl Workspace {
    pub(super) fn render_start_panel(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mac = self.is_mac(cx);
        let bright = theme.viewer_text;
        let recent = self
            .bin
            .recent
            .iter()
            // The open project (saved while empty) is no way to go on.
            .filter(|p| self.file.path() != Some(p.as_path()))
            .enumerate()
            .map(|(i, path)| {
                let open = path.clone();
                let name = crate::project_file::name_of(path);
                div()
                    .id(("recent", i))
                    .flex_none()
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .control(Role::Button, format!("Open {name}"), theme.viewer_text)
                    .hover(move |s| s.bg(bright.opacity(0.1)))
                    .tooltip(tooltip(path.display().to_string(), None))
                    .child(icon(Icon::Film, 13., theme.viewer_text_dim))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(theme.viewer_text)
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.viewer_text_dim)
                            .child(
                                path.parent()
                                    .map(|p| short_folder(p, 2))
                                    .unwrap_or_default(),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_recent(open.clone(), window, cx)
                    }))
            })
            .collect::<Vec<_>>();
        div()
            .relative()
            .max_h_full()
            .min_h_0()
            .w(px(WIDTH))
            .max_w_full()
            // Tight, so a recent project shows whole in the smallest window.
            .px_4()
            .py_1p5()
            .flex()
            .flex_col()
            .gap_2()
            .text_size(px(TEXT_SMALL))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(TEXT + 2.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.viewer_text)
                            .child("Start with your clips"),
                    )
                    .child(div().text_color(theme.viewer_text_dim).child(
                        "Drop video, music or whole folders anywhere in this window. Framecut \
                         reads your files where they are and never changes them.",
                    )),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        primary_button(
                            "start-files",
                            Some(Icon::Plus),
                            "Import files\u{2026}",
                            theme,
                        )
                        .role(Role::Button)
                        .tooltip(action_tooltip::<commands::ImportFiles>(mac))
                        .on_click(cx.listener(|this, _, w, cx| this.import_files(w, cx))),
                    )
                    .child(
                        dark_button(
                            "start-folder",
                            Icon::FolderPlus,
                            "Import folder\u{2026}",
                            theme,
                        )
                        .tooltip(action_tooltip::<commands::ImportFolder>(mac))
                        .on_click(cx.listener(|this, _, w, cx| this.import_folder(w, cx))),
                    )
                    .child(
                        dark_button(
                            "start-open",
                            Icon::FolderOpen,
                            "Open project\u{2026}",
                            theme,
                        )
                        .tooltip(action_tooltip::<commands::OpenProject>(mac))
                        .on_click(cx.listener(|this, _, w, cx| this.open_project(w, cx))),
                    ),
            )
            .when(!recent.is_empty(), |d| {
                d.child(
                    div()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(TEXT_XS))
                                .text_color(theme.viewer_text_dim)
                                .child("Recent projects"),
                        )
                        .child(
                            div()
                                .id("recent-projects")
                                .min_h_0()
                                .mx(px(-8.))
                                .overflow_y_scroll()
                                .scrolls_to_controls(&self.bin.recent_scroll)
                                .flex()
                                .flex_col()
                                .children(recent),
                        ),
                )
            })
            .into_any_element()
    }
}
