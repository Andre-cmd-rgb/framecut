//! Scrubbing: the playhead (and the source viewer's position) follows the pointer. The UI moves
//! at once; the engine gets the latest position once per drawn frame, told whether the pointer
//! is still moving ([`SeekIntent`]), so pictures keep coming during a drag and the frame it
//! ends on is exact.

use std::time::Duration;

use fc_core::{Rounding, Time};
use fc_playback::trace::SeekIntent;
use gpui::{Context, Modifiers, MouseDownEvent, Pixels};

use super::{DRAG_START_PX, SCROLL_END_SHARE, TimelineDrag};
use crate::stats;
use crate::timescale::{snap_to, snap_to_frame};
use crate::transport::Transport;
use crate::workspace::{ViewerMode, Workspace};

/// While a scrub is held past the lanes' edge, or a clip on its way to them at it, the timeline
/// scrolls this often.
const AUTOSCROLL_STEP: Duration = Duration::from_nanos(1_000_000_000 / 30);
/// Auto-scroll for a scrub stops with the end of the sequence this far inside the lanes' right
/// edge.
const AUTOSCROLL_END_PX: f64 = 48.0;

/// The mouse button held on a scrub bar.
#[derive(Debug, Default)]
pub(super) struct Scrub {
    from: Pixels,
    /// The pointer moved since: a drag, not a click.
    moved: bool,
}

/// What a move of the pointer means for a held scrub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moved {
    /// Too little to be meant.
    Not,
    /// The drag starts.
    First,
    On,
}

impl Scrub {
    fn press(from: Pixels) -> Scrub {
        Scrub { from, moved: false }
    }

    /// Dragging stops playback and a click does not, so while it plays the pointer has to
    /// move as far as any drag; paused, every move counts.
    fn moved_to(&mut self, x: Pixels, playing: bool) -> Moved {
        if self.moved {
            return Moved::On;
        }
        if playing && f32::from(x - self.from).abs() < DRAG_START_PX {
            return Moved::Not;
        }
        self.moved = true;
        Moved::First
    }

    /// What a seek of a program is for, given that this scrub is `held` on that program.
    fn intent(&self, held: bool) -> SeekIntent {
        if held && self.moved {
            SeekIntent::Dragging
        } else {
            SeekIntent::Exact
        }
    }
}

impl Workspace {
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
    pub(super) fn start_scrub(&mut self, e: &MouseDownEvent, cx: &mut Context<Self>) {
        // A clip or an edge still held: its release never came.
        self.timeline_drag_end(cx);
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        self.tl.drag = Some(TimelineDrag::Playhead);
        self.share_work();
        self.tl.edit.scrub = Scrub::press(e.position.x);
        self.tl.scrub_targets = self.playhead_snap_targets();
        self.scrub_to_x(e.position.x, e.modifiers, cx);
    }

    /// The pointer moved while it holds the playhead.
    pub(super) fn scrub_move(&mut self, x: Pixels, modifiers: Modifiers, cx: &mut Context<Self>) {
        let playing = !self.timeline_rate.is_zero();
        match self.tl.edit.scrub.moved_to(x, playing) {
            Moved::Not => return,
            Moved::First => self.timeline_transport.pause(),
            Moved::On => {}
        }
        self.scrub_to_x(x, modifiers, cx);
    }

    /// The scrub ended: its last frame, exactly and at once.
    pub(super) fn end_scrub(&mut self) {
        self.tl.scrub_targets = Vec::new();
        self.flush_seek();
        if self.tl.edit.scrub.moved {
            self.timeline_transport
                .scrub(self.playhead, SeekIntent::Settle);
        }
        self.tl.edit.scrub = Scrub::default();
    }

    /// A press on the source viewer's bar: its position follows the pointer.
    pub(crate) fn start_source_scrub(&mut self, x: Pixels, cx: &mut Context<Self>) {
        self.scrubbing_source = true;
        self.share_work();
        self.tl.edit.scrub = Scrub::press(x);
        self.source_scrub_to(x, cx);
    }

    pub(crate) fn source_scrub_move(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let playing = !self.source_rate.is_zero();
        match self.tl.edit.scrub.moved_to(x, playing) {
            Moved::Not => return,
            Moved::First => self.source_transport.pause(),
            Moved::On => {}
        }
        self.source_scrub_to(x, cx);
    }

    pub(crate) fn end_source_scrub(&mut self) {
        self.flush_seek();
        self.scrubbing_source = false;
        self.share_work();
        if self.tl.edit.scrub.moved {
            self.source_transport
                .scrub(self.source_time, SeekIntent::Settle);
        }
        self.tl.edit.scrub = Scrub::default();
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
        self.tl.at_end = None;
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
            self.tl.edit.view.leave();
            stats::seek();
            self.tl.seek_target = Some(t);
            let held = self.tl.drag == Some(TimelineDrag::Playhead);
            self.timeline_transport
                .scrub(t, self.tl.edit.scrub.intent(held));
        }
        if let Some(t) = self.source_seek.take() {
            stats::seek();
            self.source_seek_target = Some(t);
            let intent = self.tl.edit.scrub.intent(self.scrubbing_source);
            self.source_transport.scrub(t, intent);
        }
        self.flush_trim_view();
    }

    /// Before the transport plays or stops: the viewer is at the playhead, and what was asked
    /// for is on its way. False while an edge is held, when the transport waits.
    pub(crate) fn ready_transport(&mut self) -> bool {
        if self.trim_held() {
            return false;
        }
        self.end_trim_view();
        self.flush_seek();
        true
    }

    /// Starts, keeps or stops scrolling for a scrub held `over` pixels past the lanes' edge
    /// (negative: left), or a clip on its way to them that far into it. Runs only while the
    /// button is held there.
    pub(super) fn set_autoscroll(&mut self, over: f64, cx: &mut Context<Self>) {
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
        let held = self.tl.drag.as_ref().is_some_and(TimelineDrag::is_held);
        let scrubs = self.tl.drag == Some(TimelineDrag::Playhead);
        if over == 0.0 || !(held || scrubs) {
            return false;
        }
        let step = (over.abs() * 0.5).clamp(4.0, 80.0) * over.signum();
        let width = self.lanes_width();
        // To the right, until the end of the sequence is in view: the playhead stops on the
        // last frame, and the view must not run on without it. A clip can go after the end.
        let end = self.sequence().duration();
        let inset = if held {
            width * (1.0 - SCROLL_END_SHARE)
        } else {
            AUTOSCROLL_END_PX
        };
        let limit = self.tl.scale.scroll_showing(end, width, inset);
        let before = self.tl.scale.scroll_frames;
        self.tl.scale.scroll_by_px_to(step, limit);
        if self.tl.scale.scroll_frames == before {
            // At the start, or with the end in view: nothing to scroll to or to redraw. The
            // pointer has to cross the lanes to scroll the other way, which starts it again.
            return false;
        }
        // What is held is looked at again when the timeline is drawn there.
        if scrubs {
            let edge = if over < 0.0 { 0.0 } else { width };
            let t = self.tl.scale.time_at_x(edge, Rounding::Down);
            self.scrub_to(t, cx);
        }
        cx.notify();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    /// A click while it plays goes on playing; a drag stops it once.
    #[test]
    fn a_click_is_not_a_drag() {
        let mut held = Scrub::press(px(100.));
        assert_eq!(held.moved_to(px(101.), true), Moved::Not);
        assert_eq!(held.moved_to(px(99.), true), Moved::Not);
        assert!(!held.moved);
        assert_eq!(held.moved_to(px(103.), true), Moved::First);
        assert_eq!(
            held.moved_to(px(100.), true),
            Moved::On,
            "back where it began"
        );
        // Paused, the first pixel scrubs.
        let mut held = Scrub::press(px(100.));
        assert_eq!(held.moved_to(px(101.), false), Moved::First);
        assert_eq!(held.moved_to(px(102.), false), Moved::On);
    }

    /// Only a drag of the program's own position is a preview: a click, and a jump of the
    /// other viewer meanwhile, are exact.
    #[test]
    fn only_a_drag_asks_for_previews() {
        let mut held = Scrub::press(px(100.));
        assert_eq!(held.intent(true), SeekIntent::Exact, "a click");
        held.moved_to(px(110.), true);
        assert_eq!(held.intent(true), SeekIntent::Dragging);
        assert_eq!(held.intent(false), SeekIntent::Exact, "the other viewer");
        assert_eq!(Scrub::default().intent(true), SeekIntent::Exact);
    }
}
