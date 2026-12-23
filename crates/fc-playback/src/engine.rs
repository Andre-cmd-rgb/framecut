//! The engine's threads and its public handle.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fc_core::{ClipId, FrameRate, MediaId, Rounding, Time};
use fc_media::{
    DecodeControl, DecodePreferences, GpuDevice, HardwarePreference, MediaError, ProviderRegistry,
    VideoFrame,
};
use fc_power::{PowerProfile, PreviewCeiling, ProfileKind};
use fc_render::{OutputEncoding, RenderLook};
use fc_timeline::{Sequence, TrackKind};

use crate::clock::{Clock, ClockLink, EngineClock};
use crate::cursor::{Cursor, CursorStats};
use crate::grade::{GradeParams, LutCache};
use crate::health::{self, PlaybackHealth, PreviewQuality, RiskMonitor};
use crate::resolve::{ResolvedSource, SourceResolver};
use crate::sound::SoundOutput;
use crate::trace::{
    DecoderUse, Fate, Interaction, InteractionLog, Names, Recorder, SeekIntent, TraceEvent,
    TraceSummary,
};

/// What the platform viewer implements.
pub trait VideoSink: Send + Sync {
    /// The GPU device decoders should use so frames need no copy.
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    /// Draws `frame` and presents it as soon as possible (next vertical blank).
    fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<SinkPresent, String>;
    /// Shows an empty picture (a gap in the timeline). Drops any frame the sink holds.
    fn show_gap(&self) -> Result<SinkPresent, String>;
    /// Renders the frames that follow at `quality` (see [`PreviewQuality`]). The engine asks
    /// for [`PreviewQuality::Reduced`] while frames stay at risk and for full quality again
    /// once playback is healthy or paused. With `redraw` (paused), the sink draws the frame it
    /// holds again at the new quality; otherwise the next `show` uses it.
    ///
    /// Returns whether the sink renders at reduced quality at all. The default does not and
    /// ignores the request.
    fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
        let _ = (quality, redraw);
        false
    }
    /// Called on the decode thread for each decoded frame, well before it is shown. A GPU sink
    /// can hand the decoder's queued work to the GPU here, so `show` (on the present thread,
    /// against a deadline) has less to wait for. The default does nothing.
    fn prepare(&self, frame: &VideoFrame) {
        let _ = frame;
    }
}

/// What one `show` cost, for traces.
#[derive(Debug, Clone, Copy, Default)]
pub struct SinkPresent {
    pub cpu_time: Duration,
    pub zero_copy: bool,
    /// Of `cpu_time`, waiting for the GPU device's lock, which decoders on other threads
    /// share.
    pub lock_wait: Duration,
    /// Of `cpu_time`, handing the work to the GPU (a flush or present call).
    pub submit: Duration,
}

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
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            ahead: Duration::from_millis(300),
            prewarm: Duration::from_millis(1500),
            audio: true,
            output: OutputEncoding::Rec709OnSrgbDisplay,
            step_down: true,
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

struct Queued {
    epoch: u64,
    run: u64,
    index: i64,
    content: Option<(VideoFrame, RenderLook)>,
    decode_ms: f64,
    source: Arc<str>,
    proxy: bool,
    decode_path: Arc<str>,
    error: Option<String>,
    /// Frames the decoder skipped right before this one, behind the clock after a stall.
    skipped_before: u32,
    /// Of `decode_ms`, the time spent resolving the clip's media to a file.
    resolve_ms: f64,
    /// The interaction request (seek) this frame answers, if any.
    request: Option<u64>,
    /// A still for an earlier move of a drag, shown on the way while the latest is decoded.
    preview: bool,
}

type PositionListener = Arc<dyn Fn(Time, PlaybackState) + Send + Sync>;
type HealthListener = Arc<dyn Fn(PlaybackHealth) + Send + Sync>;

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
    /// Bumped by every play, pause, seek and edit: decoded frames of an older epoch are stale.
    epoch: u64,
    /// Bumped by every play, pause, seek, and by an edit that restarts decoding: frames of one
    /// run follow each other on screen. An edit that keeps the queued frames keeps the run.
    run: u64,
    next_decode: i64,
    end: i64,
    /// Queue length for the current frame rate.
    frames_ahead: usize,
    queue: VecDeque<Queued>,
    /// Paused, and the frame at the playhead still has to be decoded and shown.
    still_pending: bool,
    /// Video can be seen. While hidden nothing is decoded or drawn; the clock and sound go on.
    visible: bool,
    /// Bumped by every new timeline (and by clearing it): the decode thread then closes
    /// decoders the timeline no longer uses.
    timeline_gen: u64,
    /// The timeline was cleared: the present thread blanks the sink once.
    blank: bool,
    shutdown: bool,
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
    listener: Option<PositionListener>,
    health: Health,
    health_listener: Option<HealthListener>,
}

impl State {
    /// A new epoch: frames decoded for an older one are stale, and decoding work in flight
    /// stops. The one place that cancels for the engine's own reasons (a drag's move instead
    /// keeps the still in flight as a preview, see [`Engine::scrub`]).
    fn new_epoch(&mut self, shared: &Shared) {
        self.epoch += 1;
        self.settles.clear();
        shared.cancel();
    }

    /// A new run: frames no longer follow the ones before, and decoders the opener prepares
    /// for the old run's cuts are obsolete.
    fn new_run(&mut self, shared: &Shared) {
        self.run += 1;
        shared.run_generation.store(self.run, Ordering::Release);
    }
}

/// Starts over at frame `index`: a new epoch and run, nothing queued; paused, the frame is
/// decoded and drawn as a still.
fn restart_from(shared: &Shared, st: &mut State, index: i64) {
    st.new_epoch(shared);
    st.new_run(shared);
    st.queue.clear();
    st.playhead = index;
    st.next_decode = index;
    st.still_pending = !st.playing;
}

/// A still being decoded while paused.
#[derive(Debug, Clone, Copy)]
struct Inflight {
    /// A newer move of a drag replaced it: it is finished and shown on the way.
    preview: bool,
}

struct Shared {
    state: Mutex<State>,
    decode_cv: Condvar,
    present_cv: Condvar,
    clock: Arc<EngineClock>,
    sink: Arc<dyn VideoSink>,
    providers: ProviderRegistry,
    luts: LutCache,
    config: EngineConfig,
    /// Advanced (by [`Shared::cancel`]) whenever decoding work in flight becomes useless: a
    /// seek, pause, play, restart, edit, clear or shutdown. Work checks it through a
    /// [`DecodeControl`] made when it started. Unlike `State::epoch` it doesn't move for a
    /// drag's move, whose still in flight is finished as a preview.
    cancel_generation: Arc<AtomicU64>,
    /// `State::run`, for the opener: its requests are obsolete once the run they were made in
    /// ends (an edit that keeps playing keeps the run, and the decoder prepared for a cut).
    run_generation: Arc<AtomicU64>,
    /// Decoders the opener thread prepares, shared with the decode thread.
    opener: Opener,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops decoding work in flight (see `cancel_generation`) and wakes the decode thread if
    /// it waits for the opener.
    fn cancel(&self) {
        self.cancel_generation.fetch_add(1, Ordering::AcqRel);
        // Under the opener's lock, so a wait that checked just before can't miss the wake.
        drop(self.opener.lock());
        self.opener.answered.notify_all();
    }

    /// A control for work starting now.
    fn control(&self) -> DecodeControl {
        DecodeControl::current(&self.cancel_generation)
    }

    fn wake_all(&self) {
        self.decode_cv.notify_all();
        self.present_cv.notify_all();
    }
}

/// Plays a timeline into a [`VideoSink`]. Dropping it stops and joins every thread.
///
/// Control calls never wait for the decoder, the viewer or the audio device. The position
/// and health listeners are called without engine locks held, so they may call back into the
/// engine, but they must not drop the last handle to it.
pub struct Engine {
    shared: Arc<Shared>,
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

/// Whether frame `index` shows the same picture in `new` as in `old`: the same media at the
/// same source time, from a clip with the same operations (or a gap in both). Clip identity
/// doesn't matter, so a split or a move elsewhere keeps the frame.
fn same_picture(old: &Sequence, new: &Sequence, index: i64) -> bool {
    let t = old.frame_rate().time_of_frame(index);
    let (a, b) = (old.at(t), new.at(t));
    match (a.video.first(), b.video.first()) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.media == y.media
                && x.source_time == y.source_time
                && old.clip(x.clip).map(|c| &c.operations)
                    == new.clip(y.clip).map(|c| &c.operations)
        }
        _ => false,
    }
}

impl Engine {
    pub fn new(
        sink: Arc<dyn VideoSink>,
        providers: ProviderRegistry,
        profile: PowerProfile,
        config: EngineConfig,
    ) -> Engine {
        let link = Arc::new(ClockLink::default());
        let (feed, audio_thread) = if config.audio {
            let (f, h) = crate::audio::spawn(providers.clone(), link.clone());
            (Some(f), Some(h))
        } else {
            (None, None)
        };
        let clock = Arc::new(EngineClock::new(feed, link));
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                seq: None,
                resolver: None,
                profile,
                profile_name: profile_name(profile.kind),
                playing: false,
                playhead: 0,
                epoch: 0,
                run: 0,
                next_decode: 0,
                end: 0,
                frames_ahead: 3,
                queue: VecDeque::new(),
                still_pending: false,
                visible: true,
                timeline_gen: 0,
                blank: false,
                shutdown: false,
                trace: Recorder::new(1000.0 / 24.0),
                interactions: InteractionLog::default(),
                request: None,
                settles: Vec::new(),
                on_screen: None,
                drawing: false,
                inflight: None,
                listener: None,
                health: Health::default(),
                health_listener: None,
            }),
            decode_cv: Condvar::new(),
            present_cv: Condvar::new(),
            clock,
            sink,
            providers,
            luts: LutCache::default(),
            config,
            cancel_generation: Arc::new(AtomicU64::new(0)),
            run_generation: Arc::new(AtomicU64::new(0)),
            opener: Opener::default(),
        });
        let d = Arc::clone(&shared);
        let p = Arc::clone(&shared);
        let mut threads = vec![
            std::thread::Builder::new()
                .name("framecut-decode".into())
                .spawn(move || decode_loop(d))
                .expect("spawn"),
            std::thread::Builder::new()
                .name("framecut-present".into())
                .spawn(move || present_loop(p))
                .expect("spawn"),
        ];
        threads.extend(audio_thread);
        Engine { shared, threads }
    }

    /// Sets or replaces the timeline (after every edit). Paused, the frame under the playhead
    /// is redrawn. Playing, playback continues: frames already decoded that look the same in
    /// the new timeline stay queued, so an edit away from the playhead doesn't interrupt the
    /// picture, and sound the edit doesn't change keeps playing as it was. Decoders for files
    /// the new timeline no longer uses are closed.
    pub fn set_timeline(&self, seq: Arc<Sequence>, resolver: Arc<dyn SourceResolver>) {
        let mut st = self.shared.lock();
        let rate = seq.frame_rate();
        // The timeline before the edit, when the same frames mean the same pictures.
        let old = st.seq.clone().filter(|old| {
            old.frame_rate() == rate
                && st
                    .resolver
                    .as_ref()
                    .is_some_and(|r| Arc::ptr_eq(r, &resolver))
        });
        st.end = seq.frames();
        st.frames_ahead =
            ((self.shared.config.ahead.as_secs_f64() * rate.as_f64()).ceil() as usize).max(3);
        if st.seq.as_ref().is_none_or(|s| s.frame_rate() != rate) {
            st.trace = Recorder::new(frame_interval_ms(&seq));
        }
        self.shared.clock.set_timeline(&seq, &resolver);
        st.seq = Some(Arc::clone(&seq));
        st.resolver = Some(resolver);
        st.timeline_gen += 1;
        st.blank = false;
        let last = (st.end - 1).max(0);
        let shared = &*self.shared;
        if st.playing {
            let kept = old.is_some_and(|old| Self::keep_unchanged(shared, &mut st, &old, &seq) > 0);
            if !kept {
                let from = rate.frame_at(shared.clock.now(), Rounding::Down);
                restart_from(shared, &mut st, from.clamp(0, last));
            }
        } else {
            let from = st.playhead;
            restart_from(shared, &mut st, from.clamp(0, last));
        }
        drop(st);
        self.shared.wake_all();
    }

    /// Keeps the queued frames that show the same picture in `new` as in `old`, up to the
    /// first that doesn't, and decodes on after them. A decode in flight is stale (it may be
    /// a changed frame), so the kept frames move to a new epoch; they stay in the same run.
    /// Returns how many it kept.
    fn keep_unchanged(shared: &Shared, st: &mut State, old: &Sequence, new: &Sequence) -> usize {
        let (epoch, end) = (st.epoch, st.end);
        let keep = st
            .queue
            .iter()
            .take_while(|q| q.epoch == epoch && q.index < end && same_picture(old, new, q.index))
            .count();
        st.queue.truncate(keep);
        st.new_epoch(shared);
        let epoch = st.epoch;
        for q in &mut st.queue {
            q.epoch = epoch;
        }
        if let Some(last) = st.queue.back() {
            st.next_decode = last.index + 1;
        }
        keep
    }

    /// Plays from the frame on screen. At the end of the timeline, plays from the start.
    pub fn play(&self) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        if st.playing {
            return;
        }
        let shared = &*self.shared;
        if st.playhead >= st.end - 1 {
            restart_from(shared, &mut st, 0);
        }
        // The frame at the playhead is on screen unless a seek or edit is still decoding it.
        let on_screen = !st.still_pending;
        st.playing = true;
        st.still_pending = false;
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
        st.new_epoch(&self.shared);
        st.new_run(&self.shared);
        st.queue.clear();
        if st.visible {
            st.next_decode = st.playhead + 1;
        } else {
            // Nothing was drawn while hidden: the frame at the clock is drawn once video can
            // be seen again.
            let rate = st.seq.as_ref().map(|s| s.frame_rate());
            if let Some(rate) = rate {
                st.playhead = rate
                    .frame_at(stopped, Rounding::Down)
                    .clamp(0, (st.end - 1).max(0));
            }
            st.next_decode = st.playhead;
            st.still_pending = true;
        }
        let listener = st.listener.clone();
        let (time, state) = (Self::time_of(&st, st.playhead), PlaybackState::Paused);
        drop(st);
        self.shared.wake_all();
        if let Some(l) = listener {
            l(time, state);
        }
    }

    pub fn toggle(&self) {
        if self.state() == PlaybackState::Playing {
            self.pause()
        } else {
            self.play()
        }
    }

    /// Moves to the frame at `time` (snapped down to the frame grid), exactly: work for earlier
    /// requests stops, and the frame is decoded and drawn again even when it is on screen (a
    /// refresh). The same as [`Engine::scrub`] with [`SeekIntent::Exact`].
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
    /// is decoded next. Settling stops such preview work at once. Asking to drag or settle on
    /// the frame wanted or on screen does nothing more. While playing, every intent is a
    /// seek.
    pub fn scrub(&self, time: Time, intent: SeekIntent) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        let shared = &*self.shared;
        let index = seq
            .frame_rate()
            .frame_at(time, Rounding::Down)
            .clamp(0, (st.end - 1).max(0));
        let playing = st.playing;
        if playing || intent == SeekIntent::Exact {
            restart_from(shared, &mut st, index);
            if playing {
                shared.clock.set(seq.frame_rate().time_of_frame(index));
            }
            st.request = Some(st.interactions.begin(index, playing, intent));
            drop(st);
            shared.wake_all();
            return;
        }
        let preview_in_flight = st.inflight.is_some_and(|f| f.preview);
        if st.playhead == index {
            // Wanted already: on screen, or being decoded, queued or drawn for this epoch
            // (then it completes with that draw).
            let id = st.interactions.begin(index, false, intent);
            if st.still_pending || st.drawing {
                st.settles.push(id);
                if intent == SeekIntent::Settle && preview_in_flight {
                    // The drag is over: an earlier move's still is useless now.
                    shared.cancel();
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
                st.epoch += 1;
                st.settles.clear();
                for q in &mut st.queue {
                    q.preview = true;
                }
                st.new_run(shared);
                st.playhead = index;
                st.next_decode = index;
                st.still_pending = true;
            }
            _ => restart_from(shared, &mut st, index),
        }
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
            && !st.visible
            && let Some(seq) = &st.seq
        {
            let rate = seq.frame_rate();
            let index = rate
                .frame_at(self.shared.clock.now(), Rounding::Down)
                .clamp(0, (st.end - 1).max(0));
            return rate.time_of_frame(index);
        }
        Self::time_of(&st, st.playhead)
    }

    fn time_of(st: &State, index: i64) -> Time {
        st.seq
            .as_ref()
            .map_or(Time::ZERO, |s| s.frame_rate().time_of_frame(index.max(0)))
    }

    /// Applies at the next decoder session and the next resolved clip.
    pub fn set_profile(&self, profile: PowerProfile) {
        let mut st = self.shared.lock();
        if st.profile.kind != profile.kind {
            st.profile_name = profile_name(profile.kind);
        }
        st.profile = profile;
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
        if st.playing && st.seq.is_some() {
            if visible {
                let rate = st.seq.as_ref().map(|s| s.frame_rate());
                if let Some(rate) = rate {
                    let from = rate
                        .frame_at(self.shared.clock.now(), Rounding::Down)
                        .clamp(0, (st.end - 1).max(0));
                    restart_from(&self.shared, &mut st, from);
                }
            } else {
                // Release queued surfaces; nothing more is decoded until shown.
                st.new_epoch(&self.shared);
                st.new_run(&self.shared);
                st.queue.clear();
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
        st.new_epoch(&self.shared);
        st.new_run(&self.shared);
        st.queue.clear();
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

    /// Called from the present thread after every presented frame and on pause. Keep it
    /// cheap; the UI should throttle its own redraws.
    pub fn on_position(&self, listener: impl Fn(Time, PlaybackState) + Send + Sync + 'static) {
        self.shared.lock().listener = Some(Arc::new(listener));
    }

    /// Called from the present thread when playback becomes at risk or recovers, or the
    /// preview quality changes (see [`PlaybackHealth`]). Pause background work (thumbnails,
    /// waveforms, proxy jobs) while `at_risk`. Called only on changes, never per frame.
    pub fn on_health(&self, listener: impl Fn(PlaybackHealth) + Send + Sync + 'static) {
        self.shared.lock().health_listener = Some(Arc::new(listener));
    }

    /// Called from the audio thread with every try to open a sound output: when a timeline
    /// with sound starts, when the output in use is lost, and after [`Engine::try_sound`].
    /// Playback goes on silently without one.
    pub fn on_sound(&self, listener: impl Fn(SoundOutput) + Send + Sync + 'static) {
        self.shared.clock.on_sound(listener);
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
    /// stays small.
    pub fn trace_events(&self) -> Vec<TraceEvent> {
        self.shared.lock().trace.events.clone()
    }

    pub fn reset_trace(&self) {
        let mut st = self.shared.lock();
        let interval = st.seq.as_deref().map_or(1000.0 / 24.0, frame_interval_ms);
        st.trace = Recorder::new(interval);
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
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.cancel();
        self.shared.wake_all();
        self.shared.clock.shutdown();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

// ----------------------------------------------------------------------------------------
// Decode thread
// ----------------------------------------------------------------------------------------

/// A request to the opener not answered yet.
#[derive(Debug)]
struct Pending {
    /// Unique per request: an answer removes only its own entry, never a newer request's for
    /// the same media.
    id: u64,
    /// The decode run it was made in. A seek, pause or play since makes it obsolete: the
    /// opener then skips it, or stops positioning the decoder it opened.
    run: u64,
    /// Its file, once the opener has resolved it.
    path: Option<PathBuf>,
}

/// Decoders the opener thread prepares for upcoming clips, shared with the decode thread.
#[derive(Default)]
struct Prepared {
    /// Ready, positioned at their clip's first frame (or, when positioning was cancelled,
    /// open but not positioned).
    ready: Vec<Cursor>,
    /// Media requested and not answered yet.
    requested: HashMap<MediaId, Pending>,
    /// The id of the last request.
    last_id: u64,
    /// Requested for a timeline that no longer uses them: closed when they arrive.
    retired: HashSet<MediaId>,
    /// Files the decode thread has decoders for, as of its last request: the opener doesn't
    /// open a second decoder for them.
    active: Vec<PathBuf>,
    /// Idle decoders the opener was offered and didn't use, for the decode thread to take
    /// back.
    idle: Vec<Cursor>,
    /// Times the decode thread closed the decoders a new timeline doesn't use. Idle decoders
    /// a request carried meanwhile were out of its reach; the opener closes them.
    releases: u64,
    /// The opener thread ended; nothing requested will come.
    closed: bool,
}

#[derive(Default)]
struct Opener {
    state: Mutex<Prepared>,
    answered: Condvar,
}

impl Opener {
    fn lock(&self) -> MutexGuard<'_, Prepared> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Prepared decoders kept at most: a cut or two ahead.
const MAX_PREPARED: usize = 2;

struct Cursors<'a> {
    list: Vec<(Cursor, u64)>,
    tick: u64,
    /// Requests to the opener thread.
    requests: Sender<OpenRequest>,
    opener: &'a Opener,
    /// Sources whose decoder failed twice in an epoch: not reopened until the next one, so a
    /// broken file or device doesn't turn into a retry loop.
    failed: HashMap<PathBuf, u64>,
    /// The media each decoded file was last resolved for, to tell which decoders a new
    /// timeline still uses without resolving all of its media.
    media_of: HashMap<PathBuf, MediaId>,
}

/// Prepares the decoder for an upcoming clip off the decode thread. The opener resolves the
/// clip's media (which may probe files), then switches one of `idle` (decoders the decode
/// thread doesn't need now) to the file if one can take it, or opens a new decoder, and
/// positions it at the clip's first frame. Idle decoders it doesn't use go back.
struct OpenRequest {
    /// See [`Pending`].
    id: u64,
    /// Cancelled once the decode run it was made in ends.
    control: DecodeControl,
    media: MediaId,
    resolver: Arc<dyn SourceResolver>,
    ceiling: PreviewCeiling,
    /// Source time of the clip's first frame.
    source_in: Time,
    prefs: DecodePreferences,
    idle: Vec<Cursor>,
    /// [`Prepared::releases`] when the request was made.
    releases: u64,
}

fn decode_prefs(shared: &Shared, profile: &PowerProfile) -> DecodePreferences {
    DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: profile.decoder_threads,
        keep_on_gpu: true,
        device: shared.sink.device(),
        frames_held: (shared.lock().frames_ahead + 4) as u16,
        ..Default::default()
    }
}

const MAX_CURSORS: usize = 3;

impl Cursors<'_> {
    /// The least recently used cursors, oldest first, leaving out the newest one (the current
    /// clip's). Empty while there is only one.
    fn idle(&self) -> Vec<usize> {
        if self.list.len() < 2 {
            return Vec::new();
        }
        let Some(newest) = self.list.iter().map(|(_, t)| *t).max() else {
            return Vec::new();
        };
        let mut idle: Vec<usize> = (0..self.list.len())
            .filter(|&i| self.list[i].1 != newest)
            .collect();
        idle.sort_by_key(|&i| self.list[i].1);
        idle
    }

    /// Switches an idle cursor to `path`, keeping its decoder. Returns its index.
    fn switch_idle(&mut self, path: &Path, stream: u32) -> Option<usize> {
        for i in self.idle() {
            if let Ok(true) = self.list[i].0.switch(path, stream) {
                self.list[i].1 = self.tick;
                return Some(i);
            }
        }
        None
    }

    fn add(&mut self, cursor: Cursor) -> &mut Cursor {
        if self.list.len() >= MAX_CURSORS
            && let Some(oldest) = self
                .list
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(i, _)| i)
        {
            self.list.swap_remove(oldest);
        }
        self.list.push((cursor, self.tick));
        let last = self.list.len() - 1;
        &mut self.list[last].0
    }

    fn remove(&mut self, path: &Path) {
        self.list.retain(|(c, _)| c.path != path);
    }

    /// Takes back idle decoders the opener didn't use, as the least recently used ones.
    fn reclaim_idle(&mut self) {
        let back = std::mem::take(&mut self.opener.lock().idle);
        for c in back {
            if self.list.len() < MAX_CURSORS {
                self.list.push((c, 0));
            }
        }
    }

    /// Takes the idle decoders out of the list, to offer them to the opener.
    fn take_idle(&mut self) -> Vec<Cursor> {
        let mut idle = self.idle();
        idle.sort_unstable_by(|a, b| b.cmp(a));
        idle.into_iter()
            .map(|i| self.list.swap_remove(i).0)
            .collect()
    }

    /// Remembers that `path` plays `media`.
    fn note_media(&mut self, path: &Path, media: MediaId) {
        if self.media_of.get(path) != Some(&media) {
            self.media_of.insert(path.to_path_buf(), media);
        }
    }

    /// Closes the decoders (open, prepared and being prepared) for files `seq` no longer
    /// shows: their media has no clip on its video tracks, or now resolves to another file.
    /// Without a timeline, closes them all. Resolves at most one media per decoder.
    fn release_unused(
        &mut self,
        seq: Option<&Sequence>,
        resolver: Option<&dyn SourceResolver>,
        ceiling: PreviewCeiling,
    ) {
        let used: HashSet<MediaId> = seq.map_or_else(HashSet::new, |s| {
            s.tracks_of(TrackKind::Video)
                .flat_map(|t| t.clips())
                .map(|c| c.media)
                .collect()
        });
        let media_of = &self.media_of;
        let mut verdicts: HashMap<PathBuf, bool> = HashMap::new();
        let mut keep = |path: &Path| -> bool {
            if let Some(&k) = verdicts.get(path) {
                return k;
            }
            let k = media_of.get(path).is_some_and(|m| {
                used.contains(m)
                    && resolver
                        .and_then(|r| r.preview(*m, ceiling))
                        .is_some_and(|s| s.path == path)
            });
            verdicts.insert(path.to_path_buf(), k);
            k
        };
        let mut closing: Vec<Cursor> = Vec::new();
        let mut i = 0;
        while i < self.list.len() {
            if keep(&self.list[i].0.path) {
                i += 1;
            } else {
                closing.push(self.list.swap_remove(i).0);
            }
        }
        self.failed.retain(|p, _| keep(p));
        {
            let mut guard = self.opener.lock();
            let p = &mut *guard;
            for list in [&mut p.ready, &mut p.idle] {
                let mut j = 0;
                while j < list.len() {
                    if keep(&list[j].path) {
                        j += 1;
                    } else {
                        closing.push(list.swap_remove(j));
                    }
                }
            }
            let retired: HashSet<MediaId> = p
                .requested
                .keys()
                .filter(|m| !used.contains(m))
                .copied()
                .collect();
            p.retired = retired;
            p.releases += 1;
        }
        self.media_of
            .retain(|path, _| verdicts.get(path) != Some(&false));
        // Closing decoders can take a while; not under the opener's lock.
        drop(closing);
    }

    /// The prepared decoder for `path`, waiting for it when the opener is preparing it
    /// (opening another here would only cost a second decoder). A request still resolving
    /// its media isn't waited for: it may be for another file. Stops waiting once `control`
    /// is cancelled ([`Shared::cancel`] wakes it).
    fn take_prepared(
        &self,
        path: &Path,
        control: &DecodeControl,
    ) -> Result<Option<Cursor>, MediaError> {
        let mut p = self.opener.lock();
        loop {
            if let Some(i) = p.ready.iter().position(|c| c.path == path) {
                return Ok(Some(p.ready.swap_remove(i)));
            }
            control.check()?;
            let preparing = p
                .requested
                .values()
                .any(|r| r.path.as_deref() == Some(path));
            if p.closed || !preparing {
                return Ok(None);
            }
            p = self
                .opener
                .answered
                .wait(p)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn get(
        &mut self,
        shared: &Shared,
        path: &Path,
        stream: u32,
        profile: &PowerProfile,
        epoch: u64,
        control: &DecodeControl,
    ) -> Result<(&mut Cursor, DecoderUse), Stop> {
        self.tick += 1;
        if let Some(i) = self.list.iter().position(|(c, _)| c.path == path) {
            self.list[i].1 = self.tick;
            return Ok((&mut self.list[i].0, DecoderUse::Reused));
        }
        if self.failed.get(path) == Some(&epoch) {
            return Err(Stop::Failed(
                "the decoder failed; it is reopened at the next seek or play".into(),
            ));
        }
        if let Some(cursor) = self.take_prepared(path, control)? {
            return Ok((self.add(cursor), DecoderUse::Prepared));
        }
        self.reclaim_idle();
        if let Some(i) = self.list.iter().position(|(c, _)| c.path == path) {
            self.list[i].1 = self.tick;
            return Ok((&mut self.list[i].0, DecoderUse::Reused));
        }
        // Opening is a long call that can't stop half way: not for work nobody wants.
        control.check()?;
        // Not prepared in time (its request may still be resolving): this thread takes it on,
        // and tells the opener so it doesn't prepare a second decoder for the file.
        if let Some(i) = self.switch_idle(path, stream) {
            self.note_active(path);
            return Ok((&mut self.list[i].0, DecoderUse::Switched));
        }
        let session = shared
            .providers
            .open_video(path, stream, &decode_prefs(shared, profile))
            .map_err(|e| Stop::Failed(e.to_string()))?;
        self.note_active(path);
        Ok((
            self.add(Cursor::new(path.to_path_buf(), session)),
            DecoderUse::Opened,
        ))
    }

    /// Adds `path` to the files the opener knows this thread decodes.
    fn note_active(&self, path: &Path) {
        let mut p = self.opener.lock();
        if !p.active.iter().any(|a| a == path) {
            p.active.push(path.to_path_buf());
        }
    }
}

/// Why decoding a frame gave nothing.
#[derive(Debug)]
enum Stop {
    /// Its control was cancelled: nobody wants it any more. Not a failure.
    Cancelled,
    Failed(String),
}

impl From<MediaError> for Stop {
    fn from(e: MediaError) -> Stop {
        if e.is_cancelled() {
            Stop::Cancelled
        } else {
            Stop::Failed(e.to_string())
        }
    }
}

/// What decoding one frame did, for traces.
#[derive(Debug, Default)]
struct DecodeReport {
    label: Option<Arc<str>>,
    /// The frame after the one decoded, in the file: with it, the bracket that proves the
    /// answer.
    next_pts: Option<Time>,
    stats: CursorStats,
    decoder: DecoderUse,
}

impl DecodeReport {
    fn add(&mut self, s: CursorStats) {
        self.stats.returned += s.returned;
        self.stats.frames += s.frames;
        self.stats.packets += s.packets;
        self.stats.seeks += s.seeks;
    }
}

/// Decodes the frame showing at media time `t` of `src`, and names the decode path. A decoder
/// that fails is closed and a new one opened at `t`, once; if that fails too the source rests
/// until the next epoch. A cancelled decode keeps its decoder (and what it decoded) and is
/// never retried or held against the source.
fn decode_frame(
    shared: &Shared,
    cursors: &mut Cursors,
    src: &ResolvedSource,
    profile: &PowerProfile,
    t: Time,
    epoch: u64,
    control: &DecodeControl,
) -> (Result<Option<VideoFrame>, Stop>, DecodeReport) {
    let mut retried = false;
    let mut report = DecodeReport::default();
    loop {
        let (cursor, decoder) =
            match cursors.get(shared, &src.path, src.stream, profile, epoch, control) {
                Ok(c) => c,
                Err(e) => return (Err(e), report),
            };
        if report.decoder == DecoderUse::None {
            report.decoder = decoder;
        }
        let result = cursor.frame_at_with(t, control);
        // After decoding: a fallback to software renames the path.
        report.label = Some(Arc::clone(&cursor.label));
        report.add(cursor.take_stats());
        match result {
            Ok(frame) => {
                report.next_pts = cursor.next_pts();
                return (Ok(frame), report);
            }
            Err(e) if e.is_cancelled() => return (Err(Stop::Cancelled), report),
            Err(e) => {
                cursors.remove(&src.path);
                if retried {
                    cursors.failed.insert(src.path.clone(), epoch);
                    return (Err(Stop::Failed(e.to_string())), report);
                }
                retried = true;
            }
        }
    }
}

/// What a decoded frame is for and how it was found, for the interaction trace.
#[derive(Debug, Default)]
struct Detail {
    /// Source time wanted.
    target: Option<Time>,
    pts: Option<Time>,
    next_pts: Option<Time>,
    stats: CursorStats,
    decoder: DecoderUse,
    /// Decoding stopped early: its control was cancelled.
    cancelled: bool,
}

impl Detail {
    /// Fills in request `r` with what decoding `q` did.
    fn record(&self, q: &Queued, r: &mut Interaction) {
        let ms = |t: Time| t.as_secs_f64() * 1000.0;
        r.source = Arc::clone(&q.source);
        r.target_ms = self.target.map(ms);
        r.pts_ms = self.pts.map(ms);
        r.next_pts_ms = self.next_pts.map(ms);
        r.exact = match (self.target, self.pts) {
            (Some(t), Some(p)) => Some(p <= t && self.next_pts.is_none_or(|n| n > t)),
            _ => None,
        };
        r.frames = self.stats.frames;
        r.hidden = self.stats.frames.saturating_sub(self.stats.returned);
        r.packets = self.stats.packets;
        r.seeks = self.stats.seeks;
        r.decoder = self.decoder;
        r.decode_ms = q.decode_ms;
        r.resolve_ms = q.resolve_ms;
        r.error.clone_from(&q.error);
    }
}

/// Decodes the frame for timeline frame `index`. Stops early, with nothing to show and
/// `Detail::cancelled`, once `control` is cancelled: around resolving the clip's media,
/// opening a decoder, between decoded frames and before handing the frame to the sink.
#[allow(clippy::too_many_arguments)]
fn produce(
    shared: &Shared,
    cursors: &mut Cursors,
    names: &mut Names,
    seq: &Sequence,
    resolver: &dyn SourceResolver,
    profile: &PowerProfile,
    index: i64,
    epoch: u64,
    run: u64,
    control: &DecodeControl,
) -> (Queued, Detail) {
    let start = Instant::now();
    let t = seq.frame_rate().time_of_frame(index);
    let moment = seq.at(t);
    let none = names.get("");
    let mut detail = Detail::default();
    let mut q = Queued {
        epoch,
        run,
        index,
        content: None,
        decode_ms: 0.0,
        source: Arc::clone(&none),
        proxy: false,
        decode_path: none,
        error: None,
        skipped_before: 0,
        resolve_ms: 0.0,
        request: None,
        preview: false,
    };
    let Some(layer) = moment.video.first() else {
        return (q, detail);
    };
    let cancelled = |mut q: Queued, mut detail: Detail| {
        detail.cancelled = true;
        q.decode_ms = start.elapsed().as_secs_f64() * 1000.0;
        (q, detail)
    };
    if control.is_cancelled() {
        return cancelled(q, detail);
    }
    let resolving = Instant::now();
    let resolved = resolver.preview(layer.media, profile.preview);
    q.resolve_ms = resolving.elapsed().as_secs_f64() * 1000.0;
    let Some(src) = resolved else {
        q.error = Some(format!("{} is offline", layer.media));
        q.decode_ms = start.elapsed().as_secs_f64() * 1000.0;
        return (q, detail);
    };
    cursors.note_media(&src.path, layer.media);
    q.source = names.get(
        &src.path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
    );
    q.proxy = src.is_proxy;
    if control.is_cancelled() {
        return cancelled(q, detail);
    }
    let grade = seq
        .clip(layer.clip)
        .and_then(|c| GradeParams::from_operations(&c.operations))
        .map(|g| shared.luts.settings(&g))
        .unwrap_or_default();
    let look = RenderLook {
        color: src.color.clone(),
        grade,
        rotation: src.rotation,
        pixel_aspect: src.pixel_aspect,
        output: shared.config.output,
    };
    let target = src.start + layer.source_time;
    detail.target = Some(target);
    let (frame, report) = decode_frame(shared, cursors, &src, profile, target, epoch, control);
    if let Some(label) = report.label {
        q.decode_path = label;
    }
    detail.next_pts = report.next_pts;
    detail.stats = report.stats;
    detail.decoder = report.decoder;
    match frame {
        // GPU work for a frame nobody will see is not queued.
        Ok(Some(_)) | Err(Stop::Cancelled) if control.is_cancelled() => {
            return cancelled(q, detail);
        }
        Ok(Some(frame)) => {
            detail.pts = Some(frame.pts);
            shared.sink.prepare(&frame);
            q.content = Some((frame, look));
        }
        Ok(None) => q.error = Some("no frame".into()),
        Err(Stop::Cancelled) => return cancelled(q, detail),
        Err(Stop::Failed(e)) => q.error = Some(e),
    }
    q.decode_ms = start.elapsed().as_secs_f64() * 1000.0;
    (q, detail)
}

/// Has the opener thread prepare the decoder for the next clip once its cut is `prewarm`
/// ahead of `index`, so cuts don't stall. Asks once per clip (`prewarmed` remembers the last
/// one asked for). The decode thread never waits for this, nor resolves the clip's media:
/// resolving may probe files, so the opener does it.
#[allow(clippy::too_many_arguments)]
fn prewarm(
    shared: &Shared,
    cursors: &mut Cursors,
    seq: &Sequence,
    resolver: &Arc<dyn SourceResolver>,
    profile: &PowerProfile,
    index: i64,
    run: u64,
    prewarmed: &mut Option<ClipId>,
) {
    let rate = seq.frame_rate();
    let ahead = rate.frame_at(
        fc_core::Time::from_seconds(fc_core::Rational::new(
            shared.config.prewarm.as_millis() as i64,
            1000,
        )),
        Rounding::Up,
    );
    let Some(next) = seq.at_frame(index + ahead).video.first().cloned() else {
        return;
    };
    if *prewarmed == Some(next.clip)
        || seq.at_frame(index).video.first().map(|l| l.clip) == Some(next.clip)
    {
        return;
    }
    let Some(clip) = seq.clip(next.clip) else {
        return;
    };
    *prewarmed = Some(next.clip);
    {
        let p = cursors.opener.lock();
        // A request of an earlier run is obsolete: the opener skips it, so ask again.
        if p.closed || p.requested.get(&next.media).is_some_and(|r| r.run == run) {
            return;
        }
    }
    // Cheapest: an idle decoder already on the file, or one that can take it (no new GPU
    // decoder or surfaces).
    let idle = cursors.take_idle();
    let (id, releases) = {
        let mut p = cursors.opener.lock();
        p.last_id += 1;
        let id = p.last_id;
        // Before sending, so the answer always finds it.
        p.requested.insert(
            next.media,
            Pending {
                id,
                run,
                path: None,
            },
        );
        p.retired.remove(&next.media);
        p.active = cursors.list.iter().map(|(c, _)| c.path.clone()).collect();
        (id, p.releases)
    };
    let request = OpenRequest {
        id,
        control: DecodeControl::new(Arc::clone(&shared.run_generation), run),
        media: next.media,
        resolver: Arc::clone(resolver),
        ceiling: profile.preview,
        source_in: clip.source_in,
        prefs: decode_prefs(shared, profile),
        idle,
        releases,
    };
    if let Err(std::sync::mpsc::SendError(request)) = cursors.requests.send(request) {
        let mut p = cursors.opener.lock();
        if p.requested.get(&next.media).is_some_and(|r| r.id == id) {
            p.requested.remove(&next.media);
        }
        drop(p);
        for c in request.idle {
            cursors.list.push((c, 0));
        }
    }
}

/// Marks the opener closed when its thread ends, even by a panic, so the decode thread never
/// waits for an answer that can't come.
struct OpenerGone<'a>(&'a Opener);

impl Drop for OpenerGone<'_> {
    fn drop(&mut self) {
        let mut p = self.0.lock();
        p.closed = true;
        p.requested.clear();
        drop(p);
        self.0.answered.notify_all();
    }
}

/// A decoder for `src` positioned at `at`: an idle one already on the file, one of `idle`
/// switched to it when one can take the file, or a new one. Idle decoders that fail to switch
/// are closed. When `control` is cancelled before anything was opened, none; once opened,
/// the decoder is kept even if positioning stops early (opening is the expensive part, and
/// the decoder seeks when used).
fn prepare(
    shared: &Shared,
    src: &ResolvedSource,
    at: Time,
    prefs: &DecodePreferences,
    idle: &mut Vec<Cursor>,
    control: &DecodeControl,
) -> Option<Cursor> {
    let mut switched = idle
        .iter()
        .position(|c| c.path == src.path)
        .map(|i| idle.swap_remove(i));
    let mut i = 0;
    while switched.is_none() && i < idle.len() {
        match idle[i].switch(&src.path, src.stream) {
            Ok(true) => {
                switched = Some(idle.swap_remove(i));
                break;
            }
            Ok(false) => i += 1,
            Err(_) => drop(idle.swap_remove(i)),
        }
    }
    let mut cursor = match switched {
        Some(c) => c,
        None => {
            if control.is_cancelled() {
                return None;
            }
            let session = shared
                .providers
                .open_video(&src.path, src.stream, prefs)
                .ok()?;
            Cursor::new(src.path.clone(), session)
        }
    };
    let _ = cursor.frame_at_with(at, control);
    // The first request that uses it didn't pay for this.
    let _ = cursor.take_stats();
    Some(cursor)
}

fn opener_loop(shared: &Shared, requests: Receiver<OpenRequest>, opener: &Opener) {
    let _gone = OpenerGone(opener);
    for req in requests {
        let OpenRequest {
            id,
            control,
            media,
            resolver,
            ceiling,
            source_in,
            prefs,
            mut idle,
            releases,
        } = req;
        // At shutdown, or for a run that ended (a seek, pause or play since), answer without
        // resolving or opening anything.
        let src = if shared.lock().shutdown || control.is_cancelled() {
            None
        } else {
            resolver.preview(media, ceiling)
        };
        // A file the decode thread already decodes, or that is prepared, needs nothing more;
        // otherwise say which file is coming, so the decode thread waits for it at the cut
        // rather than opening a second decoder.
        let wanted = src.filter(|s| {
            let mut p = opener.lock();
            let known = p.active.contains(&s.path) || p.ready.iter().any(|c| c.path == s.path);
            if !known
                && let Some(r) = p.requested.get_mut(&media)
                && r.id == id
            {
                r.path = Some(s.path.clone());
            }
            !known
        });
        let cursor = wanted
            .and_then(|s| prepare(shared, &s, s.start + source_in, &prefs, &mut idle, &control));
        let mut p = opener.lock();
        // Only this request's entry: a newer request for the same media keeps its own.
        let ours = p.requested.get(&media).is_some_and(|r| r.id == id);
        if ours {
            p.requested.remove(&media);
        }
        // A timeline that no longer uses it arrived meanwhile, or the decode thread reached the
        // cut first and opened the file itself (or a decoder for it is ready): close it.
        let retired = ours && p.retired.remove(&media);
        let (cursor, rejected) = match cursor {
            Some(c)
                if retired
                    || p.active.contains(&c.path)
                    || p.ready.iter().any(|r| r.path == c.path) =>
            {
                (None, Some(c))
            }
            other => (other, None),
        };
        // Unused idle decoders go back, unless a new timeline (or none) arrived meanwhile: the
        // decode thread closed what that timeline doesn't use without seeing these, and with
        // no timeline nothing would ever take them back.
        if p.releases == releases {
            p.idle.append(&mut idle);
        }
        let evicted: Vec<Cursor> = match cursor {
            Some(c) => {
                p.ready.push(c);
                let excess = p.ready.len().saturating_sub(MAX_PREPARED);
                p.ready.drain(..excess).collect()
            }
            None => Vec::new(),
        };
        drop(p);
        opener.answered.notify_all();
        // Closing decoders can take a while; not under the lock.
        drop((evicted, idle, rejected));
    }
}

fn decode_loop(shared: Arc<Shared>) {
    let (requests, receiver) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let shared_ref = &*shared;
        std::thread::Builder::new()
            .name("framecut-open".into())
            .spawn_scoped(scope, move || {
                opener_loop(shared_ref, receiver, &shared_ref.opener)
            })
            .expect("spawn opener");
        let cursors = Cursors {
            list: Vec::new(),
            tick: 0,
            requests,
            opener: &shared.opener,
            failed: HashMap::new(),
            media_of: HashMap::new(),
        };
        decode_until_shutdown(&shared, cursors);
    });
    // Prepared decoders nobody took close here, with the others, before the engine is gone.
    let mut p = shared.opener.lock();
    let left = (std::mem::take(&mut p.ready), std::mem::take(&mut p.idle));
    drop(p);
    drop(left);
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

enum DecodeWork {
    /// A new timeline (or none): close decoders it doesn't use.
    Release(
        Option<Arc<Sequence>>,
        Option<Arc<dyn SourceResolver>>,
        PreviewCeiling,
    ),
    Frame {
        epoch: u64,
        run: u64,
        index: i64,
        skipped: u32,
        seq: Arc<Sequence>,
        resolver: Arc<dyn SourceResolver>,
        profile: PowerProfile,
        playing: bool,
        /// The seek this frame answers, if any.
        request: Option<u64>,
        /// Cancelled when the frame becomes useless.
        control: DecodeControl,
    },
}

fn decode_until_shutdown(shared: &Arc<Shared>, mut cursors: Cursors<'_>) {
    let mut names = Names::default();
    let mut released_gen = 0;
    // The clip whose decoder was last requested ahead of its cut, within run `prewarm_run`.
    let mut prewarmed: Option<ClipId> = None;
    let mut prewarm_run = 0;
    loop {
        let work = {
            let mut st = shared.lock();
            loop {
                if st.shutdown {
                    return;
                }
                if st.timeline_gen != released_gen {
                    released_gen = st.timeline_gen;
                    break DecodeWork::Release(
                        st.seq.clone(),
                        st.resolver.clone(),
                        st.profile.preview,
                    );
                }
                let want = if !st.visible {
                    0
                } else if st.playing {
                    st.frames_ahead
                } else if st.still_pending {
                    1
                } else {
                    0
                };
                // Previews of a drag waiting to be shown don't count.
                let epoch = st.epoch;
                let queued = st.queue.iter().filter(|q| q.epoch == epoch).count();
                if let (Some(seq), Some(resolver)) = (st.seq.clone(), st.resolver.clone())
                    && queued < want
                    && st.next_decode < st.end
                {
                    let skipped = if st.playing {
                        catch_up(&mut st, seq.frame_rate(), shared.clock.now())
                    } else {
                        0
                    };
                    let request = st.request.take();
                    if let Some(id) = request {
                        let now = st.interactions.ms(Instant::now());
                        if let Some(r) = st.interactions.get_mut(id) {
                            r.start_ms = Some(now);
                        }
                    }
                    st.inflight = (!st.playing).then_some(Inflight { preview: false });
                    break DecodeWork::Frame {
                        epoch: st.epoch,
                        run: st.run,
                        index: st.next_decode,
                        skipped,
                        seq,
                        resolver,
                        profile: st.profile,
                        playing: st.playing,
                        request,
                        // Under the lock, so it matches the epoch.
                        control: shared.control(),
                    };
                }
                st = shared.decode_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        let DecodeWork::Frame {
            epoch,
            run,
            index,
            skipped,
            seq,
            resolver,
            profile,
            playing,
            request,
            control,
        } = work
        else {
            if let DecodeWork::Release(seq, resolver, ceiling) = work {
                cursors.release_unused(seq.as_deref(), resolver.as_deref(), ceiling);
                prewarmed = None;
            }
            continue;
        };
        if run != prewarm_run {
            // A start, seek or restart: cuts ahead are new.
            prewarm_run = run;
            prewarmed = None;
        }
        let (mut q, detail) = produce(
            shared,
            &mut cursors,
            &mut names,
            &seq,
            resolver.as_ref(),
            &profile,
            index,
            epoch,
            run,
            &control,
        );
        q.skipped_before = skipped;
        // Anything cancelled now is useless, finished or not.
        let cancelled = detail.cancelled || control.is_cancelled();
        let discarded = {
            let mut st = shared.lock();
            let inflight = st.inflight.take();
            let now = st.interactions.ms(Instant::now());
            if let Some(id) = request {
                if let Some(r) = st.interactions.get_mut(id) {
                    detail.record(&q, r);
                    if cancelled {
                        r.fate = Fate::Cancelled;
                        r.cancelled_ms = Some(now);
                    } else {
                        r.decoded_ms = Some(now);
                    }
                }
                q.request = Some(id);
            }
            let preview = !st.playing
                && st.visible
                && st.still_pending
                && inflight.is_some_and(|f| f.preview)
                && q.content.is_some();
            if cancelled || st.shutdown {
                Some(q)
            } else if st.epoch == epoch {
                st.queue.push_back(q);
                st.next_decode = index + 1;
                shared.present_cv.notify_all();
                None
            } else if preview {
                // A drag moved on while this was decoded: shown on the way.
                q.preview = true;
                st.queue.push_back(q);
                shared.present_cv.notify_all();
                None
            } else {
                Some(q)
            }
        };
        // Frames nobody will see are released outside the lock.
        drop(discarded);
        if playing && !cancelled {
            prewarm(
                shared,
                &mut cursors,
                &seq,
                &resolver,
                &profile,
                index,
                run,
                &mut prewarmed,
            );
        }
    }
}

// ----------------------------------------------------------------------------------------
// Present thread
// ----------------------------------------------------------------------------------------

/// Calls the health listener, if the health changed, without engine locks held.
fn report_health(listener: Option<HealthListener>, health: Option<PlaybackHealth>) {
    if let (Some(l), Some(h)) = (listener, health) {
        l(h);
    }
}

/// What a presented frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// A frame of playback: traced, and reported.
    Playback,
    /// The still wanted while paused: reported, unless a newer request came while it was
    /// drawn (the draw can't be recalled, but the stale position isn't reported).
    Still,
    /// A drag's earlier move, on the way to the still wanted: not reported, since the
    /// playhead is elsewhere.
    Preview,
}

/// Hands `q` to the sink, records it and tells the listeners. Returns how long the sink took.
fn show(
    shared: &Shared,
    q: Queued,
    due: Time,
    dropped_before: u32,
    skipped_before: u32,
    queue_depth: u32,
    kind: Shown,
) -> Duration {
    let clock_at = shared.clock.now();
    let (request, epoch) = (q.request, q.epoch);
    let result = match q.content {
        Some((frame, look)) => shared.sink.show(frame, look),
        None => shared.sink.show_gap(),
    };
    let (present, error) = match result {
        Ok(p) => (p, q.error),
        Err(e) => (SinkPresent::default(), Some(e)),
    };
    let mut st = shared.lock();
    let now = st.interactions.ms(Instant::now());
    let stale = kind == Shown::Still && epoch != st.epoch;
    if kind == Shown::Still {
        st.drawing = false;
    }
    if let Some(id) = request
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
    let record = kind == Shown::Playback;
    let mut health = None;
    if record {
        let now = Instant::now();
        let wall_ms = now.duration_since(st.trace.start).as_secs_f64() * 1000.0;
        let starts_run = st.trace.last_run != Some(q.run);
        st.trace.last_run = Some(q.run);
        let late_ms = (clock_at - due).as_secs_f64() * 1000.0;
        let shown = health::Shown {
            at: now,
            starts_run,
            queue_depth: queue_depth as usize,
            capacity: st.frames_ahead,
            late_ms,
            interval_ms: st.trace.frame_interval_ms,
            dropped: dropped_before,
            draining: st.next_decode >= st.end,
        };
        if st.health.monitor.shown(shown) == Some(true) {
            st.trace.risk_entries += 1;
        }
        let event = TraceEvent {
            index: q.index,
            due_ms: due.as_secs_f64() * 1000.0,
            clock_ms: clock_at.as_secs_f64() * 1000.0,
            late_ms,
            wall_ms,
            dropped_before,
            queue_depth,
            decode_ms: q.decode_ms,
            resolve_ms: q.resolve_ms,
            present_ms: present.cpu_time.as_secs_f64() * 1000.0,
            lock_wait_ms: present.lock_wait.as_secs_f64() * 1000.0,
            submit_ms: present.submit.as_secs_f64() * 1000.0,
            zero_copy: present.zero_copy,
            proxy: q.proxy,
            source: q.source,
            decode_path: q.decode_path,
            profile: Arc::clone(&st.profile_name),
            error,
            starts_run,
            skipped_before,
            at_risk: st.health.monitor.at_risk(),
            reduced: st.health.quality == PreviewQuality::Reduced,
        };
        st.trace.push(event);
        health = st.health.changed();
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
    present.cpu_time
}

/// Stops at the end of the timeline, on its last frame. The clock stops under the lock, so a
/// `play` right now can't have its clock stopped after it started. With `draw`, the last frame
/// isn't on screen (video was hidden) and is decoded and drawn as a still once it can be seen.
fn stop_at_end(
    shared: &Shared,
    mut st: MutexGuard<'_, State>,
    rate: FrameRate,
    last: i64,
    draw: bool,
) {
    st.playing = false;
    st.playhead = last;
    if draw {
        st.new_epoch(shared);
        st.new_run(shared);
        st.queue.clear();
        st.next_decode = last;
        st.still_pending = true;
    } else {
        st.next_decode = last + 1;
    }
    shared.clock.stop();
    shared.clock.set(rate.time_of_frame(last));
    let listener = st.listener.clone();
    drop(st);
    if let Some(l) = listener {
        l(rate.time_of_frame(last), PlaybackState::Paused);
    }
}

fn present_loop(shared: Arc<Shared>) {
    // The frame last found missing at its due time, so a starved frame counts once.
    let mut starved: Option<(u64, i64)> = None;
    // How long before its due time a frame is handed to the sink: recent present times.
    let mut lead = Duration::ZERO;
    loop {
        let mut st = shared.lock();
        if st.shutdown {
            return;
        }
        if st.blank {
            // The timeline was cleared: let the sink release the frame it holds.
            st.blank = false;
            drop(st);
            let _ = shared.sink.show_gap();
            continue;
        }

        // Paused or hidden, nothing is at risk: back to full quality, redrawing a paused
        // picture shown at reduced quality.
        if !st.playing || !st.visible {
            let reset = st.health.monitor.reset().is_some();
            let restore = st.health.quality == PreviewQuality::Reduced;
            if reset || restore {
                st.health.quality = PreviewQuality::Full;
                let redraw = restore && st.visible && !st.playing && !st.still_pending;
                let health = st.health.changed();
                let listener = st.health_listener.clone();
                drop(st);
                if restore {
                    shared
                        .sink
                        .set_preview_quality(PreviewQuality::Full, redraw);
                }
                report_health(listener, health);
                continue;
            }
        }

        let Some(seq) = st.seq.clone() else {
            drop(
                shared
                    .present_cv
                    .wait(st)
                    .unwrap_or_else(|e| e.into_inner()),
            );
            continue;
        };
        let rate = seq.frame_rate();

        if !st.playing {
            // Hidden, a still decoded meanwhile waits in the queue until video can be seen.
            let epoch = st.epoch;
            let wanted = st.queue.iter().position(|q| q.epoch == epoch && !q.preview);
            if st.still_pending
                && st.visible
                && let Some(pos) = wanted
                && let Some(q) = st.queue.remove(pos)
            {
                st.still_pending = false;
                st.drawing = true;
                st.playhead = q.index;
                // Previews of earlier moves still waiting are too late now.
                let late = std::mem::take(&mut st.queue);
                drop(st);
                drop(late);
                let due = rate.time_of_frame(q.index);
                show(&shared, q, due, 0, 0, 0, Shown::Still);
                continue;
            }
            // A drag's earlier move, on the way to the still wanted.
            if st.visible
                && let Some(pos) = st.queue.iter().position(|q| q.preview)
                && let Some(q) = st.queue.remove(pos)
            {
                drop(st);
                let due = rate.time_of_frame(q.index);
                show(&shared, q, due, 0, 0, 0, Shown::Preview);
                continue;
            }
            drop(
                shared
                    .present_cv
                    .wait(st)
                    .unwrap_or_else(|e| e.into_inner()),
            );
            continue;
        }

        if !st.visible {
            // Nothing is decoded or drawn. Sleep until the sequence ends, to stop on its last
            // frame; that frame is drawn when video can be seen again. The clock never runs
            // faster than real time, and a seek, pause or change of visibility wakes this.
            let last = (st.end - 1).max(0);
            let end = seq.duration();
            let now = shared.clock.now();
            if now >= end {
                stop_at_end(&shared, st, rate, last, true);
                continue;
            }
            let wait = Duration::from_secs_f64((end - now).as_secs_f64());
            drop(
                shared
                    .present_cv
                    .wait_timeout(st, wait)
                    .unwrap_or_else(|e| e.into_inner()),
            );
            continue;
        }

        let Some(front_index) = st.queue.front().map(|q| q.index) else {
            if st.next_decode >= st.end {
                // The last picture stays up until the sequence ends, so its sound plays out.
                let now = shared.clock.now();
                let end = seq.duration();
                if now < end {
                    let wait = Duration::from_secs_f64((end - now).as_secs_f64())
                        .min(Duration::from_millis(50));
                    drop(
                        shared
                            .present_cv
                            .wait_timeout(st, wait)
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                    continue;
                }
                let last = st.playhead;
                stop_at_end(&shared, st, rate, last, false);
                continue;
            }
            // Nothing decoded yet. Wait until the next frame is due: if it still isn't there
            // during continuous playback, the decoder missed its deadline (an underflow). The
            // first frame after a start, seek or edit is due at once and isn't counted.
            let due = rate.time_of_frame(st.next_decode);
            let now = shared.clock.now();
            if now >= due {
                let key = (st.epoch, st.next_decode);
                if st.trace.last_run == Some(st.run) && starved != Some(key) {
                    st.trace.underflows += 1;
                    starved = Some(key);
                    if st.health.monitor.trouble(Instant::now()).is_some() {
                        st.trace.risk_entries += 1;
                        let health = st.health.changed();
                        let listener = st.health_listener.clone();
                        drop(st);
                        report_health(listener, health);
                        continue;
                    }
                }
                drop(
                    shared
                        .present_cv
                        .wait(st)
                        .unwrap_or_else(|e| e.into_inner()),
                );
            } else {
                let wait = Duration::from_secs_f64((due - now).as_secs_f64())
                    .min(Duration::from_millis(50));
                drop(
                    shared
                        .present_cv
                        .wait_timeout(st, wait)
                        .unwrap_or_else(|e| e.into_inner()),
                );
            }
            continue;
        };

        let due = rate.time_of_frame(front_index);
        let now = shared.clock.now();
        // Hand the frame over a measured lead before it is due, so the sink is done by then.
        let early = Time::from_seconds(fc_core::Rational::new(lead.as_micros() as i64, 1_000_000));
        if now + early < due {
            drop(st);
            // A plain sleep: it has the high-resolution timer a condvar timeout lacks.
            let wait = Duration::from_secs_f64((due - early - now).as_secs_f64())
                .min(Duration::from_millis(50));
            std::thread::sleep(wait);
            continue;
        }
        // Drop frames whose successor is already due: showing them would only add lag.
        let mut dropped = 0u32;
        let mut skipped = 0u32;
        while st.queue.len() > 1 && rate.time_of_frame(st.queue[1].index) <= now {
            if let Some(late) = st.queue.pop_front() {
                dropped += 1;
                skipped += late.skipped_before;
            }
        }
        let Some(q) = st.queue.pop_front() else {
            continue;
        };
        skipped += q.skipped_before;
        let due = rate.time_of_frame(q.index);
        st.playhead = q.index;
        let depth = st.queue.len() as u32;
        let wanted = st.health.wanted(shared.config.step_down);
        let quality = (wanted != st.health.quality).then_some(wanted);
        drop(st);
        shared.decode_cv.notify_all();
        if let Some(quality) = quality {
            // Applied right before the frame it is for; reported with it.
            let supported = shared.sink.set_preview_quality(quality, false);
            let mut st = shared.lock();
            if supported || quality == PreviewQuality::Full {
                st.health.quality = quality;
            } else {
                st.health.fixed_quality = true;
            }
        }
        let took = show(
            &shared,
            q,
            due,
            dropped + skipped,
            skipped,
            depth,
            Shown::Playback,
        );
        // Follows slow presents at once and fast ones slowly, at most a quarter frame and
        // never `MAX_LEAD`.
        let ceiling = Duration::from_secs_f64(rate.frame_duration().as_secs_f64() / 4.0);
        lead = took
            .max(lead.mul_f64(15.0 / 16.0))
            .min(ceiling.min(MAX_LEAD));
    }
}

/// The most a frame is handed to the sink before it is due. A picture can reach the screen
/// at most this much before its time, so it stays under one refresh of the fastest common
/// displays (240 Hz): never a whole refresh early, whatever the frame rate (a quarter of a
/// 24 fps frame would be more than a 120 Hz refresh).
const MAX_LEAD: Duration = Duration::from_millis(4);

impl Engine {
    /// Whether video is currently timed by the audio device (a timeline with sound playing).
    pub fn audio_driven(&self) -> bool {
        self.shared.clock.audio_driven()
    }
}

impl Engine {
    /// Audio feed counters, when audio is enabled.
    pub fn audio_stats(&self) -> Option<crate::AudioStats> {
        self.shared.clock.audio_stats()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

    use fc_core::{FrameRate, MediaId, Rational};
    use fc_media::{
        AudioFormat, AudioSession, ChromaSubsampling, ColorTags, CpuPlanes, DecodePath, FrameData,
        MediaError, MediaProvider, PixelLayout, Rect, SourceDescription, VideoSession,
        VideoSessionInfo,
    };
    use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride};
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

    use super::*;
    use crate::resolve::AudioSource;
    use crate::test_support::source;

    const RATE: FrameRate = FrameRate::FPS_60;

    /// Counts decoded frames still alive anywhere (queue, cursors, sink).
    #[derive(Debug)]
    struct Planes(Arc<AtomicUsize>);

    impl CpuPlanes for Planes {
        fn plane_count(&self) -> usize {
            0
        }
        fn plane(&self, _: usize) -> &[u8] {
            &[]
        }
        fn stride(&self, _: usize) -> usize {
            0
        }
    }

    impl Drop for Planes {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[derive(Debug)]
    struct Counts {
        opens: AtomicUsize,
        switches: AtomicUsize,
        live: Arc<AtomicUsize>,
        /// Frames decoded in total.
        decoded: AtomicUsize,
        /// Decode sessions open now.
        sessions: AtomicUsize,
        seeks: AtomicUsize,
        /// Time each frame takes to decode, in microseconds.
        delay_us: AtomicU64,
        /// A one-time stall of `stall_ms` before decoding this source frame (-1: none).
        stall_at: AtomicI64,
        stall_ms: AtomicU64,
        /// How long opening a decoder takes, in milliseconds.
        open_ms: AtomicU64,
        /// Frames from one keyframe to the next: a seek decodes from the keyframe at or before
        /// its target (1: every frame is one).
        gop: AtomicI64,
    }

    impl Default for Counts {
        fn default() -> Self {
            Counts {
                opens: AtomicUsize::new(0),
                switches: AtomicUsize::new(0),
                live: Arc::default(),
                decoded: AtomicUsize::new(0),
                sessions: AtomicUsize::new(0),
                seeks: AtomicUsize::new(0),
                delay_us: AtomicU64::new(0),
                stall_at: AtomicI64::new(-1),
                stall_ms: AtomicU64::new(0),
                open_ms: AtomicU64::new(0),
                gop: AtomicI64::new(1),
            }
        }
    }

    impl Counts {
        fn set_delay(&self, delay: Duration) {
            self.delay_us
                .store(delay.as_micros() as u64, Ordering::SeqCst);
        }
    }

    /// Fake 60 fps files: `a.mov` is source 1, `b.mov` source 2 and so on. A frame's width is
    /// its source and `visible.x` its frame number. `*.alt` files have another format, so a
    /// decoder can't switch to them. Frame `fail_at` of `bad.mov` fails to decode.
    #[derive(Debug)]
    struct Files {
        counts: Arc<Counts>,
        frames: i64,
    }

    const FAIL_AT: i64 = 5;

    fn source_id(path: &Path) -> u32 {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("?");
        if stem == "bad" {
            99
        } else {
            u32::from(stem.as_bytes()[0] - b'a' + 1)
        }
    }

    #[derive(Debug)]
    struct Session {
        info: VideoSessionInfo,
        id: u32,
        alt: bool,
        next: i64,
        frames: i64,
        counts: Arc<Counts>,
        /// The frame a seek asked for, while its preroll is decoded.
        target: Option<i64>,
        /// Frames this session decoded.
        decoded: u64,
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.counts.sessions.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl VideoSession for Session {
        fn info(&self) -> &VideoSessionInfo {
            &self.info
        }
        fn counters(&self) -> fc_media::DecodeCounters {
            fc_media::DecodeCounters {
                packets: self.decoded,
                frames: self.decoded,
            }
        }
        fn seek(&mut self, time: Time) -> Result<(), MediaError> {
            self.seek_with(time, &DecodeControl::none())
        }
        fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
            self.next_frame_with(&DecodeControl::none())
        }
        /// Seeks to the keyframe before the target (every `gop` frames); seeking again to a
        /// target still being reached goes on with its preroll, like FFmpeg's.
        fn seek_with(&mut self, time: Time, control: &DecodeControl) -> Result<(), MediaError> {
            control.check()?;
            let target = RATE
                .frame_at(time, Rounding::Down)
                .clamp(0, self.frames - 1);
            if self.target == Some(target) {
                return Ok(());
            }
            self.counts.seeks.fetch_add(1, Ordering::SeqCst);
            let gop = self.counts.gop.load(Ordering::SeqCst).max(1);
            self.next = target - target % gop;
            self.target = Some(target);
            Ok(())
        }
        /// Decodes the preroll to a seek target without returning it, stopping between frames
        /// once cancelled.
        fn next_frame_with(
            &mut self,
            control: &DecodeControl,
        ) -> Result<Option<VideoFrame>, MediaError> {
            loop {
                control.check()?;
                let frame = self.decode()?;
                match (&frame, self.target) {
                    (Some(f), Some(t)) if i64::from(f.visible.x) < t => continue,
                    _ => {
                        self.target = None;
                        return Ok(frame);
                    }
                }
            }
        }
        fn switch_source(&mut self, path: &Path, _: u32) -> Result<bool, MediaError> {
            let alt = path.extension().is_some_and(|e| e == "alt");
            if alt != self.alt {
                return Ok(false);
            }
            self.counts.switches.fetch_add(1, Ordering::SeqCst);
            self.id = source_id(path);
            self.target = None;
            Ok(true)
        }
    }

    impl Session {
        fn decode(&mut self) -> Result<Option<VideoFrame>, MediaError> {
            if self.next >= self.frames {
                return Ok(None);
            }
            if self.id == 99 && self.next == FAIL_AT {
                return Err(MediaError::Unsupported("corrupt frame".into()));
            }
            let c = &self.counts;
            if c.stall_at.load(Ordering::SeqCst) == self.next {
                c.stall_at.store(-1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(c.stall_ms.load(Ordering::SeqCst)));
            }
            // No sleep at all without a delay: even a zero sleep yields the thread's time
            // slice, which on a busy machine makes a fast decoder slow.
            let delay = c.delay_us.load(Ordering::SeqCst);
            if delay > 0 {
                std::thread::sleep(Duration::from_micros(delay));
            }
            let n = self.next;
            self.next += 1;
            self.decoded += 1;
            c.decoded.fetch_add(1, Ordering::SeqCst);
            c.live.fetch_add(1, Ordering::SeqCst);
            Ok(Some(VideoFrame {
                stream: 0,
                pts: RATE.time_of_frame(n),
                duration: Some(RATE.frame_duration()),
                width: self.id,
                height: 1,
                visible: Rect {
                    x: n as u32,
                    y: 0,
                    width: self.id,
                    height: 1,
                },
                layout: PixelLayout {
                    format: "test".into(),
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Cs420,
                    planar: true,
                    alpha: false,
                },
                color: ColorTags::UNKNOWN,
                data: FrameData::Cpu(Arc::new(Planes(c.live.clone()))),
            }))
        }
    }

    impl MediaProvider for Files {
        fn name(&self) -> &'static str {
            "files"
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, _: &Path) -> Result<SourceDescription, MediaError> {
            Err(MediaError::Unsupported("no probing".into()))
        }
        fn open_video(
            &self,
            path: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            self.counts.opens.fetch_add(1, Ordering::SeqCst);
            let open_ms = self.counts.open_ms.load(Ordering::SeqCst);
            if open_ms > 0 {
                std::thread::sleep(Duration::from_millis(open_ms));
            }
            self.counts.sessions.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Session {
                info: VideoSessionInfo {
                    provider: "files",
                    decoder: "fake".into(),
                    path: DecodePath::Software { threads: 1 },
                    fallback_reason: None,
                },
                id: source_id(path),
                alt: path.extension().is_some_and(|e| e == "alt"),
                next: 0,
                frames: self.frames,
                counts: self.counts.clone(),
                target: None,
                decoded: 0,
            }))
        }
        fn open_audio(
            &self,
            _: &Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            Err(MediaError::Unsupported("no audio".into()))
        }
    }

    /// What the viewer showed: (source, source frame), or `None` for a gap.
    #[derive(Default)]
    struct Screen {
        shown: Mutex<Vec<Option<(u32, i64)>>>,
        changed: Condvar,
        /// The output encoding of the last frame.
        output: Mutex<Option<OutputEncoding>>,
        /// Quality requests: (quality, redraw).
        quality: Mutex<Vec<(PreviewQuality, bool)>>,
        /// The sink renders at reduced quality.
        scales: bool,
    }

    struct Sink(Arc<Screen>);

    impl VideoSink for Sink {
        fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<SinkPresent, String> {
            *self.0.output.lock().unwrap() = Some(look.output);
            self.0
                .shown
                .lock()
                .unwrap()
                .push(Some((frame.width, i64::from(frame.visible.x))));
            self.0.changed.notify_all();
            Ok(SinkPresent::default())
        }
        fn show_gap(&self) -> Result<SinkPresent, String> {
            self.0.shown.lock().unwrap().push(None);
            self.0.changed.notify_all();
            Ok(SinkPresent::default())
        }
        fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
            self.0.quality.lock().unwrap().push((quality, redraw));
            self.0.scales
        }
    }

    impl Screen {
        fn shown(&self) -> Vec<Option<(u32, i64)>> {
            self.shown.lock().unwrap().clone()
        }

        /// Waits up to five seconds for `done` to hold for what was shown.
        fn wait(&self, done: impl Fn(&[Option<(u32, i64)>]) -> bool) -> Vec<Option<(u32, i64)>> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut shown = self.shown.lock().unwrap();
            while !done(&shown) {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "timed out; shown so far: {:?}", *shown);
                shown = self.changed.wait_timeout(shown, left).unwrap().0;
            }
            shown.clone()
        }
    }

    /// Resolves media to files by name.
    #[derive(Debug)]
    struct Names(Vec<(MediaId, &'static str)>);

    impl SourceResolver for Names {
        fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            let (_, name) = self.0.iter().find(|(m, _)| *m == media)?;
            (*name != "offline.mov").then(|| source(Path::new(name)))
        }
        fn original(&self, media: MediaId) -> Option<ResolvedSource> {
            self.preview(media, PreviewCeiling::ProxyAtViewerSize)
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            None
        }
        fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
            AudioSource::from_pictures(self, media, original)
        }
    }

    /// One video track of `(file, frames)` clips, each from its file's start.
    fn timeline(clips: &[(&'static str, i64)]) -> (Arc<Sequence>, Arc<dyn SourceResolver>) {
        let (seq, names) = timeline_in(clips, &[]);
        (seq, Arc::new(names))
    }

    /// [`timeline`] with `(clip index, operation)` pairs added, and the resolver unwrapped.
    /// Every file in `clips` gets its own media, in order, so two timelines built from lists
    /// with the same files in the same order share media ids.
    fn timeline_in(
        clips: &[(&'static str, i64)],
        operations: &[(usize, fc_timeline::Operation)],
    ) -> (Arc<Sequence>, Names) {
        let mut p = Project::new();
        let seq = p.add_sequence("t", RATE);
        let v = p
            .apply(
                seq,
                Edit::AddTrack {
                    kind: TrackKind::Video,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        let mut names: Vec<(MediaId, &'static str)> = Vec::new();
        for &(name, frames) in clips {
            let media = match names.iter().find(|(_, n)| *n == name) {
                Some(&(m, _)) => m,
                None => {
                    let m = p.add_media(name);
                    names.push((m, name));
                    m
                }
            };
            let clip = NewClip::new(media, Time::ZERO, RATE.time_of_frame(frames));
            p.apply(
                seq,
                Edit::Append {
                    tracks: vec![v],
                    clip,
                },
            )
            .unwrap();
        }
        for (i, op) in operations {
            let id = p
                .sequence(seq)
                .unwrap()
                .tracks_of(TrackKind::Video)
                .next()
                .unwrap()
                .clips()[*i]
                .id;
            p.apply(
                seq,
                Edit::SetOperations {
                    clip: id,
                    operations: vec![op.clone()],
                },
            )
            .unwrap();
        }
        (Arc::new(p.sequence(seq).unwrap().clone()), Names(names))
    }

    struct Rig {
        engine: Engine,
        screen: Arc<Screen>,
        counts: Arc<Counts>,
    }

    fn profile() -> PowerProfile {
        fc_power::decide(
            &PowerObservation::DESKTOP,
            UserOverride::AlwaysPluggedIn,
            MachineInfo {
                physical_cores: 4,
                logical_cpus: 8,
            },
        )
    }

    fn rig_on(screen: Screen, decode_delay: Duration, config: EngineConfig) -> Rig {
        let counts = Arc::new(Counts::default());
        counts.set_delay(decode_delay);
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Files {
            counts: counts.clone(),
            frames: 100_000,
        }));
        let screen = Arc::new(screen);
        let config = EngineConfig {
            audio: false,
            ..config
        };
        let engine = Engine::new(Arc::new(Sink(screen.clone())), providers, profile(), config);
        Rig {
            engine,
            screen,
            counts,
        }
    }

    fn rig_with(decode_delay: Duration, config: EngineConfig) -> Rig {
        rig_on(Screen::default(), decode_delay, config)
    }

    fn rig() -> Rig {
        rig_with(Duration::ZERO, EngineConfig::default())
    }

    fn wait_for_state(engine: &Engine, state: PlaybackState) {
        wait_until("state", || engine.state() == state);
    }

    /// Waits up to five seconds for `done`.
    fn wait_until(what: &str, done: impl Fn() -> bool) {
        wait_long(what, Duration::from_secs(5), done);
    }

    fn wait_long(what: &str, limit: Duration, done: impl Fn() -> bool) {
        let deadline = Instant::now() + limit;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    #[test]
    fn paused_seeks_show_exactly_the_requested_frame() {
        let r = rig();
        let positions = Arc::new(Mutex::new(Vec::new()));
        let p = positions.clone();
        r.engine
            .on_position(move |t, s| p.lock().unwrap().push((t, s)));
        let (seq, resolver) = timeline(&[("a.mov", 600)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine
            .seek(RATE.time_of_frame(42) + RATE.frame_duration().scale(Rational::new(1, 2)));
        let shown = r.screen.wait(|s| s.len() == 2);
        assert_eq!(shown, vec![Some((1, 0)), Some((1, 42))]);
        assert_eq!(r.engine.position(), RATE.time_of_frame(42));
        assert_eq!(r.engine.state(), PlaybackState::Paused);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.screen.shown().len(), 2, "nothing more while paused");
        let positions = positions.lock().unwrap();
        assert_eq!(
            positions.last(),
            Some(&(RATE.time_of_frame(42), PlaybackState::Paused))
        );
        // Stills are not playback: the trace stays empty.
        assert_eq!(r.engine.trace_summary().frames, 0);
    }

    /// Waits for request `id` to reach the screen and returns it.
    fn shown_request(engine: &Engine, id: u64) -> Interaction {
        wait_until("the request on screen", || {
            engine.interaction(id).is_some_and(|i| i.shown_ms.is_some())
        });
        engine.interaction(id).unwrap()
    }

    #[test]
    fn seeks_are_traced_from_request_to_screen() {
        let r = rig_with(Duration::from_millis(2), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.reset_interactions();
        let ms = |f: i64| RATE.time_of_frame(f).as_secs_f64() * 1000.0;

        r.engine.seek(RATE.time_of_frame(42));
        let first = r.engine.last_interaction().unwrap();
        let i = shown_request(&r.engine, first.id);
        assert_eq!((i.index, i.fate, i.exact), (42, Fate::Shown, Some(true)));
        assert_eq!(&*i.source, "a.mov");
        assert_eq!((i.pts_ms, i.next_pts_ms), (Some(ms(42)), Some(ms(43))));
        assert_eq!(i.target_ms, Some(ms(42)));
        assert_eq!(i.decoder, DecoderUse::Reused);
        // Less than two seconds ahead: decoded through, no seek.
        assert_eq!(i.seeks, 0);
        assert!(i.frames >= 40, "{i:?}");
        let (start, decoded, shown) = (
            i.start_ms.unwrap(),
            i.decoded_ms.unwrap(),
            i.shown_ms.unwrap(),
        );
        assert!(i.submit_ms <= start && start <= decoded && decoded <= shown);

        // Two seeks in a row: the first is usually replaced or discarded, the second shown
        // exactly.
        r.engine.seek(RATE.time_of_frame(4000));
        r.engine.seek(RATE.time_of_frame(3000));
        let last = r.engine.last_interaction().unwrap();
        let i = shown_request(&r.engine, last.id);
        assert_eq!((i.index, i.exact, i.seeks), (3000, Some(true), 1));
        std::thread::sleep(Duration::from_millis(50));
        let list = r.engine.interactions();
        assert_eq!(list.len(), 3);
        let s = crate::trace::summarize_interactions(&list);
        // The first may have been quick enough to show (a busy machine can pause this thread).
        assert_eq!(
            (s.shown + s.replaced + s.discarded + s.cancelled, s.inexact),
            (3, 0)
        );
        assert!(s.shown >= 2, "{s:?}");
        assert_eq!(r.screen.shown().last(), Some(&Some((1, 3000))));
    }

    /// Records the position reports.
    fn positions(engine: &Engine) -> Arc<Mutex<Vec<Time>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        engine.on_position(move |t, _| s.lock().unwrap().push(t));
        seen
    }

    /// The last request made.
    fn last_id(engine: &Engine) -> u64 {
        engine.last_interaction().unwrap().id
    }

    fn wait_started(engine: &Engine, id: u64) {
        wait_until("decoding to start", || {
            engine.interaction(id).is_some_and(|i| i.start_ms.is_some())
        });
    }

    #[test]
    fn a_seek_stops_the_decode_in_flight() {
        let r = rig_with(Duration::from_millis(3), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        let before = r.counts.decoded.load(Ordering::SeqCst);
        // 110 frames ahead: decoded through, a third of a second.
        r.engine.seek(RATE.time_of_frame(110));
        let slow = last_id(&r.engine);
        wait_started(&r.engine, slow);
        std::thread::sleep(Duration::from_millis(30));
        r.engine.seek(RATE.time_of_frame(4000));
        let i = shown_request(&r.engine, last_id(&r.engine));
        assert_eq!((i.index, i.exact), (4000, Some(true)));
        let s = r.engine.interaction(slow).unwrap();
        assert_eq!((s.fate, s.shown_ms), (Fate::Cancelled, None));
        assert!(s.cancelled_ms.is_some());
        let decoded = r.counts.decoded.load(Ordering::SeqCst) - before;
        assert!(
            decoded < 60,
            "stopped long before the 110th frame: {decoded}"
        );
        assert_eq!(r.screen.shown(), vec![Some((1, 0)), Some((1, 4000))]);
    }

    /// Four-second groups of pictures: a seek late in one decodes up to 239 hidden frames.
    fn long_gops() -> Rig {
        let r = rig_with(Duration::from_millis(3), EngineConfig::default());
        r.counts.gop.store(240, Ordering::SeqCst);
        r
    }

    #[test]
    fn a_newer_seek_stops_a_long_preroll() {
        let r = long_gops();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        let before = r.counts.decoded.load(Ordering::SeqCst);
        // From the keyframe at 4080: 120 hidden frames, a third of a second or more.
        r.engine.seek(RATE.time_of_frame(4200));
        let slow = last_id(&r.engine);
        wait_started(&r.engine, slow);
        std::thread::sleep(Duration::from_millis(40));
        r.engine.seek(RATE.time_of_frame(10));
        let i = shown_request(&r.engine, last_id(&r.engine));
        assert_eq!((i.index, i.exact), (10, Some(true)));
        // Frames 0 to 9 decoded and not returned, then 10 and the one after it.
        assert_eq!((i.frames, i.hidden), (12, 10), "{i:?}");
        assert_eq!(r.engine.interaction(slow).unwrap().fate, Fate::Cancelled);
        let decoded = r.counts.decoded.load(Ordering::SeqCst) - before;
        assert!(decoded < 100, "the preroll stopped early: {decoded}");
        assert_eq!(r.screen.shown(), vec![Some((1, 0)), Some((1, 10))]);
    }

    #[test]
    fn a_cancelled_preroll_goes_on_when_its_frame_is_wanted_again() {
        let r = long_gops();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq.clone(), resolver.clone());
        r.screen.wait(|s| s.len() == 1);
        let before = r.counts.decoded.load(Ordering::SeqCst);
        r.engine.seek(RATE.time_of_frame(4200));
        wait_started(&r.engine, last_id(&r.engine));
        std::thread::sleep(Duration::from_millis(40));
        // An edit: the frame under the playhead is decoded again from the start, and the
        // decoder's seek goes on from where the cancelled one stopped.
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.last() == Some(&Some((1, 4200))));
        let decoded = r.counts.decoded.load(Ordering::SeqCst) - before;
        // 120 hidden frames, the frame and the one after it: nothing decoded twice.
        assert_eq!(decoded, 122);
        assert_eq!(r.screen.shown(), vec![Some((1, 0)), Some((1, 4200))]);
    }

    #[test]
    fn dragging_shows_the_still_in_flight_on_the_way() {
        let r = rig_with(Duration::from_millis(3), EngineConfig::default());
        let reported = positions(&r.engine);
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine
            .scrub(RATE.time_of_frame(110), SeekIntent::Dragging);
        let first = last_id(&r.engine);
        wait_started(&r.engine, first);
        std::thread::sleep(Duration::from_millis(20));
        r.engine
            .scrub(RATE.time_of_frame(4000), SeekIntent::Dragging);
        // Decoded through from the preview's frame, a quarter of a second.
        r.engine
            .scrub(RATE.time_of_frame(200), SeekIntent::Dragging);
        let last = last_id(&r.engine);
        let i = shown_request(&r.engine, last);
        assert_eq!(
            (i.index, i.exact, i.intent),
            (200, Some(true), SeekIntent::Dragging)
        );
        // The first move's still was finished and shown on the way; the second was never
        // decoded.
        let f = r.engine.interaction(first).unwrap();
        assert_eq!((f.fate, f.exact), (Fate::Preview, Some(true)));
        let middle = r.engine.interaction(first + 1).unwrap();
        assert_eq!(middle.settled_fate(true), Fate::Replaced);
        assert_eq!(
            r.screen.shown(),
            vec![Some((1, 0)), Some((1, 110)), Some((1, 200))]
        );
        // The preview's position was never reported: the playhead was elsewhere.
        assert!(!reported.lock().unwrap().contains(&RATE.time_of_frame(110)));
        assert_eq!(r.engine.position(), RATE.time_of_frame(200));
    }

    #[test]
    fn settling_stops_preview_work_and_shows_the_frame_once() {
        let r = rig_with(Duration::from_millis(3), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine
            .scrub(RATE.time_of_frame(110), SeekIntent::Dragging);
        let first = last_id(&r.engine);
        wait_started(&r.engine, first);
        std::thread::sleep(Duration::from_millis(20));
        r.engine
            .scrub(RATE.time_of_frame(4000), SeekIntent::Dragging);
        // Released on the same frame: the earlier move's still is useless now.
        r.engine.scrub(RATE.time_of_frame(4000), SeekIntent::Settle);
        let settle = last_id(&r.engine);
        let i = shown_request(&r.engine, settle);
        assert_eq!((i.index, i.exact, i.fate), (4000, Some(true), Fate::Shown));
        assert_eq!(r.engine.interaction(first).unwrap().fate, Fate::Cancelled);
        let wanted = r.engine.interaction(settle - 1).unwrap();
        assert_eq!((wanted.fate, wanted.index), (Fate::Shown, 4000));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.screen.shown(), vec![Some((1, 0)), Some((1, 4000))]);
    }

    #[test]
    fn asking_again_for_the_frame_wanted_decodes_nothing_more() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.scrub(RATE.time_of_frame(50), SeekIntent::Dragging);
        r.screen.wait(|s| s.len() == 2);
        let decoded = r.counts.decoded.load(Ordering::SeqCst);
        for _ in 0..5 {
            r.engine.scrub(RATE.time_of_frame(50), SeekIntent::Dragging);
        }
        let half = RATE.frame_duration().scale(Rational::new(1, 2));
        r.engine
            .scrub(RATE.time_of_frame(50) + half, SeekIntent::Settle);
        let i = r.engine.interaction(last_id(&r.engine)).unwrap();
        assert_eq!(
            (i.fate, i.exact, i.latency_ms()),
            (Fate::Shown, Some(true), Some(0.0))
        );
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
        assert_eq!(r.screen.shown().len(), 2);
        // An exact seek is a refresh: drawn again.
        r.engine.seek(RATE.time_of_frame(50));
        r.screen.wait(|s| s.len() == 3);
    }

    /// A settle on the frame being drawn completes when the draw does, with its exactness,
    /// not at once as if the frame were already on screen.
    #[test]
    fn a_settle_during_the_draw_completes_with_it() {
        /// Draws take 150 ms, like a stalled GPU.
        struct Slow(Sink);
        impl VideoSink for Slow {
            fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<SinkPresent, String> {
                std::thread::sleep(Duration::from_millis(150));
                self.0.show(frame, look)
            }
            fn show_gap(&self) -> Result<SinkPresent, String> {
                self.0.show_gap()
            }
        }
        let screen = Arc::new(Screen::default());
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Files {
            counts: Arc::default(),
            frames: 100_000,
        }));
        let engine = Engine::new(
            Arc::new(Slow(Sink(screen.clone()))),
            providers,
            profile(),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        engine.set_timeline(seq, resolver);
        screen.wait(|s| s.len() == 1);
        engine.scrub(RATE.time_of_frame(3000), SeekIntent::Dragging);
        let moved = last_id(&engine);
        wait_until("the draw to start", || {
            engine
                .interaction(moved)
                .is_some_and(|i| i.decoded_ms.is_some())
        });
        std::thread::sleep(Duration::from_millis(30));
        engine.scrub(RATE.time_of_frame(3000), SeekIntent::Settle);
        let settle = last_id(&engine);
        let i = shown_request(&engine, settle);
        let drawn = engine.interaction(moved).unwrap().shown_ms.unwrap();
        assert_eq!((i.exact, i.shown_ms), (Some(true), Some(drawn)));
        assert!(i.latency_ms().unwrap() > 50.0, "{i:?}");
    }

    #[test]
    fn a_release_without_a_further_move_decodes_the_frame_once() {
        let r = rig_with(Duration::from_millis(3), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        let seeks = r.counts.seeks.load(Ordering::SeqCst);
        r.engine
            .scrub(RATE.time_of_frame(300), SeekIntent::Dragging);
        r.engine.scrub(RATE.time_of_frame(300), SeekIntent::Settle);
        let i = shown_request(&r.engine, last_id(&r.engine));
        assert_eq!((i.index, i.exact), (300, Some(true)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.screen.shown(), vec![Some((1, 0)), Some((1, 300))]);
        assert_eq!(r.counts.seeks.load(Ordering::SeqCst), seeks + 1);
    }

    #[test]
    fn playing_right_after_a_drag_starts_at_its_last_move() {
        let r = rig_with(Duration::from_millis(3), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine
            .scrub(RATE.time_of_frame(110), SeekIntent::Dragging);
        let first = last_id(&r.engine);
        wait_started(&r.engine, first);
        std::thread::sleep(Duration::from_millis(20));
        r.engine
            .scrub(RATE.time_of_frame(3000), SeekIntent::Dragging);
        r.engine.play();
        let shown = r.screen.wait(|s| s.len() >= 6);
        r.engine.pause();
        let frames: Vec<i64> = shown[1..].iter().map(|s| s.unwrap().1).collect();
        assert!(frames.iter().all(|&f| f >= 3000), "{frames:?}");
        assert!(frames.windows(2).all(|w| w[1] > w[0]), "{frames:?}");
        assert_eq!(r.engine.interaction(first).unwrap().fate, Fate::Cancelled);
    }

    #[test]
    fn scrubbing_while_hidden_draws_only_the_last_frame_once_seen() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.set_video_visible(false);
        let decoded = r.counts.decoded.load(Ordering::SeqCst);
        for f in [100, 2000, 3000] {
            r.engine.scrub(RATE.time_of_frame(f), SeekIntent::Dragging);
        }
        r.engine.scrub(RATE.time_of_frame(3000), SeekIntent::Settle);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
        assert_eq!(r.screen.shown().len(), 1);
        r.engine.set_video_visible(true);
        let shown = r.screen.wait(|s| s.len() == 2);
        assert_eq!(shown[1], Some((1, 3000)));
        let i = shown_request(&r.engine, last_id(&r.engine));
        assert_eq!((i.index, i.exact), (3000, Some(true)));
    }

    #[test]
    fn scrubbing_opens_no_decoder_ahead() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 120), ("b.mov", 120), ("c.mov", 120)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        for f in (10..=110).step_by(10) {
            r.engine.scrub(RATE.time_of_frame(f), SeekIntent::Dragging);
            std::thread::sleep(Duration::from_millis(2));
        }
        r.engine.scrub(RATE.time_of_frame(110), SeekIntent::Settle);
        shown_request(&r.engine, last_id(&r.engine));
        std::thread::sleep(Duration::from_millis(100));
        // Only the file under the playhead: nothing is prepared for cuts while paused.
        assert_eq!(r.counts.opens.load(Ordering::SeqCst), 1);
        r.engine
            .scrub(RATE.time_of_frame(130), SeekIntent::Dragging);
        let i = shown_request(&r.engine, last_id(&r.engine));
        assert_eq!((i.index, i.decoder), (130, DecoderUse::Opened));
        assert_eq!(r.counts.opens.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_seek_while_waiting_for_the_opener_answers_at_once() {
        let r = rig_with(
            Duration::ZERO,
            EngineConfig {
                prewarm: Duration::from_millis(400),
                ..EngineConfig::default()
            },
        );
        let (seq, resolver) = timeline(&[("a.mov", 30), ("b.alt", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        // Opening `b.alt` (prepared ahead of its cut, half a second in) takes 1.5 s, so the
        // decode thread waits for the opener at the cut.
        r.counts.open_ms.store(1500, Ordering::SeqCst);
        r.engine.play();
        wait_until("the opener to open b", || {
            r.counts.opens.load(Ordering::SeqCst) == 2
        });
        std::thread::sleep(Duration::from_millis(300));
        r.engine.pause();
        let asked = Instant::now();
        r.engine.seek(RATE.time_of_frame(10));
        let i = shown_request(&r.engine, last_id(&r.engine));
        assert_eq!((i.index, i.exact), (10, Some(true)));
        assert!(
            asked.elapsed() < Duration::from_millis(700),
            "waited {:?} for the opener",
            asked.elapsed()
        );
    }

    #[test]
    fn frames_are_encoded_for_the_viewer_unless_configured_otherwise() {
        let (seq, resolver) = timeline(&[("a.mov", 10)]);
        let r = rig();
        r.engine.set_timeline(seq.clone(), resolver.clone());
        r.screen.wait(|s| s.len() == 1);
        assert_eq!(
            *r.screen.output.lock().unwrap(),
            Some(OutputEncoding::Rec709OnSrgbDisplay)
        );
        let r = rig_with(
            Duration::ZERO,
            EngineConfig {
                output: OutputEncoding::Rec709,
                ..EngineConfig::default()
            },
        );
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        assert_eq!(
            *r.screen.output.lock().unwrap(),
            Some(OutputEncoding::Rec709)
        );
    }

    #[test]
    fn plays_every_frame_in_order_then_stops_on_the_last() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 30)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        let started = Instant::now();
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        // The last picture stays up to the end of the sequence (half a second), so the sound
        // under it plays out; it doesn't stop at the start of the last frame.
        let played = started.elapsed();
        assert!(
            played >= Duration::from_millis(495),
            "stopped after {played:?}"
        );
        let shown = r.screen.shown();
        let frames: Vec<i64> = shown.iter().map(|s| s.expect("a frame").1).collect();
        // The still, then playback from the frame after it: never the same frame twice.
        assert_eq!(frames[0], 0);
        assert!(frames.windows(2).all(|w| w[1] > w[0]), "{frames:?}");
        assert_eq!(frames.last(), Some(&29));
        assert_eq!(r.engine.position(), RATE.time_of_frame(29));
        let summary = r.engine.trace_summary();
        assert_eq!(summary.frames + summary.dropped, 29);
        assert_eq!(summary.underflows, 0);
        // Playing again at the end starts over from the first frame.
        r.engine.play();
        r.screen.wait(|s| s.len() > shown.len());
        assert_eq!(r.screen.shown()[shown.len()], Some((1, 0)));
        r.engine.pause();
    }

    #[test]
    fn resuming_continues_after_the_frame_on_screen() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 600)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 6);
        r.engine.pause();
        std::thread::sleep(Duration::from_millis(30));
        let shown = r.screen.shown();
        let on_screen = shown.last().unwrap().unwrap().1;
        assert_eq!(r.engine.position(), RATE.time_of_frame(on_screen));
        r.engine.play();
        let after = r.screen.wait(|s| s.len() > shown.len());
        r.engine.pause();
        assert_eq!(after[shown.len()].unwrap().1, on_screen + 1);
    }

    #[test]
    fn pausing_releases_decoded_frames() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 10);
        assert!(
            r.counts.live.load(Ordering::SeqCst) > 3,
            "a queue builds up while playing"
        );
        r.engine.pause();
        std::thread::sleep(Duration::from_millis(50));
        // Only the decoder's current and next frames stay.
        assert!(
            r.counts.live.load(Ordering::SeqCst) <= 2,
            "{} frames alive",
            r.counts.live.load(Ordering::SeqCst)
        );
        drop(r.engine);
        assert_eq!(
            r.counts.live.load(Ordering::SeqCst),
            0,
            "dropping the engine frees every frame"
        );
    }

    #[test]
    fn seeking_while_playing_continues_from_the_target() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 4);
        r.engine.seek(RATE.time_of_frame(3000));
        let before = r.screen.shown().len();
        let shown = r.screen.wait(|s| s.len() >= before + 6);
        r.engine.pause();
        let last: Vec<i64> = shown[before + 1..].iter().map(|s| s.unwrap().1).collect();
        assert!(last.iter().all(|&f| (3000..3100).contains(&f)), "{last:?}");
        assert!(last.windows(2).all(|w| w[1] > w[0]));
        assert_eq!(r.engine.trace_summary().hitches, 0, "a seek is not a hitch");
    }

    #[test]
    fn cuts_show_the_right_source_and_reuse_idle_decoders() {
        let r = rig_with(
            Duration::ZERO,
            EngineConfig {
                prewarm: Duration::from_millis(150),
                ..EngineConfig::default()
            },
        );
        let clips = [
            ("a.mov", 15),
            ("b.mov", 15),
            ("c.mov", 15),
            ("d.mov", 15),
            ("e.alt", 15),
            ("f.mov", 15),
        ];
        let (seq, resolver) = timeline(&clips);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        let shown = r.screen.shown();
        // Every frame shows the clip under it, at the right source frame.
        let mut last = -1;
        for s in &shown[1..] {
            let (source, frame) = s.expect("no gaps");
            let index = (source as i64 - 1) * 15 + frame;
            assert!(frame < 15 && index > last, "{shown:?}");
            last = index;
        }
        assert_eq!(last, 89);
        // The first two clips need decoders; later cuts recycle idle ones of the same format
        // (the `.alt` clip has another format and gets its own).
        let opens = r.counts.opens.load(Ordering::SeqCst);
        assert!(
            r.counts.switches.load(Ordering::SeqCst) >= 2,
            "switches: {}",
            r.counts.switches.load(Ordering::SeqCst)
        );
        assert!(opens <= 4, "opens: {opens}");
    }

    #[test]
    fn offline_clips_show_gaps_with_an_error() {
        let r = rig();
        let (seq, resolver) = timeline(&[("offline.mov", 10), ("a.mov", 10)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        let shown = r.screen.shown();
        assert_eq!(shown[0], None);
        assert!(shown.iter().any(|s| s.is_some()));
        let events = r.engine.trace_events();
        assert!(
            events
                .iter()
                .any(|e| e.error.as_deref().is_some_and(|m| m.contains("offline")))
        );
    }

    #[test]
    fn a_failing_decoder_is_reopened_once_per_seek() {
        let r = rig();
        let (seq, resolver) = timeline(&[("bad.mov", 600)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        let opens = r.counts.opens.load(Ordering::SeqCst);
        r.engine.seek(RATE.time_of_frame(FAIL_AT));
        r.screen.wait(|s| s.len() == 2);
        assert_eq!(r.screen.shown()[1], None, "the failed frame shows as a gap");
        assert_eq!(
            r.counts.opens.load(Ordering::SeqCst),
            opens + 1,
            "one reopen at the failed time, then it rests"
        );
        // The next seek may try again; a good frame decodes on a fresh decoder.
        r.engine.seek(RATE.time_of_frame(FAIL_AT + 1));
        r.screen.wait(|s| s.len() == 3);
        assert_eq!(r.screen.shown()[2], Some((99, FAIL_AT + 1)));
    }

    #[test]
    fn slow_decoding_counts_underflows_once_per_frame() {
        // Decoding takes about three frame intervals.
        let r = rig_with(Duration::from_millis(50), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 20)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        let s = r.engine.trace_summary();
        assert!(s.underflows > 0 && s.late_frames > 0, "{s:?}");
        assert!(s.underflows <= 19, "{s:?}");
    }

    #[test]
    fn dropping_a_playing_engine_joins_promptly() {
        let r = rig_with(Duration::from_millis(5), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 6000), ("b.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 3);
        let start = Instant::now();
        drop(r.engine);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(r.counts.live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_edit_while_paused_redraws_the_frame_under_the_playhead() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 60)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.seek(RATE.time_of_frame(20));
        r.screen.wait(|s| s.last() == Some(&Some((1, 20))));
        let (seq, resolver) = timeline(&[("b.mov", 60)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.last() == Some(&Some((2, 20))));
        // Shorter than the playhead: the last frame.
        let (seq, resolver) = timeline(&[("c.mov", 10)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.last() == Some(&Some((3, 9))));
        assert_eq!(r.engine.position(), RATE.time_of_frame(9));
    }

    fn grade(exposure: f64) -> fc_timeline::Operation {
        GradeParams {
            exposure,
            ..GradeParams::default()
        }
        .to_operation(1)
    }

    #[test]
    fn same_picture_ignores_clip_identity_but_not_content() {
        let clips = [("a.mov", 60), ("b.mov", 60)];
        let (seq, _) = timeline_in(&clips, &[]);
        // Rebuilt from scratch: new clip ids, same pictures.
        let (again, _) = timeline_in(&clips, &[]);
        assert!((0..120).all(|i| same_picture(&seq, &again, i)));
        // A grade on the second clip changes only its frames.
        let (graded, _) = timeline_in(&clips, &[(1, grade(1.0))]);
        assert!((0..60).all(|i| same_picture(&seq, &graded, i)));
        assert!((60..120).all(|i| !same_picture(&seq, &graded, i)));
        // A shorter first clip moves the second one earlier: frames from the cut on differ,
        // and past the new end there is nothing.
        let (trimmed, _) = timeline_in(&[("a.mov", 50), ("b.mov", 60)], &[]);
        assert!((0..50).all(|i| same_picture(&seq, &trimmed, i)));
        assert!((50..120).all(|i| !same_picture(&seq, &trimmed, i)));
        assert!(same_picture(&seq, &trimmed, 130), "a gap in both");
    }

    #[test]
    fn hidden_video_decodes_and_draws_nothing_while_the_clock_runs() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 10);
        r.engine.set_video_visible(false);
        assert!(!r.engine.video_visible());
        // A decode already under way may still finish.
        std::thread::sleep(Duration::from_millis(30));
        let shown = r.screen.shown().len();
        let decoded = r.counts.decoded.load(Ordering::SeqCst);
        let before = r.engine.position();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(r.screen.shown().len(), shown, "nothing drawn while hidden");
        assert_eq!(
            r.counts.decoded.load(Ordering::SeqCst),
            decoded,
            "nothing decoded"
        );
        assert!(
            r.counts.live.load(Ordering::SeqCst) <= 2,
            "queued frames released"
        );
        assert_eq!(r.engine.state(), PlaybackState::Playing);
        let moved = r.engine.position() - before;
        assert!(
            moved >= RATE.time_of_frame(9),
            "the clock runs on: {moved:?}"
        );

        // Seen again: playback resumes at the clock's frame, which is drawn first.
        let at = RATE.frame_at(r.engine.position(), Rounding::Down);
        r.engine.set_video_visible(true);
        let after = r.screen.wait(|s| s.len() >= shown + 10);
        r.engine.pause();
        let first = after[shown].expect("a frame").1;
        assert!(
            (at..at + 4).contains(&first),
            "resumed at {first}, clock at {at}"
        );
        let frames: Vec<i64> = after[shown..].iter().map(|s| s.unwrap().1).collect();
        assert!(frames.windows(2).all(|w| w[1] > w[0]), "{frames:?}");
        let events = r.engine.trace_events();
        let resumed = events.iter().find(|e| e.index == first).expect("traced");
        // A new run: neither a hitch nor (by the same check) an underflow. Later frames may miss
        // on a loaded machine; that isn't what this checks.
        assert!(resumed.starts_run, "the hidden stretch is not a hitch");
        // Names are shared between frames, not copied.
        assert!(Arc::ptr_eq(&events[1].source, &events[2].source));
        assert!(Arc::ptr_eq(&events[1].decode_path, &events[2].decode_path));
        assert!(Arc::ptr_eq(&events[1].profile, &events[2].profile));
    }

    #[test]
    fn seeks_while_hidden_draw_only_the_final_frame_once_seen() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 600)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.set_video_visible(false);
        let decoded = r.counts.decoded.load(Ordering::SeqCst);
        r.engine.seek(RATE.time_of_frame(42));
        r.engine.step(3);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.screen.shown().len(), 1);
        assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
        assert_eq!(r.engine.position(), RATE.time_of_frame(45));
        r.engine.set_video_visible(true);
        let shown = r.screen.wait(|s| s.len() == 2);
        assert_eq!(shown[1], Some((1, 45)));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(r.screen.shown().len(), 2, "exactly one frame");
        // Seen again with nothing changed: nothing to draw.
        r.engine.set_video_visible(false);
        r.engine.set_video_visible(true);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(r.screen.shown().len(), 2);
    }

    #[test]
    fn pausing_while_hidden_draws_the_frame_at_the_clock_once_seen() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 5);
        r.engine.set_video_visible(false);
        std::thread::sleep(Duration::from_millis(100));
        r.engine.pause();
        let at = r.engine.position();
        let shown = r.screen.shown().len();
        r.engine.set_video_visible(true);
        let after = r.screen.wait(|s| s.len() > shown);
        assert_eq!(after[shown], Some((1, RATE.frame_at(at, Rounding::Down))));
        assert_eq!(r.engine.position(), at);
    }

    #[test]
    fn playing_to_the_end_while_hidden_stops_on_the_last_frame() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 20)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.set_video_visible(false);
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        assert_eq!(r.engine.position(), RATE.time_of_frame(19));
        assert_eq!(r.screen.shown().len(), 1);
        r.engine.set_video_visible(true);
        let shown = r.screen.wait(|s| s.len() == 2);
        assert_eq!(shown[1], Some((1, 19)));
        // Playing again starts over.
        r.engine.play();
        r.screen.wait(|s| s.len() >= 3);
        assert_eq!(r.screen.shown()[2], Some((1, 0)));
        r.engine.pause();
    }

    #[test]
    fn a_new_timeline_closes_the_decoders_it_no_longer_uses() {
        let r = rig_with(
            Duration::ZERO,
            EngineConfig {
                prewarm: Duration::from_millis(150),
                ..EngineConfig::default()
            },
        );
        let (seq, resolver) = timeline(&[("a.mov", 15), ("b.mov", 15), ("c.alt", 15)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        assert!(r.counts.sessions.load(Ordering::SeqCst) >= 2);
        // Another timeline (its media id 1 is d.mov now): every old decoder closes, and one
        // opens for the frame under the playhead.
        let (seq, resolver) = timeline(&[("d.mov", 60)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.last() == Some(&Some((4, 44))));
        wait_until("one decoder", || {
            r.counts.sessions.load(Ordering::SeqCst) == 1
        });
        // The same timeline again keeps it.
        let opens = r.counts.opens.load(Ordering::SeqCst);
        let (seq, resolver) = timeline(&[("d.mov", 60)]);
        r.engine.set_timeline(seq, resolver);
        r.screen
            .wait(|s| s.len() >= 5 && s.last() == Some(&Some((4, 44))));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(r.counts.opens.load(Ordering::SeqCst), opens);
        assert_eq!(r.counts.sessions.load(Ordering::SeqCst), 1);

        // Closing the project: no timeline, no decoders, no frame held, a blank viewer.
        r.engine.clear();
        assert_eq!(r.engine.state(), PlaybackState::Empty);
        wait_until("no decoders", || {
            r.counts.sessions.load(Ordering::SeqCst) == 0
        });
        r.screen.wait(|s| s.last() == Some(&None));
        wait_until("no frames", || r.counts.live.load(Ordering::SeqCst) == 0);
        r.engine.play();
        r.engine.seek(Time::ZERO);
        assert_eq!(r.engine.state(), PlaybackState::Empty);
        // And a new timeline plays as usual.
        let (seq, resolver) = timeline(&[("a.mov", 60)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.last() == Some(&Some((1, 0))));
    }

    #[test]
    fn edits_away_from_the_playhead_keep_playing_without_a_restart() {
        let r = rig();
        let clips = [("a.mov", 6000), ("b.mov", 600)];
        let (seq, names) = timeline_in(&clips, &[]);
        let resolver: Arc<dyn SourceResolver> = Arc::new(names);
        r.engine.set_timeline(seq, resolver.clone());
        r.engine.play();
        r.screen.wait(|s| s.len() >= 30);
        let seeks = r.counts.seeks.load(Ordering::SeqCst);
        // A grade on the clip at the far end, twice.
        for exposure in [1.0, 2.0] {
            let (edited, _) = timeline_in(&clips, &[(1, grade(exposure))]);
            r.engine.set_timeline(edited, resolver.clone());
            let n = r.screen.shown().len();
            r.screen.wait(|s| s.len() >= n + 20);
        }
        r.engine.pause();
        assert_eq!(
            r.counts.seeks.load(Ordering::SeqCst),
            seeks,
            "the decoder went on without seeking back"
        );
        let events = r.engine.trace_events();
        assert_eq!(
            events.iter().filter(|e| e.starts_run).count(),
            1,
            "one continuous run"
        );
        assert!(
            events
                .windows(2)
                .all(|w| w[1].index == w[0].index + 1 + i64::from(w[1].dropped_before)),
            "no frame missing or repeated"
        );
    }

    #[test]
    fn an_edit_under_the_playhead_restarts_at_the_clock() {
        let r = rig();
        let clips = [("a.mov", 6000)];
        let (seq, names) = timeline_in(&clips, &[]);
        let resolver: Arc<dyn SourceResolver> = Arc::new(names);
        r.engine.set_timeline(seq, resolver.clone());
        r.engine.play();
        r.screen.wait(|s| s.len() >= 30);
        let at = RATE.frame_at(r.engine.position(), Rounding::Down);
        let (graded, _) = timeline_in(&clips, &[(0, grade(1.0))]);
        r.engine.set_timeline(graded, resolver);
        let n = r.screen.shown().len();
        let after = r.screen.wait(|s| s.len() >= n + 10);
        r.engine.pause();
        let events = r.engine.trace_events();
        assert_eq!(events.iter().filter(|e| e.starts_run).count(), 2);
        let restart = events.iter().rfind(|e| e.starts_run).unwrap();
        assert!(
            (at..at + 6).contains(&restart.index),
            "restarted at {} with the clock at {at}",
            restart.index
        );
        assert!(
            after[n..]
                .windows(2)
                .all(|w| w[1].unwrap().1 > w[0].unwrap().1)
        );
    }

    #[test]
    fn after_a_stall_the_decoder_skips_frames_it_would_only_drop() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 6000)]);
        // 400 ms stuck at source frame 40: longer than the 300 ms queue.
        r.counts.stall_at.store(40, Ordering::SeqCst);
        r.counts.stall_ms.store(400, Ordering::SeqCst);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen
            .wait(|s| s.last().and_then(|f| *f).is_some_and(|(_, n)| n >= 120));
        r.engine.pause();
        let s = r.engine.trace_summary();
        // About 24 frames went by during the stall beyond what the queue covered; the
        // decoder skipped most of them instead of decoding frames already late.
        assert!(s.skipped >= 5, "{s:?}");
        assert!(
            s.dropped - s.skipped <= 3,
            "late frames decoded anyway: {s:?}"
        );
        assert!(s.underflows >= 1, "{s:?}");
        let events = r.engine.trace_events();
        let jump = events
            .iter()
            .find(|e| e.skipped_before > 0)
            .expect("a skip");
        assert!(
            jump.late_ms < 1000.0 / 60.0,
            "the frame after the skip is on time: {jump:?}"
        );
        assert!(
            events
                .windows(2)
                .filter(|w| !w[1].starts_run)
                .all(|w| w[1].index == w[0].index + 1 + i64::from(w[1].dropped_before)),
            "dropped counts every frame not shown"
        );
    }

    fn healthy_changes(r: &Rig) -> Arc<Mutex<Vec<PlaybackHealth>>> {
        let changes = Arc::new(Mutex::new(Vec::new()));
        let c = changes.clone();
        r.engine.on_health(move |h| c.lock().unwrap().push(h));
        changes
    }

    #[test]
    fn at_risk_steps_quality_down_and_back_without_flapping() {
        let screen = Screen {
            scales: true,
            ..Screen::default()
        };
        let r = rig_on(screen, Duration::ZERO, EngineConfig::default());
        let changes = healthy_changes(&r);
        let (seq, resolver) = timeline(&[("a.mov", 100_000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 40);
        // On a loaded machine the start may stumble; count from a healthy stretch.
        wait_long("healthy", Duration::from_secs(8), || {
            r.engine.health() == PlaybackHealth::default()
        });
        r.engine.reset_trace();
        changes.lock().unwrap().clear();
        r.screen.quality.lock().unwrap().clear();

        // The decoder becomes slower than real time.
        r.counts.set_delay(Duration::from_millis(25));
        wait_until("at risk", || r.engine.health().at_risk);
        wait_until("reduced", || {
            r.engine.health().quality == PreviewQuality::Reduced
        });
        assert_eq!(
            r.screen.quality.lock().unwrap().first(),
            Some(&(PreviewQuality::Reduced, false))
        );
        // Fast again: once the queue has been full for a while, back to full quality.
        r.counts.set_delay(Duration::ZERO);
        wait_long("recovered", Duration::from_secs(8), || {
            r.engine.health() == PlaybackHealth::default()
        });
        assert_eq!(
            r.screen.quality.lock().unwrap().last(),
            Some(&(PreviewQuality::Full, false))
        );
        r.screen.wait(|s| s.len() >= 10);
        r.engine.pause();
        let changes = changes.lock().unwrap().clone();
        let entries = changes
            .iter()
            .scan(false, |was, h| {
                let entered = h.at_risk && !*was;
                *was = h.at_risk;
                Some(entered)
            })
            .filter(|&e| e)
            .count();
        assert_eq!(entries, 1, "no flapping: {changes:?}");
        let s = r.engine.trace_summary();
        assert_eq!(s.risk_entries, 1, "{s:?}");
        assert!(
            s.reduced_frames > 0 && s.at_risk_frames >= s.reduced_frames,
            "{s:?}"
        );
    }

    #[test]
    fn pausing_ends_the_risk_and_redraws_at_full_quality() {
        let screen = Screen {
            scales: true,
            ..Screen::default()
        };
        let r = rig_on(screen, Duration::ZERO, EngineConfig::default());
        let changes = healthy_changes(&r);
        let (seq, resolver) = timeline(&[("a.mov", 100_000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 40);
        r.counts.set_delay(Duration::from_millis(25));
        wait_until("reduced", || {
            r.engine.health().quality == PreviewQuality::Reduced
        });
        r.engine.pause();
        wait_until("full", || r.engine.health() == PlaybackHealth::default());
        assert_eq!(
            r.screen.quality.lock().unwrap().last(),
            Some(&(PreviewQuality::Full, true)),
            "the paused picture is drawn again at full quality"
        );
        assert_eq!(
            changes.lock().unwrap().last(),
            Some(&PlaybackHealth::default())
        );
    }

    #[test]
    fn a_sink_that_cannot_step_down_is_asked_once() {
        let r = rig();
        let (seq, resolver) = timeline(&[("a.mov", 100_000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 40);
        r.counts.set_delay(Duration::from_millis(25));
        wait_until("asked to step down", || {
            !r.screen.quality.lock().unwrap().is_empty()
        });
        // Still at risk for a while: not asked again.
        std::thread::sleep(Duration::from_millis(150));
        r.engine.pause();
        assert_eq!(
            *r.screen.quality.lock().unwrap(),
            vec![(PreviewQuality::Reduced, false)]
        );
        assert_eq!(r.engine.trace_summary().reduced_frames, 0);
    }

    #[test]
    fn no_step_down_when_configured_off() {
        let screen = Screen {
            scales: true,
            ..Screen::default()
        };
        let r = rig_on(
            screen,
            Duration::ZERO,
            EngineConfig {
                step_down: false,
                ..EngineConfig::default()
            },
        );
        let (seq, resolver) = timeline(&[("a.mov", 100_000)]);
        r.engine.set_timeline(seq, resolver);
        r.engine.play();
        r.screen.wait(|s| s.len() >= 40);
        r.counts.set_delay(Duration::from_millis(25));
        wait_until("at risk", || r.engine.health().at_risk);
        std::thread::sleep(Duration::from_millis(50));
        r.engine.pause();
        assert!(r.screen.quality.lock().unwrap().is_empty());
    }

    /// Resolves like [`Names`], but the first lookup of each media takes `delay`, like a
    /// resolver probing a file it hasn't seen.
    #[derive(Debug)]
    struct Probing {
        names: Names,
        delay: Duration,
        seen: Mutex<HashSet<MediaId>>,
        /// Lookups made on the engine's decode thread.
        on_decode_thread: AtomicUsize,
    }

    impl SourceResolver for Probing {
        fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource> {
            if std::thread::current().name() == Some("framecut-decode") {
                self.on_decode_thread.fetch_add(1, Ordering::SeqCst);
            }
            if self.seen.lock().unwrap().insert(media) {
                std::thread::sleep(self.delay);
            }
            self.names.preview(media, ceiling)
        }
        fn original(&self, media: MediaId) -> Option<ResolvedSource> {
            self.preview(media, PreviewCeiling::ProxyAtViewerSize)
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            None
        }
        fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
            AudioSource::from_pictures(self, media, original)
        }
    }

    #[test]
    fn a_slow_resolver_prepares_the_next_clip_without_stalling_playback() {
        let r = rig();
        let (seq, names) = timeline_in(&[("a.mov", 90), ("b.mov", 90), ("c.mov", 60)], &[]);
        let a = names.0[0].0;
        let probing = Arc::new(Probing {
            names,
            delay: Duration::from_millis(400),
            seen: Mutex::new(HashSet::from([a])),
            on_decode_thread: AtomicUsize::new(0),
        });
        r.engine.set_timeline(seq, probing.clone());
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        wait_long("the end", Duration::from_secs(8), || {
            r.engine.state() == PlaybackState::Paused
        });
        let s = r.engine.trace_summary();
        // b and c were probed for 400 ms each, longer than the 300 ms queue, on the opener
        // thread: playback never waited.
        assert_eq!((s.underflows, s.dropped, s.skipped), (0, 0, 0), "{s:?}");
        assert!(s.max_resolve_ms < 100.0, "{s:?}");
        let shown = r.screen.shown();
        assert_eq!(shown.last(), Some(&Some((3, 59))));
        assert!(
            shown.iter().any(|f| f.is_some_and(|(src, _)| src == 2)),
            "b was shown"
        );
        // Asked once per cut ahead, not once per frame.
        let opens = r.counts.opens.load(Ordering::SeqCst);
        assert!(opens <= 3, "opens: {opens}");
    }

    #[test]
    fn closing_while_the_next_clip_is_prepared_leaves_no_decoder_open() {
        let r = rig_with(
            Duration::ZERO,
            EngineConfig {
                prewarm: Duration::from_millis(300),
                ..EngineConfig::default()
            },
        );
        // c has another format, so a's idle decoder can't switch to it; c's media takes 400 ms
        // to resolve.
        let (seq, names) = timeline_in(&[("a.mov", 30), ("b.mov", 60), ("c.alt", 60)], &[]);
        let seen = HashSet::from([names.0[0].0, names.0[1].0]);
        let probing = Arc::new(Probing {
            names,
            delay: Duration::from_millis(400),
            seen: Mutex::new(seen),
            on_decode_thread: AtomicUsize::new(0),
        });
        r.engine.set_timeline(seq, probing);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        // b's frame 30 is on screen: c's request went out with a's idle decoder about 100 ms
        // ago and is still resolving.
        r.screen.wait(|s| {
            s.last()
                .and_then(|f| *f)
                .is_some_and(|(src, n)| src == 2 && n >= 30)
        });
        r.engine.clear();
        wait_until("every decoder closed", || {
            r.counts.sessions.load(Ordering::SeqCst) == 0
        });
        wait_until("no frames", || r.counts.live.load(Ordering::SeqCst) == 0);
    }

    #[test]
    fn a_cut_reached_while_its_media_resolves_opens_one_decoder() {
        let r = rig_with(
            Duration::ZERO,
            EngineConfig {
                prewarm: Duration::from_millis(150),
                ..EngineConfig::default()
            },
        );
        // b takes 400 ms to resolve: the decode thread reaches the cut first and opens it.
        let (seq, names) = timeline_in(&[("a.mov", 30), ("b.mov", 600)], &[]);
        let seen = HashSet::from([names.0[0].0]);
        let probing = Arc::new(Probing {
            names,
            delay: Duration::from_millis(400),
            seen: Mutex::new(seen),
            on_decode_thread: AtomicUsize::new(0),
        });
        r.engine.set_timeline(seq, probing);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        // A second into b: long after the opener's answer came.
        r.screen.wait(|s| {
            s.last()
                .and_then(|f| *f)
                .is_some_and(|(src, n)| src == 2 && n >= 60)
        });
        r.engine.pause();
        assert_eq!(r.counts.opens.load(Ordering::SeqCst), 2, "one per file");
        assert_eq!(r.counts.sessions.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_still_decoded_as_video_hides_waits_until_it_can_be_seen() {
        let r = rig_with(Duration::from_millis(100), EngineConfig::default());
        let (seq, resolver) = timeline(&[("a.mov", 600)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.seek(RATE.time_of_frame(2));
        // The decode is under way when the window is minimized.
        std::thread::sleep(Duration::from_millis(30));
        r.engine.set_video_visible(false);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(r.screen.shown().len(), 1, "nothing drawn while hidden");
        r.engine.set_video_visible(true);
        let shown = r.screen.wait(|s| s.len() == 2);
        assert_eq!(shown[1], Some((1, 2)));
    }

    #[test]
    fn slow_presents_never_hand_a_frame_over_more_than_max_lead_early() {
        /// A sink whose every present takes 20 ms.
        struct Slow(Sink);
        impl VideoSink for Slow {
            fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<SinkPresent, String> {
                std::thread::sleep(Duration::from_millis(20));
                self.0.show(frame, look)?;
                Ok(SinkPresent {
                    cpu_time: Duration::from_millis(20),
                    ..SinkPresent::default()
                })
            }
            fn show_gap(&self) -> Result<SinkPresent, String> {
                self.0.show_gap()
            }
        }
        let screen = Arc::new(Screen::default());
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Files {
            counts: Arc::default(),
            frames: 100_000,
        }));
        let engine = Engine::new(
            Arc::new(Slow(Sink(screen.clone()))),
            providers,
            profile(),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        // 24 fps: a quarter frame (10.4 ms) is more than a 120 Hz refresh.
        let mut p = Project::new();
        let media = p.add_media("a.mov");
        let s = p.add_sequence("t", FrameRate::FPS_24);
        let v = p
            .apply(
                s,
                Edit::AddTrack {
                    kind: TrackKind::Video,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        let clip = NewClip::new(media, Time::ZERO, Time::from_secs_int(10));
        p.apply(
            s,
            Edit::Append {
                tracks: vec![v],
                clip,
            },
        )
        .unwrap();
        let seq = Arc::new(p.sequence(s).unwrap().clone());
        engine.set_timeline(seq, Arc::new(Names(vec![(media, "a.mov")])));
        screen.wait(|s| s.len() == 1);
        engine.play();
        screen.wait(|s| s.len() >= 20);
        engine.pause();
        let events = engine.trace_events();
        let earliest = events.iter().map(|e| e.late_ms).fold(f64::MAX, f64::min);
        assert!(events.len() >= 15, "{} frames", events.len());
        assert!(
            earliest >= -(MAX_LEAD.as_secs_f64() * 1000.0),
            "handed over {:.1} ms early",
            -earliest
        );
        assert!(earliest < -2.0, "the lead still works: {earliest:.1} ms");
    }

    #[test]
    fn cutting_back_to_a_file_reuses_its_decoder() {
        let r = rig_with(
            Duration::ZERO,
            EngineConfig {
                prewarm: Duration::from_millis(150),
                ..EngineConfig::default()
            },
        );
        let (seq, resolver) = timeline(&[("a.mov", 20), ("b.mov", 20), ("a.mov", 20)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        let shown = r.screen.shown();
        assert_eq!(shown.last(), Some(&Some((1, 19))));
        assert!(shown.contains(&Some((2, 10))));
        // a's decoder waited idle through b and was positioned for the cut back, without
        // switching files or opening another.
        assert_eq!(r.counts.opens.load(Ordering::SeqCst), 2);
        assert_eq!(r.counts.switches.load(Ordering::SeqCst), 0);
        assert_eq!(r.engine.trace_summary().underflows, 0);
    }
}
