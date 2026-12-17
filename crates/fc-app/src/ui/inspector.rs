//! Inspector: properties of the selected clip, in tabs Cut, Color, Audio and Title.
//!
//! Cut and Color are live: Color edits the clip's grade (see `grading.rs`). Audio and Title
//! show their layout with neutral values until the audio engine and compositor provide the
//! operations behind them.

use std::rc::Rc;

use fc_playback::grade::GradeParams;
use fc_timeline::TrackKind;
use gpui::{
    Context, CursorStyle, Div, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    SharedString, Styled, canvas, div, prelude::*, px,
};

use crate::commands;
use crate::grade::{GradeField, LUT_INPUT_DISPLAY, LUT_INPUT_LOG};
use crate::theme::{Theme, mono_font};
use crate::timecode::{rate_label, timecode};
use crate::ui::{action_tooltip, button, header_title, panel_header, toggle, tooltip};
use crate::workspace::{InspectorTab, Page, Workspace};

fn row(label: &str, value: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .h(px(24.))
        .child(div().text_color(theme.text_muted).child(label.to_string()))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(value.into()),
        )
}

fn tc_row(label: &str, value: String, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(24.))
        .child(div().text_color(theme.text_muted).child(label.to_string()))
        .child(div().font(mono_font()).text_size(px(12.)).child(value))
}

fn section(title: &str, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .pb_1()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(title.to_string()),
        )
}

/// A read-only slider showing a neutral value.
fn slider(label: &str, fraction: f32, value: &str, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .h(px(26.))
        .child(
            div()
                .w(px(84.))
                .flex_none()
                .text_color(theme.text_muted)
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .h(px(3.))
                .relative()
                .bg(theme.sunken)
                .child(div().h_full().w(gpui::relative(fraction)).bg(theme.accent))
                .child(
                    div()
                        .absolute()
                        .top(px(-4.))
                        .left(gpui::relative(fraction))
                        .ml(px(-3.))
                        .w(px(7.))
                        .h(px(11.))
                        .bg(theme.text),
                ),
        )
        .child(
            div()
                .w(px(54.))
                .flex_none()
                .flex()
                .justify_end()
                .px_1()
                .bg(theme.sunken)
                .border_1()
                .border_color(theme.border)
                .font(mono_font())
                .text_size(px(11.))
                .child(value.to_string()),
        )
}

impl Workspace {
    pub fn render_inspector(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let rate = self.rate();
        let seq = self.sequence();
        let clip = self.selection.first().and_then(|id| seq.clip(*id)).cloned();
        let summary = clip
            .as_ref()
            .map(|c| format!("{} · {}", self.clip_name(c), timecode(c.duration, rate)));
        let title = if self.page == Page::Color {
            "Color grade"
        } else {
            "Inspector"
        };
        let header = panel_header(theme)
            .child(header_title(title))
            .child(div().flex_1())
            .when_some(summary, |d, s| {
                d.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(12.))
                        .text_color(theme.text_dim)
                        .child(s),
                )
            });

        let tabs = div()
            .flex()
            .gap_1()
            .m_2()
            .p(px(2.))
            .bg(theme.sunken)
            .rounded(px(3.))
            .children(InspectorTab::ALL.iter().enumerate().map(|(i, &tab)| {
                let active = self.inspector_tab == tab;
                let hover = theme.hover;
                div()
                    .id(("inspector-tab", i))
                    .flex_1()
                    .flex()
                    .justify_center()
                    .py(px(3.))
                    .rounded(px(2.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(if active { theme.text } else { theme.text_muted })
                    .when(active, |d| d.bg(theme.active))
                    .hover(move |s| s.bg(hover))
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.inspector_tab = tab;
                        cx.notify();
                    }))
            }));

        let content = match self.inspector_tab {
            InspectorTab::Cut => match &clip {
                Some(c) => {
                    let track = seq
                        .track_of(c.id)
                        .map(|t| self.track_label(t.id()))
                        .unwrap_or_default();
                    let linked: Vec<String> = seq
                        .linked(c.id)
                        .into_iter()
                        .filter(|id| *id != c.id)
                        .filter_map(|id| seq.track_of(id).map(|t| self.track_label(t.id())))
                        .collect();
                    let speed = format!("{:.0}%", c.speed.to_f64() * 100.0);
                    section("Clip", theme)
                        .child(row("Name", self.clip_name(c), theme))
                        .child(row("Track", track, theme))
                        .child(tc_row("Start", timecode(c.timeline_start, rate), theme))
                        .child(tc_row("End", timecode(c.timeline_end(), rate), theme))
                        .child(tc_row("Duration", timecode(c.duration, rate), theme))
                        .child(tc_row("Source in", timecode(c.source_in, rate), theme))
                        .child(tc_row("Source out", timecode(c.source_out(), rate), theme))
                        .child(row("Speed", speed, theme))
                        .child(row(
                            "Linked to",
                            if linked.is_empty() {
                                "—".to_string()
                            } else {
                                linked.join(", ")
                            },
                            theme,
                        ))
                        .into_any_element()
                }
                None => {
                    let clips: usize = seq.tracks().map(|t| t.clips().len()).sum();
                    let video = seq.tracks_of(TrackKind::Video).count();
                    let audio = seq.tracks_of(TrackKind::Audio).count();
                    section("Sequence", theme)
                        .child(row("Name", seq.name().to_string(), theme))
                        .child(row("Frame rate", rate_label(rate), theme))
                        .child(tc_row("Duration", timecode(seq.duration(), rate), theme))
                        .child(row(
                            "Tracks",
                            format!("{video} video, {audio} audio"),
                            theme,
                        ))
                        .child(row("Clips", clips.to_string(), theme))
                        .child(
                            div()
                                .pt_2()
                                .text_size(px(12.))
                                .text_color(theme.text_dim)
                                .child("Select a clip on the timeline to see its details."),
                        )
                        .into_any_element()
                }
            },
            InspectorTab::Color => self.render_color_tab(theme, cx).into_any_element(),
            InspectorTab::Audio => div()
                .flex()
                .flex_col()
                .child(
                    section("Level", theme)
                        .child(slider("Gain", 0.5, "0.0 dB", theme))
                        .child(slider("Pan", 0.5, "C", theme)),
                )
                .child(
                    section("Fades", theme)
                        .child(row("Fade in", "0 frames", theme))
                        .child(row("Fade out", "0 frames", theme)),
                )
                .child(note("Gain and fades arrive with the audio engine.", theme))
                .into_any_element(),
            InspectorTab::Title => div()
                .flex()
                .flex_col()
                .child(
                    section("Title", theme)
                        .child(row("Text", "—", theme))
                        .child(row("Style", "Lower third", theme)),
                )
                .child(note("Titles arrive with the compositor.", theme))
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(header)
            .child(tabs)
            .child(
                div()
                    .id("inspector-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
            )
    }
}

impl Workspace {
    /// A grade slider: drag to change (one undo step per drag), double-click to reset. The
    /// fill runs from the neutral value to the current one.
    fn grade_slider(
        &self,
        field: GradeField,
        grade: &GradeParams,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let value = field.get(grade);
        let at = field.fraction(value);
        let neutral = field.fraction(field.neutral());
        let (lo, hi) = (at.min(neutral), at.max(neutral));
        let cells = Rc::clone(&self.grade_sliders);
        let dragging = self.grade.drag.as_ref().is_some_and(|d| d.field == field);
        let changed = (value - field.neutral()).abs() > 1e-9;
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(26.))
            .child(
                div()
                    .w(px(84.))
                    .flex_none()
                    .text_color(if changed {
                        theme.text
                    } else {
                        theme.text_muted
                    })
                    .child(field.label()),
            )
            .child(
                div()
                    .id(("grade-slider", field as usize))
                    .flex_1()
                    .h(px(18.))
                    .relative()
                    .cursor(CursorStyle::ResizeLeftRight)
                    .child(
                        canvas(
                            move |b, _, _| {
                                cells.borrow_mut().insert(field, b);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(7.5))
                            .h(px(3.))
                            .bg(theme.sunken)
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left(gpui::relative(lo))
                                    .w(gpui::relative(hi - lo))
                                    .bg(theme.accent),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(3.5))
                            .left(gpui::relative(at))
                            .ml(px(-3.))
                            .w(px(7.))
                            .h(px(11.))
                            .bg(if dragging { theme.accent } else { theme.text }),
                    )
                    .tooltip(tooltip(
                        format!("{}: drag to change, double-click to reset", field.label()),
                        None,
                    ))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            this.begin_grade_drag(field, e.position.x, e.click_count, cx);
                            cx.stop_propagation();
                        }),
                    ),
            )
            .child(
                div()
                    .w(px(54.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .px_1()
                    .bg(theme.sunken)
                    .border_1()
                    .border_color(theme.border)
                    .font(mono_font())
                    .text_size(px(11.))
                    .child(field.display(value)),
            )
    }

    fn render_color_tab(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mac = self.is_mac(cx);
        let Some(clip) = self
            .grade_target()
            .and_then(|id| self.sequence().clip(id))
            .cloned()
        else {
            return div()
                .flex()
                .flex_col()
                .child(section("Grade", theme).child(note(
                    "Select a video clip on the timeline, or on the Color page move the \
                     playhead over one.",
                    theme,
                )));
        };
        let g = self.grade.shown(&clip);
        let input = self
            .grade_input_profile()
            .unwrap_or_else(|| "Not set".to_string());
        let lut_name = g.lut.as_ref().map(|p| {
            p.file_stem().map_or_else(
                || p.display().to_string(),
                |s| s.to_string_lossy().into_owned(),
            )
        });
        let log_input = g.lut_input != LUT_INPUT_DISPLAY;

        let mut balance = section("Balance", theme);
        for field in GradeField::BALANCE {
            balance = balance.child(self.grade_slider(field, &g, theme, cx));
        }

        let lut_row = div()
            .flex()
            .items_center()
            .gap_1()
            .h(px(26.))
            .child(
                div()
                    .w(px(84.))
                    .flex_none()
                    .text_color(theme.text_muted)
                    .child("LUT"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(lut_name.clone().unwrap_or_else(|| "None".into())),
            )
            .child(
                button("lut-choose", "Choose…", theme)
                    .tooltip(action_tooltip::<commands::ChooseLut>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.choose_lut(w, cx))),
            )
            .when(lut_name.is_some(), |d| {
                d.child(
                    button("lut-clear", "×", theme)
                        .tooltip(tooltip("Remove the LUT", None))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_lut(cx))),
                )
            });
        let mut look = section("Look", theme).child(lut_row);
        if lut_name.is_some() {
            look = look
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .h(px(26.))
                        .child(
                            div()
                                .w(px(84.))
                                .flex_none()
                                .text_color(theme.text_muted)
                                .child("LUT input"),
                        )
                        .child(
                            toggle("lut-log", "Camera log", log_input, theme)
                                .tooltip(tooltip(
                                    "The LUT converts the camera's log signal to display \
                                     (a camera LUT)",
                                    None,
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_lut_input(LUT_INPUT_LOG, cx)
                                })),
                        )
                        .child(
                            toggle("lut-display", "Display", !log_input, theme)
                                .tooltip(tooltip(
                                    "The LUT restyles the neutral display picture (a look LUT)",
                                    None,
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_lut_input(LUT_INPUT_DISPLAY, cx)
                                })),
                        ),
                )
                .child(self.grade_slider(GradeField::LutStrength, &g, theme, cx));
        }
        for field in GradeField::LOOK {
            look = look.child(self.grade_slider(field, &g, theme, cx));
        }

        let compare = div()
            .flex()
            .items_center()
            .gap_1()
            .px_3()
            .py_2()
            .child(
                toggle("grade-bypass", "Before / after", self.grade.bypass, theme)
                    .tooltip(action_tooltip::<commands::ToggleGradeBypass>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_grade_bypass(w, cx))),
            )
            .child(div().flex_1())
            .child(
                button("grade-reset", "Reset", theme)
                    .tooltip(action_tooltip::<commands::ResetGrade>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.reset_grade(w, cx))),
            );

        div()
            .flex()
            .flex_col()
            .child(
                section("Input", theme)
                    .child(row("Clip", self.clip_name(&clip), theme))
                    .child(row("Input", input, theme))
                    .child(row("Output", "Rec.709 SDR", theme)),
            )
            .child(balance)
            .child(look)
            .child(compare)
    }
}

fn note(text: &str, theme: &Theme) -> Div {
    div()
        .px_3()
        .py_2()
        .text_size(px(12.))
        .text_color(theme.text_dim)
        .child(text.to_string())
}
