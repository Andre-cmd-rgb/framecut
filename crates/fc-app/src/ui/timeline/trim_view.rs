//! What the viewer shows while something is trimmed: the frame at the edge that moves (both
//! sides of the cut for a roll, both ends of the clip for a slip), how far it moved, and how
//! long its clips are now. For a drag, until it ends; after a keyboard trim,
//! for a moment. The playhead stays where it is and the viewer returns to it.

use std::time::Duration;

use fc_core::{ClipId, FrameRate, Rounding, Time};
use fc_playback::trace::SeekIntent;
use fc_timeline::{Clip, Edge, Sequence};
use gpui::{Context, SharedString, Task};

use super::TimelineDrag;
use super::edge::{EdgeKind, edge_time};
use crate::selection::next_clip;
use crate::timecode::{copy_frames, copy_time, out_timecode, timecode};
use crate::timescale::snap_to_frame;
use crate::transport::{Program, Transport};
use crate::workspace::{ViewerMode, Workspace};

/// How long the viewer stays at an edge that was trimmed with the keyboard.
const PEEK: Duration = Duration::from_millis(1500);

/// What the viewer's bars say about a trim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readout {
    /// What is trimmed: `Trim out · Coast`.
    pub title: SharedString,
    /// How far the edge moved: `+0:12`.
    pub delta: SharedString,
    /// The clips' lengths before and after, or for a slip the frames it shows now.
    pub lengths: SharedString,
}

#[derive(Debug, Default)]
pub struct TrimView {
    readout: Option<Readout>,
    /// What to show with the next drawn frame.
    pending: Option<AtEdge>,
    /// The viewer shows an edge, not the playhead.
    away: bool,
    /// The engine plays the timeline as a drag would leave it, not the project's.
    previewing: bool,
    /// Ends a keyboard trim's view.
    timer: Option<Task<()>>,
}

impl TrimView {
    /// Whether positions the engine reports are the edge's, not the playhead's.
    pub fn is_away(&self) -> bool {
        self.away
    }

    /// The engine has the project's timeline again.
    pub fn reloaded(&mut self) {
        self.previewing = false;
    }

    /// The viewer goes somewhere else.
    pub(super) fn leave(&mut self) {
        self.readout = None;
        self.pending = None;
        self.away = false;
        self.timer = None;
    }
}

/// The frames that show a trim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AtEdge {
    /// Left and right, when the trim changes two pictures.
    pair: Option<[Time; 2]>,
    /// The one to show where there is one picture at a time.
    frame: Time,
}

impl AtEdge {
    /// The last frame before an out point, the first one from an in point. Both sides of the
    /// cut for a roll, the clip's first and last frame for a slip. `None` for what is not a
    /// trim.
    fn of(kind: &EdgeKind, seq: &Sequence) -> Option<AtEdge> {
        let rate = seq.frame_rate();
        let first = |clip| {
            let start = edge_time(seq, clip, Edge::In)?;
            Some(rate.time_of_frame(rate.frame_at(start, Rounding::Up)))
        };
        let last = |clip| {
            let end = edge_time(seq, clip, Edge::Out)?;
            Some(rate.time_of_frame(rate.frame_at(end, Rounding::Up) - 1))
        };
        let one = |frame| AtEdge { pair: None, frame };
        Some(match *kind {
            EdgeKind::Trim {
                clip,
                edge: Edge::Out,
                ..
            } => one(last(clip)?),
            EdgeKind::Trim { clip, .. } => one(first(clip)?),
            EdgeKind::Roll { clip } => {
                let frame = first(next_clip(seq, clip)?.id)?;
                let pair = Some([last(clip)?, frame]);
                AtEdge { pair, frame }
            }
            EdgeKind::Slip { clip } => {
                let frame = first(clip)?;
                let pair = Some([frame, last(clip)?]);
                AtEdge { pair, frame }
            }
            EdgeKind::Transition { .. } => return None,
        })
    }

    /// Has `transport` show it. `dragging`: the pointer still moves, so pictures keep coming.
    fn show(self, transport: &dyn Transport, dragging: bool) {
        if let Some([left, right]) = self.pair
            && transport.show_pair(left, right)
        {
            return;
        }
        if dragging {
            transport.scrub(self.frame, SeekIntent::Dragging);
        } else {
            transport.seek(self.frame);
        }
    }
}

/// What to say about a trim of `kind` that moved by `frames`, given the timeline before and
/// after it.
fn readout(
    kind: &EdgeKind,
    frames: i64,
    was: &Sequence,
    now: &Sequence,
    name: impl Fn(&Clip) -> String,
) -> Option<Readout> {
    let rate = now.frame_rate();
    let dot = "\u{b7}";
    let title = |what: &str, clip| Some(format!("{what} {dot} {}", name(now.clip(clip)?)));
    let length = |clip: ClipId| {
        let of = |seq: &Sequence| Some(copy_time(seq.clip(clip)?.duration, rate));
        Some(format!("{} \u{2192} {}", of(was)?, of(now)?))
    };
    let (title, frames, lengths) = match *kind {
        EdgeKind::Trim { clip, edge, ripple } => {
            let what = match (ripple, edge) {
                (false, Edge::Out) => "Trim out",
                (false, Edge::In) => "Trim in",
                (true, Edge::Out) => "Ripple out",
                (true, Edge::In) => "Ripple in",
            };
            (title(what, clip)?, frames, length(clip)?)
        }
        EdgeKind::Roll { clip } => {
            let next = next_clip(now, clip)?;
            let title = format!("{} \u{2192} {}", title("Roll", clip)?, name(next));
            let lengths = format!("{} {dot} {}", length(clip)?, length(next.id)?);
            (title, frames, lengths)
        }
        EdgeKind::Slip { clip } => {
            let c = now.clip(clip)?;
            let lengths = format!(
                "{} \u{2192} {}",
                timecode(c.source_in, rate),
                out_timecode(c.source_out(), rate)
            );
            // To the right the clip shows earlier frames.
            (title("Slip", clip)?, -frames, lengths)
        }
        EdgeKind::Transition { .. } => return None,
    };
    Some(Readout {
        title: title.into(),
        delta: signed(frames, rate).into(),
        lengths: lengths.into(),
    })
}

/// `+0:12`, `−0:12`, `0:00`.
fn signed(frames: i64, rate: FrameRate) -> String {
    let plus = if frames > 0 { "+" } else { "" };
    format!("{plus}{}", copy_frames(frames, rate))
}

impl Workspace {
    /// What the viewer's bars say about the trim it shows, if it shows one.
    pub(crate) fn trim_readout(&self) -> Option<&Readout> {
        (self.effective_viewer() == ViewerMode::Timeline)
            .then_some(self.tl.edit.view.readout.as_ref())
            .flatten()
    }

    /// An edge is held and moved: the transport waits until it is let go.
    pub(crate) fn trim_held(&self) -> bool {
        matches!(&self.tl.drag, Some(TimelineDrag::Edge(drag)) if drag.active)
    }

    /// Shows the edge being dragged, as the drag would leave it.
    pub(super) fn show_dragged_edge(&mut self) {
        let Some(TimelineDrag::Edge(drag)) = &self.tl.drag else {
            return;
        };
        let (kind, frames) = (drag.kind.clone(), drag.frames);
        let was = self.sequence().clone();
        self.show_edge(&kind, frames, &was);
    }

    /// Shows the edge of `kind` with the next frame, and what became of its clips since `was`.
    fn show_edge(&mut self, kind: &EdgeKind, frames: i64, was: &Sequence) {
        let now = self.shown_sequence();
        let (Some(at), Some(readout)) = (
            AtEdge::of(kind, now),
            readout(kind, frames, was, now, |c| self.clip_name(c)),
        ) else {
            return;
        };
        let view = &mut self.tl.edit.view;
        view.readout = Some(readout);
        view.pending = Some(at);
        view.away = true;
        view.timer = None;
        // The viewer returns to the playhead when the trim ends.
        self.tl.pending_seek = None;
    }

    /// After a keyboard trim: shows the edge it moved for a moment. While the timeline plays,
    /// the picture goes on.
    pub(super) fn peek_trim(
        &mut self,
        kind: &EdgeKind,
        frames: i64,
        was: &Sequence,
        cx: &mut Context<Self>,
    ) {
        if !self.timeline_rate.is_zero() {
            return;
        }
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        self.show_edge(kind, frames, was);
        self.tl.edit.view.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PEEK).await;
            let _ = this.update(cx, |this, cx| {
                this.end_trim_view();
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The playhead a keyboard trim's view returns to: where the trim put its frame.
    pub(super) fn return_playhead_to(&mut self, at: Time) {
        let at = snap_to_frame(at, self.rate(), Rounding::Up);
        self.playhead = at;
        if !self.tl.edit.view.is_away() {
            self.tl.pending_seek = Some(at);
        }
    }

    /// The viewer goes back to the playhead with the next frame.
    pub(crate) fn end_trim_view(&mut self) {
        if self.tl.edit.view.is_away() {
            self.tl.edit.view.leave();
            self.tl.pending_seek = Some(self.playhead);
        }
    }

    /// Gives the engine the project's timeline again if a drag's preview is still in it.
    pub(super) fn restore_program(&mut self) {
        if self.tl.edit.view.previewing {
            self.reload_timeline_program();
        }
    }

    /// Sends the edge to show to the engine. Called once per drawn frame, like the scrub's
    /// seek.
    pub(super) fn flush_trim_view(&mut self) {
        let Some(at) = self.tl.edit.view.pending.take() else {
            return;
        };
        self.tl.seek_target = None;
        let dragging = matches!(&self.tl.drag, Some(TimelineDrag::Edge(_)));
        if dragging {
            let seq = self.shown_sequence().clone();
            self.timeline_transport.load(Program::Timeline(seq));
            self.tl.edit.view.previewing = true;
        }
        at.show(&*self.timeline_transport, dragging);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use fc_core::Rational;
    use fc_timeline::{Project, TrackKind};

    use super::*;
    use crate::transport::{Listener, TransportStatus, TransportSubscription};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn demo() -> (Project, [ClipId; 2]) {
        let p = crate::demo::demo().project;
        let v1 = p.sequence(0).unwrap().tracks_of(TrackKind::Video).next();
        let clips = v1.unwrap().clips();
        let ids = [clips[0].id, clips[1].id];
        (p, ids)
    }

    /// What the viewer says and shows after moving `kind` by `n` frames: the frames side by
    /// side, or the one alone.
    fn after(kind: EdgeKind, n: i64) -> (String, String, String, Vec<i64>) {
        let (p, _) = demo();
        let was = p.sequence(0).unwrap();
        let edit = kind.edit(n, kind.time(was).unwrap(), RATE, true);
        let now = match edit {
            Some(edit) => p.preview(0, &edit).unwrap().0,
            None => was.clone(),
        };
        let name = |c: &Clip| crate::names::clip_name(c, &crate::demo::demo().media, &p);
        let r = readout(&kind, n, was, &now, name).unwrap();
        let at = AtEdge::of(&kind, &now).unwrap();
        let frames = at.pair.map_or(vec![at.frame], |pair| pair.to_vec());
        assert!(
            frames.contains(&at.frame),
            "one of them, when there is room for one"
        );
        (
            r.title.to_string(),
            r.delta.to_string(),
            r.lengths.to_string(),
            (frames.iter())
                .map(|t| RATE.frame_at(*t, Rounding::Down))
                .collect(),
        )
    }

    /// The demo's first shots: Arrival, 126 frames from frame 48 of its media, then Market,
    /// 168 frames.
    #[test]
    fn the_viewer_names_the_trim_and_shows_its_edge() {
        let (_, [a, b]) = demo();
        let trim = |clip, edge, ripple| EdgeKind::Trim { clip, edge, ripple };
        let say = |title: &str, delta: &str, lengths: &str, at: &[i64]| {
            (title.into(), delta.into(), lengths.into(), at.to_vec())
        };
        let (out, head) = (Edge::Out, Edge::In);
        assert_eq!(
            after(trim(a, out, false), -12),
            say("Trim out · Arrival", "−0:12", "5:06 → 4:18", &[113])
        );
        assert_eq!(
            after(trim(b, head, false), 27),
            say("Trim in · Market", "+1:03", "7:00 → 5:21", &[153])
        );
        assert_eq!(
            after(trim(a, out, true), 12),
            say("Ripple out · Arrival", "+0:12", "5:06 → 5:18", &[137])
        );
        // The clip keeps its place when its in point ripples.
        assert_eq!(
            after(trim(b, head, true), 24),
            say("Ripple in · Market", "+1:00", "7:00 → 6:00", &[126])
        );
        assert_eq!(
            after(EdgeKind::Roll { clip: a }, -6),
            say(
                "Roll · Arrival → Market",
                "−0:06",
                "5:06 → 5:00 · 7:00 → 7:06",
                &[119, 120]
            )
        );
        // Dragged right, a clip shows earlier frames.
        assert_eq!(
            after(EdgeKind::Slip { clip: a }, 12),
            say(
                "Slip · Arrival",
                "−0:12",
                "00:00:01:12 → 00:00:06:17",
                &[0, 125]
            )
        );
        assert_eq!(after(trim(a, out, false), 0).1, "0:00");
    }

    /// Writes down what it is asked to show, two pictures only if it `splits`.
    #[derive(Default)]
    struct Screen {
        splits: bool,
        asked: RefCell<Vec<String>>,
    }

    impl Transport for Screen {
        fn load(&self, _: Program) {}
        fn unload(&self) {}
        fn play(&self, _: Rational) {}
        fn pause(&self) {}
        fn seek(&self, time: Time) {
            let frame = RATE.frame_at(time, Rounding::Down);
            self.asked.borrow_mut().push(format!("seek {frame}"));
        }
        fn scrub(&self, time: Time, intent: SeekIntent) {
            let frame = RATE.frame_at(time, Rounding::Down);
            self.asked.borrow_mut().push(format!("{intent:?} {frame}"));
        }
        fn show_pair(&self, left: Time, right: Time) -> bool {
            if self.splits {
                let [l, r] = [left, right].map(|t| RATE.frame_at(t, Rounding::Down));
                self.asked.borrow_mut().push(format!("{l} | {r}"));
            }
            self.splits
        }
        fn frame_at(&self, time: Time) -> Time {
            time
        }
        fn status(&self) -> TransportStatus {
            TransportStatus {
                time: Time::ZERO,
                rate: Rational::ZERO,
            }
        }
        fn subscribe(&self, _: Listener) -> TransportSubscription {
            TransportSubscription::new(|| {})
        }
        fn supports_rate(&self, _: Rational) -> bool {
            true
        }
        fn activate(&self) {}
    }

    #[test]
    fn a_viewer_without_room_for_two_pictures_shows_the_one_that_matters() {
        let at = |n| RATE.time_of_frame(n);
        let trim = AtEdge {
            pair: None,
            frame: at(7),
        };
        let roll = AtEdge {
            pair: Some([at(8), at(9)]),
            frame: at(9),
        };
        for (splits, asked) in [
            (true, ["Dragging 7", "8 | 9", "seek 7", "8 | 9"]),
            (false, ["Dragging 7", "Dragging 9", "seek 7", "seek 9"]),
        ] {
            let screen = Screen {
                splits,
                ..Screen::default()
            };
            for dragging in [true, false] {
                trim.show(&screen, dragging);
                roll.show(&screen, dragging);
            }
            assert_eq!(*screen.asked.borrow(), asked);
        }
    }

    #[test]
    fn leaving_forgets_the_edge_but_not_the_preview() {
        let mut view = TrimView {
            readout: None,
            pending: Some(AtEdge {
                pair: None,
                frame: Time::ZERO,
            }),
            away: true,
            previewing: true,
            timer: None,
        };
        view.leave();
        assert!(!view.is_away() && view.pending.is_none());
        assert!(view.previewing, "until the project's timeline is loaded");
        view.reloaded();
        assert!(!view.previewing);
    }
}
