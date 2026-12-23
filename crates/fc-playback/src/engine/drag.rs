//! How fast the playhead is dragged, and what that means for the pictures shown on the way.
//!
//! Exact pictures of a camera original take the decoder from the keyframe before them to
//! themselves. While it decodes more of the timeline in a second than the playhead crosses,
//! that is still the best to look at. Faster, each picture is of a place left long ago when it
//! is done, so a keyframe near the playhead is shown instead, until the drag is slow enough
//! again, stops for a moment or ends.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use fc_core::FrameRate;

/// Speed is measured over this long.
const WINDOW: Duration = Duration::from_millis(100);

/// Moves closer together than this came at once.
const TOGETHER: Duration = Duration::from_millis(16);

/// The drag stopped when the playhead didn't move for this long. Pointers report 60 times a
/// second or more while they move.
const PAUSE: Duration = Duration::from_millis(50);

/// Once keyframes are shown, they are until the drag is this much slower than what would have
/// started it, so that a steady drag keeps to one or the other.
const SLOWER: f64 = 0.5;

/// A drag of the playhead, from its first move to its end.
#[derive(Debug, Default)]
pub(super) struct Drag {
    /// When the playhead moved lately, and to which frame.
    moves: VecDeque<(Instant, i64)>,
    /// Keyframes are shown, since it outran exact pictures that keep up with this speed.
    outran: Option<f64>,
}

/// What a move is answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Show {
    Exact,
    /// Pictures near it.
    Near,
    /// Nothing yet: how fast the drag is shows with the next move, and that it isn't one by
    /// none coming.
    Later,
}

impl Drag {
    pub fn moved(&mut self, now: Instant, index: i64) {
        self.moves
            .retain(|(at, _)| now.saturating_duration_since(*at) <= WINDOW);
        self.moves.push_back((now, index));
    }

    /// When it counts as stopped if the playhead doesn't move again.
    pub fn pauses_at(&self) -> Option<Instant> {
        self.moves.back().map(|(at, _)| *at + PAUSE)
    }

    /// Whether the playhead still moves, as far as anybody knows at `now`.
    pub fn goes_on(&self, now: Instant) -> bool {
        self.pauses_at().is_some_and(|at| now < at)
    }

    /// Timeline seconds crossed in a second, to and fro. A first move is a jump to somewhere
    /// else rather than a speed.
    fn speed(&self, rate: FrameRate) -> f64 {
        let (Some((first, _)), Some((last, _))) = (self.moves.front(), self.moves.back()) else {
            return 0.0;
        };
        let moves = self.moves.iter().zip(self.moves.iter().skip(1));
        let frames: u64 = moves.map(|((_, a), (_, b))| a.abs_diff(*b)).sum();
        let took = last.saturating_duration_since(*first).max(TOGETHER);
        frames as f64 / rate.as_f64() / took.as_secs_f64()
    }

    /// Whether it is too fast for exact pictures that keep up with a drag up to `keeps_up_to`.
    pub fn outruns(&self, keeps_up_to: f64, rate: FrameRate) -> bool {
        let limit = match self.outran {
            Some(_) => keeps_up_to * SLOWER,
            None => keeps_up_to,
        };
        self.speed(rate) >= limit
    }

    /// How to answer the last move when exact pictures keep up with a drag up to
    /// `keeps_up_to`, or with any (`None`).
    pub fn answer(&mut self, keeps_up_to: Option<f64>, rate: FrameRate) -> Show {
        match keeps_up_to {
            Some(_) if self.moves.len() < 2 => {
                self.outran = None;
                return Show::Later;
            }
            Some(limit) => self.outran = self.outruns(limit, rate).then_some(limit),
            // Over pictures decoded before it goes on as it was.
            None => self.outran = self.outran.filter(|&limit| self.outruns(limit, rate)),
        }
        match self.outran {
            Some(_) => Show::Near,
            None => Show::Exact,
        }
    }

    /// Which way the last move went.
    pub fn forward(&self) -> Option<bool> {
        let mut last = self.moves.iter().rev().map(|(_, index)| *index);
        let (to, from) = (last.next()?, last.next()?);
        (to != from).then_some(to > from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: FrameRate = FrameRate::FPS_24;

    /// A drag that moves every `every` ms by `by` frames.
    fn drag(from: Instant, moves: u32, every: u64, by: i64) -> Drag {
        let mut drag = Drag::default();
        for n in 0..moves {
            let at = from + Duration::from_millis(every) * n;
            drag.moved(at, i64::from(n) * by);
        }
        drag
    }

    #[test]
    fn speed_is_what_the_playhead_crossed_lately() {
        let now = Instant::now();
        assert_eq!(Drag::default().speed(RATE), 0.0);
        // A press somewhere else is no speed.
        let mut press = Drag::default();
        press.moved(now, 90_000);
        assert_eq!(press.speed(RATE), 0.0);
        // Two frames every 20 ms: 100 a second.
        let steady = drag(now, 50, 20, 2);
        assert!((steady.speed(RATE) - 100.0 / 24.0).abs() < 1e-9);
        assert_eq!(steady.speed(RATE), drag(now, 50, 20, -2).speed(RATE));
        // To and fro is as fast as it is, and the past is forgotten.
        let mut turned = drag(now, 50, 20, 2);
        for n in 0..50 {
            let at = now + Duration::from_millis(20) * (50 + n);
            turned.moved(at, 98 + i64::from(n % 2));
        }
        assert!((turned.speed(RATE) - 50.0 / 24.0).abs() < 1e-9);
        // Moves that come at once aren't infinitely fast.
        let burst = drag(now, 3, 0, 1);
        assert!(burst.speed(RATE) < 6.0);
    }

    #[test]
    fn a_steady_drag_keeps_to_one_kind_of_picture() {
        // About 4.2 times real time.
        let mut drag = drag(Instant::now(), 20, 20, 2);
        assert_eq!(drag.answer(None, RATE), Show::Exact);
        assert_eq!(drag.answer(Some(5.0), RATE), Show::Exact);
        assert_eq!(drag.answer(Some(4.0), RATE), Show::Near);
        // How fast the source decodes is measured again and again, and never quite the same.
        assert_eq!(drag.answer(Some(5.0), RATE), Show::Near);
        assert_eq!(drag.answer(Some(8.0), RATE), Show::Near);
        assert_eq!(
            drag.answer(None, RATE),
            Show::Near,
            "pictures decoded before"
        );
        assert_eq!(drag.answer(Some(9.0), RATE), Show::Exact);
        assert_eq!(drag.answer(Some(5.0), RATE), Show::Exact);
        assert_eq!(drag.answer(None, RATE), Show::Exact);
    }

    #[test]
    fn one_move_tells_no_speed() {
        let now = Instant::now();
        let mut one = drag(now, 1, 20, 2);
        assert_eq!(one.answer(Some(0.1), RATE), Show::Later);
        assert_eq!(one.answer(None, RATE), Show::Exact);
        assert_eq!(one.pauses_at(), Some(now + PAUSE));
        assert_eq!(one.forward(), None);
        // Nor does the first one after a rest.
        let mut rested = drag(now, 20, 20, 2);
        assert_eq!(rested.answer(Some(1.0), RATE), Show::Near);
        rested.moved(now + Duration::from_secs(1), 60);
        assert_eq!(rested.answer(Some(1.0), RATE), Show::Later);
        rested.moved(now + Duration::from_millis(1020), 59);
        assert_eq!(rested.forward(), Some(false));
        assert_eq!(rested.answer(Some(3.0), RATE), Show::Exact);
    }
}
