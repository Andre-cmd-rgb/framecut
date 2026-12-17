//! Deliver page: export presets (with which of them this machine can encode), the output,
//! the power choice and the export button. Rendering and encoding live in `fc-export`; until
//! the app starts jobs, the button says so instead of pretending to export.

use fc_export::Preset;
use fc_power::ProfileKind;
use gpui::{Context, Div, FontWeight, IntoElement, ParentElement, Styled, div, prelude::*, px};

use crate::delivery::{chroma_label, preset_summary};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::timecode::{out_timecode, rate_label, timecode};
use crate::ui::{
    TEXT, TEXT_SMALL, TEXT_XS, header_note, header_title, icon, panel_header, tooltip,
};
use crate::workspace::Workspace;

fn section_title(text: &'static str, theme: &Theme) -> Div {
    div()
        .text_size(px(TEXT_XS))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_dim)
        .child(text)
}

fn section(theme: &Theme) -> Div {
    div()
        .px_3()
        .py_3()
        .flex()
        .flex_col()
        .gap_2()
        .border_b_1()
        .border_color(theme.border_soft)
}

impl Workspace {
    pub fn render_deliver_panel(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let rate = self.rate();
        // Another project (another frame rate) opened while this page was showing.
        if !self.presets.covers(rate) {
            self.check_export_presets(cx);
        }
        let chosen = self.chosen_preset();
        let on_battery = self.power.kind == ProfileKind::Battery;
        let duration = self.sequence().duration();
        let (range_label, range_detail) =
            match (self.timeline_marks.mark_in, self.timeline_marks.mark_out) {
                (None, None) => ("Entire timeline".to_string(), timecode(duration, rate)),
                (i, o) => (
                    "In to out".to_string(),
                    format!(
                        "{} \u{2013} {}",
                        timecode(i.unwrap_or_default(), rate),
                        out_timecode(o.unwrap_or(duration), rate)
                    ),
                ),
            };

        let presets = div()
            .flex()
            .flex_col()
            .gap_1()
            .children(Preset::ALL.iter().enumerate().map(|(i, &preset)| {
                let active = preset == chosen;
                let status = self.presets.status(preset, rate);
                let available = status.is_none_or(|s| s.is_available());
                let (badge, badge_color, badge_tip) = match status {
                    None if self.presets.is_checking() => {
                        ("Checking\u{2026}".to_string(), theme.text_dim, None)
                    }
                    None => (String::new(), theme.text_dim, None),
                    Some(s) => match s.encoder() {
                        Some(e) => (
                            if e.hardware { "GPU" } else { "CPU" }.to_string(),
                            theme.text_muted,
                            Some(format!(
                                "Encodes with {} ({})",
                                e.name,
                                if e.hardware { "hardware" } else { "software" }
                            )),
                        ),
                        None => ("Unavailable".to_string(), theme.error, Some(s.reason())),
                    },
                };
                let hover = theme.hover;
                div()
                    .id(("preset", i))
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .px_2p5()
                    .py_2()
                    .rounded(px(4.))
                    .border_1()
                    .cursor_pointer()
                    .map(|d| {
                        if active {
                            d.border_color(theme.accent).bg(theme.accent_soft)
                        } else {
                            d.border_color(theme.border_soft)
                                .hover(move |s| s.bg(hover))
                        }
                    })
                    // A radio mark.
                    .child(
                        div()
                            .size(px(14.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .border_1()
                            .border_color(if active { theme.accent } else { theme.text_dim })
                            .when(active, |d| {
                                d.child(div().size(px(6.)).rounded_full().bg(theme.accent))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(TEXT))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if available {
                                        theme.text
                                    } else {
                                        theme.text_dim
                                    })
                                    .child(preset.label()),
                            )
                            .child(
                                div()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_size(px(TEXT_XS))
                                    .text_color(theme.text_dim)
                                    .child(preset_summary(preset, rate)),
                            ),
                    )
                    .when(!badge.is_empty(), |d| {
                        d.child(
                            div()
                                .id(("preset-badge", i))
                                .flex_none()
                                .px_1p5()
                                .rounded(px(3.))
                                .border_1()
                                .border_color(theme.border_soft)
                                .text_size(px(TEXT_XS))
                                .text_color(badge_color)
                                .child(badge)
                                .when_some(badge_tip, |d, tip| d.tooltip(tooltip(tip, None))),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.export_preset = i;
                        cx.notify();
                    }))
            }));

        let field = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .min_w_0()
                .child(
                    div()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.text_dim)
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(TEXT_SMALL))
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(value),
                )
        };
        let spec = chosen.writer_spec(rate);
        let encoder = self
            .presets
            .status(chosen, rate)
            .and_then(|s| s.encoder())
            .map(|e| e.name.clone());
        let file_name = format!(
            "{} \u{2014} {}.{}",
            self.file.name(),
            self.sequence().name(),
            chosen.extension()
        );
        let audio = spec.audio.as_ref().map_or("None".to_string(), |a| {
            format!("AAC \u{00b7} {} kHz", a.format.sample_rate / 1000)
        });

        let checkbox = div()
            .id("wait-for-power")
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(TEXT_SMALL))
            .cursor_pointer()
            .child(
                div()
                    .size(px(14.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.))
                    .border_1()
                    .border_color(if self.wait_for_power {
                        theme.accent
                    } else {
                        theme.text_dim
                    })
                    .when(self.wait_for_power, |d| {
                        d.bg(theme.accent)
                            .child(icon(Icon::Check, 11., theme.on_accent))
                    }),
            )
            .child("Wait until plugged in")
            .on_click(cx.listener(|this, _, _, cx| {
                this.wait_for_power = !this.wait_for_power;
                cx.notify();
            }));
        let queue = on_battery && self.wait_for_power;
        let accent = theme.accent;
        let footer = div()
            .flex_none()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.bar)
            .child(
                div()
                    .id("queue-export")
                    .h(px(32.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .rounded(px(4.))
                    .bg(accent.opacity(0.4))
                    .text_color(theme.on_accent)
                    .text_size(px(TEXT_SMALL))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(icon(
                        if queue { Icon::Clock } else { Icon::Export },
                        14.,
                        theme.on_accent,
                    ))
                    .child(if queue { "Queue export" } else { "Export" })
                    .tooltip(tooltip(
                        "Exporting from the app is not connected yet; framecut-export renders \
                         these presets today",
                        None,
                    )),
            )
            .child(
                div()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .child(match (on_battery, self.wait_for_power) {
                        (true, true) => {
                            "Renders from the original media. On battery: starts when you plug in."
                        }
                        (true, false) => {
                            "Renders from the original media. On battery: runs now, with fewer \
                             threads."
                        }
                        (false, _) => "Renders from the original media, now, at full speed.",
                    }),
            );

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(
                panel_header(theme)
                    .child(header_title("Export"))
                    .child(header_note(range_label, theme)),
            )
            .child(
                div()
                    .id("deliver-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        section(theme)
                            .child(section_title("PRESET", theme))
                            .child(presets),
                    )
                    .child(
                        section(theme)
                            .child(section_title("OUTPUT", theme))
                            .child(field("File name", file_name))
                            .child(
                                div()
                                    .grid()
                                    .grid_cols(2)
                                    .gap_x_3()
                                    .gap_y_2()
                                    .child(field("Length", range_detail))
                                    .child(field(
                                        "Resolution",
                                        format!(
                                            "{} \u{00d7} {}",
                                            spec.video.width, spec.video.height
                                        ),
                                    ))
                                    .child(field("Frame rate", rate_label(rate)))
                                    .child(field(
                                        "Video",
                                        format!(
                                            "{} {}-bit {}",
                                            spec.video.codec,
                                            spec.video.bit_depth,
                                            chroma_label(spec.video.chroma)
                                        ),
                                    ))
                                    .child(field("Color", "Rec.709 SDR".to_string()))
                                    .child(field("Audio", audio))
                                    .child(field("Container", chosen.extension().to_uppercase()))
                                    .child(field(
                                        "Encoder",
                                        encoder.unwrap_or_else(|| "\u{2014}".to_string()),
                                    )),
                            ),
                    )
                    .child(
                        section(theme)
                            .child(section_title("POWER", theme))
                            .child(checkbox),
                    ),
            )
            .child(footer)
    }
}
