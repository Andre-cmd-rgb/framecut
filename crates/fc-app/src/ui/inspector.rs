//! Inspector: properties of the selected clip, in tabs Cut, Color, Audio and Title. On the
//! Color page it is the grade alone.
//!
//! Cut and Color are live: Color edits the clip's grade (see `grading.rs`). Audio and Title
//! show their layout with neutral values until the audio engine and compositor provide the
//! operations behind them.

use std::rc::Rc;

use fc_playback::grade::GradeParams;
use fc_timeline::TrackKind;
use gpui::{
    Context, CursorStyle, Div, FontWeight, Hsla, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, SharedString, Styled, Window, canvas, div, linear_color_stop, linear_gradient,
    prelude::*, px, rgb,
};

use crate::commands::{self, command_for};
use crate::grade::{GradeField, LUT_INPUT_DISPLAY, LUT_INPUT_LOG};
use crate::icons::Icon;
use crate::theme::{Theme, mono_font};
use crate::timecode::{rate_label, timecode};
use crate::ui::value_field::ValueKey;
use crate::ui::{
    TEXT_SMALL, TEXT_XS, action_tooltip, button, header_note, header_title, icon, icon_button,
    keycap, panel_header, toggle, tooltip,
};
use crate::workspace::{InspectorTab, Page, Workspace};

const LABEL_W: f32 = 82.0;
const VALUE_W: f32 = 52.0;

fn row(label: &str, value: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .h(px(24.))
        .text_size(px(TEXT_SMALL))
        .child(
            div()
                .flex_none()
                .text_color(theme.text_muted)
                .child(label.to_string()),
        )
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
        .text_size(px(TEXT_SMALL))
        .child(div().text_color(theme.text_muted).child(label.to_string()))
        .child(div().font(mono_font()).child(value))
}

/// A titled group of rows, divided from the next by a soft line.
pub(super) fn section(title: &str, theme: &Theme) -> Div {
    section_with(title, None, theme)
}

fn section_with(title: &str, action: Option<gpui::AnyElement>, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .px_3()
        .pt_2p5()
        .pb_2()
        .border_b_1()
        .border_color(theme.border_soft)
        .child(
            div()
                .h(px(22.))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(TEXT_XS))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_dim)
                        .child(title.to_uppercase()),
                )
                .children(action),
        )
}

/// A value box: monospace, right-aligned.
fn value_box(value: impl Into<SharedString>, changed: bool, theme: &Theme) -> Div {
    div()
        .w(px(VALUE_W))
        .h(px(20.))
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .px_1p5()
        .rounded(px(3.))
        .bg(theme.sunken)
        .border_1()
        .border_color(theme.border_soft)
        .font(mono_font())
        .text_size(px(TEXT_XS))
        .text_color(if changed {
            theme.accent_text
        } else {
            theme.text_muted
        })
        .child(value.into())
}

/// What a slider's track shows: the quantity it changes (cool to warm, green to magenta...),
/// or a plain track with the change from neutral filled in the accent.
fn slider_track(field: Option<GradeField>, theme: &Theme) -> Option<(Hsla, Hsla)> {
    let c = |hex: u32| -> Hsla { rgb(hex).into() };
    let strength = if theme.dark { 0.75 } else { 0.9 };
    let pair = match field? {
        GradeField::Exposure => (c(0x1a1a1a), c(0xf2f2f2)),
        GradeField::Temperature => (c(0x3f78d8), c(0xe7a43c)),
        GradeField::Tint => (c(0x3fae62), c(0xc552b8)),
        GradeField::Saturation => (c(0x8a8a8a), c(0xe2553b)),
        GradeField::Contrast | GradeField::LutStrength => return None,
    };
    Some((pair.0.opacity(strength), pair.1.opacity(strength)))
}

/// The track, neutral mark and handle of a slider at `at` (0 to 1) with neutral at `neutral`.
fn slider_body(
    gradient: Option<(Hsla, Hsla)>,
    at: f32,
    neutral: f32,
    active: bool,
    theme: &Theme,
) -> Div {
    let (lo, hi) = (at.min(neutral), at.max(neutral));
    // A ring keeps a gradient's ends visible where they match the panel (white on the light
    // theme, black on the dark one).
    let ring = gradient.is_some().then(|| {
        div()
            .absolute()
            .left(px(-1.))
            .right(px(-1.))
            .top(px(6.))
            .h(px(6.))
            .rounded(px(3.))
            .bg(theme.border)
    });
    let track = div()
        .absolute()
        .left_0()
        .right_0()
        .top(px(7.))
        .h(px(4.))
        .rounded(px(2.))
        .overflow_hidden();
    let track = match gradient {
        Some((from, to)) => track.bg(linear_gradient(
            90.,
            linear_color_stop(from, 0.),
            linear_color_stop(to, 1.),
        )),
        None => track.bg(theme.active).child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(gpui::relative(lo))
                .w(gpui::relative(hi - lo))
                .bg(theme.accent),
        ),
    };
    div()
        .size_full()
        .relative()
        .children(ring)
        .child(track)
        // Neutral: where a double click returns the slider.
        .child(
            div()
                .absolute()
                .top(px(3.))
                .left(gpui::relative(neutral))
                .w(px(1.))
                .h(px(12.))
                .bg(theme.text_dim),
        )
        .child(
            div()
                .absolute()
                .top(px(2.))
                .left(gpui::relative(at))
                .ml(px(-3.))
                .w(px(6.))
                .h(px(14.))
                .rounded(px(2.))
                .border_1()
                .border_color(theme.panel)
                .bg(if active { theme.accent } else { theme.text }),
        )
}

/// A read-only slider showing a neutral value.
fn slider(label: &str, fraction: f32, value: &str, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .h(px(28.))
        .text_size(px(TEXT_SMALL))
        .child(
            div()
                .w(px(LABEL_W))
                .flex_none()
                .text_color(theme.text_muted)
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .h(px(18.))
                .opacity(0.6)
                .child(slider_body(None, fraction, fraction, false, theme)),
        )
        .child(value_box(value.to_string(), false, theme))
}

impl Workspace {
    pub fn render_inspector(
        &mut self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let rate = self.rate();
        let seq = self.sequence();
        let clip = self
            .selection
            .first_clip()
            .and_then(|id| seq.clip(id))
            .cloned();
        let color_page = self.page == Page::Color;
        let tab = if color_page {
            InspectorTab::Color
        } else {
            self.inspector_tab
        };
        let header = if color_page {
            let target = self
                .grade_target()
                .and_then(|id| self.sequence().clip(id))
                .map(|c| self.clip_name(c));
            panel_header(theme)
                .child(header_title("Color grade"))
                .when_some(target, |d, name| d.child(header_note(name, theme)))
                .child(div().flex_1())
                .child(
                    icon_button("grade-reset", Icon::Reset, theme)
                        .tooltip(action_tooltip::<commands::ResetGrade>(mac))
                        .on_click(cx.listener(|this, _, w, cx| this.reset_grade(w, cx))),
                )
        } else {
            panel_header(theme)
                .child(header_title("Inspector"))
                .when_some(clip.as_ref(), |d, c| {
                    d.child(header_note(self.clip_name(c), theme))
                })
                .when_some(self.transition_title(), |d, kind| {
                    d.child(header_note(kind, theme))
                })
        };

        let tabs = (!color_page).then(|| {
            div()
                .flex_none()
                .flex()
                .gap(px(2.))
                .mx_3()
                .my_2()
                .p(px(2.))
                .rounded(px(5.))
                .bg(theme.sunken)
                .border_1()
                .border_color(theme.border_soft)
                .children(InspectorTab::ALL.iter().enumerate().map(|(i, &t)| {
                    let active = tab == t;
                    let (hover, bright) = (theme.hover, theme.text);
                    div()
                        .id(("inspector-tab", i))
                        .flex_1()
                        .h(px(22.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(3.))
                        .cursor_pointer()
                        .text_size(px(TEXT_SMALL))
                        .map(|d| {
                            if active {
                                d.bg(theme.active).text_color(theme.text)
                            } else {
                                d.text_color(theme.text_muted)
                                    .hover(move |s| s.bg(hover).text_color(bright))
                            }
                        })
                        .child(t.label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.inspector_tab = t;
                            cx.notify();
                        }))
                }))
        });

        let content = match tab {
            InspectorTab::Cut => match &clip {
                Some(c) => {
                    let track = seq
                        .track_of(c.id)
                        .map(|t| self.track_title(t.id()))
                        .unwrap_or_default();
                    let linked: Vec<String> = seq
                        .linked(c.id)
                        .into_iter()
                        .filter(|id| *id != c.id)
                        .filter_map(|id| seq.track_of(id).map(|t| self.track_title(t.id())))
                        .collect();
                    let speed = format!("{:.0}%", c.speed.to_f64() * 100.0);
                    let selected = self.selection.clips().len();
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            section("Clip", theme)
                                .child(row("Name", self.clip_name(c), theme))
                                .child(row("Track", track, theme))
                                .child(row(
                                    "Linked to",
                                    if linked.is_empty() {
                                        "\u{2014}".to_string()
                                    } else {
                                        linked.join(", ")
                                    },
                                    theme,
                                ))
                                .when(selected > 1, |d| {
                                    d.child(row("Selected", format!("{selected} clips"), theme))
                                }),
                        )
                        .child(
                            section("Timeline", theme)
                                .child(tc_row("Start", timecode(c.timeline_start, rate), theme))
                                .child(tc_row("End", timecode(c.timeline_end(), rate), theme))
                                .child(tc_row("Duration", timecode(c.duration, rate), theme)),
                        )
                        .child(
                            section("Source", theme)
                                .child(tc_row("In", timecode(c.source_in, rate), theme))
                                .child(tc_row("Out", timecode(c.source_out(), rate), theme))
                                .child(row("Speed", speed, theme)),
                        )
                        .into_any_element()
                }
                None => self
                    .render_transition_panel(theme, window, cx)
                    .unwrap_or_else(|| {
                        self.render_sequence_overview(theme, mac).into_any_element()
                    }),
            },
            InspectorTab::Color => self.render_color_tab(theme, window, cx).into_any_element(),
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
                        .child(row("Text", "\u{2014}", theme))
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
            .children(tabs)
            .child(
                div()
                    .id("inspector-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
            )
    }

    /// With nothing selected: the sequence at a glance and the keys that build it.
    fn render_sequence_overview(&self, theme: &Theme, mac: bool) -> Div {
        let seq = self.sequence();
        let rate = self.rate();
        let clips: usize = seq.tracks().map(|t| t.clips().len()).sum();
        let video = seq.tracks_of(TrackKind::Video).count();
        let audio = seq.tracks_of(TrackKind::Audio).count();
        let fact = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.text_dim)
                        .child(label),
                )
                .child(div().text_size(px(TEXT_SMALL)).child(value))
        };
        let shortcut = |label: &'static str, keys: Vec<Option<&'static commands::Command>>| {
            div()
                .h(px(24.))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_size(px(TEXT_SMALL))
                .child(div().text_color(theme.text_muted).child(label))
                .child(
                    div().flex().gap_1().children(
                        keys.into_iter()
                            .filter_map(|c| c.and_then(|c| commands::shortcut(c, mac)))
                            .map(|k| keycap(k, theme)),
                    ),
                )
        };
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_3()
                    .pt_3()
                    .pb_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .border_b_1()
                    .border_color(theme.border_soft)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(TEXT_XS))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_dim)
                                    .child("SEQUENCE"),
                            )
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(seq.name().to_string()),
                            )
                            .child(
                                div()
                                    .font(mono_font())
                                    .text_size(px(18.))
                                    .text_color(theme.text_muted)
                                    .child(timecode(seq.duration(), rate)),
                            ),
                    )
                    .child(
                        div()
                            .grid()
                            .grid_cols(2)
                            .gap_x_3()
                            .gap_y_2()
                            .child(fact("Frame rate", rate_label(rate)))
                            .child(fact(
                                "Audio",
                                format!("{} kHz", seq.audio_sample_rate() / 1000),
                            ))
                            .child(fact(
                                "Tracks",
                                format!("{video} video \u{00b7} {audio} audio"),
                            ))
                            .child(fact(
                                "Clips",
                                if clips == 0 {
                                    "None yet".to_string()
                                } else {
                                    clips.to_string()
                                },
                            )),
                    ),
            )
            .child(
                section("Keys", theme)
                    .child(shortcut(
                        "Play, shuttle",
                        vec![
                            command_for::<commands::PlayPause>(),
                            command_for::<commands::ShuttleReverse>(),
                            command_for::<commands::ShuttleStop>(),
                            command_for::<commands::ShuttleForward>(),
                        ],
                    ))
                    .child(shortcut(
                        "Mark in, out",
                        vec![
                            command_for::<commands::MarkIn>(),
                            command_for::<commands::MarkOut>(),
                        ],
                    ))
                    .child(shortcut(
                        "Append to timeline",
                        vec![command_for::<commands::AppendToTimeline>()],
                    ))
                    .child(shortcut(
                        "Split at playhead",
                        vec![command_for::<commands::SplitAtPlayhead>()],
                    ))
                    .child(shortcut(
                        "Previous, next edit",
                        vec![
                            command_for::<commands::PreviousEdit>(),
                            command_for::<commands::NextEdit>(),
                        ],
                    ))
                    .child(shortcut(
                        "All commands",
                        vec![command_for::<commands::TogglePalette>()],
                    )),
            )
            .child(note(
                "Select a clip on the timeline to see its details.",
                theme,
            ))
    }
}

impl Workspace {
    /// A grade slider: drag to change (one undo step per drag), double-click to reset. The
    /// track shows what the slider changes; the value box turns to the accent once it does.
    fn grade_slider(
        &self,
        field: GradeField,
        grade: &GradeParams,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let value = field.get(grade);
        let at = field.fraction(value);
        let neutral = field.fraction(field.neutral());
        let cells = Rc::clone(&self.grade_sliders);
        let dragging = self.grade.drag.as_ref().is_some_and(|d| d.field == field);
        let changed = (value - field.neutral()).abs() > 1e-9;
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(28.))
            .text_size(px(TEXT_SMALL))
            .child(
                div()
                    .id(("grade-label", field as usize))
                    .w(px(LABEL_W))
                    .flex_none()
                    .text_color(if changed {
                        theme.text
                    } else {
                        theme.text_muted
                    })
                    .child(field.label())
                    // Double-click the label: back to neutral, as on the slider.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            if e.click_count >= 2 {
                                this.change_grade(cx, |g| field.set(g, field.neutral()));
                            }
                        }),
                    ),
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
                    .child(slider_body(
                        slider_track(Some(field), theme),
                        at,
                        neutral,
                        dragging,
                        theme,
                    ))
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
            .child(self.render_value_field(ValueKey::Grade(field), window, theme, cx))
    }

    /// A small button that puts every slider of a section back to neutral, shown only when
    /// one of them moved. `command` is the palette's command for the same reset.
    fn section_reset(
        &self,
        id: &'static str,
        fields: &'static [GradeField],
        command: Option<&'static commands::Command>,
        grade: &GradeParams,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let changed = fields
            .iter()
            .any(|f| (f.get(grade) - f.neutral()).abs() > 1e-9);
        let mac = self.is_mac(cx);
        changed.then(|| {
            icon_button(id, Icon::Reset, theme)
                .size(px(20.))
                .tooltip(crate::ui::command_tooltip(command, mac))
                .on_click(cx.listener(move |this, _, _, cx| this.reset_grade_fields(fields, cx)))
                .into_any_element()
        })
    }

    fn render_color_tab(&mut self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        let mac = self.is_mac(cx);
        let Some(clip) = self
            .grade_target()
            .and_then(|id| self.sequence().clip(id))
            .cloned()
        else {
            return div().flex().flex_col().child(
                div()
                    .m_3()
                    .p_4()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .rounded(px(6.))
                    .child(icon(Icon::Palette, 24., theme.text_dim))
                    .child(
                        div()
                            .text_size(px(TEXT_SMALL))
                            .text_color(theme.text_muted)
                            .text_center()
                            .child(if self.page == Page::Color {
                                "Move the playhead over a video clip to grade it."
                            } else {
                                "Select a video clip on the timeline to grade it."
                            }),
                    ),
            );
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

        // Where the picture comes from and goes: the input profile into Rec.709.
        let chip = |text: String, strong: bool| {
            div()
                .min_w_0()
                .h(px(22.))
                .px_2()
                .flex()
                .items_center()
                .rounded(px(3.))
                .bg(theme.sunken)
                .border_1()
                .border_color(theme.border_soft)
                .text_size(px(TEXT_SMALL))
                .text_color(if strong { theme.text } else { theme.text_muted })
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(text)
        };
        let pipeline = section("Color space", theme).child(
            div()
                .id("color-pipeline")
                .flex()
                .items_center()
                .gap_1p5()
                .child(chip(input, true))
                .child(
                    div()
                        .text_color(theme.text_dim)
                        .text_size(px(TEXT_SMALL))
                        .child("\u{2192}"),
                )
                .child(chip("Rec.709 SDR".to_string(), false))
                .tooltip(tooltip(
                    "The clip's input profile, graded in scene-linear light, delivered as \
                     Rec.709 SDR",
                    None,
                )),
        );

        let balance_reset = self.section_reset(
            "reset-balance",
            &GradeField::BALANCE,
            command_for::<commands::ResetBalance>(),
            &g,
            theme,
            cx,
        );
        let mut balance = section_with("Balance", balance_reset, theme);
        for field in GradeField::BALANCE {
            balance = balance.child(self.grade_slider(field, &g, theme, window, cx));
        }

        let lut_row = div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(28.))
            .text_size(px(TEXT_SMALL))
            .child(
                div()
                    .w(px(LABEL_W))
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
                    .text_color(if lut_name.is_some() {
                        theme.text
                    } else {
                        theme.text_dim
                    })
                    .child(lut_name.clone().unwrap_or_else(|| "None".into())),
            )
            .child(
                button("lut-choose", "Choose\u{2026}", theme)
                    .tooltip(action_tooltip::<commands::ChooseLut>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.choose_lut(w, cx))),
            )
            .when(lut_name.is_some(), |d| {
                d.child(
                    icon_button("lut-clear", Icon::Close, theme)
                        .tooltip(tooltip("Remove the LUT", None))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_lut(cx))),
                )
            });
        let look_reset = self.section_reset(
            "reset-look",
            &GradeField::LOOK,
            command_for::<commands::ResetLook>(),
            &g,
            theme,
            cx,
        );
        let mut look = section_with("Look", look_reset, theme).child(lut_row);
        if lut_name.is_some() {
            look = look
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(px(28.))
                        .text_size(px(TEXT_SMALL))
                        .child(
                            div()
                                .w(px(LABEL_W))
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
                .child(self.grade_slider(GradeField::LutStrength, &g, theme, window, cx));
        }
        for field in GradeField::LOOK {
            look = look.child(self.grade_slider(field, &g, theme, window, cx));
        }

        let compare_keys = command_for::<commands::ToggleGradeBypass>()
            .and_then(|c| commands::shortcut(c, mac))
            .unwrap_or_default();
        let hint = |text: &'static str, keys: Option<String>| {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(text)
                .children(keys.map(|k| keycap(k, theme)))
        };
        div()
            .flex()
            .flex_col()
            .child(pipeline)
            .child(balance)
            .child(look)
            .child(
                div()
                    .px_3()
                    .py_2p5()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .child(hint(
                        "Compare with the ungraded picture",
                        Some(compare_keys),
                    ))
                    .child(hint("Double-click a slider to reset it", None)),
            )
    }
}

fn note(text: &str, theme: &Theme) -> Div {
    div()
        .px_3()
        .py_2()
        .text_size(px(TEXT_SMALL))
        .text_color(theme.text_dim)
        .child(text.to_string())
}
