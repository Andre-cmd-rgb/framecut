//! Deliver page: what to export (preset, range), where to, what stops it, and the buttons.
//! The queue below the settings is drawn in `ui/export_queue.rs`; what everything means is
//! in `delivery.rs`.

use fc_export::{Preset, export_threads};
use gpui::{
    AnyElement, Context, Div, FontWeight, IntoElement, KeyBinding, MouseButton, ParentElement,
    Role, SharedString, Stateful, Styled, Toggled, Window, actions, div, prelude::*, px,
};

use crate::commands;
use crate::delivery::{cannot_write, chroma_label, preset_summary};
use crate::export_checks::{Checked, Problem, Taken};
use crate::export_queue::size_label;
use crate::icons::Icon;
use crate::theme::{Theme, mono_font};
use crate::timecode::{out_timecode, rate_label, timecode};
use crate::ui::focus::{self, Control, Scrolls, show_focused_next};
use crate::ui::{
    TEXT, TEXT_SMALL, TEXT_XS, accent_text_button, action_tooltip, button, checkbox, header_note,
    header_title, icon, panel_header, primary_button, segment, segmented, tooltip,
};
use crate::workspace::Workspace;

actions!(
    deliver,
    [PresetUp, PresetDown, RowUp, RowDown, RowRun, RowRemove]
);

/// Key contexts of the preset list and the queue, besides that of a control: while one has the
/// keyboard its keys go to it, and every other key still to the editor. Each is one stop for
/// Tab, on its current row: arrows move to another.
pub const PRESETS: &str = "ExportPresets";
pub const QUEUE: &str = "ExportQueue";

pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("up", PresetUp, Some(PRESETS)),
        KeyBinding::new("down", PresetDown, Some(PRESETS)),
        KeyBinding::new("up", RowUp, Some(QUEUE)),
        KeyBinding::new("down", RowDown, Some(QUEUE)),
        KeyBinding::new("enter", RowRun, Some(QUEUE)),
        KeyBinding::new("delete", RowRemove, Some(QUEUE)),
        KeyBinding::new("backspace", RowRemove, Some(QUEUE)),
    ]
}

/// Width of the labels before the folder and the name.
const LABEL_W: f32 = 48.0;

pub fn section_title(text: &'static str, theme: &Theme) -> Div {
    div()
        .text_size(px(TEXT_XS))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_dim)
        .child(text)
}

pub fn section(theme: &Theme) -> Div {
    div()
        .px_3()
        .py(px(10.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .border_b_1()
        .border_color(theme.border_soft)
}

/// One line under the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    text: String,
    /// More about it, under it, and what its tooltip says.
    detail: Option<(String, String)>,
    /// Finding the clips' files again solves it.
    relink: bool,
    /// Stops the export. Without it the line only informs.
    blocks: bool,
    error: bool,
}

impl Line {
    fn error(text: impl Into<String>) -> Line {
        Line {
            text: text.into(),
            detail: None,
            relink: false,
            blocks: true,
            error: true,
        }
    }

    fn wait(text: impl Into<String>) -> Line {
        Line {
            error: false,
            ..Line::error(text)
        }
    }

    fn info(text: impl Into<String>) -> Line {
        Line {
            blocks: false,
            ..Line::wait(text)
        }
    }
}

/// What the page says about the export it describes. `unavailable` is why this machine can't
/// write the preset, for the user and in full, `Some(None)` while that isn't known yet.
fn lines(checked: Option<&Checked>, unavailable: Option<Option<(String, String)>>) -> Vec<Line> {
    let mut lines = Vec::new();
    match unavailable {
        Some(Some(why)) => lines.push(Line {
            detail: Some(why),
            ..Line::error("This computer can't write this preset.")
        }),
        Some(None) => lines.push(Line::wait("Checking encoders\u{2026}")),
        None => {}
    }
    let Some(checked) = checked else {
        return lines;
    };
    lines.extend(checked.problems.iter().map(|p: &Problem| {
        if p.is_temporary() {
            Line::wait(p.text())
        } else {
            Line {
                relink: matches!(
                    p,
                    Problem::Offline(_) | Problem::Replaced(_) | Problem::Unreadable(_)
                ),
                ..Line::error(p.text())
            }
        }
    }));
    if let (Some(output), Some(taken)) = (&checked.output, checked.taken) {
        let file = crate::export_queue::name_of(output);
        lines.push(Line::info(match taken {
            Taken::File if checked.replaces => {
                format!("This export will replace the file \u{201c}{file}\u{201d}.")
            }
            Taken::File => format!(
                "A file with this name exists. This export will be saved as \u{201c}{file}\u{201d}."
            ),
            Taken::Queue => format!(
                "An export in the queue has this name. This one will be saved as \u{201c}{file}\u{201d}."
            ),
        }));
    }
    if !checked.assumed.is_empty() {
        let n = checked.assumed.len();
        lines.push(Line::info(if n == 1 {
            format!("The colors of {} are a guess.", checked.assumed[0])
        } else {
            format!("The colors of {n} clips are a guess.")
        }));
    }
    lines
}

/// `text` cut in the middle to about `width` pixels, so both the drive and the last folder
/// of a path stay readable.
fn fit_middle(text: &str, width: f32, char_w: f32) -> String {
    let chars: Vec<char> = text.chars().collect();
    let room = (width / char_w).max(3.0) as usize;
    if chars.len() <= room {
        return text.to_string();
    }
    // The end says more about a folder than the start.
    let head = (room - 1) / 3;
    let tail = room - 1 - head;
    let head: String = chars[..head].iter().collect();
    let tail: String = chars[chars.len() - tail..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

/// Average width of a character of small text.
const CHAR_W: f32 = 6.4;

/// A button that can't be used now: dimmed, and its tooltip says why.
fn blocked(d: Stateful<Div>, why: Option<&str>, tip: &str, keys: Option<String>) -> Stateful<Div> {
    match why {
        Some(why) => d
            .opacity(0.45)
            .cursor_default()
            .aria_description(why.to_string())
            .tooltip(tooltip(why.to_string(), None)),
        None => d.tooltip(tooltip(tip.to_string(), keys)),
    }
}

impl Workspace {
    pub fn render_deliver_panel(
        &mut self,
        width: f32,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        // Another project (another frame rate) opened while this page was showing.
        self.check_export_presets(cx);
        self.refresh_export_checks(cx);
        let rate = self.rate();
        let chosen = self.deliver.preset();
        let unavailable = match self.deliver.presets.status(chosen, rate) {
            None => Some(None),
            Some(s) if !s.is_available() => Some(Some((cannot_write(s, rate), s.reason()))),
            Some(_) => None,
        };
        let lines = lines(self.deliver.checked.as_ref(), unavailable);
        let pressed = self.deliver.is_checking_press();
        let why = if pressed {
            Some(Line::wait("Checking the timeline\u{2026}"))
        } else {
            lines.iter().find(|l| l.blocks).cloned()
        };
        let (_, marked) = self.export_range();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(
                panel_header(theme)
                    .child(header_title("Export"))
                    .child(header_note(
                        if marked {
                            "In to out"
                        } else {
                            "Entire timeline"
                        },
                        theme,
                    )),
            )
            .child(
                div()
                    .id("deliver-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .scrolls_to_controls(&self.deliver.scroll)
                    .child(
                        section(theme)
                            .child(section_title("PRESET", theme))
                            .child(self.render_presets(theme, window, cx)),
                    )
                    .child(self.render_export_range(theme, cx))
                    .child(
                        section(theme)
                            .child(section_title("DESTINATION", theme))
                            .child(self.render_destination(width, theme, window, cx))
                            .child(self.render_export_lines(&lines, theme, cx)),
                    )
                    .child(self.render_output(theme))
                    .child(self.render_export_queue(theme, window, cx)),
            )
            .child(self.render_export_footer(why.as_ref(), theme, cx))
    }

    fn render_presets(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let rate = self.rate();
        let chosen = self.deliver.preset();
        let focused = self.deliver.preset_focus.is_focused(window);
        let rows = Preset::ALL.iter().enumerate().map(|(i, &preset)| {
            let active = preset == chosen;
            let status = self.deliver.presets.status(preset, rate);
            let available = status.is_none_or(|s| s.is_available());
            let (badge, badge_color, badge_tip) = match status {
                None if self.deliver.presets.is_checking() => {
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
                    None => (
                        "Unavailable".to_string(),
                        theme.error,
                        Some(format!("{}\n{}", cannot_write(s, rate), s.reason())),
                    ),
                },
            };
            let hover = theme.hover;
            let name = match badge.as_str() {
                "" => preset.label().to_string(),
                badge => format!("{}, {badge}", preset.label()),
            };
            div()
                .id(("preset", i))
                .map(|d| {
                    if active {
                        d.control(Role::RadioButton, name, theme.accent_text)
                            .key_context(format!("{} {PRESETS}", focus::CONTEXT).as_str())
                            .track_focus(&self.deliver.preset_focus)
                    } else {
                        d.role(Role::RadioButton).aria_label(name)
                    }
                })
                .aria_toggled(Toggled::from(active))
                .flex()
                .items_center()
                .gap_2p5()
                .px_2p5()
                .py(px(5.))
                .rounded(px(4.))
                .border_1()
                .cursor_pointer()
                .map(|d| {
                    if active {
                        d.border_color(if focused {
                            theme.accent
                        } else {
                            theme.accent.opacity(0.6)
                        })
                        .bg(theme.accent_soft)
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
                .on_click(cx.listener(move |this, _, _, cx| this.set_export_preset(i, cx)))
        });
        div()
            .id("presets")
            .role(Role::RadioGroup)
            .aria_label("Preset")
            .on_action(cx.listener(|this, _: &PresetUp, window, cx| {
                this.step_export_preset(false, cx);
                show_focused_next(window);
            }))
            .on_action(cx.listener(|this, _: &PresetDown, window, cx| {
                this.step_export_preset(true, cx);
                show_focused_next(window);
            }))
            // After the editor took the keyboard for itself on this click, and not again.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.prevent_default();
                    window.focus(&this.deliver.preset_focus, cx);
                    cx.notify();
                }),
            )
            .flex()
            .flex_col()
            .gap_1()
            .children(rows)
    }

    fn render_export_range(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let rate = self.rate();
        let (range, marked) = self.export_range();
        let marks = self.timeline_marks != Default::default();
        let length = range.end - range.start;
        let detail = format!(
            "{} \u{2013} {}",
            timecode(range.start, rate),
            out_timecode(range.end, rate)
        );
        section(theme).child(section_title("RANGE", theme)).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    segmented(theme)
                        .child(
                            segment("range-entire", "Entire timeline", !marked, theme).on_click(
                                cx.listener(|this, _, _, cx| this.set_export_marked(false, cx)),
                            ),
                        )
                        .child(
                            segment("range-marked", "In to out", marked, theme)
                                .when(!marks, |d| {
                                    d.opacity(0.6).cursor_default().tooltip(tooltip(
                                        "Mark a range with I and O on the timeline.",
                                        None,
                                    ))
                                })
                                .when(marks, |d| {
                                    d.on_click(cx.listener(|this, _, _, cx| {
                                        this.set_export_marked(true, cx)
                                    }))
                                }),
                        ),
                )
                .child(
                    div()
                        .id("range-length")
                        .font(mono_font())
                        .text_size(px(TEXT_SMALL))
                        .text_color(theme.text_muted)
                        .child(timecode(length, rate))
                        .when(length > Default::default(), |d| {
                            d.tooltip(tooltip(detail, None))
                        }),
                ),
        )
    }

    fn render_destination(
        &mut self,
        width: f32,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let folder = self.export_folder().display().to_string();
        let field = self.export_name_field(window, cx);
        let bad_name = self.deliver.checked.as_ref().is_some_and(|c| {
            c.problems.iter().any(|p| {
                matches!(
                    p,
                    Problem::NoName | Problem::LongName | Problem::DeviceName(_) | Problem::Source
                )
            })
        });
        field.update(cx, |f, cx| f.set_invalid(bad_name, cx));
        let label = |text: &'static str| {
            div()
                .w(px(LABEL_W))
                .flex_none()
                .text_size(px(TEXT_SMALL))
                .text_color(theme.text_dim)
                .child(text)
        };
        // What the paddings, the label and the button leave.
        let room = width - LABEL_W - 110.0;
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .child(label("Folder"))
                    .child(
                        div()
                            .id("export-folder")
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(TEXT_SMALL))
                            .child(fit_middle(&folder, room, CHAR_W))
                            .tooltip(tooltip(folder, None)),
                    )
                    .child(
                        button("choose-folder", "Choose\u{2026}", theme)
                            .tooltip(action_tooltip::<commands::ChooseExportFolder>(
                                self.is_mac(cx),
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_export_folder(window, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .child(label("Name"))
                    .child(div().flex_1().min_w_0().child(field))
                    .child(
                        div()
                            .pl_1p5()
                            .flex_none()
                            .text_size(px(TEXT_SMALL))
                            .text_color(theme.text_dim)
                            .child(format!(".{}", self.deliver.preset().extension())),
                    ),
            )
    }

    fn render_export_lines(
        &self,
        lines: &[Line],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let there = self.deliver.checked.as_ref().and_then(|c| c.there.clone());
        let replace = self.deliver.replace.is_some();
        div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .text_size(px(TEXT_XS))
            .children(lines.iter().enumerate().map(|(i, l)| {
                let text = div()
                    .flex_1()
                    .min_w_0()
                    .text_color(if l.error { theme.error } else { theme.text_dim })
                    .child(l.text.clone());
                let line = div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(text)
                    .when(l.relink, |d| {
                        d.child(
                            accent_text_button(("export-relink", i), "Relink\u{2026}", theme)
                                .h(px(24.))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.relink_for_export(window, cx)
                                })),
                        )
                    });
                div()
                    .child(line)
                    .when_some(l.detail.clone(), |d, (detail, all)| {
                        d.child(
                            div()
                                .id(("export-line-detail", i))
                                .text_color(theme.text_dim)
                                .child(detail)
                                .tooltip(tooltip(all, None)),
                        )
                    })
            }))
            .when_some(there, |d, there| {
                d.child(
                    // Room for the focus ring, with the box in line with the text above.
                    checkbox("replace-file", "Replace it instead", replace, theme)
                        .mx(px(-4.))
                        .px_1()
                        .h(px(24.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let ticked = this.deliver.replace.is_none();
                            this.deliver.replace = ticked.then(|| there.clone());
                            cx.notify();
                        })),
                )
            })
    }

    fn render_output(&self, theme: &Theme) -> Div {
        let rate = self.rate();
        let chosen = self.deliver.preset();
        let spec = chosen.writer_spec(rate);
        let encoder = self
            .deliver
            .presets
            .status(chosen, rate)
            .and_then(|s| s.encoder())
            .map_or("\u{2014}".to_string(), |e| e.name.clone());
        let audio = spec.audio.as_ref().map_or("None".to_string(), |a| {
            format!("AAC \u{b7} {} kHz", a.format.sample_rate / 1000)
        });
        let size = self
            .deliver
            .checked
            .as_ref()
            .filter(|c| c.size > 0)
            .map_or("\u{2014}".to_string(), |c| {
                format!("About {}", size_label(c.size))
            });
        let field = |label: &'static str, value: String| {
            div()
                .flex()
                .min_w_0()
                .gap_1p5()
                .whitespace_nowrap()
                .text_size(px(TEXT_XS))
                .child(
                    div()
                        .w(px(60.))
                        .flex_none()
                        .text_color(theme.text_dim)
                        .child(label),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(value),
                )
        };
        section(theme).child(section_title("OUTPUT", theme)).child(
            div()
                .grid()
                .grid_cols(2)
                .gap_x_3()
                .gap_y(px(3.))
                .child(field(
                    "Resolution",
                    format!("{} \u{d7} {}", spec.video.width, spec.video.height),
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
                .child(field("Audio", audio))
                .child(field("Color", "Rec.709 SDR".to_string()))
                .child(field("Size", size))
                .child(field("Encoder", encoder)),
        )
    }

    /// The buttons, and what they do now or why they can't.
    fn render_export_footer(
        &self,
        blocker: Option<&Line>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let why = blocker.map(|l| l.text.as_str());
        let battery = self.exports_on_battery();
        let running = self.deliver.queue.active().is_some();
        let mac = self.is_mac(cx);
        let keys = commands::command_for::<commands::ExportPrimary>()
            .and_then(|c| commands::shortcut(c, mac));
        let primary = |glyph: Icon, label: &'static str| {
            primary_button("export-primary", Some(glyph), label, theme)
                .h(px(32.))
                .flex_1()
        };
        let buttons = if battery {
            div()
                .flex()
                .gap_2()
                .child(
                    blocked(
                        primary(Icon::Clock, "Export when plugged in"),
                        why,
                        "Starts by itself when this computer is plugged in",
                        keys,
                    )
                    .when(why.is_none(), |d| {
                        d.on_click(cx.listener(|this, _, window, cx| {
                            this.export_when_plugged_in(window, cx)
                        }))
                    }),
                )
                .child(
                    blocked(
                        button("export-now", "Export now", theme)
                            .h(px(32.))
                            .px_3()
                            .border_1()
                            .border_color(theme.border),
                        why,
                        "Starts now, on battery",
                        None,
                    )
                    .when(why.is_none(), |d| {
                        d.on_click(cx.listener(|this, _, window, cx| this.export_now(window, cx)))
                    }),
                )
        } else {
            let label = if running { "Add to queue" } else { "Export" };
            div().flex().child(
                blocked(primary(Icon::Export, label), why, "Export", keys).when(
                    why.is_none(),
                    |d| {
                        d.on_click(
                            cx.listener(|this, _, window, cx| this.export_primary(window, cx)),
                        )
                    },
                ),
            )
        };
        // In a low window the line that says so is scrolled out of sight.
        let caption: SharedString = if let Some(why) = why {
            why.to_string().into()
        } else if battery {
            let threads = export_threads(&self.power);
            let threads = match threads {
                1 => "1 thread".to_string(),
                n => format!("{n} threads"),
            };
            format!("On battery. Exporting now uses {threads} and takes longer.").into()
        } else if running {
            "Renders from the original media, after the exports before it.".into()
        } else {
            "Renders from the original media, now.".into()
        };
        div()
            .flex_none()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.bar)
            .child(buttons)
            .child(
                div()
                    .id("export-caption")
                    .text_ellipsis()
                    .line_clamp(2)
                    .text_size(px(TEXT_XS))
                    .text_color(if blocker.is_some_and(|l| l.error) {
                        theme.error
                    } else {
                        theme.text_dim
                    })
                    .child(caption),
            )
    }

    /// The status bar's word about exports, on every page: what runs, or how many wait for
    /// power. A click goes to the Deliver page.
    pub fn render_export_status(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use crate::export_queue::{Activity, activity_text};
        let activity = self.deliver.queue.activity();
        let text = activity_text(activity)?;
        let glyph = match activity {
            Activity::WaitingForPower(_) => Icon::Clock,
            _ => Icon::Export,
        };
        let (hover, bright) = (theme.hover, theme.text);
        Some(
            div()
                .id("export-status")
                .control(Role::Button, text.clone(), theme.accent_text)
                .h_full()
                .flex()
                .flex_none()
                .items_center()
                .gap_1p5()
                .px_1p5()
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(move |s| s.bg(hover).text_color(bright))
                .child(icon(glyph, 13., theme.text_muted))
                .child(text)
                .tooltip(action_tooltip::<commands::ShowDeliverPage>(self.is_mac(cx)))
                .on_click(cx.listener(|this, _, window, cx| this.show_deliver_page(window, cx)))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Action;

    #[test]
    fn the_lists_have_their_keys_to_themselves() {
        use crate::ui::focus::LeaveControl;
        use crate::ui::focus::keymap::does;
        let presets = format!("{} {PRESETS}", focus::CONTEXT);
        let presets = ["Workspace", "Editor", &presets];
        assert_eq!(does("up", &presets), Some(PresetUp.name()));
        assert_eq!(does("down", &presets), Some(PresetDown.name()));
        let row = format!("{} {QUEUE}", focus::CONTEXT);
        let row = ["Workspace", "Editor", &row];
        assert_eq!(does("enter", &row), Some(RowRun.name()));
        assert_eq!(does("delete", &row), Some(RowRemove.name()));
        for contexts in [&presets, &row] {
            assert_eq!(does("space", contexts), None);
            assert_eq!(does("escape", contexts), Some(LeaveControl.name()));
        }
        // A button of the row is pressed itself; the rest is about its row, never a clip.
        let button = [row[0], row[1], row[2], focus::CONTEXT];
        assert_eq!(does("enter", &button), None);
        assert_eq!(does("delete", &button), Some(RowRemove.name()));
        assert_eq!(does("up", &button), Some(RowUp.name()));
    }

    fn checked() -> Checked {
        Checked {
            output: Some("out/Trip.mp4".into()),
            taken: None,
            there: None,
            replaces: false,
            problems: Vec::new(),
            assumed: Vec::new(),
            size: 1,
        }
    }

    #[test]
    fn a_clean_check_says_nothing() {
        assert!(lines(Some(&checked()), None).is_empty());
        assert!(lines(None, None).is_empty());
    }

    #[test]
    fn what_stops_the_export_comes_first_and_blocks() {
        let mut c = checked();
        c.problems = vec![Problem::Offline(vec!["a.mov".into()]), Problem::Reading(2)];
        c.assumed = vec!["b.mov".into(), "c.mov".into()];
        let why = ("No card.".to_string(), "x265: no encoder".to_string());
        let all = lines(Some(&c), Some(Some(why.clone())));
        let blocks: Vec<bool> = all.iter().map(|l| l.blocks).collect();
        let errors: Vec<bool> = all.iter().map(|l| l.error).collect();
        assert_eq!(blocks, [true, true, true, false]);
        assert_eq!(errors, [true, true, false, false]);
        assert_eq!(all[0].detail, Some(why));
        // Only missing files are looked for again.
        let relink: Vec<bool> = all.iter().map(|l| l.relink).collect();
        assert_eq!(relink, [false, true, false, false]);
        assert_eq!(all[3].text, "The colors of 2 clips are a guess.");
        // Not known yet: no error, but no export either.
        let all = lines(Some(&checked()), Some(None));
        assert_eq!(all, [Line::wait("Checking encoders\u{2026}")]);
    }

    #[test]
    fn a_taken_name_is_said_with_the_name_it_gets() {
        let mut c = checked();
        c.output = Some("out/Trip (2).mp4".into());
        c.taken = Some(Taken::File);
        let text = |c: &Checked| {
            let all = lines(Some(c), None);
            assert!(all.len() == 1 && !all[0].blocks, "{all:?}");
            all[0].text.clone()
        };
        assert_eq!(
            text(&c),
            "A file with this name exists. This export will be saved as \u{201c}Trip (2).mp4\u{201d}."
        );
        c.taken = Some(Taken::Queue);
        assert!(text(&c).contains("in the queue"));
        c.output = Some("out/Trip.mp4".into());
        c.taken = Some(Taken::File);
        c.replaces = true;
        assert_eq!(
            text(&c),
            "This export will replace the file \u{201c}Trip.mp4\u{201d}."
        );
    }

    #[test]
    fn long_folders_are_cut_in_the_middle() {
        assert_eq!(fit_middle("D:/Films/Trip", 400.0, 6.0), "D:/Films/Trip");
        let cut = fit_middle("D:/Films/2026/08 August/Italy/Exports", 120.0, 6.0);
        assert_eq!(cut.chars().count(), 20);
        assert!(
            cut.starts_with("D:/Fil\u{2026}") && cut.ends_with("Italy/Exports"),
            "{cut}"
        );
        assert_eq!(fit_middle("abcdef", 0.0, 6.0).chars().count(), 3);
    }
}
