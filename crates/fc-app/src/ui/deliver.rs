//! Deliver page: export presets and the power choice. The export engine is a separate crate;
//! until it is connected, the queue button explains that instead of pretending to export.

use fc_power::ProfileKind;
use gpui::{Context, FontWeight, IntoElement, ParentElement, Styled, div, prelude::*, px};

use crate::theme::Theme;
use crate::timecode::{out_timecode, rate_label, timecode};
use crate::ui::{header_title, panel_header, tooltip};
use crate::workspace::Workspace;

struct Preset {
    name: &'static str,
    detail: &'static str,
    resolution: &'static str,
    video: &'static str,
}

const PRESETS: [Preset; 2] = [
    Preset {
        name: "4K master",
        detail: "HEVC · 10-bit",
        resolution: "3840 × 2160",
        video: "HEVC Main 10",
    },
    Preset {
        name: "1080p share",
        detail: "H.264 · 8-bit",
        resolution: "1920 × 1080",
        video: "H.264 High",
    },
];

impl Workspace {
    pub fn render_deliver_panel(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let rate = self.rate();
        let preset = &PRESETS[self.export_preset.min(PRESETS.len() - 1)];
        let on_battery = self.power.kind == ProfileKind::Battery;
        let range = match (self.timeline_marks.mark_in, self.timeline_marks.mark_out) {
            (None, None) => format!(
                "Entire timeline · {}",
                timecode(self.sequence().duration(), rate)
            ),
            (i, o) => format!(
                "In {} – Out {}",
                timecode(i.unwrap_or_default(), rate),
                out_timecode(o.unwrap_or(self.sequence().duration()), rate)
            ),
        };
        let field = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.text_dim)
                        .child(label),
                )
                .child(div().child(value))
        };
        let presets = div()
            .flex()
            .gap_2()
            .children(PRESETS.iter().enumerate().map(|(i, p)| {
                let active = i == self.export_preset;
                let hover = theme.hover;
                div()
                    .id(("preset", i))
                    .flex_1()
                    .p_2()
                    .rounded(px(3.))
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .when(active, |d| d.bg(theme.accent_soft))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active { theme.accent } else { theme.text })
                            .child(p.name),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_dim)
                            .child(p.detail),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.export_preset = i;
                        cx.notify();
                    }))
            }));
        let checkbox = div()
            .id("wait-for-power")
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .child(
                div()
                    .size(px(14.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(2.))
                    .border_1()
                    .border_color(if self.wait_for_power {
                        theme.accent
                    } else {
                        theme.border
                    })
                    .when(self.wait_for_power, |d| {
                        d.bg(theme.accent)
                            .text_color(theme.on_accent)
                            .text_size(px(10.))
                            .child("✓")
                    }),
            )
            .child("Wait until plugged in")
            .on_click(cx.listener(|this, _, _, cx| {
                this.wait_for_power = !this.wait_for_power;
                cx.notify();
            }));
        let queue_label = if on_battery && self.wait_for_power {
            "Queue export"
        } else {
            "Export now"
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(panel_header(theme).child(header_title("Export video")))
            .child(
                div()
                    .id("deliver-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .p_3()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(div().font_weight(FontWeight::SEMIBOLD).child("Preset"))
                            .child(presets)
                            .child(field("File name", format!("{} — {}", self.file.name(), self.sequence().name())))
                            .child(field("Range", range)),
                    )
                    .child(
                        div()
                            .p_3()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child("Power"))
                            .child(checkbox)
                            .child(
                                div()
                                    .id("queue-export")
                                    .h(px(32.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(3.))
                                    .bg(theme.accent.opacity(0.45))
                                    .text_color(theme.on_accent)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(queue_label)
                                    .tooltip(tooltip("The export engine is not connected yet", None)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme.text_dim)
                                    .child(if on_battery {
                                        "On battery: exports wait for power unless you choose otherwise."
                                    } else {
                                        "Plugged in: exports run now with the hardware encoder."
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .p_3()
                            .grid()
                            .grid_cols(2)
                            .gap_3()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(field("Resolution", preset.resolution.to_string()))
                            .child(field("Frame rate", rate_label(rate)))
                            .child(field("Video", preset.video.to_string()))
                            .child(field("Color", "Rec.709 SDR".to_string()))
                            .child(field("Container", "MP4".to_string()))
                            .child(field("Audio", "AAC · 48 kHz".to_string()))
                            .child(field("Source", "Original media".to_string())),
                    )
            )
    }
}
