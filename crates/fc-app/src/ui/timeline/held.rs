//! What is shared by things the mouse holds over the timeline: a row of the Toolbox
//! (`tool_drag.rs`) and clips from the media browser (`media_drag.rs`). Where the pointer is,
//! the strips above and below the lanes that stand for a new track, the name next to the
//! pointer, and scrolling at the lanes' edges.

use fc_core::{FrameRate, Rounding, Time, TrackId};
use fc_timeline::TrackKind;
use gpui::{
    AnyElement, Context, CursorStyle, Div, Hsla, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, SharedString, Window, canvas, div, prelude::*, px,
};

use super::{RULER_H, TimelineDrag};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::timescale::{TimeScale, snap_range, snap_to_frame};
use crate::ui::{TEXT_SMALL, TEXT_TINY, TEXT_XS, icon};
use crate::workspace::{Page, Workspace};

/// A strip that takes a drop on a new track.
const STRIP_H: f32 = 16.0;
/// Where the name is from the pointer, how wide it gets, and the room kept for it at the edges
/// of the window.
const NAME_AT: (f32, f32) = (14.0, 12.0);
const NAME_W: f32 = 250.0;
const NAME_ROOM: (f32, f32) = (190.0, 48.0);
/// The room for a line that may wrap.
const NOTE_ROOM: (f32, f32) = (NAME_W + 10.0, 72.0);
/// This near to the lanes' left or right edge, the timeline scrolls under what is held.
const EDGE_PX: f64 = 28.0;

/// What decides what the pointer is over besides where it is: the page, the timeline's zoom
/// and horizontal scroll, its vertical scroll, what is known of the media, snapping, and the
/// top of the lanes in the window, which the strips for new tracks push down.
pub(super) type View = (Page, TimeScale, f32, u64, bool, i32);

/// Where the pointer is on the timeline panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// Above the lanes: the strip for a new video track and the ruler over it.
    Above,
    Lane(TrackId),
    /// Under the last lane: the strip for a new audio track, or nothing.
    Below,
}

/// Where something that lasts `length` starts when it is held at `x`, on the frames of `rate`,
/// and what its start or its end snaps to there. Left of the lanes it is at their edge. `snap`:
/// the times to snap to and from how far.
pub(super) fn start_at(
    scale: &TimeScale,
    x: f64,
    length: Time,
    rate: FrameRate,
    snap: Option<(&[Time], Time)>,
) -> (Time, Option<Time>) {
    let at = scale.time_at_x(x.max(0.0), Rounding::Nearest);
    if let Some((targets, threshold)) = snap {
        let (to, hit) = snap_range(at, length, targets, threshold);
        // Its end may meet a target only with its start before zero.
        if to >= Time::ZERO {
            return (snap_to_frame(to, rate, Rounding::Nearest), hit);
        }
    }
    (at, None)
}

/// How far `x` is into an edge of lanes `width` wide: negative at the left one, zero between.
/// Over the track headers it is in none: a drop there goes to the lanes' left edge, which must
/// not move away.
fn into_edge(x: f64, width: f64) -> f64 {
    let edge = EDGE_PX.min(width / 4.0);
    if x < 0.0 {
        0.0
    } else if x < edge {
        x - edge
    } else {
        (x - (width - edge)).max(0.0)
    }
}

impl TimelineDrag {
    /// Something that isn't on the timeline yet is on its way there.
    pub(crate) fn is_held(&self) -> bool {
        matches!(self, TimelineDrag::Tool(_) | TimelineDrag::Media(_))
    }
}

impl Workspace {
    /// Whether something is on its way to the timeline.
    pub(crate) fn holds_something(&self) -> bool {
        self.held_tool().is_some() || self.held_media().is_some()
    }

    /// Where the lanes start in the window, whatever their vertical scroll.
    pub(super) fn lanes_top(&self) -> i32 {
        (f32::from(self.tl.lanes.get().top()) + self.tl.scroll_y).round() as i32
    }

    pub(super) fn timeline_view(&self) -> View {
        let tl = &self.tl;
        (
            self.page,
            tl.scale,
            tl.scroll_y,
            self.library_rev,
            tl.snapping,
            self.lanes_top(),
        )
    }

    /// The timeline moved under something held still (the wheel, a zoom, playback), another
    /// page was opened, a source was read or snapping switched: what it is over may be another
    /// place now. Called once per drawn frame.
    pub(crate) fn follow_held(&mut self, window: &Window, cx: &mut Context<Self>) {
        let view = self.timeline_view();
        let (at, was) = match (self.held_tool(), self.held_media()) {
            (Some(drag), _) => (drag.at, drag.view),
            (_, Some(drag)) => (drag.at, drag.view),
            _ => return,
        };
        if was != view {
            self.timeline_drag_move(at, window.modifiers(), cx);
        }
        // Strips that come with this frame move the lanes under the pointer: it is looked at
        // again with the next.
        let strips = self.track_strips();
        if std::mem::replace(&mut self.tl.edit.strips, strips) != strips {
            window.request_animation_frame();
        }
    }

    /// The strips for a new track that show now, above and below the lanes: each is there only
    /// for what can go on it.
    pub(super) fn track_strips(&self) -> (f32, f32) {
        let height = |shown: bool| if shown { STRIP_H } else { 0.0 };
        let tool = self.held_tool().is_some_and(|d| d.takes_new_track());
        let (picture, sound) = self.held_media().map_or((false, false), |d| d.takes());
        (height(tool || picture), height(sound))
    }

    /// Where `pos` is on the timeline, and how far from the lanes' left edge.
    pub(super) fn place_at(&self, pos: Point<Pixels>) -> Option<(Place, f64)> {
        let lanes = self.tl.lanes.get();
        let left = lanes.left() - px(self.track_header_width() + 1.0);
        let (over, under) = self.track_strips();
        // The lanes' recorded bounds move with the vertical scroll.
        let top = lanes.top() + px(self.tl.scroll_y);
        let bottom = top + px(self.tl.view_h);
        let inside = pos.x >= left
            && pos.x < lanes.right()
            && pos.y >= top - px(over + 1.0 + RULER_H)
            && pos.y < bottom + px(under);
        if !inside || self.page != Page::Edit {
            return None;
        }
        let place = if pos.y < top {
            Place::Above
        } else if pos.y >= bottom {
            Place::Below
        } else {
            self.row_at_y(pos.y)
                .map_or(Place::Below, |(track, _)| Place::Lane(track))
        };
        Some((place, self.lanes_x(pos.x)))
    }

    /// Scrolls the timeline while something is held at the edge of its lanes, `x` from the
    /// left one; `None` when it isn't over the timeline.
    pub(super) fn scroll_at_edges(&mut self, x: Option<f64>, cx: &mut Context<Self>) {
        let over = x.map_or(0.0, |x| into_edge(x, self.lanes_width()));
        self.set_autoscroll(over, cx);
    }

    /// A strip that stands for a new track of `kind`, lit up when `clips` (each from `x`, that
    /// wide) would go on it.
    pub(super) fn track_strip(
        &self,
        kind: TrackKind,
        clips: Vec<(f64, f64)>,
        color: Hsla,
        theme: &Theme,
    ) -> Div {
        let lit = !clips.is_empty();
        let video = kind == TrackKind::Video;
        let clips = clips.into_iter().map(|(x, w)| {
            div()
                .absolute()
                .top(px(1.))
                .bottom(px(1.))
                .left(px(x.round() as f32))
                .w(px((w as f32 - 1.0).max(2.0)))
                .rounded(px(2.))
                .bg(color)
        });
        div()
            .flex_none()
            .h(px(STRIP_H))
            .flex()
            .map(|d| {
                if video {
                    d.border_b_1()
                } else {
                    d.border_t_1()
                }
            })
            .border_color(theme.border)
            .bg(if lit { theme.accent_soft } else { theme.bar })
            .child(
                div()
                    .w(px(self.track_header_width()))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_size(px(TEXT_TINY))
                    .text_color(if lit {
                        theme.accent_text
                    } else {
                        theme.text_muted
                    })
                    .child(if video {
                        "New video track"
                    } else {
                        "New audio track"
                    }),
            )
            .child(div().w(px(1.)).h_full().flex_none().bg(theme.border))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .overflow_hidden()
                    .children(clips),
            )
    }

    /// The strips for new tracks, above and below the lanes, while something that can go on one
    /// is held.
    pub(super) fn new_track_strips(&self, theme: &Theme) -> (Option<Div>, Option<Div>) {
        match self.held_media() {
            Some(drag) => self.media_strips(drag, theme),
            None => (self.tool_strip(theme), None),
        }
    }

    /// The button that held something was let go: where that was counts, not the last place it
    /// was seen over. Outside the window that is nowhere.
    fn held_released(&mut self, e: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.timeline_drag_move(e.position, e.modifiers, cx);
        self.root_mouse_up(e, window, cx);
    }

    /// Over the whole window while something is held: the pointer says whether a drop there
    /// does something, and nothing else lights up under it. The wheel still scrolls the
    /// timeline.
    pub(crate) fn render_held(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (cursor, name) = self
            .render_held_tool(theme, window)
            .or_else(|| self.render_held_media(theme, window))?;
        // The window's own events: an element hears of none while the pointer is outside the
        // window, nor of the button after a key until the pointer moves.
        let moved = cx.listener(Self::root_mouse_move);
        let released = cx.listener(Self::held_released);
        let pointer = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if phase.capture() {
                        moved(e, window, cx);
                    }
                });
                window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                    if phase.capture() && e.button == MouseButton::Left {
                        released(e, window, cx);
                    }
                });
            },
        );
        Some(
            div()
                .id("held")
                .absolute()
                .inset_0()
                .block_mouse_except_scroll()
                .cursor(cursor)
                .child(pointer.absolute().size_0())
                .children(name)
                .into_any_element(),
        )
    }
}

/// What is held, by name, next to the pointer `at`, with a line about where it goes or why not.
/// One that `wraps` may be long.
pub(super) fn name_at(
    at: Point<Pixels>,
    glyph: Icon,
    name: impl Into<SharedString>,
    note: Option<SharedString>,
    wraps: bool,
    theme: &Theme,
    window: &Window,
) -> Div {
    let size = window.viewport_size();
    let room = if wraps { NOTE_ROOM } else { NAME_ROOM };
    let left = (at.x + px(NAME_AT.0)).min(size.width - px(room.0));
    let top = (at.y + px(NAME_AT.1)).min(size.height - px(room.1));
    div()
        .absolute()
        .left(left)
        .top(top)
        .max_w(px(NAME_W))
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded(px(4.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.bar)
        .shadow_md()
        .child(icon(glyph, 14., theme.text_muted).flex_none())
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(TEXT_SMALL))
                        .truncate()
                        .child(name.into()),
                )
                .children(note.map(|note| {
                    div()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.text_dim)
                        .when(!wraps, |d| d.whitespace_nowrap())
                        .child(note)
                })),
        )
}

/// The pointer over a place that takes what is held, one that doesn't, or `away` from any.
pub(super) fn drop_cursor(away: bool, lands: bool) -> CursorStyle {
    match (away, lands) {
        (true, _) => CursorStyle::ClosedHand,
        (false, true) => CursorStyle::DragCopy,
        (false, false) => CursorStyle::OperationNotAllowed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timeline_scrolls_at_its_edges_only() {
        assert_eq!(into_edge(28.0, 1000.0), 0.0);
        assert_eq!(into_edge(500.0, 1000.0), 0.0);
        assert_eq!(into_edge(972.0, 1000.0), 0.0);
        assert_eq!(into_edge(8.0, 1000.0), -20.0);
        assert_eq!(into_edge(982.0, 1000.0), 10.0);
        assert_eq!(into_edge(0.0, 1000.0), -28.0);
        assert_eq!(into_edge(-80.0, 1000.0), 0.0, "over the track headers");
        // Narrow lanes keep a middle.
        assert_eq!(into_edge(20.0, 40.0), 0.0);
    }
}
