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
mod headers;
mod held;
mod lanes;
mod marks;
mod media_drag;
mod move_drag;
mod paint;
mod scrub;
mod tool_drag;
mod transitions;
mod trim_view;
mod trims;
mod zones;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use fc_core::{ClipId, MediaId, Time, TrackId};
use fc_timeline::TrackKind;
use gpui::{
    AnyElement, BorderStyle, Bounds, Context, Corners, CursorStyle, Hsla, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, PinchEvent, Pixels, Point, RenderImage, ScrollDelta,
    ScrollEvent, Styled, Window, canvas, div, fill, point, prelude::*, px, quad, size,
    transparent_black,
};

use crate::commands;
use crate::icons::Icon;
use crate::library::{HeadKey, Library};
use crate::media::MediaItem;
use crate::stats;
use crate::theme::Theme;
use crate::timecode::timecode;
use crate::ui::clip_decor::{ClipDecor, ClipExtras};
use crate::ui::fades::FadePaint;
use crate::ui::menu::{MenuItem, MenuRow};
use crate::ui::panel::{self, Panels};
use crate::ui::timecode_entry::TimecodeBox;
use crate::ui::wave_tiles::failure_tip;
use crate::ui::{
    HEADER, TEXT_SMALL, action_tooltip, header_note, header_title, icon_button, icon_toggle,
    keycap, panel_header, separator,
};
use crate::workspace::{DividerKind, Workspace};

use chips::{ChipColors, ChipLook, ChipPaint, LaneTicks};
use drag::Placement;
pub use drag::{EditUi, TimelineDrag};
use headers::{OFF, is_off};
pub use lanes::LaneCache;
use lanes::{LaneClip, LaneTrack, LaneTransition, drawn_transitions, visible};
use paint::{
    ClipBox, ClipPaint, LaneColors, LanePixel, LanesPaint, Promote, RowPaint, Target, clip_box,
    paint_lanes, paint_ruler, prepaint_lanes,
};
use zones::{Zone, ZoneClip, lane_zones};

pub const RULER_H: f32 = 26.0;
/// Track heights when the panel is small. Tracks grow together to fill a taller panel, up to
/// `ROW_FILL_MAX` times these; the panel is never taller than that.
pub const VIDEO_ROW: f32 = 44.0;
pub const AUDIO_ROW: f32 = 34.0;
const ROW_FILL_MAX: f32 = 1.8;
/// Clip label strip.
pub(crate) const LABEL_H: f32 = 16.0;
/// Snap distance in pixels.
const SNAP_PX: f64 = 8.0;
/// A press turns into a move after this many pixels.
const DRAG_START_PX: f32 = 3.0;
/// Clips this far beyond the lanes' edges are built too, so a small scroll shows no gap.
const CULL_MARGIN_PX: f64 = 48.0;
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

/// What the lanes look up for each clip they draw, gathered once per rebuild: none of it may
/// be searched for every clip on screen.
struct Values {
    selected: HashSet<ClipId>,
    /// What clips show while a value of theirs is dragged.
    live: HashMap<ClipId, ClipExtras>,
    /// See [`offline_sources`]: usually none.
    offline: HashSet<MediaId>,
}

/// The sources whose clips can't be shown: nothing at their path, or not what the project
/// knows.
fn offline_sources(media: &[MediaItem]) -> HashSet<MediaId> {
    let offline = media.iter().filter(|m| m.state.is_offline());
    offline.map(|m| m.id).collect()
}

fn clip_color(
    kind: TrackKind,
    generator: bool,
    offline: bool,
    selected: bool,
    theme: &Theme,
) -> Hsla {
    let (plain, chosen) = match kind {
        _ if offline => (theme.clip_offline, theme.clip_offline_selected),
        TrackKind::Video if generator => (theme.clip_title, theme.clip_title_selected),
        TrackKind::Video => (theme.clip_video, theme.clip_video_selected),
        TrackKind::Audio => (theme.clip_audio, theme.clip_audio_selected),
    };
    if selected { chosen } else { plain }
}

/// The scroll offset that keeps `0..content` inside a view `view` tall.
fn clamp_scroll(scroll: f32, content: f32, view: f32) -> f32 {
    scroll.clamp(0.0, (content - view).max(0.0))
}

impl Workspace {
    /// Brings the lane cache up to date if the project or the media names changed since it was
    /// built.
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
        let names = crate::names::media_names(&self.media, &self.project);
        self.tl.cache.update(seq, names);
        self.tl.cache.key = Some(key);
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

    /// Width of the track headers: ID, name and the track's buttons.
    pub(crate) fn track_header_width(&self) -> f32 {
        self.frame_layout.track_header_width
    }

    /// Width of the ruler and the lanes: what the headers and the line next to them leave.
    fn track_area_width(&self, window: &Window) -> f64 {
        f64::from((self.timeline_width(window) - self.track_header_width() - 1.0).max(0.0))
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

    /// A press in the lanes, on `target` or on empty space. Returns whether it did something.
    fn lane_pressed(
        &mut self,
        target: Option<Target>,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // A second button does nothing while the first holds something.
        if e.button != MouseButton::Left && self.tl.drag.is_some() {
            return true;
        }
        match (e.button, target) {
            (MouseButton::Left, Some(Target::Clip(id, Zone::Body))) => {
                self.start_clip_drag(id, e, window, cx)
            }
            (MouseButton::Left, Some(Target::Clip(id, zone))) => self.edge_pressed(id, zone, e, cx),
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
        let mut rows = vec![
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
        ];
        rows.extend(self.copy_menu_rows(mac));
        rows.push(MenuRow::Separator);
        rows.extend(self.grade_menu_rows(mac));
        rows.extend([
            MenuRow::Separator,
            row(
                "Select all clips",
                commands::command_for::<commands::SelectAll>(),
            ),
        ]);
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
            self.zoom_timeline(factor, anchor, width);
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
                let from = self.tl.scroll_y;
                self.tl.scroll_y = clamp_scroll(from + down as f32, content, self.tl.view_h);
                // Where the tracks are now, for who asks before they are drawn there.
                let mut lanes = self.tl.lanes.get();
                lanes.origin.y -= px(self.tl.scroll_y - from);
                self.tl.lanes.set(lanes);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// A trackpad pinch zooms around its center.
    fn timeline_pinch(&mut self, e: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let width = self.lanes_width().max(1.0);
        let anchor = self.lanes_x(e.position.x).clamp(0.0, width);
        self.zoom_timeline(f64::from(1.0 + e.delta).max(0.1), anchor, width);
        cx.stop_propagation();
        cx.notify();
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
        values: &Values,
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
        let selected = values.selected.contains(&clip.id);
        // A level being dragged shows on its clips too.
        let extras = values.live.get(&clip.id).unwrap_or(&clip.extras);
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
        let offline = !clip.generator && values.offline.contains(&clip.media);
        let decor = ClipDecor::new(extras, b.width, theme)
            .offline(offline)
            .clear_of(handle.map(|x| x - b.left));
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
        let color = clip_color(kind, clip.generator, offline, selected, theme);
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
            .add_f32(self.track_header_width())
            .add(&self.selection)
            .add(cx.global::<Theme>().dark)
            .add(self.page as u8)
            .add(self.live.key())
            .add(self.waves.key())
            .add(self.levels.handles.key())
            // Frames at clips' heads are asked for only while nothing plays.
            .add(self.timeline_rate.is_zero() && self.source_rate.is_zero());
        // An edit in progress counts its changes itself.
        h.add(self.tl.drag.as_ref().is_some_and(TimelineDrag::edits))
            .add(self.tl.edit.revision)
            .add(self.tl.edit.ripples())
            .add(self.refused_cuts());
        h.add(self.focus_track())
            .add(self.tl.edit.renaming.as_ref().map(|r| r.track))
            // What is held over the lanes follows a switch of snapping, and the lanes.
            .add(self.tl.snapping)
            .add(self.holds_something().then(|| self.lanes_top()))
            // One that opens ends a drag, as the window is drawn.
            .add(self.overlay_focus().is_some());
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
        let width = self.track_area_width(window);
        let scale = self.tl.scale;
        let placements = self.drag_placements();
        let (moved, moved_by) = self.moved_transitions();
        // In frames of the sequence that is drawn: the first shot held over it may give it
        // another rate.
        let frames = self.shown_sequence().frame_rate().as_f64() / scale.rate.as_f64();
        let margin = CULL_MARGIN_PX / scale.px_per_frame;
        let from = (scale.scroll_frames - margin) * frames;
        let to = (scale.scroll_frames + width / scale.px_per_frame + margin) * frames;
        // Clips held over the lanes are what is selected once they are dropped.
        let selected = match self.tl.edit.placed.as_slice() {
            [] => self.selection.clips(),
            placed => placed,
        };
        let values = Values {
            selected: selected.iter().copied().collect(),
            live: self.live_sequence().map_or_else(HashMap::new, |live| {
                self.tl.cache.live_extras(self.sequence(), live)
            }),
            offline: offline_sources(&self.media),
        };
        let known = std::mem::take(&mut self.tl.cache.tracks);
        // An edge being dragged shows the tracks as it would leave them.
        let previewed = self.tl.edit.shown.as_ref().map(|s| s.tracks.clone());
        let previewing = previewed.is_some();
        let tracks = previewed.unwrap_or_else(|| known.clone());
        let mut headers = Vec::with_capacity(tracks.len());
        let mut rows = Vec::with_capacity(tracks.len());
        let mut clips = Vec::new();
        let mut zones = Vec::new();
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
            let any_solo = tracks.iter().any(|t| t.kind == track.kind && t.flags.solo);
            let dim = if is_off(flags, any_solo) { OFF } else { 1.0 };
            let mut grips = Vec::new();
            let shown = visible(&track.clips, from, to);
            let mut pixel = LanePixel::default();
            for (i, c) in track
                .clips
                .iter()
                .enumerate()
                .take(shown.end)
                .skip(shown.start)
            {
                let ghost = placements.contains_key(&c.id);
                let p = Placement {
                    track: track.id,
                    start: c.start,
                    duration: c.duration,
                };
                let b = clip_box(&scale, c.start, c.duration, track.kind, width, h);
                let selected = values.selected.contains(&c.id);
                let offline = values.offline.contains(&c.media);
                let look = [ghost, c.generator, offline];
                if b.as_ref().is_some_and(|b| pixel.covers(b, selected, look)) {
                    continue;
                }
                let head = match b {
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
                let painted = self.clip_paint(
                    c,
                    p,
                    track.kind,
                    top,
                    h,
                    width,
                    head,
                    opacity,
                    interactive,
                    &values,
                    &theme,
                );
                if let Some(clip) = painted.as_ref().filter(|_| interactive && !dragging) {
                    let next = track.clips.get(i + 1);
                    grips.push(ZoneClip {
                        id: c.id,
                        bounds: clip.bounds,
                        edges: clip.edges,
                        meets_next: next.is_some_and(|n| n.start == c.start + c.duration),
                    });
                }
                clips.extend(painted);
            }
            zones.extend(lane_zones(&grips));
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
                clips.extend(self.clip_paint(
                    &c, *p, track.kind, top, h, width, head, dim, false, &values, &theme,
                ));
            }
            let before = known.iter().find(|t| t.id == track.id);
            let removing = &self.tl.edit.removing;
            // Those between dragged clips go with them.
            let along: Vec<LaneTransition> = (tracks.iter().filter(|_| !moved.is_empty()))
                .flat_map(|t| &t.transitions)
                .filter(|tr| moved.get(&tr.id) == Some(&track.id))
                .map(|tr| tr.moved(moved_by, scale.rate))
                .collect();
            let here = drawn_transitions(track, before.map(Rc::as_ref), removing, from, to);
            let here = here.filter(|(tr, _)| !moved.contains_key(&tr.id));
            let mut ticks = LaneTicks::default();
            chips.extend(here.chain(along.iter().map(|tr| (tr, false))).filter_map(
                |(tr, removed)| {
                    let look = if removed {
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
                    .filter(|chip| !ticks.crowded(chip))
                },
            ));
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
        self.finish_waves(window, cx);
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
                // Over the lanes only: in a narrow window it would cover the track headers.
                .left(px(self.track_header_width() + 1.0))
                .flex()
                .flex_wrap()
                .content_center()
                .items_center()
                .justify_center()
                .gap_1p5()
                .px_3()
                .overflow_hidden()
                .text_size(px(TEXT_SMALL))
                .text_color(theme.text_dim)
                .child("Drag clips here from Media, or select one, mark")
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
                .child("to append it")
        });

        let painted = Rc::new(LanesPaint {
            rows,
            clips,
            chips,
            colors: LaneColors::new(&theme),
            chip_colors: ChipColors::new(&theme),
            marks,
            hover: !dragging && !self.levels.handles.is_held() && self.menu.is_none(),
            zones,
            ripple: self.tl.edit.ripples(),
            swap: self.tl.edit.swap,
            holding: self.held_cursor(),
        });
        let tip = self.zone_tip(&painted, window);
        let lanes = self.lanes_element(painted, top, window, cx).children(tip);
        let content = div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(-self.tl.scroll_y))
            .flex()
            .child(
                div()
                    .w(px(self.track_header_width()))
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
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let ws = cx.entity().downgrade();
        let lanes_cell = Rc::clone(&self.tl.lanes);
        let promote = Promote {
            heads: self.library.head_frames().clone(),
            posters: self.library.thumbnails().clone(),
        };
        let silent = painted.clips.iter().filter_map(|c| {
            let why = c.wave.as_ref()?.failure()?.clone();
            Some(failure_tip(c.id, c.bounds, why))
        });
        let silent: Vec<_> = silent.collect();
        let fades = painted.clips.iter().filter(|c| c.interactive);
        let fades = fades.filter_map(|c| {
            let fades = c.fades.as_ref().filter(|f| f.has_handles())?;
            Some((c.bounds, fades.clone()))
        });
        let handles = self.fade_handles(fades.collect(), window, cx);
        div()
            .flex_1()
            .min_w_0()
            .h(px(height))
            .relative()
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
            .children(silent)
            .child(handles)
    }

    /// The ruler panel's key: its zoom, scroll and the timeline's marks.
    pub(crate) fn ruler_key(&self, h: &mut panel::KeyHasher) {
        let marks = self.timeline_marks;
        h.add_f64(self.tl.scale.px_per_frame)
            .add_f64(self.tl.scale.scroll_frames)
            .add_f32(self.track_header_width())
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
        let width = self.track_area_width(window);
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
        // The timeline spans the window, or a known part of it, so its track area width is
        // known before layout.
        let header_w = self.track_header_width();
        let width = self.track_area_width(window);
        if !self.tl.fitted && width > 0.0 {
            let d = self.sequence().duration();
            self.tl.scale.fit(d, width);
            self.tl.fitted = true;
        }
        // Tracks grow to fill the panel, so a short sequence leaves no empty band below; a
        // panel too short for them scrolls.
        let lanes_h = height - HEADER - RULER_H - 1.0;
        self.tl.row_fill = self.row_fill_for(lanes_h);
        // The strips for new tracks move the tracks down, but don't change their height.
        let (over, under) = self.track_strips();
        self.tl.view_h = (lanes_h - over - under).max(0.0);
        let content = self.rows_height();
        self.tl.scroll_y = clamp_scroll(self.tl.scroll_y, content, self.tl.view_h);
        self.refresh_lane_cache();
        let scale = self.tl.scale;
        let rate = self.rate();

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
            .top_0()
            .left_0()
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
                    .w(px(header_w))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .bg(theme.bar)
                    .child(self.render_timecode(TimecodeBox::Ruler, TEXT_SMALL, theme, cx)),
            )
            .child(div().w(px(1.)).h_full().flex_none().bg(theme.border))
            .child(ruler);

        // The lanes, cached, with the playhead's line drawn over them.
        let line = on_screen.then(|| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(header_w + 1.0 + px_x))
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

        // Dragging the line right of the headers resizes them. The handle lies on their side
        // of it: the lanes begin with the first clip's head, which is trimmed there.
        let resize = self
            .divider_handle(DividerKind::TrackHeaders, cx)
            .left(px(header_w - 4.0))
            .w(px(5.));
        let (new_video, new_audio) = self.new_track_strips(theme);
        let tracks = div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .child(ruler_row)
            .children(new_video)
            .child(body)
            .children(new_audio)
            .child(resize);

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
            .child(self.mode_switch(theme, mac, cx))
            .child(separator(theme))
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
                .child(tracks),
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

    #[test]
    fn clips_of_offline_sources_look_different() {
        use crate::media::SourceState;
        let with = |id, state| MediaItem {
            state,
            ..MediaItem::new(MediaId(id), "C0075.MOV")
        };
        let media = [
            with(1, SourceState::Ready),
            with(2, SourceState::Checking),
            with(3, SourceState::Missing),
            with(4, SourceState::Unreadable("It is damaged.".into())),
            with(5, SourceState::Changed(Vec::new())),
        ];
        let offline = offline_sources(&media);
        let marked = media.each_ref().map(|m| offline.contains(&m.id));
        assert_eq!(marked, [false, false, true, true, true]);
        for theme in [Theme::dark(), Theme::light()] {
            for kind in [TrackKind::Video, TrackKind::Audio] {
                for selected in [false, true] {
                    assert_ne!(
                        clip_color(kind, false, true, selected, &theme),
                        clip_color(kind, false, false, selected, &theme)
                    );
                }
            }
        }
    }
}
