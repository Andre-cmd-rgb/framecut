//! The viewer: header, the video area (covered by the native video surface), the source trim
//! bar and transport controls.

use std::rc::Rc;

use fc_core::{Rounding, Time};
use gpui::{
    Context, IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels, Styled, Window,
    canvas, div, prelude::*, px, rgb,
};

use crate::commands;
use crate::theme::{Theme, mono_font};
use crate::timecode::{rate_label, timecode};
use crate::ui::{action_tooltip, button, header_title, panel_header, toggle};
use crate::workspace::{Page, ViewerMode, Workspace};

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
        let rate = self.source_frame_rate();
        let frames = rate.frame_at(duration, Rounding::Up).max(1);
        let fraction = (f32::from(x - bounds.origin.x) / width).clamp(0.0, 1.0) as f64;
        let index = ((fraction * frames as f64).floor() as i64).min(frames - 1);
        self.seek_source(rate.time_of_frame(index), cx);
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
            .h(px(30.))
            .flex_none()
            .px_3()
            .py(px(7.))
            .bg(theme.panel)
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("source-scrub-bar")
                    .size_full()
                    .relative()
                    .bg(theme.sunken)
                    .rounded(px(2.))
                    .cursor_pointer()
                    .child(
                        canvas(move |b, _, _| cell.set(b), |_, _, _, _| {})
                            .absolute()
                            .size_full(),
                    )
                    .children(band)
                    .child(
                        div()
                            .absolute()
                            .top(px(-3.))
                            .bottom(px(-3.))
                            .left(gpui::relative(pos))
                            .w(px(2.))
                            .bg(theme.text),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &MouseDownEvent, _, cx| {
                            this.scrubbing_source = true;
                            this.source_scrub_to(e.position.x, cx);
                        }),
                    ),
            )
    }

    pub fn render_viewer(
        &mut self,
        theme: &Theme,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let mode = self.effective_viewer();
        let rate = self.viewer_rate();
        let (time, play_rate) = self.viewer_time();
        let duration = self.viewer_duration();
        // The timeline panel's header names the sequence; the viewer names only the clip.
        let (title, subtitle) = match mode {
            ViewerMode::Source => (
                "Source",
                self.selected_item()
                    .map_or_else(|| "No clip selected".to_string(), |m| m.name.clone()),
            ),
            ViewerMode::Timeline => ("Timeline", String::new()),
        };
        let state = if play_rate.is_zero() {
            "Paused".to_string()
        } else {
            let r = play_rate.to_f64();
            format!("Playing {r}×")
        };
        let surface = self.surface.clone();
        let playing = !play_rate.is_zero();

        let mut header = panel_header(theme)
            .child(header_title(title))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(theme.text_muted)
                    .child(subtitle),
            )
            .child(div().flex_1());
        if self.page == Page::Edit {
            header =
                header
                    .child(
                        toggle("viewer-source", "Source", mode == ViewerMode::Source, theme)
                            .tooltip(action_tooltip::<commands::ToggleViewerSource>(mac))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_viewer_mode(ViewerMode::Source, cx)
                            })),
                    )
                    .child(
                        toggle(
                            "viewer-timeline",
                            "Timeline",
                            mode == ViewerMode::Timeline,
                            theme,
                        )
                        .tooltip(action_tooltip::<commands::ToggleViewerSource>(mac))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_viewer_mode(ViewerMode::Timeline, cx)
                        })),
                    );
        }
        header = header.child(
            div()
                .id("viewer-quality")
                .text_size(px(12.))
                .text_color(theme.text_dim)
                .cursor_pointer()
                .child(self.quality_label())
                .tooltip(action_tooltip::<commands::TogglePreviewQuality>(mac))
                .on_click(cx.listener(|this, _, w, cx| this.toggle_preview_quality(w, cx))),
        );

        // The viewer stays dark in both themes, like a monitor.
        let video = div()
            .flex_1()
            .min_h_0()
            .relative()
            .bg(theme.viewer_bg)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1()
            .child(
                canvas(
                    move |bounds, window, _| surface.update_bounds(bounds, window),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .font(mono_font())
                    .text_size(px(30.))
                    .text_color(rgb(0x9aa0aa))
                    .child(timecode(time, rate)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(0x6e737d))
                    .child(format!(
                        "{} · {} · {state}",
                        rate_label(rate),
                        self.quality_label()
                    )),
            );

        let marks_buttons = mode == ViewerMode::Source;
        let transport = div()
            .h(px(40.))
            .flex_none()
            .flex()
            .items_center()
            .px_3()
            .gap_2()
            .bg(theme.panel)
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .w(px(104.))
                    .flex_none()
                    .font(mono_font())
                    .text_size(px(12.))
                    .text_color(theme.accent)
                    .child(timecode(time, rate)),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .when(marks_buttons, |d| {
                        d.child(
                            button("mark-in", "In", theme)
                                .tooltip(action_tooltip::<commands::MarkIn>(mac))
                                .on_click(cx.listener(|this, _, w, cx| this.mark_in(w, cx))),
                        )
                    })
                    .child(
                        button("go-start", "", theme)
                            .gap(px(1.))
                            .child(bar(theme))
                            .child(div().text_size(px(10.)).child("◀"))
                            .tooltip(action_tooltip::<commands::GoToStart>(mac))
                            .on_click(cx.listener(|this, _, w, cx| this.go_to_start(w, cx))),
                    )
                    .child(
                        button("step-back", "◀", theme)
                            .text_size(px(10.))
                            .tooltip(action_tooltip::<commands::StepBack>(mac))
                            .on_click(cx.listener(|this, _, w, cx| this.step_back(w, cx))),
                    )
                    .child(
                        button("play", if playing { "" } else { "▶" }, theme)
                            .gap(px(3.))
                            .when(playing, |d| {
                                d.child(bar(theme).w(px(3.))).child(bar(theme).w(px(3.)))
                            })
                            .w(px(34.))
                            .text_color(theme.text)
                            .tooltip(action_tooltip::<commands::PlayPause>(mac))
                            .on_click(cx.listener(|this, _, w, cx| this.play_pause(w, cx))),
                    )
                    .child(
                        button("step-forward", "▶", theme)
                            .text_size(px(10.))
                            .tooltip(action_tooltip::<commands::StepForward>(mac))
                            .on_click(cx.listener(|this, _, w, cx| this.step_forward(w, cx))),
                    )
                    .child(
                        button("go-end", "", theme)
                            .gap(px(1.))
                            .child(div().text_size(px(10.)).child("▶"))
                            .child(bar(theme))
                            .tooltip(action_tooltip::<commands::GoToEnd>(mac))
                            .on_click(cx.listener(|this, _, w, cx| this.go_to_end(w, cx))),
                    )
                    .when(marks_buttons, |d| {
                        d.child(
                            button("mark-out", "Out", theme)
                                .tooltip(action_tooltip::<commands::MarkOut>(mac))
                                .on_click(cx.listener(|this, _, w, cx| this.mark_out(w, cx))),
                        )
                        .child(div().w(px(8.)))
                        .child(
                            button("append", "Append", theme)
                                .text_color(theme.accent)
                                .tooltip(action_tooltip::<commands::AppendToTimeline>(mac))
                                .on_click(
                                    cx.listener(|this, _, w, cx| this.append_to_timeline(w, cx)),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .w(px(104.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .font(mono_font())
                    .text_size(px(12.))
                    .text_color(theme.text_muted)
                    .child(timecode(duration, rate)),
            );

        let scrub = (mode == ViewerMode::Source).then(|| self.render_source_scrub(theme, cx));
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

/// A small vertical bar for transport icons. Drawn as a box so no font swaps in a color emoji.
fn bar(theme: &Theme) -> gpui::Div {
    div().w(px(2.)).h(px(10.)).bg(theme.text_muted)
}
