//! The multitrack timeline: ruler, track headers, clips, playhead, zoom, scroll and drags.
//!
//! Drawn in two layers, so the playhead moves without redrawing a single clip:
//!
//! - The clip lanes and track headers are a cached panel (`ui/panel.rs`), rebuilt only when
//!   the sequence, the zoom, the scroll, the selection or a clip drag changes. Clips are kept
//!   per track in a [`LaneCache`], built once per change to the project with their names and
//!   short labels, so a rebuild finds the visible clips by binary search and touches nothing
//!   off screen.
//! - The ruler, the playhead and the timecode are drawn with the workspace on every frame,
//!   which is cheap.
//!
//! Scrubbing moves the playhead on the next frame and asks the engine for at most one frame
//! per drawn frame, the latest ([`Workspace::flush_seek`]). A clip drag shows a preview while
//! the mouse moves and applies exactly one edit when it ends, so every drag is one undo step.
//! All positions coming from the mouse are snapped to frames.

mod chips;
mod drag;
mod edge;
mod lanes;
mod marks;
mod paint;
mod transitions;

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_core::{ClipId, MediaId, Rounding, Time, TrackId};
use fc_timeline::{TrackFlags, TrackKind};
use gpui::{
    AnyElement, BorderStyle, Bounds, Context, Corners, CursorStyle, FontWeight, IntoElement,
    Modifiers, MouseButton, MouseDownEvent, ParentElement, PinchEvent, Pixels, Point, RenderImage,
    ScrollDelta, ScrollEvent, Styled, Window, canvas, div, fill, point, prelude::*, px, quad, size,
    transparent_black,
};

use crate::commands;
use crate::icons::Icon;
use crate::library::{HeadKey, Library};
use crate::stats;
use crate::theme::{Theme, mono_font};
use crate::timecode::timecode;
use crate::timescale::{snap_to, snap_to_frame};
use crate::ui::menu::{MenuItem, MenuRow};
use crate::ui::panel::{self, Panels};
use crate::ui::{
    HEADER, TEXT_SMALL, TEXT_XS, action_tooltip, header_note, header_title, icon_button,
    icon_toggle, keycap, panel_header, separator, tooltip,
};
use crate::workspace::{ViewerMode, Workspace};

use chips::{ChipColors, ChipLook, ChipPaint};
use drag::Placement;
pub use drag::{EditUi, TimelineDrag};
pub use lanes::LaneCache;
use lanes::{LaneClip, LaneTrack, visible, visible_transitions};
use paint::{
    ClipBox, ClipPaint, LaneColors, LanesPaint, Promote, RowPaint, Target, Zone, clip_box,
    paint_lanes, paint_ruler, prepaint_lanes,
};

pub const RULER_H: f32 = 26.0;
/// Track heights when the panel is small. Tracks grow together to fill a taller panel, up to
/// `ROW_FILL_MAX` times these; the panel is never taller than that.
pub const VIDEO_ROW: f32 = 44.0;
pub const AUDIO_ROW: f32 = 34.0;
const ROW_FILL_MAX: f32 = 1.8;
/// Track header width: ID, name and the track's buttons.
pub const HEADER_W: f32 = 164.0;
/// Clip label strip.
const LABEL_H: f32 = 16.0;
const EDGE_GRAB: f32 = 6.0;
/// Snap distance in pixels.
const SNAP_PX: f64 = 8.0;
/// A press turns into a move after this many pixels.
const DRAG_START_PX: f32 = 3.0;
/// Clips this far beyond the lanes' edges are built too, so a small scroll shows no gap.
const CULL_MARGIN_PX: f64 = 48.0;
/// While a scrub is held past the lanes' edge, the timeline scrolls this often.
const AUTOSCROLL_STEP: Duration = Duration::from_nanos(1_000_000_000 / 30);
/// Auto-scroll stops with the end of the sequence this far inside the lanes' right edge.
const AUTOSCROLL_END_PX: f64 = 48.0;
/// A wheel or a swipe scrolls until the end of the sequence is at this share of the lanes'
/// width from their left edge: room to see what follows the last clip, never an empty view.
const SCROLL_END_SHARE: f64 = 0.5;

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

/// The scroll offset that keeps `0..content` inside a view `view` tall.
fn clamp_scroll(scroll: f32, content: f32, view: f32) -> f32 {
    scroll.clamp(0.0, (content - view).max(0.0))
}

impl Workspace {
    /// Rebuilds the lane cache if the project or the media names changed since it was built.
    pub(crate) fn refresh_lane_cache(&mut self) {
        let key = (
            self.file.id(),
            self.file.generation(),
            self.seq,
            self.library_rev,
        );
        if self.tl.cache.key == Some(key) {
            return;
        }
        let seq = self
            .project
            .sequence(self.seq)
            .expect("the open sequence exists");
        let mut cache = LaneCache::build(seq, |c| {
            crate::names::clip_name(c, &self.media, &self.project)
        });
        cache.key = Some(key);
        self.tl.cache = cache;
    }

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

    fn row_height(&self, kind: TrackKind) -> f32 {
        let base = match kind {
            TrackKind::Video => VIDEO_ROW,
            TrackKind::Audio => AUDIO_ROW,
        };
        (base * self.tl.row_fill).floor()
    }

    /// Height of all tracks at their base size.
    fn base_rows_height(&self) -> f32 {
        let seq = self.sequence();
        seq.tracks_of(TrackKind::Video).count() as f32 * VIDEO_ROW
            + seq.tracks_of(TrackKind::Audio).count() as f32 * AUDIO_ROW
    }

    /// Height of all tracks as drawn now.
    fn rows_height(&self) -> f32 {
        self.sequence()
            .tracks()
            .map(|t| self.row_height(t.kind()))
            .sum()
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

    /// The track under window y. The lanes' recorded bounds move with the vertical scroll.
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

    fn lanes_width(&self) -> f64 {
        f64::from(f32::from(self.tl.lanes.get().size.width))
    }

    fn snap_threshold(&self) -> Time {
        let rate = self.rate();
        let frames = (SNAP_PX / self.tl.scale.px_per_frame).ceil().max(1.0) as i64;
        rate.time_of_frame(frames)
    }

    /// What the playhead snaps to while scrubbing: clip edges, zero, the end, the timeline's
    /// marks and transition spans. Collected once when the scrub starts.
    fn playhead_snap_targets(&self) -> Vec<Time> {
        let mut v = self.tl.cache.edges.clone();
        v.extend(self.timeline_marks.mark_in);
        v.extend(self.timeline_marks.mark_out);
        let seq = self.sequence();
        for track in seq.tracks() {
            for tr in track.transitions() {
                if let Some(span) = track.transition_span(tr) {
                    v.extend([span.start, span.end]);
                }
            }
        }
        v
    }

    /// The last frame's start: nothing is shown after it.
    fn last_frame(&self) -> Time {
        let rate = self.rate();
        rate.time_of_frame((self.sequence().frames() - 1).max(0))
    }

    /// Mouse down on the ruler or in empty lane space: the playhead follows the pointer
    /// until the button is released.
    fn start_scrub(&mut self, e: &MouseDownEvent, cx: &mut Context<Self>) {
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        self.tl.drag = Some(TimelineDrag::Playhead);
        self.tl.scrub_targets = self.playhead_snap_targets();
        self.scrub_to_x(e.position.x, e.modifiers, cx);
    }

    /// Moves the playhead to the frame under window x at once (the engine follows at the next
    /// frame, see [`Workspace::flush_seek`]). Snaps to clip edges, marks and transitions;
    /// Alt flips snapping for the drag. Past the lanes' edges, the timeline scrolls.
    fn scrub_to_x(&mut self, x: Pixels, modifiers: Modifiers, cx: &mut Context<Self>) {
        let width = self.lanes_width();
        let lx = self.lanes_x(x);
        let over = if lx < 0.0 {
            lx
        } else if width > 0.0 && lx > width {
            lx - width
        } else {
            0.0
        };
        self.set_autoscroll(over, cx);
        let lx = if width > 0.0 {
            lx.clamp(0.0, width)
        } else {
            lx
        };
        let mut t = self.tl.scale.time_at_x(lx, Rounding::Down);
        if self.tl.snapping != modifiers.alt {
            t = snap_to(t, &self.tl.scrub_targets, self.snap_threshold()).0;
        }
        self.scrub_to(t, cx);
    }

    /// The playhead goes to `t` (snapped down to a frame, inside the sequence) now; one seek
    /// for the latest such move goes out with the next frame.
    fn scrub_to(&mut self, t: Time, cx: &mut Context<Self>) {
        let rate = self.rate();
        let t = snap_to_frame(t.max(Time::ZERO), rate, Rounding::Down).min(self.last_frame());
        if t != self.playhead {
            self.playhead = t;
            self.tl.pending_seek = Some(t);
            cx.notify();
        }
    }

    /// Sends the latest asked-for seeks (timeline and source viewer) to the engine. Called once
    /// per drawn frame (from the workspace's render) and when a scrub ends, so scrubbing seeks
    /// at most once a frame.
    pub(crate) fn flush_seek(&mut self) {
        if let Some(t) = self.tl.pending_seek.take() {
            stats::seek();
            self.tl.seek_target = Some(t);
            self.timeline_transport.seek(t);
        }
        if let Some(t) = self.source_seek.take() {
            stats::seek();
            self.source_seek_target = Some(t);
            self.source_transport.seek(t);
        }
    }

    /// Starts, keeps or stops scrolling for a scrub held `over` pixels past the lanes' edge
    /// (negative: left). Runs only while the button is held there.
    fn set_autoscroll(&mut self, over: f64, cx: &mut Context<Self>) {
        self.tl.autoscroll_over = over;
        if over == 0.0 {
            self.tl.autoscroll = None;
            return;
        }
        if self.tl.autoscroll.is_some() {
            return;
        }
        self.tl.autoscroll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(AUTOSCROLL_STEP).await;
                let go = this
                    .update(cx, |this, cx| this.autoscroll_step(cx))
                    .unwrap_or(false);
                if !go {
                    break;
                }
            }
        }));
    }

    /// One step of auto-scroll: faster the further past the edge, and the playhead stays at
    /// the edge. Returns whether to keep going.
    fn autoscroll_step(&mut self, cx: &mut Context<Self>) -> bool {
        let over = self.tl.autoscroll_over;
        if over == 0.0 || self.tl.drag != Some(TimelineDrag::Playhead) {
            return false;
        }
        let step = (over.abs() * 0.5).clamp(4.0, 80.0) * over.signum();
        let width = self.lanes_width();
        // To the right, until the end of the sequence is in view: the playhead stops on the
        // last frame, and the view must not run on without it.
        let end = self.sequence().duration();
        let limit = self.tl.scale.scroll_showing(end, width, AUTOSCROLL_END_PX);
        let before = self.tl.scale.scroll_frames;
        self.tl.scale.scroll_by_px_to(step, limit);
        if self.tl.scale.scroll_frames == before {
            // At the start, or with the end in view: nothing to scroll to or to redraw. The
            // pointer has to cross the lanes to scroll the other way, which starts it again.
            return false;
        }
        let edge = if over < 0.0 { 0.0 } else { width };
        let t = self.tl.scale.time_at_x(edge, Rounding::Down);
        self.scrub_to(t, cx);
        cx.notify();
        true
    }

    /// A press in the lanes, on `target` or on empty space. Returns whether it did something.
    fn lane_pressed(
        &mut self,
        target: Option<Target>,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match (e.button, target) {
            (MouseButton::Left, Some(Target::Clip(id, Zone::Edge(edge)))) => {
                self.start_trim(id, edge, e, cx)
            }
            (MouseButton::Left, Some(Target::Clip(id, Zone::Body))) => {
                self.start_clip_drag(id, e, cx)
            }
            (MouseButton::Right, Some(Target::Clip(id, zone))) => match self.cut_at(id, zone) {
                Some(cut) => self.cut_menu(cut, e.position, window, cx),
                None => self.clip_menu(id, e.position, window, cx),
            },
            (MouseButton::Left, Some(Target::Chip(id, end))) => {
                self.transition_pressed(id, end, e, window, cx)
            }
            (MouseButton::Right, Some(Target::Chip(id, _))) => {
                self.transition_menu(id, e.position, window, cx)
            }
            (MouseButton::Left, None) => {
                self.selection.clear();
                self.start_scrub(e, cx);
            }
            _ => return false,
        }
        true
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

    /// Wheel and trackpad over the tracks. Pixel deltas (trackpads) scroll by exactly that
    /// much, sideways and up and down. A mouse wheel scrolls the tracks up and down when they
    /// overflow, else along the timeline; Shift scrolls along it. Ctrl (Cmd) zooms around the
    /// pointer.
    fn timeline_scroll(&mut self, e: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let width = self.lanes_width().max(1.0);
        let overflow = self.rows_height() > self.tl.view_h + 0.5;
        let (dx, dy, lines) = match e.delta {
            ScrollDelta::Pixels(p) => (f64::from(f32::from(p.x)), f64::from(f32::from(p.y)), false),
            ScrollDelta::Lines(l) => (f64::from(l.x), f64::from(l.y), true),
        };
        if e.modifiers.control || e.modifiers.platform {
            let anchor = self.lanes_x(e.position.x).clamp(0.0, width);
            // A wheel notch (3 lines) zooms by a quarter; trackpads by how far they move.
            let factor = if lines {
                1.08f64.powf(dy)
            } else {
                (dy * 0.004).exp()
            };
            self.tl.scale.zoom_around(factor, anchor);
        } else {
            // A wheel line moves a thirtieth of the lanes, at least 24 px.
            let line = (width / 30.0).max(24.0);
            let (dx, dy) = if lines {
                (dx * line, dy * line)
            } else {
                (dx, dy)
            };
            let (along, down) = if e.modifiers.shift || !overflow {
                // Shift, or tracks with nothing to scroll down to: a vertical swipe or wheel
                // scrolls along the timeline.
                (if dx.abs() > dy.abs() { -dx } else { -dy }, 0.0)
            } else {
                (-dx, -dy)
            };
            let end = self.sequence().duration();
            let limit = self
                .tl
                .scale
                .scroll_showing(end, width, width * (1.0 - SCROLL_END_SHARE));
            self.tl.scale.scroll_by_px_to(along, limit);
            if down != 0.0 {
                let content = self.rows_height();
                self.tl.scroll_y =
                    clamp_scroll(self.tl.scroll_y + down as f32, content, self.tl.view_h);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// A trackpad pinch zooms around its center.
    fn timeline_pinch(&mut self, e: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let width = self.lanes_width().max(1.0);
        let anchor = self.lanes_x(e.position.x).clamp(0.0, width);
        self.tl
            .scale
            .zoom_around(f64::from(1.0 + e.delta).max(0.1), anchor);
        cx.stop_propagation();
        cx.notify();
    }

    fn render_track_header(
        &self,
        track: &LaneTrack,
        height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (id, kind, flags) = (track.id, track.kind, track.flags);
        let flag_button = move |name: &'static str,
                                glyph: Icon,
                                on: bool,
                                tip: &'static str,
                                set: fn(&mut TrackFlags),
                                theme: &Theme,
                                cx: &mut Context<Self>| {
            icon_toggle((name, id.0), glyph, on, theme)
                .size(px(22.))
                .tooltip(tooltip(tip, None))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut f = flags;
                    set(&mut f);
                    this.set_track_flags(id, f, cx);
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
            .pl(px(10.))
            .pr_1()
            .border_b_1()
            .border_color(theme.border_soft)
            .bg(theme.panel)
            .child(
                div()
                    .w(px(22.))
                    .flex_none()
                    .font(mono_font())
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .child(track.label.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .ml_1()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(TEXT_SMALL))
                    .text_color(theme.text_muted)
                    .children(track.name.clone()),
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

    /// How a clip is painted, or `None` when it is off screen. `top` is its lane's top in the
    /// lanes, `head` what shows at its head, `opacity` below 1 for a dimmed clip.
    #[allow(clippy::too_many_arguments)]
    fn clip_paint(
        &self,
        clip: &LaneClip,
        placement: Placement,
        kind: TrackKind,
        top: f32,
        row_h: f32,
        width: f64,
        head: Head,
        opacity: f32,
        interactive: bool,
        theme: &Theme,
    ) -> Option<ClipPaint> {
        let b = clip_box(
            &self.tl.scale,
            placement.start,
            placement.duration,
            kind,
            width,
            row_h,
        )?;
        let selected = self.selection.contains_clip(clip.id);
        let color = match (kind, clip.generator, selected) {
            (TrackKind::Video, true, false) => theme.clip_title,
            (TrackKind::Video, true, true) => theme.clip_title_selected,
            (TrackKind::Video, false, false) => theme.clip_video,
            (TrackKind::Video, false, true) => theme.clip_video_selected,
            (TrackKind::Audio, _, false) => theme.clip_audio,
            (TrackKind::Audio, _, true) => theme.clip_audio_selected,
        };
        let bounds = Bounds::new(
            point(px(b.left), px(top + 3.0)),
            size(px(b.width), px(b.height)),
        );
        // The frame at the clip's in point sits below the label, inside the border.
        let thumb = match (b.thumb, head) {
            (None, _) | (_, Head::None) => None,
            (Some((w, h)), head) => Some((
                Bounds::new(
                    point(px(b.left + 2.0), px(top + 4.0 + LABEL_H)),
                    size(px(w), px(h)),
                ),
                head,
            )),
        };
        Some(ClipPaint {
            id: clip.id,
            bounds,
            color,
            selected,
            label: clip.label(f64::from(b.width)),
            thumb,
            wave: kind == TrackKind::Audio && b.width > 24.0,
            opacity,
            interactive,
            edges: (!b.cut_left, !b.cut_right),
        })
    }

    /// The lanes panel's key: everything [`Workspace::render_lanes`] draws. Not the playhead.
    pub(crate) fn lanes_key(&self, h: &mut panel::KeyHasher, cx: &gpui::App) {
        h.add(self.file.id())
            .add(self.file.generation())
            .add(self.seq)
            .add(self.library_rev)
            .add_f64(self.tl.scale.px_per_frame)
            .add_f64(self.tl.scale.scroll_frames)
            .add_f32(self.tl.scroll_y)
            .add_f32(self.tl.row_fill)
            .add(&self.selection)
            .add(cx.global::<Theme>().dark)
            .add(self.page as u8)
            // Frames at clips' heads are asked for only while nothing plays.
            .add(self.timeline_rate.is_zero() && self.source_rate.is_zero());
        // An edit in progress counts its changes itself.
        h.add(self.tl.drag.as_ref().is_some_and(TimelineDrag::edits))
            .add(self.tl.edit.revision)
            .add(self.refused_cuts());
    }

    /// Track headers and clip lanes: the timeline's cached panel. The lanes are one painted
    /// element: only clips within the visible frames are worked out, and nothing is laid out
    /// per clip, so the rebuild a scroll or a zoom needs stays cheap.
    pub(crate) fn render_lanes(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.global::<Theme>().clone();
        let mac = self.is_mac(cx);
        self.refresh_lane_cache();
        let width = (f32::from(window.viewport_size().width) - HEADER_W - 1.0).max(0.0) as f64;
        let scale = self.tl.scale;
        let placements = self.drag_placements();
        let margin = CULL_MARGIN_PX / scale.px_per_frame;
        let from = scale.scroll_frames - margin;
        let to = scale.scroll_frames + width / scale.px_per_frame + margin;
        let known = std::mem::take(&mut self.tl.cache.tracks);
        // An edge being dragged shows the tracks as it would leave them.
        let previewed = self.tl.edit.shown.as_ref().map(|s| s.tracks.clone());
        let previewing = previewed.is_some();
        let tracks = previewed.unwrap_or_else(|| known.clone());
        let mut headers = Vec::with_capacity(tracks.len());
        let mut rows = Vec::with_capacity(tracks.len());
        let mut clips = Vec::new();
        let mut chips = Vec::new();
        let selected_chip = self.selection.transition();
        let dragging = self.tl.drag.as_ref().is_some_and(TimelineDrag::edits);
        let mut top = 0.0f32;
        for track in &tracks {
            let h = self.row_height(track.kind);
            headers.push(
                self.render_track_header(track, h, &theme, cx)
                    .into_any_element(),
            );
            let flags = track.flags;
            let dim = if flags.muted { 0.45 } else { 1.0 };
            for c in &track.clips[visible(&track.clips, from, to)] {
                let ghost = placements.contains_key(&c.id);
                let p = Placement {
                    track: track.id,
                    start: c.start,
                    duration: c.duration,
                };
                let head = match clip_box(&scale, c.start, c.duration, track.kind, width, h) {
                    // A new in point's frame is asked for when it is one: until then the
                    // clip keeps the frame it has.
                    Some(ClipBox { thumb: Some(_), .. }) if previewing => {
                        let was = self.lane_clip_in(&known, c.id).map(|k| k.source_in);
                        self.head_frame(c.media, c.source_in, false)
                            .or_else(|| self.head_frame(c.media, was?, false))
                            .map_or(Head::None, Head::Image)
                    }
                    Some(ClipBox { thumb: Some(_), .. }) => self.head(c.media, c.source_in),
                    _ => Head::None,
                };
                let opacity = if ghost { 0.3 } else { dim };
                let interactive = !ghost && !flags.locked;
                clips.extend(self.clip_paint(
                    c,
                    p,
                    track.kind,
                    top,
                    h,
                    width,
                    head,
                    opacity,
                    interactive,
                    &theme,
                ));
            }
            // Previews of dragged clips that land on this track.
            for (&id, p) in &placements {
                if p.track != track.id {
                    continue;
                }
                let Some(c) = self.lane_clip_in(&tracks, id) else {
                    continue;
                };
                // A moved clip keeps its frame (looked up by its in point, which a move does
                // not change); requests wait for the drop.
                let head = self
                    .head_frame(c.media, c.source_in, false)
                    .map_or(Head::None, Head::Image);
                clips.extend(
                    self.clip_paint(&c, *p, track.kind, top, h, width, head, dim, false, &theme),
                );
            }
            chips.extend(
                visible_transitions(&track.transitions, from, to)
                    .iter()
                    .filter_map(|tr| {
                        let look = if self.tl.edit.removing.contains(&tr.id) {
                            ChipLook::Removed
                        } else if selected_chip == Some(tr.id) {
                            ChipLook::Selected
                        } else {
                            ChipLook::Normal
                        };
                        let interactive = !dragging && !flags.locked;
                        ChipPaint::new(
                            tr,
                            &scale,
                            track.kind,
                            top,
                            h,
                            width,
                            look,
                            dim,
                            interactive,
                        )
                    }),
            );
            rows.push(RowPaint {
                track: track.id,
                top,
                height: h,
                locked: flags.locked,
            });
            top += h;
        }
        let empty = tracks.iter().all(|t| t.clips.is_empty());
        self.tl.cache.tracks = known;
        let marks = self.lane_marks(&rows, &chips, width, &theme);
        // Its time counts with the timeline's prepaint (`stats::timed`), where GPUI builds it.
        stats::lanes_built((clips.len() + chips.len() + headers.len()) as u32);

        // An empty sequence says how to fill it.
        let empty_hint = empty.then(|| {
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
                    &theme,
                ))
                .child(keycap(
                    keys(commands::command_for::<commands::MarkOut>()),
                    &theme,
                ))
                .child("and press")
                .child(keycap(
                    keys(commands::command_for::<commands::AppendToTimeline>()),
                    &theme,
                ))
                .child("to append it here")
        });

        let painted = Rc::new(LanesPaint {
            rows,
            clips,
            chips,
            colors: LaneColors::new(&theme),
            chip_colors: ChipColors::new(&theme),
            marks,
            hover: !dragging,
            holding: matches!(self.tl.drag, Some(TimelineDrag::Edge(_)))
                .then_some(CursorStyle::ResizeLeftRight),
        });
        let lanes = self.lanes_element(painted, top, cx);
        let content = div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(-self.tl.scroll_y))
            .flex()
            .child(
                div()
                    .w(px(HEADER_W))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .bg(theme.panel)
                    .children(headers),
            )
            .child(div().w(px(1.)).flex_none().self_stretch().bg(theme.border))
            .child(lanes);
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(theme.app_bg)
            .child(content)
            .children(empty_hint)
            .into_any_element()
    }

    /// The painted lanes, `height` tall: lane backgrounds, clips, transitions and locked
    /// veils, with one hitbox for all of them.
    fn lanes_element(
        &self,
        painted: Rc<LanesPaint>,
        height: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let ws = cx.entity().downgrade();
        let lanes_cell = Rc::clone(&self.tl.lanes);
        let promote = Promote {
            heads: self.library.head_frames().clone(),
            posters: self.library.thumbnails().clone(),
        };
        div()
            .flex_1()
            .min_w_0()
            .h(px(height))
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, window, _| {
                        lanes_cell.set(bounds);
                        prepaint_lanes(bounds, window)
                    },
                    move |bounds, hits, window, cx| {
                        paint_lanes(&painted, bounds, hits, &ws, &promote, window, cx)
                    },
                )
                .size_full(),
            )
    }

    /// The ruler panel's key: its zoom, scroll and the timeline's marks.
    pub(crate) fn ruler_key(&self, h: &mut panel::KeyHasher) {
        let marks = self.timeline_marks;
        h.add_f64(self.tl.scale.px_per_frame)
            .add_f64(self.tl.scale.scroll_frames)
            .add(self.tl.scale.rate)
            .add(marks.mark_in)
            .add(marks.mark_out);
    }

    /// The ruler's ticks, labels and marked range: a cached panel, redrawn for a zoom, a
    /// scroll or new marks only. A press scrubs. The playhead is drawn over it.
    pub(crate) fn render_ruler(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.global::<Theme>().clone();
        let width = (f32::from(window.viewport_size().width) - HEADER_W - 1.0).max(0.0) as f64;
        let scale = self.tl.scale;
        let ruler_colors = (theme.text_dim, theme.text_muted, theme.border);
        let ticks = canvas(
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
        div()
            .id("ruler")
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(theme.bar)
            .cursor(CursorStyle::ResizeLeftRight)
            .children(mark_band)
            .child(ticks)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, cx| {
                    this.start_scrub(e, cx);
                    cx.stop_propagation();
                }),
            )
            .into_any_element()
    }

    /// A clip of the lane cache whose tracks are taken out (while the lanes are built).
    fn lane_clip_in(&self, tracks: &[Rc<LaneTrack>], id: ClipId) -> Option<LaneClip> {
        let &(t, i) = self.tl.cache.index.get(&id)?;
        tracks.get(t)?.clips.get(i).cloned()
    }

    /// The timeline panel. Everything here except the lanes is cheap and drawn every frame:
    /// the header, the ruler with the playhead, the timecode and the playhead line over the
    /// lanes, which are a cached panel.
    pub fn render_timeline(
        &mut self,
        theme: &Theme,
        height: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let build_start = stats::enabled().then(Instant::now);
        let mac = self.is_mac(cx);
        // The timeline spans the window, so its track area width is known before layout.
        let width = (f32::from(window.viewport_size().width) - HEADER_W - 1.0).max(0.0) as f64;
        if !self.tl.fitted && width > 0.0 {
            let d = self.sequence().duration();
            self.tl.scale.fit(d, width);
            self.tl.fitted = true;
        }
        // Tracks grow to fill the panel, so a short sequence leaves no empty band below; a
        // panel too short for them scrolls.
        self.tl.view_h = (height - HEADER - RULER_H - 1.0).max(0.0);
        self.tl.row_fill = self.row_fill_for(self.tl.view_h);
        let content = self.rows_height();
        self.tl.scroll_y = clamp_scroll(self.tl.scroll_y, content, self.tl.view_h);
        self.refresh_lane_cache();
        let scale = self.tl.scale;
        let rate = self.rate();
        let playhead_tc = timecode(self.playhead, rate);

        // The ruler is a cached panel; only the playhead is drawn over it every frame.
        let x = scale.x_of(self.playhead);
        let on_screen = (-1.0..=width + 1.0).contains(&x);
        let px_x = (x as f32).round(); // whole pixels keep the 1 px line crisp
        let accent = theme.accent;
        let marker = on_screen.then(|| {
            canvas(
                |_, _, _| {},
                move |b, _, window, _| {
                    let x = b.origin.x + px(px_x);
                    window.paint_quad(quad(
                        Bounds::new(point(x - px(5.), b.origin.y), size(px(11.), px(9.))),
                        Corners {
                            top_left: px(0.),
                            top_right: px(0.),
                            bottom_right: px(3.),
                            bottom_left: px(3.),
                        },
                        accent,
                        px(0.),
                        transparent_black(),
                        BorderStyle::Solid,
                    ));
                    window.paint_quad(fill(
                        Bounds::new(point(x, b.origin.y), size(px(1.), b.size.height)),
                        accent,
                    ));
                },
            )
            .absolute()
            .size_full()
        });
        let ruler = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .relative()
            .child(Panels::element(&self.panels.ruler, panel::fill()))
            .children(marker);
        let ruler_row = div()
            .h(px(RULER_H))
            .flex_none()
            .flex()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .w(px(HEADER_W))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .bg(theme.bar)
                    .font(mono_font())
                    .text_size(px(TEXT_SMALL))
                    .text_color(theme.accent_text)
                    .child(playhead_tc),
            )
            .child(div().w(px(1.)).h_full().flex_none().bg(theme.border))
            .child(ruler);

        // The lanes, cached, with the playhead's line drawn over them.
        let line = on_screen.then(|| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(HEADER_W + 1.0 + px_x))
                .w(px(1.))
                .bg(theme.accent)
        });
        let body = div()
            .id("tracks-area")
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .on_scroll(cx.listener(Self::timeline_scroll))
            .on_pinch(cx.listener(Self::timeline_pinch))
            .child(Panels::element(&self.panels.lanes, panel::fill()))
            .children(line);

        let cache = &self.tl.cache;
        let summary = if cache.clips == 0 {
            "Empty".to_string()
        } else {
            format!(
                "{} {} \u{00b7} {}",
                cache.shots,
                if cache.shots == 1 { "shot" } else { "shots" },
                timecode(cache.duration, rate)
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

        if let Some(start) = build_start {
            stats::add_timeline(start.elapsed());
        }
        stats::timed(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(theme.panel)
                .child(header)
                .child(ruler_row)
                .child(body),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_scroll_stays_within_the_tracks() {
        assert_eq!(clamp_scroll(50.0, 300.0, 200.0), 50.0);
        assert_eq!(clamp_scroll(150.0, 300.0, 200.0), 100.0);
        assert_eq!(clamp_scroll(-5.0, 300.0, 200.0), 0.0);
        assert_eq!(clamp_scroll(40.0, 100.0, 200.0), 0.0, "nothing to scroll");
    }
}
