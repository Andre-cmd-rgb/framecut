//! The engine's threads and its public handle.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fc_core::{Rounding, Time};
use fc_media::{
    DecodePath, DecodePreferences, GpuDevice, HardwarePreference, ProviderRegistry, VideoFrame,
};
use fc_power::{PowerProfile, ProfileKind};
use fc_render::{OutputEncoding, RenderLook};
use fc_timeline::Sequence;

use crate::clock::{Clock, ClockLink, EngineClock};
use crate::cursor::Cursor;
use crate::grade::{GradeParams, LutCache};
use crate::resolve::{ResolvedSource, SourceResolver};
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
    /// How frames are encoded for the sink. The default suits the on-screen viewer on an SDR
    /// desktop monitor; a sink that delivers the Rec.709 signal itself asks for
    /// [`OutputEncoding::Rec709`].
    pub output: OutputEncoding,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            ahead: Duration::from_millis(300),
            prewarm: Duration::from_millis(1500),
            audio: true,
            output: OutputEncoding::Rec709OnSrgbDisplay,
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
    /// Bumped by every play, pause, seek and edit: decoded frames of an older epoch are stale.
    epoch: u64,
    next_decode: i64,
    end: i64,
    /// Queue length for the current frame rate.
    frames_ahead: usize,
    queue: VecDeque<Queued>,
    /// Paused, and the frame at the playhead still has to be decoded and shown.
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

/// Plays a timeline into a [`VideoSink`]. Dropping it stops and joins every thread.
///
/// Control calls never wait for the decoder, the viewer or the audio device. The position
/// listener is called without engine locks held, so it may call back into the engine, but it
/// must not drop the last handle to it.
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

    /// Sets or replaces the timeline (after every edit). The frame under the playhead is
    /// redrawn; playback continues if it was playing.
    pub fn set_timeline(&self, seq: Arc<Sequence>, resolver: Arc<dyn SourceResolver>) {
        let mut st = self.shared.lock();
        let rate = seq.frame_rate();
        st.end = rate.frame_at(seq.duration(), Rounding::Up);
        st.frames_ahead =
            ((self.shared.config.ahead.as_secs_f64() * rate.as_f64()).ceil() as usize).max(3);
        if st.seq.as_ref().is_none_or(|s| s.frame_rate() != rate) {
            st.trace = Recorder::new(frame_interval_ms(&seq));
        }
        self.shared.clock.set_timeline(&seq, &resolver);
        st.seq = Some(seq);
        st.resolver = Some(resolver);
        let from = if st.playing {
            rate.frame_at(self.shared.clock.now(), Rounding::Down)
        } else {
            st.playhead
        };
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

    /// Plays from the frame on screen. At the end of the timeline, plays from the start.
    pub fn play(&self) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        if st.playing {
            return;
        }
        if st.playhead >= st.end - 1 {
            Self::restart_from(&mut st, 0);
        }
        // The frame at the playhead is on screen unless a seek or edit is still decoding it.
        let on_screen = !st.still_pending;
        st.playing = true;
        st.still_pending = false;
        if st.queue.front().is_none_or(|q| q.index != st.playhead) {
            let from = st.playhead;
            Self::restart_from(&mut st, from);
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
        if self.state() == PlaybackState::Playing {
            self.pause()
        } else {
            self.play()
        }
    }

    /// Moves to the frame at `time` (snapped down to the frame grid).
    pub fn seek(&self, time: Time) {
        let mut st = self.shared.lock();
        let Some(seq) = st.seq.clone() else { return };
        let index = seq
            .frame_rate()
            .frame_at(time, Rounding::Down)
            .clamp(0, (st.end - 1).max(0));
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
        st.seq
            .as_ref()
            .map_or(Time::ZERO, |s| s.frame_rate().time_of_frame(index.max(0)))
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

/// Decoders the opener thread prepares for upcoming clips, shared with the decode thread.
#[derive(Default)]
struct Prepared {
    /// Ready, positioned at their clip's first frame.
    ready: Vec<Cursor>,
    /// Requested and not answered yet (queued or being opened).
    requested: HashSet<PathBuf>,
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
}

/// Prepares a decoder off the decode thread, positioned at `at`: switches `reuse` (an idle
/// decoder of the same format) to the file, or opens a new one.
struct OpenRequest {
    path: PathBuf,
    stream: u32,
    prefs: DecodePreferences,
    at: Time,
    reuse: Option<Cursor>,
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

    /// The prepared decoder for `path`, waiting for it when the opener is still preparing it
    /// (opening another here would only cost a second decoder).
    fn take_prepared(&self, path: &Path) -> Option<Cursor> {
        let mut p = self.opener.lock();
        loop {
            if let Some(i) = p.ready.iter().position(|c| c.path == path) {
                return Some(p.ready.swap_remove(i));
            }
            if p.closed || !p.requested.contains(path) {
                return None;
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
    ) -> Result<&mut Cursor, String> {
        self.tick += 1;
        if let Some(i) = self.list.iter().position(|(c, _)| c.path == path) {
            self.list[i].1 = self.tick;
            return Ok(&mut self.list[i].0);
        }
        if self.failed.get(path) == Some(&epoch) {
            return Err("the decoder failed; it is reopened at the next seek or play".into());
        }
        if let Some(cursor) = self.take_prepared(path) {
            return Ok(self.add(cursor));
        }
        if let Some(i) = self.switch_idle(path, stream) {
            return Ok(&mut self.list[i].0);
        }
        let session = shared
            .providers
            .open_video(path, stream, &decode_prefs(shared, profile))
            .map_err(|e| e.to_string())?;
        Ok(self.add(Cursor::new(path.to_path_buf(), session)))
    }
}

fn path_label(c: &Cursor) -> String {
    match &c.info().path {
        DecodePath::Hardware { device, .. } => format!("hw:{device}"),
        DecodePath::Software { threads } => format!("sw:{threads}"),
    }
}

/// Decodes the frame showing at media time `t` of `src`. A decoder that fails is closed and
/// a new one opened at `t`, once; if that fails too the source rests until the next epoch.
fn decode_frame(
    shared: &Shared,
    cursors: &mut Cursors,
    src: &ResolvedSource,
    profile: &PowerProfile,
    t: Time,
    epoch: u64,
) -> (Result<Option<VideoFrame>, String>, String) {
    let mut retried = false;
    loop {
        let cursor = match cursors.get(shared, &src.path, src.stream, profile, epoch) {
            Ok(c) => c,
            Err(e) => return (Err(e), String::new()),
        };
        let label = path_label(cursor);
        match cursor.frame_at(t) {
            Ok(frame) => return (Ok(frame), label),
            Err(e) => {
                cursors.remove(&src.path);
                if retried {
                    cursors.failed.insert(src.path.clone(), epoch);
                    return (Err(e.to_string()), label);
                }
                retried = true;
            }
        }
    }
}

/// Decodes the frame for timeline frame `index`.
fn produce(
    shared: &Shared,
    cursors: &mut Cursors,
    seq: &Sequence,
    resolver: &dyn SourceResolver,
    profile: &PowerProfile,
    index: i64,
    epoch: u64,
) -> Queued {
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
    let Some(layer) = moment.video.first() else {
        return q;
    };
    let Some(src) = resolver.preview(layer.media, profile.preview) else {
        q.error = Some(format!("{} is offline", layer.media));
        return q;
    };
    q.source = src
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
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
        output: shared.config.output,
    };
    let (frame, label) = decode_frame(
        shared,
        cursors,
        &src,
        profile,
        src.start + layer.source_time,
        epoch,
    );
    q.decode_path = label;
    match frame {
        Ok(Some(frame)) => q.content = Some((frame, look)),
        Ok(None) => q.error = Some("no frame".into()),
        Err(e) => q.error = Some(e),
    }
    q.decode_ms = start.elapsed().as_secs_f64() * 1000.0;
    q
}

/// Has the opener thread prepare the decoder for the clip `prewarm` ahead of `index`, so
/// cuts don't stall. The decode thread itself never waits for this.
fn prewarm(
    shared: &Shared,
    cursors: &mut Cursors,
    seq: &Sequence,
    resolver: &dyn SourceResolver,
    profile: &PowerProfile,
    index: i64,
) {
    let rate = seq.frame_rate();
    let ahead = rate.frame_at(
        fc_core::Time::from_seconds(fc_core::Rational::new(
            shared.config.prewarm.as_millis() as i64,
            1000,
        )),
        Rounding::Up,
    );
    let t = rate.time_of_frame(index + ahead);
    let Some(layer) = seq.at(t).video.first().cloned() else {
        return;
    };
    let Some(src) = resolver.preview(layer.media, profile.preview) else {
        return;
    };
    if cursors.list.iter().any(|(c, _)| c.path == src.path) {
        return;
    }
    let Some(clip) = seq.clip(layer.clip) else {
        return;
    };
    {
        let mut p = cursors.opener.lock();
        if p.closed || p.requested.contains(&src.path) || p.ready.iter().any(|c| c.path == src.path)
        {
            return;
        }
        // Before sending, so the answer always finds it.
        p.requested.insert(src.path.clone());
    }
    // Cheapest: an idle decoder of the same format (no new GPU decoder or surfaces).
    let reuse = cursors
        .idle()
        .first()
        .map(|&i| cursors.list.swap_remove(i).0);
    let request = OpenRequest {
        path: src.path.clone(),
        stream: src.stream,
        prefs: decode_prefs(shared, profile),
        at: src.start + clip.source_in,
        reuse,
    };
    if cursors.requests.send(request).is_err() {
        cursors.opener.lock().requested.remove(&src.path);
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

fn prepare(shared: &Shared, req: OpenRequest) -> Option<Cursor> {
    let switched = req
        .reuse
        .and_then(|mut c| matches!(c.switch(&req.path, req.stream), Ok(true)).then_some(c));
    let mut cursor = match switched {
        Some(c) => c,
        None => {
            let session = shared
                .providers
                .open_video(&req.path, req.stream, &req.prefs)
                .ok()?;
            Cursor::new(req.path, session)
        }
    };
    let _ = cursor.frame_at(req.at);
    Some(cursor)
}

fn opener_loop(shared: &Shared, requests: Receiver<OpenRequest>, opener: &Opener) {
    let _gone = OpenerGone(opener);
    for req in requests {
        let path = req.path.clone();
        // At shutdown, answer what is queued without opening anything.
        let cursor = if shared.lock().shutdown {
            None
        } else {
            prepare(shared, req)
        };
        let mut p = opener.lock();
        p.requested.remove(&path);
        let evicted = match cursor {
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
        drop(evicted);
    }
}

fn decode_loop(shared: Arc<Shared>) {
    let opener = Opener::default();
    let (requests, receiver) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let (shared_ref, opener_ref) = (&*shared, &opener);
        std::thread::Builder::new()
            .name("framecut-open".into())
            .spawn_scoped(scope, move || opener_loop(shared_ref, receiver, opener_ref))
            .expect("spawn opener");
        let cursors = Cursors {
            list: Vec::new(),
            tick: 0,
            requests,
            opener: &opener,
            failed: HashMap::new(),
        };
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
                if let (Some(seq), Some(resolver)) = (&st.seq, &st.resolver)
                    && st.queue.len() < want
                    && st.next_decode < st.end
                {
                    break (
                        st.epoch,
                        st.next_decode,
                        seq.clone(),
                        resolver.clone(),
                        st.profile,
                        st.playing,
                    );
                }
                st = shared.decode_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        let q = produce(
            shared,
            &mut cursors,
            &seq,
            resolver.as_ref(),
            &profile,
            index,
            epoch,
        );
        {
            let mut st = shared.lock();
            if st.epoch == epoch && !st.shutdown {
                st.queue.push_back(q);
                st.next_decode = index + 1;
                shared.present_cv.notify_all();
            }
        }
        if playing {
            prewarm(
                shared,
                &mut cursors,
                &seq,
                resolver.as_ref(),
                &profile,
                index,
            );
        }
    }
}

// ----------------------------------------------------------------------------------------
// Present thread
// ----------------------------------------------------------------------------------------

fn show(
    shared: &Shared,
    q: Queued,
    due: Time,
    dropped_before: u32,
    queue_depth: u32,
    profile: ProfileKind,
    record: bool,
) {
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
        let starts_run = st.trace.last_epoch != Some(q.epoch);
        st.trace.last_epoch = Some(q.epoch);
        st.trace.push(TraceEvent {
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
            profile: format!("{profile:?}"),
            error,
            starts_run,
        });
    }
    let listener = st.listener.clone();
    let state = if st.playing {
        PlaybackState::Playing
    } else {
        PlaybackState::Paused
    };
    drop(st);
    if let Some(l) = listener {
        l(due, state);
    }
}

fn present_loop(shared: Arc<Shared>) {
    // The frame last found missing at its due time, so a starved frame counts once.
    let mut starved: Option<(u64, i64)> = None;
    loop {
        let mut st = shared.lock();
        if st.shutdown {
            return;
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
        let profile = st.profile.kind;

        if !st.playing {
            if st.still_pending
                && let Some(pos) = st.queue.iter().position(|q| q.epoch == st.epoch)
                && let Some(q) = st.queue.remove(pos)
            {
                st.still_pending = false;
                st.playhead = q.index;
                drop(st);
                let due = rate.time_of_frame(q.index);
                show(&shared, q, due, 0, 0, profile, false);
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

        let Some(front_index) = st.queue.front().map(|q| q.index) else {
            if st.next_decode >= st.end {
                // End of the timeline: stop on the last frame. The clock stops under the
                // lock, so a `play` right now can't have its clock stopped after it started.
                st.playing = false;
                let end = st.playhead;
                st.next_decode = end + 1;
                shared.clock.stop();
                shared.clock.set(rate.time_of_frame(end));
                let listener = st.listener.clone();
                drop(st);
                if let Some(l) = listener {
                    l(rate.time_of_frame(end), PlaybackState::Paused);
                }
                continue;
            }
            // Nothing decoded yet. Wait until the next frame is due: if it still isn't there
            // during continuous playback, the decoder missed its deadline (an underflow). The
            // first frame after a start, seek or edit is due at once and isn't counted.
            let due = rate.time_of_frame(st.next_decode);
            let now = shared.clock.now();
            if now >= due {
                let key = (st.epoch, st.next_decode);
                if st.trace.last_epoch == Some(st.epoch) && starved != Some(key) {
                    st.trace.underflows += 1;
                    starved = Some(key);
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
        if now < due {
            drop(st);
            // A plain sleep: it has the high-resolution timer a condvar timeout lacks.
            let wait =
                Duration::from_secs_f64((due - now).as_secs_f64()).min(Duration::from_millis(50));
            std::thread::sleep(wait);
            continue;
        }
        // Drop frames whose successor is already due: showing them would only add lag.
        let mut dropped = 0u32;
        while st.queue.len() > 1 && rate.time_of_frame(st.queue[1].index) <= now {
            st.queue.pop_front();
            dropped += 1;
        }
        let Some(q) = st.queue.pop_front() else {
            continue;
        };
        let due = rate.time_of_frame(q.index);
        st.playhead = q.index;
        let depth = st.queue.len() as u32;
        drop(st);
        shared.decode_cv.notify_all();
        show(&shared, q, due, dropped, depth, profile, true);
    }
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use fc_core::{FrameRate, MediaId, Rational};
    use fc_media::{
        AudioFormat, AudioSession, ChromaSubsampling, ColorTags, CpuPlanes, FrameData, MediaError,
        MediaProvider, PixelLayout, Rect, SourceDescription, VideoSession, VideoSessionInfo,
    };
    use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride};
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

    use super::*;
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

    #[derive(Debug, Default)]
    struct Counts {
        opens: AtomicUsize,
        switches: AtomicUsize,
        live: Arc<AtomicUsize>,
    }

    /// Fake 60 fps files: `a.mov` is source 1, `b.mov` source 2 and so on. A frame's width is
    /// its source and `visible.x` its frame number. `*.alt` files have another format, so a
    /// decoder can't switch to them. Frame `fail_at` of `bad.mov` fails to decode.
    #[derive(Debug)]
    struct Files {
        counts: Arc<Counts>,
        frames: i64,
        decode_delay: Duration,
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
        delay: Duration,
        counts: Arc<Counts>,
    }

    impl VideoSession for Session {
        fn info(&self) -> &VideoSessionInfo {
            &self.info
        }
        fn seek(&mut self, time: Time) -> Result<(), MediaError> {
            self.next = RATE
                .frame_at(time, Rounding::Down)
                .clamp(0, self.frames - 1);
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
            if self.next >= self.frames {
                return Ok(None);
            }
            if self.id == 99 && self.next == FAIL_AT {
                return Err(MediaError::Unsupported("corrupt frame".into()));
            }
            std::thread::sleep(self.delay);
            let n = self.next;
            self.next += 1;
            self.counts.live.fetch_add(1, Ordering::SeqCst);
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
                data: FrameData::Cpu(Arc::new(Planes(self.counts.live.clone()))),
            }))
        }
        fn switch_source(&mut self, path: &Path, _: u32) -> Result<bool, MediaError> {
            let alt = path.extension().is_some_and(|e| e == "alt");
            if alt != self.alt {
                return Ok(false);
            }
            self.counts.switches.fetch_add(1, Ordering::SeqCst);
            self.id = source_id(path);
            Ok(true)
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
                delay: self.decode_delay,
                counts: self.counts.clone(),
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
    }

    /// One video track of `(file, frames)` clips, each from its file's start.
    fn timeline(clips: &[(&'static str, i64)]) -> (Arc<Sequence>, Arc<dyn SourceResolver>) {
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
        let mut names = Vec::new();
        for &(name, frames) in clips {
            let media = p.add_media(name);
            names.push((media, name));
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
        (
            Arc::new(p.sequence(seq).unwrap().clone()),
            Arc::new(Names(names)),
        )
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

    fn rig_with(decode_delay: Duration, config: EngineConfig) -> Rig {
        let counts = Arc::new(Counts::default());
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Files {
            counts: counts.clone(),
            frames: 100_000,
            decode_delay,
        }));
        let screen = Arc::new(Screen::default());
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

    fn rig() -> Rig {
        rig_with(Duration::ZERO, EngineConfig::default())
    }

    fn wait_for_state(engine: &Engine, state: PlaybackState) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.state() != state {
            assert!(Instant::now() < deadline, "still {:?}", engine.state());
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
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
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
}
