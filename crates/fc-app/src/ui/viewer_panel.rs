//! The viewer: header, the video area (covered by the native video surface), the source trim
//! bar and transport controls.

use std::rc::Rc;

use fc_core::{FrameRate, Time, TimeBase};
use gpui::{
    Context, IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels, Role, Styled,
    Toggled, canvas, div, prelude::*, px,
};

use crate::commands;
use crate::icons::Icon;
use crate::media::MediaItem;
use crate::theme::{Theme, mono_font};
use crate::timecode::{picture_timecode, rate_label, timecode};
use crate::transport::{rate_chip, sound_off};
use crate::ui::focus::Control;
use crate::ui::timecode_entry::TimecodeBox;
use crate::ui::{
    TEXT, TEXT_SMALL, TEXT_XS, accent_button, action_tooltip, header_note, header_title, icon,
    icon_button, labeled_button, panel_header, segment, segmented, separator, tooltip,
};
use crate::workspace::{Page, ViewerMode, Workspace};

/// Below this width the transport leaves Go to start and Go to end to Home and End.
const COMPACT_VIEWER: f32 = 480.0;
/// Below this one Append is only its icon while a clip shows, whose bar has two buttons more.
const APPEND_ICON: f32 = 440.0;
/// Below this one its parts move together.
const TIGHT_VIEWER: f32 = 380.0;
/// What the position needs, `00:00:00:00`.
const POSITION_W: f32 = 86.0;
/// Room for the rate chip and the sound-off mark (`−4× 🔇`).
const RATE_SLOT: f32 = 40.0;

/// The line where the picture would be: how fast its pictures come and where they are `shown`
/// from. Music has neither.
fn viewer_detail(rate: FrameRate, shown: Option<&str>, only_sound: bool, playing: &str) -> String {
    let rate = rate_label(rate);
    let parts = match (only_sound, shown) {
        (true, _) => vec!["Sound only", playing],
        (false, Some(shown)) => vec![rate.as_str(), shown, playing],
        (false, None) => vec![rate.as_str(), playing],
    };
    parts.join(" \u{00b7} ")
}

impl Workspace {
    pub fn source_scrub_to(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let bounds = self.scrub_bounds.get();
        let width = f32::from(bounds.size.width);
        let Some(duration) = self.selected_item().and_then(|m| m.duration) else {
            return;
        };
        if width <= 0.0 {
            return;
        }
        let fraction = f64::from(f32::from(x - bounds.origin.x) / width).clamp(0.0, 1.0);
        // The pointer is only so exact; the seek lands on a picture's own time.
        let micros = (duration.as_secs_f64() * fraction * 1e6) as i64;
        let at = Time::from_ticks(micros, TimeBase::new(1, 1_000_000));
        self.seek_source(at, cx);
    }

    fn render_source_scrub(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let duration = self
            .selected_item()
            .and_then(|m| m.duration)
            .unwrap_or_default();
        let marks = self
            .selected_media
            .and_then(|id| self.marks.get(&id))
            .copied()
            .unwrap_or_default();
        let fraction = |t: Time| -> f32 {
            if duration <= Time::ZERO {
                0.0
            } else {
                (t.seconds() / duration.seconds()).to_f64().clamp(0.0, 1.0) as f32
            }
        };
        let band = match (marks.mark_in, marks.mark_out) {
            (None, None) => None,
            (i, o) => {
                let a = i.map_or(0.0, fraction);
                let b = o.map_or(1.0, fraction);
                (b > a).then(|| {
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(gpui::relative(a))
                        .w(gpui::relative(b - a))
                        .bg(theme.accent_soft)
                        .border_x_2()
                        .border_color(theme.accent)
                })
            }
        };
        let pos = fraction(self.source_time);
        let cell = Rc::clone(&self.scrub_bounds);
        div()
            .id("source-scrub")
            .h(px(28.))
            .flex_none()
            .px_3()
            .py(px(8.))
            .bg(theme.panel)
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("source-scrub-bar")
                    .size_full()
                    .relative()
                    .bg(theme.sunken)
                    .border_1()
                    .border_color(theme.border_soft)
                    .rounded(px(2.))
                    .cursor_pointer()
                    // The mouse's way through the clip; the keyboard has the step keys.
                    .role(Role::Slider)
                    .aria_label("Position in the clip")
                    .aria_value(picture_timecode(self.source_time, self.viewer_rate()))
                    .child(
                        canvas(move |b, _, _| cell.set(b), |_, _, _, _| {})
                            .absolute()
                            .size_full(),
                    )
                    .children(band)
                    .child(
                        div()
                            .absolute()
                            .top(px(-4.))
                            .bottom(px(-4.))
                            .left(gpui::relative(pos))
                            .ml(px(-1.))
                            .w(px(2.))
                            .rounded(px(1.))
                            .bg(theme.text),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &MouseDownEvent, _, cx| {
                            this.start_source_scrub(e.position.x, cx);
                        }),
                    ),
            )
    }

    /// `width`: the viewer's width on screen. A narrow viewer leaves Go to start and Go to end
    /// to their keys, so the transport keeps its timecodes.
    pub fn render_viewer(
        &mut self,
        theme: &Theme,
        width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let compact = width < COMPACT_VIEWER;
        let tight = width < TIGHT_VIEWER;
        let mac = self.is_mac(cx);
        let mode = self.effective_viewer();
        let rate = self.viewer_rate();
        let (time, play_rate) = self.viewer_time();
        let duration = self.viewer_duration();
        let surface = self.surface.clone();
        let viewer_cell = Rc::clone(&self.viewer_bounds);
        let playing = !play_rate.is_zero();
        // A trim takes over the bars: what is trimmed, by how much, and the new lengths.
        let trim = self.trim_readout().cloned();
        let trimming = self.trim_held();
        let clip_name = self.selected_item().map(|m| m.name.clone());

        // The top bar names the project and sequence; the viewer names only what is special
        // about its picture: the clip in Source mode, the graded clip on the Color page.
        let mut header = panel_header(theme);
        header = match self.page {
            Page::Edit => header
                .child(
                    segmented(theme)
                        .child(
                            segment("viewer-source", "Source", mode == ViewerMode::Source, theme)
                                .tooltip(action_tooltip::<commands::ToggleViewerSource>(mac))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_viewer_mode(ViewerMode::Source, cx)
                                })),
                        )
                        .child(
                            segment(
                                "viewer-timeline",
                                "Timeline",
                                mode == ViewerMode::Timeline,
                                theme,
                            )
                            .tooltip(action_tooltip::<commands::ToggleViewerSource>(mac))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_viewer_mode(ViewerMode::Timeline, cx)
                            })),
                        ),
                )
                .when(mode == ViewerMode::Source, |d| {
                    d.child(header_note(
                        clip_name
                            .clone()
                            .unwrap_or_else(|| "No clip selected".into()),
                        theme,
                    ))
                }),
            Page::Media => header.child(header_title("Source")).child(header_note(
                clip_name
                    .clone()
                    .unwrap_or_else(|| "No clip selected".into()),
                theme,
            )),
            Page::Color => {
                let target = self
                    .grade_target()
                    .and_then(|id| self.sequence().clip(id))
                    .map(|c| self.clip_name(c));
                header
                    .child(header_title("Timeline"))
                    .when_some(target.filter(|_| trim.is_none()), |d, name| {
                        d.child(header_note(name, theme))
                    })
            }
            Page::Deliver => header.child(header_title("Timeline")),
        };
        header = header
            .when_some(trim.as_ref(), |d, t| {
                d.child(header_note(t.title.clone(), theme).text_color(theme.text))
            })
            .child(div().flex_1());
        // On the other pages only while it is on (`Shift+D` works there too, and it stays on
        // from page to page): the film must not look as if its grades were gone.
        if self.page == Page::Color || (self.grade.bypass && mode == ViewerMode::Timeline) {
            let compare = if self.grade.bypass {
                accent_button("grade-compare", Icon::Compare, "Ungraded", true, theme)
            } else {
                labeled_button("grade-compare", Icon::Compare, "Before / after", theme)
            };
            header = header.child(
                compare
                    .runs::<commands::ToggleGradeBypass>(mac)
                    .aria_toggled(Toggled::from(self.grade.bypass))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_grade_bypass(w, cx))),
            );
        }
        // Playback stepped the preview down to keep every frame on time: a quiet dot, and the
        // size in the tooltip. Nothing while paused.
        let reduced = self.reduced_preview();
        let shown = self.quality_label();
        let quality = match shown {
            Some(label) => labeled_button("viewer-quality", Icon::Monitor, label, theme)
                .role(Role::Button)
                .aria_label(label),
            // The choice stays where it is while a title or a gap goes by.
            None => {
                icon_button("viewer-quality", Icon::Monitor, theme).aria_label("Preview quality")
            }
        };
        let quality =
            quality.on_click(cx.listener(|this, _, w, cx| this.toggle_preview_quality(w, cx)));
        header = match reduced {
            Some((w, h)) => {
                // The dot is all a sighted user gets; a screen reader gets the sentence.
                let note = format!(
                    "Preview stepped down to {w}\u{d7}{h} to keep every frame on time. \
                     It returns to full size when playback is steady."
                );
                header
                    .child(
                        div()
                            .size(px(6.))
                            .flex_none()
                            .rounded_full()
                            .bg(theme.accent_text),
                    )
                    .child(
                        quality
                            .aria_description(note.clone())
                            .tooltip(tooltip(note, None)),
                    )
            }
            None => {
                header.child(quality.tooltip(action_tooltip::<commands::TogglePreviewQuality>(mac)))
            }
        };

        // Without a picture the viewer says where it is. Not beside one: in a low viewer the
        // words are wider than the native surface over them. The viewer stays dark in both
        // themes, like a monitor.
        let offline = self
            .selected_item()
            .and_then(|m| m.state.explanation(&m.name));
        let start = self.is_blank().then(|| self.render_start_panel(theme, cx));
        let (headline, detail) = match mode {
            ViewerMode::Source if offline.is_some() => (None, offline.unwrap_or_default()),
            ViewerMode::Source if clip_name.is_none() => (
                None,
                if self.media.is_empty() {
                    "Import clips to view them here"
                } else {
                    "Select a clip to view it"
                }
                .to_string(),
            ),
            ViewerMode::Timeline if self.sequence().duration() <= Time::ZERO => (
                None,
                "The timeline is empty. Drag a clip onto it, or select one and press E."
                    .to_string(),
            ),
            _ => (
                Some(picture_timecode(time, rate)),
                viewer_detail(
                    rate,
                    shown,
                    mode == ViewerMode::Source
                        && self.selected_item().is_some_and(MediaItem::is_audio_only),
                    self.playing_label(playing),
                ),
            ),
        };
        // The clip shown can be dragged onto the timeline, as its row in the browser can.
        let held = self.selected_media;
        let held = held.filter(|_| mode == ViewerMode::Source && self.page == Page::Edit);
        let video = div()
            .flex_1()
            .min_h_0()
            .relative()
            .bg(theme.viewer_bg)
            .when_some(held, |d, clip| {
                let press = cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.hold_media(vec![clip], None, e, cx);
                });
                d.cursor_grab().on_mouse_down(MouseButton::Left, press)
            })
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1p5()
            .child(
                canvas(
                    move |bounds, window, _| {
                        viewer_cell.set(surface.update_bounds(bounds, window));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .map(|d| match start {
                Some(start) => d.child(start),
                None if self.surface.is_visible() => d,
                None => d
                    .when_some(headline, |d, tc| {
                        d.child(
                            div()
                                .font(mono_font())
                                .text_size(px(26.))
                                .text_color(theme.viewer_text)
                                .child(tc),
                        )
                    })
                    .child(
                        div()
                            .px_4()
                            .text_center()
                            .text_size(px(TEXT_SMALL))
                            .text_color(theme.viewer_text_dim)
                            .child(detail),
                    ),
            });

        let source = mode == ViewerMode::Source;
        let transport_button = |id: &'static str, glyph: Icon| icon_button(id, glyph, theme);
        let active = theme.active;
        let transport = div()
            .h(px(40.))
            .flex_none()
            .flex()
            .items_center()
            .map(|d| {
                if tight {
                    d.px_2().gap_1()
                } else {
                    d.px_3().gap_2()
                }
            })
            .bg(theme.panel)
            .border_t_1()
            .border_color(theme.border)
            // The two sides share what the buttons leave, so the buttons stay centered while
            // the position has room.
            .child(
                div()
                    .flex_1()
                    .min_w(px(POSITION_W))
                    .overflow_hidden()
                    .flex()
                    .child(match &trim {
                        Some(t) => div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font(mono_font())
                            .text_size(px(TEXT))
                            .text_color(theme.accent_text)
                            .child(t.delta.clone())
                            .into_any_element(),
                        None => self
                            .render_timecode(TimecodeBox::Viewer, TEXT, theme, cx)
                            .into_any_element(),
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(2.))
                    .when(trimming, |d| d.opacity(0.6))
                    .when(source, |d| {
                        d.child(
                            transport_button("mark-in", Icon::MarkIn)
                                .runs::<commands::MarkIn>(mac)
                                .on_click(cx.listener(|this, _, w, cx| this.mark_in(w, cx))),
                        )
                        .child(separator(theme))
                    })
                    .when(!compact, |d| {
                        d.child(
                            transport_button("go-start", Icon::GoStart)
                                .runs::<commands::GoToStart>(mac)
                                .on_click(cx.listener(|this, _, w, cx| this.go_to_start(w, cx))),
                        )
                    })
                    .child(
                        transport_button("step-back", Icon::StepBack)
                            .runs::<commands::StepBack>(mac)
                            .on_click(cx.listener(|this, _, w, cx| this.step_back(w, cx))),
                    )
                    .child(
                        div()
                            .id("play")
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .w(px(36.))
                            .h(px(28.))
                            .mx_1()
                            .rounded(px(4.))
                            .bg(theme.hover)
                            .cursor_pointer()
                            .control(Role::Button, "Play / pause", theme.accent_text)
                            .hover(move |s| s.bg(active))
                            .child(icon(
                                if playing { Icon::Pause } else { Icon::Play },
                                16.,
                                theme.text,
                            ))
                            .runs::<commands::PlayPause>(mac)
                            .on_click(cx.listener(|this, _, w, cx| this.play_pause(w, cx))),
                    )
                    .child(
                        transport_button("step-forward", Icon::StepForward)
                            .runs::<commands::StepForward>(mac)
                            .on_click(cx.listener(|this, _, w, cx| this.step_forward(w, cx))),
                    )
                    .when(!compact, |d| {
                        d.child(
                            transport_button("go-end", Icon::GoEnd)
                                .runs::<commands::GoToEnd>(mac)
                                .on_click(cx.listener(|this, _, w, cx| this.go_to_end(w, cx))),
                        )
                    })
                    .when(source, |d| {
                        d.child(separator(theme)).child(
                            transport_button("mark-out", Icon::MarkOut)
                                .runs::<commands::MarkOut>(mac)
                                .on_click(cx.listener(|this, _, w, cx| this.mark_out(w, cx))),
                        )
                    }),
            )
            // The rate the transport reports, in a fixed slot so the buttons never shift.
            .child(
                div()
                    .id("rate-chip")
                    .when(!tight, |d| d.w(px(RATE_SLOT)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .font(mono_font())
                    .text_size(px(TEXT_XS))
                    .text_color(theme.accent_text)
                    .children(rate_chip(play_rate))
                    .when(!play_rate.is_zero() && sound_off(play_rate), |d| {
                        // The mark is an icon: its meaning in words for a screen reader.
                        d.child(icon(Icon::SpeakerOff, 12., theme.text_dim))
                            .role(Role::Status)
                            .aria_label(format!(
                                "{} Sound is off above 2\u{d7} and in reverse.",
                                rate_chip(play_rate).unwrap_or_default()
                            ))
                            .tooltip(tooltip("Sound is off above 2\u{d7} and in reverse.", None))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .flex()
                    .items_center()
                    .justify_end()
                    .map(|d| {
                        if source {
                            let append = if width < APPEND_ICON {
                                icon_button("append", Icon::Append, theme)
                            } else {
                                accent_button("append", Icon::Append, "Append", false, theme)
                            };
                            d.child(append.runs::<commands::AppendToTimeline>(mac).on_click(
                                cx.listener(|this, _, w, cx| this.append_to_timeline(w, cx)),
                            ))
                        } else {
                            d.child(
                                div()
                                    .font(mono_font())
                                    .text_size(px(TEXT_SMALL))
                                    .text_color(theme.text_dim)
                                    .child(match trim {
                                        Some(t) => t.lengths,
                                        None => timecode(duration, rate).into(),
                                    }),
                            )
                        }
                    }),
            );

        let scrub = source.then(|| self.render_source_scrub(theme, cx));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(header)
            .child(video)
            .children(scrub)
            .child(transport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_viewer_says_only_what_it_shows() {
        let detail = |shown, only_sound| {
            viewer_detail(FrameRate::FPS_24, shown, only_sound, "Paused").replace('\u{b7}', "/")
        };
        assert_eq!(
            detail(Some("Camera proxy"), false),
            "24 fps / Camera proxy / Paused"
        );
        assert_eq!(detail(None, true), "Sound only / Paused");
        assert_eq!(detail(None, false), "24 fps / Paused", "a title or a gap");
    }
}
