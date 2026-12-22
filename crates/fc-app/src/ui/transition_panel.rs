//! The inspector's Cut tab for a selected transition: its kind, how long it lasts, where it
//! sits on the cut, and how many spare frames its clips have for it.

use fc_timeline::{Alignment, Edge, TransitionKind};
use gpui::{
    AnyElement, Context, ParentElement, Role, SharedString, Stateful, Styled, Toggled, Window, div,
    prelude::*, px,
};

use crate::commands;
use crate::theme::{Theme, mono_font};
use crate::timecode::copy_time;
use crate::transitions::{kind_name, parts, side_of, spare_frames};
use crate::ui::focus::Control;
use crate::ui::inspector::section;
use crate::ui::value_field::ValueKey;
use crate::ui::{TEXT_SMALL, action_tooltip, button};
use crate::workspace::Workspace;

/// The kinds offered, in the order of the toolbox.
const KINDS: [TransitionKind; 3] = [
    TransitionKind::CrossDissolve,
    TransitionKind::DipToBlack,
    TransitionKind::DipToWhite,
];

const PLACES: [(Alignment, &str); 3] = [
    (Alignment::EndAtCut, "Ends at cut"),
    (Alignment::Center, "Centered on cut"),
    (Alignment::StartAtCut, "Starts at cut"),
];

/// One choice of several, 24 px tall: a ring with a dot on the current one. Not yet a stop for
/// Tab: one of the kinds can't be chosen.
fn radio(
    id: (&'static str, usize),
    label: impl Into<SharedString>,
    on: bool,
    theme: &Theme,
) -> Stateful<gpui::Div> {
    let (label, hover, bright) = (label.into(), theme.hover, theme.text);
    div()
        .id(id)
        .role(Role::RadioButton)
        .aria_label(label.clone())
        .aria_toggled(Toggled::from(on))
        .h(px(24.))
        .mx(px(-6.))
        .px(px(6.))
        .flex()
        .items_center()
        .gap_2()
        .rounded(px(3.))
        .cursor_pointer()
        .text_size(px(TEXT_SMALL))
        .text_color(if on { theme.text } else { theme.text_muted })
        .hover(move |s| s.bg(hover).text_color(bright))
        .child(
            div()
                .size(px(12.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(if on { theme.accent } else { theme.text_dim })
                .when(on, |d| {
                    d.child(div().size(px(6.)).rounded_full().bg(theme.accent))
                }),
        )
        .child(label)
}

impl Workspace {
    /// The kind of the selected transition, for the inspector's header.
    pub(super) fn transition_title(&self) -> Option<&'static str> {
        self.selected_transition()
            .map(|(_, spec)| kind_name(&spec.kind))
    }

    /// The panel for the selected transition; `None` when none is selected.
    pub(super) fn render_transition_panel(
        &mut self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let mac = self.is_mac(cx);
        let (id, spec) = self.selected_transition()?;
        let duration = self.render_value_field(ValueKey::TransitionDuration(id), window, theme, cx);

        let kinds = KINDS.iter().enumerate().map(|(i, kind)| {
            radio(
                ("transition-kind", i),
                kind_name(kind),
                spec.kind == *kind,
                theme,
            )
            .control(Role::RadioButton, kind_name(kind), theme.accent_text)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some((id, now)) = this.selected_transition()
                    && now.kind != KINDS[i]
                {
                    let kind = KINDS[i].clone();
                    this.change_transition(id, fc_timeline::TransitionSpec { kind, ..now }, cx);
                }
            }))
        });
        // A kind from a newer Framecut plays as a dissolve; it stays until another is chosen.
        let unknown = (!KINDS.contains(&spec.kind)).then(|| {
            radio(
                ("transition-kind", KINDS.len()),
                kind_name(&spec.kind),
                true,
                theme,
            )
        });
        let places = PLACES.iter().enumerate().map(|(i, &(alignment, label))| {
            radio(
                ("transition-place", i),
                label,
                spec.alignment == alignment,
                theme,
            )
            .control(Role::RadioButton, label, theme.accent_text)
            .on_click(cx.listener(move |this, _, _, cx| this.align_transition(alignment, cx)))
        });

        // What is on screen: the change in progress while its duration is dragged.
        let seq = self.shown_sequence();
        let tr = seq.transition(id)?;
        let rate = seq.frame_rate();
        let (before, after) = parts(&tr.spec());
        let spare =
            [(tr.from, Edge::Out, after), (tr.to, Edge::In, before)].map(|(clip, edge, needed)| {
                let clip = seq.clip(clip)?;
                let spare = spare_frames(&self.project, clip, edge);
                let value = match spare {
                    Some(t) => format!("{} of {}", copy_time(t, rate), copy_time(needed, rate)),
                    None => "\u{2014}".to_string(),
                };
                let short = spare.is_some_and(|t| t < needed);
                Some(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .h(px(24.))
                        .text_size(px(TEXT_SMALL))
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .gap_1()
                                .whitespace_nowrap()
                                .text_color(theme.text_muted)
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(self.clip_name(clip)),
                                )
                                .child(div().flex_none().child(side_of(edge))),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font(mono_font())
                                .when(short, |d| d.text_color(theme.error))
                                .child(value),
                        ),
                )
            });

        Some(
            div()
                .flex()
                .flex_col()
                .child(
                    section("Transition", theme)
                        .children(kinds)
                        .children(unknown)
                        .child(
                            div()
                                .h(px(28.))
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(TEXT_SMALL))
                                .child(div().text_color(theme.text_muted).child("Duration"))
                                .child(duration),
                        ),
                )
                .child(section("Position", theme).children(places))
                .child(section("Spare frames", theme).children(spare.into_iter().flatten()))
                .child(
                    div().px_3().py_2p5().flex().child(
                        button("remove-transition", "Remove transition", theme)
                            .tooltip(action_tooltip::<commands::DeleteSelection>(mac))
                            .on_click(cx.listener(|this, _, w, cx| this.delete_selection(w, cx))),
                    ),
                )
                .into_any_element(),
        )
    }
}
