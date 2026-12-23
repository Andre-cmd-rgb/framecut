//! Two frames side by side while paused: what a roll or a slip changes on both sides of its
//! cut.
//!
//! A pair lives in [`State::pair`] and only while paused. It is a mailbox like the still's:
//! the latest two frames asked for count. The decode thread ([`super::decode`]) decodes one
//! side after the other with the decoders and pictures it has anyway, taking turns, and the
//! present thread ([`super::present`]) draws the sides it has so far. A side being decoded when
//! other frames are asked for, or when the timeline changes under it, is finished and shown on
//! the way, so both halves keep moving however fast an edge is dragged.
//!
//! The playhead stays where it is and no position is reported. An edit keeps the pair, with the
//! frames of the new timeline. Everything that moves the playhead, plays, hides the video or
//! loses the device ends it ([`State::stop_run`]), and the frame at the playhead is shown again.

use std::sync::Arc;

use fc_core::{Rounding, Time};
use fc_media::DecodeControl;

use super::stage::Stage;
use super::{Engine, Shared, State, restart_from};
use crate::plan::Slot;

/// One decoded frame of a pair, with the program and looks it was made for: the two sides of
/// a pair may come from two versions of the timeline for a moment.
#[derive(Debug, Clone)]
pub(super) struct PairSide {
    pub slot: Arc<Slot>,
    pub stage: Stage,
}

#[derive(Debug)]
pub(super) struct Pair {
    /// The frames wanted, left and right.
    frames: [i64; 2],
    /// Not taken by the decode thread yet.
    wanted: [bool; 2],
    /// Whose turn it is when both are wanted.
    turn: usize,
    /// What there is to draw: the newest each side has.
    pub sides: [Option<PairSide>; 2],
    /// A side the present thread hasn't seen.
    pub fresh: bool,
}

/// One side to decode.
pub(super) struct PairJob {
    pub side: usize,
    pub run: u64,
    pub index: i64,
    /// Frames whose pictures may serve again.
    pub held: [Option<Arc<Slot>>; 2],
    pub control: DecodeControl,
}

impl Pair {
    fn new(frames: [i64; 2]) -> Pair {
        Pair {
            frames,
            wanted: [true; 2],
            turn: 0,
            sides: [None, None],
            fresh: false,
        }
    }

    fn want(&mut self, frames: [i64; 2]) {
        for side in 0..2 {
            self.wanted[side] |= self.frames[side] != frames[side];
        }
        self.frames = frames;
    }

    /// The timeline changed: the same frames of the new one, which ends with frame `last`.
    pub fn retimed(&mut self, last: i64) {
        self.frames = self.frames.map(|f| f.min(last));
        self.wanted = [true; 2];
    }

    /// The side to decode next, and its frame.
    fn take(&mut self) -> Option<(usize, i64)> {
        let side = [self.turn, 1 - self.turn];
        let side = side.into_iter().find(|&s| self.wanted[s])?;
        self.wanted[side] = false;
        self.turn = 1 - side;
        Some((side, self.frames[side]))
    }

    /// The slots it draws.
    pub fn slots(&self) -> impl Iterator<Item = &Arc<Slot>> {
        self.sides.iter().flatten().map(|s| &s.slot)
    }
}

impl State {
    /// The side of a pair to decode now, if any.
    pub(super) fn next_of_pair(&mut self, shared: &Shared) -> Option<PairJob> {
        if !self.video_on() {
            return None;
        }
        let pair = self.pair.as_mut()?;
        let (side, index) = pair.take()?;
        Some(PairJob {
            side,
            run: self.run,
            index,
            held: [0, 1].map(|s| Some(Arc::clone(&pair.sides[s].as_ref()?.slot))),
            // Under the lock, so a pair that ends cancels it.
            control: shared.control(),
        })
    }

    /// Ends a pair, if one is shown: the still at the playhead is wanted on screen again.
    pub(super) fn leave_pair(&mut self, shared: &Shared) {
        if self.pair.is_some() {
            restart_from(shared, self, self.playhead);
        }
    }
}

impl Engine {
    /// Shows the frames at `left` and `right` (snapped down to the frame grid) side by side
    /// instead of the one at the playhead, each as soon as it is decoded: while a cut or a clip
    /// is trimmed. Call it again as often as they change, after [`Engine::set_timeline`] if
    /// that did; only the latest counts. The playhead stays, and nothing is reported.
    ///
    /// It ends with [`Engine::seek`] or anything else that moves the playhead, with
    /// [`Engine::play`] and [`Engine::end_pair`], when video is hidden, when the device is lost
    /// and when a timeline of another frame rate is set. The single frame is on screen until the
    /// first of the two is there.
    ///
    /// Returns false, changing nothing, when two frames can't be shown: while playing or
    /// hidden, without a timeline or a device, or in a sink that shows one picture at a time
    /// ([`crate::VideoSink::pair_target`]).
    pub fn show_pair(&self, left: Time, right: Time) -> bool {
        let shared = &*self.shared;
        let sink = Arc::clone(&shared.lock().sink);
        if sink.pair_target(shared.config.output).is_none() {
            return false;
        }
        let mut st = shared.lock();
        let Some(rate) = st.seq.as_ref().map(|s| s.frame_rate()) else {
            return false;
        };
        st.want_device(shared);
        if st.playing || !st.video_on() {
            return false;
        }
        let last = st.last();
        let frames = [left, right].map(|t| rate.frame_at(t, Rounding::Down).clamp(0, last));
        match &mut st.pair {
            Some(pair) => pair.want(frames),
            None => {
                st.stop_run(shared);
                st.still_pending = false;
                st.refresh = false;
                st.request = None;
                st.on_screen = None;
                st.on_air = None;
                st.pair = Some(Pair::new(frames));
            }
        }
        drop(st);
        shared.wake_all();
        true
    }

    /// Shows the frame at the playhead again if two are shown side by side: before a timeline
    /// that isn't an edit of this one.
    pub fn end_pair(&self) {
        let mut st = self.shared.lock();
        if st.pair.is_none() {
            return;
        }
        st.leave_pair(&self.shared);
        drop(st);
        self.shared.wake_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sides_take_turns_and_only_the_latest_frames_count() {
        let mut pair = Pair::new([10, 11]);
        assert_eq!(pair.take(), Some((0, 10)));
        // The edge moves on while the left side is decoded.
        pair.want([20, 21]);
        pair.want([30, 31]);
        assert_eq!(pair.take(), Some((1, 31)), "not the left side again");
        pair.want([40, 41]);
        assert_eq!(pair.take(), Some((0, 40)));
        assert_eq!(pair.take(), Some((1, 41)));
        assert_eq!(pair.take(), None);
        // The same frames again are nothing new, and a side that stays stays.
        pair.want([40, 41]);
        assert_eq!(pair.take(), None);
        pair.want([40, 45]);
        assert_eq!(pair.take(), Some((1, 45)));
        assert_eq!(pair.take(), None);
        // Another timeline: both are other pictures, inside it.
        pair.retimed(42);
        assert_eq!(pair.take(), Some((0, 40)));
        assert_eq!(pair.take(), Some((1, 42)));
        assert_eq!(pair.take(), None);
    }
}
