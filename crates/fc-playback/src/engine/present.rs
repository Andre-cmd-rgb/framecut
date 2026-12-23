//! The present thread: hands each frame to the sink when it is due.
//!
//! It binds the frame with the newest looks, grades and titles right before drawing it, and
//! keeps what it drew: a frame that comes out the same isn't drawn again, and one whose looks,
//! titles or target changed while paused is. It sleeps until a frame is due or a control call,
//! the decode thread or the sink wakes it.

use std::path::PathBuf;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use fc_core::{FrameRate, Rational, Rounding, Time};

use super::stage::{Grades, Overlay, Stage};
use super::{HealthListener, PlaybackState, Queued, Shared, State, restart_from};
use crate::clock::Clock;
use crate::health::{self, PlaybackHealth, PreviewQuality};
use crate::plan::{LookTable, Slot, Target, TitleBindings, TitleHolder, TitleId, TitlePrep, bind};
use crate::sink::{SinkError, SinkPresent, VideoSink};
use crate::trace::{Fate, TraceEvent};

mod pair;

/// The most a frame is handed to the sink before it is due. A picture can reach the screen
/// at most this much before its time, so it stays under one refresh of the fastest common
/// displays (240 Hz): never a whole refresh early, whatever the frame rate (a quarter of a
/// 24 fps frame would be more than a 120 Hz refresh).
pub(super) const MAX_LEAD: Duration = Duration::from_millis(4);

/// How often one frame is bound again because the sink's target changed under it.
const MAX_BINDS: usize = 3;

/// What a frame is drawn with, as of one moment.
struct View {
    sink: Arc<dyn VideoSink>,
    stage: Stage,
    grades: Arc<Grades>,
    /// The device the frames of the queue and on screen were decoded for.
    device: u64,
    target_gen: u64,
    titles_ready: u64,
    luts_loaded: u64,
}

impl State {
    fn view(&self) -> Option<View> {
        Some(View {
            sink: Arc::clone(&self.sink),
            stage: self.stage.clone()?,
            grades: Arc::clone(&self.grades),
            device: self.device,
            target_gen: self.target_gen,
            titles_ready: self.titles_ready,
            luts_loaded: self.luts_loaded,
        })
    }
}

/// What the sink shows.
struct Showing {
    slot: Arc<Slot>,
    looks: Arc<LookTable>,
    titles: Arc<TitleBindings>,
    target: Target,
}

enum Drawn {
    New(SinkPresent),
    /// The same picture is on screen already.
    Same,
    /// A title isn't rasterized at the target's size yet (or the target keeps changing): the
    /// picture before stays up. Whatever ends that wakes this thread.
    NotReady,
    Failed(String),
}

struct Screen<'a> {
    shared: &'a Shared,
    titles: &'a TitlePrep,
    overlay: Overlay,
    /// The sink's target, until it says that it changed.
    target: Option<Target>,
    target_gen: u64,
    bound: Bound,
    showing: Option<Showing>,
    /// Two frames side by side instead, while something is trimmed.
    pair: pair::Halves,
}

/// The titles bound for the frame drawn last.
#[derive(Default)]
struct Bound {
    ids: Vec<TitleId>,
    titles: Arc<TitleBindings>,
    /// `State::titles_ready` they were bound at.
    ready: u64,
}

impl Bound {
    /// Binds the titles `slot` shows, asking for missing ones. Returns whether all are there.
    fn update(&mut self, prep: &TitlePrep, slot: &Slot, view: &View, target: Target) -> bool {
        if slot.titles().next().is_none() {
            return true;
        }
        let program = &view.stage.program;
        let size = (target.width, target.height);
        let all = |b: &Bound| b.ids.iter().all(|id| b.titles.is_ready(*id));
        if self.titles.program() != program.id()
            || self.titles.size() != size
            || !slot.titles().eq(self.ids.iter().copied())
            || (self.ready != view.titles_ready && !all(self))
        {
            self.ids.clear();
            self.ids.extend(slot.titles());
            self.ready = view.titles_ready;
            self.titles =
                Arc::new(prep.bind_titles(TitleHolder::Screen, program, &self.ids, size.0, size.1));
        }
        all(self)
    }
}

impl Screen<'_> {
    /// Whatever the sink shows, the next frame is drawn, for its target then.
    fn invalidate(&mut self) {
        self.target = None;
        self.showing = None;
    }

    /// Draws `slot` with the looks, grades and titles of `view`, unless the same picture is on
    /// screen already and `force` is off.
    fn draw(&mut self, slot: &Arc<Slot>, view: &View, force: bool) -> Drawn {
        if self.target_gen != view.target_gen {
            self.target_gen = view.target_gen;
            self.invalidate();
        }
        let mut missing: Vec<PathBuf> = Vec::new();
        let looks = self.overlay.table(
            &view.stage,
            &view.grades,
            &self.shared.luts,
            view.luts_loaded,
            &mut missing,
        );
        for lut in missing {
            self.shared.opener.load_lut(lut);
        }
        for _ in 0..MAX_BINDS {
            let output = self.shared.config.output;
            let target = *self.target.get_or_insert_with(|| view.sink.target(output));
            if target.device != view.device {
                // The sink moved to another device a moment ago. The frame can't be drawn
                // there; it is decoded again.
                self.invalidate();
                self.shared.target_changed();
                return Drawn::NotReady;
            }
            if !self.bound.update(self.titles, slot, view, target) {
                return Drawn::NotReady;
            }
            let titles = Arc::clone(&self.bound.titles);
            let plan = bind(slot, &looks, &titles, target);
            let same = !force
                && self.showing.as_ref().is_some_and(|s| {
                    plan.same_composition(&bind(&s.slot, &s.looks, &s.titles, s.target))
                });
            let result = if same {
                Ok(None)
            } else {
                view.sink.show_plan(&plan).map(Some)
            };
            match result {
                // Also when it is the same picture: the slot before can be let go.
                Ok(present) => {
                    self.showing = Some(Showing {
                        slot: Arc::clone(slot),
                        looks,
                        titles,
                        target,
                    });
                    return present.map_or(Drawn::Same, Drawn::New);
                }
                Err(SinkError::TargetChanged) => self.invalidate(),
                Err(SinkError::DeviceLost(reason)) => {
                    self.invalidate();
                    self.shared
                        .device_failed(&view.sink, target.device, &reason);
                    return Drawn::Failed(reason);
                }
                Err(SinkError::Failed(reason)) => {
                    self.showing = None;
                    return Drawn::Failed(reason);
                }
            }
        }
        Drawn::NotReady
    }

    /// The timeline closed: the sink shows its background and nothing is kept.
    fn blank(&mut self) {
        self.invalidate();
        self.overlay.clear();
        self.bound = Bound::default();
        self.titles.release(TitleHolder::Screen);
        let (sink, device) = {
            let st = self.shared.lock();
            (Arc::clone(&st.sink), st.device)
        };
        if let Err(SinkError::DeviceLost(reason)) = sink.show_gap() {
            self.shared.device_failed(&sink, device, &reason);
        }
        self.let_go();
    }

    /// Lets the decode thread know that a frame isn't on screen any more, so it can use its
    /// surfaces again. While playing, taking the next frame off the queue does.
    fn let_go(&self) {
        // Under the lock, so it can't miss this between looking and waiting.
        drop(self.shared.lock());
        self.shared.decode_cv.notify_all();
    }
}

/// What a presented frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// A frame of playback: traced, and reported.
    Playback,
    /// The still wanted while paused: reported.
    Still,
    /// A drag's earlier move, on the way to the still wanted: not reported, since the
    /// playhead is elsewhere. Or pictures near the ones wanted.
    Preview,
}

/// Where a frame of playback came in the queue.
#[derive(Debug, Clone, Copy, Default)]
struct Passed {
    /// Frames before it that weren't shown, and of those the ones never decoded.
    dropped: u32,
    skipped: u32,
    /// Frames still queued after it.
    depth: u32,
}

/// Calls the health listener, if the health changed, without engine locks held.
fn report_health(listener: Option<HealthListener>, health: Option<PlaybackHealth>) {
    if let (Some(l), Some(h)) = (listener, health) {
        l(h);
    }
}

/// Draws `q`, records it and tells the listeners. Returns how long the sink took, or `None`
/// when it drew nothing: the same picture is on screen, or the frame isn't ready to be drawn.
/// A still that isn't ready goes back to the queue, to be drawn once it is.
fn show(
    screen: &mut Screen<'_>,
    q: Queued,
    view: &View,
    due: Time,
    passed: Passed,
    kind: Shown,
) -> Showed {
    let shared = screen.shared;
    let clock_at = shared.clock.now();
    let drawn = screen.draw(&q.slot, view, q.refresh);
    let (request, run, near) = (q.request, q.run, q.near);
    let mut st = shared.lock();
    if kind == Shown::Still {
        st.drawing = false;
    }
    // A seek, pause or play came while it was drawn: the draw can't be recalled, but its
    // position isn't reported after theirs.
    let stale = match kind {
        Shown::Still => run != st.run,
        Shown::Playback => run != st.run || !st.playing,
        Shown::Preview => false,
    };
    let (present, reused, error) = match drawn {
        Drawn::New(p) => (Some(p), false, q.slot.error.clone()),
        Drawn::Same => (None, true, q.slot.error.clone()),
        Drawn::Failed(e) => (None, false, Some(e)),
        Drawn::NotReady => {
            match kind {
                Shown::Still if !stale && !st.playing => {
                    st.still_pending = true;
                    st.queue.push_front(q);
                }
                // It is over before it is ready.
                Shown::Still | Shown::Preview => {}
                Shown::Playback => {
                    // The picture before stays up; the playhead goes on.
                    let listener = st.listener.clone().filter(|_| !stale);
                    drop(st);
                    if let Some(l) = listener {
                        l(due, PlaybackState::Playing);
                    }
                }
            }
            return Showed::NotReady;
        }
    };
    let now = st.interactions.ms(Instant::now());
    if let Some(id) = request
        && let Some(r) = st.interactions.get_mut(id)
        && near
    {
        // The exact one is still to come, or was replaced.
        r.near_shown_ms.get_or_insert(now);
    } else if let Some(id) = request
        && let Some(r) = st.interactions.get_mut(id)
    {
        r.shown_ms = Some(now);
        r.fate = if error.is_some() || r.error.is_some() {
            Fate::Failed
        } else if kind == Shown::Preview {
            Fate::Preview
        } else {
            Fate::Shown
        };
        if r.error.is_none() {
            r.error.clone_from(&error);
        }
    }
    match kind {
        Shown::Still if !stale => {
            // Settles that asked for this still complete with it.
            let exact = request
                .and_then(|id| st.interactions.get(id))
                .and_then(|r| r.exact);
            for id in std::mem::take(&mut st.settles) {
                if let Some(r) = st.interactions.get_mut(id) {
                    r.shown_ms = Some(now);
                    r.fate = Fate::Shown;
                    r.exact = exact;
                }
            }
            st.on_screen = request;
        }
        _ => st.on_screen = None,
    }
    let mut health = None;
    if kind == Shown::Playback {
        let cost = present.unwrap_or_default();
        let now = shared.timer.now();
        health = record(&mut st, q, due, clock_at, now, passed, &cost, reused, error);
    }
    let listener = st
        .listener
        .clone()
        .filter(|_| kind != Shown::Preview && !stale);
    let health_listener = health.and(st.health_listener.clone());
    let state = if st.playing {
        PlaybackState::Playing
    } else {
        PlaybackState::Paused
    };
    drop(st);
    if let Some(l) = listener {
        l(due, state);
    }
    report_health(health_listener, health);
    if kind != Shown::Playback || stale {
        screen.let_go();
    }
    present.map_or(Showed::Nothing, |p| Showed::Drawn(p.cpu_time))
}

/// What [`show`] did.
enum Showed {
    /// Drawn; how long the sink took.
    Drawn(Duration),
    /// The same picture was on screen already, or drawing failed.
    Nothing,
    NotReady,
}

/// Traces a frame of playback. Returns the health to report, if it changed.
#[expect(clippy::too_many_arguments, reason = "one trace event, spelled out")]
fn record(
    st: &mut State,
    q: Queued,
    due: Time,
    clock_at: Time,
    now: Instant,
    passed: Passed,
    cost: &SinkPresent,
    reused: bool,
    error: Option<String>,
) -> Option<PlaybackHealth> {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let starts_run = st.trace.last_run != Some(q.run);
    st.trace.last_run = Some(q.run);
    let late_ms = (clock_at - due).as_secs_f64() * 1000.0;
    let shown = health::Shown {
        at: now,
        starts_run,
        queue_depth: passed.depth as usize,
        capacity: st.frames_ahead,
        late_ms,
        interval_ms: st.trace.frame_interval_ms,
        dropped: passed.dropped,
        draining: st.next_decode >= st.end,
    };
    if st.health.monitor.shown(shown) == Some(true) {
        st.trace.risk_entries += 1;
    }
    if !st.trace.keeps_frames {
        return st.health.changed();
    }
    let runs = q.slot.requests.iter().enumerate();
    let runs = runs.filter(|(i, r)| !q.slot.requests[..*i].iter().any(|o| o.run == r.run));
    let event = TraceEvent {
        index: q.index,
        due_ms: due.as_secs_f64() * 1000.0,
        clock_ms: clock_at.as_secs_f64() * 1000.0,
        late_ms,
        wall_ms: ms(now.duration_since(st.trace.start)),
        dropped_before: passed.dropped,
        queue_depth: passed.depth,
        decode_ms: q.decode_ms,
        resolve_ms: q.resolve_ms,
        present_ms: ms(cost.cpu_time),
        lock_wait_ms: ms(cost.lock_wait),
        submit_ms: ms(cost.submit),
        zero_copy: cost.zero_copy,
        proxy: q.proxy,
        runs: runs.count() as u32,
        layers: q.slot.layers.len() as u32,
        reused,
        source: q.source,
        decode_path: q.decode_path,
        profile: Arc::clone(&st.profile_name),
        error,
        starts_run,
        skipped_before: passed.skipped,
        at_risk: st.health.monitor.at_risk(),
        reduced: st.health.quality == PreviewQuality::Reduced,
    };
    st.trace.push(event);
    st.health.changed()
}

/// Stops at the end of the timeline, on its last frame. The clock stops under the lock, so a
/// `play` right now can't have its clock stopped after it started. If the last frame isn't on
/// screen (video was hidden, or an edit moved the end), it is decoded and drawn as a still
/// once it can be seen.
fn stop_at_end(shared: &Shared, mut st: MutexGuard<'_, State>, rate: FrameRate) {
    let last = st.last();
    st.playing = false;
    if st.video_on() && st.is_on_air(last) {
        st.playhead = last;
        st.next_decode = last + 1;
    } else {
        restart_from(shared, &mut st, last);
    }
    shared.clock.stop();
    shared.clock.set(rate.time_of_frame(last));
    let listener = st.listener.clone();
    drop(st);
    shared.decode_cv.notify_all();
    if let Some(l) = listener {
        l(rate.time_of_frame(last), PlaybackState::Paused);
    }
}

/// One step while paused: draws the still wanted, a drag's earlier move or the frame on
/// screen with what changed about it; or waits.
fn paused(
    screen: &mut Screen<'_>,
    mut st: MutexGuard<'_, State>,
    rate: FrameRate,
    not_ready: &mut Option<(u64, u64, u64)>,
) {
    let shared = screen.shared;
    if st.lost.is_some() && screen.showing.take().is_some() {
        drop(st);
        screen.let_go();
        return;
    }
    // Hidden, a still decoded meanwhile waits in the queue until video can be seen.
    if st.video_on()
        && let Some(view) = st.view()
    {
        if st.pair.is_some() {
            pair::step(screen, st, &view);
            return;
        }
        let run = st.run;
        let waits_for = (run, st.titles_ready, st.target_gen);
        let wanted = st.queue.iter().position(|q| q.run == run && !q.preview);
        if st.still_pending
            && *not_ready != Some(waits_for)
            && let Some(q) = wanted.and_then(|i| st.queue.remove(i))
        {
            st.still_pending = false;
            st.drawing = true;
            st.redraw = false;
            st.playhead = q.index;
            st.on_air = Some(Arc::clone(&q.slot));
            // Previews of earlier moves still waiting are too late now.
            st.queue.clear();
            drop(st);
            let due = rate.time_of_frame(q.index);
            let showed = show(screen, q, &view, due, Passed::default(), Shown::Still);
            *not_ready = matches!(showed, Showed::NotReady).then_some(waits_for);
            return;
        }
        // A drag's earlier move, on the way to the still wanted.
        let preview = st.queue.iter().position(|q| q.preview);
        if let Some(q) = preview.and_then(|i| st.queue.remove(i)) {
            if q.near && !view.stage.program.same_shots(q.index, st.playhead) {
                // The playhead went on to another shot meanwhile.
                drop(st);
                drop(q);
                screen.let_go();
                return;
            }
            st.on_air = Some(Arc::clone(&q.slot));
            drop(st);
            let due = rate.time_of_frame(q.index);
            show(screen, q, &view, due, Passed::default(), Shown::Preview);
            return;
        }
        // A frame from before an edit isn't drawn again: the edit's is on its way.
        if std::mem::take(&mut st.redraw)
            && let Some(slot) = st.on_air.clone()
            && slot.program == view.stage.program.id()
        {
            drop(st);
            screen.draw(&slot, &view, false);
            screen.let_go();
            return;
        }
    }
    wait(shared, st, None);
}

/// Waits until woken, or for `at_most`.
fn wait(shared: &Shared, st: MutexGuard<'_, State>, at_most: Option<Duration>) {
    shared.sleeps();
    match at_most {
        Some(d) => drop(shared.present_cv.wait_timeout(st, d)),
        None => drop(shared.present_cv.wait(st)),
    }
}

/// Until `time`, by the clock at `now`, but checking again at least every 50 ms: the audio
/// device's clock drifts from this thread's timer.
fn until(time: Time, now: Time) -> Duration {
    Duration::from_secs_f64((time - now).as_secs_f64().max(0.0)).min(Duration::from_millis(50))
}

pub(super) fn present_loop(shared: &Shared, titles: &TitlePrep) {
    let mut screen = Screen {
        shared,
        titles,
        overlay: Overlay::default(),
        target: None,
        target_gen: 0,
        bound: Bound::default(),
        showing: None,
        pair: pair::Halves::default(),
    };
    // The run in which frames are missing at their due times, until one is shown in its own
    // time again: a stall counts once, however many frames it holds up.
    let mut starved: Option<u64> = None;
    // The still last found not ready, and what it waits for: it is tried again once one of
    // them moves.
    let mut not_ready: Option<(u64, u64, u64)> = None;
    // Frames of this run not shown because a title was missing, to count with the next one.
    let mut held = (0u64, 0u32, 0u32);
    // The frame last reported while there was no device to draw it, and its run.
    let mut told: Option<(u64, i64)> = None;
    // How long before its due time a frame is handed to the sink: recent present times.
    let mut lead = Duration::ZERO;
    loop {
        let mut st = shared.lock();
        if st.shutdown {
            return;
        }
        if st.blank {
            // The timeline was cleared: let the sink release what it holds.
            st.blank = false;
            drop(st);
            screen.blank();
            continue;
        }
        if st.pair.is_none() && screen.pair.in_use() {
            drop(st);
            screen.leave_pair();
            continue;
        }

        if std::mem::take(&mut st.ask_sink) && st.lost.is_some() {
            let sink = Arc::clone(&st.sink);
            drop(st);
            // Fails again until there is another device. The sink says when there is; asking
            // covers one that replaced it without a word.
            let _ = sink.show_gap();
            shared.target_changed();
            continue;
        }

        // Paused or hidden, nothing is at risk: back to full quality, redrawing a paused
        // picture shown at reduced quality.
        if !st.playing || !st.video_on() {
            let reset = st.health.monitor.reset().is_some();
            let restore = st.health.quality == PreviewQuality::Reduced;
            if reset || restore {
                st.health.quality = PreviewQuality::Full;
                let redraw = restore && st.video_on() && !st.playing && !st.still_pending;
                st.redraw |= redraw;
                let health = st.health.changed();
                let listener = st.health_listener.clone();
                let sink = Arc::clone(&st.sink);
                drop(st);
                if restore {
                    sink.set_preview_quality(PreviewQuality::Full, redraw);
                    screen.invalidate();
                }
                report_health(listener, health);
                continue;
            }
        }

        let Some(seq) = st.seq.clone() else {
            wait(shared, st, None);
            continue;
        };
        let rate = seq.frame_rate();

        if !st.playing {
            paused(&mut screen, st, rate, &mut not_ready);
            continue;
        }

        if !st.video_on() {
            if screen.showing.take().is_some() {
                // Its surfaces aren't needed until video can be seen again.
                drop(st);
                screen.let_go();
                continue;
            }
            // Nothing is decoded or drawn. Sleep until the sequence ends, to stop on its last
            // frame; that frame is drawn when video can be seen again. The clock never runs
            // faster than real time, and a seek, pause or change of visibility wakes this. But
            // sound that isn't ready must not hold it up.
            let end = seq.duration();
            let now = shared.clock.now();
            if now >= end {
                stop_at_end(shared, st, rate);
                continue;
            }
            let mut rest = Duration::from_secs_f64((end - now).as_secs_f64());
            // Only the device is missing: whoever looks at the window sees the playhead go on.
            if st.visible {
                let index = rate.frame_at(now, Rounding::Down).clamp(0, st.last());
                if told != Some((st.run, index)) {
                    told = Some((st.run, index));
                    let listener = st.listener.clone();
                    drop(st);
                    if let Some(l) = listener {
                        l(rate.time_of_frame(index), PlaybackState::Playing);
                    }
                    continue;
                }
                rest = rest.min(until(rate.time_of_frame(index + 1), now));
            }
            let look = shared.clock.look_within();
            wait(shared, st, Some(look.map_or(rest, |l| rest.min(l))));
            continue;
        }

        let Some(front_index) = st.queue.front().map(|q| q.index) else {
            if st.next_decode >= st.end {
                // The last picture stays up until the sequence ends, so its sound plays out.
                let now = shared.clock.now();
                let end = seq.duration();
                if now < end {
                    wait(shared, st, Some(until(end, now)));
                } else {
                    stop_at_end(shared, st, rate);
                }
                continue;
            }
            // Nothing decoded yet. Wait until the next frame is due: if it still isn't there
            // during continuous playback, the decoder missed its deadline (an underflow). The
            // first frame after a start, seek or edit is due at once and isn't counted.
            let due = rate.time_of_frame(st.next_decode);
            let now = shared.clock.now();
            if now < due {
                wait(shared, st, Some(until(due, now)));
                continue;
            }
            if st.trace.last_run == Some(st.run) && starved != Some(st.run) {
                st.trace.underflows += 1;
                starved = Some(st.run);
                if st.health.monitor.trouble(shared.timer.now()).is_some() {
                    st.trace.risk_entries += 1;
                    let health = st.health.changed();
                    let listener = st.health_listener.clone();
                    drop(st);
                    report_health(listener, health);
                    continue;
                }
            }
            // Until the decode thread has it. The sound may wait for the same drive, and what
            // else is heard should go on.
            wait(shared, st, shared.clock.look_within());
            continue;
        };

        let due = rate.time_of_frame(front_index);
        let now = shared.clock.now();
        // Hand the frame over a measured lead before it is due, so the sink is done by then.
        let early = Time::from_seconds(Rational::new(lead.as_micros() as i64, 1_000_000));
        if now + early < due {
            drop(st);
            // A plain sleep: it has the high-resolution timer a condvar timeout lacks.
            shared.timer.sleep(until(due - early, now));
            continue;
        }
        // Drop frames whose successor is already due: showing them would only add lag.
        let mut passed = Passed::default();
        while st.queue.len() > 1 && rate.time_of_frame(st.queue[1].index) <= now {
            if let Some(late) = st.queue.pop_front() {
                passed.dropped += 1;
                passed.skipped += late.skipped_before;
            }
        }
        let Some(mut view) = st.view() else {
            // Nothing is queued before the decode thread published a stage.
            st.queue.clear();
            continue;
        };
        let Some(q) = st.queue.pop_front() else {
            continue;
        };
        passed.skipped += q.skipped_before;
        passed.dropped += passed.skipped;
        if held.0 == q.run {
            passed.dropped += held.1;
            passed.skipped += held.2;
        }
        held = (q.run, 0, 0);
        passed.depth = st.queue.len() as u32;
        let due = rate.time_of_frame(q.index);
        if now < due + rate.frame_duration() {
            starved = None;
        }
        st.playhead = q.index;
        st.on_air = Some(Arc::clone(&q.slot));
        // This frame is drawn with whatever changed so far.
        st.redraw = false;
        let wanted = st.health.wanted(shared.config.step_down);
        let quality = (wanted != st.health.quality).then_some(wanted);
        drop(st);
        shared.decode_cv.notify_all();
        if let Some(quality) = quality {
            // Applied right before the frame it is for; reported with it.
            let supported = view.sink.set_preview_quality(quality, false);
            let mut st = shared.lock();
            if supported || quality == PreviewQuality::Full {
                st.health.quality = quality;
                screen.invalidate();
            } else {
                st.health.fixed_quality = true;
            }
            view.target_gen = st.target_gen;
        }
        match show(&mut screen, q, &view, due, passed, Shown::Playback) {
            Showed::Drawn(took) => {
                // Follows slow presents at once and fast ones slowly, at most a quarter frame
                // and never `MAX_LEAD`.
                let ceiling = Duration::from_secs_f64(rate.frame_duration().as_secs_f64() / 4.0);
                lead = took
                    .max(lead.mul_f64(15.0 / 16.0))
                    .min(ceiling.min(MAX_LEAD));
            }
            Showed::Nothing => {}
            Showed::NotReady => held = (held.0, passed.dropped + 1, passed.skipped),
        }
    }
}
