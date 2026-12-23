//! Transition chips: a transition drawn across the bottom of its two clips, over the time it
//! covers. Zoomed out, where a chip would be too narrow to read, it is a tick at the cut.
//!
//! The geometry is plain functions of the zoom and the row, in the lanes' coordinates.

use fc_core::Time;
use fc_timeline::{Alignment, Edge, TrackKind, TransitionId, TransitionKind};
use gpui::{
    App, BorderStyle, Bounds, ContentMask, FontWeight, Hsla, PathBuilder, Pixels, Point,
    SharedString, Window, fill, point, px, quad, size,
};

use super::lanes::LaneTransition;
use super::paint::{offset, paint_text};
use crate::theme::Theme;
use crate::timescale::TimeScale;
use crate::ui::TEXT_TINY;

/// Chip heights on video and audio rows.
const CHIP_VIDEO_H: f32 = 14.0;
const CHIP_AUDIO_H: f32 = 10.0;
/// Narrower than this, a chip is a tick of [`TICK_W`] at the cut.
const CHIP_MIN_W: f64 = 9.0;
const TICK_W: f32 = 3.0;
/// What stays free between two ticks.
const TICK_GAP: f32 = 2.0;
/// A chip this wide names itself.
const LABEL_MIN_W: f64 = 64.0;
/// The grab zone at each end of a chip.
const END_GRAB: f32 = 4.0;
/// How far outside the lanes a chip that runs off screen is still drawn, so its border's end
/// is never seen there.
const OVERDRAW: f64 = 8.0;

/// What a chip draws and says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChipKind {
    Dissolve,
    DipBlack,
    DipWhite,
    /// A kind from a newer Framecut, which plays as a dissolve.
    Other,
}

impl ChipKind {
    pub fn of(kind: &TransitionKind) -> ChipKind {
        match kind {
            TransitionKind::CrossDissolve => ChipKind::Dissolve,
            TransitionKind::DipToBlack => ChipKind::DipBlack,
            TransitionKind::DipToWhite => ChipKind::DipWhite,
            _ => ChipKind::Other,
        }
    }

    fn word(self) -> &'static str {
        match self {
            ChipKind::Dissolve => "Dissolve",
            ChipKind::DipBlack => "Dip black",
            ChipKind::DipWhite => "Dip white",
            ChipKind::Other => "Transition",
        }
    }
}

/// How a chip stands out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChipLook {
    Normal,
    Selected,
    /// The drag in progress would remove it.
    Removed,
}

/// A chip's box and the lines in it, in whole pixels of the lanes' coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ChipBox {
    pub left: f32,
    pub width: f32,
    pub top: f32,
    pub height: f32,
    /// Too narrow for a chip: only a tick at the cut.
    pub tick: bool,
    /// The pixel column between the two clips.
    pub cut: f32,
    /// Where the glyph's lines start, turn and end. Off screen they are not cut to the box, so
    /// a slope stays right however far the chip runs on.
    glyph: [f64; 3],
    /// Whether its start and its end are on screen.
    pub ends: (bool, bool),
}

/// The chip of a transition from `start` to `end` around `cut`, on a row `row_h` tall at
/// `row_top` in lanes `lanes_w` wide; `None` when it is off screen. It lies along the bottom of
/// its clips, one pixel inside them.
#[allow(clippy::too_many_arguments)]
pub(super) fn chip_box(
    scale: &TimeScale,
    (start, cut, end): (Time, Time, Time),
    turn: Time,
    kind: TrackKind,
    row_top: f32,
    row_h: f32,
    lanes_w: f64,
) -> Option<ChipBox> {
    let height = match kind {
        TrackKind::Video => CHIP_VIDEO_H,
        TrackKind::Audio => CHIP_AUDIO_H,
    };
    // A clip's box ends 3 px above its row's bottom (see `clip_box`).
    let top = row_top + row_h - 3.0 - 1.0 - height;
    // Like the clips: a box ends one pixel before the time it runs to.
    let (x0, x1) = (scale.x_of(start).round(), scale.x_of(end).round() - 1.0);
    let cut_x = scale.x_of(cut).round() - 1.0;
    if x1 < -OVERDRAW || x0 > lanes_w + OVERDRAW {
        return None;
    }
    let tick = x1 - x0 < CHIP_MIN_W;
    let (left, right) = if tick {
        (cut_x - 1.0, cut_x - 1.0 + f64::from(TICK_W))
    } else {
        (x0.max(-OVERDRAW), x1.min(lanes_w + OVERDRAW))
    };
    Some(ChipBox {
        left: left as f32,
        width: (right - left) as f32,
        top,
        height,
        tick,
        cut: cut_x as f32,
        glyph: [x0, scale.x_of(turn) - 0.5, x1],
        ends: (x0 >= -OVERDRAW, x1 <= lanes_w + OVERDRAW),
    })
}

impl ChipBox {
    pub fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(
            point(px(self.left), px(self.top)),
            size(px(self.width), px(self.height)),
        )
    }

    /// What a press at `p` (lanes' coordinates) takes hold of: `Some(None)` the chip,
    /// `Some(Some(end))` one of the `grabs` it can be dragged by. A tick is a little easier to
    /// hit than it looks, and has no ends.
    pub fn hit(&self, p: (f32, f32), grabs: (bool, bool)) -> Option<Option<Edge>> {
        let (x, y) = (p.0 - self.left, p.1 - self.top);
        if !(0.0..self.height).contains(&y) {
            return None;
        }
        if self.tick {
            return (-2.0..self.width + 2.0).contains(&x).then_some(None);
        }
        if !(0.0..self.width).contains(&x) {
            return None;
        }
        Some(if grabs.0 && x < END_GRAB {
            Some(Edge::In)
        } else if grabs.1 && x >= self.width - END_GRAB {
            Some(Edge::Out)
        } else {
            None
        })
    }

    /// The glyph's lines as points, cut to the box: a rising line for a dissolve, a V to
    /// black, its mirror to white. Sound crosses over (×) or fades through silence (V).
    fn glyph(&self, kind: ChipKind, track: TrackKind) -> Vec<[(f32, f32); 2]> {
        let [x0, turn, x1] = self.glyph;
        let (t, b) = (
            f64::from(self.top) + 1.5,
            f64::from(self.top + self.height) - 1.5,
        );
        let lines: Vec<[(f64, f64); 2]> = match (track, kind) {
            (TrackKind::Video, ChipKind::Dissolve | ChipKind::Other) => {
                vec![[(x0, b), (x1, t)]]
            }
            (TrackKind::Audio, ChipKind::Dissolve | ChipKind::Other) => {
                vec![[(x0, b), (x1, t)], [(x0, t), (x1, b)]]
            }
            (TrackKind::Video, ChipKind::DipWhite) => {
                vec![[(x0, b), (turn, t)], [(turn, t), (x1, b)]]
            }
            (_, ChipKind::DipBlack | ChipKind::DipWhite) => {
                vec![[(x0, t), (turn, b)], [(turn, b), (x1, t)]]
            }
        };
        let (lo, hi) = (f64::from(self.left), f64::from(self.left + self.width));
        lines
            .into_iter()
            .filter_map(|l| cut_line(l, lo, hi))
            .collect()
    }
}

/// The part of a line (left to right) between `lo` and `hi`.
fn cut_line([a, b]: [(f64, f64); 2], lo: f64, hi: f64) -> Option<[(f32, f32); 2]> {
    if b.0 <= lo || a.0 >= hi || b.0 <= a.0 {
        return None;
    }
    let at = |x: f64| a.1 + (b.1 - a.1) * (x - a.0) / (b.0 - a.0);
    let (x0, x1) = (a.0.max(lo), b.0.min(hi));
    Some([(x0 as f32, at(x0) as f32), (x1 as f32, at(x1) as f32)])
}

/// The ends of a transition the mouse can drag: both of a centered one, else the one away
/// from the cut.
pub(super) fn movable_ends(alignment: Alignment) -> (bool, bool) {
    match alignment {
        Alignment::Center => (true, true),
        Alignment::StartAtCut => (false, true),
        Alignment::EndAtCut => (true, false),
    }
}

/// `Dissolve 1:00`, when the chip has room for it.
fn chip_label(tr: &LaneTransition, track: TrackKind, width: f64) -> Option<SharedString> {
    (track == TrackKind::Video && width >= LABEL_MIN_W)
        .then(|| format!("{} {}", tr.kind.word(), tr.length).into())
}

/// One chip as the lanes paint it, worked out when the lanes are rebuilt.
pub(super) struct ChipPaint {
    pub id: TransitionId,
    pub at: ChipBox,
    pub look: ChipLook,
    /// Takes presses: not on a locked track, not during a drag.
    pub interactive: bool,
    /// Which ends can be dragged.
    pub grabs: (bool, bool),
    /// Below 1 on a track that is not seen or heard.
    opacity: f32,
    kind: ChipKind,
    track: TrackKind,
    label: Option<SharedString>,
}

impl ChipPaint {
    /// How `tr` is painted on a row `row_h` tall at `row_top`, or `None` when it is off screen.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tr: &LaneTransition,
        scale: &TimeScale,
        track: TrackKind,
        row_top: f32,
        row_h: f32,
        lanes_w: f64,
        look: ChipLook,
        opacity: f32,
        interactive: bool,
    ) -> Option<ChipPaint> {
        let at = chip_box(
            scale,
            (tr.start, tr.cut, tr.end),
            tr.turn,
            track,
            row_top,
            row_h,
            lanes_w,
        )?;
        let movable = movable_ends(tr.alignment);
        Some(ChipPaint {
            id: tr.id,
            at,
            look,
            interactive,
            grabs: (movable.0 && at.ends.0, movable.1 && at.ends.1),
            opacity,
            kind: tr.kind,
            track,
            label: chip_label(tr, track, f64::from(at.width)),
        })
    }
}

/// The last tick drawn on a lane. Zoomed far out, a film's many transitions have less room than
/// their ticks: drawn over each other they were one black bar along the clips.
#[derive(Default)]
pub(super) struct LaneTicks(Option<f32>);

impl LaneTicks {
    /// Whether `chip`, the next of its lane, is a tick without a gap to the one before. Those
    /// that stand out are always drawn.
    pub fn crowded(&mut self, chip: &ChipPaint) -> bool {
        self.crowds(&chip.at, chip.look)
    }

    fn crowds(&mut self, at: &ChipBox, look: ChipLook) -> bool {
        if !at.tick {
            return false;
        }
        let near = |last: f32| (at.left - last).abs() < TICK_W + TICK_GAP;
        if look == ChipLook::Normal && self.0.is_some_and(near) {
            return true;
        }
        self.0 = Some(at.left);
        false
    }
}

/// The colors chips are drawn in.
#[derive(Clone, Copy)]
pub(super) struct ChipColors {
    text: Hsla,
    line: Hsla,
    accent: Hsla,
    accent_soft: Hsla,
    error: Hsla,
}

impl ChipColors {
    pub fn new(theme: &Theme) -> ChipColors {
        ChipColors {
            text: theme.clip_text,
            line: theme.overlay_line,
            accent: theme.accent,
            accent_soft: theme.accent_soft,
            error: theme.error,
        }
    }
}

/// Paints `chip` with the lanes' top left at `origin`.
pub(super) fn paint_chip(
    chip: &ChipPaint,
    hovered: bool,
    colors: &ChipColors,
    origin: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let b = offset(chip.at.bounds(), origin);
    let see = match chip.look {
        ChipLook::Removed => 0.3,
        _ => chip.opacity,
    };
    let selected = chip.look == ChipLook::Selected;
    if chip.at.tick {
        let color = match chip.look {
            ChipLook::Selected => colors.accent,
            ChipLook::Removed => colors.error,
            ChipLook::Normal if hovered => colors.text.opacity(0.9),
            ChipLook::Normal => colors.text.opacity(0.6 * see),
        };
        window.paint_quad(fill(b, color));
        return;
    }
    let (body, border, glyph) = match chip.look {
        ChipLook::Selected => (colors.accent_soft, colors.accent, colors.accent),
        // The whole chip fades; its red border says why.
        ChipLook::Removed => (
            colors.text.opacity(0.16 * see),
            colors.error,
            colors.text.opacity(0.8 * see),
        ),
        ChipLook::Normal => (
            colors.text.opacity(0.16 * see),
            if hovered {
                colors.text.opacity(0.8)
            } else {
                colors.line.opacity(see)
            },
            colors.text.opacity(0.8 * see),
        ),
    };
    window.paint_quad(quad(b, px(2.), body, px(1.), border, BorderStyle::Solid));
    let inner = Bounds::new(
        b.origin + point(px(1.), px(1.)),
        size(b.size.width - px(2.), b.size.height - px(2.)),
    );
    window.with_content_mask(Some(ContentMask { bounds: inner }), |window| {
        let cut = Bounds::new(
            point(origin.x + px(chip.at.cut), b.origin.y),
            size(px(1.), b.size.height),
        );
        window.paint_quad(fill(cut, colors.text.opacity(0.6 * see)));
        // Behind a label the lines step back, so it reads.
        let glyph = if chip.label.is_some() && !selected {
            glyph.opacity(0.55)
        } else {
            glyph
        };
        for [from, to] in chip.at.glyph(chip.kind, chip.track) {
            let mut path = PathBuilder::stroke(px(1.));
            path.move_to(origin + point(px(from.0), px(from.1)));
            path.line_to(origin + point(px(to.0), px(to.1)));
            if let Ok(path) = path.build() {
                window.paint_path(path, glyph);
            }
        }
        if let Some(label) = &chip.label {
            let mut font = window.text_style().font();
            font.weight = FontWeight::MEDIUM;
            // The part of the chip on screen carries the label.
            let x = b.origin.x.max(origin.x) + px(5.);
            paint_text(
                label,
                point(x, b.origin.y),
                b.right() - x - px(4.),
                (px(TEXT_TINY), b.size.height),
                &font,
                colors.text.opacity(see),
                window,
                cx,
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::{AUDIO_ROW, VIDEO_ROW};
    use super::*;
    use fc_core::FrameRate;

    const LANES_W: f64 = 1000.0;

    fn at(frame: i64) -> Time {
        FrameRate::FPS_24.time_of_frame(frame)
    }

    fn scale(px_per_frame: f64, scroll_frames: f64) -> TimeScale {
        TimeScale {
            rate: FrameRate::FPS_24,
            px_per_frame,
            scroll_frames,
        }
    }

    /// A one-second transition centered on a cut at frame 100, on a row at y 50.
    fn centered(scale: &TimeScale, kind: TrackKind) -> Option<ChipBox> {
        let row = match kind {
            TrackKind::Video => VIDEO_ROW,
            TrackKind::Audio => AUDIO_ROW,
        };
        let span = (at(88), at(100), at(112));
        chip_box(scale, span, at(100), kind, 50.0, row, LANES_W)
    }

    /// Ticks keep a gap between them, but the selected one is never left out.
    #[test]
    fn crowded_ticks_are_left_out() {
        let s = scale(0.02, 0.0);
        let tick = |frame: i64| {
            let span = (at(frame - 6), at(frame), at(frame + 6));
            let video = TrackKind::Video;
            chip_box(&s, span, at(frame), video, 0.0, VIDEO_ROW, LANES_W).unwrap()
        };
        let mut lane = LaneTicks::default();
        // A dissolve every 2 px.
        let mut drawn = Vec::new();
        for i in 1..=7 {
            let look = match i {
                5 => ChipLook::Selected,
                _ => ChipLook::Normal,
            };
            if !lane.crowds(&tick(100 * i), look) {
                drawn.push(i);
            }
        }
        assert_eq!(drawn, [1, 4, 5]);
    }

    /// At every zoom a chip covers its transition's span to the pixel, meets its clips' boxes
    /// at the bottom, and its line runs down the gap between them.
    #[test]
    fn a_chip_covers_its_span_at_every_zoom() {
        for px_per_frame in [0.5, 1.0, 2.37, 4.0, 8.5] {
            let s = scale(px_per_frame, 0.0);
            let chip = centered(&s, TrackKind::Video).unwrap();
            assert!(!chip.tick, "{px_per_frame}");
            assert_eq!(chip.left, (88.0 * px_per_frame).round() as f32);
            assert_eq!(
                chip.left + chip.width,
                (112.0 * px_per_frame).round() as f32 - 1.0
            );
            assert_eq!(chip.cut, (100.0 * px_per_frame).round() as f32 - 1.0);
            assert_eq!(chip.height, CHIP_VIDEO_H);
            // One pixel above the clip's bottom edge, which is 3 px above the row's.
            assert_eq!(chip.top + chip.height, 50.0 + VIDEO_ROW - 4.0);
            let clip = super::super::paint::clip_box(
                &s,
                at(0),
                at(100),
                TrackKind::Video,
                LANES_W,
                VIDEO_ROW,
            )
            .unwrap();
            assert_eq!(chip.cut, clip.left + clip.width, "the gap after the clip");
        }
        // Audio rows have a lower chip, still under the 16 px label.
        let chip = centered(&scale(4.0, 0.0), TrackKind::Audio).unwrap();
        assert_eq!(chip.height, CHIP_AUDIO_H);
        assert!(chip.top >= 50.0 + 3.0 + super::super::LABEL_H);
        // One that starts at the cut lies over the incoming clip only.
        let s = scale(4.0, 0.0);
        let span = (at(100), at(100), at(124));
        let chip = chip_box(&s, span, at(112), TrackKind::Video, 0.0, VIDEO_ROW, LANES_W).unwrap();
        assert_eq!((chip.left, chip.width), (400.0, 95.0));
    }

    /// Below 9 px a chip is a 3 px tick on the cut, which has no ends to drag.
    #[test]
    fn a_narrow_chip_is_a_tick_at_the_cut() {
        // 24 frames at 0.45 px: 10.8 px; at 0.4 px: 9.6 px, one of them the gap.
        assert!(!centered(&scale(0.45, 0.0), TrackKind::Video).unwrap().tick);
        let tick = centered(&scale(0.2, 0.0), TrackKind::Video).unwrap();
        assert!(tick.tick);
        assert_eq!(tick.width, TICK_W);
        assert_eq!(tick.left + 1.0, tick.cut);
        let y = tick.top + 5.0;
        assert_eq!(tick.hit((tick.left, y), (true, true)), Some(None));
        assert_eq!(tick.hit((tick.left - 2.0, y), (true, true)), Some(None));
        assert_eq!(tick.hit((tick.left - 3.0, y), (true, true)), None);
        assert_eq!(tick.hit((tick.left + 5.0, y), (true, true)), None);
    }

    /// Off screen there is nothing; one that reaches in from outside is cut to the lanes, and
    /// an end that is off screen can't be dragged.
    #[test]
    fn chips_are_cut_to_the_lanes() {
        assert!(centered(&scale(4.0, 200.0), TrackKind::Video).is_none());
        assert!(centered(&scale(20.0, 0.0), TrackKind::Video).is_none());
        let from_left = centered(&scale(50.0, 95.0), TrackKind::Video).unwrap();
        assert_eq!(from_left.left, -OVERDRAW as f32);
        assert_eq!(from_left.ends, (false, true));
        let to_right = centered(&scale(50.0, 87.0), TrackKind::Video).unwrap();
        assert_eq!(to_right.left, 50.0);
        assert_eq!(to_right.left + to_right.width, (LANES_W + OVERDRAW) as f32);
        assert_eq!(to_right.ends, (true, false));
    }

    #[test]
    fn a_press_finds_the_end_or_the_chip() {
        let chip = centered(&scale(4.0, 0.0), TrackKind::Video).unwrap();
        let (l, r, y) = (chip.left, chip.left + chip.width, chip.top + 1.0);
        let both = movable_ends(Alignment::Center);
        assert_eq!(chip.hit((l, y), both), Some(Some(Edge::In)));
        assert_eq!(chip.hit((l + 3.9, y), both), Some(Some(Edge::In)));
        assert_eq!(chip.hit((l + 4.0, y), both), Some(None));
        assert_eq!(chip.hit((r - 4.1, y), both), Some(None));
        assert_eq!(chip.hit((r - 4.0, y), both), Some(Some(Edge::Out)));
        assert_eq!(chip.hit((r, y), both), None);
        assert_eq!(chip.hit((l + 20.0, chip.top - 1.0), both), None, "the clip");
        // Only the end away from the cut moves when the transition starts or ends there.
        let starts = movable_ends(Alignment::StartAtCut);
        assert_eq!(chip.hit((l, y), starts), Some(None));
        assert_eq!(chip.hit((r - 1.0, y), starts), Some(Some(Edge::Out)));
        let ends = movable_ends(Alignment::EndAtCut);
        assert_eq!(chip.hit((l, y), ends), Some(Some(Edge::In)));
        assert_eq!(chip.hit((r - 1.0, y), ends), Some(None));
    }

    #[test]
    fn labels_name_the_kind_when_there_is_room() {
        let d = crate::demo::demo();
        let seq = d.project.sequence(0).unwrap();
        let cut = seq.tracks_of(TrackKind::Video).next().unwrap().clips()[1].id;
        let mut p = d.project.clone();
        for (kind, label) in [
            (TransitionKind::CrossDissolve, "Dissolve 1:00"),
            (TransitionKind::DipToBlack, "Dip black 1:00"),
            (TransitionKind::DipToWhite, "Dip white 1:00"),
            (TransitionKind::Other("wipe".into()), "Transition 1:00"),
        ] {
            p.apply(
                0,
                fc_timeline::Edit::AddTransition {
                    clip: cut,
                    transition: fc_timeline::TransitionSpec::new(kind, Time::from_secs_int(1)),
                    with_linked: false,
                },
            )
            .unwrap();
            let cache = super::super::LaneCache::build(p.sequence(0).unwrap(), Default::default());
            let lane = cache
                .tracks
                .iter()
                .find(|t| !t.transitions.is_empty())
                .unwrap();
            let tr = &lane.transitions[0];
            assert_eq!(tr.cut, at(126 + 168));
            assert_eq!((tr.start, tr.end), (at(294 - 12), at(294 + 12)));
            assert_eq!(
                chip_label(tr, TrackKind::Video, 64.0).as_deref(),
                Some(label)
            );
            assert_eq!(chip_label(tr, TrackKind::Video, 63.0), None);
            assert_eq!(chip_label(tr, TrackKind::Audio, 200.0), None);
            p.undo();
        }
    }

    /// Glyphs: a rising line, a V that turns where the dip shows its color, its mirror, and
    /// crossing lines for sound. A chip that runs off screen keeps its slope.
    #[test]
    fn glyphs_turn_where_the_dip_does() {
        let s = scale(4.0, 0.0);
        let span = (at(88), at(100), at(112));
        let chip = chip_box(&s, span, at(98), TrackKind::Video, 0.0, VIDEO_ROW, LANES_W).unwrap();
        let rise = chip.glyph(ChipKind::Dissolve, TrackKind::Video);
        assert_eq!(rise.len(), 1);
        assert!(rise[0][0].1 > rise[0][1].1, "up to the right");
        let v = chip.glyph(ChipKind::DipBlack, TrackKind::Video);
        assert_eq!(v[0][1], v[1][0]);
        assert_eq!(v[0][1].0, 98.0 * 4.0 - 0.5, "the turn");
        assert!(v[0][1].1 > v[0][0].1, "points down");
        let peak = chip.glyph(ChipKind::DipWhite, TrackKind::Video);
        assert!(peak[0][1].1 < peak[0][0].1, "points up");
        assert_eq!(chip.glyph(ChipKind::Dissolve, TrackKind::Audio).len(), 2);
        assert_eq!(
            chip.glyph(ChipKind::DipWhite, TrackKind::Audio),
            chip.glyph(ChipKind::DipBlack, TrackKind::Audio),
            "sound fades through silence either way"
        );

        let far = centered(&scale(50.0, 95.0), TrackKind::Video).unwrap();
        let [a, b] = far.glyph(ChipKind::Dissolve, TrackKind::Video)[0];
        let slope = (a.1 - b.1) / (b.0 - a.0);
        assert!((slope - (CHIP_VIDEO_H - 3.0) / (24.0 * 50.0 - 1.0)).abs() < 1e-4);
        assert!(a.0 >= -OVERDRAW as f32 && b.0 <= (LANES_W + OVERDRAW) as f32);
    }
}
