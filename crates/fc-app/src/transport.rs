//! Transport: play, pause, shuttle and seek one program (the timeline or a source clip).
//!
//! The playback engine implements [`Transport`] (see `playback.rs`). Where no video surface
//! exists, [`StubTransport`] moves the playhead for editing and doesn't play (see
//! `devices.rs`). Listeners may be called from any thread; [`pump_updates`] forwards them
//! to the UI and redraws at most 30 times a second while playing, and only on change otherwise.

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use fc_core::{FrameRate, MediaId, Rational, Rounding, Time};
use fc_playback::trace::SeekIntent;
use fc_timeline::Sequence;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::{BackgroundExecutor, ForegroundExecutor, Task};

/// The two programs the viewer can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    Timeline = 0,
    Source = 1,
}

/// What a transport plays.
#[derive(Debug, Clone, PartialEq)]
pub enum Program {
    /// A snapshot of the sequence. Reloaded after every edit; the time is kept.
    Timeline(Sequence),
    /// A source clip, shown on its own (Media page).
    Source {
        media: MediaId,
        frame_rate: FrameRate,
        duration: Time,
        /// Whether it has a picture: music has none.
        has_video: bool,
        /// Play its sound too.
        has_audio: bool,
        /// The source time of the picture the program's first frame shows; its sound starts
        /// half a frame before it. The program is `duration` long from there.
        offset: Time,
    },
}

impl Program {
    pub fn frame_rate(&self) -> FrameRate {
        match self {
            Program::Timeline(seq) => seq.frame_rate(),
            Program::Source { frame_rate, .. } => *frame_rate,
        }
    }

    pub fn duration(&self) -> Time {
        match self {
            Program::Timeline(seq) => seq.duration(),
            Program::Source { duration, .. } => *duration,
        }
    }
}

/// The transport's state, as sent to listeners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportStatus {
    /// Start time of the frame on screen.
    pub time: Time,
    /// Playback speed: 0 paused, 1 normal, negative in reverse.
    pub rate: Rational,
}

pub type Listener = Box<dyn Fn(TransportStatus) + Send + Sync>;

/// Implemented by the playback engine.
pub trait Transport {
    /// Plays `program` from now on, keeping the time. Loading the program already loaded
    /// changes nothing.
    fn load(&self, program: Program);
    /// Forgets the program (no clip selected, another project opened) and pauses: the
    /// viewer shows nothing rather than what was loaded before.
    fn unload(&self);
    /// Starts or changes playback at `rate` (1 is real time, -2 is double speed backwards).
    fn play(&self, rate: Rational);
    fn pause(&self);
    /// Shows the frame at `time` (clamped to the program).
    fn seek(&self, time: Time);
    /// [`Transport::seek`] for a drag of the playhead: `intent` says whether the pointer still
    /// moves, so that pictures keep coming while it does, or came to rest. Pause once when the
    /// drag starts, and settle once when it ends.
    ///
    /// Like the rest of this trait it has no default, so that a transport around another one
    /// can't forget to pass it on.
    fn scrub(&self, time: Time, intent: SeekIntent);
    /// Shows the frames at `left` and `right` side by side while something is trimmed, until
    /// the next seek or play; the time stays. Only the latest two asked for count. Returns
    /// false, changing nothing, where only one picture can be shown.
    fn show_pair(&self, left: Time, right: Time) -> bool;
    /// The time of the frame a seek to `time` shows: on the program's frame grid and inside
    /// the program. The position reported once that frame is on screen carries this time, so
    /// a caller that waits for its seek waits for this, not for `time`.
    fn frame_at(&self, time: Time) -> Time;
    fn status(&self) -> TransportStatus;
    /// Calls `listener` on every change of time or rate, from any thread, until the returned
    /// guard is dropped.
    fn subscribe(&self, listener: Listener) -> TransportSubscription;
    /// Whether [`Transport::play`] can run at `rate` natively. Callers map other shuttle
    /// speeds to what is supported.
    fn supports_rate(&self, rate: Rational) -> bool;
    /// The viewer now shows this program. Transports that share one output (the engine)
    /// switch to it; others need nothing.
    fn activate(&self);
}

/// What a position the transport reports means for the playhead the UI shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reported {
    /// The position is where the program is now: the playhead follows it.
    pub current: bool,
    /// The frame of the last seek sent is on screen, or the program plays: nothing is awaited
    /// any more.
    pub settled: bool,
}

/// Judges a reported position. While paused, the UI's playhead is ahead of the transport: it
/// already shows where a scrub or a seek goes, so positions of frames asked for before it are
/// stale. `scrubbing`: a scrub is held or a seek waits to be sent. `awaited`: the frame the
/// last seek sent will show ([`Transport::frame_at`], not the time asked for: a seek past the
/// end shows the last frame), until it arrives.
pub fn judge(status: TransportStatus, scrubbing: bool, awaited: Option<Time>) -> Reported {
    let playing = !status.rate.is_zero();
    Reported {
        current: playing || !(scrubbing || awaited.is_some_and(|t| t != status.time)),
        settled: playing || awaited == Some(status.time),
    }
}

/// Playhead redraws while playing are at most 30 per second.
pub const REDRAW_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 30);

/// Forwards transport updates to the UI. Every update queued since the last batch is applied
/// at once (only the latest per program matters). While playing, the next batch waits
/// [`REDRAW_INTERVAL`], so redraws stay at or below 30 a second whatever the frame rate;
/// paused, nothing waits or wakes until the next update.
///
/// `apply` returns whether a program is playing, or `None` to stop (the UI is gone).
pub async fn pump_updates<A, W, F>(
    mut updates: UnboundedReceiver<(Slot, TransportStatus)>,
    mut apply: A,
    mut wait: W,
) where
    A: FnMut([Option<TransportStatus>; 2]) -> Option<bool>,
    W: FnMut(Duration) -> F,
    F: Future<Output = ()>,
{
    while let Some((slot, status)) = updates.next().await {
        let mut latest = [None, None];
        latest[slot as usize] = Some(status);
        while let Ok((slot, status)) = updates.try_recv() {
            latest[slot as usize] = Some(status);
        }
        let Some(playing) = apply(latest) else { break };
        if playing {
            // Throttle: let further updates queue up; only the latest is drawn.
            wait(REDRAW_INTERVAL).await;
        }
    }
}

/// Unsubscribes when dropped.
pub struct TransportSubscription(Option<Box<dyn FnOnce()>>);

impl TransportSubscription {
    pub fn new(unsubscribe: impl FnOnce() + 'static) -> Self {
        TransportSubscription(Some(Box::new(unsubscribe)))
    }
}

impl Drop for TransportSubscription {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl std::fmt::Debug for TransportSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TransportSubscription")
    }
}

/// Stand-in for the playback engine where there is no video surface. It seeks and steps, for
/// editing; it doesn't play, unless it was asked to simulate playback (`devices::simulated`):
/// then it moves the playhead with a GPUI timer.
///
/// Time comes from a monotonic clock measured from the moment playback started, converted
/// exactly to a frame of the program, so it does not drift with timer jitter. It ticks once
/// per frame, or 30 times a second for faster programs, and stops its timer completely when
/// paused or at either end.
pub struct StubTransport {
    state: Rc<RefCell<StubState>>,
    foreground: ForegroundExecutor,
    background: BackgroundExecutor,
    simulate: bool,
}

struct StubState {
    rate_grid: FrameRate,
    duration: Time,
    time: Time,
    rate: Rational,
    /// Clock reading and program time when playback (re)started.
    anchor: Option<(Instant, Time)>,
    ticker: Option<Task<()>>,
    listeners: Vec<(u64, Rc<Listener>)>,
    next_listener: u64,
}

/// Shortest tick: 30 Hz.
const MIN_TICK: Duration = Duration::from_nanos(1_000_000_000 / 30);

impl StubTransport {
    pub fn new(
        foreground: ForegroundExecutor,
        background: BackgroundExecutor,
        simulate: bool,
    ) -> StubTransport {
        StubTransport {
            state: Rc::new(RefCell::new(StubState {
                rate_grid: FrameRate::FPS_24,
                duration: Time::ZERO,
                time: Time::ZERO,
                rate: Rational::ZERO,
                anchor: None,
                ticker: None,
                listeners: Vec::new(),
                next_listener: 1,
            })),
            foreground,
            background,
            simulate,
        }
    }

    fn emit(state: &Rc<RefCell<StubState>>) {
        let (status, listeners) = {
            let s = state.borrow();
            let listeners: Vec<_> = s.listeners.iter().map(|(_, l)| Rc::clone(l)).collect();
            (
                TransportStatus {
                    time: s.time,
                    rate: s.rate,
                },
                listeners,
            )
        };
        for l in listeners {
            l(status);
        }
    }

    fn start_ticker(&self) {
        let weak = Rc::downgrade(&self.state);
        let background = self.background.clone();
        let interval = {
            let s = self.state.borrow();
            let frame = s.rate_grid.frame_duration().seconds() / s.rate.abs();
            let nanos = (frame * Rational::from_int(1_000_000_000)).floor().max(1);
            Duration::from_nanos(nanos as u64).max(MIN_TICK)
        };
        let task = self.foreground.spawn(async move {
            loop {
                background.timer(interval).await;
                let Some(state) = weak.upgrade() else { break };
                let done = state.borrow_mut().advance();
                StubTransport::emit(&state);
                if done {
                    break;
                }
            }
        });
        self.state.borrow_mut().ticker = Some(task);
    }
}

impl StubState {
    /// Moves `time` to the frame the clock has reached. Returns true when it hit an end and
    /// stopped.
    fn advance(&mut self) -> bool {
        let Some((start, start_time)) = self.anchor else {
            return true;
        };
        let elapsed = start.elapsed();
        let elapsed = Time::from_seconds(Rational::new(
            elapsed.as_nanos().min(i64::MAX as u128) as i64,
            1_000_000_000,
        ));
        let target = start_time + elapsed.scale(self.rate);
        let last_frame = self.last_frame_start();
        let (time, done) = if target <= Time::ZERO {
            (Time::ZERO, self.rate.is_negative())
        } else if target >= last_frame {
            (last_frame, self.rate.is_positive())
        } else {
            (
                self.rate_grid
                    .time_of_frame(self.rate_grid.frame_at(target, Rounding::Down)),
                false,
            )
        };
        self.time = time;
        if done {
            self.rate = Rational::ZERO;
            self.anchor = None;
        }
        done
    }

    /// Start of the last frame of the program (zero for an empty one).
    fn last_frame_start(&self) -> Time {
        let frames = self.rate_grid.frame_at(self.duration, Rounding::Up);
        self.rate_grid.time_of_frame((frames - 1).max(0))
    }

    /// The frame a seek to `time` shows: snapped down to the grid, inside the program.
    fn frame_at(&self, time: Time) -> Time {
        self.rate_grid
            .time_of_frame(
                self.rate_grid
                    .frame_at(time.max(Time::ZERO), Rounding::Down),
            )
            .min(self.last_frame_start())
    }
}

impl Transport for StubTransport {
    fn load(&self, program: Program) {
        let changed = {
            let mut s = self.state.borrow_mut();
            if s.rate_grid == program.frame_rate() && s.duration == program.duration() {
                return;
            }
            s.rate_grid = program.frame_rate();
            s.duration = program.duration();
            let clamped = s.time.min(s.last_frame_start()).max(Time::ZERO);
            let changed = clamped != s.time;
            s.time = clamped;
            if s.anchor.is_some() {
                s.anchor = Some((Instant::now(), s.time));
            }
            changed
        };
        if changed {
            StubTransport::emit(&self.state);
        }
    }

    fn unload(&self) {
        self.pause();
        self.state.borrow_mut().duration = Time::ZERO;
        self.seek(Time::ZERO);
    }

    fn play(&self, rate: Rational) {
        if rate.is_zero() || !self.simulate {
            self.pause();
            return;
        }
        {
            let mut s = self.state.borrow_mut();
            let at_end = s.time >= s.last_frame_start() && rate.is_positive();
            let at_start = s.time <= Time::ZERO && rate.is_negative();
            if at_end || at_start {
                return;
            }
            s.rate = rate;
            s.anchor = Some((Instant::now(), s.time));
            s.ticker = None;
        }
        self.start_ticker();
        StubTransport::emit(&self.state);
    }

    fn pause(&self) {
        let was_playing = {
            let mut s = self.state.borrow_mut();
            // Dropping the task cancels its timer: nothing runs while paused.
            s.ticker = None;
            s.anchor = None;
            let was = !s.rate.is_zero();
            s.rate = Rational::ZERO;
            was
        };
        if was_playing {
            StubTransport::emit(&self.state);
        }
    }

    fn seek(&self, time: Time) {
        {
            let mut s = self.state.borrow_mut();
            s.time = s.frame_at(time);
            if s.anchor.is_some() {
                s.anchor = Some((Instant::now(), s.time));
            }
        }
        StubTransport::emit(&self.state);
    }

    /// Every seek shows its frame at once.
    fn scrub(&self, time: Time, _: SeekIntent) {
        self.seek(time);
    }

    /// There is no picture.
    fn show_pair(&self, _: Time, _: Time) -> bool {
        false
    }

    fn frame_at(&self, time: Time) -> Time {
        self.state.borrow().frame_at(time)
    }

    fn status(&self) -> TransportStatus {
        let s = self.state.borrow();
        TransportStatus {
            time: s.time,
            rate: s.rate,
        }
    }

    fn supports_rate(&self, _: Rational) -> bool {
        true
    }

    fn activate(&self) {}

    fn subscribe(&self, listener: Listener) -> TransportSubscription {
        let id = {
            let mut s = self.state.borrow_mut();
            let id = s.next_listener;
            s.next_listener += 1;
            s.listeners.push((id, Rc::new(listener)));
            id
        };
        let weak = Rc::downgrade(&self.state);
        TransportSubscription::new(move || {
            if let Some(state) = weak.upgrade() {
                state.borrow_mut().listeners.retain(|(i, _)| *i != id);
            }
        })
    }
}

/// The transport's rate chip: empty when paused or at 1×, else the rate the transport reports
/// (`2×`, `−4×`, `½×`).
pub fn rate_chip(rate: Rational) -> Option<String> {
    if rate.is_zero() || rate == Rational::ONE {
        return None;
    }
    let sign = if rate.is_negative() { "\u{2212}" } else { "" };
    let a = rate.abs();
    let body = if a.den() == 1 {
        a.num().to_string()
    } else if a == Rational::new(1, 2) {
        "\u{bd}".to_string()
    } else if a == Rational::new(1, 4) {
        "\u{bc}".to_string()
    } else {
        format!("{}/{}", a.num(), a.den())
    };
    Some(format!("{sign}{body}\u{d7}"))
}

/// Sound plays at 1× and, without pitch correction, at 2×; above that and in reverse it is
/// off, and the transport says so.
pub fn sound_off(rate: Rational) -> bool {
    rate.is_negative() || rate > Rational::from_int(2)
}

/// Next J/K/L shuttle rate: L speeds up forwards (1, 2, 4, 8), J backwards, K stops. L while
/// playing backwards stops first (zero).
pub fn shuttle(current: Rational, forward: bool) -> Rational {
    let max = Rational::from_int(8);
    if forward {
        if current.is_positive() {
            (current * Rational::from_int(2)).min(max)
        } else if current.is_negative() {
            Rational::ZERO
        } else {
            Rational::ONE
        }
    } else if current.is_negative() {
        (current * Rational::from_int(2)).max(-max)
    } else {
        -Rational::ONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuttle_steps() {
        let one = Rational::ONE;
        assert_eq!(shuttle(Rational::ZERO, true), one);
        assert_eq!(shuttle(one, true), Rational::from_int(2));
        assert_eq!(shuttle(Rational::from_int(8), true), Rational::from_int(8));
        assert_eq!(shuttle(Rational::from_int(4), false), -one);
        assert_eq!(shuttle(-one, false), Rational::from_int(-2));
        // From reverse, L stops; the next press plays.
        assert_eq!(shuttle(-one, true), Rational::ZERO);
        assert_eq!(shuttle(Rational::from_int(-8), true), Rational::ZERO);
    }

    #[test]
    fn rate_chip_shows_the_rate_that_runs() {
        let r = Rational::from_int;
        assert_eq!(rate_chip(Rational::ZERO), None);
        assert_eq!(rate_chip(Rational::ONE), None);
        assert_eq!(rate_chip(r(2)).as_deref(), Some("2\u{d7}"));
        assert_eq!(rate_chip(r(8)).as_deref(), Some("8\u{d7}"));
        assert_eq!(
            rate_chip(-Rational::ONE).as_deref(),
            Some("\u{2212}1\u{d7}")
        );
        assert_eq!(rate_chip(r(-4)).as_deref(), Some("\u{2212}4\u{d7}"));
        assert_eq!(
            rate_chip(Rational::new(1, 2)).as_deref(),
            Some("\u{bd}\u{d7}")
        );
        assert_eq!(
            rate_chip(Rational::new(-1, 2)).as_deref(),
            Some("\u{2212}\u{bd}\u{d7}")
        );
        assert_eq!(rate_chip(Rational::new(3, 2)).as_deref(), Some("3/2\u{d7}"));

        assert!(!sound_off(Rational::ONE));
        assert!(!sound_off(r(2)), "2x plays fast, without pitch correction");
        assert!(sound_off(r(4)));
        assert!(sound_off(-Rational::ONE));
        assert!(!sound_off(Rational::new(1, 2)));
    }

    /// A seek's frame arrives under the time the transport shows it at, which is not the time
    /// asked for when the seek was past the end: waiting for the asked time would never end,
    /// and every later paused position would be thrown away as stale.
    #[test]
    fn a_seek_past_the_end_settles_on_the_last_frame() {
        let rate = FrameRate::FPS_24;
        let paused = |frame: i64| TransportStatus {
            time: rate.time_of_frame(frame),
            rate: Rational::ZERO,
        };
        let stub = StubState {
            rate_grid: rate,
            // Two and a half frames: the last frame starts at frame 2.
            duration: rate.time_of_frame(2) + rate.frame_duration().scale(Rational::new(1, 2)),
            time: Time::ZERO,
            rate: Rational::ZERO,
            anchor: None,
            ticker: None,
            listeners: Vec::new(),
            next_listener: 1,
        };
        let asked = Time::from_secs_int(10);
        let awaited = Some(stub.frame_at(asked));
        assert_eq!(awaited, Some(rate.time_of_frame(2)));
        assert_eq!(stub.frame_at(rate.time_of_frame(1)), rate.time_of_frame(1));
        // Inside a frame: its start.
        let inside = rate.time_of_frame(1) + rate.frame_duration().scale(Rational::new(1, 3));
        assert_eq!(stub.frame_at(inside), rate.time_of_frame(1));

        // An older seek's frame is stale; the awaited one moves the playhead and settles.
        let old = judge(paused(1), false, awaited);
        assert_eq!((old.current, old.settled), (false, false));
        let arrived = judge(paused(2), false, awaited);
        assert_eq!((arrived.current, arrived.settled), (true, true));
        // Waiting for the time asked for instead would leave every position stale for good.
        let never = judge(paused(2), false, Some(asked));
        assert_eq!((never.current, never.settled), (false, false));

        // While a scrub is held nothing moves the playhead, but its frame still settles.
        let held = judge(paused(2), true, awaited);
        assert_eq!((held.current, held.settled), (false, true));
        // Nothing awaited: paused positions (a pause, the end of playback) are followed.
        let idle = judge(paused(1), false, None);
        assert_eq!((idle.current, idle.settled), (true, false));
        // Playing always counts and ends the wait.
        let playing = TransportStatus {
            time: rate.time_of_frame(1),
            rate: Rational::ONE,
        };
        let running = judge(playing, true, awaited);
        assert_eq!((running.current, running.settled), (true, true));
    }

    #[test]
    fn stub_clock_lands_on_frames_and_stops_at_the_end() {
        let mut s = StubState {
            rate_grid: FrameRate::FPS_24,
            duration: Time::from_secs_int(1),
            time: Time::ZERO,
            rate: Rational::ONE,
            anchor: Some((Instant::now() - Duration::from_millis(500), Time::ZERO)),
            ticker: None,
            listeners: Vec::new(),
            next_listener: 1,
        };
        assert!(!s.advance());
        let frame = FrameRate::FPS_24.frame_at(s.time, Rounding::Down);
        assert!((12..=14).contains(&frame), "{frame}");
        assert_eq!(FrameRate::FPS_24.time_of_frame(frame), s.time);
        s.anchor = Some((Instant::now() - Duration::from_secs(5), Time::ZERO));
        assert!(s.advance());
        assert_eq!(s.time, FrameRate::FPS_24.time_of_frame(23));
        assert!(s.rate.is_zero());
    }

    /// Polls a future that never waits on anything outside the test to completion.
    fn block_on<F: Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..1_000_000 {
            if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
        panic!("the pump did not finish");
    }

    fn status(frame: i64, playing: bool) -> TransportStatus {
        TransportStatus {
            time: FrameRate::FPS_60.time_of_frame(frame),
            rate: if playing {
                Rational::ONE
            } else {
                Rational::ZERO
            },
        }
    }

    /// Simulated time: a 60 fps program plays for two seconds (one engine position per
    /// presented frame) and then pauses. Updates that arrive while the pump waits are queued.
    #[test]
    fn playing_redraws_at_most_30_times_a_second_and_paused_never_waits() {
        use futures::channel::mpsc;
        use std::cell::Cell;

        const FRAMES: i64 = 120;
        let frame = Duration::from_nanos(1_000_000_000 / 60);
        let (tx, rx) = mpsc::unbounded();
        let tx = RefCell::new(Some(tx));
        let now = Cell::new(Duration::ZERO);
        let sent = Cell::new(0i64);
        // Queues every update due by `until`; after the last frame, the pause, then closes.
        let deliver = |until: Duration| {
            let mut tx = tx.borrow_mut();
            let Some(sender) = tx.as_ref() else { return };
            while sent.get() < FRAMES && frame * sent.get() as u32 <= until {
                sender
                    .unbounded_send((Slot::Timeline, status(sent.get(), true)))
                    .unwrap();
                sent.set(sent.get() + 1);
            }
            if sent.get() == FRAMES {
                sender
                    .unbounded_send((Slot::Timeline, status(FRAMES - 1, false)))
                    .unwrap();
                *tx = None;
            }
        };
        deliver(Duration::ZERO);

        let applied: RefCell<Vec<(Duration, bool)>> = RefCell::new(Vec::new());
        let waits = Cell::new(0u32);
        block_on(pump_updates(
            rx,
            |latest| {
                let s = latest[Slot::Timeline as usize].expect("timeline update");
                assert!(latest[Slot::Source as usize].is_none());
                let playing = !s.rate.is_zero();
                applied.borrow_mut().push((now.get(), playing));
                Some(playing)
            },
            |d| {
                waits.set(waits.get() + 1);
                now.set(now.get() + d);
                deliver(now.get());
                std::future::ready(())
            },
        ));

        let applied = applied.into_inner();
        // 120 positions became about 60 redraws: at most one per interval over two seconds.
        assert!(applied.len() <= 2 * 30 + 2, "{} redraws", applied.len());
        assert!(applied.len() >= 50, "{} redraws", applied.len());
        for pair in applied.windows(2) {
            assert!(pair[1].0 - pair[0].0 >= REDRAW_INTERVAL);
        }
        // The last redraw shows the pause, and nothing waits after it.
        assert_eq!(applied.last().map(|a| a.1), Some(false));
        assert_eq!(waits.get() as usize, applied.len() - 1);
    }

    #[test]
    fn paused_updates_redraw_once_each_and_silence_redraws_nothing() {
        use futures::channel::mpsc;

        // Nothing arrives: nothing is drawn and nothing waits.
        let (tx, rx) = mpsc::unbounded::<(Slot, TransportStatus)>();
        drop(tx);
        let mut applied = 0;
        let mut waits = 0;
        block_on(pump_updates(
            rx,
            |_| {
                applied += 1;
                Some(false)
            },
            |_| {
                waits += 1;
                std::future::ready(())
            },
        ));
        assert_eq!((applied, waits), (0, 0));

        // A seek while paused: one redraw, no timer.
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send((Slot::Source, status(10, false)))
            .unwrap();
        drop(tx);
        let mut seen = Vec::new();
        let mut waits = 0;
        block_on(pump_updates(
            rx,
            |latest| {
                seen.push(latest);
                Some(false)
            },
            |_| {
                waits += 1;
                std::future::ready(())
            },
        ));
        assert_eq!(seen, vec![[None, Some(status(10, false))]]);
        assert_eq!(waits, 0);

        // The UI is gone: the pump stops at once.
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send((Slot::Timeline, status(1, true)))
            .unwrap();
        let mut calls = 0;
        block_on(pump_updates(
            rx,
            |_| {
                calls += 1;
                None
            },
            |_| std::future::ready(()),
        ));
        assert_eq!(calls, 1);
        drop(tx);
    }
}
