//! The decode thread: fills the queue with frame plans ahead of the playhead.
//!
//! It owns everything a frame is made with: the compiled program, the resolved sources, the
//! ledger of decoder sessions and the looks. Control calls only change `State`; this thread
//! picks the changes up between frames, and a control that makes the frame being decoded
//! useless cancels it.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use fc_core::{FrameRate, MediaId, Rounding, Time};
use fc_media::{DecodeControl, DecodePreferences, GpuDevice, HardwarePreference};
use fc_power::{PowerProfile, Pressure, composition_limits};

use super::drag::{Drag, Show};
use super::opener::{Lookup, Reply, Waited, lut_loop, opener_loop};
use super::pair::PairJob;
use super::stage::Stage;
use super::{Inflight, Queued, Shared, State, restart_at_clock};
use crate::clock::Clock;
use crate::plan::{
    Around, CursorPool, Evaluator, Horizon, Input, LookTable, OpenJob, Prewarm, Program, Resolve,
    RunError, Slot, SlotReport, SourceId, Sources, Target, TitleBindings, TitleHolder, TitleId,
    TitleNeed, TitlePrep, bind, decode_slot_with, open_run, wanted_frames,
};
use crate::resolve::SourceResolver;
use crate::sink::{SinkError, VideoSink};
use crate::trace::{Fate, Interaction, Names};

mod pair;

pub(super) fn decode_loop(shared: &Arc<Shared>, titles: &TitlePrep) {
    std::thread::scope(|scope| {
        // Also when this thread panics: the scope waits for the opener's threads.
        let _close = CloseOpener(shared);
        for (name, run) in [
            ("framecut-open", opener_loop as fn(&Shared)),
            ("framecut-luts", lut_loop),
        ] {
            std::thread::Builder::new()
                .name(name.into())
                .spawn_scoped(scope, move || run(shared))
                .expect("spawn opener");
        }
        Decoder::new(shared, titles).run();
    });
    // Decoders the opener handed over last close here, before the engine is gone.
    drop(shared.opener.take_replies());
}

struct CloseOpener<'a>(&'a Shared);

impl Drop for CloseOpener<'_> {
    fn drop(&mut self) {
        self.0.opener.close();
    }
}

/// How far the decoder may fall behind the clock before it skips to the frame due next.
/// Frames further behind would only be dropped by the present thread.
const CATCH_UP_FRAMES: i64 = 3;

/// After a stall, moves the decode target past frames already behind the clock: decoding them
/// would only produce frames to drop. Returns how many frames it skipped.
fn catch_up(st: &mut State, rate: FrameRate, now: Time) -> u32 {
    let due = rate.frame_at(now, Rounding::Down);
    if due - st.next_decode <= CATCH_UP_FRAMES {
        return 0;
    }
    // The frame due next: by the time it is decoded the current one is gone.
    let target = (due + 1).min(st.end - 1);
    let skipped = target - st.next_decode;
    if skipped <= 0 {
        return 0;
    }
    st.next_decode = target;
    skipped as u32
}

/// A timeline to decode for.
struct Timeline {
    generation: u64,
    seq: Arc<fc_timeline::Sequence>,
    resolver: Arc<dyn SourceResolver>,
}

/// One frame to decode.
struct Job {
    run: u64,
    index: i64,
    /// Frames the clock passed that are not decoded at all.
    skipped: u32,
    playing: bool,
    /// The seek this frame answers, if any.
    request: Option<u64>,
    /// Draw it even if the same picture is on screen.
    refresh: bool,
    /// The frame on screen, when its pictures may serve again (a redraw after an edit).
    on_air: Option<Arc<Slot>>,
    /// The playhead is being dragged, and pictures near the right ones will do if it outruns
    /// the decoder. With the frame on screen, or about to be, whose picture may be one of them.
    drag: Option<Option<Arc<Slot>>>,
    /// Cancelled when the frame becomes useless.
    control: DecodeControl,
    target_gen: u64,
    titles_ready: u64,
}

/// What there is to decode.
enum Next {
    Frame(Job),
    /// Nothing before this moment.
    Later(Instant),
    Nothing,
}

enum Work {
    Exit,
    /// Another timeline, or none.
    Timeline(Option<Timeline>),
    /// Another sink or graphics device, and which.
    Device(Arc<dyn VideoSink>, u64),
    Profile(PowerProfile),
    /// The opener answered.
    Replies,
    /// Frames no slot shows any more can be let go.
    Sweep,
    /// Video can't be seen: the pictures kept to show again go.
    Forget,
    Frame(Job),
    /// One of two frames shown side by side.
    PairSide(PairJob),
}

/// Cancelled in the middle of a frame.
struct Cancelled;

/// The titles bound for frames being prepared.
struct Ahead {
    bindings: TitleBindings,
    /// `State::titles_ready` they were bound at.
    ready: u64,
}

struct Decoder<'a> {
    shared: &'a Arc<Shared>,
    titles: &'a TitlePrep,
    pool: CursorPool,
    sources: Sources,
    /// Counts resolvers and ceilings: answers the opener made for an earlier one are dropped.
    revision: u64,
    resolver: Option<Arc<dyn SourceResolver>>,
    names: Names,
    /// Every slot made, to fill again once nobody else holds it.
    slots: Vec<Arc<Slot>>,
    /// Slots were emptied since the pool last let go of their frames.
    unswept: bool,
    /// The newest stage, and the one before the last edit: its looks stand in while a LUT
    /// loads.
    stage: Option<Stage>,
    before: Option<Stage>,
    /// The media of the files with open decoders when `sources` last forgot its answers, until
    /// an edit has sorted out which ones the timeline still uses.
    media_of: Vec<(SourceId, Vec<MediaId>)>,
    /// Runs coming up whose decoder isn't prepared yet, and those the opener was asked to
    /// prepare one for.
    upcoming: Vec<Prewarm>,
    handed: Vec<Prewarm>,
    title_needs: Vec<TitleNeed>,
    ahead: Ahead,
    /// Frames skipped and not reported with a frame yet.
    skipped: u32,
    sink: Arc<dyn VideoSink>,
    /// The device decoders share with `sink`, if it has one, and `State::device` then.
    gpu: Option<Arc<dyn GpuDevice>>,
    device: u64,
    target: Option<Target>,
    // What of `State` this thread has taken in.
    timeline_gen: u64,
    target_gen: u64,
    /// `None` before the first.
    device_gen: Option<u64>,
    profile: PowerProfile,
    /// The run the pool and the horizon are in.
    run: Option<u64>,
}

impl<'a> Decoder<'a> {
    fn new(shared: &'a Arc<Shared>, titles: &'a TitlePrep) -> Decoder<'a> {
        let (sink, device, profile) = {
            let st = shared.lock();
            (Arc::clone(&st.sink), st.device, st.profile)
        };
        let gpu = sink.device();
        let mut pool = CursorPool::new(
            composition_limits(&profile, Pressure::None),
            0,
            preferences(gpu.clone(), &profile),
        );
        pool.set_history(history_budget(&profile));
        pool.time_by(shared.timer.clone());
        Decoder {
            shared,
            titles,
            pool,
            sources: Sources::new(Resolve::Preview(profile.preview)),
            revision: 0,
            resolver: None,
            names: Names::default(),
            slots: Vec::new(),
            unswept: false,
            stage: None,
            before: None,
            media_of: Vec::new(),
            upcoming: Vec::new(),
            handed: Vec::new(),
            title_needs: Vec::new(),
            ahead: Ahead {
                bindings: TitleBindings::empty(),
                ready: 0,
            },
            skipped: 0,
            sink,
            gpu,
            device,
            target: None,
            timeline_gen: 0,
            target_gen: 0,
            device_gen: None,
            profile,
            run: None,
        }
    }

    fn run(&mut self) {
        let mut timeline = None;
        loop {
            let next = match timeline.take() {
                Some(t) => self.play(t),
                None => self.next_timeline(),
            };
            match next {
                Some(t) => timeline = t,
                None => return,
            }
        }
    }

    /// Without a timeline: waits for one. `None` at shutdown.
    fn next_timeline(&mut self) -> Option<Option<Timeline>> {
        self.close_timeline();
        loop {
            match self.next_work() {
                Work::Exit => return None,
                Work::Timeline(t) => return Some(t),
                other => self.upkeep(other),
            }
        }
    }

    /// Decodes for `timeline` until there is another one (`Some`) or shutdown (`None`).
    fn play(&mut self, timeline: Timeline) -> Option<Option<Timeline>> {
        let previous = self.stage.take();
        let program = Arc::new(Program::compile(
            Arc::clone(&timeline.seq),
            previous.as_ref().map(|s| &*s.program),
        ));
        let mut eval = Evaluator::new(&program);
        let mut horizon = Horizon::new(&program, self.shared.config.prewarm);
        self.take_over(&timeline, &program, previous, &mut eval, &mut horizon);
        loop {
            match self.next_work() {
                Work::Exit => return None,
                Work::Timeline(t) => return Some(t),
                Work::Frame(job) => {
                    self.frame(job, &timeline, &program, &mut eval, &mut horizon);
                }
                Work::PairSide(job) => {
                    self.pair_side(job, &timeline, &program, &mut eval, &mut horizon);
                }
                other => self.upkeep(other),
            }
        }
    }

    fn next_work(&mut self) -> Work {
        let shared = self.shared;
        let mut st = shared.lock();
        loop {
            if st.shutdown {
                return Work::Exit;
            }
            if self.device_gen != Some(st.device_gen) {
                self.device_gen = Some(st.device_gen);
                return Work::Device(Arc::clone(&st.sink), st.device);
            }
            if st.profile != self.profile {
                return Work::Profile(st.profile);
            }
            if std::mem::take(&mut st.replies) {
                return Work::Replies;
            }
            if st.timeline_gen != self.timeline_gen {
                self.timeline_gen = st.timeline_gen;
                let generation = st.timeline_gen;
                let timeline = st.seq.clone().zip(st.resolver.clone());
                return Work::Timeline(timeline.map(|(seq, resolver)| Timeline {
                    generation,
                    seq,
                    resolver,
                }));
            }
            if let Some(job) = st.next_of_pair(shared) {
                return Work::PairSide(job);
            }
            let later = match self.next_frame(&mut st) {
                Next::Frame(job) => return Work::Frame(job),
                Next::Later(at) => Some(at),
                Next::Nothing => None,
            };
            if !st.video_on() && self.pool.kept_pictures() > 0 {
                return Work::Forget;
            }
            if self.unswept || self.slots.iter().any(is_garbage) {
                return Work::Sweep;
            }
            shared.sleeps();
            st = match later {
                Some(at) => {
                    let left = at.saturating_duration_since(shared.timer.now());
                    let woken = shared.decode_cv.wait_timeout(st, left);
                    woken.unwrap_or_else(|e| e.into_inner()).0
                }
                None => shared.decode_cv.wait(st).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    /// The next frame the queue has room for.
    fn next_frame(&self, st: &mut State) -> Next {
        let Some(rate) = st.seq.as_ref().map(|s| s.frame_rate()) else {
            return Next::Nothing;
        };
        let want = if !st.video_on() {
            0
        } else if st.playing {
            st.frames_ahead
        } else {
            usize::from(st.still_pending)
        };
        // Previews of a drag waiting to be shown don't count.
        let run = st.run;
        let queued = st.queue.iter().filter(|q| q.run == run && !q.preview);
        let queued = queued.count();
        // Paused at the start of an empty timeline, its nothing is shown too.
        let end = if st.playing { st.end } else { st.end.max(1) };
        if queued >= want || st.next_decode >= end {
            return Next::Nothing;
        }
        // While a drag goes on, the next move most likely comes before the exact pictures would.
        let waits = st.waits == Some(run);
        let pauses_at = st.drag.as_ref().and_then(Drag::pauses_at);
        if waits && let Some(at) = pauses_at.filter(|at| *at > self.shared.timer.now()) {
            return Next::Later(at);
        }
        let skipped = if st.playing {
            catch_up(st, rate, self.shared.clock.now())
        } else {
            0
        };
        let request = st.request.take();
        if let Some(id) = request {
            let now = st.interactions.ms(Instant::now());
            if let Some(r) = st.interactions.get_mut(id) {
                r.start_ms.get_or_insert(now);
            }
        }
        st.inflight = (!st.playing).then_some(Inflight {
            preview: false,
            near: false,
            keeps_up_to: None,
        });
        Next::Frame(Job {
            run,
            index: st.next_decode,
            skipped,
            playing: st.playing,
            request,
            refresh: std::mem::take(&mut st.refresh),
            // A seek decodes its frame, to report on it.
            on_air: st
                .on_air
                .clone()
                .filter(|_| !st.playing && request.is_none()),
            drag: (st.drag.is_some() && !waits).then(|| {
                let next = st.queue.back().map(|q| Arc::clone(&q.slot));
                next.or_else(|| st.on_air.clone())
            }),
            // Under the lock, so it matches the run.
            control: self.shared.control(),
            target_gen: st.target_gen,
            titles_ready: st.titles_ready,
        })
    }

    fn upkeep(&mut self, work: Work) {
        match work {
            Work::Device(sink, device) => {
                // Nothing decoded on the old device may be drawn, or matched, again.
                self.pool.clear();
                self.sources.invalidate();
                self.revision += 1;
                self.gpu = sink.device();
                self.device = device;
                self.pool
                    .set_prefs(preferences(self.gpu.clone(), &self.profile));
                self.sink = sink;
                self.target = None;
                self.run = None;
                self.sweep();
            }
            Work::Profile(profile) => {
                let resolve = Resolve::Preview(profile.preview);
                if resolve != self.sources.mode() {
                    self.sources.set_mode(resolve);
                    self.revision += 1;
                    // Perhaps of files that don't play any more.
                    self.pool.retain_pictures(|_| false);
                }
                self.pool.set_history(history_budget(&profile));
                self.pool
                    .set_limits(composition_limits(&profile, Pressure::None));
                self.pool.set_prefs(preferences(self.gpu.clone(), &profile));
                self.profile = profile;
            }
            Work::Replies => {
                if self.take_replies() {
                    self.luts_loaded();
                }
            }
            Work::Sweep => self.sweep(),
            Work::Forget => self.pool.retain_pictures(|_| false),
            Work::Exit | Work::Timeline(_) | Work::Frame(_) | Work::PairSide(_) => {}
        }
    }

    // -- timelines -------------------------------------------------------------------------

    /// No timeline: every decoder closes, and nothing decoded stays.
    fn close_timeline(&mut self) {
        self.pool.clear();
        self.sources.refresh();
        self.revision += 1;
        self.resolver = None;
        self.stage = None;
        self.before = None;
        self.upcoming.clear();
        self.handed.clear();
        self.media_of.clear();
        self.ahead.bindings = TitleBindings::empty();
        self.titles.release(TitleHolder::Ahead);
        self.run = None;
        self.sweep();
    }

    /// Makes `program` the one frames are decoded and shown for. While playing, queued frames
    /// whose pictures the edit left alone are kept, planned anew: their pictures move over,
    /// whichever clip or layer shows them now. Decoding goes on after the last one kept, or at
    /// the clock when there is none. Decoders for files the program doesn't use close.
    fn take_over(
        &mut self,
        timeline: &Timeline,
        program: &Arc<Program>,
        previous: Option<Stage>,
        eval: &mut Evaluator<'_>,
        horizon: &mut Horizon,
    ) {
        for id in self.pool.session_sources() {
            let media: Vec<MediaId> = self.sources.media_of(id).collect();
            if !media.is_empty() {
                self.media_of.retain(|(known, _)| *known != id);
                self.media_of.push((id, media));
            }
        }
        let same = |r: &Arc<dyn SourceResolver>| Arc::ptr_eq(r, &timeline.resolver);
        if !self.resolver.as_ref().is_some_and(same) {
            // Another view of the library: ask again. Answers that come out the same keep
            // their decoders and pictures.
            self.sources.refresh();
            self.revision += 1;
            self.resolver = Some(Arc::clone(&timeline.resolver));
            // A file may have been replaced by another of the same name.
            self.pool.retain_pictures(|_| false);
        } else if self.pool.kept_pictures() > 0 {
            let runs = program.runs().iter();
            let used: HashSet<SourceId> = runs
                .filter_map(|r| Some(self.sources.known(r.media)??.id))
                .collect();
            self.pool.retain_pictures(|source| used.contains(&source));
        }
        self.pool.set_wanted(wanted_frames(
            self.shared.config.ahead,
            program.frame_rate(),
        ));
        self.upcoming.clear();
        self.handed.clear();
        self.title_needs.clear();
        self.ahead.bindings = TitleBindings::empty();
        self.stage = Some(Stage {
            timeline: timeline.generation,
            program: Arc::clone(program),
            looks: Arc::new(LookTable::new(
                program,
                previous.as_ref().map(|s| &*s.looks),
            )),
        });
        self.before = previous;

        // Plan the queued frames again, outside the lock: the old ones go on showing.
        let (run, held) = {
            let st = self.shared.lock();
            let playing = st.playing && st.video_on() && st.timeline_gen == timeline.generation;
            let held: Vec<_> = st
                .queue
                .iter()
                .filter(|q| playing && q.run == st.run)
                .map(|q| (q.index, Arc::clone(&q.slot)))
                .collect();
            (st.run, held)
        };
        let mut kept: Vec<(i64, Arc<Slot>)> = Vec::with_capacity(held.len());
        for (index, old) in &held {
            if *index >= program.frames() {
                break;
            }
            let mut slot = self.take_slot(program);
            let s = Arc::make_mut(&mut slot);
            eval.evaluate_into(*index, run, s);
            self.sources.resolve_slot(s, &*timeline.resolver);
            // Nearly always the same frame's; a trim may have moved it to another's.
            let sealed = s.adopt(old) || held.iter().any(|(_, other)| s.adopt(other));
            // One whose first look waits for its LUT is decoded again, waiting for it there.
            let ready = sealed && self.prepare_looks(program, s);
            self.slots.push(Arc::clone(&slot));
            if !ready {
                break;
            }
            kept.push((*index, slot));
        }
        drop(held);

        let going_on = {
            let mut st = self.shared.lock();
            if st.timeline_gen != timeline.generation {
                // A newer one is on its way, and takes over from the stage before.
                drop(st);
                self.stage = self.before.take();
                return;
            }
            st.stage.clone_from(&self.stage);
            let playing = st.playing && st.video_on() && st.run == run;
            if playing {
                // The present thread may have shown some of them meanwhile.
                st.queue.retain_mut(|q| {
                    let slot = kept.iter().find(|(index, _)| *index == q.index);
                    slot.is_some_and(|(_, slot)| {
                        q.slot = Arc::clone(slot);
                        (q.source, q.proxy) = describe(&mut self.names, &self.sources, slot);
                        true
                    })
                });
                match kept.last() {
                    Some((last, _)) => st.next_decode = last + 1,
                    None => restart_at_clock(self.shared, &mut st),
                }
            }
            self.shared.present_cv.notify_all();
            playing
                .then(|| kept.last())
                .flatten()
                .map(|(index, slot)| (index + 1, slot))
        };
        match going_on {
            Some((next, slot)) => {
                self.pool.rebase(program.id());
                let _ = self.pool.reserve(slot);
                horizon.seed(run, next);
            }
            // The next frame starts a run of its own.
            None => {
                self.run = None;
                self.pool.begin(program.id(), run);
            }
        }
        // Looks up only the media of open decoders.
        let mut unused = std::mem::take(&mut self.media_of);
        unused.retain(|(id, media)| {
            !media.iter().any(|m| {
                program.runs().iter().any(|r| r.media == *m)
                    && self
                        .sources
                        .resolve(*m, &*timeline.resolver)
                        .is_some_and(|e| e.id == *id)
            })
        });
        self.pool
            .retain(|key| !unused.iter().any(|(id, _)| *id == key.source));
        self.unswept = true;
        self.look_for_luts(program);
    }

    // -- frames ----------------------------------------------------------------------------

    /// Starts `run` at frame `index`, unless this thread is in it already.
    fn enter_run(&mut self, run: u64, index: i64, program: &Arc<Program>, horizon: &mut Horizon) {
        if self.run != Some(run) {
            self.run = Some(run);
            self.pool.begin(program.id(), run);
            horizon.seed(run, index);
            self.upcoming.clear();
            self.handed.clear();
            self.skipped = 0;
            self.look_for_luts(program);
        }
    }

    /// Decodes and publishes one frame. Stops early, publishing nothing, once its control is
    /// cancelled: around resolving media, opening a decoder and between decoded pictures.
    fn frame(
        &mut self,
        job: Job,
        timeline: &Timeline,
        program: &Arc<Program>,
        eval: &mut Evaluator<'_>,
        horizon: &mut Horizon,
    ) {
        let timer = &self.shared.timer;
        let start = timer.now();
        self.enter_run(job.run, job.index, program, horizon);
        self.skipped += job.skipped;
        if self.target.is_none() || self.target_gen != job.target_gen {
            self.target_gen = job.target_gen;
            self.target = Some(self.sink.target(self.shared.config.output));
        }
        let mut slot = self.take_slot(program);
        let s = Arc::make_mut(&mut slot);
        eval.evaluate_into(job.index, job.run, s);
        if job.playing {
            horizon.advance(eval, job.index, &mut self.upcoming, &mut self.title_needs);
            // More layers at once than the ledger allows are reported when they come up.
            let _ = self.pool.expect(horizon.peak());
        } else if let Some(target) = self.target {
            // Nothing is prepared for cuts and titles ahead while paused, but this frame's
            // titles rasterize while its pictures decode.
            for title in s.titles() {
                self.titles
                    .request(program, title, target.width, target.height);
            }
        }
        let mut report = SlotReport::default();
        let resolving = timer.now();
        let mut outcome = self.resolve(s, &*timeline.resolver, &job.control);
        let resolve_ms = (timer.now() - resolving).as_secs_f64() * 1000.0;
        if outcome.is_ok() {
            if let Some(on_air) = &job.on_air {
                s.adopt(on_air);
            }
            if !job.playing {
                match self.stand_in(s, &job, program, &mut report) {
                    Ok(Show::Later) => {
                        self.slots.push(slot);
                        return;
                    }
                    Ok(Show::Exact | Show::Near) => {}
                    Err(e) => outcome = Err(e),
                }
            }
            if outcome.is_ok() {
                outcome = self.decode(s, &job.control, &mut report);
            }
        }
        // A decoder that failed with its device says nothing about the file.
        let mut lost = match (&s.error, &self.gpu) {
            (Some(_), Some(gpu)) => gpu.lost().map(|loss| (self.device, loss.to_string())),
            _ => None,
        };
        if lost.is_none() && outcome.is_ok() {
            outcome = self.wait_for_looks(program, s, &job.control);
            if outcome.is_ok() && !job.control.is_cancelled() {
                lost = self.prepare_sink(&job, program, s, horizon);
            }
        }
        let (source, proxy) = describe(&mut self.names, &self.sources, s);
        let near = !s.is_exact();
        let mut q = Queued {
            run: job.run,
            index: job.index,
            decode_ms: (timer.now() - start).as_secs_f64() * 1000.0,
            resolve_ms,
            source,
            proxy,
            decode_path: report.label.clone().unwrap_or_else(|| self.names.get("")),
            skipped_before: self.skipped,
            request: job.request,
            preview: near,
            near,
            refresh: job.refresh,
            slot,
        };
        self.slots.push(Arc::clone(&q.slot));
        #[cfg(test)]
        self.shared.before_publish();
        let (published, discarded, stale) = {
            let mut st = self.shared.lock();
            // Under the lock: a control call that cancelled this frame a moment ago (a settle
            // on the frame wanted moves no run) must not see it published after.
            let cancelled =
                outcome.is_err() || lost.is_some() || job.control.is_cancelled() || st.shutdown;
            let inflight = st.inflight.take();
            // Pictures near the ones wanted leave the request to the exact ones, also when the
            // drag ended before they were there. Exact ones that came instead, as the file has
            // no usable keyframes, answer it.
            let rough = near || (cancelled && inflight.is_some_and(|f| f.near));
            let unanswered = rough && st.run == job.run && st.still_pending;
            if unanswered && st.request.is_none() {
                st.request = job.request;
            }
            let now = st.interactions.ms(Instant::now());
            if let Some(r) = job.request.and_then(|id| st.interactions.get_mut(id)) {
                record(&report, &q, r);
                if let Some((_, reason)) = &lost {
                    r.fate = Fate::Failed;
                    r.error = Some(reason.clone());
                } else if unanswered || (near && !cancelled) {
                    // Not over yet, or shown on the way.
                } else if cancelled {
                    r.fate = Fate::Cancelled;
                    r.cancelled_ms = Some(now);
                } else {
                    r.decoded_ms = Some(now);
                }
            }
            // A drag that moved on while this was decoded shows it on the way.
            let preview = !st.playing
                && st.video_on()
                && st.still_pending
                && inflight.is_some_and(|f| f.preview)
                && q.slot.has_picture();
            let publish = if near {
                // As long as they are of the shots under the playhead.
                !st.playing
                    && st.video_on()
                    && st.still_pending
                    && st.drag.is_some()
                    && q.slot.has_picture()
                    && program.same_shots(job.index, st.playhead)
            } else {
                st.run == job.run || preview
            };
            if cancelled || !publish {
                (false, Some(q), VecDeque::new())
            } else {
                st.frames_ahead = usize::from(self.pool.queue_depth());
                st.stage.clone_from(&self.stage);
                let mut stale = VecDeque::new();
                if near {
                    st.waits = Some(job.run);
                    // What waits for the screen is from earlier moves, further from the
                    // playhead.
                    stale = std::mem::take(&mut st.queue);
                } else if st.run == job.run {
                    st.next_decode = job.index + 1;
                    self.skipped = 0;
                } else {
                    q.preview = true;
                }
                st.queue.push_back(q);
                self.shared.present_cv.notify_all();
                (true, None, stale)
            }
        };
        // Frames nobody will see are released outside the lock.
        drop((discarded, stale));
        if let Some((device, reason)) = lost {
            let sink = Arc::clone(&self.sink);
            self.shared.device_failed(&sink, device, &reason);
            // The sink may not know yet.
            self.shared.lock().want_device(self.shared);
        }
        if job.playing && published {
            self.prewarm(&job, &timeline.resolver);
        }
    }

    /// Resolves the slot's media, waiting for the opener when it is probing one of them.
    fn resolve(
        &mut self,
        slot: &mut Slot,
        resolver: &dyn SourceResolver,
        control: &DecodeControl,
    ) -> Result<(), Cancelled> {
        for r in &slot.requests {
            while self.sources.known(r.media).is_none()
                && self.shared.opener.is_resolving(r.media, self.revision)
            {
                self.wait_for_opener(control)?;
            }
        }
        if control.is_cancelled() {
            return Err(Cancelled);
        }
        self.sources.resolve_slot(slot, resolver);
        Ok(())
    }

    /// Fills in pictures near the ones wanted when the playhead is dragged faster than their
    /// files decode. Notes in `State::inflight` how things are, so that the next move knows
    /// whether to wait for what is decoded now. [`Show::Later`] when the drag has to go on, or
    /// stop, before it is clear what to show.
    fn stand_in(
        &mut self,
        slot: &mut Slot,
        job: &Job,
        program: &Program,
        report: &mut SlotReport,
    ) -> Result<Show, Cancelled> {
        let open = job.drag.is_some();
        let keeps_up_to = self.with_decoders(&job.control, |this| {
            let (sources, providers) = (&this.sources, &this.shared.providers);
            let pool = &mut this.pool;
            pool.keeps_up_to(slot, sources, providers, &job.control, open, report)
        })?;
        let keeps_up_to = keeps_up_to.flatten();
        let forward = {
            let mut st = self.shared.lock();
            let drag = st.drag.as_mut().filter(|_| open);
            let show = drag.map_or(Show::Exact, |drag| {
                drag.answer(keeps_up_to, program.frame_rate())
            });
            if show == Show::Later {
                st.waits = Some(job.run);
                st.inflight = None;
                if let Some(r) = job.request.and_then(|id| st.interactions.get_mut(id)) {
                    // Nothing was done for it yet.
                    r.start_ms = None;
                }
                if st.run == job.run && st.request.is_none() {
                    st.request = job.request;
                }
                return Ok(show);
            }
            if let Some(inflight) = &mut st.inflight {
                inflight.near = show == Show::Near;
                inflight.keeps_up_to = keeps_up_to.filter(|_| show == Show::Exact);
            }
            if show == Show::Exact {
                return Ok(show);
            }
            st.drag.as_ref().and_then(Drag::forward)
        };
        let around = Around {
            shown: job.drag.as_ref().and_then(Option::as_deref),
            forward,
            program,
        };
        self.with_decoders(&job.control, |this| {
            let (sources, providers) = (&this.sources, &this.shared.providers);
            let pool = &mut this.pool;
            pool.stand_in(slot, around, sources, providers, &job.control, report)
        })?;
        Ok(Show::Near)
    }

    /// Decodes the slot's pictures. A run whose decoder the opener is preparing is waited for:
    /// opening another here would only cost a second decoder. One it hasn't started on is opened
    /// here. When the frames waiting to be shown hold the surfaces a decoder needs, it waits for
    /// them to be shown.
    fn decode(
        &mut self,
        slot: &mut Slot,
        control: &DecodeControl,
        report: &mut SlotReport,
    ) -> Result<(), Cancelled> {
        loop {
            let done = self.with_decoders(control, |this| {
                let (sources, providers) = (&this.sources, &this.shared.providers);
                decode_slot_with(slot, sources, &mut this.pool, providers, control, report)
            })?;
            if done.is_some() {
                return Ok(());
            }
            // Frames that aren't in the queue hold the surfaces: two pictures side by side, the
            // ones being drawn, and the ones the GPU isn't done with. Every round decodes at
            // least one more picture, or finds no decoder to close.
            if !self.pool.close_decoders() {
                slot.fail_pending(&RunError::Crowded.to_string());
                return Ok(());
            }
        }
    }

    /// Does `work`, again after waiting for the opener or for room when it needs that. `None`
    /// when there won't be room.
    fn with_decoders<T>(
        &mut self,
        control: &DecodeControl,
        mut work: impl FnMut(&mut Self) -> Result<T, RunError>,
    ) -> Result<Option<T>, Cancelled> {
        let mut more_room = true;
        loop {
            match work(self) {
                Ok(done) => return Ok(Some(done)),
                Err(RunError::Opening(run)) => match self.shared.opener.take_back(run) {
                    Some(job) => self.not_prepared(job),
                    None => self.wait_for_opener(control)?,
                },
                Err(RunError::Crowded) if more_room => more_room = self.wait_for_room(control)?,
                Err(RunError::Crowded) => return Ok(None),
                Err(_) => return Err(Cancelled),
            }
        }
    }

    /// Waits until a frame decoded before was shown and let go of. `false` when none is waiting
    /// to be shown any more: there won't be more room than now.
    fn wait_for_room(&mut self, control: &DecodeControl) -> Result<bool, Cancelled> {
        let shared = self.shared;
        let mut st = shared.lock();
        loop {
            if control.is_cancelled() {
                return Err(Cancelled);
            }
            let waiting = st.video_on() && !st.queue.is_empty();
            if !waiting || self.slots.iter().any(is_garbage) {
                drop(st);
                self.sweep();
                return Ok(waiting);
            }
            shared.sleeps();
            st = shared.decode_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wait_for_opener(&mut self, control: &DecodeControl) -> Result<(), Cancelled> {
        match self.shared.opener.wait(control) {
            Waited::Answered => {
                if self.take_replies() {
                    self.luts_loaded();
                }
                Ok(())
            }
            Waited::Cancelled => Err(Cancelled),
            Waited::Closed => {
                self.pool.abandon_opens();
                Ok(())
            }
        }
    }

    /// Takes in what the opener did. Returns whether it loaded a LUT.
    fn take_replies(&mut self) -> bool {
        let mut luts = false;
        for reply in self.shared.opener.take_replies() {
            match reply {
                Reply::Resolved {
                    media,
                    revision,
                    source,
                } if revision == self.revision => match source {
                    Some(source) => {
                        self.sources.insert(media, *source);
                    }
                    None => self.sources.insert_offline(media),
                },
                Reply::Resolved { .. } => {}
                // A failed one is tried once more when its frame comes.
                Reply::Opened(reply) => {
                    self.pool.accept(*reply);
                }
                Reply::LutLoaded => luts = true,
            }
        }
        luts
    }

    /// The opener doesn't prepare `job`: its session, if it was given one, comes back unused.
    /// Unless its run is reached by then, its decoder is asked for again after the next frame.
    fn not_prepared(&mut self, job: OpenJob) {
        let handed = self.handed.iter().position(|u| u.run == job.ticket.run);
        if let Some(i) = handed {
            self.upcoming.push(self.handed.swap_remove(i));
        }
        let reply = open_run(job, &self.shared.providers, &|_| true);
        self.pool.accept(reply);
    }

    /// Has the opener prepare the decoders, sources and LUTs of clips coming up, so cuts and
    /// transitions don't stall. This thread never waits for them, nor resolves their media.
    fn prewarm(&mut self, job: &Job, resolver: &Arc<dyn SourceResolver>) {
        let shared = self.shared;
        let control = DecodeControl::new(Arc::clone(&shared.run_generation), job.run);
        let pool = &self.pool;
        self.handed.retain(|u| pool.is_opening(u.run));
        let mut upcoming = std::mem::take(&mut self.upcoming);
        upcoming.retain(|u| {
            // Reached: decoding its frame took it on.
            if u.frame <= job.index || self.pool.is_ready(u.run) || self.pool.is_opening(u.run) {
                return false;
            }
            let entry = match self.sources.known(u.media) {
                Some(Some(entry)) => entry,
                Some(None) => return false,
                None => {
                    shared.opener.resolve(Lookup {
                        media: u.media,
                        revision: self.revision,
                        resolver: Arc::clone(resolver),
                        ceiling: self.profile.preview,
                    });
                    return true;
                }
            };
            if let Some(stage) = &self.stage
                && let Some(look) = stage.program.look_of(u.clip)
                && let Some((Some(grade), _)) = stage.program.grade(look)
                && let Some(lut) = &grade.lut
                && shared.luts.try_settings(grade).is_none()
            {
                shared.opener.load_lut(lut.clone());
            }
            // No room yet (it waits for a decoder to become idle): asked again next frame.
            let Some(open) = self
                .pool
                .prepare(u.run, entry, u.media_time(entry), u.frame)
            else {
                return true;
            };
            match shared.opener.open(open.cancelled_by(control.clone())) {
                Ok(()) => self.handed.push(*u),
                // The opener is gone.
                Err(open) => self.not_prepared(*open),
            }
            false
        });
        self.upcoming = upcoming;
    }

    // -- looks and titles ------------------------------------------------------------------

    /// Makes the looks `slot` needs, as part of the newest stage (published with the slot). A
    /// LUT still to load doesn't hold up a clip that has a look already. Returns whether every
    /// clip has one.
    fn prepare_looks(&mut self, program: &Arc<Program>, slot: &Slot) -> bool {
        let Some(stage) = self.stage.as_mut() else {
            return true;
        };
        let luts = &self.shared.luts;
        // The table is shared with the present thread; most slots change nothing in it.
        if (stage.looks).is_ready(slot, program, &self.sources, luts) {
            return true;
        }
        let before = self.before.as_ref().map(|b| (&*b.program, &*b.looks));
        let mut loading: Vec<PathBuf> = Vec::new();
        let mut looks = LookTable::clone(&stage.looks);
        if looks.prepare_live(slot, program, &self.sources, before, luts, &mut loading) {
            stage.looks = Arc::new(looks);
        }
        for lut in loading {
            self.shared.opener.load_lut(lut);
        }
        stage.looks.has_looks(slot, &self.sources)
    }

    /// [`Decoder::prepare_looks`], waiting for the LUT of a clip that has no look yet rather
    /// than showing it ungraded first.
    fn wait_for_looks(
        &mut self,
        program: &Arc<Program>,
        slot: &Slot,
        control: &DecodeControl,
    ) -> Result<(), Cancelled> {
        while !self.prepare_looks(program, slot) {
            if self.shared.opener.is_closed() {
                // Nobody else loads it.
                if let Some(stage) = &mut self.stage {
                    let mut looks = LookTable::clone(&stage.looks);
                    looks.prepare(slot, program, &self.sources, &self.shared.luts);
                    stage.looks = Arc::new(looks);
                }
                break;
            }
            self.wait_for_opener(control)?;
        }
        Ok(())
    }

    /// Has the opener look again for the program's LUTs that couldn't be read, after an edit, a
    /// seek or a start: their files may be there by now. ([`Engine::look_at_luts`] looks for
    /// changed ones.)
    fn look_for_luts(&self, program: &Program) {
        for lut in program.grades().filter_map(|g| g.lut.as_ref()) {
            if self.shared.luts.has_failed(lut) {
                self.shared.opener.load_lut(lut.clone());
            }
        }
    }

    /// A LUT arrived: clips waiting for it get their look, also in frames queued or on screen.
    fn luts_loaded(&mut self) {
        let Some(program) = self.stage.as_ref().map(|s| Arc::clone(&s.program)) else {
            return;
        };
        let slots: Vec<Arc<Slot>> = {
            let st = self.shared.lock();
            let queued = st.queue.iter().map(|q| &q.slot);
            let paired = st.pair.iter().flat_map(|p| p.slots());
            queued.chain(&st.on_air).chain(paired).cloned().collect()
        };
        let looks = self.stage.as_ref().map(|s| Arc::clone(&s.looks));
        for slot in &slots {
            self.prepare_looks(&program, slot);
        }
        let now = self.stage.as_ref().map(|s| &s.looks);
        if !looks.iter().zip(now).all(|(a, b)| Arc::ptr_eq(a, b)) {
            let mut st = self.shared.lock();
            if st.timeline_gen == self.timeline_gen {
                st.stage.clone_from(&self.stage);
                st.redraw = true;
                self.shared.present_cv.notify_all();
            }
        }
    }

    /// Asks for the titles coming up at the size they will be drawn at, and lets the sink
    /// upload what the frame needs. Returns the device that turned out to be lost, if any.
    fn prepare_sink(
        &mut self,
        job: &Job,
        program: &Program,
        slot: &Slot,
        horizon: &Horizon,
    ) -> Option<(u64, String)> {
        let target = self.target?;
        let size = (target.width, target.height);
        let late = self.ahead.ready != job.titles_ready && !self.ahead.bindings.is_complete();
        if job.playing
            && !program.titles().is_empty()
            && (!self.title_needs.is_empty()
                || late
                || self.ahead.bindings.program() != program.id()
                || self.ahead.bindings.size() != size)
        {
            self.title_needs.clear();
            let ids: Vec<TitleId> = horizon.titles().collect();
            self.ahead = Ahead {
                bindings: self.titles.bind_titles(
                    TitleHolder::Ahead,
                    program,
                    &ids,
                    size.0,
                    size.1,
                ),
                ready: job.titles_ready,
            };
        }
        let looks = &self.stage.as_ref()?.looks;
        let plan = bind(slot, looks, &self.ahead.bindings, target);
        match self.sink.prepare_plan(&plan) {
            Err(SinkError::DeviceLost(reason)) => Some((target.device, reason)),
            // Drawing it decides, and reports.
            Ok(()) | Err(SinkError::TargetChanged | SinkError::Failed(_)) => None,
        }
    }

    // -- slots -----------------------------------------------------------------------------

    /// A slot nobody holds, empty, or a new one.
    fn take_slot(&mut self, program: &Program) -> Arc<Slot> {
        self.release_slots();
        let free = self.slots.iter().position(|s| Arc::strong_count(s) == 1);
        match free {
            Some(i) => self.slots.swap_remove(i),
            None => Arc::new(program.slot()),
        }
    }

    /// Empties slots nobody holds any more, so their pictures' surfaces can be used again.
    fn release_slots(&mut self) {
        for slot in self.slots.iter_mut().filter(|s| is_garbage(s)) {
            if let Some(slot) = Arc::get_mut(slot) {
                slot.release();
                self.unswept = true;
            }
        }
    }

    fn sweep(&mut self) {
        self.release_slots();
        self.pool.sweep();
        self.unswept = false;
    }
}

/// Whether nobody but the decode thread holds `slot`, and it still holds pictures.
fn is_garbage(slot: &Arc<Slot>) -> bool {
    Arc::strong_count(slot) == 1 && !slot.pictures.is_empty()
}

/// What decoded pictures kept to show again may take: half of the profile's budget for decoded
/// frames. The rest is for thumbnails.
fn history_budget(profile: &PowerProfile) -> u64 {
    profile.frame_cache_bytes / 2
}

fn preferences(gpu: Option<Arc<dyn GpuDevice>>, profile: &PowerProfile) -> DecodePreferences {
    DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: profile.decoder_threads,
        keep_on_gpu: true,
        device: gpu,
        // `frames_held` is the pool's to set, for each session.
        ..DecodePreferences::default()
    }
}

/// The file name of the topmost clip that is a file, and whether it is a proxy.
fn describe(names: &mut Names, sources: &Sources, slot: &Slot) -> (Arc<str>, bool) {
    let sides = slot.layers.iter().flat_map(|l| l.sides());
    let source = sides
        .filter_map(|side| match side.input {
            Input::File { picture, .. } => slot.requests.get(usize::from(picture.0)),
            _ => None,
        })
        .next()
        .and_then(|r| r.source)
        .and_then(|id| sources.get(id));
    match source {
        Some(e) => {
            let name = e.resolved.path.file_name().unwrap_or_default();
            (names.get(&name.to_string_lossy()), e.resolved.is_proxy)
        }
        None => (names.get(""), false),
    }
}

/// Fills in request `r` with what decoding `q` did, on top of what decoding pictures near it
/// did before.
fn record(report: &SlotReport, q: &Queued, r: &mut Interaction) {
    let ms = |t: Time| t.as_secs_f64() * 1000.0;
    r.source = Arc::clone(&q.source);
    r.target_ms = report.target.map(ms).or(r.target_ms);
    if q.near {
        r.near_pts_ms = report.near.map(ms);
    } else {
        r.pts_ms = report.pts.map(ms);
        r.next_pts_ms = report.next_pts.map(ms);
        r.exact = report.exact;
    }
    r.frames += report.stats.frames;
    r.hidden += report.stats.frames.saturating_sub(report.stats.returned);
    r.packets += report.stats.packets;
    r.seeks += report.stats.seeks;
    r.decoder = report.decoder;
    r.decode_ms += q.decode_ms;
    r.resolve_ms += q.resolve_ms;
    r.error.clone_from(&q.slot.error);
}
