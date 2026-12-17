//! The multitrack timeline: ruler, track headers, clips, playhead, zoom, scroll and drags.
//!
//! A drag shows a preview while the mouse moves and applies exactly one edit when it ends, so
//! every drag is one undo step. All positions coming from the mouse are snapped to frames.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use fc_core::{ClipId, MediaId, Rounding, Time, TrackId};
use fc_timeline::{Edge, Edit, TrackFlags, TrackKind};
use gpui::{
    Bounds, Context, CursorStyle, FontWeight, Hsla, ImageSource, IntoElement, Modifiers,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, RenderImage, ScrollDelta,
    ScrollEvent, Styled, TextAlign, TextRun, Window, canvas, div, fill, img, point, prelude::*, px,
    size,
};

use crate::commands;
use crate::icons::Icon;
use crate::library::{HeadKey, Library};
use crate::theme::{Theme, mono_font};
use crate::timecode::{ruler_label, timecode};
use crate::timescale::{TimeScale, snap_range, snap_to, snap_to_frame};
use crate::ui::menu::{MenuItem, MenuRow};
use crate::ui::{
    HEADER, TEXT_SMALL, TEXT_TINY, TEXT_XS, action_tooltip, fit_name, header_note, header_title,
    icon_button, icon_toggle, keycap, panel_header, separator, tooltip,
};
use crate::workspace::{ViewerMode, Workspace};

pub const RULER_H: f32 = 26.0;
/// Track heights when the panel is small. Tracks grow together to fill a taller panel, up to
/// `ROW_FILL_MAX` times these; the panel is never taller than that.
pub const VIDEO_ROW: f32 = 44.0;
pub const AUDIO_ROW: f32 = 34.0;
const ROW_FILL_MAX: f32 = 1.8;
pub const HEADER_W: f32 = 116.0;
/// Clip label strip.
const LABEL_H: f32 = 16.0;
/// Average glyph width of the clip label font, for choosing a label that fits.
const LABEL_CHAR_W: f64 = 6.2;
const EDGE_GRAB: f32 = 6.0;
/// Snap distance in pixels.
const SNAP_PX: f64 = 8.0;
/// A press turns into a move after this many pixels.
const DRAG_START_PX: f32 = 3.0;

#[derive(Debug, Clone)]
pub enum TimelineDrag {
    /// Scrubbing the playhead on the ruler.
    Playhead,
    Move {
        clip: ClipId,
        start: Point<Pixels>,
        orig_start: Time,
        delta: Time,
        track: TrackId,
        target: TrackId,
        /// The clip and, with linked selection, its partners.
        moving: Vec<ClipId>,
        active: bool,
    },
    Trim {
        clip: ClipId,
        edge: Edge,
        start_x: Pixels,
        delta: Time,
        moving: Vec<ClipId>,
    },
}

/// Where a clip is drawn while a drag previews a change.
#[derive(Debug, Clone, Copy)]
struct Placement {
    track: TrackId,
    start: Time,
    duration: Time,
}

/// What a video clip shows at its head.
#[derive(Clone)]
pub(crate) enum Head {
    None,
    Image(Arc<RenderImage>),
    /// Asked for: the slot promotes the request once it is on screen.
    Pending(HeadKey),
    /// The media's poster, asked for by the media browser.
    PendingPoster(MediaId),
}

impl Head {
    /// For a pending picture: a canvas filling its slot that moves the request to the front
    /// of the thumbnailer's queue once the slot is on screen (as media browser slots do).
    pub(crate) fn promoter(&self, library: &Library) -> Option<gpui::Canvas<()>> {
        let promote: Box<dyn Fn()> = match *self {
            Head::Pending(key) => {
                let queue = library.head_frames().clone();
                Box::new(move || queue.on_screen(key))
            }
            Head::PendingPoster(media) => {
                let queue = library.thumbnails().clone();
                Box::new(move || queue.on_screen(media))
            }
            Head::None | Head::Image(_) => return None,
        };
        Some(canvas(
            move |b, window, _| {
                if b.intersects(&window.content_mask().bounds) {
                    promote();
                }
            },
            |_, _, _, _| {},
        ))
    }
}

impl Workspace {
    /// What a clip of `media` starting at source time `source_in` shows at its head (see
    /// [`Workspace::head_frame`]).
    pub(crate) fn head(&mut self, media: MediaId, source_in: Time) -> Head {
        if let Some(image) = self.head_frame(media, source_in, true) {
            return Head::Image(image);
        }
        if source_in <= Time::ZERO {
            if self.library.thumbnails().is_pending(media) {
                return Head::PendingPoster(media);
            }
        } else if self.library.head_frames().is_pending((media, source_in)) {
            return Head::Pending((media, source_in));
        }
        Head::None
    }
}

/// A clip's box in its lane, in whole pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ClipBox {
    left: f32,
    width: f32,
    height: f32,
    /// The picture at the clip's head, when there is room for one: width and height.
    thumb: Option<(f32, f32)>,
}

/// The box of a clip from `start` lasting `duration` in a lane `lanes_w` pixels wide with rows
/// `row_h` tall, or `None` when it is off screen. One pixel of lane shows between clips that
/// touch, so every cut is visible.
fn clip_box(
    scale: &TimeScale,
    start: Time,
    duration: Time,
    kind: TrackKind,
    lanes_w: f64,
    row_h: f32,
) -> Option<ClipBox> {
    let x = scale.x_of(start);
    let w = scale.width_of(duration);
    if x + w < -2.0 || x > lanes_w + 2.0 {
        return None;
    }
    let left = x.max(-4.0).round();
    let right = (x + w).min(lanes_w + 4.0).round() - 1.0;
    let width = (right - left).max(1.0) as f32;
    let height = row_h - 6.0;
    let thumb_h = height - LABEL_H - 3.0;
    let thumb_w = (thumb_h * 16.0 / 9.0).round();
    let thumb = (kind == TrackKind::Video && thumb_h >= 26.0 && width > thumb_w + 12.0)
        .then_some((thumb_w, thumb_h));
    Some(ClipBox {
        left: left as f32,
        width,
        height,
        thumb,
    })
}

impl Workspace {
    /// Tracks top to bottom: highest video track first, then A1, A2...
    fn rows(&self) -> Vec<(TrackId, TrackKind, f32)> {
        let seq = self.sequence();
        let fill = self.tl.row_fill;
        let video: Vec<_> = seq.tracks_of(TrackKind::Video).collect();
        video
            .into_iter()
            .rev()
            .map(|t| (t.id(), t.kind(), (VIDEO_ROW * fill).floor()))
            .chain(
                seq.tracks_of(TrackKind::Audio)
                    .map(|t| (t.id(), t.kind(), (AUDIO_ROW * fill).floor())),
            )
            .collect()
    }

    /// Height of all tracks at their base size.
    fn base_rows_height(&self) -> f32 {
        let seq = self.sequence();
        seq.tracks_of(TrackKind::Video).count() as f32 * VIDEO_ROW
            + seq.tracks_of(TrackKind::Audio).count() as f32 * AUDIO_ROW
    }

    /// How much taller than their base height tracks are drawn so they fill `lanes_h`.
    fn row_fill_for(&self, lanes_h: f32) -> f32 {
        let base = self.base_rows_height();
        if base <= 0.0 {
            return 1.0;
        }
        // Rows are rounded down to whole pixels, so they never overflow.
        (lanes_h / base).clamp(1.0, ROW_FILL_MAX)
    }

    /// The tallest the timeline panel gets: its tracks at their largest. A taller panel would
    /// only show empty lanes, so the viewer keeps that room.
    pub fn timeline_max_height(&self) -> f32 {
        HEADER + RULER_H + 2.0 + (self.base_rows_height() * ROW_FILL_MAX).ceil()
    }

    /// The timeline's height on screen when the user chose `wanted`: never taller than its
    /// tracks need, and on the Color page, where the shot strip leads, at its compact size.
    pub fn timeline_shown_height(&self, wanted: f32) -> f32 {
        let max = if self.page == crate::workspace::Page::Color {
            HEADER + RULER_H + 2.0 + self.base_rows_height().ceil()
        } else {
            self.timeline_max_height()
        };
        wanted.min(max).max(crate::settings::MIN_TIMELINE)
    }

    fn row_at_y(&self, y: Pixels) -> Option<(TrackId, TrackKind)> {
        let lanes = self.tl.lanes.get();
        let mut top = f32::from(lanes.origin.y);
        let y = f32::from(y);
        for (id, kind, h) in self.rows() {
            if y >= top && y < top + h {
                return Some((id, kind));
            }
            top += h;
        }
        None
    }

    fn lanes_x(&self, x: Pixels) -> f64 {
        f64::from(f32::from(x - self.tl.lanes.get().origin.x))
    }

    fn snap_threshold(&self) -> Time {
        let rate = self.rate();
        let frames = (SNAP_PX / self.tl.scale.px_per_frame).ceil().max(1.0) as i64;
        rate.time_of_frame(frames)
    }

    /// Edges of clips not in `except`, plus the playhead and zero.
    fn snap_targets(&self, except: &[ClipId]) -> Vec<Time> {
        let mut v: Vec<Time> = self
            .sequence()
            .tracks()
            .flat_map(|t| t.clips())
            .filter(|c| !except.contains(&c.id))
            .flat_map(|c| [c.timeline_start, c.timeline_end()])
            .collect();
        v.push(self.playhead);
        v.push(Time::ZERO);
        v
    }

    fn playhead_to_x(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let t = self.tl.scale.time_at_x(self.lanes_x(x), Rounding::Down);
        self.seek_timeline(t, cx);
    }

    fn start_clip_drag(&mut self, clip: ClipId, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let seq = self.sequence();
        let (Some(c), Some(track)) = (seq.clip(clip), seq.track_of(clip)) else {
            return;
        };
        if track.flags().locked {
            return;
        }
        let toggle = e.modifiers.shift || e.modifiers.control || e.modifiers.platform;
        let moving = if self.tl.linked {
            seq.linked(clip)
        } else {
            vec![clip]
        };
        let (orig_start, track_id) = (c.timeline_start, track.id());
        self.select_clip(clip, toggle, cx);
        if !toggle {
            self.tl.drag = Some(TimelineDrag::Move {
                clip,
                start: e.position,
                orig_start,
                delta: Time::ZERO,
                track: track_id,
                target: track_id,
                moving,
                active: false,
            });
        }
    }

    /// Right-click on a clip: selects it (keeping a selection it is part of) and offers what
    /// can be done to the selection. Each row is a command with its key.
    fn clip_menu(
        &mut self,
        clip: ClipId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_clip(clip, false, cx);
        let mac = self.is_mac(cx);
        let row = |label: &'static str, cmd| MenuRow::Item(MenuItem::command(label, cmd, mac));
        let rows = vec![
            row(
                "Split at playhead",
                commands::command_for::<commands::SplitAtPlayhead>(),
            ),
            row(
                "Delete (leave gap)",
                commands::command_for::<commands::DeleteSelection>(),
            ),
            row(
                "Ripple delete",
                commands::command_for::<commands::RippleDelete>(),
            ),
            MenuRow::Separator,
            row(
                "Select all clips",
                commands::command_for::<commands::SelectAll>(),
            ),
        ];
        self.open_menu(rows, at, window, cx);
    }

    fn start_trim(&mut self, clip: ClipId, edge: Edge, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let seq = self.sequence();
        if seq.track_of(clip).is_none_or(|t| t.flags().locked) {
            return;
        }
        let moving = if self.tl.linked {
            seq.linked(clip)
        } else {
            vec![clip]
        };
        self.select_clip(clip, false, cx);
        self.tl.drag = Some(TimelineDrag::Trim {
            clip,
            edge,
            start_x: e.position.x,
            delta: Time::ZERO,
            moving,
        });
    }

    pub fn timeline_drag_move(
        &mut self,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.tl.drag.clone() else {
            return;
        };
        let rate = self.rate();
        let scale = self.tl.scale;
        // Alt (Option) turns snapping off for one drag, as in most editors.
        let snapping = self.tl.snapping && !modifiers.alt;
        match drag {
            TimelineDrag::Playhead => self.playhead_to_x(pos.x, cx),
            TimelineDrag::Move {
                clip,
                start,
                orig_start,
                track,
                target,
                moving,
                active,
                ..
            } => {
                let d = pos - start;
                if !active
                    && f32::from(d.x).abs() < DRAG_START_PX
                    && f32::from(d.y).abs() < DRAG_START_PX
                {
                    return;
                }
                let seq = self.sequence();
                let Some(c) = seq.clip(clip) else { return };
                let earliest = moving
                    .iter()
                    .filter_map(|id| seq.clip(*id))
                    .map(|c| c.timeline_start)
                    .min()
                    .unwrap_or(orig_start);
                let frames = scale.frames_for_dx(f64::from(f32::from(d.x)));
                let mut new_start = orig_start + rate.time_of_frame(frames);
                if snapping {
                    let targets = self.snap_targets(&moving);
                    new_start = snap_range(new_start, c.duration, &targets, self.snap_threshold());
                    new_start = snap_to_frame(new_start, rate, Rounding::Nearest);
                }
                // Nothing that moves may start before zero.
                let min_delta = -(earliest - Time::ZERO);
                let delta = (new_start - orig_start).max(min_delta);
                let kind = seq.track(track).map(|t| t.kind());
                let new_target = match self.row_at_y(pos.y) {
                    Some((id, k))
                        if Some(k) == kind && !seq.track(id).is_some_and(|t| t.flags().locked) =>
                    {
                        id
                    }
                    _ => target,
                };
                if let Some(TimelineDrag::Move {
                    delta: dl,
                    target: tg,
                    active: ac,
                    ..
                }) = &mut self.tl.drag
                {
                    *dl = delta;
                    *tg = new_target;
                    *ac = true;
                }
                cx.notify();
            }
            TimelineDrag::Trim {
                clip,
                edge,
                start_x,
                moving,
                ..
            } => {
                let seq = self.sequence();
                let (Some(c), Some(t)) = (seq.clip(clip), seq.track_of(clip)) else {
                    return;
                };
                let frames = scale.frames_for_dx(f64::from(f32::from(pos.x - start_x)));
                let mut delta = rate.time_of_frame(frames);
                let one = rate.frame_duration();
                let idx = t.clips().iter().position(|x| x.id == clip).unwrap_or(0);
                let media_len = self.project.media_ref(c.media).and_then(|m| m.duration);
                let speed = c.speed;
                let as_frames_down = |time: Time| {
                    rate.time_of_frame(rate.frame_at(time.max(Time::ZERO), Rounding::Down))
                };
                match edge {
                    Edge::In => {
                        let mut edge_t = c.timeline_start + delta;
                        if snapping {
                            let targets = self.snap_targets(&moving);
                            edge_t = snap_to(edge_t, &targets, self.snap_threshold()).0;
                            delta =
                                snap_to_frame(edge_t, rate, Rounding::Nearest) - c.timeline_start;
                        }
                        let prev_end = idx
                            .checked_sub(1)
                            .map_or(Time::ZERO, |i| t.clips()[i].timeline_end());
                        // Source available before the in point, in timeline time.
                        let head = Time::from_seconds(c.source_in.seconds() / speed);
                        let max_ext = as_frames_down((c.timeline_start - prev_end).min(head));
                        delta = delta.max(-max_ext).min(c.duration - one);
                    }
                    Edge::Out => {
                        let mut edge_t = c.timeline_end() + delta;
                        if snapping {
                            let targets = self.snap_targets(&moving);
                            edge_t = snap_to(edge_t, &targets, self.snap_threshold()).0;
                            delta =
                                snap_to_frame(edge_t, rate, Rounding::Nearest) - c.timeline_end();
                        }
                        let next_start = t.clips().get(idx + 1).map(|n| n.timeline_start);
                        let mut max_ext = next_start.map(|n| n - c.timeline_end());
                        if let Some(len) = media_len {
                            let tail = Time::from_seconds((len - c.source_out()).seconds() / speed);
                            max_ext = Some(max_ext.map_or(tail, |m| m.min(tail)));
                        }
                        if let Some(m) = max_ext {
                            delta = delta.min(as_frames_down(m));
                        }
                        delta = delta.max(-(c.duration - one));
                    }
                }
                if let Some(TimelineDrag::Trim { delta: dl, .. }) = &mut self.tl.drag {
                    *dl = delta;
                }
                cx.notify();
            }
        }
    }

    pub fn timeline_drag_end(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.tl.drag.take() else {
            return;
        };
        let with_linked = self.tl.linked;
        match drag {
            TimelineDrag::Playhead => {}
            TimelineDrag::Move {
                clip,
                orig_start,
                delta,
                track,
                target,
                active,
                ..
            } => {
                if active && (delta != Time::ZERO || target != track) {
                    self.apply_edit(
                        Edit::Move {
                            clip,
                            to: orig_start + delta,
                            track: (target != track).then_some(target),
                            with_linked,
                        },
                        cx,
                    );
                }
            }
            TimelineDrag::Trim {
                clip, edge, delta, ..
            } => {
                if delta != Time::ZERO {
                    self.apply_edit(
                        Edit::Trim {
                            clip,
                            edge,
                            delta,
                            with_linked,
                        },
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    /// Clips whose drawn position differs from the project because of a drag.
    fn drag_placements(&self) -> HashMap<ClipId, Placement> {
        let mut out = HashMap::new();
        let seq = self.sequence();
        match &self.tl.drag {
            Some(TimelineDrag::Move {
                clip,
                delta,
                target,
                moving,
                active: true,
                ..
            }) => {
                for id in moving {
                    if let (Some(c), Some(t)) = (seq.clip(*id), seq.track_of(*id)) {
                        out.insert(
                            *id,
                            Placement {
                                track: if id == clip { *target } else { t.id() },
                                start: c.timeline_start + *delta,
                                duration: c.duration,
                            },
                        );
                    }
                }
            }
            Some(TimelineDrag::Trim {
                edge,
                delta,
                moving,
                ..
            }) => {
                for id in moving {
                    if let (Some(c), Some(t)) = (seq.clip(*id), seq.track_of(*id)) {
                        let (start, duration) = match edge {
                            Edge::In => (c.timeline_start + *delta, c.duration - *delta),
                            Edge::Out => (c.timeline_start, c.duration + *delta),
                        };
                        out.insert(
                            *id,
                            Placement {
                                track: t.id(),
                                start,
                                duration,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn timeline_scroll(&mut self, e: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (dx, dy) = match e.delta {
            ScrollDelta::Pixels(p) => (f64::from(f32::from(p.x)), f64::from(f32::from(p.y))),
            ScrollDelta::Lines(l) => (f64::from(l.x) * 40.0, f64::from(l.y) * 40.0),
        };
        if e.modifiers.control || e.modifiers.platform {
            let anchor = self.lanes_x(e.position.x);
            self.tl.scale.zoom_around((dy * 0.004).exp(), anchor);
        } else {
            let d = if dx.abs() > dy.abs() { -dx } else { -dy };
            self.tl.scale.scroll_by_px(d);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn render_track_header(
        &self,
        track: TrackId,
        kind: TrackKind,
        height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let flags = self
            .sequence()
            .track(track)
            .map(|t| t.flags())
            .unwrap_or_default();
        let label = self.track_label(track);
        let flag_button = move |id: &'static str,
                                glyph: Icon,
                                on: bool,
                                tip: &'static str,
                                set: fn(&mut TrackFlags),
                                theme: &Theme,
                                cx: &mut Context<Self>| {
            icon_toggle((id, track.0), glyph, on, theme)
                .size(px(22.))
                .tooltip(tooltip(tip, None))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut f = flags;
                    set(&mut f);
                    this.set_track_flags(track, f, cx);
                }))
        };
        let (mute_glyph, mute_tip) = match (kind, flags.muted) {
            (TrackKind::Video, false) => (Icon::Eye, "Hide track"),
            (TrackKind::Video, true) => (Icon::EyeOff, "Show track"),
            (TrackKind::Audio, false) => (Icon::Speaker, "Mute track"),
            (TrackKind::Audio, true) => (Icon::SpeakerOff, "Unmute track"),
        };
        // Solo is an audio habit; a video track shows it only while it is on, to turn it off.
        let solo = kind == TrackKind::Audio || flags.solo;
        div()
            .h(px(height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(1.))
            .pl_3()
            .pr_1()
            .border_b_1()
            .border_color(theme.border_soft)
            .bg(theme.panel)
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(TEXT_SMALL))
                    .text_color(theme.text_muted)
                    .child(label),
            )
            .child(flag_button(
                "lock",
                Icon::Lock,
                flags.locked,
                if flags.locked {
                    "Unlock track"
                } else {
                    "Lock track"
                },
                |f| f.locked = !f.locked,
                theme,
                cx,
            ))
            .child(flag_button(
                "mute",
                mute_glyph,
                flags.muted,
                mute_tip,
                |f| f.muted = !f.muted,
                theme,
                cx,
            ))
            .when(solo, |d| {
                d.child(flag_button(
                    "solo",
                    Icon::Headphones,
                    flags.solo,
                    "Solo track",
                    |f| f.solo = !f.solo,
                    theme,
                    cx,
                ))
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_clip(
        &self,
        clip: ClipId,
        placement: Placement,
        kind: TrackKind,
        row_h: f32,
        width: f64,
        head: Head,
        ghost_origin: bool,
        dimmed: bool,
        locked: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let b = clip_box(
            &self.tl.scale,
            placement.start,
            placement.duration,
            kind,
            width,
            row_h,
        )?;
        let w = f64::from(b.width);
        let (left, clip_w, clip_h) = (b.left, b.width, b.height);
        let selected = self.selection.contains_clip(clip);
        let generator = self.sequence().clip(clip).is_some_and(|c| c.is_generator());
        let color = match (kind, generator, selected) {
            (TrackKind::Video, true, false) => theme.clip_title,
            (TrackKind::Video, true, true) => theme.clip_title_selected,
            (TrackKind::Video, false, false) => theme.clip_video,
            (TrackKind::Video, false, true) => theme.clip_video_selected,
            (TrackKind::Audio, _, false) => theme.clip_audio,
            (TrackKind::Audio, _, true) => theme.clip_audio_selected,
        };
        let name = self
            .sequence()
            .clip(clip)
            .map(|c| self.clip_name(c))
            .unwrap_or_default();
        let label = fit_name(&name, f64::from(clip_w) - 10.0, LABEL_CHAR_W);
        let mut el = div()
            .absolute()
            .left(px(left))
            .top(px(3.))
            .h(px(clip_h))
            .w(px(clip_w))
            .bg(color)
            .border_1()
            .border_color(if selected { theme.accent } else { color })
            .when(!selected && !locked && !ghost_origin, |d| {
                let outline = theme.overlay_line;
                d.hover(move |s| s.border_color(outline))
            })
            .rounded(px(3.))
            .overflow_hidden()
            .when(ghost_origin, |d| d.opacity(0.3))
            .when(dimmed && !ghost_origin, |d| d.opacity(0.45))
            .when_some(label, |d, label| {
                d.child(
                    div()
                        .h(px(LABEL_H))
                        .px_1p5()
                        .flex()
                        .items_center()
                        .text_size(px(TEXT_XS))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.clip_text)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(label),
                        ),
                )
            })
            // The frame at the clip's in point, at the head of video clips with room for it.
            .when_some(b.thumb, |d, (thumb_w, thumb_h)| {
                let slot = div()
                    .absolute()
                    .left(px(1.))
                    .top(px(LABEL_H))
                    .w(px(thumb_w))
                    .h(px(thumb_h))
                    .rounded(px(2.))
                    .overflow_hidden();
                match &head {
                    Head::Image(image) => {
                        d.child(slot.child(img(ImageSource::Render(image.clone())).size_full()))
                    }
                    // On its way: rendered first once the slot is on screen.
                    pending => match pending.promoter(&self.library) {
                        Some(promote) => d.child(slot.child(promote.size_full())),
                        None => d,
                    },
                }
            });
        if kind == TrackKind::Audio && w > 24.0 {
            // A quiet center line until waveforms arrive from the audio crate.
            el = el.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(LABEL_H + (clip_h - LABEL_H) * 0.5 - 1.0))
                    .h(px(1.))
                    .bg(theme.clip_audio_wave.opacity(0.55)),
            );
        }
        if !locked && !ghost_origin {
            el = el
                .cursor(CursorStyle::PointingHand)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                        this.start_clip_drag(clip, e, cx);
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                        this.clip_menu(clip, e.position, window, cx);
                        cx.stop_propagation();
                    }),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(EDGE_GRAB))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                this.start_trim(clip, Edge::In, e, cx);
                                cx.stop_propagation();
                            }),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .right_0()
                        .top_0()
                        .bottom_0()
                        .w(px(EDGE_GRAB))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                this.start_trim(clip, Edge::Out, e, cx);
                                cx.stop_propagation();
                            }),
                        ),
                );
        }
        Some(el.into_any_element())
    }

    pub fn render_timeline(
        &mut self,
        theme: &Theme,
        height: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        // The timeline spans the window, so its track area width is known before layout.
        let width = (f32::from(window.viewport_size().width) - HEADER_W - 1.0).max(0.0) as f64;
        if !self.tl.fitted && width > 0.0 {
            let d = self.sequence().duration();
            self.tl.scale.fit(d, width);
            self.tl.fitted = true;
        }
        // Tracks grow to fill the panel, so a short sequence leaves no empty band below.
        self.tl.row_fill = self.row_fill_for(height - HEADER - RULER_H - 1.0);
        let scale = self.tl.scale;
        let rate = self.rate();
        let rows = self.rows();
        let placements = self.drag_placements();
        let playhead_tc = timecode(self.playhead, rate);
        let seq = self.sequence();
        let clip_count: usize = seq.tracks().map(|t| t.clips().len()).sum();
        let shots = seq
            .tracks_of(TrackKind::Video)
            .next()
            .map_or(0, |t| t.clips().len());
        let seq_duration = seq.duration();
        // The frame at the in point of each video clip on screen with room to show it.
        let wanted: Vec<(ClipId, MediaId, Time)> = rows
            .iter()
            .filter(|r| r.1 == TrackKind::Video)
            .filter_map(|&(id, kind, h)| Some((seq.track(id)?, kind, h)))
            .flat_map(|(t, kind, h)| {
                t.clips().iter().filter_map(move |c| {
                    clip_box(&scale, c.timeline_start, c.duration, kind, width, h)?.thumb?;
                    Some((c.id, c.media, c.source_in))
                })
            })
            .collect();
        let heads: HashMap<ClipId, Head> = wanted
            .into_iter()
            .map(|(id, media, source_in)| (id, self.head(media, source_in)))
            .collect();
        // A trim at the head changes the in point: its preview shows no frame until it lands.
        let head_trim = matches!(
            self.tl.drag,
            Some(TimelineDrag::Trim { edge: Edge::In, .. })
        );

        // Track headers.
        let headers = rows
            .iter()
            .map(|&(id, kind, h)| {
                self.render_track_header(id, kind, h, theme, cx)
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        // Lanes with clips.
        let mut lanes = Vec::new();
        for &(track_id, kind, h) in &rows {
            let Some(track) = self.sequence().track(track_id) else {
                continue;
            };
            let flags = track.flags();
            let mut clips: Vec<gpui::AnyElement> = Vec::new();
            for c in track.clips() {
                let moved = placements.contains_key(&c.id);
                let p = Placement {
                    track: track_id,
                    start: c.timeline_start,
                    duration: c.duration,
                };
                let ghost_origin = moved && matches!(self.tl.drag, Some(TimelineDrag::Move { .. }));
                if moved && !ghost_origin {
                    continue; // trims draw only the preview
                }
                clips.extend(self.render_clip(
                    c.id,
                    p,
                    kind,
                    h,
                    width,
                    heads.get(&c.id).cloned().unwrap_or(Head::None),
                    ghost_origin,
                    flags.muted,
                    flags.locked,
                    theme,
                    cx,
                ));
            }
            // Previews of dragged clips that land on this track.
            for (&id, p) in &placements {
                if p.track == track_id {
                    // A moved clip keeps its frame (looked up by its in point, which a move
                    // does not change); requests wait for the drop.
                    let head = match self.sequence().clip(id) {
                        Some(c) if !head_trim => self
                            .head_frame(c.media, c.source_in, false)
                            .map_or(Head::None, Head::Image),
                        _ => Head::None,
                    };
                    clips.extend(self.render_clip(
                        id,
                        *p,
                        kind,
                        h,
                        width,
                        head,
                        false,
                        flags.muted,
                        true,
                        theme,
                        cx,
                    ));
                }
            }
            lanes.push(
                div()
                    .h(px(h))
                    .flex_none()
                    .relative()
                    .border_b_1()
                    .border_color(theme.border_soft)
                    .bg(theme.sunken)
                    .children(clips)
                    .when(flags.locked, |d| {
                        d.child(div().absolute().size_full().bg(theme.track_off))
                    })
                    .into_any_element(),
            );
        }

        // Ruler: ticks and labels painted directly.
        let ruler_colors = (theme.text_dim, theme.text_muted, theme.border);
        let ruler = canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| paint_ruler(bounds, scale, ruler_colors, window, cx),
        )
        .size_full();
        let marks = self.timeline_marks;
        let mark_band = match (marks.mark_in, marks.mark_out) {
            (None, None) => None,
            (i, o) => {
                let x0 = i.map_or(0.0, |t| scale.x_of(t)).max(0.0);
                let x1 = o.map_or(width, |t| scale.x_of(t)).min(width);
                (x1 > x0).then(|| {
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(x0 as f32))
                        .w(px((x1 - x0) as f32))
                        .bg(theme.accent_soft)
                        .border_x_1()
                        .border_color(theme.accent)
                })
            }
        };
        let ruler = div()
            .id("ruler")
            .h(px(RULER_H))
            .flex_none()
            .relative()
            .bg(theme.bar)
            .border_b_1()
            .border_color(theme.border)
            .cursor(CursorStyle::ResizeLeftRight)
            .children(mark_band)
            .child(ruler)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, cx| {
                    this.set_viewer_mode(ViewerMode::Timeline, cx);
                    this.tl.drag = Some(TimelineDrag::Playhead);
                    this.playhead_to_x(e.position.x, cx);
                    cx.stop_propagation();
                }),
            );

        // An empty sequence says how to fill it.
        let empty_hint = (clip_count == 0).then(|| {
            let keys = |a: Option<&'static commands::Command>| {
                a.and_then(|c| commands::shortcut(c, mac))
                    .unwrap_or_default()
            };
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .gap_1p5()
                .text_size(px(TEXT_SMALL))
                .text_color(theme.text_dim)
                .child("Select a clip in Media, mark")
                .child(keycap(
                    keys(commands::command_for::<commands::MarkIn>()),
                    theme,
                ))
                .child(keycap(
                    keys(commands::command_for::<commands::MarkOut>()),
                    theme,
                ))
                .child("and press")
                .child(keycap(
                    keys(commands::command_for::<commands::AppendToTimeline>()),
                    theme,
                ))
                .child("to append it here")
        });

        let lanes_cell = Rc::clone(&self.tl.lanes);
        let lanes = div()
            .id("lanes")
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .bg(theme.app_bg)
            .child(
                canvas(move |bounds, _, _| lanes_cell.set(bounds), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .children(lanes)
            .children(empty_hint)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.set_viewer_mode(ViewerMode::Timeline, cx);
                    if this.selection.clear() {
                        cx.notify();
                    }
                }),
            );

        let x = scale.x_of(self.playhead);
        let playhead = (x >= -1.0 && x <= width + 1.0).then(|| {
            let x = (x as f32).round(); // whole pixels keep the 1 px line crisp
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(x - 5.0))
                .w(px(11.))
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .w(px(11.))
                        .h(px(9.))
                        .rounded_b(px(3.))
                        .bg(theme.accent),
                )
                .child(div().w(px(1.)).flex_1().bg(theme.accent))
        });

        let tracks_area = div()
            .id("tracks-area")
            .flex_1()
            .min_w_0()
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_scroll(cx.listener(Self::timeline_scroll))
            .child(ruler)
            .child(lanes)
            .children(playhead);

        let header_col = div()
            .w(px(HEADER_W))
            .flex_none()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(
                div()
                    .h(px(RULER_H))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .bg(theme.bar)
                    .border_b_1()
                    .border_color(theme.border)
                    .font(mono_font())
                    .text_size(px(TEXT_SMALL))
                    .text_color(theme.accent_text)
                    .child(playhead_tc),
            )
            .children(headers);

        let summary = if clip_count == 0 {
            "Empty".to_string()
        } else {
            format!(
                "{shots} {} \u{00b7} {}",
                if shots == 1 { "shot" } else { "shots" },
                timecode(seq_duration, rate)
            )
        };
        let header = panel_header(theme)
            .gap_1()
            .child(header_title("Timeline"))
            .child(div().w(px(6.)))
            .child(
                icon_button("tl-undo", Icon::Undo, theme)
                    .tooltip(action_tooltip::<commands::Undo>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.undo(w, cx))),
            )
            .child(
                icon_button("tl-redo", Icon::Redo, theme)
                    .tooltip(action_tooltip::<commands::Redo>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.redo(w, cx))),
            )
            .child(separator(theme))
            .child(
                icon_button("tl-split", Icon::Split, theme)
                    .tooltip(action_tooltip::<commands::SplitAtPlayhead>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.split_at_playhead(w, cx))),
            )
            .child(
                icon_button("tl-delete", Icon::Trash, theme)
                    .tooltip(action_tooltip::<commands::DeleteSelection>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.delete_selection(w, cx))),
            )
            .child(
                icon_button("tl-ripple", Icon::Ripple, theme)
                    .tooltip(action_tooltip::<commands::RippleDelete>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.ripple_delete(w, cx))),
            )
            .child(separator(theme))
            .child(
                icon_toggle("tl-snap", Icon::Magnet, self.tl.snapping, theme)
                    .tooltip(action_tooltip::<commands::ToggleSnapping>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_snapping(w, cx))),
            )
            .child(
                icon_toggle("tl-link", Icon::Link, self.tl.linked, theme)
                    .tooltip(action_tooltip::<commands::ToggleLinkedSelection>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_linked_selection(w, cx))),
            )
            .child(div().flex_1())
            .child(header_note(summary, theme).mr_2())
            .child(
                icon_button("tl-zoom-out", Icon::ZoomOut, theme)
                    .tooltip(action_tooltip::<commands::ZoomOut>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.zoom_out(w, cx))),
            )
            .child(
                icon_button("tl-zoom-in", Icon::ZoomIn, theme)
                    .tooltip(action_tooltip::<commands::ZoomIn>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.zoom_in(w, cx))),
            )
            .child(
                icon_button("tl-fit", Icon::Fit, theme)
                    .tooltip(action_tooltip::<commands::ZoomToFit>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.zoom_to_fit(w, cx))),
            );

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(header_col)
                    .child(div().w(px(1.)).h_full().flex_none().bg(theme.border))
                    .child(tracks_area),
            )
    }
}

fn paint_ruler(
    bounds: Bounds<Pixels>,
    scale: TimeScale,
    (minor_color, label_color, _border): (Hsla, Hsla, Hsla),
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let width = f64::from(f32::from(bounds.size.width));
    let (major, minor) = scale.ruler_steps(84.0);
    let first = (scale.scroll_frames / minor as f64).floor() as i64 * minor;
    let last = (scale.scroll_frames + width / scale.px_per_frame).ceil() as i64;
    let bottom = bounds.origin.y + bounds.size.height;
    let font = mono_font();
    let mut f = first.max(0);
    while f <= last {
        let x = ((f as f64 - scale.scroll_frames) * scale.px_per_frame).round();
        if x >= -1.0 {
            let is_major = f % major == 0;
            let h = if is_major { 8.0 } else { 4.0 };
            let origin = point(bounds.origin.x + px(x as f32), bottom - px(h));
            window.paint_quad(fill(
                Bounds {
                    origin,
                    size: size(px(1.), px(h)),
                },
                if is_major { label_color } else { minor_color },
            ));
            if is_major {
                let text: gpui::SharedString = ruler_label(f, scale.rate).into();
                let run = TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color: label_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = window
                    .text_system()
                    .shape_line(text, px(TEXT_TINY), &[run], None);
                let _ = line.paint(
                    point(
                        bounds.origin.x + px(x as f32 + 4.0),
                        bounds.origin.y + px(4.),
                    ),
                    px(12.),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        }
        f += minor;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;

    #[test]
    fn touching_clips_show_their_cut_and_heads_need_room() {
        let mut scale = TimeScale::new(FrameRate::FPS_24);
        scale.px_per_frame = 10.0; // one second is 240 px
        let s = Time::from_secs_int;
        let row = VIDEO_ROW * 1.8;
        let a = clip_box(&scale, s(0), s(1), TrackKind::Video, 2000.0, row).unwrap();
        let b = clip_box(&scale, s(1), s(1), TrackKind::Video, 2000.0, row).unwrap();
        // One pixel of lane between the two.
        assert_eq!(b.left - (a.left + a.width), 1.0);
        assert_eq!((a.left, a.width), (0.0, 239.0));
        // A tall video row has room for the frame at the head; audio and short rows do not.
        let (w, h) = a.thumb.unwrap();
        assert!(h >= 26.0 && w > h);
        assert!(
            clip_box(&scale, s(0), s(1), TrackKind::Audio, 2000.0, row)
                .unwrap()
                .thumb
                .is_none()
        );
        assert!(
            clip_box(&scale, s(0), s(1), TrackKind::Video, 2000.0, VIDEO_ROW)
                .unwrap()
                .thumb
                .is_none()
        );
        // Too narrow for its frame: the label alone.
        let narrow = FrameRate::FPS_24.time_of_frame(3);
        assert!(
            clip_box(&scale, s(0), narrow, TrackKind::Video, 2000.0, row)
                .unwrap()
                .thumb
                .is_none()
        );
        // Off screen to the right: nothing to draw.
        assert!(clip_box(&scale, s(10), s(1), TrackKind::Video, 2000.0, row).is_none());
    }
}
