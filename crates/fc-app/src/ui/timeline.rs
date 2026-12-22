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

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_core::{ClipId, MediaId, Rounding, Time, TrackId};
use fc_timeline::{Edge, Edit, Sequence, TrackFlags, TrackKind};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, ContentMask, Context, Corners, CursorStyle,
    DispatchPhase, FontWeight, Hitbox, HitboxBehavior, Hsla, IntoElement, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, ParentElement, PinchEvent, Pixels, Point, RenderImage,
    ScrollDelta, ScrollEvent, SharedString, Styled, TextAlign, TextRun, TruncateFrom, WeakEntity,
    Window, canvas, div, fill, point, prelude::*, px, quad, size, transparent_black,
};

use crate::commands;
use crate::icons::Icon;
use crate::library::{HeadKey, Library};
use crate::stats;
use crate::theme::{Theme, mono_font};
use crate::timecode::{ruler_label, timecode};
use crate::timescale::{TimeScale, snap_range, snap_to, snap_to_frame};
use crate::ui::clip_decor::{ClipDecor, ClipExtras};
use crate::ui::fades::FadePaint;
use crate::ui::menu::{MenuItem, MenuRow};
use crate::ui::panel::{self, Panels};
use crate::ui::wave_tiles::{WavePaint, failure_tip};
use crate::ui::{
    HEADER, TEXT_SMALL, TEXT_TINY, TEXT_XS, action_tooltip, header_note, header_title, icon_button,
    icon_toggle, keycap, panel_header, separator, tooltip,
};
use crate::workspace::{ViewerMode, Workspace};

pub const RULER_H: f32 = 26.0;
/// Track heights when the panel is small. Tracks grow together to fill a taller panel, up to
/// `ROW_FILL_MAX` times these; the panel is never taller than that.
pub const VIDEO_ROW: f32 = 44.0;
pub const AUDIO_ROW: f32 = 34.0;
const ROW_FILL_MAX: f32 = 1.8;
/// Track header width: ID, name and the track's buttons.
pub const HEADER_W: f32 = 164.0;
/// Clip label strip.
pub(crate) const LABEL_H: f32 = 16.0;
/// Average glyph width of the clip label font, for choosing a label that fits.
const LABEL_CHAR_W: f64 = 6.2;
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

#[derive(Debug, Clone, PartialEq)]
pub enum TimelineDrag {
    /// Scrubbing the playhead on the ruler or in empty lane space.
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

/// One clip as the lanes draw it, worked out once per change to the project.
#[derive(Debug, Clone)]
pub(crate) struct LaneClip {
    pub id: ClipId,
    pub start: Time,
    pub duration: Time,
    /// Start and end in (fractional) frames, for finding the visible clips.
    pub start_f: f64,
    pub end_f: f64,
    pub media: MediaId,
    pub source_in: Time,
    pub generator: bool,
    /// What it shows besides its name and head picture.
    pub extras: ClipExtras,
    /// The name, then shorter forms for narrow clips (`A001…C075`, `C075`), with their
    /// lengths in characters.
    pub names: [SharedString; 3],
    pub name_chars: [usize; 3],
}

#[derive(Debug, Clone)]
pub(crate) struct LaneTrack {
    pub id: TrackId,
    pub kind: TrackKind,
    pub flags: TrackFlags,
    /// `V1`, `A2`: what keys and messages call the track.
    pub label: SharedString,
    /// The name the user gave it, if any.
    pub name: Option<SharedString>,
    /// Sorted by start, never overlapping.
    pub clips: Vec<LaneClip>,
}

/// The sequence as the lanes draw it, rebuilt only when the project or the media names
/// change (never for a zoom, a scroll or a playhead move).
#[derive(Debug, Default)]
pub struct LaneCache {
    key: Option<(u64, u64, usize, u64)>,
    /// Top to bottom: the highest video track first, then A1, A2...
    pub(crate) tracks: Vec<LaneTrack>,
    /// Where each clip is: track and index.
    index: HashMap<ClipId, (usize, usize)>,
    pub clips: usize,
    /// Clips on V1, for the header's summary.
    pub shots: usize,
    pub duration: Time,
    /// Every clip edge, zero and the end, sorted: what the playhead snaps to.
    pub edges: Vec<Time>,
}

/// `name` and the shorter forms [`crate::ui::fit_name`] would pick for narrow clips.
fn name_forms(name: &str) -> ([SharedString; 3], [usize; 3]) {
    let full: SharedString = name.to_string().into();
    let mut forms = [full.clone(), full.clone(), full];
    if let (Some((first, _)), Some((_, last))) = (name.split_once('_'), name.rsplit_once('_'))
        && !last.is_empty()
    {
        forms[1] = format!("{first}\u{2026}{last}").into();
        forms[2] = last.to_string().into();
    }
    let chars = [
        forms[0].chars().count(),
        forms[1].chars().count(),
        forms[2].chars().count(),
    ];
    (forms, chars)
}

/// `name` in every form: what a title says is cut with an ellipsis, not shortened like a
/// camera's file name.
fn whole_name(name: &str) -> ([SharedString; 3], [usize; 3]) {
    let full: SharedString = name.to_string().into();
    let chars = full.chars().count();
    ([full.clone(), full.clone(), full], [chars; 3])
}

impl LaneClip {
    /// The label that fits `width` pixels: the name, else a shorter form, else the name for
    /// the label to cut with an ellipsis. `None` when there is no room for text.
    fn label(&self, width: f64) -> Option<SharedString> {
        let room = width - 10.0;
        if room < 2.0 * LABEL_CHAR_W {
            return None;
        }
        let fits = self
            .names
            .iter()
            .zip(self.name_chars)
            .find(|(_, n)| *n as f64 * LABEL_CHAR_W <= room)
            .map(|(name, _)| name.clone());
        Some(fits.unwrap_or_else(|| self.names[0].clone()))
    }
}

/// The clips of `clips` (sorted, not overlapping) that reach into frames `from..to`.
pub(crate) fn visible(clips: &[LaneClip], from: f64, to: f64) -> Range<usize> {
    let first = clips.partition_point(|c| c.end_f < from);
    let end = clips.partition_point(|c| c.start_f <= to);
    first..end.max(first)
}

impl LaneCache {
    /// Builds the cache for `seq`, naming clips with `name`.
    pub(crate) fn build(seq: &Sequence, name: impl Fn(&fc_timeline::Clip) -> String) -> LaneCache {
        let rate = seq.frame_rate().as_rational();
        let frames = |t: Time| (t.seconds() * rate).to_f64();
        let video: Vec<_> = seq.tracks_of(TrackKind::Video).collect();
        let order = video
            .into_iter()
            .rev()
            .chain(seq.tracks_of(TrackKind::Audio));
        let mut cache = LaneCache {
            duration: seq.duration(),
            ..LaneCache::default()
        };
        let mut edges = vec![Time::ZERO, seq.duration()];
        for track in order {
            let clips: Vec<LaneClip> = track
                .clips()
                .iter()
                .map(|c| {
                    let (names, name_chars) = if c.is_generator() {
                        whole_name(&name(c))
                    } else {
                        name_forms(&name(c))
                    };
                    edges.extend([c.timeline_start, c.timeline_end()]);
                    LaneClip {
                        id: c.id,
                        start: c.timeline_start,
                        duration: c.duration,
                        start_f: frames(c.timeline_start),
                        end_f: frames(c.timeline_end()),
                        media: c.media,
                        source_in: c.source_in,
                        generator: c.is_generator(),
                        extras: ClipExtras::of(c, track),
                        names,
                        name_chars,
                    }
                })
                .collect();
            let t = cache.tracks.len();
            for (i, c) in clips.iter().enumerate() {
                cache.index.insert(c.id, (t, i));
            }
            cache.clips += clips.len();
            cache.tracks.push(LaneTrack {
                id: track.id(),
                kind: track.kind(),
                flags: track.flags(),
                label: crate::names::track_label(seq, track.id()).into(),
                name: track
                    .name()
                    .filter(|n| !n.is_empty())
                    .map(|n| SharedString::from(n.to_string())),
                clips,
            });
        }
        cache.shots = seq
            .tracks_of(TrackKind::Video)
            .next()
            .map_or(0, |t| t.clips().len());
        edges.sort();
        edges.dedup();
        cache.edges = edges;
        cache
    }

    #[cfg(test)]
    pub(crate) fn clip(&self, id: ClipId) -> Option<&LaneClip> {
        let &(t, i) = self.index.get(&id)?;
        self.tracks.get(t)?.clips.get(i)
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
    /// The clip starts (ends) off screen: the box was cut at the lanes' edge, and that side
    /// of it is not the clip's edge.
    cut_left: bool,
    cut_right: bool,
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
        cut_left: x < -4.0,
        cut_right: x + w > lanes_w + 4.0,
    })
}

/// Where a press trims a clip drawn in `b`: the grab zones at its head and tail. An edge that
/// is off screen (`edges`: head, tail on screen) has none, so the lanes' own edge never trims a
/// clip that only passes through it. A zone stays inside the clip's box: a clip narrower than
/// a zone is all zone (the tail's, which lies over the head's), and never reaches over the
/// clips next to it.
fn edge_zones(
    b: Bounds<Pixels>,
    edges: (bool, bool),
) -> (Option<Bounds<Pixels>>, Option<Bounds<Pixels>>) {
    let grab = px(EDGE_GRAB).min(b.size.width);
    let zone = |x| Bounds::new(point(x, b.origin.y), size(grab, b.size.height));
    (
        edges.0.then(|| zone(b.origin.x)),
        edges.1.then(|| zone(b.right() - grab)),
    )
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

    pub(crate) fn snap_threshold(&self) -> Time {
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

    fn start_clip_drag(
        &mut self,
        clip: ClipId,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let seq = self.sequence();
        let (Some(c), Some(track)) = (seq.clip(clip), seq.track_of(clip)) else {
            return;
        };
        if track.flags().locked {
            return;
        }
        let toggle = e.modifiers.shift || e.modifiers.control || e.modifiers.platform;
        // The first click of a double click selected the title.
        if e.click_count == 2 && !toggle && c.generator.as_ref().is_some_and(|g| g.is_title()) {
            self.edit_title_text(window, cx);
            return;
        }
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
            TimelineDrag::Playhead => self.scrub_to_x(pos.x, modifiers, cx),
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
                    let changed = *dl != delta || *tg != new_target || !*ac;
                    *dl = delta;
                    *tg = new_target;
                    *ac = true;
                    if changed {
                        cx.notify();
                    }
                }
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
                        let mut max_ext = c.timeline_start - prev_end;
                        // Source available before the in point, in timeline time. Titles and
                        // colors have no source to run out of.
                        if !c.is_generator() {
                            max_ext =
                                max_ext.min(Time::from_seconds(c.source_in.seconds() / speed));
                        }
                        let max_ext = as_frames_down(max_ext);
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
                if let Some(TimelineDrag::Trim { delta: dl, .. }) = &mut self.tl.drag
                    && *dl != delta
                {
                    *dl = delta;
                    cx.notify();
                }
            }
        }
    }

    pub fn timeline_drag_end(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.tl.drag.take() else {
            return;
        };
        let with_linked = self.tl.linked;
        match drag {
            TimelineDrag::Playhead => {
                self.tl.autoscroll = None;
                self.tl.autoscroll_over = 0.0;
                self.tl.scrub_targets = Vec::new();
                // The exact final frame, at once.
                self.flush_seek();
            }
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
        // A level being dragged shows on its clips too.
        let live = self.live_clip(clip.id).map(|(c, t)| ClipExtras::of(c, t));
        let extras = live.as_ref().unwrap_or(&clip.extras);
        let span = (placement.start, placement.duration);
        let fades = |extras: &ClipExtras| {
            let fades = extras.fades.as_ref()?;
            Some(FadePaint::new(
                clip.id,
                fades,
                kind,
                span,
                &self.tl.scale,
                theme,
            ))
        };
        // The name keeps its place while a fade is dragged.
        let handle = fades(&clip.extras).and_then(|f| f.first_handle());
        let decor = ClipDecor::new(extras, b.width, theme).clear_of(handle.map(|x| x - b.left));
        let fades = fades(extras);
        let (left, right) = (b.left + 1.0, b.left + b.width - 1.0);
        let wave = extras.sound.and_then(|sound| {
            let height = b.height - 2.0 - LABEL_H;
            self.clip_wave(
                clip.media,
                &sound,
                placement.start,
                (left, right, height),
                theme,
            )
        });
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
            label: clip.label(f64::from(b.width - decor.label_inset())),
            decor,
            thumb,
            wave,
            fades,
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
            .add(self.live.key())
            .add(self.waves.key())
            .add(self.levels.handles.key())
            // Frames at clips' heads are asked for only while nothing plays.
            .add(self.timeline_rate.is_zero() && self.source_rate.is_zero());
        match &self.tl.drag {
            None | Some(TimelineDrag::Playhead) => h.add(0u8),
            Some(TimelineDrag::Move {
                clip,
                delta,
                target,
                active,
                ..
            }) => h.add(1u8).add(clip).add(delta).add(target).add(active),
            Some(TimelineDrag::Trim {
                clip, edge, delta, ..
            }) => h.add(2u8).add(clip).add(*edge == Edge::In).add(delta),
        };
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
        self.begin_waves();
        let width = (f32::from(window.viewport_size().width) - HEADER_W - 1.0).max(0.0) as f64;
        let scale = self.tl.scale;
        let placements = self.drag_placements();
        let moving = matches!(self.tl.drag, Some(TimelineDrag::Move { .. }));
        // A trim at the head changes the in point: its preview shows no frame until it lands.
        let head_trim = matches!(
            self.tl.drag,
            Some(TimelineDrag::Trim { edge: Edge::In, .. })
        );
        let margin = CULL_MARGIN_PX / scale.px_per_frame;
        let from = scale.scroll_frames - margin;
        let to = scale.scroll_frames + width / scale.px_per_frame + margin;
        let tracks = std::mem::take(&mut self.tl.cache.tracks);
        let mut headers = Vec::with_capacity(tracks.len());
        let mut rows = Vec::with_capacity(tracks.len());
        let mut clips = Vec::new();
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
                let moved = placements.contains_key(&c.id);
                let ghost = moved && moving;
                if moved && !ghost {
                    continue; // trims draw only the preview
                }
                let p = Placement {
                    track: track.id,
                    start: c.start,
                    duration: c.duration,
                };
                let head = match clip_box(&scale, c.start, c.duration, track.kind, width, h) {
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
                let Some(mut c) = self.lane_clip_in(&tracks, id) else {
                    continue;
                };
                if !moving {
                    let by = if head_trim {
                        p.start - c.start
                    } else {
                        Time::ZERO
                    };
                    c.extras.trim(by, p.duration);
                }
                // A moved clip keeps its frame (looked up by its in point, which a move does
                // not change); requests wait for the drop.
                let head = if head_trim {
                    Head::None
                } else {
                    self.head_frame(c.media, c.source_in, false)
                        .map_or(Head::None, Head::Image)
                };
                clips.extend(
                    self.clip_paint(&c, *p, track.kind, top, h, width, head, dim, false, &theme),
                );
            }
            rows.push(RowPaint {
                top,
                height: h,
                locked: flags.locked,
            });
            top += h;
        }
        let empty = tracks.iter().all(|t| t.clips.is_empty());
        self.tl.cache.tracks = tracks;
        self.finish_waves(window, cx);
        // Its time counts with the timeline's prepaint (`stats::timed`), where GPUI builds it.
        stats::lanes_built((clips.len() + headers.len()) as u32);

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
            colors: LaneColors::new(&theme),
            hover: !matches!(
                self.tl.drag,
                Some(TimelineDrag::Move { .. } | TimelineDrag::Trim { .. })
            ),
        });
        let lanes = self.lanes_element(painted, top, window, cx);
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

    /// The painted lanes, `height` tall: lane backgrounds, clips and locked veils, with one
    /// hitbox per clip and per clip edge for cursors and presses.
    fn lanes_element(
        &self,
        painted: Rc<LanesPaint>,
        height: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let ws = cx.entity().downgrade();
        let lanes_cell = Rc::clone(&self.tl.lanes);
        let promote = Promote {
            heads: self.library.head_frames().clone(),
            posters: self.library.thumbnails().clone(),
        };
        let for_prepaint = Rc::clone(&painted);
        let silent = painted.clips.iter().filter_map(|c| {
            let why = c.wave.as_ref()?.failure()?.clone();
            Some(failure_tip(c.id, c.bounds, why))
        });
        let silent: Vec<_> = silent.collect();
        let fades = painted.clips.iter().filter(|c| c.interactive);
        let fades = fades.filter_map(|c| Some((c.bounds, c.fades.clone()?)));
        let handles = self.fade_handles(fades.collect(), window, cx);
        div()
            .flex_1()
            .min_w_0()
            .relative()
            .h(px(height))
            .child(
                canvas(
                    move |bounds, window, _| {
                        lanes_cell.set(bounds);
                        prepaint_lanes(&for_prepaint, bounds, window)
                    },
                    move |bounds, hits, window, cx| {
                        paint_lanes(&painted, bounds, hits, &ws, &promote, window, cx)
                    },
                )
                .size_full(),
            )
            .children(silent)
            .child(handles)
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
    fn lane_clip_in(&self, tracks: &[LaneTrack], id: ClipId) -> Option<LaneClip> {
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

/// One clip as the lanes paint it, worked out when the lanes are rebuilt.
struct ClipPaint {
    id: ClipId,
    /// In the lanes' coordinates.
    bounds: Bounds<Pixels>,
    color: Hsla,
    selected: bool,
    label: Option<SharedString>,
    decor: ClipDecor,
    /// Where the frame at its head goes, and what shows there.
    thumb: Option<(Bounds<Pixels>, Head)>,
    /// An audio clip's sound.
    wave: Option<WavePaint>,
    fades: Option<FadePaint>,
    /// Below 1 for a muted track or a moved clip's ghost.
    opacity: f32,
    /// Takes presses: not on a locked track, not a ghost or a drag's preview.
    interactive: bool,
    /// Whether its head and its tail are on screen, to be trimmed there.
    edges: (bool, bool),
}

/// One lane, top to bottom, in the lanes' coordinates.
struct RowPaint {
    top: f32,
    height: f32,
    locked: bool,
}

#[derive(Clone, Copy)]
struct LaneColors {
    lane: Hsla,
    lane_border: Hsla,
    veil: Hsla,
    accent: Hsla,
    hover: Hsla,
    text: Hsla,
}

impl LaneColors {
    fn new(theme: &Theme) -> LaneColors {
        LaneColors {
            lane: theme.sunken,
            lane_border: theme.border_soft,
            veil: theme.track_off,
            accent: theme.accent,
            hover: theme.overlay_line,
            text: theme.clip_text,
        }
    }
}

/// Everything the lanes paint, built once per rebuild and painted as it is.
struct LanesPaint {
    rows: Vec<RowPaint>,
    clips: Vec<ClipPaint>,
    colors: LaneColors,
    /// Clips outline under the pointer (not during a drag).
    hover: bool,
}

/// What a press lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Body,
    Edge(Edge),
}

struct ClipHits {
    /// Index in [`LanesPaint::clips`].
    index: usize,
    body: Hitbox,
    /// The grab zones of the edges that are on screen (see [`edge_zones`]).
    head: Option<Hitbox>,
    tail: Option<Hitbox>,
}

struct LaneHits {
    area: Hitbox,
    clips: Vec<ClipHits>,
}

impl LaneHits {
    /// The clip and zone under the pointer. Edges lie over the body, the tail over the head
    /// (on clips narrower than two grab zones).
    fn target(&self, painted: &LanesPaint, window: &Window) -> Option<(ClipId, Zone)> {
        let over = |zone: &Option<Hitbox>| zone.as_ref().is_some_and(|z| z.is_hovered(window));
        self.clips.iter().rev().find_map(|h| {
            let zone = if over(&h.tail) {
                Zone::Edge(Edge::Out)
            } else if over(&h.head) {
                Zone::Edge(Edge::In)
            } else if h.body.is_hovered(window) {
                Zone::Body
            } else {
                return None;
            };
            Some((painted.clips[h.index].id, zone))
        })
    }

    /// The clip whose body is under the pointer, by index.
    fn hovered(&self, window: &Window) -> Option<usize> {
        self.clips
            .iter()
            .rev()
            .find(|h| h.body.is_hovered(window))
            .map(|h| h.index)
    }
}

/// Asks for the frames of pending clip heads once they are on screen.
struct Promote {
    heads: crate::library::ThumbnailQueue<HeadKey>,
    posters: crate::library::ThumbnailQueue,
}

fn offset(b: Bounds<Pixels>, by: Point<Pixels>) -> Bounds<Pixels> {
    Bounds::new(b.origin + by, b.size)
}

fn prepaint_lanes(painted: &LanesPaint, bounds: Bounds<Pixels>, window: &mut Window) -> LaneHits {
    let area = window.insert_hitbox(bounds, HitboxBehavior::Normal);
    let clips = painted
        .clips
        .iter()
        .enumerate()
        .filter(|(_, c)| c.interactive)
        .map(|(index, c)| {
            let b = offset(c.bounds, bounds.origin);
            let (head, tail) = edge_zones(b, c.edges);
            ClipHits {
                index,
                body: window.insert_hitbox(b, HitboxBehavior::Normal),
                head: head.map(|z| window.insert_hitbox(z, HitboxBehavior::Normal)),
                tail: tail.map(|z| window.insert_hitbox(z, HitboxBehavior::Normal)),
            }
        })
        .collect();
    LaneHits { area, clips }
}

fn paint_lanes(
    painted: &Rc<LanesPaint>,
    bounds: Bounds<Pixels>,
    hits: LaneHits,
    ws: &WeakEntity<Workspace>,
    promote: &Promote,
    window: &mut Window,
    cx: &mut App,
) {
    let o = bounds.origin;
    let colors = painted.colors;
    let row_bounds = |row: &RowPaint| {
        Bounds::new(
            point(o.x, o.y + px(row.top)),
            size(bounds.size.width, px(row.height)),
        )
    };
    for row in &painted.rows {
        let r = row_bounds(row);
        window.paint_quad(fill(r, colors.lane));
        window.paint_quad(fill(
            Bounds::new(
                point(r.origin.x, r.bottom() - px(1.)),
                size(r.size.width, px(1.)),
            ),
            colors.lane_border,
        ));
    }

    let hovered = if painted.hover {
        hits.hovered(window)
    } else {
        None
    };
    let mut font = window.text_style().font();
    font.weight = FontWeight::MEDIUM;
    let visible = window.content_mask().bounds;
    for (i, clip) in painted.clips.iter().enumerate() {
        let b = offset(clip.bounds, o);
        let border = if clip.selected {
            colors.accent
        } else if hovered == Some(i) {
            colors.hover
        } else {
            clip.color
        };
        window.paint_quad(quad(
            b,
            px(3.),
            clip.color,
            px(1.),
            border,
            BorderStyle::Solid,
        ));
        let inner = Bounds::new(
            b.origin + point(px(1.), px(1.)),
            size(b.size.width - px(2.), b.size.height - px(2.)),
        );
        window.with_content_mask(Some(ContentMask { bounds: inner }), |window| {
            clip.decor.paint(inner, window, cx);
            if let Some(label) = &clip.label {
                let room = inner.size.width - px(12. + clip.decor.label_inset());
                paint_label(
                    label,
                    point(
                        inner.origin.x + px(6. + clip.decor.before_label()),
                        inner.origin.y,
                    ),
                    room,
                    &font,
                    colors.text,
                    window,
                    cx,
                );
            }
            if let Some((tb, head)) = &clip.thumb {
                let tb = offset(*tb, o);
                match head {
                    Head::Image(image) => {
                        let _ = window.paint_image(tb, tb, px(2.).into(), image.clone(), 0, false);
                    }
                    // On its way: asked for first once the slot is on screen.
                    Head::Pending(key) if tb.intersects(&visible) => promote.heads.on_screen(*key),
                    Head::PendingPoster(media) if tb.intersects(&visible) => {
                        promote.posters.on_screen(*media)
                    }
                    _ => {}
                }
            }
            if let Some(wave) = &clip.wave {
                wave.paint(inner, o.x, window);
            }
            if let Some(fades) = &clip.fades {
                fades.paint(inner, o.x, window);
            }
        });
        if clip.opacity < 1.0 {
            // Seen through: the lane shows through the clip.
            window.paint_quad(quad(
                b,
                px(3.),
                colors.lane.opacity(1.0 - clip.opacity),
                px(0.),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
    }
    for row in painted.rows.iter().filter(|r| r.locked) {
        window.paint_quad(fill(row_bounds(row), colors.veil));
    }

    for h in &hits.clips {
        window.set_cursor_style(CursorStyle::PointingHand, &h.body);
        for edge in [&h.head, &h.tail].into_iter().flatten() {
            window.set_cursor_style(CursorStyle::ResizeLeftRight, edge);
        }
    }

    let hits = Rc::new(hits);
    // One handler for every press: an edge trims, a clip moves (Right: its menu), empty lane
    // space scrubs like the ruler.
    {
        let hits = Rc::clone(&hits);
        let painted = Rc::clone(painted);
        let ws = ws.clone();
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hits.area.is_hovered(window) {
                return;
            }
            let target = hits.target(&painted, window);
            let handled = ws
                .update(cx, |this, cx| match (e.button, target) {
                    (MouseButton::Left, Some((id, Zone::Edge(edge)))) => {
                        this.start_trim(id, edge, e, cx);
                        true
                    }
                    (MouseButton::Left, Some((id, Zone::Body))) => {
                        this.start_clip_drag(id, e, window, cx);
                        true
                    }
                    (MouseButton::Right, Some((id, _))) => {
                        this.clip_menu(id, e.position, window, cx);
                        true
                    }
                    (MouseButton::Left, None) => {
                        this.selection.clear();
                        this.start_scrub(e, cx);
                        true
                    }
                    _ => false,
                })
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });
    }
    // The outline follows the pointer: redraw the lanes when it moves onto another clip.
    if painted.hover {
        let view = window.current_view();
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture
                && e.pressed_button.is_none()
                && hits.hovered(window) != hovered
            {
                cx.notify(view);
            }
        });
    }
}

/// A clip's label at `origin`, cut with an ellipsis to `room`.
fn paint_label(
    text: &SharedString,
    origin: Point<Pixels>,
    room: Pixels,
    font: &gpui::Font,
    color: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    if room <= px(0.) {
        return;
    }
    let run = |len| TextRun {
        len,
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let size = px(TEXT_XS);
    let mut line = window
        .text_system()
        .shape_line(text.clone(), size, &[run(text.len())], None);
    if line.width > room {
        let mut wrapper = cx.text_system().line_wrapper(font.clone(), size);
        let (cut, _) = wrapper.truncate_line(
            text.clone(),
            room,
            "\u{2026}",
            &[run(text.len())],
            TruncateFrom::End,
        );
        let len = cut.len();
        line = window
            .text_system()
            .shape_line(cut, size, &[run(len)], None);
    }
    let _ = line.paint(origin, px(LABEL_H), TextAlign::Left, None, window, cx);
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
                let text: SharedString = ruler_label(f, scale.rate).into();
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

    /// A press trims at a clip's edge only where that edge is: not where a clip that starts or
    /// ends off screen is cut at the lanes' edge, and never outside the clip's own box.
    #[test]
    fn trim_zones_are_at_real_edges_and_inside_the_clip() {
        let mut scale = TimeScale::new(FrameRate::FPS_24);
        scale.px_per_frame = 10.0; // one second is 240 px
        let s = Time::from_secs_int;
        let (lanes_w, row) = (1000.0, VIDEO_ROW);
        let inside = clip_box(&scale, s(1), s(1), TrackKind::Video, lanes_w, row).unwrap();
        assert!(!inside.cut_left && !inside.cut_right);
        // Scrolled 1.5 s in, a ten-second clip from 1 s passes through both edges: its box is
        // the lanes' width (and 4 px more each side), and neither side of it is an edge.
        scale.scroll_frames = 36.0;
        let passing = clip_box(&scale, s(1), s(10), TrackKind::Video, lanes_w, row).unwrap();
        assert_eq!((passing.left, passing.width), (-4.0, 1007.0));
        assert!(passing.cut_left && passing.cut_right);
        // Its end in view: the tail is real.
        let ending = clip_box(&scale, s(1), s(2), TrackKind::Video, lanes_w, row).unwrap();
        assert!(ending.cut_left && !ending.cut_right);
        // An edge a few pixels outside the lanes still shows part of its zone.
        scale.scroll_frames = 24.3;
        let near = clip_box(&scale, s(1), s(1), TrackKind::Video, lanes_w, row).unwrap();
        assert_eq!(near.left, -3.0);
        assert!(!near.cut_left);

        let at =
            |left: f32, width: f32| Bounds::new(point(px(left), px(3.)), size(px(width), px(38.)));
        let span = |zone: Option<Bounds<Pixels>>| zone.map(|z| (z.origin.x, z.size.width));
        let (head, tail) = edge_zones(at(100., 200.), (true, true));
        assert_eq!(head, Some(at(100., EDGE_GRAB)));
        assert_eq!(tail, Some(at(294., EDGE_GRAB)));
        // No zone at an edge that is off screen.
        let (head, tail) = edge_zones(at(-4., 1007.), (false, false));
        assert_eq!((head, tail), (None, None));
        let (head, tail) = edge_zones(at(-4., 500.), (false, true));
        assert_eq!((head, span(tail)), (None, Some((px(490.), px(EDGE_GRAB)))));
        // A clip 2 px wide is all zone, and its zones don't reach over the clips beside it.
        let (head, tail) = edge_zones(at(100., 2.), (true, true));
        assert_eq!(span(head), Some((px(100.), px(2.))));
        assert_eq!(head, tail);
    }

    /// The lane cache holds each track's clips in order with their labels, so a redraw finds
    /// the visible ones by binary search.
    #[test]
    fn lane_cache_finds_visible_clips_and_labels_fit() {
        let d = crate::demo::demo();
        let seq = d.project.sequence(0).unwrap();
        let cache = LaneCache::build(seq, |c| crate::names::clip_name(c, &d.media, &d.project));
        // V2 on top, then V1, A1, A2.
        let labels: Vec<&str> = cache.tracks.iter().map(|t| t.label.as_ref()).collect();
        assert_eq!(labels, ["V2", "V1", "A1", "A2"]);
        assert_eq!(cache.shots, 5);
        assert_eq!(
            cache.clips,
            seq.tracks().map(|t| t.clips().len()).sum::<usize>()
        );
        let v1 = &cache.tracks[1].clips;
        assert!(v1.windows(2).all(|w| w[0].end_f <= w[1].start_f));
        // The whole timeline: every clip. One frame inside the third clip: only it.
        assert_eq!(visible(v1, 0.0, 1e9), 0..v1.len());
        let mid = (v1[2].start_f + v1[2].end_f) / 2.0;
        assert_eq!(visible(v1, mid, mid), 2..3);
        // A cut is inside both clips that meet there.
        assert_eq!(visible(v1, v1[1].end_f, v1[1].end_f), 1..3);
        // Before the start and past the end: nothing.
        assert!(visible(v1, -100.0, -1.0).is_empty());
        assert!(visible(v1, 1e9, 2e9).is_empty());
        assert_eq!(cache.clip(v1[3].id).map(|c| c.start), Some(v1[3].start));
        assert!(cache.edges.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(cache.edges.first(), Some(&Time::ZERO));

        // Labels: the name, then shorter forms, as fit_name would choose.
        let (names, chars) = name_forms("A001_06150832_C075");
        let c = LaneClip {
            names,
            name_chars: chars,
            ..v1[0].clone()
        };
        for width in [10.0, 40.0, 80.0, 200.0, 400.0] {
            assert_eq!(
                c.label(width).map(|s| s.to_string()),
                crate::ui::fit_name("A001_06150832_C075", width - 10.0, LABEL_CHAR_W),
                "{width}"
            );
        }
    }

    #[test]
    fn vertical_scroll_stays_within_the_tracks() {
        assert_eq!(clamp_scroll(50.0, 300.0, 200.0), 50.0);
        assert_eq!(clamp_scroll(150.0, 300.0, 200.0), 100.0);
        assert_eq!(clamp_scroll(-5.0, 300.0, 200.0), 0.0);
        assert_eq!(clamp_scroll(40.0, 100.0, 200.0), 0.0, "nothing to scroll");
    }
}
