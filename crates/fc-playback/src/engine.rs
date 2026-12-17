//! The engine's two threads and its public handle.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fc_core::{Rounding, Time};
use fc_media::{DecodePath, DecodePreferences, GpuDevice, HardwarePreference, ProviderRegistry, VideoFrame};
use fc_power::PowerProfile;
use fc_render::{OutputEncoding, RenderLook};
use fc_timeline::Sequence;

use crate::clock::{Clock, EngineClock};
use crate::cursor::Cursor;
use crate::grade::{GradeParams, LutCache};
use crate::resolve::SourceResolver;
use crate::trace::{Recorder, TraceEvent, TraceSummary};

/// What the platform viewer implements.
pub trait VideoSink: Send + Sync {
    /// The GPU device decoders should use so frames need no copy.
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    /// Draws `frame` and presents it as soon as possible (next vertical blank).
    fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<SinkPresent, String>;
    /// Shows an empty picture (a gap in the timeline).
    fn show_gap(&self) -> Result<SinkPresent, String>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SinkPresent {
    pub cpu_time: Duration,
    pub zero_copy: bool,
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
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig { ahead: Duration::from_millis(300), prewarm: Duration::from_millis(1500), audio: true }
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
    index: i64,
    content: Option<(VideoFrame, RenderLook)>,
    decode_ms: f64,
    source: String,
    proxy: bool,
    decode_path: String,
    error: Option<String>,
}

type PositionListener = Arc<dyn Fn(Time, PlaybackState) + Send + Sync>;

struct State {
    seq: Option<Arc<Sequence>>,
    resolver: Option<Arc<dyn SourceResolver>>,
    profile: PowerProfile,
    playing: bool,
    /// Frame on screen (or wanted on screen when paused).
    playhead: i64,
    epoch: u64,
    next_decode: i64,
    end: i64,
    /// Queue length for the current frame rate.
    frames_ahead: usize,
    queue: VecDeque<Queued>,
    still_pending: bool,
    shutdown: bool,
    trace: Recorder,
    listener: Option<PositionListener>,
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
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake_all(&self) {
        self.decode_cv.notify_all();
        self.present_cv.notify_all();
    }
}

/// Plays a timeline into a [`VideoSink`]. Dropping it stops both threads.
pub struct Engine {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").field("state", &self.state()).finish()
    }
}

fn frame_interval_ms(seq: &Sequence) -> f64 {
    seq.frame_rate().frame_duration().as_secs_f64() * 1000.0
}

impl Engine {
    pub fn new(
        sink: Arc<dyn VideoSink>,
        providers: ProviderRegistry,
        profile: PowerProfile,
        config: EngineConfig,
    ) -> Engine {
        let (feed, audio_thread) = if config.audio {
            let (f, h) = crate::audio::spawn(providers.clone());
            (Some(f), Some(h))
        } else {
            (None, None)
        };
        let clock = Arc::new(EngineClock::new(feed));
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                seq: None,
                resolver: None,
                profile,
                playing: false,
                playhead: 0,
                epoch: 0,
                next_decode: 0,
                end: 0,
                frames_ahead: 3,
                queue: VecDeque::new(),
                still_pending: false,
                shutdown: false,
                trace: Recorder::new(1000.0 / 24.0),
                listener: None,
            }),
            decode_cv: Condvar::new(),
            present_cv: Condvar::new(),
            clock,
            sink,
            providers,
            luts: LutCache::default(),
            config,
        });
        let d = Arc::clone(&shared);
        let p = Arc::clone(&shared);
        let mut threads = vec![
            std::thread::Builder::new().name("framecut-decode".into()).spawn(move || decode_loop(d)).expect("spawn"),
            std::thread::Builder::new().name("framecut-present".into()).spawn(move || present_loop(p)).expect("spawn"),
        ];
        threads.extend(audio_thread);
        Engine { shared, threads }
    }

    /// Sets or replaces the timeline (after every edit). The frame under the playhead is
    /// redrawn; playback continues if it was playing.
    pub fn set_timeline(&self, seq: Arc<Sequence>, resolver: Arc<dyn SourceResolver>) {
        let mut st = self.shared.lock();
        let rate = seq.frame_rate();
        st.end = rate.frame_at(seq.duration(), Rounding::Up);
        st.frames_ahead = ((self.shared.config.ahead.as_secs_f64() * rate.as_f64()).ceil() as usize).max(3);
        if st.seq.as_ref().is_none_or(|s| s.frame_rate() != rate) {
            st.trace = Recorder::new(frame_interval_ms(&seq));
        }
        self.shared.clock.set_timeline(&seq, &resolver);
        st.seq = Some(seq);
        st.resolver = Some(resolver);
        let from = if st.playing { rate.frame_at(self.shared.clock.now(), Rounding::Down) } else { st.playhead };
        let last = (st.end - 1).max(0);
        Self::restart_from(&mut st, from.clamp(0, last));
        drop(st);
        self.shared.wake_all();
    }

    fn restart_from(st: &mut State, index: i64) {
        st.epoch += 1;
        st.queue.clear();
        st.playhead = index;
        st.next_decode = index;
        st.still_pending = !st.playing;
    }

    pub fn play(&self) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        if st.playing {
            return;
        }
        if st.playhead >= st.end - 1 {
            Self::restart_from(&mut st, 0);
        }
        st.playing = true;
        st.still_pending = false;
        // Resume from the frame after the one on screen.
        if st.queue.front().is_none_or(|q| q.index != st.playhead) {
            let from = st.playhead;
            Self::restart_from(&mut st, from);
            st.still_pending = false;
        }
        self.shared.clock.start(seq.frame_rate().time_of_frame(st.playhead));
        drop(st);
        self.shared.wake_all();
    }

    pub fn pause(&self) {
        let mut st = self.shared.lock();
        if !st.playing {
            return;
        }
        st.playing = false;
        self.shared.clock.stop();
        // Keep what's on screen; stop decoding ahead and release queued surfaces.
        st.epoch += 1;
        st.queue.clear();
        st.next_decode = st.playhead + 1;
        let listener = st.listener.clone();
        let (time, state) = (Self::time_of(&st, st.playhead), PlaybackState::Paused);
        drop(st);
        self.shared.wake_all();
        if let Some(l) = listener {
            l(time, state);
        }
    }

    pub fn toggle(&self) {
        if self.state() == PlaybackState::Playing { self.pause() } else { self.play() }
    }

    /// Moves to the frame at `time` (snapped down to the frame grid).
    pub fn seek(&self, time: Time) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        let index = seq.frame_rate().frame_at(time, Rounding::Down).clamp(0, (st.end - 1).max(0));
        Self::restart_from(&mut st, index);
        if st.playing {
            self.shared.clock.set(seq.frame_rate().time_of_frame(index));
        }
        drop(st);
        self.shared.wake_all();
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

    /// The timeline time on screen.
    pub fn position(&self) -> Time {
        let st = self.shared.lock();
        Self::time_of(&st, st.playhead)
    }

    fn time_of(st: &State, index: i64) -> Time {
        st.seq.as_ref().map_or(Time::ZERO, |s| s.frame_rate().time_of_frame(index.max(0)))
    }

    /// Applies at the next decoder session and the next resolved clip.
    pub fn set_profile(&self, profile: PowerProfile) {
        self.shared.lock().profile = profile;
    }

    /// Called from the present thread after every presented frame and on pause. Keep it
    /// cheap; the UI should throttle its own redraws.
    pub fn on_position(&self, listener: impl Fn(Time, PlaybackState) + Send + Sync + 'static) {
        self.shared.lock().listener = Some(Arc::new(listener));
    }

    pub fn trace_summary(&self) -> TraceSummary {
        self.shared.lock().trace.summary()
    }

    pub fn trace_events(&self) -> Vec<TraceEvent> {
        self.shared.lock().trace.events.clone()
    }

    pub fn reset_trace(&self) {
        let mut st = self.shared.lock();
        let interval = st.seq.as_deref().map_or(1000.0 / 24.0, frame_interval_ms);
        st.trace = Recorder::new(interval);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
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

struct Cursors<'a> {
    list: Vec<(Cursor, u64)>,
    tick: u64,
    /// Requests to the opener thread.
    opener: std::sync::mpsc::Sender<OpenRequest>,
    pending: std::collections::HashSet<PathBuf>,
    ready: &'a Mutex<Vec<Cursor>>,
}

/// Opens a decoder off the decode thread, positioned at `at`.
struct OpenRequest {
    path: PathBuf,
    stream: u32,
    prefs: DecodePreferences,
    at: Time,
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
    /// Switches the least recently used cursor (never the only or the newest one, which the
    /// current clip is using) to `path`, keeping its decoder. Returns its index.
    fn switch_idle(&mut self, path: &PathBuf, stream: u32) -> Option<usize> {
        if self.list.len() < 2 {
            return None;
        }
        let newest = self.list.iter().map(|(_, t)| *t).max()?;
        let mut idle: Vec<usize> = (0..self.list.len()).filter(|&i| self.list[i].1 != newest).collect();
        idle.sort_by_key(|&i| self.list[i].1);
        for i in idle {
            if let Ok(true) = self.list[i].0.switch(path, stream) {
                self.list[i].1 = self.tick;
                return Some(i);
            }
        }
        None
    }

    fn add(&mut self, cursor: Cursor) -> &mut Cursor {
        if self.list.len() >= MAX_CURSORS {
            let oldest = self.list.iter().enumerate().min_by_key(|(_, (_, t))| *t).map(|(i, _)| i).unwrap();
            self.list.swap_remove(oldest);
        }
        self.list.push((cursor, self.tick));
        &mut self.list.last_mut().unwrap().0
    }

    fn get(
        &mut self,
        shared: &Shared,
        path: &PathBuf,
        stream: u32,
        profile: &PowerProfile,
    ) -> Result<&mut Cursor, String> {
        self.tick += 1;
        if let Some(i) = self.list.iter().position(|(c, _)| &c.path == path) {
            self.list[i].1 = self.tick;
            return Ok(&mut self.list[i].0);
        }
        // Prepared by the opener thread?
        let prepared = {
            let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
            ready.iter().position(|c| &c.path == path).map(|i| ready.swap_remove(i))
        };
        self.pending.remove(path);
        if let Some(cursor) = prepared {
            return Ok(self.add(cursor));
        }
        if let Some(i) = self.switch_idle(path, stream) {
            return Ok(&mut self.list[i].0);
        }
        let session = shared.providers.open_video(path, stream, &decode_prefs(shared, profile)).map_err(|e| e.to_string())?;
        Ok(self.add(Cursor::new(path.clone(), session)))
    }
}

fn path_label(c: &Cursor) -> String {
    match &c.info().path {
        DecodePath::Hardware { device, .. } => format!("hw:{device}"),
        DecodePath::Software { threads } => format!("sw:{threads}"),
    }
}

/// Decodes the frame for timeline frame `index`.
fn produce(shared: &Shared, cursors: &mut Cursors, seq: &Sequence, resolver: &dyn SourceResolver, profile: &PowerProfile, index: i64, epoch: u64) -> Queued {
    let start = Instant::now();
    let t = seq.frame_rate().time_of_frame(index);
    let moment = seq.at(t);
    let mut q = Queued {
        epoch,
        index,
        content: None,
        decode_ms: 0.0,
        source: String::new(),
        proxy: false,
        decode_path: String::new(),
        error: None,
    };
    let Some(layer) = moment.video.first() else { return q };
    let Some(src) = resolver.preview(layer.media, profile.preview) else {
        q.error = Some(format!("{} is offline", layer.media));
        return q;
    };
    q.source = src.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    q.proxy = src.is_proxy;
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
        output: OutputEncoding::Rec709,
    };
    match cursors.get(shared, &src.path, src.stream, profile) {
        Ok(cursor) => {
            q.decode_path = path_label(cursor);
            match cursor.frame_at(src.start + layer.source_time) {
                Ok(Some(frame)) => q.content = Some((frame, look)),
                Ok(None) => q.error = Some("no frame".into()),
                Err(e) => q.error = Some(e.to_string()),
            }
        }
        Err(e) => q.error = Some(e),
    }
    q.decode_ms = start.elapsed().as_secs_f64() * 1000.0;
    q
}

/// Opens the decoder for the clip `ahead` of `index` early, so cuts don't stall.
fn prewarm(shared: &Shared, cursors: &mut Cursors, seq: &Sequence, resolver: &dyn SourceResolver, profile: &PowerProfile, index: i64) {
    let rate = seq.frame_rate();
    let ahead = rate.frame_at(fc_core::Time::from_seconds(fc_core::Rational::new(shared.config.prewarm.as_millis() as i64, 1000)), Rounding::Up);
    let t = rate.time_of_frame(index + ahead);
    let Some(layer) = seq.at(t).video.first().cloned() else { return };
    let Some(src) = resolver.preview(layer.media, profile.preview) else { return };
    if cursors.list.iter().any(|(c, _)| c.path == src.path) || cursors.pending.contains(&src.path) {
        return;
    }
    let Some(clip) = seq.clip(layer.clip) else { return };
    // Cheapest: reuse an idle decoder of the same format (no new GPU decoder or surfaces).
    cursors.tick += 1;
    if let Some(i) = cursors.switch_idle(&src.path, src.stream) {
        let _ = cursors.list[i].0.frame_at(src.start + clip.source_in);
        return;
    }
    // Otherwise the opener thread creates one and positions it at the clip's first frame.
    let request = OpenRequest {
        path: src.path.clone(),
        stream: src.stream,
        prefs: decode_prefs(shared, profile),
        at: src.start + clip.source_in,
    };
    if cursors.opener.send(request).is_ok() {
        cursors.pending.insert(src.path);
    }
}

fn opener_loop(shared: &Shared, requests: std::sync::mpsc::Receiver<OpenRequest>, ready: &Mutex<Vec<Cursor>>) {
    for req in requests {
        let Ok(session) = shared.providers.open_video(&req.path, req.stream, &req.prefs) else { continue };
        let mut cursor = Cursor::new(req.path, session);
        let _ = cursor.frame_at(req.at);
        let mut ready = ready.lock().unwrap_or_else(|e| e.into_inner());
        if ready.len() >= 2 {
            ready.remove(0);
        }
        ready.push(cursor);
    }
}

fn decode_loop(shared: Arc<Shared>) {
    let ready = Mutex::new(Vec::new());
    let (opener, requests) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let (shared_ref, ready_ref) = (&*shared, &ready);
        std::thread::Builder::new()
            .name("framecut-open".into())
            .spawn_scoped(scope, move || opener_loop(shared_ref, requests, ready_ref))
            .expect("spawn opener");
        let cursors = Cursors { list: Vec::new(), tick: 0, opener, pending: Default::default(), ready: &ready };
        decode_until_shutdown(&shared, cursors);
    });
}

fn decode_until_shutdown(shared: &Arc<Shared>, mut cursors: Cursors<'_>) {
    loop {
        let (epoch, index, seq, resolver, profile, playing) = {
            let mut st = shared.lock();
            loop {
                if st.shutdown {
                    return;
                }
                let want = if st.playing {
                    st.frames_ahead
                } else if st.still_pending {
                    1
                } else {
                    0
                };
                if st.seq.is_some() && st.queue.len() < want && st.next_decode < st.end {
                    break;
                }
                st = shared.decode_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            (st.epoch, st.next_decode, st.seq.clone().unwrap(), st.resolver.clone().unwrap(), st.profile, st.playing)
        };
        let q = produce(shared, &mut cursors, &seq, resolver.as_ref(), &profile, index, epoch);
        {
            let mut st = shared.lock();
            if st.epoch == epoch && !st.shutdown {
                st.queue.push_back(q);
                st.next_decode = index + 1;
                shared.present_cv.notify_all();
            }
        }
        if playing {
            prewarm(shared, &mut cursors, &seq, resolver.as_ref(), &profile, index);
        }
    }
}

// ----------------------------------------------------------------------------------------
// Present thread
// ----------------------------------------------------------------------------------------

fn show(shared: &Shared, q: Queued, due: Time, dropped_before: u32, queue_depth: u32, profile: &str, record: bool) {
    let clock_at = shared.clock.now();
    let result = match q.content {
        Some((frame, look)) => shared.sink.show(frame, look),
        None => shared.sink.show_gap(),
    };
    let (present, error) = match result {
        Ok(p) => (p, q.error),
        Err(e) => (SinkPresent::default(), Some(e)),
    };
    let mut st = shared.lock();
    if record {
        let wall_ms = st.trace.start.elapsed().as_secs_f64() * 1000.0;
        st.trace.events.push(TraceEvent {
            index: q.index,
            due_ms: due.as_secs_f64() * 1000.0,
            clock_ms: clock_at.as_secs_f64() * 1000.0,
            late_ms: (clock_at - due).as_secs_f64() * 1000.0,
            wall_ms,
            dropped_before,
            queue_depth,
            decode_ms: q.decode_ms,
            present_ms: present.cpu_time.as_secs_f64() * 1000.0,
            zero_copy: present.zero_copy,
            proxy: q.proxy,
            source: q.source,
            decode_path: q.decode_path,
            profile: profile.to_string(),
            error,
        });
    }
    let listener = st.listener.clone();
    let state = if st.playing { PlaybackState::Playing } else { PlaybackState::Paused };
    drop(st);
    if let Some(l) = listener {
        l(due, state);
    }
}

fn present_loop(shared: Arc<Shared>) {
    loop {
        let mut st = shared.lock();
        if st.shutdown {
            return;
        }
        let Some(seq) = st.seq.clone() else {
            drop(shared.present_cv.wait(st).unwrap_or_else(|e| e.into_inner()));
            continue;
        };
        let rate = seq.frame_rate();
        let profile = format!("{:?}", st.profile.kind);

        if !st.playing {
            if st.still_pending
                && let Some(pos) = st.queue.iter().position(|q| q.epoch == st.epoch)
            {
                let q = st.queue.remove(pos).unwrap();
                st.still_pending = false;
                st.playhead = q.index;
                drop(st);
                show(&shared, q, rate.time_of_frame(st_index(&shared)), 0, 0, &profile, false);
                continue;
            }
            drop(shared.present_cv.wait(st).unwrap_or_else(|e| e.into_inner()));
            continue;
        }

        let Some(front_index) = st.queue.front().map(|q| q.index) else {
            if st.next_decode >= st.end {
                // End of the timeline.
                st.playing = false;
                let end = st.playhead;
                st.next_decode = end + 1;
                drop(st);
                shared.clock.stop();
                shared.clock.set(rate.time_of_frame(end));
                let listener = shared.lock().listener.clone();
                if let Some(l) = listener {
                    l(rate.time_of_frame(end), PlaybackState::Paused);
                }
                continue;
            }
            // Nothing decoded yet; if the next frame is already due, that's an underflow.
            let due = rate.time_of_frame(st.next_decode);
            if shared.clock.now() >= due {
                st.trace.underflows += 1;
            }
            drop(shared.present_cv.wait(st).unwrap_or_else(|e| e.into_inner()));
            continue;
        };

        let due = rate.time_of_frame(front_index);
        let now = shared.clock.now();
        if now < due {
            drop(st);
            let wait = Duration::from_secs_f64((due - now).as_secs_f64()).min(Duration::from_millis(50));
            std::thread::sleep(wait);
            continue;
        }
        // Drop frames whose successor is already due: showing them would only add lag.
        let mut dropped = 0u32;
        while st.queue.len() > 1 && rate.time_of_frame(st.queue[1].index) <= now {
            st.queue.pop_front();
            dropped += 1;
        }
        let q = st.queue.pop_front().unwrap();
        let due = rate.time_of_frame(q.index);
        st.playhead = q.index;
        let depth = st.queue.len() as u32;
        drop(st);
        shared.decode_cv.notify_all();
        show(&shared, q, due, dropped, depth, &profile, true);
    }
}

fn st_index(shared: &Shared) -> i64 {
    shared.lock().playhead
}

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
