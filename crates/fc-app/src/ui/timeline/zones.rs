//! Where a press takes hold of an edge. Where two clips touch, the middle of the cut rolls it
//! and the sides trim the clip they lie on; a free edge trims. Zones are worked out when the
//! lanes are rebuilt, in the lanes' whole pixels.

use fc_core::ClipId;
use fc_timeline::Edge;
use gpui::{Bounds, CursorStyle, Pixels, point, px, size};

use super::marks::edge_bar_at;

/// How far a free edge's zone reaches into its clip.
const FREE: f32 = 6.0;
/// How far the zones at a cut reach into each clip: the part that rolls the cut, then the
/// part that trims the clip. With the pixel between the clips they are 5, 7 and 5 wide.
const ROLL: f32 = 3.0;
const TRIM: f32 = 5.0;

/// What a press on a clip takes hold of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Zone {
    Body,
    Edge(Edge),
    /// The cut between the clip and the one after it.
    Roll,
}

/// One zone. `clip` is the one before the cut for a roll.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct EdgeZone {
    pub clip: ClipId,
    pub zone: Zone,
    pub area: Bounds<Pixels>,
    /// The pixel column left free next to the edge (see `clip_box`).
    gap: f32,
}

impl EdgeZone {
    /// The bars that light up on what the zone moves.
    pub fn bars(&self) -> impl Iterator<Item = Bounds<Pixels>> {
        let side = (
            f32::from(self.area.origin.y),
            f32::from(self.area.size.height),
        );
        let (out, head) = match self.zone {
            Zone::Body => (false, false),
            Zone::Edge(Edge::Out) => (true, false),
            Zone::Edge(Edge::In) => (false, true),
            Zone::Roll => (true, true),
        };
        let bar = move |edge| edge_bar_at(self.gap, edge, side);
        out.then(|| bar(Edge::Out))
            .into_iter()
            .chain(head.then(|| bar(Edge::In)))
    }
}

/// The pointer over `zone`, or holding what it takes hold of. `ripple`: later clips follow.
pub(super) fn cursor(zone: Zone, ripple: bool) -> CursorStyle {
    match zone {
        Zone::Body => CursorStyle::PointingHand,
        Zone::Roll => CursorStyle::ResizeLeftRight,
        Zone::Edge(_) if ripple => CursorStyle::ResizeColumn,
        Zone::Edge(Edge::Out) => CursorStyle::ResizeLeft,
        Zone::Edge(Edge::In) => CursorStyle::ResizeRight,
    }
}

/// A clip of a lane that takes presses, as it is drawn.
#[derive(Debug, Clone, Copy)]
pub(super) struct ZoneClip {
    pub id: ClipId,
    pub bounds: Bounds<Pixels>,
    /// Its head and its tail are on screen. An edge that is not has no zone, so the lanes' own
    /// edge never trims a clip that only passes through it.
    pub edges: (bool, bool),
    /// The next clip on the track starts where it ends.
    pub meets_next: bool,
}

/// The zones of a lane's `clips`, in the order they lie in. A clip's two edges share it when
/// it is narrower than their zones, and a zone never reaches over a clip it does not move.
pub(super) fn lane_zones(clips: &[ZoneClip]) -> Vec<EdgeZone> {
    let mut zones = Vec::new();
    // What is left of a clip for the zones at its edge.
    let room = |c: &ZoneClip, edge| {
        let width = f32::from(c.bounds.size.width);
        let head = match c.edges {
            (true, true) => (width / 2.0).floor(),
            (true, false) => width,
            (false, _) => 0.0,
        };
        match edge {
            Edge::In => head,
            Edge::Out if c.edges.1 => width - head,
            Edge::Out => 0.0,
        }
    };
    // How much of `room` rolls the cut and how much trims the clip.
    let split = |room: f32| {
        let reach = room.min(ROLL + TRIM);
        let roll = (reach * ROLL / (ROLL + TRIM)).floor();
        (roll, reach - roll)
    };
    let mut add = |clip: &ZoneClip, zone, gap, left: f32, right: f32| {
        if right > left {
            zones.push(EdgeZone {
                clip: clip.id,
                zone,
                area: Bounds::new(
                    point(px(left), clip.bounds.origin.y),
                    size(px(right - left), clip.bounds.size.height),
                ),
                gap,
            });
        }
    };
    let mut met = false;
    for (i, clip) in clips.iter().enumerate() {
        let (left, right) = (
            f32::from(clip.bounds.origin.x),
            f32::from(clip.bounds.right()),
        );
        if !met {
            let reach = room(clip, Edge::In).min(FREE);
            add(clip, Zone::Edge(Edge::In), left - 1.0, left, left + reach);
        }
        met = false;
        if !clip.meets_next {
            let reach = room(clip, Edge::Out).min(FREE);
            add(clip, Zone::Edge(Edge::Out), right, right - reach, right);
            continue;
        }
        if !clip.edges.1 {
            continue;
        }
        let (roll, trim) = split(room(clip, Edge::Out));
        add(
            clip,
            Zone::Edge(Edge::Out),
            right,
            right - roll - trim,
            right - roll,
        );
        // The clip after it may lie outside the lanes.
        let next = clips.get(i + 1).filter(|n| n.edges.0);
        let (roll_next, trim_next) = next.map_or((0.0, 0.0), |n| split(room(n, Edge::In)));
        let from = next.map_or(right + 1.0, |n| f32::from(n.bounds.origin.x));
        add(clip, Zone::Roll, right, right - roll, from + roll_next);
        if let Some(next) = next {
            add(
                next,
                Zone::Edge(Edge::In),
                from - 1.0,
                from + roll_next,
                from + roll_next + trim_next,
            );
            met = true;
        }
    }
    zones
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(id: u64, left: f32, width: f32, meets_next: bool) -> ZoneClip {
        ZoneClip {
            id: ClipId(id),
            bounds: Bounds::new(point(px(left), px(3.)), size(px(width), px(38.))),
            edges: (true, true),
            meets_next,
        }
    }

    /// Each zone as its clip, what it takes hold of, and its first and last pixel.
    fn spans(clips: &[ZoneClip]) -> Vec<(u64, Zone, f32, f32)> {
        lane_zones(clips)
            .iter()
            .map(|z| {
                assert_eq!((z.area.origin.y, z.area.size.height), (px(3.), px(38.)));
                let (left, right) = (f32::from(z.area.origin.x), f32::from(z.area.right()));
                (z.clip.0, z.zone, left, right - 1.0)
            })
            .collect()
    }

    const IN: Zone = Zone::Edge(Edge::In);
    const OUT: Zone = Zone::Edge(Edge::Out);

    #[test]
    fn a_cut_has_five_seven_and_five_pixels() {
        // The free pixel between the two is 300.
        let clips = [clip(1, 100., 200., true), clip(2, 301., 99., false)];
        assert_eq!(
            spans(&clips),
            [
                (1, IN, 100., 105.),
                (1, OUT, 292., 296.),
                (1, Zone::Roll, 297., 303.),
                (2, IN, 304., 308.),
                (2, OUT, 394., 399.),
            ]
        );
        // With a gap between them both edges are free.
        let apart = [clip(1, 100., 200., false), clip(2, 320., 80., false)];
        assert_eq!(
            spans(&apart)[1..3],
            [(1, OUT, 294., 299.), (2, IN, 320., 325.)]
        );
    }

    #[test]
    fn narrow_clips_share_their_width_and_never_reach_over_others() {
        for width in 1..24 {
            let width = width as f32;
            let clips = [
                clip(1, 100., 50., true),
                clip(2, 151., width, true),
                clip(3, 152. + width, 50., false),
            ];
            let zones = spans(&clips);
            for pair in zones.windows(2) {
                assert!(pair[0].3 < pair[1].2, "{width}: {pair:?} overlap");
            }
            let (first, last) = (151., 150. + width);
            for (id, zone, from, to) in zones {
                match (id, zone) {
                    (2, Zone::Roll) => assert!(from >= first),
                    (2, _) => assert!(from >= first && to <= last, "{width}: {from}..{to}"),
                    (1, Zone::Roll) => assert!(to <= last),
                    _ => {}
                }
            }
        }
        // Both cuts of a one-pixel clip can still be rolled.
        let tiny = [
            clip(1, 100., 50., true),
            clip(2, 151., 1., true),
            clip(3, 153., 50., false),
        ];
        let rolls = spans(&tiny);
        let rolls = rolls.iter().filter(|z| z.1 == Zone::Roll);
        assert_eq!(rolls.map(|z| z.0).collect::<Vec<_>>(), [1, 2]);
    }

    /// An edge outside the lanes has no zone; a cut next to it still rolls.
    #[test]
    fn edges_off_screen_have_no_zone() {
        let mut passing = clip(1, -4., 1007., false);
        passing.edges = (false, false);
        assert_eq!(spans(&[passing]), []);
        passing.meets_next = true;
        assert_eq!(spans(&[passing]), []);
        let mut ending = clip(1, -4., 500., false);
        ending.edges = (false, true);
        assert_eq!(spans(&[ending]), [(1, OUT, 490., 495.)]);
        // The clip after the cut is not drawn.
        ending.meets_next = true;
        assert_eq!(
            spans(&[ending]),
            [(1, OUT, 488., 492.), (1, Zone::Roll, 493., 496.)]
        );
    }

    /// What lights up is what moves: one side for a trim, both for a roll.
    #[test]
    fn bars_mark_what_moves() {
        let clips = [clip(1, 100., 200., true), clip(2, 301., 99., false)];
        let zones = lane_zones(&clips);
        let bars = |i: usize| -> Vec<f32> {
            let bars = zones[i].bars();
            bars.map(|b| f32::from(b.origin.x)).collect()
        };
        assert_eq!(bars(0), [100.], "in point");
        assert_eq!(bars(1), [298.], "out point");
        assert_eq!(bars(2), [298., 301.], "roll");
        assert_eq!(bars(3), [301.]);
        assert_eq!(bars(4), [398.]);
    }
}
