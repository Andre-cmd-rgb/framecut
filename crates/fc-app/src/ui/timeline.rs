//! The multitrack timeline: ruler, track headers, clips, playhead, zoom, scroll and drags.
//!
//! A drag shows a preview while the mouse moves and applies exactly one edit when it ends, so
//! every drag is one undo step. All positions coming from the mouse are snapped to frames.

use std::collections::HashMap;
use std::rc::Rc;

use fc_core::{ClipId, Rounding, Time, TrackId};
use fc_timeline::{Edge, Edit, TrackFlags, TrackKind};
use gpui::{
    Bounds, Context, CursorStyle, FontWeight, Hsla, IntoElement, Modifiers, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, ScrollDelta, ScrollEvent, SharedString, Styled,
    TextAlign, TextRun, Window, canvas, div, fill, point, prelude::*, px, size,
};

use crate::commands;
use crate::theme::{Theme, mono_font};
use crate::timecode::{ruler_label, timecode};
use crate::timescale::{TimeScale, snap_range, snap_to, snap_to_frame};
use crate::ui::{action_tooltip, button, header_title, panel_header, toggle};
use crate::workspace::{ViewerMode, Workspace};

pub const RULER_H: f32 = 26.0;
pub const VIDEO_ROW: f32 = 48.0;
pub const AUDIO_ROW: f32 = 38.0;
pub const HEADER_W: f32 = 156.0;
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

impl Workspace {
    /// Tracks top to bottom: highest video track first, then A1, A2...
    fn rows(&self) -> Vec<(TrackId, TrackKind, f32)> {
        let seq = self.sequence();
        let video: Vec<_> = seq.tracks_of(TrackKind::Video).collect();
        video
            .into_iter()
            .rev()
            .map(|t| (t.id(), t.kind(), VIDEO_ROW))
            .chain(
                seq.tracks_of(TrackKind::Audio)
                    .map(|t| (t.id(), t.kind(), AUDIO_ROW)),
            )
            .collect()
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
        let name = match kind {
            TrackKind::Video => "Video",
            TrackKind::Audio => "Audio",
        };
        let flag_button = move |id: &'static str,
                                text: &'static str,
                                on: bool,
                                tip: &'static str,
                                set: fn(&mut TrackFlags),
                                theme: &Theme,
                                cx: &mut Context<Self>| {
            toggle((id, track.0), text, on, theme)
                .h(px(20.))
                .min_w(px(20.))
                .text_size(px(11.))
                .tooltip(crate::ui::tooltip(tip, None))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut f = flags;
                    set(&mut f);
                    this.set_track_flags(track, f, cx);
                }))
        };
        let mute_tip = match kind {
            TrackKind::Video => "Hide track",
            TrackKind::Audio => "Mute track",
        };
        div()
            .h(px(height))
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .pl_2()
            .pr_1()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.panel)
            .child(
                div()
                    .w(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.))
                    .text_color(theme.text_muted)
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.))
                    .text_color(theme.text_dim)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(name),
            )
            .child(flag_button(
                "lock",
                "L",
                flags.locked,
                "Lock track",
                |f| f.locked = !f.locked,
                theme,
                cx,
            ))
            .child(flag_button(
                "mute",
                "M",
                flags.muted,
                mute_tip,
                |f| f.muted = !f.muted,
                theme,
                cx,
            ))
            .child(flag_button(
                "solo",
                "S",
                flags.solo,
                "Solo track",
                |f| f.solo = !f.solo,
                theme,
                cx,
            ))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_clip(
        &self,
        clip: ClipId,
        placement: Placement,
        kind: TrackKind,
        row_h: f32,
        width: f64,
        ghost_origin: bool,
        dimmed: bool,
        locked: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let scale = self.tl.scale;
        let x = scale.x_of(placement.start);
        let w = scale.width_of(placement.duration);
        if x + w < -2.0 || x > width + 2.0 {
            return None;
        }
        let left = x.max(-4.0);
        let right = (x + w).min(width + 4.0);
        let selected = self.selection.contains(&clip);
        let color = match kind {
            TrackKind::Video => theme.clip_video,
            TrackKind::Audio => theme.clip_audio,
        };
        let name = self
            .sequence()
            .clip(clip)
            .map(|c| self.clip_name(c))
            .unwrap_or_default();
        let label_w = (right - left - 8.0).max(0.0);
        let rate = self.rate();
        let show_tc = kind == TrackKind::Video && label_w > 150.0;
        let tc = show_tc.then(|| timecode(placement.duration, rate));
        let mut el = div()
            .absolute()
            .left(px(left as f32))
            .top(px(2.))
            .h(px(row_h - 5.))
            .w(px((right - left).max(1.0) as f32))
            .bg(color)
            .border_1()
            .border_color(if selected { theme.accent } else { color })
            .rounded(px(2.))
            .overflow_hidden()
            .when(ghost_origin, |d| d.opacity(0.3))
            .when(dimmed && !ghost_origin, |d| d.opacity(0.5))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap_2()
                    .px_1p5()
                    .pt(px(1.))
                    .text_size(px(11.))
                    .text_color(theme.clip_text)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .when(label_w > 12.0, |d| {
                        d.child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(name),
                        )
                    })
                    .when_some(tc, |d, tc| {
                        d.child(div().flex_none().font(mono_font()).opacity(0.7).child(tc))
                    }),
            );
        if kind == TrackKind::Audio && w > 24.0 {
            // A quiet center line until waveforms arrive from the audio crate.
            el = el.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px((row_h - 5.0) * 0.62))
                    .h(px(1.))
                    .bg(theme.clip_audio_wave.opacity(0.6)),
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
        let scale = self.tl.scale;
        let rate = self.rate();
        let rows = self.rows();
        let placements = self.drag_placements();
        let playhead_tc = timecode(self.playhead, rate);
        let shots = self
            .sequence()
            .tracks_of(TrackKind::Video)
            .next()
            .map_or(0, |t| t.clips().len());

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
                    clips.extend(self.render_clip(
                        id,
                        *p,
                        kind,
                        h,
                        width,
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
                    .border_color(theme.border)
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
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.set_viewer_mode(ViewerMode::Timeline, cx);
                    if !this.selection.is_empty() {
                        this.selection.clear();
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
                .child(div().w(px(11.)).h(px(8.)).bg(theme.accent))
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
                    .px_2()
                    .bg(theme.bar)
                    .border_b_1()
                    .border_color(theme.border)
                    .font(mono_font())
                    .text_size(px(12.))
                    .text_color(theme.accent)
                    .child(playhead_tc),
            )
            .children(headers);

        let header = panel_header(theme)
            .child(header_title("Timeline"))
            .child(
                div()
                    .text_color(theme.text_dim)
                    .child(SharedString::from(self.sequence().name().to_string())),
            )
            .child(div().w(px(8.)))
            .child(
                button("tl-undo", "↶", theme)
                    .tooltip(action_tooltip::<commands::Undo>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.undo(w, cx))),
            )
            .child(
                button("tl-redo", "↷", theme)
                    .tooltip(action_tooltip::<commands::Redo>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.redo(w, cx))),
            )
            .child(
                button("tl-split", "Split", theme)
                    .tooltip(action_tooltip::<commands::SplitAtPlayhead>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.split_at_playhead(w, cx))),
            )
            .child(
                button("tl-delete", "Delete", theme)
                    .tooltip(action_tooltip::<commands::DeleteSelection>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.delete_selection(w, cx))),
            )
            .child(
                button("tl-ripple", "Ripple", theme)
                    .tooltip(action_tooltip::<commands::RippleDelete>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.ripple_delete(w, cx))),
            )
            .child(
                toggle("tl-snap", "Snap", self.tl.snapping, theme)
                    .tooltip(action_tooltip::<commands::ToggleSnapping>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_snapping(w, cx))),
            )
            .child(
                toggle("tl-link", "Link", self.tl.linked, theme)
                    .tooltip(action_tooltip::<commands::ToggleLinkedSelection>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_linked_selection(w, cx))),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_dim)
                    .child(format!("{shots} shots")),
            )
            .child(
                button("tl-zoom-out", "−", theme)
                    .tooltip(action_tooltip::<commands::ZoomOut>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.zoom_out(w, cx))),
            )
            .child(
                button("tl-zoom-in", "+", theme)
                    .tooltip(action_tooltip::<commands::ZoomIn>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.zoom_in(w, cx))),
            )
            .child(
                button("tl-fit", "Fit", theme)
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
        let x = (f as f64 - scale.scroll_frames) * scale.px_per_frame;
        if x >= -1.0 {
            let is_major = f % major == 0;
            let h = if is_major { 9.0 } else { 4.0 };
            let origin = point(bounds.origin.x + px(x as f32), bottom - px(h));
            window.paint_quad(fill(
                Bounds {
                    origin,
                    size: size(px(1.), px(h)),
                },
                if is_major { label_color } else { minor_color },
            ));
            if is_major {
                let text: SharedString = ruler_label(f, scale.rate).into();
                let run = TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color: label_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = window.text_system().shape_line(text, px(10.), &[run], None);
                let _ = line.paint(
                    point(
                        bounds.origin.x + px(x as f32 + 4.0),
                        bounds.origin.y + px(3.),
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
