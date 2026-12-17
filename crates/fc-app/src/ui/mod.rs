//! Drawing the workspace: top bar, pages, dividers and status bar. Panels live in submodules.

pub mod deliver;
pub mod inspector;
pub mod media_browser;
pub mod palette;
pub mod timeline;
pub mod viewer_panel;

use gpui::{
    Action, AnyElement, AnyView, App, Context, CursorStyle, Div, ElementId, ExternalPaths,
    FontWeight, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Render, SharedString, Stateful, Styled, Window, div, img, prelude::*, px,
};

use crate::commands::{self, command_for};
use crate::settings::Layout;
use crate::theme::Theme;
use crate::workspace::{DividerDrag, DividerKind, Page, Workspace};

pub const TOP_BAR: f32 = 44.0;
pub const STATUS_BAR: f32 = 26.0;
pub const HEADER: f32 = 32.0;

/// A tooltip: a label and, when there is one, the shortcut.
pub struct TooltipView {
    text: SharedString,
    keys: Option<SharedString>,
}

impl Render for TooltipView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>();
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .bg(theme.bar)
            .border_1()
            .border_color(theme.border)
            .rounded(px(4.))
            .shadow_md()
            .text_size(px(12.))
            .text_color(theme.text)
            .child(self.text.clone())
            .when_some(self.keys.clone(), |d, k| {
                d.child(div().text_color(theme.text_dim).child(k))
            })
    }
}

pub fn tooltip(
    text: impl Into<SharedString>,
    keys: Option<String>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    let keys: Option<SharedString> = keys.map(Into::into);
    move |_, cx| {
        let (text, keys) = (text.clone(), keys.clone());
        cx.new(|_| TooltipView { text, keys }).into()
    }
}

/// Tooltip for the command bound to action `A`: its label and shortcut.
pub fn action_tooltip<A: Action>(mac: bool) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    command_tooltip(command_for::<A>(), mac)
}

/// Tooltip for a command: its label and shortcut.
pub fn command_tooltip(
    cmd: Option<&'static commands::Command>,
    mac: bool,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    tooltip(
        cmd.map_or("", |c| c.label),
        cmd.and_then(|c| commands::shortcut(c, mac)),
    )
}

/// A compact, flat button with a text or glyph label.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.hover;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(24.))
        .min_w(px(24.))
        .px_1p5()
        .rounded(px(3.))
        .text_color(theme.text_muted)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(label.into())
}

/// A toggle button: accent text when on.
pub fn toggle(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let b = button(id, label, theme);
    if on {
        b.text_color(theme.accent).bg(theme.accent_soft)
    } else {
        b
    }
}

pub fn panel_header(theme: &Theme) -> Div {
    div()
        .h(px(HEADER))
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .bg(theme.bar)
        .border_b_1()
        .border_color(theme.border)
}

pub fn header_title(text: impl Into<SharedString>) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(text.into())
}

impl Workspace {
    fn divider(
        &self,
        kind: DividerKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let vertical = kind != DividerKind::Timeline;
        let handle = div()
            .id(match kind {
                DividerKind::Media => "divider-media",
                DividerKind::Inspector => "divider-inspector",
                DividerKind::Timeline => "divider-timeline",
            })
            .absolute()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    let start_value = match kind {
                        DividerKind::Media => this.layout.media_width,
                        DividerKind::Inspector => this.layout.inspector_width,
                        DividerKind::Timeline => this.layout.timeline_height,
                    };
                    this.divider_drag = Some(DividerDrag {
                        kind,
                        start: e.position,
                        start_value,
                    });
                    cx.stop_propagation();
                }),
            );
        let handle = if vertical {
            handle
                .top_0()
                .bottom_0()
                .left(px(-3.))
                .w(px(7.))
                .cursor(CursorStyle::ResizeLeftRight)
        } else {
            handle
                .left_0()
                .right_0()
                .top(px(-3.))
                .h(px(7.))
                .cursor(CursorStyle::ResizeUpDown)
        };
        let line = div().flex_none().relative().bg(theme.border).child(handle);
        if vertical {
            line.w(px(1.)).h_full()
        } else {
            line.h(px(1.)).w_full()
        }
    }

    fn root_mouse_move(&mut self, e: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let dragging = self.divider_drag.is_some()
            || self.tl.drag.is_some()
            || self.scrubbing_source
            || self.grade.drag.is_some();
        if !dragging {
            return;
        }
        if e.pressed_button != Some(MouseButton::Left) {
            // The button was released outside the window.
            self.end_drags(cx);
            return;
        }
        if let Some(d) = self.divider_drag {
            let delta = e.position - d.start;
            let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
            match d.kind {
                DividerKind::Media => self.layout.media_width = d.start_value + dx,
                DividerKind::Inspector => self.layout.inspector_width = d.start_value - dx,
                DividerKind::Timeline => self.layout.timeline_height = d.start_value - dy,
            }
            let size = window.viewport_size();
            self.layout = self.layout.clamped(
                f32::from(size.width),
                f32::from(size.height) - TOP_BAR - STATUS_BAR,
            );
            cx.notify();
        } else if self.tl.drag.is_some() {
            self.timeline_drag_move(e.position, e.modifiers, cx);
        } else if self.scrubbing_source {
            self.source_scrub_to(e.position.x, cx);
        } else if self.grade.drag.is_some() {
            self.grade_drag_move(e.position.x, cx);
        }
    }

    fn root_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.end_drags(cx);
    }

    fn end_drags(&mut self, cx: &mut Context<Self>) {
        if self.divider_drag.take().is_some() {
            self.save_settings();
            cx.notify();
        }
        if self.tl.drag.is_some() {
            self.timeline_drag_end(cx);
        }
        self.scrubbing_source = false;
        if self.grade.drag.is_some() {
            self.grade_drag_end(cx);
        }
    }

    fn render_top_bar(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let tabs = Page::ALL.iter().enumerate().map(|(i, &page)| {
            let active = self.page == page;
            let tip = match page {
                Page::Media => command_for::<commands::ShowMediaPage>(),
                Page::Edit => command_for::<commands::ShowEditPage>(),
                Page::Color => command_for::<commands::ShowColorPage>(),
                Page::Deliver => command_for::<commands::ShowDeliverPage>(),
            };
            let hover = theme.hover;
            div()
                .id(("page", i))
                .h_full()
                .px_4()
                .flex()
                .items_center()
                .cursor_pointer()
                .border_b_2()
                .border_color(if active {
                    theme.accent
                } else {
                    gpui::transparent_black()
                })
                .text_color(if active { theme.text } else { theme.text_muted })
                .when(active, |d| d.font_weight(FontWeight::SEMIBOLD))
                .hover(move |s| s.bg(hover))
                .child(page.label())
                .tooltip(command_tooltip(tip, mac))
                .on_click(cx.listener(move |this, _, window, cx| this.set_page(page, window, cx)))
        });
        let seq_name = self.sequence().name().to_string();
        let palette_keys = command_for::<commands::TogglePalette>()
            .and_then(|c| commands::shortcut(c, mac))
            .unwrap_or_default();
        let accent = theme.accent;
        div()
            .h(px(TOP_BAR))
            .flex_none()
            .flex()
            .items_center()
            .bg(theme.bar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .min_w_0()
                    .child(img(self.icon.clone()).size(px(18.)).flex_none())
                    .child(header_title("Framecut"))
                    .child(div().w(px(1.)).h(px(16.)).bg(theme.border))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(self.file.name().to_string())
                            .when(self.file.is_dirty(), |d| {
                                d.child(
                                    div()
                                        .id("unsaved")
                                        .text_color(theme.text_dim)
                                        .child("\u{25cf}")
                                        .tooltip(tooltip("Unsaved changes", None)),
                                )
                            })
                            .child(div().text_color(theme.text_dim).child("/"))
                            .child(div().text_color(theme.text_muted).child(seq_name)),
                    ),
            )
            .child(div().h_full().flex().flex_none().children(tabs))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .px_3()
                    .child(
                        button("open-palette", "Commands", theme)
                            .gap_2()
                            .child(div().text_color(theme.text_dim).child(palette_keys))
                            .tooltip(action_tooltip::<commands::TogglePalette>(mac))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_palette(window, cx)),
                            ),
                    )
                    .child(
                        div()
                            .id("export")
                            .h(px(28.))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(px(3.))
                            .bg(theme.accent)
                            .text_color(theme.on_accent)
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .hover(move |s| s.bg(accent.opacity(0.85)))
                            .child("Export")
                            .tooltip(action_tooltip::<commands::ShowDeliverPage>(mac))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_page(Page::Deliver, window, cx)
                            })),
                    ),
            )
    }

    fn render_status_bar(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let battery = self.power.kind == fc_power::ProfileKind::Battery;
        let dot = if battery {
            theme.accent
        } else {
            theme.clip_audio_wave
        };
        let message = self.message.clone();
        let rate = crate::timecode::rate_label(self.rate());
        let khz = format!("{} kHz", self.sequence().audio_sample_rate() / 1000);
        div()
            .h(px(STATUS_BAR))
            .flex_none()
            .flex()
            .items_center()
            .gap_4()
            .px_3()
            .bg(theme.bar)
            .border_t_1()
            .border_color(theme.border)
            .text_size(px(12.))
            .text_color(theme.text_muted)
            .child(
                div()
                    .id("power-status")
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().size(px(7.)).rounded_full().bg(dot))
                    .child(self.power_label())
                    .tooltip(tooltip(
                        if battery {
                            "Battery profile: proxies only, background work paused"
                        } else {
                            "Plugged-in profile: same work, higher ceilings"
                        },
                        None,
                    )),
            )
            .child(
                div()
                    .id("quality-status")
                    .cursor_pointer()
                    .child(self.quality_label())
                    .tooltip(action_tooltip::<commands::TogglePreviewQuality>(mac))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_preview_quality(window, cx)),
                    ),
            )
            .when_some(self.decode_label(), |d, label| {
                let gpu = self
                    .surface
                    .adapter_name()
                    .map_or_else(String::new, |a| format!(" on {a}"));
                d.child(
                    div()
                        .id("decode-status")
                        .whitespace_nowrap()
                        .child(label)
                        .tooltip(tooltip(
                            format!("The frame on screen: its source and how it was decoded{gpu}"),
                            None,
                        )),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when_some(message, |d, (text, error)| {
                        d.text_color(if error { theme.error } else { theme.text })
                            .child(text)
                    }),
            )
            .child(
                div()
                    .id("snap-status")
                    .cursor_pointer()
                    .text_color(if self.tl.snapping {
                        theme.text_muted
                    } else {
                        theme.text_dim
                    })
                    .child(if self.tl.snapping {
                        "Snap on"
                    } else {
                        "Snap off"
                    })
                    .tooltip(action_tooltip::<commands::ToggleSnapping>(mac))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_snapping(window, cx))),
            )
            .child(
                div()
                    .id("link-status")
                    .cursor_pointer()
                    .text_color(if self.tl.linked {
                        theme.text_muted
                    } else {
                        theme.text_dim
                    })
                    .child(if self.tl.linked { "Linked" } else { "Unlinked" })
                    .tooltip(action_tooltip::<commands::ToggleLinkedSelection>(mac))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_linked_selection(window, cx)),
                    ),
            )
            .child(rate)
            .child(khz)
    }

    fn render_body(
        &mut self,
        layout: Layout,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.page {
            Page::Media => div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(self.render_media_browser(true, theme, cx)),
                )
                .child(div().w(px(1.)).h_full().bg(theme.border))
                .child(
                    div()
                        .w(gpui::relative(0.46))
                        .flex_none()
                        .flex()
                        .flex_col()
                        .child(self.render_viewer(theme, window, cx)),
                )
                .into_any_element(),
            Page::Edit | Page::Color | Page::Deliver => {
                let page = self.page;
                let mut top = div().flex_1().min_h_0().flex();
                if page == Page::Edit && layout.media_open {
                    top = top
                        .child(
                            div()
                                .w(px(layout.media_width))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .child(self.render_media_browser(false, theme, cx)),
                        )
                        .child(self.divider(DividerKind::Media, theme, cx));
                }
                top = top.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(self.render_viewer(theme, window, cx)),
                );
                if page == Page::Deliver {
                    top = top
                        .child(self.divider(DividerKind::Inspector, theme, cx))
                        .child(
                            div()
                                .w(px(layout.inspector_width.max(320.)))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .child(self.render_deliver_panel(theme, cx)),
                        );
                } else if layout.inspector_open || page == Page::Color {
                    top = top
                        .child(self.divider(DividerKind::Inspector, theme, cx))
                        .child(
                            div()
                                .w(px(layout.inspector_width))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .child(self.render_inspector(theme, cx)),
                        );
                }
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(top)
                    .child(self.divider(DividerKind::Timeline, theme, cx))
                    .child(
                        div()
                            .h(px(layout.timeline_height))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .child(self.render_timeline(theme, window, cx)),
                    )
                    .into_any_element()
            }
        }
    }
}

/// With `FRAMECUT_TRACE_RENDERS=1`, every workspace render is logged to stderr, to check that
/// an idle window does not redraw.
fn trace_render() {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    static ENABLED: OnceLock<bool> = OnceLock::new();
    static COUNT: AtomicU64 = AtomicU64::new(0);
    if *ENABLED.get_or_init(|| std::env::var_os("FRAMECUT_TRACE_RENDERS").is_some()) {
        let n = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        eprintln!(
            "framecut: render {n} at {}.{:03}",
            t.as_secs(),
            t.subsec_millis()
        );
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        trace_render();
        let theme = cx.global::<Theme>().clone();
        let size = window.viewport_size();
        let layout = self.layout.clamped(
            f32::from(size.width),
            f32::from(size.height) - TOP_BAR - STATUS_BAR,
        );
        // A native video surface would cover the palette; hide it while the palette is open,
        // and when there is no picture so the placeholder shows.
        self.surface
            .set_visible(self.palette.is_none() && self.viewer_has_picture());
        let title = self.file.window_title();
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }

        let top_bar = self.render_top_bar(&theme, cx);
        let body = self.render_body(layout, &theme, window, cx);
        let status = self.render_status_bar(&theme, cx);
        let palette = self.render_palette(&theme, cx);

        let editor = div()
            .id("editor")
            .key_context("Editor")
            .track_focus(&self.editor_focus)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                if this.palette.is_none() {
                    window.focus(&this.editor_focus, cx);
                }
            }))
            .child(body);

        let root = div()
            .id("workspace")
            .key_context("Workspace")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.app_bg)
            .text_color(theme.text)
            .text_size(px(13.))
            .on_mouse_move(cx.listener(Self::root_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::root_mouse_up))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.import_paths(paths.paths(), cx)
            }))
            .child(top_bar)
            .child(editor)
            .child(status)
            .children(palette);
        commands::on_actions(root, cx)
    }
}
