//! Drawing the workspace: top bar, pages, dividers and status bar. Panels live in submodules.

pub mod alert_bar;
pub(crate) mod clip_decor;
pub mod deliver;
pub mod dialog;
pub mod export_queue;
pub(crate) mod fades;
pub mod focus;
pub mod import_strip;
pub mod inspector;
mod level_rows;
pub mod media_browser;
pub mod media_keys;
pub mod menu;
pub mod palette;
pub mod panel;
pub mod profile_dialog;
pub mod recovery_bar;
pub mod relink_dialog;
pub mod report_dialog;
pub mod shots;
pub mod start_panel;
mod text_geometry;
mod text_history;
pub mod text_input;
pub mod timecode_entry;
pub mod timeline;
mod title_tab;
pub mod toolbox;
mod tooltip_place;
mod transition_panel;
pub mod value_field;
pub mod value_keys;
pub mod viewer_panel;
pub(crate) mod wave_tiles;

use gpui::{
    Action, AnyElement, AnyView, App, Context, CursorStyle, Div, ElementId, ExternalPaths,
    FontWeight, Hsla, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Render, Role, SharedString, Stateful, Styled, Svg, Toggled, Window, div,
    prelude::*, px, svg,
};

use crate::commands::{self, command_for};
use crate::icons::Icon;
use crate::notice::Notice;
use crate::settings::{Layout, MIN_TIMELINE, MIN_VIEWER_HEIGHT};
use crate::theme::Theme;
use crate::workspace::{DividerDrag, DividerKind, Page, Workspace};
use focus::{Control, icon_name};
use panel::{KeyHasher, PanelKind, Panels};
use tooltip_place::{BesideVideo, VideoArea};

pub const TOP_BAR: f32 = 40.0;
pub const STATUS_BAR: f32 = 26.0;
pub const HEADER: f32 = 32.0;
/// The Deliver panel holds presets and file details, so it is wider than the inspector.
const DELIVER_PANEL_MIN: f32 = 380.0;
/// On the Media page the viewer takes this share of the width; the browser takes the rest.
const VIEWER_SHARE: f32 = 0.46;

/// Type scale: body text, secondary text, small labels, and labels over pictures (badges on
/// thumbnails, shot numbers) and ruler timecode.
pub const TEXT: f32 = 13.0;
pub const TEXT_SMALL: f32 = 12.0;
pub const TEXT_XS: f32 = 11.0;
pub const TEXT_TINY: f32 = 10.0;

/// A tooltip: a label and, when there is one, the shortcut.
pub struct TooltipView {
    text: SharedString,
    keys: Option<SharedString>,
}

impl Render for TooltipView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>();
        let tip = div()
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
            .text_size(px(TEXT_SMALL))
            .text_color(theme.text)
            // Long ones (why an export failed) wrap.
            .child(div().max_w(px(420.)).child(self.text.clone()))
            .when_some(self.keys.clone(), |d, k| d.child(keycap(k, theme)));
        BesideVideo::new(tip)
    }
}

/// An icon drawn in `color`.
pub fn icon(icon: Icon, size: f32, color: Hsla) -> Svg {
    svg()
        .path(icon.path())
        .flex_none()
        .size(px(size))
        .text_color(color)
}

/// A shortcut in a small key cap: `Ctrl+Shift+P`.
pub fn keycap(keys: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex_none()
        .px(px(4.))
        .h(px(16.))
        .flex()
        .items_center()
        .rounded(px(3.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.key_bg)
        .text_size(px(TEXT_XS))
        .text_color(theme.text_muted)
        .whitespace_nowrap()
        .child(keys.into())
}

/// A thin vertical line between groups of buttons.
pub fn separator(theme: &Theme) -> Div {
    div()
        .flex_none()
        .w(px(1.))
        .h(px(16.))
        .mx_1()
        .bg(theme.border)
}

/// A square, flat button with an icon. The icon brightens on hover.
pub fn icon_button(id: impl Into<ElementId>, glyph: Icon, theme: &Theme) -> Stateful<Div> {
    let (hover, bright) = (theme.hover, theme.text);
    div()
        .id(id)
        .group("icon-button")
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(26.))
        .rounded(px(4.))
        .cursor_pointer()
        .control(Role::Button, icon_name(glyph), theme.accent_text)
        .hover(move |s| s.bg(hover))
        .child(
            icon(glyph, 15., theme.text_muted)
                .group_hover("icon-button", move |s| s.text_color(bright)),
        )
}

/// An icon button that stays lit while `on`.
pub fn icon_toggle(
    id: impl Into<ElementId>,
    glyph: Icon,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    if !on {
        return icon_button(id, glyph, theme).aria_toggled(Toggled::False);
    }
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(26.))
        .rounded(px(4.))
        .cursor_pointer()
        .control(Role::Button, icon_name(glyph), theme.accent_text)
        .aria_toggled(Toggled::True)
        .bg(theme.accent_soft)
        .child(icon(glyph, 15., theme.accent_text))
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

/// `text` colors the label, `bright` under the pointer. An element takes one hover style only
/// (a second one panics in debug builds), so buttons that keep their color come from here.
fn button_base(
    id: impl Into<ElementId>,
    name: &SharedString,
    text: Hsla,
    bright: Hsla,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.hover;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_1p5()
        .h(px(26.))
        .min_w(px(26.))
        .px_2()
        .rounded(px(4.))
        .text_size(px(TEXT_SMALL))
        .text_color(text)
        .whitespace_nowrap()
        .cursor_pointer()
        .control(Role::Button, name.clone(), theme.accent_text)
        .hover(move |s| s.bg(hover).text_color(bright))
}

/// A compact, flat button with a text or glyph label.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    let label = label.into();
    button_base(id, &label, theme.text_muted, theme.text, theme).child(label)
}

/// A [`button`] with its text in the accent: what a notice or an alert offers to do.
pub fn accent_text_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    let (label, accent) = (label.into(), theme.accent_text);
    button_base(id, &label, accent, accent, theme).child(label)
}

/// A text button with a leading icon.
pub fn labeled_button(
    id: impl Into<ElementId>,
    glyph: Icon,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    let (label, bright) = (label.into(), theme.text);
    button_base(id, &label, theme.text_muted, bright, theme)
        .group("labeled-button")
        .pl(px(6.))
        .child(
            icon(glyph, 14., theme.text_muted)
                .group_hover("labeled-button", move |s| s.text_color(bright)),
        )
        .child(label)
}

/// A labeled button drawn in the accent: a lit toggle (with `lit`) or a panel's main action.
pub fn accent_button(
    id: impl Into<ElementId>,
    glyph: Icon,
    label: impl Into<SharedString>,
    lit: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let (label, accent) = (label.into(), theme.accent_text);
    button_base(id, &label, accent, accent, theme)
        .pl(px(6.))
        .when(lit, |d| d.bg(theme.accent_soft))
        .child(icon(glyph, 14., accent))
        .child(label)
}

/// The one strong button of a panel: accent fill.
pub fn primary_button(
    id: impl Into<ElementId>,
    glyph: Option<Icon>,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    let (label, accent) = (label.into(), theme.accent);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_1p5()
        .h(px(28.))
        .px_3()
        .rounded(px(4.))
        .bg(accent)
        .text_color(theme.on_accent)
        .text_size(px(TEXT_SMALL))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .cursor_pointer()
        .control(Role::Button, label.clone(), theme.on_accent)
        .hover(move |s| s.bg(accent.opacity(0.88)))
        .when_some(glyph, |d, g| d.child(icon(g, 14., theme.on_accent)))
        .child(label)
}

/// A toggle button: accent text when on.
pub fn toggle(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    if on {
        accent_text_button(id, label, theme).bg(theme.accent_soft)
    } else {
        button(id, label, theme)
    }
    .aria_toggled(Toggled::from(on))
}

/// A box to tick, with its label.
pub fn checkbox(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .control(Role::CheckBox, label.clone(), theme.accent_text)
        .aria_toggled(Toggled::from(on))
        .flex()
        .items_center()
        .gap_2()
        .rounded(px(3.))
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
                .border_color(if on { theme.accent } else { theme.text_dim })
                .when(on, |d| {
                    d.bg(theme.accent)
                        .child(icon(Icon::Check, 11., theme.on_accent))
                }),
        )
        .child(label)
}

/// Mutually exclusive choices drawn as one control: `[ Source | Timeline ]`.
pub fn segmented(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(5.))
        .bg(theme.sunken)
        .border_1()
        .border_color(theme.border_soft)
}

/// One choice of a [`segmented`] control.
pub fn segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let (label, hover, bright) = (label.into(), theme.hover, theme.text);
    div()
        .id(id)
        .h(px(20.))
        .px_2()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .text_size(px(TEXT_SMALL))
        .whitespace_nowrap()
        .cursor_pointer()
        .control(Role::RadioButton, label.clone(), theme.accent_text)
        .aria_toggled(Toggled::from(active))
        .map(|d| {
            if active {
                d.bg(theme.active).text_color(theme.text)
            } else {
                d.text_color(theme.text_muted)
                    .hover(move |s| s.bg(hover).text_color(bright))
            }
        })
        .child(label)
}

pub fn panel_header(theme: &Theme) -> Div {
    div()
        .h(px(HEADER))
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .pl_3()
        .pr_1p5()
        .bg(theme.bar)
        .border_b_1()
        .border_color(theme.border)
        .text_size(px(TEXT_SMALL))
}

pub fn header_title(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .text_size(px(TEXT))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(text.into())
}

/// Secondary text in a header, cut with an ellipsis when space runs out.
pub fn header_note(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        .text_size(px(TEXT_SMALL))
        .text_color(theme.text_dim)
        .child(text.into())
}

/// The name that fits `width` pixels of text whose glyphs average `char_w`: the whole name,
/// or for camera names such as `A001_06150832_C075` the parts that tell clips apart
/// (`A001…C075`, then `C075`). Other names come back whole for the label to cut with an
/// ellipsis. `None` when there is no room for text at all.
pub fn fit_name(name: &str, width: f64, char_w: f64) -> Option<String> {
    let fits = |s: &str| s.chars().count() as f64 * char_w <= width;
    if width < 2.0 * char_w {
        return None;
    }
    if fits(name) {
        return Some(name.to_string());
    }
    if let (Some((first, _)), Some((_, last))) = (name.split_once('_'), name.rsplit_once('_'))
        && !last.is_empty()
    {
        let short = format!("{first}\u{2026}{last}");
        if fits(&short) {
            return Some(short);
        }
        if fits(last) {
            return Some(last.to_string());
        }
    }
    Some(name.to_string())
}

/// Width of the Deliver page's panel.
fn deliver_panel_width(layout: Layout) -> f32 {
    layout.inspector_width.max(DELIVER_PANEL_MIN)
}

/// `layout` in a window of `width` x `height` (without the alert bars) showing `page`: what is
/// between its panels keeps room for the viewer.
fn fitted(layout: Layout, page: Page, width: f32, height: f32) -> Layout {
    let room = height - TOP_BAR - STATUS_BAR;
    layout.clamped(width, room - shots_height(page, room))
}

/// Height of the shots over the timeline on `page`, of the `room` for the viewer, the shots
/// and the timeline. In a window too low for all three the shots give way: the timeline shows
/// the same clips, and with them the picture being graded was a few pixels high.
fn shots_height(page: Page, room: f32) -> f32 {
    let fits = room >= MIN_VIEWER_HEIGHT + shots::SHOTS_H + MIN_TIMELINE;
    match page {
        Page::Color if fits => shots::SHOTS_H,
        _ => 0.0,
    }
}

impl Workspace {
    /// Width of the timeline: the window's, less the panel next to it on the Deliver page.
    pub(crate) fn timeline_width(&self, window: &Window) -> f32 {
        let panel = match self.page {
            Page::Deliver => deliver_panel_width(self.frame_layout) + 1.0,
            _ => 0.0,
        };
        f32::from(window.viewport_size().width) - panel
    }

    /// What is dragged to resize a panel, over the line next to it.
    pub(crate) fn divider_handle(
        &self,
        kind: DividerKind,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let handle = div()
            .id(match kind {
                DividerKind::Media => "divider-media",
                DividerKind::Inspector => "divider-inspector",
                DividerKind::Timeline => "divider-timeline",
                DividerKind::TrackHeaders => "divider-track-headers",
            })
            .absolute()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    // From the size on screen: the window, the page or the tracks may hold it
                    // below the one the user chose, which would be a stretch without effect.
                    let shown = this.frame_layout;
                    let start_value = match kind {
                        DividerKind::Media => shown.media_width,
                        DividerKind::Inspector if this.page == Page::Deliver => {
                            deliver_panel_width(shown)
                        }
                        DividerKind::Inspector => shown.inspector_width,
                        DividerKind::Timeline => this.timeline_shown_height(shown.timeline_height),
                        DividerKind::TrackHeaders => shown.track_header_width,
                    };
                    this.divider_drag = Some(DividerDrag {
                        kind,
                        start: e.position,
                        start_value,
                    });
                    cx.stop_propagation();
                }),
            );
        if kind == DividerKind::Timeline {
            handle
                .left_0()
                .right_0()
                .top(px(-3.))
                .h(px(7.))
                .cursor(CursorStyle::ResizeUpDown)
        } else {
            handle
                .top_0()
                .bottom_0()
                .left(px(-3.))
                .w(px(7.))
                .cursor(CursorStyle::ResizeLeftRight)
        }
    }

    fn divider(
        &self,
        kind: DividerKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let handle = self.divider_handle(kind, cx);
        let line = div().flex_none().relative().bg(theme.border).child(handle);
        if kind == DividerKind::Timeline {
            line.h(px(1.)).w_full()
        } else {
            line.w(px(1.)).h_full()
        }
    }

    /// Whether the mouse holds anything that follows it.
    fn holds_drag(&self) -> bool {
        self.divider_drag.is_some()
            || self.tl.drag.is_some()
            || self.scrubbing_source
            || self.grade.drag.is_some()
            || self.levels.drag.is_some()
            || self.levels.handles.drag.is_some()
            || self.values.scrub.is_some()
    }

    /// Ends what the mouse held when the window may not hear of its release: it was outside the
    /// window, or another one has the mouse now.
    pub(crate) fn drags_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.holds_drag() {
            self.lost_drag(cx);
            self.end_drags(window, cx);
        }
    }

    pub(crate) fn root_mouse_move(
        &mut self,
        e: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.holds_drag() {
            return;
        }
        if e.pressed_button != Some(MouseButton::Left) {
            // The button was released outside the window.
            self.drags_lost(window, cx);
            return;
        }
        if self.values.scrub.is_some() {
            self.value_scrub_move(e.position.x, e.modifiers.shift, cx);
            return;
        }
        if self.tl.drag.is_some() || self.scrubbing_source {
            crate::stats::pointer_move();
        }
        if let Some(d) = self.divider_drag {
            let delta = e.position - d.start;
            let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
            match d.kind {
                DividerKind::Media => self.layout.media_width = d.start_value + dx,
                DividerKind::Inspector => self.layout.inspector_width = d.start_value - dx,
                DividerKind::Timeline => self.layout.timeline_height = d.start_value - dy,
                DividerKind::TrackHeaders => self.layout.track_header_width = d.start_value + dx,
            }
            // The others keep the size they have in a larger window or on another page.
            let fitted = self.fitted_layout(window);
            match d.kind {
                DividerKind::Media => self.layout.media_width = fitted.media_width,
                DividerKind::Inspector => self.layout.inspector_width = fitted.inspector_width,
                DividerKind::Timeline => self.layout.timeline_height = fitted.timeline_height,
                DividerKind::TrackHeaders => {
                    self.layout.track_header_width = fitted.track_header_width
                }
            }
            cx.notify();
        } else if self.tl.drag.is_some() {
            self.timeline_drag_move(e.position, e.modifiers, cx);
        } else if self.scrubbing_source {
            self.source_scrub_move(e.position.x, cx);
        } else if self.grade.drag.is_some() {
            self.grade_drag_move(e.position.x, cx);
        } else if self.levels.drag.is_some() {
            self.level_slider_move(e.position.x, cx);
        } else {
            self.drag_fade(e.position.x, e.modifiers.alt, cx);
        }
    }

    /// The panels as large as this window and the page leave them room.
    fn fitted_layout(&self, window: &Window) -> Layout {
        let size = window.viewport_size();
        fitted(
            self.layout,
            self.page,
            f32::from(size.width),
            f32::from(size.height) - self.bars_height(),
        )
    }

    pub(crate) fn root_mouse_up(
        &mut self,
        _: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_drags(window, cx);
    }

    /// Hears of the button's release wherever the pointer is. An element doesn't while it is
    /// outside the window, nor after a key until it moves: what was let go stayed held.
    fn watch_release(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let released = cx.listener(Self::root_mouse_up);
        let listen = move |window: &mut Window| {
            window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                if phase.bubble() && e.button == MouseButton::Left {
                    released(e, window, cx);
                }
            });
        };
        gpui::canvas(|_, _, _| {}, move |_, _, window, _| listen(window))
            .absolute()
            .size_0()
    }

    fn end_drags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_key_steps(cx);
        if self.divider_drag.take().is_some() {
            self.save_settings();
            cx.notify();
        }
        if self.tl.drag.is_some() {
            self.timeline_drag_end(cx);
        }
        self.end_fade(true, cx);
        if self.scrubbing_source {
            self.end_source_scrub();
        }
        let before = self.project.revision();
        // A value field's scrub previews through the grade drag; it ends both.
        if self.values.scrub.is_some() {
            self.value_scrub_end(window, cx);
        } else if self.grade.drag.is_some() {
            self.grade_drag_end(cx);
        } else {
            self.end_level(true, cx);
        }
        self.slider_released(before);
    }

    fn render_top_bar(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let tabs = Page::ALL.iter().enumerate().map(|(i, &page)| {
            let active = self.page == page;
            let (tip, glyph) = match page {
                Page::Media => (command_for::<commands::ShowMediaPage>(), Icon::Folder),
                Page::Edit => (command_for::<commands::ShowEditPage>(), Icon::Film),
                Page::Color => (command_for::<commands::ShowColorPage>(), Icon::Palette),
                Page::Deliver => (command_for::<commands::ShowDeliverPage>(), Icon::Export),
            };
            let (hover, bright) = (theme.hover, theme.text);
            let color = if active { theme.text } else { theme.text_muted };
            div()
                .id(("page", i))
                .group("page-tab")
                .h_full()
                .px_3()
                .flex()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .border_b_2()
                .border_color(if active {
                    theme.accent
                } else {
                    gpui::transparent_black()
                })
                .text_color(color)
                .when(active, |d| d.font_weight(FontWeight::MEDIUM))
                .when(!active, |d| {
                    d.hover(move |s| s.bg(hover).text_color(bright))
                })
                .child(
                    icon(glyph, 14., if active { theme.accent_text } else { color })
                        .when(!active, |s| {
                            s.group_hover("page-tab", move |s| s.text_color(bright))
                        }),
                )
                .child(page.label())
                .control(Role::Tab, page.label(), theme.accent_text)
                .aria_selected(active)
                .tooltip(command_tooltip(tip, mac))
                .on_click(cx.listener(move |this, _, window, cx| this.set_page(page, window, cx)))
        });
        let seq_name = self.sequence().name().to_string();
        let palette_keys = command_for::<commands::TogglePalette>()
            .and_then(|c| commands::shortcut(c, mac))
            .unwrap_or_default();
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
                    // The native title bar already names the app: only the breadcrumb here.
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(self.file.name().to_string()),
                            )
                            .child(div().flex_none().text_color(theme.text_dim).child("/"))
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_color(theme.text_muted)
                                    .child(seq_name),
                            )
                            .when(self.file.is_dirty(), |d| {
                                d.child(
                                    div()
                                        .id("unsaved")
                                        .flex_none()
                                        .size(px(6.))
                                        .rounded_full()
                                        .bg(theme.text_dim)
                                        .role(Role::Status)
                                        .aria_label("Unsaved changes")
                                        .tooltip(tooltip(
                                            "Unsaved changes",
                                            command_for::<commands::SaveProject>()
                                                .and_then(|c| commands::shortcut(c, mac)),
                                        )),
                                )
                            }),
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
                        labeled_button("open-palette", Icon::Search, "Commands", theme)
                            .child(keycap(palette_keys, theme))
                            .tooltip(action_tooltip::<commands::TogglePalette>(mac))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_palette(window, cx)),
                            ),
                    )
                    .child(
                        primary_button("export", Some(Icon::Export), "Export", theme)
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
        let battery = self.power.kind == fc_power::ProfileKind::Battery;
        // What stops the drag in progress comes before what happened earlier.
        let notice = match self.tl.edit.limit() {
            Some(limit) => Some(Notice::error(limit.to_string())),
            // An error of the last try isn't about this one.
            None => (self.notices.current())
                .filter(|n| !n.is_error() || !self.holds_something())
                .cloned(),
        };
        let rate = crate::timecode::rate_label(self.rate());
        let khz = format!("{} kHz", self.sequence().audio_sample_rate() / 1000);
        // A status item: icon and text, clickable when it has a handler.
        let item = |id: &'static str, glyph: Icon, color: Hsla, text: SharedString| {
            div()
                .id(id)
                .h_full()
                .flex()
                .flex_none()
                .items_center()
                .gap_1p5()
                .px_1p5()
                .whitespace_nowrap()
                .child(icon(glyph, 13., color))
                .child(text)
        };
        div()
            .h(px(STATUS_BAR))
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .px_1p5()
            .bg(theme.bar)
            .border_t_1()
            .border_color(theme.border)
            .text_size(px(TEXT_SMALL))
            .text_color(theme.text_muted)
            .child(
                item(
                    "power-status",
                    if battery { Icon::Battery } else { Icon::Plug },
                    if battery { theme.accent_text } else { theme.ok },
                    self.power_label().into(),
                )
                .tooltip(tooltip(
                    if battery {
                        "Battery profile: proxies only, background work paused"
                    } else {
                        "Plugged-in profile: same work, higher ceilings"
                    },
                    None,
                )),
            )
            // The viewer's header shows and switches the preview quality.
            .when_some(self.decode_status(), |d, status| {
                d.child(
                    div()
                        .id("decode-status")
                        .px_1p5()
                        .whitespace_nowrap()
                        .text_color(if status.dropping {
                            theme.text
                        } else {
                            theme.text_dim
                        })
                        .child(status.text())
                        .tooltip(tooltip(
                            status.help(self.surface.adapter_name().as_deref()),
                            None,
                        )),
                )
            })
            // The notice, and its action as an accent text button right after it.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .when_some(notice, |d, n| {
                        d.child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(if n.is_error() {
                                    theme.error
                                } else {
                                    theme.text
                                })
                                .child(n.text.clone()),
                        )
                        .when_some(n.action, |d, action| {
                            d.child(
                                accent_text_button("notice-action", action.label, theme)
                                    .h(px(20.))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        (action.run)(this, window, cx)
                                    })),
                            )
                        })
                    }),
            )
            .children(self.render_export_status(theme, cx))
            // Snapping and linked selection are switched in the timeline's header.
            .child(match self.rate_fixed_because() {
                Some(why) => div()
                    .id("sequence-rate")
                    .px_1p5()
                    .whitespace_nowrap()
                    .child(rate)
                    .tooltip(tooltip(why, None)),
                None => button("sequence-rate", rate, theme)
                    .h(px(20.))
                    .px_1p5()
                    .aria_label("Choose the timeline's frame rate")
                    // Its menu opens over it, and the tooltip would cover the last row.
                    .when(self.menu.is_none(), |b| {
                        b.tooltip(tooltip(
                            "The timeline's frame rate. It follows the first clip unless you \
                             choose one.",
                            None,
                        ))
                    })
                    .on_click(cx.listener(Self::open_rate_menu)),
            })
            .child(div().px_1p5().whitespace_nowrap().child(khz))
    }

    /// A cached panel's key: a hash of everything it draws (see `ui/panel.rs`). A value
    /// missing here leaves the panel stale until something else changes, so each panel lists
    /// all it reads.
    pub fn panel_key(&self, kind: PanelKind, cx: &App) -> u64 {
        let mut h = KeyHasher::new(kind);
        let dark = cx.global::<Theme>().dark;
        h.add(dark)
            .add(self.page as u8)
            .add(self.thumbnails.arrivals(kind))
            .add(self.head_frames.arrivals(kind));
        match kind {
            PanelKind::Lanes => self.lanes_key(&mut h, cx),
            PanelKind::Ruler => self.ruler_key(&mut h),
            PanelKind::MediaBrowser => {
                h.add(self.library_rev)
                    .add(self.marks_rev)
                    .add(self.media.len())
                    .add(self.selected_media)
                    .add(self.bin.also_selected())
                    .add(self.menu.is_some())
                    .add(self.toolbox.open)
                    .add(self.toolbox.row)
                    .add_f32(self.frame_layout.media_width);
            }
            PanelKind::Inspector => {
                h.add(self.file.id())
                    .add(self.file.generation())
                    .add(self.seq)
                    .add(self.library_rev)
                    .add(&self.selection)
                    .add(self.inspector_tab as u8)
                    .add(self.grade_target())
                    .add(self.grade.bypass)
                    .add(self.safe_guides)
                    .add(self.values.typing.as_ref().map(|t| t.key))
                    .add(self.values.scrub.as_ref().map(|s| s.0))
                    // A dragged transition's own duration shows; nothing else here follows a
                    // drag, and with thousands of clips selected each time costs.
                    .add(self.selection.transition().map(|_| self.tl.edit.revision()))
                    .add(self.live.key())
                    .add(self.title.key());
                if let Some(d) = &self.levels.drag {
                    h.add(d.field).add_f64(d.value);
                }
                if let Some(d) = &self.grade.drag {
                    h.add(d.clip).add(d.field).add_f64(d.field.get(&d.live));
                }
            }
            PanelKind::Shots => {
                h.add(self.file.id())
                    .add(self.file.generation())
                    .add(self.seq)
                    .add(&self.selection)
                    .add(self.menu.is_some())
                    .add(self.library_rev)
                    .add(self.grade_target())
                    .add(self.shots_shown)
                    .add(self.timeline_rate.is_zero());
            }
        }
        h.finish()
    }

    /// Draws a cached panel (see `ui/panel.rs`).
    pub fn render_panel(
        &mut self,
        kind: PanelKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.global::<Theme>().clone();
        self.thumbnails.begin(kind);
        self.head_frames.begin(kind);
        match kind {
            PanelKind::Lanes => self.render_lanes(window, cx),
            PanelKind::Ruler => self.render_ruler(window, cx),
            PanelKind::MediaBrowser => {
                let grid = self.page == Page::Media;
                let width = if grid {
                    f32::from(window.viewport_size().width) * (1.0 - VIEWER_SHARE) - 1.0
                } else {
                    self.frame_layout.media_width
                };
                let window_h = f32::from(window.viewport_size().height);
                self.render_media_browser(grid, width, window_h, &theme, window, cx)
                    .into_any_element()
            }
            PanelKind::Inspector => self.render_inspector(&theme, window, cx).into_any_element(),
            PanelKind::Shots => {
                let width = window.viewport_size().width;
                self.render_shots(width, &theme, cx).into_any_element()
            }
        }
    }

    fn render_body(
        &mut self,
        layout: Layout,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.page {
            Page::Media => {
                // The browser takes what the viewer leaves; the grid fills that width.
                let window_w = f32::from(window.viewport_size().width);
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(Panels::element(&self.panels.media, panel::fill())),
                    )
                    .child(div().w(px(1.)).h_full().bg(theme.border))
                    .child(
                        div()
                            .w(gpui::relative(VIEWER_SHARE))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .child(self.render_viewer(theme, window_w * VIEWER_SHARE, cx)),
                    )
                    .into_any_element()
            }
            Page::Deliver => {
                let panel_w = deliver_panel_width(layout);
                let window_w = f32::from(window.viewport_size().width);
                let timeline_h = self.timeline_shown_height(layout.timeline_height);
                // The panel is as tall as the window allows: its settings, the queue and the
                // buttons need the height more than the timeline needs the width.
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .flex_col()
                                    .child(self.render_viewer(theme, window_w - panel_w - 1.0, cx)),
                            )
                            .child(self.divider(DividerKind::Timeline, theme, cx))
                            .child(
                                div()
                                    .h(px(timeline_h))
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .child(self.render_timeline(theme, timeline_h, window, cx)),
                            ),
                    )
                    .child(self.divider(DividerKind::Inspector, theme, cx))
                    .child(
                        div()
                            .w(px(panel_w))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .child(self.render_deliver_panel(panel_w, theme, window, cx)),
                    )
                    .into_any_element()
            }
            Page::Edit | Page::Color => {
                let page = self.page;
                // What the side panels leave the viewer (each with a 1 px divider).
                let media_w =
                    (page == Page::Edit && layout.media_open).then_some(layout.media_width + 1.0);
                let side_w = (layout.inspector_open || page == Page::Color)
                    .then_some(layout.inspector_width + 1.0);
                let viewer_w = f32::from(window.viewport_size().width)
                    - media_w.unwrap_or(0.0)
                    - side_w.unwrap_or(0.0);
                let mut top = div().flex_1().min_h_0().flex();
                if page == Page::Edit && layout.media_open {
                    top = top
                        .child(
                            div()
                                .w(px(layout.media_width))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .child(Panels::element(&self.panels.media, panel::fill())),
                        )
                        .child(self.divider(DividerKind::Media, theme, cx));
                }
                top = top.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(self.render_viewer(theme, viewer_w, cx)),
                );
                if layout.inspector_open || page == Page::Color {
                    top = top
                        .child(self.divider(DividerKind::Inspector, theme, cx))
                        .child(
                            div()
                                .w(px(layout.inspector_width))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .child(Panels::element(&self.panels.inspector, panel::fill())),
                        );
                }
                // Never taller than its tracks need: the viewer keeps the rest.
                let timeline_h = self.timeline_shown_height(layout.timeline_height);
                let bars = TOP_BAR + STATUS_BAR + self.bars_height();
                let room = f32::from(window.viewport_size().height) - bars;
                let shots_h = shots_height(page, room);
                let shots = (shots_h > 0.0).then(|| {
                    div()
                        .h(px(shots_h))
                        .flex_none()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(Panels::element(&self.panels.shots, panel::fill()))
                });
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(top)
                    .children(shots)
                    .child(self.divider(DividerKind::Timeline, theme, cx))
                    .child(
                        div()
                            .h(px(timeline_h))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .child(self.render_timeline(theme, timeline_h, window, cx)),
                    )
                    .into_any_element()
            }
        }
    }
}

/// A frame around the window while files are dragged over it: they can be dropped anywhere.
fn drop_frame(theme: &Theme) -> Div {
    let (line, tint) = (theme.accent, theme.accent.opacity(0.08));
    div()
        .absolute()
        .inset_0()
        .border_2()
        .border_color(gpui::transparent_black())
        .drag_over::<ExternalPaths>(move |s, _, _, _| s.border_color(line).bg(tint))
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
        // Not eprintln!, which panics when stderr is a pipe nobody reads any more.
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "framecut: render {n} at {}.{:03}",
            t.as_secs(),
            t.subsec_millis()
        );
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        trace_render();
        crate::stats::begin_frame();
        // A scrub or a held step key asked for a frame since the last one: one seek, the latest.
        self.flush_seek();
        // Pictures that were replaced or let go leave the renderer's memory too.
        for image in self
            .thumbnails
            .take_released()
            .into_iter()
            .chain(self.head_frames.take_released())
        {
            cx.drop_image(image, Some(window));
        }
        self.flush_live();
        let theme = cx.global::<Theme>().clone();
        let size = window.viewport_size();
        self.scale_factor = window.scale_factor();
        // The alert and recovery bars, when they show, push the page down.
        let layout = self.fitted_layout(window);
        self.frame_layout = layout;
        // A key opened the palette, a menu or a dialog: a drop under it would go unseen.
        if self.tl.drag.is_some() && self.overlay_focus().is_some() {
            self.cancel_drag(cx);
        }
        self.follow_held(window, cx);
        self.follow_held_clip(window, cx);
        self.refresh_preview(cx);
        self.sync_title_editor(window, cx);
        // A native video surface would cover the palette and a menu over the viewer; hide it
        // while they are open, and when there is no picture so the placeholder shows.
        let viewer = self.viewer_bounds.get();
        let menu_over_video = self
            .menu
            .as_ref()
            .is_some_and(|m| m.bounds().intersects(&viewer));
        let video_shows = self.palette.is_none()
            && self.report.is_none()
            && self.bin.dialog.is_none()
            && !menu_over_video
            && self.viewer_has_picture();
        self.surface.set_visible(video_shows);
        self.sync_guides(&theme);
        VideoArea::set(video_shows.then_some(viewer), cx);
        let title = self.file.window_title();
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }

        let top_bar = self.render_top_bar(&theme, cx);
        let alert_bar = self.render_alert_bar(&theme, cx);
        let recovery_bar = self.render_recovery_bar(&theme, cx);
        let body = self.render_body(layout, &theme, window, cx);
        let status = self.render_status_bar(&theme, cx);
        let palette = self.render_palette(f32::from(size.height), &theme, cx);
        let report = self.render_report_dialog(&theme, cx);
        let relink = self.render_relink_dialog(&theme, cx);
        let profile = self.render_profile_dialog(&theme, cx);
        let menu = self.render_menu(&theme, cx);
        let held = self.render_held(&theme, window, cx);

        let editor = div()
            .id("editor")
            .key_context("Editor")
            .track_focus(&self.editor_focus)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .capture_any_mouse_down(cx.listener(|this, e: &MouseDownEvent, window, cx| {
                this.end_typing_unless_at(e.position, cx);
                this.end_value_typing_unless_at(e.position, window, cx);
                if this.overlay_focus().is_none() {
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
            .text_size(px(TEXT))
            .capture_key_up(cx.listener(Self::key_released))
            .on_action(cx.listener(Self::next_control))
            .on_action(cx.listener(Self::previous_control))
            .on_action(cx.listener(Self::leave_control))
            .on_mouse_move(cx.listener(Self::root_mouse_move))
            .on_modifiers_changed(cx.listener(Self::trim_modifiers_changed))
            .child(self.watch_release(cx))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.drop_paths(paths.paths(), window, cx)
            }))
            .child(top_bar)
            .children(alert_bar)
            .children(recovery_bar)
            .child(editor)
            .child(status)
            .children(palette)
            .children(report)
            .children(relink)
            .children(profile)
            .children(menu)
            .children(held)
            .child(drop_frame(&theme))
            // Painted last: the frame's CPU work ends here (FRAMECUT_UI_STATS).
            .when(crate::stats::enabled(), |d| {
                d.child(
                    gpui::canvas(|_, _, _| {}, |_, _, _, _| crate::stats::end_frame())
                        .absolute()
                        .size_0(),
                )
            });
        commands::on_actions(root, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GPUI refuses a second hover style on an element, in debug builds with a panic: every
    /// button can be made.
    #[test]
    fn buttons_have_one_hover_style() {
        for theme in [Theme::dark(), Theme::light()] {
            let _ = button("a", "A", &theme);
            let _ = accent_text_button("b", "B", &theme);
            let _ = labeled_button("c", Icon::Folder, "C", &theme);
            let _ = accent_button("d", Icon::Folder, "D", true, &theme);
            let _ = primary_button("e", Some(Icon::Folder), "E", &theme);
            let _ = icon_button("f", Icon::Folder, &theme);
            let _ = icon_toggle("g", Icon::Folder, true, &theme);
            let _ = segment("h", "H", false, &theme);
            let _ = toggle("i", "I", true, &theme);
        }
    }

    /// The Color page's shots pushed the transport out of a low window: the timeline makes
    /// room for them too.
    #[test]
    fn every_page_keeps_room_for_the_viewer() {
        let tall = Layout {
            timeline_height: 1000.0,
            ..Layout::default()
        };
        let panels = TOP_BAR + STATUS_BAR;
        for (page, shots) in [(Page::Edit, 0.0), (Page::Color, shots::SHOTS_H)] {
            let timeline = fitted(tall, page, 1280.0, 720.0).timeline_height;
            assert_eq!(
                720.0 - panels - shots - timeline,
                MIN_VIEWER_HEIGHT,
                "{page:?}"
            );
        }
    }

    /// In the smallest window with an alert, the Color page left a picture 6 px high.
    #[test]
    fn the_shots_give_way_to_the_picture_in_a_low_window() {
        let alert = alert_bar::ALERT_H + 1.0;
        for (height, bars) in [(440.0, 0.0), (440.0, alert), (440.0, 2.0 * alert)] {
            let height = height - bars;
            let room = height - TOP_BAR - STATUS_BAR;
            assert_eq!(shots_height(Page::Color, room), 0.0);
            let layout = Layout::default();
            let timeline = fitted(layout, Page::Color, 960.0, height).timeline_height;
            let viewer = room - timeline;
            let most = room - MIN_TIMELINE;
            assert!(viewer >= MIN_VIEWER_HEIGHT.min(most), "{height}: {viewer}");
        }
        // They stay as soon as there is room for them.
        let least = MIN_VIEWER_HEIGHT + shots::SHOTS_H + MIN_TIMELINE;
        assert_eq!(shots_height(Page::Color, least), shots::SHOTS_H);
        assert_eq!(shots_height(Page::Color, least - 1.0), 0.0);
        assert_eq!(shots_height(Page::Edit, 2000.0), 0.0);
    }

    #[test]
    fn names_keep_what_tells_clips_apart() {
        let w = 6.2;
        assert_eq!(fit_name("Coast", 200.0, w).as_deref(), Some("Coast"));
        let camera = "A001_06150832_C075";
        assert_eq!(fit_name(camera, 400.0, w).as_deref(), Some(camera));
        assert_eq!(
            fit_name(camera, 70.0, w).as_deref(),
            Some("A001\u{2026}C075")
        );
        assert_eq!(fit_name(camera, 30.0, w).as_deref(), Some("C075"));
        assert_eq!(fit_name(camera, 10.0, w), None);
        // Names without parts are cut at the end by the label.
        assert_eq!(
            fit_name("Long sunset", 20.0, w).as_deref(),
            Some("Long sunset")
        );
    }
}
