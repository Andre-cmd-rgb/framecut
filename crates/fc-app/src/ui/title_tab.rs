//! The inspector's Title tab, and the color of a solid color clip in its Cut tab. What the
//! controls do is in `title_editor.rs`.

use fc_core::ClipId;
use fc_timeline::Clip;
use fc_titles::{Align, Color, FadeCurve, SafeArea, Template, TitleSpec};
use gpui::{
    AnyElement, Context, Div, IntoElement, Role, SharedString, Stateful, Toggled, Window, div,
    prelude::*, px,
};

use crate::commands::{self, command_for};
use crate::icons::Icon;
use crate::levels::LevelField;
use crate::theme::Theme;
use crate::title_editor::{Choice, SWATCHES, row_count, row_label, weight};
use crate::titles::{self, TEMPLATES, Title};
use crate::ui::clip_decor::paint_color;
use crate::ui::focus::Control;
use crate::ui::inspector::{SECTION_BUTTON, note, section, section_with};
use crate::ui::value_field::ValueKey;
use crate::ui::{
    TEXT_SMALL, TEXT_XS, accent_text_button, button, checkbox, command_tooltip, icon_button,
    segment, segmented, tooltip,
};
use crate::workspace::Workspace;

/// The labels of the text rows: shorter than the other tabs', so the text has room.
const ROW_LABEL_W: f32 = 52.0;
const HEX_W: f32 = 74.0;
const SWATCH: f32 = 16.0;

/// A small line of explanation under a control.
fn hint(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .py_1()
        .text_size(px(TEXT_XS))
        .text_color(theme.text_dim)
        .child(text.into())
}

fn labeled(label: &'static str, control: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .min_h(px(30.))
        .py(px(2.))
        .text_size(px(TEXT_SMALL))
        .child(div().flex_none().text_color(theme.text_muted).child(label))
        .child(control)
}

impl Workspace {
    pub(super) fn render_title_tab(
        &self,
        clip: Option<&Clip>,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = clip.and_then(|c| Some((c, titles::read_title(self.shown_generator(c.id)?)?)));
        let Some((clip, title)) = title else {
            return self.render_add_title(theme, cx).into_any_element();
        };
        let spec = match title {
            Title::Editable(spec) => spec,
            Title::Newer => {
                return note(
                    "This title was made by a newer Framecut and can't be edited here. It is kept as it is.",
                    theme,
                )
                .into_any_element();
            }
            Title::Unreadable => {
                return note(
                    "This title is damaged and can't be edited. It is kept as it is.",
                    theme,
                )
                .into_any_element();
            }
        };
        let track = self.sequence().track_of(clip.id);
        if let Some(track) = track.filter(|t| t.flags().locked) {
            let label = crate::names::track_label(self.sequence(), track.id());
            return note(
                &format!("{label} is locked. Unlock it to change this title."),
                theme,
            )
            .into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .child(self.render_template(&spec, theme, cx))
            .child(self.render_text(clip.id, &spec, theme, window, cx))
            .child(self.render_style(&spec, theme, cx))
            .child(self.render_margins(&spec, theme, cx))
            .child(self.render_title_fades(&spec, theme, window, cx))
            .into_any_element()
    }

    fn render_add_title(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let framed = |b: Stateful<Div>| b.border_1().border_color(theme.border);
        div()
            .child(note("Select a title on the timeline, or add one:", theme))
            .child(
                div()
                    .px_3()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        framed(button("add-title", "Title", theme))
                            .on_click(cx.listener(|this, _, w, cx| this.add_title(w, cx))),
                    )
                    .child(
                        framed(button("add-lower-third", "Lower third", theme))
                            .on_click(cx.listener(|this, _, w, cx| this.add_lower_third(w, cx))),
                    )
                    .child(
                        framed(button("add-place-and-date", "Place and date", theme))
                            .on_click(cx.listener(|this, _, w, cx| this.add_place_and_date(w, cx))),
                    ),
            )
    }

    /// One control of mutually exclusive choices; `active` lights up.
    fn choices(
        &self,
        id: &'static str,
        name: &'static str,
        options: impl IntoIterator<Item = (&'static str, Choice, bool, Option<&'static str>)>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        segmented(theme).children(options.into_iter().enumerate().map(
            |(i, (label, choice, active, tip))| {
                segment((id, i), label, active, theme)
                    .h(px(24.))
                    .aria_label(format!("{name}: {label}"))
                    .flex_grow(1.)
                    .px(px(5.))
                    .on_click(cx.listener(move |this, _, _, cx| this.choose_for_title(&choice, cx)))
                    .when_some(tip, |d, tip| d.tooltip(tooltip(tip, None)))
            },
        ))
    }

    fn render_template(&self, spec: &TitleSpec, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let options = TEMPLATES.map(|t| {
            let active = t == spec.template;
            (
                titles::template_label(&t),
                Choice::Template(t),
                active,
                None,
            )
        });
        let newer = matches!(spec.template, Template::Unknown(_)).then(|| {
            hint(
                "This title uses a template from a newer Framecut. It is drawn as a centered title.",
                theme,
            )
        });
        section("Template", theme)
            .child(
                self.choices("title-template", "Template", options, theme, cx)
                    .w_full()
                    .my_1(),
            )
            .children(newer)
    }

    fn render_text(
        &self,
        clip: ClipId,
        spec: &TitleSpec,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let place_and_date = spec.template == Template::PlaceAndDate;
        let refill = place_and_date.then(|| {
            icon_button("title-refill", Icon::Reset, theme)
                .size(px(SECTION_BUTTON))
                .when_some(command_for::<commands::RefillTitle>(), |d, c| {
                    d.aria_label(c.label)
                })
                .tooltip(command_tooltip(
                    command_for::<commands::RefillTitle>(),
                    self.is_mac(cx),
                ))
                .on_click(cx.listener(|this, _, w, cx| this.refill_title(w, cx)))
                .into_any_element()
        });
        // Where the camera was, offered under the place.
        let mut recorded_at = place_and_date
            .then(|| self.recorded_at(clip, spec))
            .flatten()
            .map(|place| {
                let label = format!("Recorded at {place}");
                let choice = Choice::Place(place);
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl(px(ROW_LABEL_W + 8.))
                    .child(hint(label, theme).min_w_0())
                    .child(
                        accent_text_button("title-use-place", "Use", theme)
                            .h(px(20.))
                            .px_1()
                            .text_size(px(TEXT_XS))
                            .aria_label("Use the coordinates as the place")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose_for_title(&choice, cx)
                            })),
                    )
            });
        // A row just emptied keeps its field until the keyboard leaves it.
        let rows = row_count(spec).max(self.title.rows());
        let mut text = section_with("Text", refill, theme);
        for row in 0..rows {
            let Some(input) = self.title.row_input(row).cloned() else {
                continue;
            };
            let full = input.read(cx).model.refused();
            let sized = spec.lines.get(row).is_some_and(|l| l.size.is_some());
            text = text.child(
                div()
                    .flex()
                    .gap_2()
                    .py(px(3.))
                    .text_size(px(TEXT_SMALL))
                    .child(
                        div()
                            .id(("title-row-label", row))
                            .w(px(ROW_LABEL_W))
                            .h(px(22.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .text_color(theme.text_muted)
                            .child(row_label(&spec.template, row))
                            .when(sized, |d| {
                                d.tooltip(tooltip("Double-click for the template's size", None))
                                    .on_click(cx.listener(
                                        move |this, e: &gpui::ClickEvent, _, cx| {
                                            if e.click_count() >= 2
                                                && let Some((range, _)) = this.title_size(row)
                                            {
                                                this.set_title_size(row, range.default, cx);
                                            }
                                        },
                                    ))
                            }),
                    )
                    .child(
                        div()
                            .id(("title-row", row))
                            .flex_1()
                            .min_w_0()
                            .child(input)
                            .when(full, |d| {
                                d.tooltip(tooltip("Titles show the first 4,000 characters.", None))
                            }),
                    )
                    .child(self.render_value_field(ValueKey::TitleSize(row), window, theme, cx)),
            );
            if row == 0 {
                text = text.children(recorded_at.take());
            }
        }
        let note = place_and_date
            .then(|| self.date_note(clip, spec))
            .flatten()
            .map(|n| hint(n, theme).pl(px(ROW_LABEL_W + 8.)));
        text.children(note)
    }

    /// The label, the hex field and the swatches.
    fn color_rows(&self, current: Color, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let input = self
            .title
            .color_input()
            .map(|i| div().w(px(HEX_W)).child(i.clone()));
        let swatches = SWATCHES.iter().enumerate().map(|(i, &color)| {
            div()
                .id(("title-swatch", i))
                .control(Role::RadioButton, titles::hex(color), theme.accent_text)
                .aria_toggled(Toggled::from(color == current))
                .p(px(3.))
                .rounded(px(6.))
                .border_1()
                // Not the accent, which the focus ring has.
                .border_color(if color == current {
                    theme.text
                } else {
                    theme.panel.opacity(0.)
                })
                .cursor_pointer()
                .child(
                    div()
                        .size(px(SWATCH))
                        .rounded(px(3.))
                        .bg(paint_color(color))
                        .border_1()
                        .border_color(theme.border),
                )
                .tooltip(tooltip(titles::hex(color), None))
                .on_click(cx.listener(move |this, _, _, cx| this.choose_color(color, cx)))
        });
        div()
            .child(labeled("Color", div().children(input), theme))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .mx(px(-3.))
                    .pb_1()
                    .children(swatches),
            )
    }

    /// The color of a solid color clip, for the Cut tab.
    pub(super) fn render_solid_color(
        &self,
        clip: &Clip,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let color = titles::solid_color(self.shown_generator(clip.id)?)?;
        let locked = self
            .sequence()
            .track_of(clip.id)
            .is_none_or(|t| t.flags().locked);
        let section = section("Solid color", theme);
        Some(if locked {
            section.child(labeled("Color", titles::hex(color), theme))
        } else {
            section.child(self.color_rows(color, theme, cx))
        })
    }

    fn render_style(&self, spec: &TitleSpec, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let align = [
            ("Auto", None),
            ("Left", Some(Align::Left)),
            ("Center", Some(Align::Center)),
            ("Right", Some(Align::Right)),
        ]
        .map(|(label, a)| {
            let tip = a
                .is_none()
                .then_some("The template's side, mirrored for text that reads right to left");
            (label, Choice::Align(a), spec.align == a, tip)
        });
        let current = weight(spec);
        let weights = [
            ("Auto", None),
            ("Regular", Some(400)),
            ("Medium", Some(500)),
            ("Bold", Some(700)),
        ]
        .map(|(label, w)| {
            let tip = w.is_none().then_some("The template's weight for each line");
            (label, Choice::Weight(w), current == Some(w), tip)
        });
        let switch = |id, label, on: bool, choice: fn(bool) -> Choice| {
            checkbox(id, label, on, theme)
                .h(px(26.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.choose_for_title(&choice(!on), cx);
                }))
        };
        let switches = [
            switch(
                "title-box",
                "Box behind text",
                spec.backing.is_some(),
                Choice::Box,
            ),
            switch(
                "title-shadow",
                "Shadow",
                spec.shadow.is_some(),
                Choice::Shadow,
            ),
        ];
        section("Style", theme)
            .child(self.color_rows(spec.color, theme, cx))
            .child(labeled(
                "Align",
                self.choices("title-align", "Align", align, theme, cx),
                theme,
            ))
            .child(labeled(
                "Weight",
                self.choices("title-weight", "Weight", weights, theme, cx),
                theme,
            ))
            .children(switches)
    }

    fn render_margins(&self, spec: &TitleSpec, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let options = [
            (
                "Title safe",
                SafeArea::TITLE_SAFE,
                "Text stays 5% away from the edges of the picture",
            ),
            (
                "Action safe",
                SafeArea::ACTION_SAFE,
                "Text stays 3.5% away from the edges of the picture",
            ),
        ]
        .map(|(label, area, tip)| {
            (
                label,
                Choice::Margins(area),
                spec.safe_area == area,
                Some(tip),
            )
        });
        let guides = checkbox(
            "show-guides",
            "Show guides in viewer",
            self.safe_guides,
            theme,
        )
        .h(px(26.))
        .tooltip(tooltip(
            "Lines at 3.5% and 5% from the edges, and a box around the text, while paused on the title",
            None,
        ))
        .on_click(cx.listener(|this, _, w, cx| this.toggle_safe_guides(w, cx)));
        section("Safe area", theme)
            .child(labeled(
                "Margins",
                self.choices("title-margins", "Margins", options, theme, cx),
                theme,
            ))
            .child(guides)
    }

    fn render_title_fades(
        &self,
        spec: &TitleSpec,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let curves = [("Linear", FadeCurve::Linear), ("Smooth", FadeCurve::Smooth)]
            .map(|(label, c)| (label, Choice::Curve(c), spec.fade_curve == c, None));
        section("Fades", theme)
            .children(self.fade_rows(
                [LevelField::VideoFadeIn, LevelField::VideoFadeOut],
                theme,
                window,
                cx,
            ))
            .child(labeled(
                "Curve",
                self.choices("title-curve", "Fade curve", curves, theme, cx),
                theme,
            ))
    }
}
