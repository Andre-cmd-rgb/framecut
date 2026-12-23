//! The engine: its state, and the control calls that change it.
//!
//! Control calls take the state lock, change a few fields, wake the threads and return. The
//! decode thread ([`decode`]) fills the queue with frame plans, helped by the opener thread
//! ([`opener`]); the present thread ([`present`]) shows them when they are due. [`stage`] is how
//! looks and live grades reach a frame right before it is drawn.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use fc_core::{ClipId, Rounding, Time};
use fc_media::{DecodeControl, ProviderRegistry};
use fc_power::{PowerProfile, ProfileKind};
use fc_render::OutputEncoding;
use fc_timeline::Sequence;
use fc_titles::TitleCache;

use crate::clock::{Clock, ClockLink, EngineClock, Timer};
use crate::grade::{GradeParams, LutCache};
use crate::health::{PlaybackHealth, PreviewQuality, RiskMonitor};
use crate::late_sound::LateSound;
use crate::plan::{Slot, TitlePrep, wanted_frames};
use crate::resolve::SourceResolver;
use crate::sink::VideoSink;
use crate::sound::SoundOutput;
use crate::trace::{
    Fate, Interaction, InteractionLog, Recorder, SeekIntent, TraceEvent, TraceSummary,
};
use drag::Drag;
use opener::Opener;
use pair::Pair;
use stage::{Grades, Stage};

mod decode;
mod drag;
mod opener;
mod pair;
mod present;
mod stage;

#[derive(Debug, Clone, Copy)]
pub struct EngineConfig {
    /// Decoded video kept ahead of the playhead while playing. Covers decoder stalls such as
    /// a driver creating the next clip's decoder. At least three frames.
    pub ahead: Duration,
    /// How far ahead to open the next clip's decoder.
    pub prewarm: Duration,
    /// Play sound and time video by the audio device when the timeline has sound.
    pub audio: bool,
    /// How frames are encoded for the sink. The default suits the on-screen viewer on an SDR
    /// desktop monitor; a sink that delivers the Rec.709 signal itself asks for
    /// [`OutputEncoding::Rec709`].
    pub output: OutputEncoding,
    /// Ask the sink for [`PreviewQuality::Reduced`] while frames stay at risk (the trouble repeats).
    pub step_down: bool,
    /// Keep a record of every frame shown for [`Engine::trace_events`], up to 12 MB of them.
    /// Without it the trace counts only underflows and times at risk.
    pub trace: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            ahead: Duration::from_millis(300),
            prewarm: Duration::from_millis(1500),
            audio: true,
            output: OutputEncoding::Rec709OnSrgbDisplay,
            step_down: true,
            trace: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    /// No timeline.
    Empty,
    Paused,
    Playing,
}

/// A frame decoded and waiting to be shown.
struct Queued {
    run: u64,
    index: i64,
    /// Its plan: what it draws, with the decoded pictures.
    slot: Arc<Slot>,
    decode_ms: f64,
    /// Of `decode_ms`, the time spent resolving the clips' media to files.
    resolve_ms: f64,
    /// The topmost file's name, and whether it is a proxy.
    source: Arc<str>,
    proxy: bool,
    decode_path: Arc<str>,
    /// Frames the decoder skipped right before this one, behind the clock after a stall.
    skipped_before: u32,
    /// The interaction request (seek) this frame answers, if any.
    request: Option<u64>,
    /// A still for an earlier move of a drag, shown on the way while the latest is decoded.
    preview: bool,
    /// Its pictures are only near the ones wanted: shown on the way too, as long as the
    /// playhead is in the same shots.
    near: bool,
    /// Drawn even when the same picture is on screen (see [`Engine::seek`]).
    refresh: bool,
}

type PositionListener = Arc<dyn Fn(Time, PlaybackState) + Send + Sync>;

/// A position for the listener, made under the state's lock and delivered without it by
/// [`Shared::report`].
struct Report {
    listener: PositionListener,
    /// Counts up from 1: a later report has a higher number.
    nth: u64,
    time: Time,
    state: PlaybackState,
}

type HealthListener = Arc<dyn Fn(PlaybackHealth) + Send + Sync>;
type DeviceListener = Arc<dyn Fn(Option<&str>) + Send + Sync>;

/// The at-risk state and the quality the sink renders at.
#[derive(Debug, Default)]
struct Health {
    monitor: RiskMonitor,
    quality: PreviewQuality,
    /// The sink can't reduce quality; it isn't asked again.
    fixed_quality: bool,
    /// What listeners were told last.
    reported: PlaybackHealth,
}

impl Health {
    fn now(&self) -> PlaybackHealth {
        PlaybackHealth {
            at_risk: self.monitor.at_risk(),
            quality: self.quality,
            dropping: self.monitor.dropping(),
        }
    }

    /// The state to report, when it changed since the last report.
    fn changed(&mut self) -> Option<PlaybackHealth> {
        let now = self.now();
        (now != self.reported).then(|| {
            self.reported = now;
            now
        })
    }

    fn wanted(&self, step_down: bool) -> PreviewQuality {
        if step_down && self.monitor.step_down() && !self.fixed_quality {
            PreviewQuality::Reduced
        } else {
            PreviewQuality::Full
        }
    }
}

struct State {
    seq: Option<Arc<Sequence>>,
    resolver: Option<Arc<dyn SourceResolver>>,
    profile: PowerProfile,
    /// The profile's name for traces.
    profile_name: Arc<str>,
    playing: bool,
    /// Frame on screen (or wanted on screen when paused).
    playhead: i64,
    /// Bumped by every play, pause, seek, and by an edit that restarts decoding: frames of one
    /// run follow each other on screen, and frames of an older one are stale. An edit that
    /// keeps the queued frames keeps the run.
    run: u64,
    next_decode: i64,
    end: i64,
    /// Queue length for the frame rate and the decoders in use.
    frames_ahead: usize,
    queue: VecDeque<Queued>,
    /// Paused, and the frame at the playhead still has to be decoded and shown.
    still_pending: bool,
    /// The still asked for is drawn even if the same picture is on screen.
    refresh: bool,
    /// Video can be seen. While hidden nothing is decoded or drawn; the clock and sound go on.
    visible: bool,
    /// Bumped by every new timeline (and by clearing it): the decode thread takes it over.
    timeline_gen: u64,
    /// The timeline was cleared: the present thread blanks the sink once.
    blank: bool,
    shutdown: bool,
    sink: Arc<dyn VideoSink>,
    /// The graphics device `sink` draws on ([`crate::plan::Target::device`]).
    device: u64,
    /// Bumped when the sink or its device is another one, or stops working: frames and
    /// decoders made for the old one are of no use.
    device_gen: u64,
    /// Why the device can't draw or decode any more, until there is another one. Nothing is
    /// decoded or drawn meanwhile, as while hidden.
    lost: Option<Arc<str>>,
    /// What the device listener was told last.
    lost_reported: Option<Arc<str>>,
    /// Have the sink draw once although the device is lost: some only notice the loss, or look
    /// for another device again, when they draw.
    ask_sink: bool,
    device_listener: Option<DeviceListener>,
    /// A thread is calling the device listener: it goes on with what changes meanwhile.
    reporting_device: bool,
    /// Bumped when the sink wants its picture drawn again: another size, shown again.
    target_gen: u64,
    /// The program the queue's frames belong to and their looks, from the decode thread.
    stage: Option<Stage>,
    /// The frame that belongs on screen: shown, being drawn, or waiting for a title.
    on_air: Option<Arc<Slot>>,
    /// Something `on_air` is drawn with changed (a grade, a LUT, a title, the target): while
    /// paused the present thread draws it again, once however much changed.
    redraw: bool,
    grades: Arc<Grades>,
    /// Bumped when a title was rasterized, and when a LUT was loaded.
    titles_ready: u64,
    luts_loaded: u64,
    /// The opener answered something.
    replies: bool,
    trace: Recorder,
    /// Seeks and scrubs, apart from playback.
    interactions: InteractionLog,
    /// The latest request, until the decode thread starts on it.
    request: Option<u64>,
    /// Settles that asked for the still already wanted: they complete with it.
    settles: Vec<u64>,
    /// The request whose still is on screen, while paused.
    on_screen: Option<u64>,
    /// The present thread took the still wanted off the queue and is drawing it.
    drawing: bool,
    /// The still the decode thread is decoding while paused, if any.
    inflight: Option<Inflight>,
    /// The drag going on, from its first move until anything else moves the playhead.
    drag: Option<Drag>,
    /// The run whose exact still isn't decoded before the drag stops: pictures near it were
    /// shown, or the next move tells what to show.
    waits: Option<u64>,
    /// Two frames shown side by side instead of the one at the playhead, only while paused
    /// (see [`pair`]).
    pair: Option<Pair>,
    listener: Option<PositionListener>,
    /// Position reports made so far (see [`Report`]).
    reports: u64,
    health: Health,
    health_listener: Option<HealthListener>,
}

impl State {
    /// A new run: frames no longer follow the ones before, frames decoded for an older one are
    /// stale, and decoders the opener prepares for the old run's cuts are obsolete. Decoding
    /// in flight goes on, for the one caller that wants that ([`Engine::scrub`]); every other
    /// one wants [`State::stop_run`].
    fn new_run(&mut self, shared: &Shared) {
        self.run += 1;
        self.settles.clear();
        shared.run_generation.store(self.run, Ordering::Release);
    }

    /// A new run with nothing queued; decoding work in flight stops.
    fn stop_run(&mut self, shared: &Shared) {
        self.new_run(shared);
        shared.cancel();
        self.queue.clear();
        self.drag = None;
        self.pair = None;
    }

    /// Where the playhead is, for [`Shared::report`] once the lock is let go; `None` when
    /// nobody listens.
    fn report(&mut self, time: Time, state: PlaybackState) -> Option<Report> {
        let listener = self.listener.clone()?;
        self.reports += 1;
        Some(Report {
            listener,
            nth: self.reports,
            time,
            state,
        })
    }

    /// Whether video is decoded and drawn: it can be seen, on a device that works.
    fn video_on(&self) -> bool {
        self.visible && self.lost.is_none()
    }

    /// Someone wants video: without a device, the sink is asked for one.
    fn want_device(&mut self, shared: &Shared) {
        if self.lost.is_some() {
            self.ask_sink = true;
            shared.present_cv.notify_all();
        }
    }

    /// The timeline's last frame; 0 when it is empty.
    fn last(&self) -> i64 {
        (self.end - 1).max(0)
    }

    /// Whether frame `index`, as the timeline is now, is on screen or being drawn, exactly.
    fn is_on_air(&self, index: i64) -> bool {
        self.stage
            .as_ref()
            .zip(self.on_air.as_ref())
            .is_some_and(|(stage, slot)| {
                stage.timeline == self.timeline_gen
                    && slot.program == stage.program.id()
                    && slot.index == index
                    && slot.is_exact()
            })
    }

    /// What the device listener has to be told, if that changed.
    fn device_change(&mut self) -> Option<(DeviceListener, Option<Arc<str>>)> {
        if self.lost == self.lost_reported {
            return None;
        }
        self.lost_reported.clone_from(&self.lost);
        Some((self.device_listener.clone()?, self.lost.clone()))
    }
}

/// Starts over at frame `index`: a new run with nothing queued; paused, the frame is decoded
/// and drawn as a still.
fn restart_from(shared: &Shared, st: &mut State, index: i64) {
    st.stop_run(shared);
    st.playhead = index;
    st.next_decode = index;
    st.still_pending = !st.playing;
}

/// Starts over at the frame the clock is at.
fn restart_at_clock(shared: &Shared, st: &mut State) {
    if let Some(rate) = st.seq.as_ref().map(|s| s.frame_rate()) {
        let from = rate.frame_at(shared.clock.now(), Rounding::Down);
        let last = st.last();
        restart_from(shared, st, from.clamp(0, last));
    }
}

/// A still being decoded while paused.
#[derive(Debug, Clone, Copy)]
struct Inflight {
    /// A newer move of a drag replaced it: it is finished and shown on the way.
    preview: bool,
    /// Pictures near the ones wanted are being decoded.
    near: bool,
    /// It takes long, and a drag faster than this (timeline seconds per second) is better off
    /// with pictures near the playhead.
    keeps_up_to: Option<f64>,
}

struct Shared {
    state: Mutex<State>,
    decode_cv: Condvar,
    present_cv: Condvar,
    clock: Arc<EngineClock>,
    /// What `clock`, the health and the traced durations go by.
    timer: Timer,
    providers: ProviderRegistry,
    luts: LutCache,
    config: EngineConfig,
    /// Advanced (by [`Shared::cancel`]) whenever decoding work in flight becomes useless: a
    /// seek, pause, play, restart, edit, clear or shutdown. Work checks it through a
    /// [`DecodeControl`] made when it started. Unlike `State::run` it doesn't move for a
    /// drag's move, whose still in flight is finished as a preview, and it does for an edit
    /// that keeps the run.
    cancel_generation: Arc<AtomicU64>,
    /// `State::run`, for the opener: its requests are obsolete once the run they were made in
    /// ends (an edit that keeps playing keeps the run, and the decoder prepared for a cut).
    run_generation: Arc<AtomicU64>,
    /// Work ahead for the opener thread, shared with the decode thread.
    opener: Opener,
    /// Held while asking the sink which device it has and taking the answer in, so that an
    /// older answer never replaces a newer one.
    device_check: Mutex<()>,
    /// The last position report delivered. Held while the listener is called: the present
    /// thread and whoever pauses both report, and the listener goes by the last one.
    reported: Mutex<u64>,
    /// Runs on the decode thread between decoding a frame and publishing it.
    #[cfg(test)]
    publish_hook: Mutex<Option<Box<dyn Fn() + Send>>>,
    #[cfg(test)]
    sleeps: AtomicU64,
}

impl Shared {
    /// The decode or present thread goes to sleep. Counted by tests: with nothing to do, neither
    /// wakes up.
    fn sleeps(&self) {
        #[cfg(test)]
        self.sleeps.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn before_publish(&self) {
        if let Some(hook) = &*self.publish_hook.lock().unwrap() {
            hook();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Calls the position listener, without the state's lock held, unless it was told
    /// something newer meanwhile.
    fn report(&self, report: Option<Report>) {
        let Some(report) = report else { return };
        let mut last = self.reported.lock().unwrap_or_else(|e| e.into_inner());
        if report.nth > *last {
            *last = report.nth;
            (report.listener)(report.time, report.state);
        }
    }

    /// Stops decoding work in flight (see `cancel_generation`) and wakes the decode thread if
    /// it waits for the opener.
    fn cancel(&self) {
        self.cancel_generation.fetch_add(1, Ordering::AcqRel);
        self.opener.wake();
    }

    /// A control for work starting now.
    fn control(&self) -> DecodeControl {
        DecodeControl::current(&self.cancel_generation)
    }

    fn wake_all(&self) {
        self.decode_cv.notify_all();
        self.present_cv.notify_all();
    }

    /// The sink wants its picture drawn again, perhaps on another device than before.
    fn target_changed(&self) {
        {
            let _order = self.device_check.lock().unwrap_or_else(|e| e.into_inner());
            let sink = Arc::clone(&self.lock().sink);
            let device = sink.target(self.config.output).device;
            let mut st = self.lock();
            if !Arc::ptr_eq(&st.sink, &sink) {
                return;
            }
            st.target_gen += 1;
            st.redraw = true;
            if st.device != device {
                self.use_device(&mut st, device);
            }
        }
        self.wake_all();
        self.report_device();
    }

    /// Tells the device listener what changed, without engine locks held. One thread at a
    /// time, until nothing is left to tell, so what it hears last is how things are.
    fn report_device(&self) {
        let mut st = self.lock();
        if st.reporting_device {
            return;
        }
        while let Some((listener, lost)) = st.device_change() {
            st.reporting_device = true;
            drop(st);
            listener(lost.as_deref());
            st = self.lock();
            st.reporting_device = false;
        }
    }

    /// Starts over on another device: nothing decoded for the old one can be drawn.
    fn use_device(&self, st: &mut State, device: u64) {
        st.device = device;
        st.lost = None;
        st.ask_sink = false;
        st.device_gen += 1;
        st.on_air = None;
        if st.seq.is_none() {
            return;
        }
        if st.playing {
            restart_at_clock(self, st);
        } else {
            let at = st.playhead;
            restart_from(self, st, at);
        }
    }

    /// Decoding, preparing or drawing a frame on `device` of `sink` found it lost: lets go of
    /// every frame and decoder made on it and stops video until there is another one. The
    /// clock and sound go on.
    fn device_failed(&self, sink: &Arc<dyn VideoSink>, device: u64, reason: &str) {
        {
            let mut st = self.lock();
            if !Arc::ptr_eq(&st.sink, sink) || st.device != device || st.lost.is_some() {
                return;
            }
            st.lost = Some(Arc::from(reason));
            st.device_gen += 1;
            st.on_air = None;
            st.stop_run(self);
            if !st.playing && st.seq.is_some() {
                let at = st.playhead;
                restart_from(self, &mut st, at);
            }
        }
        // The sink may have replaced it already, and said so before this.
        self.target_changed();
    }
}

/// Plays a timeline into a [`VideoSink`]. Dropping it stops every thread.
///
/// Control calls never wait for the decoder, the viewer or the audio device. The health and
/// device listeners are called without engine locks held, so they may call back into the
/// engine, but they must not drop the last handle to it. The position listener must do neither
/// ([`Engine::on_position`]).
pub struct Engine {
    /// Dropped (and its worker joined) before `shared`, which the worker calls back into.
    _titles: Arc<TitlePrep>,
    shared: Arc<Shared>,
    /// Present, decode (which ends after its opener's) and audio.
    threads: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("state", &self.state())
            .finish()
    }
}

fn frame_interval_ms(seq: &Sequence) -> f64 {
    seq.frame_rate().frame_duration().as_secs_f64() * 1000.0
}

fn profile_name(kind: ProfileKind) -> Arc<str> {
    Arc::from(format!("{kind:?}"))
}

impl Engine {
    pub fn new(
        sink: Arc<dyn VideoSink>,
        providers: ProviderRegistry,
        profile: PowerProfile,
        config: EngineConfig,
    ) -> Engine {
        let timer = Timer::default();
        let link = Arc::new(ClockLink::by(timer.clone()));
        let (feed, audio_thread) = if config.audio {
            let (f, h) = crate::audio::spawn(providers.clone(), link.clone());
            (Some(f), Some(h))
        } else {
            (None, None)
        };
        let clock = EngineClock::new(feed, link);
        Engine::by(timer, clock, audio_thread, sink, providers, profile, config)
    }

    /// An engine that goes by `timer` and by `clock`, whose sound `audio_thread` plays.
    fn by(
        timer: Timer,
        clock: EngineClock,
        audio_thread: Option<JoinHandle<()>>,
        sink: Arc<dyn VideoSink>,
        providers: ProviderRegistry,
        profile: PowerProfile,
        config: EngineConfig,
    ) -> Engine {
        let clock = Arc::new(clock);
        let device = sink.target(config.output).device;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                seq: None,
                resolver: None,
                profile,
                profile_name: profile_name(profile.kind),
                playing: false,
                playhead: 0,
                run: 0,
                next_decode: 0,
                end: 0,
                frames_ahead: 3,
                queue: VecDeque::new(),
                still_pending: false,
                refresh: false,
                visible: true,
                timeline_gen: 0,
                blank: false,
                shutdown: false,
                sink: Arc::clone(&sink),
                device,
                device_gen: 0,
                lost: None,
                lost_reported: None,
                ask_sink: false,
                device_listener: None,
                reporting_device: false,
                target_gen: 0,
                stage: None,
                on_air: None,
                redraw: false,
                grades: Arc::default(),
                titles_ready: 0,
                luts_loaded: 0,
                replies: false,
                trace: Recorder::new(1000.0 / 24.0, config.trace),
                interactions: InteractionLog::default(),
                request: None,
                settles: Vec::new(),
                on_screen: None,
                drawing: false,
                inflight: None,
                drag: None,
                waits: None,
                pair: None,
                listener: None,
                reports: 0,
                health: Health::default(),
                health_listener: None,
            }),
            decode_cv: Condvar::new(),
            present_cv: Condvar::new(),
            clock,
            timer,
            providers,
            luts: LutCache::default(),
            config,
            cancel_generation: Arc::new(AtomicU64::new(0)),
            run_generation: Arc::new(AtomicU64::new(0)),
            opener: Opener::default(),
            device_check: Mutex::new(()),
            reported: Mutex::new(0),
            #[cfg(test)]
            publish_hook: Mutex::new(None),
            #[cfg(test)]
            sleeps: AtomicU64::new(0),
        });
        listen(&shared, &*sink);
        let ready = Arc::downgrade(&shared);
        let titles = Arc::new(TitlePrep::new(
            Arc::new(TitleCache::default()),
            TitleCache::DEFAULT_BUDGET,
            move || {
                if let Some(shared) = ready.upgrade() {
                    let mut st = shared.lock();
                    st.titles_ready += 1;
                    st.redraw = true;
                    shared.present_cv.notify_all();
                }
            },
        ));
        let (d, dt) = (Arc::clone(&shared), Arc::clone(&titles));
        let (p, pt) = (Arc::clone(&shared), Arc::clone(&titles));
        let decode_thread = std::thread::Builder::new()
            .name("framecut-decode".into())
            .spawn(move || decode::decode_loop(&d, &dt))
            .expect("spawn");
        let present_thread = std::thread::Builder::new()
            .name("framecut-present".into())
            .spawn(move || present::present_loop(&p, &pt))
            .expect("spawn");
        Engine {
            _titles: titles,
            shared,
            threads: [present_thread, decode_thread]
                .into_iter()
                .chain(audio_thread)
                .collect(),
        }
    }

    /// Shows the frames in `sink` from now on, for example a new viewer after the old one's
    /// device was lost and it can't replace it. Everything decoded for the old one is let go
    /// of; playback goes on at the clock, and a paused frame is decoded and drawn again.
    pub fn set_sink(&self, sink: Arc<dyn VideoSink>) {
        let old = {
            let _order = self
                .shared
                .device_check
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let device = sink.target(self.shared.config.output).device;
            let mut st = self.shared.lock();
            if Arc::ptr_eq(&st.sink, &sink) {
                return;
            }
            // It starts at full quality, and may be able to reduce it.
            st.health.quality = PreviewQuality::Full;
            st.health.fixed_quality = false;
            st.target_gen += 1;
            self.shared.use_device(&mut st, device);
            std::mem::replace(&mut st.sink, Arc::clone(&sink))
        };
        old.on_target_change(Arc::new(|| {}));
        listen(&self.shared, &*sink);
    }

    /// Sets or replaces the timeline (after every edit). Paused, the frame under the playhead
    /// is redrawn if it looks different; the playhead stays at its time when the frame rate
    /// changed. Playing, playback continues: frames already decoded whose pictures the new
    /// timeline still shows stay queued, with its grades, titles and opacities, so an edit away
    /// from the playhead doesn't interrupt the picture, and sound the edit doesn't change keeps
    /// playing as it was. Decoders for files the new timeline no longer uses are closed.
    pub fn set_timeline(&self, seq: Arc<Sequence>, resolver: Arc<dyn SourceResolver>) {
        let shared = &*self.shared;
        let mut st = shared.lock();
        let rate = seq.frame_rate();
        st.end = seq.frames();
        let old_rate = st.seq.as_ref().map(|s| s.frame_rate());
        let same_rate = old_rate == Some(rate);
        if !same_rate {
            if let Some(old) = old_rate {
                // Counted in frames of the old rate: it stays at its time.
                st.playhead = rate.frame_at(old.time_of_frame(st.playhead), Rounding::Down);
            }
            st.frames_ahead = usize::from(wanted_frames(shared.config.ahead, rate));
            st.trace = Recorder::new(frame_interval_ms(&seq), shared.config.trace);
        }
        shared.clock.set_timeline(&seq, &resolver);
        st.seq = Some(seq);
        st.resolver = Some(resolver);
        st.timeline_gen += 1;
        st.blank = false;
        if !st.playing {
            let last = st.last();
            let at = st.playhead.clamp(0, last);
            match &mut st.pair {
                // Two frames side by side stay: the timeline as an edge is dragged. The side
                // being decoded is shown on the way.
                Some(pair) if same_rate => {
                    pair.retimed(last);
                    st.playhead = at;
                    st.next_decode = at;
                }
                _ => {
                    // A trim sets the timeline with every move of its drag, which goes on. At
                    // the timeline's end that moves the playhead already.
                    let now = shared.timer.now();
                    let mut drag = st.drag.take().filter(|d| same_rate && d.goes_on(now));
                    if let Some(drag) = drag.as_mut().filter(|_| at != st.playhead) {
                        drag.moved(now, at);
                    }
                    restart_from(shared, &mut st, at);
                    st.drag = drag;
                }
            }
        } else if !same_rate {
            restart_at_clock(shared, &mut st);
        } else {
            // The queued frames show on until the decode thread has planned them again for
            // the new timeline, and keeps those it can. The one it is decoding is stale.
            let end = st.end;
            st.queue.retain(|q| q.index < end);
            shared.cancel();
        }
        drop(st);
        shared.wake_all();
    }

    /// Plays from the frame on screen. At the end of the timeline, plays from the start.
    pub fn play(&self) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        if st.playing {
            return;
        }
        let shared = &*self.shared;
        st.want_device(shared);
        st.leave_pair(shared);
        if st.playhead >= st.end - 1 {
            restart_from(shared, &mut st, 0);
        }
        // The frame at the playhead is on screen unless a seek or edit is still decoding it.
        let on_screen = !st.still_pending;
        st.playing = true;
        st.still_pending = false;
        st.drag = None;
        if st
            .queue
            .front()
            .is_none_or(|q| q.index != st.playhead || q.preview)
        {
            let from = st.playhead;
            restart_from(shared, &mut st, from);
            st.still_pending = false;
            if on_screen {
                // It keeps showing for its frame; resume with the frame after it.
                st.next_decode = from + 1;
            }
        }
        st.refresh = false;
        self.shared
            .clock
            .start(seq.frame_rate().time_of_frame(st.playhead));
        drop(st);
        self.shared.wake_all();
    }

    pub fn pause(&self) {
        let mut st = self.shared.lock();
        if !st.playing {
            return;
        }
        st.playing = false;
        let stopped = self.shared.clock.stop();
        // Keep what's on screen; stop decoding ahead and release queued surfaces.
        if st.video_on() {
            if st.is_on_air(st.playhead) {
                st.stop_run(&self.shared);
                st.next_decode = st.playhead + 1;
            } else {
                // A seek whose frame didn't come yet, or an edit not taken over yet.
                let at = st.playhead.clamp(0, st.last());
                restart_from(&self.shared, &mut st, at);
            }
        } else {
            // Nothing was drawn while hidden: the frame at the clock is drawn once video can
            // be seen again.
            let rate = st.seq.as_ref().map(|s| s.frame_rate());
            let at = rate.map_or(0, |r| r.frame_at(stopped, Rounding::Down));
            let at = at.clamp(0, st.last());
            restart_from(&self.shared, &mut st, at);
        }
        let time = Self::time_of(&st, st.playhead);
        let report = st.report(time, PlaybackState::Paused);
        drop(st);
        self.shared.wake_all();
        self.shared.report(report);
    }

    pub fn toggle(&self) {
        if self.state() == PlaybackState::Playing {
            self.pause()
        } else {
            self.play()
        }
    }

    /// Moves to the frame at `time` (snapped down to the frame grid), exactly: work for earlier
    /// requests stops, and the frame is drawn again even when it is on screen (a refresh). The
    /// same as [`Engine::scrub`] with [`SeekIntent::Exact`].
    pub fn seek(&self, time: Time) {
        self.scrub(time, SeekIntent::Exact);
    }

    /// Moves to the frame at `time` (snapped down to the frame grid) for a drag of the
    /// playhead (see [`SeekIntent`]). Send [`SeekIntent::Dragging`] for every move while the
    /// pointer is down and [`SeekIntent::Settle`] once on release, even when the pointer
    /// didn't move since; pause once when the drag starts. Clicks, steps and jumps use
    /// [`Engine::seek`].
    ///
    /// While dragging, a still already being decoded for an earlier move is finished and
    /// shown on the way (a preview: no position report, since the playhead is elsewhere), so
    /// pictures keep coming when the pointer moves faster than the decoder; the latest move
    /// is decoded next. When the playhead outruns the decoder over files that take long to
    /// decode a picture of, the keyframe nearest to it in the same shot is shown instead, as a
    /// preview too, and the exact frame once the drag is slower or rests for a moment.
    /// Settling stops all preview work at once. Asking to drag or settle on the frame wanted
    /// or on screen does nothing more. While playing, every intent is a seek.
    pub fn scrub(&self, time: Time, intent: SeekIntent) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        let shared = &*self.shared;
        st.want_device(shared);
        st.leave_pair(shared);
        let index = seq
            .frame_rate()
            .frame_at(time, Rounding::Down)
            .clamp(0, st.last());
        let playing = st.playing;
        if playing || intent == SeekIntent::Exact {
            restart_from(shared, &mut st, index);
            st.refresh = !playing;
            if playing {
                shared.clock.set(seq.frame_rate().time_of_frame(index));
            }
            st.request = Some(st.interactions.begin(index, playing, intent));
            drop(st);
            shared.wake_all();
            return;
        }
        let preview_in_flight = st.inflight.is_some_and(|f| f.preview || f.near);
        if st.playhead == index {
            // Wanted already: on screen, or being decoded, queued or drawn in this run
            // (then it completes with that draw).
            let id = st.interactions.begin(index, false, intent);
            if st.still_pending || st.drawing {
                st.settles.push(id);
                if intent == SeekIntent::Settle {
                    // The drag is over: earlier moves' stills are useless now, the one being
                    // decoded and the ones waiting to be shown.
                    if preview_in_flight {
                        shared.cancel();
                    }
                    st.queue.retain(|q| !q.preview);
                    st.drag = None;
                } else if st.still_pending && st.drag.is_none() {
                    // The first move of such a trim.
                    let mut drag = Drag::default();
                    drag.moved(shared.timer.now(), index);
                    st.drag = Some(drag);
                }
            } else {
                let exact = st
                    .on_screen
                    .and_then(|s| st.interactions.get(s))
                    .filter(|s| s.index == index)
                    .and_then(|s| s.exact);
                if let Some(r) = st.interactions.get_mut(id) {
                    r.shown_ms = Some(r.submit_ms);
                    r.fate = Fate::Shown;
                    r.exact = exact;
                }
            }
            drop(st);
            shared.wake_all();
            return;
        }
        match intent {
            SeekIntent::Dragging => {
                // Nothing is cancelled: the still in flight is finished and shown on the way,
                // and so are queued stills of earlier moves.
                if let Some(f) = st.inflight.as_mut() {
                    f.preview = true;
                }
                for q in &mut st.queue {
                    q.preview = true;
                }
                let mut drag = st.drag.take().unwrap_or_default();
                drag.moved(shared.timer.now(), index);
                let slow = st.inflight.and_then(|f| f.keeps_up_to);
                if slow.is_some_and(|limit| drag.outruns(limit, seq.frame_rate())) {
                    // It would come much too late.
                    shared.cancel();
                }
                st.drag = Some(drag);
                st.new_run(shared);
                st.playhead = index;
                st.next_decode = index;
                st.still_pending = true;
            }
            _ => restart_from(shared, &mut st, index),
        }
        st.refresh = false;
        st.request = Some(st.interactions.begin(index, false, intent));
        drop(st);
        shared.wake_all();
    }

    /// Steps `frames` frames from the playhead, pausing first.
    pub fn step(&self, frames: i64) {
        self.pause();
        let target = {
            let st = self.shared.lock();
            Self::time_of(&st, st.playhead + frames)
        };
        self.seek(target);
    }

    pub fn state(&self) -> PlaybackState {
        let st = self.shared.lock();
        if st.seq.is_none() {
            PlaybackState::Empty
        } else if st.playing {
            PlaybackState::Playing
        } else {
            PlaybackState::Paused
        }
    }

    /// The timeline time on screen. While video is hidden during playback, the time of the
    /// frame that would be on screen.
    pub fn position(&self) -> Time {
        let st = self.shared.lock();
        if st.playing
            && !st.video_on()
            && let Some(seq) = &st.seq
        {
            let rate = seq.frame_rate();
            let index = rate
                .frame_at(self.shared.clock.now(), Rounding::Down)
                .clamp(0, st.last());
            return rate.time_of_frame(index);
        }
        Self::time_of(&st, st.playhead)
    }

    fn time_of(st: &State, index: i64) -> Time {
        st.seq
            .as_ref()
            .map_or(Time::ZERO, |s| s.frame_rate().time_of_frame(index.max(0)))
    }

    /// Applies at the next decoder session and the next frame decoded.
    pub fn set_profile(&self, profile: PowerProfile) {
        let mut st = self.shared.lock();
        if st.profile.kind != profile.kind {
            st.profile_name = profile_name(profile.kind);
        }
        st.profile = profile;
        drop(st);
        self.shared.decode_cv.notify_all();
    }

    /// Shows the clips in `grades` graded like that instead of as the timeline says: while a
    /// grade is dragged, for every move. It reaches the next frame shown (paused, the frame on
    /// screen is drawn again) and touches nothing decoded, however fast the moves come; only
    /// the latest counts. Each call replaces the grades of the one before. A clip whose new LUT
    /// isn't loaded yet stays as it was shown until it is.
    ///
    /// Then [`Engine::end_grade_preview`], after [`Engine::set_timeline`] if the grade was
    /// saved.
    pub fn preview_grades(&self, grades: &[(ClipId, GradeParams)]) {
        self.change_grades(|st| {
            let timeline = st.stage.as_ref().map(|s| s.timeline);
            st.grades.preview(grades, timeline)
        });
    }

    /// Shows the timeline's own grades again: at once, or with the frame that carries the
    /// timeline set last if that hasn't arrived yet, so a saved grade never flickers back to
    /// the one before.
    pub fn end_grade_preview(&self) {
        self.change_grades(|st| st.grades.end(st.timeline_gen));
    }

    /// Another program may have replaced LUT files: looks at those of the grades so far, off
    /// this thread, and shows what they hold now.
    pub fn look_at_luts(&self) {
        for lut in self.shared.luts.files() {
            self.shared.opener.load_lut(lut);
        }
    }

    /// Shows every clip without its grade (and without previewed ones), to compare.
    pub fn set_grade_bypass(&self, bypass: bool) {
        self.change_grades(|st| {
            let mut grades = Grades::clone(&st.grades);
            grades.bypass = bypass;
            grades
        });
    }

    fn change_grades(&self, change: impl FnOnce(&State) -> Grades) {
        let mut st = self.shared.lock();
        let grades = change(&st);
        if grades != *st.grades {
            st.grades = Arc::new(grades);
            st.redraw = true;
            // Playing, the next frame due picks it up.
            if !st.playing {
                self.shared.present_cv.notify_all();
            }
        }
    }

    /// Whether video can be seen: `false` while the window is minimized or covered. Hidden,
    /// the engine decodes and draws nothing, and the clock and sound go on; a seek, step or
    /// edit meanwhile only moves the playhead. Seen again, playback resumes at the clock's
    /// frame, decoded exactly and drawn first; paused, a frame that changed while hidden is
    /// drawn.
    pub fn set_video_visible(&self, visible: bool) {
        let mut st = self.shared.lock();
        if st.visible == visible {
            return;
        }
        st.visible = visible;
        if visible {
            st.want_device(&self.shared);
        } else {
            st.leave_pair(&self.shared);
        }
        if st.playing && st.seq.is_some() {
            if visible {
                restart_at_clock(&self.shared, &mut st);
            } else {
                // Release queued surfaces; nothing more is decoded until shown.
                st.stop_run(&self.shared);
                st.on_air = None;
            }
        }
        drop(st);
        self.shared.wake_all();
    }

    pub fn video_visible(&self) -> bool {
        self.shared.lock().visible
    }

    /// Closes the timeline, for example when its project closes: playback stops, every
    /// decoder (video and audio) is closed, and the sink is blanked so it releases the frame
    /// it holds. The engine is [`PlaybackState::Empty`] until the next
    /// [`Engine::set_timeline`].
    pub fn clear(&self) {
        let mut st = self.shared.lock();
        if st.playing {
            st.playing = false;
            self.shared.clock.stop();
        }
        self.shared.clock.clear_timeline();
        let had_timeline = st.seq.take().is_some();
        st.resolver = None;
        st.stop_run(&self.shared);
        st.stage = None;
        st.on_air = None;
        st.grades = Arc::new(st.grades.without_previews());
        st.playhead = 0;
        st.next_decode = 0;
        st.end = 0;
        st.still_pending = false;
        st.timeline_gen += 1;
        st.blank = had_timeline;
        st.request = None;
        st.on_screen = None;
        drop(st);
        self.shared.wake_all();
    }

    /// Called from the present thread after every presented frame, and on pause from the thread
    /// that pauses; one call at a time, the newest position last. Keep it cheap, and don't call
    /// the engine from it; the UI should throttle its own redraws.
    pub fn on_position(&self, listener: impl Fn(Time, PlaybackState) + Send + Sync + 'static) {
        self.shared.lock().listener = Some(Arc::new(listener));
    }

    /// Called from the present thread when playback becomes at risk or recovers, or the
    /// preview quality changes (see [`PlaybackHealth`]). Pause background work (thumbnails,
    /// waveforms, proxy jobs) while `at_risk`. Called only on changes, never per frame.
    pub fn on_health(&self, listener: impl Fn(PlaybackHealth) + Send + Sync + 'static) {
        self.shared.lock().health_listener = Some(Arc::new(listener));
    }

    /// Called when the graphics device stops working, with the reason, and with `None` once
    /// there is another one (the sink replaced it, or [`Engine::set_sink`]). In between
    /// nothing is decoded or drawn; the clock and sound go on. Playing, seeking, showing the
    /// video again and [`Engine::try_device`] have the sink look for a device once more. Not
    /// called when the sink replaces the device at once.
    pub fn on_device_loss(&self, listener: impl Fn(Option<&str>) + Send + Sync + 'static) {
        self.shared.lock().device_listener = Some(Arc::new(listener));
    }

    /// Why the graphics device doesn't work, while there is none that does.
    pub fn device_loss(&self) -> Option<Arc<str>> {
        self.shared.lock().lost.clone()
    }

    /// Has the sink look for a graphics device again, if the one it had stopped working. The
    /// listener of [`Engine::on_device_loss`] hears when there is one.
    pub fn try_device(&self) {
        self.shared.lock().want_device(&self.shared);
    }

    /// Called from the audio thread with every try to open a sound output: when a timeline
    /// with sound starts, when the output in use is lost, and after [`Engine::try_sound`].
    /// Playback goes on silently without one.
    pub fn on_sound(&self, listener: impl Fn(SoundOutput) + Send + Sync + 'static) {
        self.shared.clock.on_sound(listener);
    }

    /// Called from the audio thread when a file isn't read in time for its sound again and
    /// again, so that gaps are heard, and when that is over. Seldom: once per episode.
    pub fn on_late_sound(&self, listener: impl Fn(LateSound) + Send + Sync + 'static) {
        self.shared.clock.on_late_sound(listener);
    }

    /// Opens a sound output now if none works, and tells the listener of
    /// [`Engine::on_sound`]. Playback under way stays silent until it is started again.
    pub fn try_sound(&self) {
        self.shared.clock.try_sound();
    }

    /// Whether frames are at risk now and the preview quality, for the status bar.
    pub fn health(&self) -> PlaybackHealth {
        self.shared.lock().health.now()
    }

    /// The summary of the frames still in the trace (see [`Engine::trace_events`]).
    pub fn trace_summary(&self) -> TraceSummary {
        self.shared.lock().trace.summary()
    }

    /// Frames presented while playing since the trace was reset: the most recent
    /// [`trace::MAX_EVENTS`](crate::trace::MAX_EVENTS) of them, so a long session's trace
    /// stays small. None without [`EngineConfig::trace`].
    pub fn trace_events(&self) -> Vec<TraceEvent> {
        self.shared.lock().trace.events.clone()
    }

    pub fn reset_trace(&self) {
        let mut st = self.shared.lock();
        let interval = st.seq.as_deref().map_or(1000.0 / 24.0, frame_interval_ms);
        st.trace = Recorder::new(interval, self.shared.config.trace);
    }

    /// Seeks since the interaction trace was reset, oldest first: the most recent
    /// [`MAX_INTERACTIONS`](crate::trace::MAX_INTERACTIONS) of them. Separate from the
    /// playback trace.
    pub fn interactions(&self) -> Vec<Interaction> {
        self.shared.lock().interactions.all()
    }

    /// The request `id`, if it is still in the trace.
    pub fn interaction(&self, id: u64) -> Option<Interaction> {
        self.shared.lock().interactions.get(id).cloned()
    }

    /// The most recent request.
    pub fn last_interaction(&self) -> Option<Interaction> {
        let st = self.shared.lock();
        st.interactions
            .last_id()
            .and_then(|id| st.interactions.get(id).cloned())
    }

    /// Empties the interaction trace; its times start again from now. Ids keep increasing.
    pub fn reset_interactions(&self) {
        self.shared.lock().interactions.reset();
    }

    /// Whether video is currently timed by the audio device (a timeline with sound playing).
    pub fn audio_driven(&self) -> bool {
        self.shared.clock.audio_driven()
    }

    /// Audio feed counters, when audio is enabled.
    pub fn audio_stats(&self) -> Option<crate::AudioStats> {
        self.shared.clock.audio_stats()
    }
}

/// Has `sink`, the engine's now, tell it when its picture must be drawn again, and takes in
/// what changed about it before it did.
fn listen(shared: &Arc<Shared>, sink: &dyn VideoSink) {
    let engine = shared;
    let shared = Arc::downgrade(engine);
    sink.on_target_change(Arc::new(move || {
        if let Some(shared) = shared.upgrade() {
            shared.target_changed();
        }
    }));
    engine.target_changed();
}

/// How long the end of an engine waits for its threads, all together. Work in flight is
/// cancelled, so they end within a refresh of the display or a call into a decoder, unless the
/// graphics driver hangs or the system holds up a read.
const LEAVE_AFTER: Duration = Duration::from_secs(2);

impl Drop for Engine {
    /// Waits for the threads. The app does this when it quits or restarts the viewer, on its UI
    /// thread, and it has to: a process that ends while its threads are inside a graphics driver
    /// or a codec library can hang or crash. But a thread that never ends must not keep a closed
    /// app running, with its files in use, or freeze an open one. One may be in a draw that a
    /// hung driver never finishes, or reading from a network drive that is gone, which nothing
    /// can interrupt: such a thread is left behind after [`LEAVE_AFTER`]. It holds everything it
    /// uses, and cleans up on its own if the call ever ends.
    fn drop(&mut self) {
        {
            let mut st = self.shared.lock();
            st.shutdown = true;
            // The opener stops too: opening is a long call to wait for.
            st.stop_run(&self.shared);
        }
        self.shared.wake_all();
        self.shared.clock.shutdown();
        if !ended_within(std::mem::take(&mut self.threads), LEAVE_AFTER) {
            log::warn!("playback ends while a drive or the graphics driver doesn't answer");
        }
    }
}

/// Waits until all of `threads` have ended, or for `limit`. Returns whether they have.
fn ended_within(threads: Vec<JoinHandle<()>>, limit: Duration) -> bool {
    let (ended, all_ended) = std::sync::mpsc::channel();
    let waiting = std::thread::Builder::new()
        .name("framecut-farewell".into())
        .spawn(move || {
            for t in threads {
                let _ = t.join();
            }
            let _ = ended.send(());
        });
    waiting.is_ok() && all_ended.recv_timeout(limit).is_ok()
}

#[cfg(test)]
mod tests;
