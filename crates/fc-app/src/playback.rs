//! The playback engine behind the [`Transport`] trait.
//!
//! One [`Engine`] presents into the viewer. The timeline and the source clip are two programs
//! with their own playheads; only the program the viewer shows is loaded into the engine, the
//! other keeps its time until it is shown again. Every edit reloads the timeline program
//! (`Engine::set_timeline`), which redraws the frame under the playhead while paused and keeps
//! playing otherwise.
//!
//! The engine plays forwards at 1× only. Faster or reverse shuttle is mapped by the workspace
//! (see [`Transport::supports_rate`]).
//!
//! Positions come from the engine's present thread and are routed to the listeners of the
//! program on screen. After a switch or seek, positions are ignored until the engine reports
//! the requested frame, so a frame the previous program still had in flight never moves the
//! new program's playhead.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use fc_core::{FrameRate, MediaId, Rational, Rounding, Time};
use fc_media::{GpuDevice, ProviderRegistry, VideoFrame};
use fc_playback::trace::SeekIntent;
use fc_playback::{
    AudioSource, Engine, EngineConfig, PlaybackHealth, PlaybackState, PreviewQuality,
    ResolvedSource, SinkPresent, SourceResolver, VideoSink,
};
use fc_power::{PowerProfile, PreviewCeiling};
use fc_render::RenderLook;
use fc_timeline::{Edit, NewClip, Project, Sequence, TrackKind};

use crate::devices::DeviceReport;
use crate::transport::{
    Listener, Program, Slot, Transport, TransportStatus, TransportSubscription,
};

/// What the viewer shows now, as reported by the sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// A gap, an offline clip or a failed present.
    Gap,
    Frame {
        /// Decoded to a GPU surface (hardware decode) rather than CPU planes.
        gpu: bool,
        width: u32,
        height: u32,
    },
}

type OnDevices = Box<dyn Fn(DeviceReport) + Send + Sync>;

/// What the sink knows, shared by the engine's present thread and the UI.
#[derive(Default)]
struct SinkState {
    shown: Mutex<Option<Shown>>,
    /// The last picture couldn't be shown.
    failing: AtomicBool,
    /// Hears when that changes.
    on_devices: Mutex<Option<Arc<OnDevices>>>,
    /// The window is minimized or covered: frames are not drawn.
    hidden: AtomicBool,
    /// A frame was skipped while hidden, so the viewer's picture is out of date.
    missed: AtomicBool,
}

/// Passes frames to the platform viewer and remembers what it showed, for the status bar.
/// While the window cannot be seen, frames are skipped instead of drawn and presented; the
/// engine keeps its timing from its own clock.
struct StatusSink {
    inner: Arc<dyn VideoSink>,
    state: Arc<SinkState>,
}

impl StatusSink {
    /// Whether to skip drawing; remembers that the picture is now out of date.
    fn skip(&self) -> bool {
        let hidden = self.state.hidden.load(Ordering::Acquire);
        if hidden {
            self.state.missed.store(true, Ordering::Release);
        }
        hidden
    }
}

impl SinkState {
    /// Reports the viewer when it starts or stops failing, not for every picture.
    fn note(&self, result: &Result<SinkPresent, String>) {
        let failed = result.is_err();
        if self.failing.swap(failed, Ordering::AcqRel) != failed
            && let Some(tell) = lock(&self.on_devices).clone()
        {
            tell(DeviceReport::Video(match result {
                Ok(_) => Ok(()),
                Err(e) => Err(e.clone()),
            }));
        }
    }
}

impl VideoSink for StatusSink {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        self.inner.device()
    }

    fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<SinkPresent, String> {
        let shown = Shown::Frame {
            gpu: frame.is_gpu(),
            width: frame.visible.width,
            height: frame.visible.height,
        };
        if self.skip() {
            *lock(&self.state.shown) = Some(shown);
            return Ok(SinkPresent::default());
        }
        let result = self.inner.show(frame, look);
        self.state.note(&result);
        *lock(&self.state.shown) = Some(if result.is_ok() { shown } else { Shown::Gap });
        result
    }

    fn show_gap(&self) -> Result<SinkPresent, String> {
        *lock(&self.state.shown) = Some(Shown::Gap);
        if self.skip() {
            return Ok(SinkPresent::default());
        }
        let result = self.inner.show_gap();
        self.state.note(&result);
        result
    }

    /// The engine steps preview quality down while frames are at risk; the viewer does the
    /// rendering, so the request goes straight through.
    fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
        self.inner.set_preview_quality(quality, redraw)
    }

    /// The decode thread hands the decoder's queued GPU work to the viewer early.
    fn prepare(&self, frame: &VideoFrame) {
        self.inner.prepare(frame);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A source clip as a one-clip sequence, so the engine plays it like a timeline: `duration`
/// of the clip on V1 and A1, or only on one of them when it has only a picture or only sound,
/// in whole frames of `rate`. The first frame shows the picture at source time `offset`, the
/// middle of the sound it plays with. The sequence lives in its own small project, so the
/// clip's media id is local; [`Remap`] translates it back.
fn source_sequence(
    rate: FrameRate,
    duration: Time,
    has_video: bool,
    has_audio: bool,
    offset: Time,
) -> Option<(Sequence, MediaId)> {
    let frames = rate.frame_at(duration, Rounding::Down);
    if frames < 1 {
        return None;
    }
    let mut project = Project::new();
    let local = project.add_media(Path::new("source"));
    let length = rate.time_of_frame(frames);
    project.media_mut(local)?.duration = Some(offset + length);
    // The rate comes from the media: one a project could not hold gives no source program.
    let seq = project.try_add_sequence("Source", rate).ok()?;
    let sound = offset - rate.frame_duration().scale(Rational::new(1, 2));
    let kinds = [
        has_video.then_some((TrackKind::Video, offset)),
        has_audio.then_some((TrackKind::Audio, sound.max(Time::ZERO))),
    ];
    for (kind, start) in kinds.into_iter().flatten() {
        let created = project
            .apply(seq, Edit::AddTrack { kind, index: None })
            .ok()?;
        let tracks = vec![created.track?];
        let clip = NewClip::new(local, start, length);
        project.apply(seq, Edit::Append { tracks, clip }).ok()?;
    }
    Some((project.sequence(seq)?.clone(), local))
}

/// Resolves a source program's local media id as the project's.
#[derive(Debug)]
struct Remap {
    local: MediaId,
    media: MediaId,
    inner: Arc<dyn SourceResolver>,
}

impl SourceResolver for Remap {
    fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource> {
        (media == self.local)
            .then(|| self.inner.preview(self.media, ceiling))
            .flatten()
    }

    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        (media == self.local)
            .then(|| self.inner.original(self.media))
            .flatten()
    }

    fn name(&self, media: MediaId) -> Option<String> {
        (media == self.local)
            .then(|| self.inner.name(self.media))
            .flatten()
    }

    fn unsupported_color(&self, media: MediaId) -> Option<String> {
        (media == self.local)
            .then(|| self.inner.unsupported_color(self.media))
            .flatten()
    }

    fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
        (media == self.local)
            .then(|| self.inner.audio(self.media, original))
            .flatten()
    }
}

/// A program ready for the engine.
#[derive(Clone)]
struct Loaded {
    program: Program,
    seq: Arc<Sequence>,
    resolver: Arc<dyn SourceResolver>,
}

fn build(program: Program, resolver: &Arc<dyn SourceResolver>) -> Option<Loaded> {
    let (seq, resolver) = match &program {
        Program::Timeline(seq) => (Arc::new(seq.clone()), Arc::clone(resolver)),
        Program::Source {
            media,
            frame_rate,
            duration,
            has_video,
            has_audio,
            offset,
        } => {
            let (seq, local) =
                source_sequence(*frame_rate, *duration, *has_video, *has_audio, *offset)?;
            let remap: Arc<dyn SourceResolver> = Arc::new(Remap {
                local,
                media: *media,
                inner: Arc::clone(resolver),
            });
            (Arc::new(seq), remap)
        }
    };
    Some(Loaded {
        program,
        seq,
        resolver,
    })
}

/// Whether `program` shows or plays any of `media`.
fn uses_any(program: &Program, media: &HashSet<MediaId>) -> bool {
    match program {
        Program::Timeline(seq) => seq
            .tracks()
            .flat_map(|t| t.clips())
            .any(|c| media.contains(&c.media)),
        Program::Source { media: m, .. } => media.contains(m),
    }
}

/// The time of the frame the engine shows after a seek to `t` on `seq` (seeks snap down to
/// the frame grid and clamp to the last frame).
fn still_time(seq: &Sequence, t: Time) -> Time {
    let rate = seq.frame_rate();
    let end = seq.frames();
    let index = rate
        .frame_at(t.max(Time::ZERO), Rounding::Down)
        .clamp(0, (end - 1).max(0));
    rate.time_of_frame(index)
}

/// Which program's listeners hear the engine. Shared with the engine's present thread.
#[derive(Default)]
struct Routing {
    active: Option<Slot>,
    /// After a switch or a seek: the time of the frame that was asked for. Paused positions
    /// for other frames are stale and ignored until it arrives.
    expect: Option<Time>,
    listeners: [Vec<(u64, Arc<Listener>)>; 2],
    next_id: u64,
}

/// Delivers an engine position to the active program's listeners. Runs on the present thread
/// for every presented frame, so it allocates nothing: listeners only queue the status for
/// the UI and never touch the routing, so they are called under its lock.
fn route(routing: &Mutex<Routing>, time: Time, state: PlaybackState) {
    let mut r = lock(routing);
    let Some(slot) = r.active else { return };
    if let Some(expected) = r.expect {
        if state != PlaybackState::Playing && time != expected {
            return;
        }
        r.expect = None;
    }
    let rate = if state == PlaybackState::Playing {
        Rational::ONE
    } else {
        Rational::ZERO
    };
    let status = TransportStatus { time, rate };
    for (_, l) in &r.listeners[slot as usize] {
        l(status);
    }
}

struct HubState {
    active: Option<Slot>,
    programs: [Option<Loaded>; 2],
    /// Each program's playhead while it is not in the engine.
    times: [Time; 2],
    resolver: Arc<dyn SourceResolver>,
}

/// The engine and the two programs that share it. UI thread only.
pub struct PlaybackHub {
    engine: Engine,
    state: RefCell<HubState>,
    routing: Arc<Mutex<Routing>>,
    sink: Arc<SinkState>,
}

impl std::fmt::Debug for PlaybackHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaybackHub")
            .field("engine", &self.engine)
            .field("active", &self.state.borrow().active)
            .finish()
    }
}

impl PlaybackHub {
    pub fn new(
        sink: Arc<dyn VideoSink>,
        providers: ProviderRegistry,
        profile: PowerProfile,
        resolver: Arc<dyn SourceResolver>,
        config: EngineConfig,
    ) -> Rc<PlaybackHub> {
        let state = Arc::new(SinkState::default());
        let sink: Arc<dyn VideoSink> = Arc::new(StatusSink {
            inner: sink,
            state: Arc::clone(&state),
        });
        let engine = Engine::new(sink, providers, profile, config);
        let routing = Arc::new(Mutex::new(Routing::default()));
        let r = Arc::clone(&routing);
        engine.on_position(move |time, state| route(&r, time, state));
        Rc::new(PlaybackHub {
            engine,
            state: RefCell::new(HubState {
                active: None,
                programs: [None, None],
                times: [Time::ZERO; 2],
                resolver,
            }),
            routing,
            sink: state,
        })
    }

    /// The window was minimized or covered (`false`), or can be seen again. Hidden, the engine
    /// decodes and draws nothing and releases its queued frames, while the clock and sound go
    /// on; seen again, it resumes at the clock's frame. A frame already on its way when the
    /// window hid is skipped by the sink, and drawn again once seen while paused.
    pub fn set_on_screen(&self, on_screen: bool) {
        self.sink.hidden.store(!on_screen, Ordering::Release);
        self.engine.set_video_visible(on_screen);
        if on_screen && self.sink.missed.swap(false, Ordering::AcqRel) {
            self.redraw();
        }
    }

    /// Asks for the frame on screen again while paused; playing, the next one is on its way.
    pub fn redraw(&self) {
        if self.active_has_program() && self.engine.state() == PlaybackState::Paused {
            self.engine.seek(self.engine.position());
        }
    }

    /// Calls `listener` when the viewer starts or stops failing, from the engine's present
    /// thread, and with every try to open a sound output, from the audio thread.
    pub fn on_devices(&self, listener: impl Fn(DeviceReport) + Send + Sync + 'static) {
        let listener: Arc<OnDevices> = Arc::new(Box::new(listener));
        *lock(&self.sink.on_devices) = Some(Arc::clone(&listener));
        self.engine
            .on_sound(move |sound| listener(DeviceReport::Sound(sound)));
    }

    /// Whether the viewer failed to show the last picture.
    pub fn viewer_fails(&self) -> bool {
        self.sink.failing.load(Ordering::Acquire)
    }

    /// Looks for a sound output now; the answer goes to [`PlaybackHub::on_devices`].
    pub fn try_sound(&self) {
        self.engine.try_sound();
    }

    /// Gives playback that runs without sound its sound back, now that an output works.
    pub fn join_sound(&self) {
        if self.engine.state() == PlaybackState::Playing && !self.engine.audio_driven() {
            self.engine.pause();
            self.engine.play();
        }
    }

    /// Calls `listener` from the engine's present thread when playback becomes at risk or
    /// recovers, or the preview quality changes. Never per frame.
    pub fn on_health(&self, listener: impl Fn(PlaybackHealth) + Send + Sync + 'static) {
        self.engine.on_health(listener);
    }

    /// The project closed: playback stops, every decoder closes and the viewer lets go of
    /// its frame. Both programs are forgotten; loading new ones starts afresh.
    pub fn clear(&self) {
        self.engine.clear();
        let mut st = self.state.borrow_mut();
        st.programs = [None, None];
        st.times = [Time::ZERO; 2];
        lock(&self.routing).expect = None;
    }

    pub fn transport(self: &Rc<Self>, slot: Slot) -> EngineTransport {
        EngineTransport {
            hub: Rc::clone(self),
            slot,
        }
    }

    /// Applies at the engine's next decoder session and resolved clip.
    pub fn set_profile(&self, profile: PowerProfile) {
        self.engine.set_profile(profile);
    }

    /// Uses `resolver` from now on (the catalog changed, or the preview quality). Reloads the
    /// program on screen when it uses one of the `changed` sources (any, for `None`), so a
    /// newly verified proxy shows at once while unrelated imports leave playback alone.
    pub fn set_resolver(
        &self,
        resolver: Arc<dyn SourceResolver>,
        changed: Option<&HashSet<MediaId>>,
    ) {
        let reload = {
            let mut st = self.state.borrow_mut();
            st.resolver = Arc::clone(&resolver);
            for slot in &mut st.programs {
                if let Some(l) = slot.take() {
                    *slot = build(l.program, &resolver);
                }
            }
            st.active
                .and_then(|a| st.programs[a as usize].clone())
                .filter(|l| changed.is_none_or(|c| uses_any(&l.program, c)))
        };
        if let Some(l) = reload {
            self.engine.set_timeline(l.seq, l.resolver);
        }
    }

    /// What the viewer shows now, if anything was presented yet.
    pub fn shown(&self) -> Option<Shown> {
        *lock(&self.sink.shown)
    }

    /// Whether the program on screen has anything to show.
    pub fn active_has_program(&self) -> bool {
        let st = self.state.borrow();
        st.active.is_some_and(|a| st.programs[a as usize].is_some())
    }

    fn is_active(&self, slot: Slot) -> bool {
        self.state.borrow().active == Some(slot)
    }

    /// Puts `slot`'s program into the engine, at its own playhead.
    fn activate(&self, slot: Slot) {
        let (old, loaded, target) = {
            let st = self.state.borrow();
            if st.active == Some(slot) {
                return;
            }
            (
                st.active,
                st.programs[slot as usize].clone(),
                st.times[slot as usize],
            )
        };
        if let Some(old) = old {
            // Pausing reports the old program's position to its own listeners.
            self.engine.pause();
            self.state.borrow_mut().times[old as usize] = self.engine.position();
        }
        self.state.borrow_mut().active = Some(slot);
        {
            let mut r = lock(&self.routing);
            r.active = Some(slot);
            r.expect = loaded.as_ref().map(|l| still_time(&l.seq, target));
        }
        if let Some(l) = loaded {
            self.engine.set_timeline(l.seq, l.resolver);
            self.engine.seek(target);
        }
    }
}

/// One program on the shared engine.
pub struct EngineTransport {
    hub: Rc<PlaybackHub>,
    slot: Slot,
}

impl std::fmt::Debug for EngineTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineTransport")
            .field("slot", &self.slot)
            .finish()
    }
}

impl Transport for EngineTransport {
    fn load(&self, program: Program) {
        let hub = &self.hub;
        let (loaded, active) = {
            let mut st = hub.state.borrow_mut();
            // The same program again (an edit or a catalog report that changed nothing it
            // shows): the engine already has it, so nothing is decoded again.
            if st.programs[self.slot as usize]
                .as_ref()
                .is_some_and(|l| l.program == program)
            {
                return;
            }
            let loaded = build(program, &st.resolver);
            st.programs[self.slot as usize] = loaded.clone();
            (loaded, st.active == Some(self.slot))
        };
        if !active {
            return;
        }
        match loaded {
            Some(l) => {
                {
                    // A pending seek now lands on the new program's frame grid.
                    let target = hub.state.borrow().times[self.slot as usize];
                    let mut r = lock(&hub.routing);
                    if r.expect.is_some() {
                        r.expect = Some(still_time(&l.seq, target));
                    }
                }
                hub.engine.set_timeline(l.seq, l.resolver);
            }
            None => hub.engine.pause(),
        }
    }

    fn unload(&self) {
        let active = {
            let mut st = self.hub.state.borrow_mut();
            st.programs[self.slot as usize] = None;
            st.active == Some(self.slot)
        };
        if active {
            // The engine keeps its last frame, but with no program the viewer hides it.
            self.hub.engine.pause();
        }
    }

    fn play(&self, rate: Rational) {
        if !rate.is_positive() {
            self.pause();
            return;
        }
        self.hub.activate(self.slot);
        if self.hub.active_has_program() {
            self.hub.engine.play();
        }
    }

    fn pause(&self) {
        if self.hub.is_active(self.slot) {
            self.hub.engine.pause();
        }
    }

    fn seek(&self, time: Time) {
        self.scrub(time, SeekIntent::Exact);
    }

    fn scrub(&self, time: Time, intent: SeekIntent) {
        let hub = &self.hub;
        let (active, loaded) = {
            let mut st = hub.state.borrow_mut();
            st.times[self.slot as usize] = time;
            (
                st.active == Some(self.slot),
                st.programs[self.slot as usize].clone(),
            )
        };
        if !active {
            return;
        }
        if let Some(l) = loaded {
            {
                let mut r = lock(&hub.routing);
                if r.expect.is_some() {
                    r.expect = Some(still_time(&l.seq, time));
                }
            }
            hub.engine.scrub(time, intent);
        }
    }

    fn frame_at(&self, time: Time) -> Time {
        let st = self.hub.state.borrow();
        st.programs[self.slot as usize]
            .as_ref()
            .map_or(time, |l| still_time(&l.seq, time))
    }

    fn status(&self) -> TransportStatus {
        if self.hub.is_active(self.slot) && self.hub.active_has_program() {
            let rate = if self.hub.engine.state() == PlaybackState::Playing {
                Rational::ONE
            } else {
                Rational::ZERO
            };
            TransportStatus {
                time: self.hub.engine.position(),
                rate,
            }
        } else {
            TransportStatus {
                time: self.hub.state.borrow().times[self.slot as usize],
                rate: Rational::ZERO,
            }
        }
    }

    fn subscribe(&self, listener: Listener) -> TransportSubscription {
        let id = {
            let mut r = lock(&self.hub.routing);
            let id = r.next_id;
            r.next_id += 1;
            r.listeners[self.slot as usize].push((id, Arc::new(listener)));
            id
        };
        let routing = Arc::downgrade(&self.hub.routing);
        let slot = self.slot;
        TransportSubscription::new(move || {
            if let Some(r) = routing.upgrade() {
                lock(&r).listeners[slot as usize].retain(|(i, _)| *i != id);
            }
        })
    }

    fn supports_rate(&self, rate: Rational) -> bool {
        rate.is_zero() || rate == Rational::ONE
    }

    fn activate(&self) {
        self.hub.activate(self.slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    use fc_power::{MachineInfo, PowerObservation, UserOverride, decide};

    #[test]
    fn source_programs_are_whole_frames_with_sound_when_there_is_some() {
        let rate = FrameRate::FPS_24;
        let half = rate.frame_duration().scale(Rational::new(1, 2));
        // 2.5 frames long: two whole frames.
        let d = rate.time_of_frame(2) + half;
        let (seq, local) = source_sequence(rate, d, true, true, half).unwrap();
        assert_eq!(seq.duration(), rate.time_of_frame(2));
        assert_eq!(seq.tracks_of(TrackKind::Video).count(), 1);
        assert_eq!(seq.tracks_of(TrackKind::Audio).count(), 1);
        // Each frame shows the picture on screen in the middle of its sound.
        let m = seq.at(rate.time_of_frame(1));
        assert_eq!(m.video[0].media, local);
        assert_eq!(m.video[0].source_time, rate.time_of_frame(1) + half);
        assert_eq!(m.audio.len(), 1);
        assert_eq!(m.audio[0].source_time, rate.time_of_frame(1));
        let (silent, _) = source_sequence(rate, d, true, false, half).unwrap();
        assert_eq!(silent.tracks_of(TrackKind::Audio).count(), 0);
        // Music: no picture track, so the viewer shows nothing rather than a missing clip.
        let (music, local) = source_sequence(rate, d, false, true, half).unwrap();
        assert_eq!(music.tracks_of(TrackKind::Video).count(), 0);
        assert_eq!(music.duration(), rate.time_of_frame(2));
        assert_eq!(music.at(Time::ZERO).audio[0].media, local);
        // Shorter than a frame: nothing to play.
        assert!(source_sequence(rate, half, true, true, half).is_none());
    }

    #[derive(Debug)]
    struct One(MediaId);
    impl SourceResolver for One {
        fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            (media == self.0).then(|| ResolvedSource {
                path: "x.mov".into(),
                stream: 0,
                rotation: 0,
                color: fc_render::ColorSetup::from_profile(
                    fc_color::ProfileRegistry::with_builtins()
                        .get("rec709")
                        .unwrap(),
                    None,
                    None,
                    fc_color::BitDepth::new(8).unwrap(),
                ),
                start: Time::ZERO,
                audio_stream: None,
                pixel_aspect: (1, 1),
                is_proxy: true,
            })
        }
        fn original(&self, media: MediaId) -> Option<ResolvedSource> {
            self.preview(media, PreviewCeiling::ProxyAtViewerSize)
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            None
        }
        fn audio(&self, media: MediaId, _: bool) -> Option<AudioSource> {
            (media == self.0).then(|| AudioSource {
                path: "x.wav".into(),
                stream: 0,
                start: Time::ZERO,
                format: None,
            })
        }
    }

    #[test]
    fn remap_resolves_only_the_local_id() {
        let r = Remap {
            local: MediaId(1),
            media: MediaId(7),
            inner: Arc::new(One(MediaId(7))),
        };
        assert!(
            r.preview(MediaId(1), PreviewCeiling::ProxyAtViewerSize)
                .is_some()
        );
        assert!(r.original(MediaId(1)).is_some());
        // Its sound comes from where the catalog says, not from the picture's file.
        assert_eq!(r.audio(MediaId(1), false).unwrap().path, Path::new("x.wav"));
        assert!(r.audio(MediaId(7), false).is_none());
        assert!(
            r.preview(MediaId(7), PreviewCeiling::ProxyAtViewerSize)
                .is_none()
        );
    }

    #[test]
    fn still_times_snap_and_clamp() {
        let rate = FrameRate::FPS_24;
        let (seq, _) =
            source_sequence(rate, rate.time_of_frame(10), true, false, Time::ZERO).unwrap();
        assert_eq!(
            still_time(&seq, rate.time_of_frame(3) + Time::from_secs_int(0)),
            rate.time_of_frame(3)
        );
        let mid = rate.time_of_frame(3) + rate.frame_duration().scale(Rational::new(1, 2));
        assert_eq!(still_time(&seq, mid), rate.time_of_frame(3));
        assert_eq!(
            still_time(&seq, Time::from_secs_int(100)),
            rate.time_of_frame(9)
        );
        // A source two and a half frames long plays two: its last picture is frame 1, also
        // for a seek to the half frame the UI's scrub bar still reaches.
        let half = rate.time_of_frame(2) + rate.frame_duration().scale(Rational::new(1, 2));
        let (short, _) = source_sequence(rate, half, true, false, Time::ZERO).unwrap();
        assert_eq!(
            still_time(&short, rate.time_of_frame(2)),
            rate.time_of_frame(1)
        );
    }

    fn recorder(routing: &Arc<Mutex<Routing>>, slot: Slot) -> mpsc::Receiver<TransportStatus> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        lock(routing).listeners[slot as usize].push((
            0,
            Arc::new(Box::new(move |s| {
                let _ = lock(&tx).send(s);
            }) as Listener),
        ));
        rx
    }

    #[test]
    fn positions_go_to_the_program_on_screen_and_stale_ones_are_dropped() {
        let routing = Arc::new(Mutex::new(Routing::default()));
        let timeline = recorder(&routing, Slot::Timeline);
        let source = recorder(&routing, Slot::Source);
        let t = Time::from_secs_int;

        // Nothing active: nobody hears anything.
        route(&routing, t(1), PlaybackState::Paused);
        assert!(timeline.try_recv().is_err() && source.try_recv().is_err());

        lock(&routing).active = Some(Slot::Timeline);
        route(&routing, t(2), PlaybackState::Playing);
        assert_eq!(
            timeline.try_recv().unwrap(),
            TransportStatus {
                time: t(2),
                rate: Rational::ONE
            }
        );

        // Switch to the source at 5 s: a late timeline frame (3 s) is dropped, the requested
        // still is delivered, and after it everything flows again.
        {
            let mut r = lock(&routing);
            r.active = Some(Slot::Source);
            r.expect = Some(t(5));
        }
        route(&routing, t(3), PlaybackState::Paused);
        assert!(source.try_recv().is_err() && timeline.try_recv().is_err());
        route(&routing, t(5), PlaybackState::Paused);
        assert_eq!(
            source.try_recv().unwrap(),
            TransportStatus {
                time: t(5),
                rate: Rational::ZERO
            }
        );
        route(&routing, t(6), PlaybackState::Paused);
        assert_eq!(source.try_recv().unwrap().time, t(6));
        // Playing always counts: the program on screen is running.
        lock(&routing).expect = Some(t(9));
        route(&routing, t(7), PlaybackState::Playing);
        assert_eq!(source.try_recv().unwrap().time, t(7));
        assert!(lock(&routing).expect.is_none());
    }

    /// A sink that only counts, so the engine runs without a GPU or a window.
    #[derive(Debug, Default)]
    struct CountingSink {
        gaps: std::sync::atomic::AtomicUsize,
    }
    impl VideoSink for CountingSink {
        fn show(&self, _: VideoFrame, _: RenderLook) -> Result<SinkPresent, String> {
            Ok(SinkPresent::default())
        }
        fn show_gap(&self) -> Result<SinkPresent, String> {
            self.gaps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(SinkPresent::default())
        }
    }

    #[test]
    fn hidden_windows_skip_drawing_and_remember_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let inner = Arc::new(CountingSink::default());
        let state = Arc::new(SinkState::default());
        let sink = StatusSink {
            inner: inner.clone(),
            state: Arc::clone(&state),
        };
        sink.show_gap().unwrap();
        assert_eq!(inner.gaps.load(SeqCst), 1);
        assert!(!state.missed.load(SeqCst));
        state.hidden.store(true, SeqCst);
        sink.show_gap().unwrap();
        assert_eq!(inner.gaps.load(SeqCst), 1, "nothing is drawn while hidden");
        assert!(state.missed.load(SeqCst));
        assert_eq!(*lock(&state.shown), Some(Shown::Gap));
    }

    /// A viewer whose device can be taken away.
    #[derive(Default)]
    struct FragileSink {
        broken: AtomicBool,
    }
    impl VideoSink for FragileSink {
        fn show(&self, _: VideoFrame, _: RenderLook) -> Result<SinkPresent, String> {
            self.show_gap()
        }
        fn show_gap(&self) -> Result<SinkPresent, String> {
            if self.broken.load(Ordering::SeqCst) {
                Err("the graphics card was reset".to_string())
            } else {
                Ok(SinkPresent::default())
            }
        }
    }

    /// The viewer says once that it fails and once that it works again, and asking for the
    /// picture again is what finds out while paused.
    #[test]
    fn a_failing_viewer_is_reported_until_a_picture_shows_again() {
        let profile = decide(
            &PowerObservation::DESKTOP,
            UserOverride::Automatic,
            MachineInfo::detect(),
        );
        let sink = Arc::new(FragileSink::default());
        let hub = PlaybackHub::new(
            sink.clone(),
            ProviderRegistry::new(),
            profile,
            Arc::new(One(MediaId(999))),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let (tx, reports) = mpsc::channel();
        let tx = Mutex::new(tx);
        hub.on_devices(move |r| {
            let _ = lock(&tx).send(r);
        });
        let shown = |t: Time| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while hub.engine.position() != t && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let rate = FrameRate::FPS_24;
        let (seq, _) =
            source_sequence(rate, Time::from_secs_int(10), true, false, Time::ZERO).unwrap();
        let timeline = hub.transport(Slot::Timeline);
        timeline.load(Program::Timeline(seq));
        timeline.activate();
        shown(Time::ZERO);
        assert!(!hub.viewer_fails());

        sink.broken.store(true, Ordering::SeqCst);
        timeline.seek(rate.time_of_frame(5));
        let report = reports.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            report,
            DeviceReport::Video(Err("the graphics card was reset".to_string()))
        );
        assert!(hub.viewer_fails());
        // Failing again is nothing new.
        timeline.seek(rate.time_of_frame(6));
        shown(rate.time_of_frame(6));

        // It works again, but nobody asked it for a picture yet.
        sink.broken.store(false, Ordering::SeqCst);
        hub.redraw();
        let report = reports.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(report, DeviceReport::Video(Ok(())));
        assert!(!hub.viewer_fails());
        assert!(reports.try_recv().is_err());
    }

    #[test]
    fn programs_switch_on_one_engine_and_keep_their_playheads() {
        let profile = decide(
            &PowerObservation::DESKTOP,
            UserOverride::Automatic,
            MachineInfo::detect(),
        );
        let sink = Arc::new(CountingSink::default());
        // No sources resolve: every frame is an offline gap, which is enough to follow the
        // engine's positions without footage.
        let resolver: Arc<dyn SourceResolver> = Arc::new(One(MediaId(999)));
        let hub = PlaybackHub::new(
            sink.clone(),
            ProviderRegistry::new(),
            profile,
            resolver,
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let timeline = hub.transport(Slot::Timeline);
        let source = hub.transport(Slot::Source);
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let _sub_t = timeline.subscribe(Box::new({
            let tx = Mutex::new(lock(&tx).clone());
            move |s| {
                let _ = lock(&tx).send((Slot::Timeline, s));
            }
        }));
        let _sub_s = source.subscribe(Box::new(move |s| {
            let _ = lock(&tx).send((Slot::Source, s));
        }));
        let wait_for = |slot: Slot, time: Time| {
            loop {
                let (s, status) = rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("engine position");
                if s == slot && status.time == time {
                    break;
                }
            }
        };

        let rate = FrameRate::FPS_24;
        let (seq, _) =
            source_sequence(rate, Time::from_secs_int(10), true, true, Time::ZERO).unwrap();
        timeline.load(Program::Timeline(seq.clone()));
        source.load(Program::Source {
            media: MediaId(3),
            frame_rate: rate,
            duration: Time::from_secs_int(4),
            has_video: true,
            has_audio: false,
            offset: Time::ZERO,
        });
        assert!(!hub.active_has_program());

        timeline.activate();
        timeline.seek(rate.time_of_frame(48));
        wait_for(Slot::Timeline, rate.time_of_frame(48));
        assert_eq!(hub.shown(), Some(Shown::Gap));
        assert_eq!(timeline.status().time, rate.time_of_frame(48));

        // The source keeps its own playhead; switching shows it, switching back restores the
        // timeline's.
        source.seek(rate.time_of_frame(30));
        assert_eq!(
            source.status(),
            TransportStatus {
                time: rate.time_of_frame(30),
                rate: Rational::ZERO
            }
        );
        source.activate();
        wait_for(Slot::Source, rate.time_of_frame(30));
        assert_eq!(source.status().time, rate.time_of_frame(30));
        timeline.activate();
        wait_for(Slot::Timeline, rate.time_of_frame(48));
        assert_eq!(source.status().time, rate.time_of_frame(30));
        assert!(sink.gaps.load(std::sync::atomic::Ordering::SeqCst) >= 3);

        // Minimized or covered: a seek draws nothing (the engine holds the frame, and the sink
        // skips anything already on its way). Seen again, the held frame is drawn and its
        // position reported.
        let drawn = || sink.gaps.load(std::sync::atomic::Ordering::SeqCst);
        let before = drawn();
        hub.set_on_screen(false);
        timeline.seek(rate.time_of_frame(50));
        assert_eq!(drawn(), before, "nothing reaches the viewer while hidden");
        hub.set_on_screen(true);
        wait_for(Slot::Timeline, rate.time_of_frame(50));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while drawn() == before && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(drawn() > before, "the held frame is drawn once seen");
        timeline.seek(rate.time_of_frame(48));
        wait_for(Slot::Timeline, rate.time_of_frame(48));

        // A seek past the end shows the last frame, and the transport says so before the
        // engine reports it: the UI waits for that frame, not for the time it asked for.
        let past = Time::from_secs_int(100);
        let last = rate.time_of_frame(239);
        assert_eq!(timeline.frame_at(past), last);
        assert_eq!(
            timeline.frame_at(rate.time_of_frame(48)),
            rate.time_of_frame(48)
        );
        timeline.seek(past);
        wait_for(Slot::Timeline, last);
        timeline.seek(rate.time_of_frame(48));
        wait_for(Slot::Timeline, rate.time_of_frame(48));

        // A drag of the playhead ends on the frame it was let go at, also when that is the
        // frame the last move asked for.
        for frame in [60, 90, 30] {
            timeline.scrub(rate.time_of_frame(frame), SeekIntent::Dragging);
        }
        timeline.scrub(rate.time_of_frame(30), SeekIntent::Settle);
        wait_for(Slot::Timeline, rate.time_of_frame(30));
        timeline.scrub(rate.time_of_frame(48), SeekIntent::Dragging);
        wait_for(Slot::Timeline, rate.time_of_frame(48));

        // The same program again keeps it; unloading leaves nothing to show or play, and the
        // playhead stays where it was.
        timeline.load(Program::Timeline(seq));
        assert!(hub.active_has_program());
        timeline.unload();
        assert!(!hub.active_has_program());
        timeline.play(Rational::ONE);
        assert_eq!(
            timeline.status(),
            TransportStatus {
                time: rate.time_of_frame(48),
                rate: Rational::ZERO
            }
        );

        // Only 1x forward is native.
        assert!(timeline.supports_rate(Rational::ONE));
        assert!(!timeline.supports_rate(Rational::from_int(2)));
        assert!(!timeline.supports_rate(-Rational::ONE));
    }
}
