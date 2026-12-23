//! Marks over the lanes: the limit an edge stopped at, the cut a command could not use, the
//! line a drag snapped to and the length of a transition while its end is dragged.
//!
//! Like everything in the lanes, positions are whole pixels of the lanes' coordinates.

use fc_core::ClipId;
use fc_timeline::{Edge, Sequence};
use gpui::{
    App, BorderStyle, Bounds, Hsla, PathBuilder, Pixels, Point, SharedString, TextAlign, TextRun,
    Window, fill, point, px, quad, size,
};

use super::TimelineDrag;
use super::chips::ChipPaint;
use super::edge::{EdgeKind, edge_time};
use super::paint::{RowPaint, offset};
use super::tool_drag::Over;
use crate::selection::{EditSide, next_clip, previous_clip};
use crate::theme::{Theme, mono_font};
use crate::timecode::copy_time;
use crate::ui::TEXT_TINY;
use crate::workspace::Workspace;

/// How thick a mark on an edge or a cut is.
const BAR_W: f32 = 2.0;
/// How far a bracket's feet reach along its clip.
const FOOT_W: f32 = 5.0;
/// The triangles at the ends of the snap line.
const SNAP_TIP: f32 = 5.0;
const READOUT_H: f32 = 14.0;

/// The pixel column left free between clips that meet at `x` (see `clip_box`).
fn gap(x: f64) -> f32 {
    x.round() as f32 - 1.0
}

/// A bar along a clip's edge at `x`, inside the clip: left of the gap for its out point,
/// right of it for its in point.
pub(super) fn edge_bar(x: f64, edge: Edge, side: (f32, f32)) -> Bounds<Pixels> {
    edge_bar_at(gap(x), edge, side)
}

/// [`edge_bar`] next to the free pixel column `gap`.
pub(super) fn edge_bar_at(gap: f32, edge: Edge, (top, height): (f32, f32)) -> Bounds<Pixels> {
    let left = match edge {
        Edge::Out => gap - BAR_W,
        Edge::In => gap + 1.0,
    };
    Bounds::new(point(px(left), px(top)), size(px(BAR_W), px(height)))
}

/// The bracket on a selected edge at `x`: a bar along it with a foot at each end, open toward
/// the clip.
pub(super) fn bracket(x: f64, edge: Edge, side: (f32, f32)) -> [Bounds<Pixels>; 3] {
    let bar = edge_bar(x, edge, side);
    let left = match edge {
        Edge::Out => bar.right() - px(FOOT_W),
        Edge::In => bar.origin.x,
    };
    let foot = |y| Bounds::new(point(left, y), size(px(FOOT_W), px(BAR_W)));
    [bar, foot(bar.origin.y), foot(bar.bottom() - px(BAR_W))]
}

/// A bar over the cut at `x`.
pub(super) fn cut_bar(x: f64, (top, height): (f32, f32)) -> Bounds<Pixels> {
    Bounds::new(point(px(gap(x)), px(top)), size(px(BAR_W), px(height)))
}

/// The bar over the cut at `x` that a transition would be dropped on, wider than a
/// [`cut_bar`] by a pixel on its left.
fn drop_bar(x: f64, side: (f32, f32)) -> Bounds<Pixels> {
    let bar = cut_bar(x, side);
    Bounds::from_corners(bar.origin - point(px(1.), px(0.)), bar.bottom_right())
}

/// Whether the edit point is at a cut of `refused` (cuts are named by the clip before them).
fn on_refused_cut(seq: &Sequence, (clip, side): (ClipId, EditSide), refused: &[ClipId]) -> bool {
    let before = match side {
        EditSide::Out | EditSide::Both => Some(clip),
        EditSide::In => previous_clip(seq, clip).map(|c| c.id),
    };
    before.is_some_and(|c| refused.contains(&c))
}

/// A bar over one end of a chip.
pub(super) fn chip_cap(chip: Bounds<Pixels>, end: Edge) -> Bounds<Pixels> {
    let left = match end {
        Edge::In => chip.origin.x,
        Edge::Out => chip.right() - px(BAR_W),
    };
    Bounds::new(
        point(left, chip.origin.y),
        size(px(BAR_W), chip.size.height),
    )
}

/// The length of a transition above its dragged end.
pub(super) struct Readout {
    pub text: SharedString,
    /// The middle of its bottom edge.
    pub at: Point<Pixels>,
}

/// Everything drawn over the clips and chips, worked out when the lanes are rebuilt.
pub(super) struct Marks {
    /// Bars in their colors.
    pub bars: Vec<(Bounds<Pixels>, Hsla)>,
    /// The line at what the drag snapped to.
    pub snap: Option<f32>,
    pub readout: Option<Readout>,
    accent: Hsla,
    chip: Hsla,
    chip_border: Hsla,
    text: Hsla,
}

impl Marks {
    pub fn new(theme: &Theme) -> Marks {
        Marks {
            bars: Vec::new(),
            snap: None,
            readout: None,
            accent: theme.accent,
            chip: theme.bar,
            chip_border: theme.border,
            text: theme.text,
        }
    }

    /// The snap line at `x`, on the same column as the playhead there.
    pub fn snap_at(&mut self, x: f64, lanes_w: f64) {
        self.snap = (0.0..=lanes_w).contains(&x).then(|| x.round() as f32);
    }

    pub fn paint(&self, lanes: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        for (bar, color) in &self.bars {
            window.paint_quad(fill(offset(*bar, lanes.origin), *color));
        }
        if let Some(x) = self.snap {
            let x = lanes.origin.x + px(x);
            // The lanes can be taller than the panel: the tips stay in view.
            let seen = lanes.intersect(&window.content_mask().bounds);
            window.paint_quad(fill(
                Bounds::new(point(x, seen.origin.y), size(px(1.), seen.size.height)),
                self.accent,
            ));
            for (y, tip) in [(seen.origin.y, SNAP_TIP), (seen.bottom(), -SNAP_TIP)] {
                let mid = x + px(0.5);
                let mut path = PathBuilder::fill();
                path.move_to(point(mid - px(SNAP_TIP), y));
                path.line_to(point(mid + px(SNAP_TIP), y));
                path.line_to(point(mid, y + px(tip)));
                path.close();
                if let Ok(path) = path.build() {
                    window.paint_path(path, self.accent);
                }
            }
        }
        if let Some(readout) = &self.readout {
            self.paint_readout(readout, lanes, window, cx);
        }
    }

    fn paint_readout(
        &self,
        readout: &Readout,
        lanes: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let run = TextRun {
            len: readout.text.len(),
            font: mono_font(),
            color: self.text,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line =
            window
                .text_system()
                .shape_line(readout.text.clone(), px(TEXT_TINY), &[run], None);
        let width = line.width.ceil() + px(8.);
        let most = (lanes.size.width - width).max(px(0.));
        let left = (readout.at.x - width / 2.).round().clamp(px(0.), most);
        let chip = Bounds::new(
            lanes.origin + point(left, readout.at.y - px(READOUT_H)),
            size(width, px(READOUT_H)),
        );
        window.paint_quad(quad(
            chip,
            px(3.),
            self.chip,
            px(1.),
            self.chip_border,
            BorderStyle::Solid,
        ));
        let _ = line.paint(
            chip.origin + point(px(4.), px(0.)),
            chip.size.height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
}

impl Workspace {
    /// What is drawn over the lanes now, given the rows and chips worked out for them.
    pub(super) fn lane_marks(
        &self,
        rows: &[RowPaint],
        chips: &[ChipPaint],
        lanes_w: f64,
        theme: &Theme,
    ) -> Marks {
        let mut marks = Marks::new(theme);
        let scale = &self.tl.scale;
        let seq = self.shown_sequence();
        let row = |clip: ClipId| {
            let track = seq.track_of(clip)?.id();
            rows.iter().find(|r| r.track == track)
        };
        let refused = self.refused_cuts();
        if let Some((clip, side)) = self.selection.edit_point() {
            // The brackets would hide the bar of a refused cut, so they say it themselves.
            let color = if on_refused_cut(seq, (clip, side), refused) {
                theme.error
            } else {
                theme.accent
            };
            let next = next_clip(seq, clip).map(|c| c.id);
            let sides = match side {
                EditSide::Out => [Some((clip, Edge::Out)), None],
                EditSide::In => [Some((clip, Edge::In)), None],
                EditSide::Both => [Some((clip, Edge::Out)), next.map(|c| (c, Edge::In))],
            };
            for (clip, edge) in sides.into_iter().flatten() {
                if let (Some(row), Some(at)) = (row(clip), edge_time(seq, clip, edge)) {
                    let lines = bracket(scale.x_of(at), edge, row.clips());
                    marks.bars.extend(lines.map(|b| (b, color)));
                }
            }
        }
        // As many as there are cuts, when a command was used on the whole film.
        for (track, clip) in seq.clips_of(refused) {
            let x = scale.x_of(clip.timeline_end());
            if (-1.0..=lanes_w + 1.0).contains(&x)
                && let Some(row) = rows.iter().find(|r| r.track == track.id())
            {
                marks.bars.push((cut_bar(x, row.clips()), theme.error));
            }
        }
        if let Some(Over::Cut(cut)) = self.held_tool().map(|drag| drag.over)
            && let (Some(row), Some(c)) = (row(cut), seq.clip(cut))
        {
            let refused = self.tl.edit.shown.is_none();
            let color = if refused { theme.error } else { theme.accent };
            let bar = drop_bar(scale.x_of(c.timeline_end()), row.clips());
            marks.bars.push((bar, color));
        }
        if let Some(TimelineDrag::Edge(drag)) = &self.tl.drag {
            let stopped = drag.frames != drag.asked;
            let mut stop = |clip, edge| {
                if let (true, Some(row), Some(at)) =
                    (stopped, row(clip), edge_time(seq, clip, edge))
                {
                    let bar = edge_bar(scale.x_of(at), edge, row.clips());
                    marks.bars.push((bar, theme.error));
                }
            };
            match &drag.kind {
                &EdgeKind::Trim { clip, edge, .. } => stop(clip, edge),
                &EdgeKind::Roll { clip } => {
                    stop(clip, Edge::Out);
                    if let Some(next) = next_clip(seq, clip) {
                        stop(next.id, Edge::In);
                    }
                }
                // The side that ran out of frames: earlier ones come in at the head.
                &EdgeKind::Slip { clip } => {
                    let early = drag.asked > 0;
                    stop(clip, if early { Edge::In } else { Edge::Out });
                }
                EdgeKind::Transition { id, end, .. } => {
                    let chip = chips.iter().find(|c| c.id == *id);
                    if let (true, Some(chip), Some(tr)) = (drag.active, chip, seq.transition(*id)) {
                        let cap = chip_cap(chip.at.bounds(), *end);
                        if stopped {
                            marks.bars.push((cap, theme.error));
                        }
                        marks.readout = Some(Readout {
                            text: copy_time(tr.duration, seq.frame_rate()).into(),
                            at: point(cap.center().x, cap.origin.y - px(2.)),
                        });
                    }
                }
            }
        }
        if let Some(at) = self.tl.edit.snapped {
            marks.snap_at(scale.x_of(at), lanes_w);
        }
        marks
    }
}

#[cfg(test)]
mod tests {
    use super::super::VIDEO_ROW;
    use super::super::paint::clip_box;
    use super::*;
    use crate::timescale::TimeScale;
    use fc_core::FrameRate;
    use fc_timeline::TrackKind;

    /// Bars lie on the clips they are about, at every zoom, and a cut's bar on the gap.
    #[test]
    fn bars_lie_on_their_clips() {
        let rate = FrameRate::FPS_24;
        let at = |n| rate.time_of_frame(n);
        for px_per_frame in [0.7, 1.0, 3.3, 12.0] {
            let scale = TimeScale {
                rate,
                px_per_frame,
                scroll_frames: 3.0,
            };
            let clip = |from: i64, len: i64| {
                let b = clip_box(
                    &scale,
                    at(from),
                    at(len),
                    TrackKind::Video,
                    1000.0,
                    VIDEO_ROW,
                )
                .unwrap();
                (px(b.left), px(b.left + b.width))
            };
            let (a, b) = (clip(10, 40), clip(50, 40));
            let x = scale.x_of(at(50));
            let side = (3.0, VIDEO_ROW - 6.0);
            let out = edge_bar(x, Edge::Out, side);
            assert_eq!(out.right(), a.1, "{px_per_frame}");
            let head = edge_bar(x, Edge::In, side);
            assert_eq!(head.origin.x, b.0, "{px_per_frame}");
            let cut = cut_bar(x, side);
            assert_eq!((cut.origin.x, cut.right()), (a.1, b.0 + px(1.)));
            assert_eq!((out.origin.y, out.size.height), (px(3.), px(38.)));
        }
        // A bracket's feet reach into the clip it selects, never over the cut.
        let (x, side) = (100.0, (3.0, 38.0));
        let [bar, top, bottom] = bracket(x, Edge::Out, side);
        assert_eq!(bar, edge_bar(x, Edge::Out, side));
        assert_eq!((top.right(), top.origin.y), (bar.right(), px(3.)));
        assert_eq!((bottom.right(), bottom.bottom()), (bar.right(), px(41.)));
        let [bar, top, bottom] = bracket(x, Edge::In, side);
        assert_eq!(
            (top.origin.x, bottom.origin.x),
            (bar.origin.x, bar.origin.x)
        );
        assert_eq!(top.size, size(px(5.), px(2.)));

        let chip = Bounds::new(point(px(20.), px(5.)), size(px(30.), px(14.)));
        assert_eq!(chip_cap(chip, Edge::In).origin.x, px(20.));
        assert_eq!(chip_cap(chip, Edge::Out).right(), px(50.));
    }

    /// Whichever side of a refused cut is selected, its bracket shows it; other cuts' don't.
    #[test]
    fn brackets_know_a_refused_cut() {
        let p = crate::demo::demo().project;
        let seq = p.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let v: Vec<ClipId> = v1.clips().iter().map(|c| c.id).collect();
        let refused = [v[1]];
        for (point, there) in [
            ((v[1], EditSide::Both), true),
            ((v[1], EditSide::Out), true),
            ((v[2], EditSide::In), true),
            ((v[1], EditSide::In), false),
            ((v[2], EditSide::Out), false),
            ((v[0], EditSide::In), false),
        ] {
            assert_eq!(on_refused_cut(seq, point, &refused), there, "{point:?}");
            assert!(!on_refused_cut(seq, point, &[]));
        }
    }
}
