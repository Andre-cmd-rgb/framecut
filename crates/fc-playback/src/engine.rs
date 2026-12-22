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
    /// Runs on the decode thread between decoding a frame and publishing it.
    #[cfg(test)]
    publish_hook: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Shared {
    #[cfg(test)]
    fn before_publish(&self) {
        if let Some(hook) = &*self.publish_hook.lock().unwrap() {
            hook();
        }
    }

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
            #[cfg(test)]
            publish_hook: Mutex::new(None),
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
                if intent == SeekIntent::Settle {
                    // The drag is over: earlier moves' stills are useless now, the one being
                    // decoded and the ones waiting to be shown.
                    if preview_in_flight {
                        shared.cancel();
                    }
                    st.queue.retain(|q| !q.preview);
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
        {
            let mut st = self.shared.lock();
            st.shutdown = true;
            // The opener stops too: opening is a long call to wait for.
            st.new_run(&self.shared);
        }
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
        #[cfg(test)]
        shared.before_publish();
        let (cancelled, discarded) = {
            let mut st = shared.lock();
            // Under the lock: a control call that cancelled this frame a moment ago (a settle
            // on the frame wanted moves no epoch) must not see it published after.
            let cancelled = detail.cancelled || control.is_cancelled();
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
            let discarded = if cancelled || st.shutdown {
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
            };
            (cancelled, discarded)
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
    /// The still wanted while paused: reported.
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
    let (request, epoch, run) = (q.request, q.epoch, q.run);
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
    // A seek, pause or play came while it was drawn: the draw can't be recalled, but its
    // position isn't reported after theirs.
    let stale = match kind {
        Shown::Still => epoch != st.epoch,
        Shown::Playback => run != st.run || !st.playing,
        Shown::Preview => false,
    };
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
mod tests;
