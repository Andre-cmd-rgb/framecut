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

use fc_core::{ClipId, FrameRate, MediaId, Rational, Rounding, Time};
use fc_media::{DecodePath, FallbackCause, GpuDevice, ProviderRegistry};
use fc_playback::grade::GradeParams;
use fc_playback::plan::{FramePlan, Target};
use fc_playback::trace::SeekIntent;
use fc_playback::{
    AudioSource, Engine, EngineConfig, PlaybackHealth, PlaybackState, PreviewQuality,
    ResolvedSource, SinkError, SinkPresent, SourceResolver, VideoSink,
};
use fc_power::{PowerProfile, PreviewCeiling};
use fc_render::OutputEncoding;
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
    /// Titles or colors only.
    Graphics,
    /// The topmost file's frame, with whatever is over and under it.
    Frame {
        /// Decoded by the GPU rather than on the CPU.
        gpu: bool,
        /// Why not by the GPU, or why its frames were copied through memory.
        fallback: Option<FallbackCause>,
        width: u32,
        height: u32,
    },
}

impl Shown {
    fn of(plan: &FramePlan<'_>) -> Shown {
        match plan.top_picture() {
            Some(picture) => {
                let frame = picture.frame.frame();
                Shown::Frame {
                    gpu: matches!(picture.decoded.path, DecodePath::Hardware { .. }),
                    fallback: picture.decoded.fallback_reason.as_ref().map(|f| f.cause),
                    width: frame.visible.width,
                    height: frame.visible.height,
                }
            }
            None if plan.is_gap() => Shown::Gap,
            None => Shown::Graphics,
        }
    }

    /// Of two pictures side by side: the first with something to see. `None` while one that
    /// may have something isn't there yet.
    fn of_pair(plans: [Option<&FramePlan<'_>>; 2]) -> Option<Shown> {
        let shown = plans.map(|p| p.map(Shown::of));
        let seen = shown.iter().flatten().find(|s| **s != Shown::Gap);
        match seen {
            Some(shown) => Some(*shown),
            None => shown.iter().all(Option::is_some).then_some(Shown::Gap),
        }
    }
}

type OnDevices = Box<dyn Fn(DeviceReport) + Send + Sync>;
type OnShown = Arc<dyn Fn() + Send + Sync>;

/// What is known of the viewer, shared by the engine's threads and the UI.
#[derive(Default)]
struct SinkState {
    shown: Mutex<Option<Shown>>,
    on_shown: Mutex<Option<OnShown>>,
    trouble: Mutex<Trouble>,
    /// The viewer shows no video: [`Trouble`] of either kind.
    failing: AtomicBool,
}

/// Why the viewer may show no video, and who hears when that changes.
#[derive(Default)]
struct Trouble {
    /// The last picture couldn't be drawn.
    undrawn: bool,
    /// The engine found the graphics device lost, maybe while decoding, and waits for another.
    lost: bool,
    on_devices: Option<Arc<OnDevices>>,
}

/// Passes frames to the platform viewer and remembers what it showed, for the status bar.
struct StatusSink {
    inner: Arc<dyn VideoSink>,
    state: Arc<SinkState>,
}

impl SinkState {
    /// Takes note of what is on screen now, and tells whoever asked when that changed.
    fn set_shown(&self, shown: Shown) {
        let before = lock(&self.shown).replace(shown);
        if before != Some(shown) {
            let listener = lock(&self.on_shown).clone();
            if let Some(tell) = listener {
                tell();
            }
        }
    }

    /// Takes note of a picture that was drawn, or why it wasn't.
    fn note(&self, result: &Result<SinkPresent, SinkError>) {
        let why = result.as_ref().err().map(SinkError::to_string);
        self.change(why.as_deref(), |t| t.undrawn = why.is_some());
    }

    /// Takes note of the graphics device: lost (why), or replaced.
    fn note_device(&self, lost: Option<&str>) {
        self.change(lost, |t| {
            t.lost = lost.is_some();
            // What failed on the old device says nothing about the new one, which may have
            // nothing to draw yet.
            t.undrawn &= t.lost;
        });
    }

    /// Reports the viewer when it starts or stops failing, not for every picture. Told in the
    /// order it happened: the listener runs under the lock, so it must not wait.
    fn change(&self, why: Option<&str>, change: impl FnOnce(&mut Trouble)) {
        let mut trouble = lock(&self.trouble);
        change(&mut trouble);
        let fails = trouble.lost || trouble.undrawn;
        if self.failing.swap(fails, Ordering::AcqRel) != fails
            && let Some(tell) = &trouble.on_devices
        {
            let why = why.filter(|_| fails);
            tell(DeviceReport::Video(
                why.map_or(Ok(()), |why| Err(why.to_string())),
            ));
        }
    }
}

impl VideoSink for StatusSink {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        self.inner.device()
    }

    fn target(&self, output: OutputEncoding) -> Target {
        self.inner.target(output)
    }

    fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), SinkError> {
        self.inner.prepare_plan(plan)
    }

    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        let result = self.inner.show_plan(plan);
        // For another target nothing was drawn: the engine draws it again.
        if !matches!(result, Err(SinkError::TargetChanged)) {
            let shown = result.as_ref().map_or(Shown::Gap, |_| Shown::of(plan));
            self.state.set_shown(shown);
            self.state.note(&result);
        }
        result
    }

    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        self.state.set_shown(Shown::Gap);
        let result = self.inner.show_gap();
        self.state.note(&result);
        result
    }

    fn pair_target(&self, output: OutputEncoding) -> Option<Target> {
        self.inner.pair_target(output)
    }

    fn show_pair(&self, plans: [Option<&FramePlan<'_>>; 2]) -> Result<SinkPresent, SinkError> {
        let result = self.inner.show_pair(plans);
        match &result {
            Ok(_) => {
                if let Some(shown) = Shown::of_pair(plans) {
                    self.state.set_shown(shown);
                }
            }
            // As in `show_plan`.
            Err(SinkError::TargetChanged) => return result,
            Err(_) => self.state.set_shown(Shown::Gap),
        }
        self.state.note(&result);
        result
    }

    /// The engine steps preview quality down while frames are at risk; the viewer does the
    /// rendering, so the request goes straight through.
    fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
        self.inner.set_preview_quality(quality, redraw)
    }

    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.inner.on_target_change(listener);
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
        let s = Arc::clone(&state);
        engine.on_device_loss(move |lost| s.note_device(lost));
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
    /// on; seen again, it resumes at the clock's frame, or draws the paused frame if that
    /// changed.
    pub fn set_on_screen(&self, on_screen: bool) {
        self.engine.set_video_visible(on_screen);
    }

    /// Shows `clip` of the timeline graded with `grade` while it is dragged, for every move:
    /// only the latest counts, and it reaches the next frame shown (see
    /// [`Engine::preview_grades`]). The source viewer shows no grades.
    pub fn preview_grade(&self, clip: ClipId, grade: &GradeParams) {
        if self.is_active(Slot::Timeline) {
            self.engine.preview_grades(&[(clip, grade.clone())]);
        }
    }

    /// Ends the preview, after the edit is loaded if there was one: the timeline's own grades
    /// show again, without the one before flashing up.
    pub fn end_grade_preview(&self) {
        self.engine.end_grade_preview();
    }

    /// Shows the timeline without its grades, to compare, or with them again.
    pub fn set_grade_bypass(&self, bypass: bool) {
        self.engine.set_grade_bypass(bypass);
    }

    /// Asks for the frame on screen again while paused; playing, the next one is on its way,
    /// or comes once there is a graphics device, which is looked for again.
    pub fn redraw(&self) {
        self.engine.try_device();
        if self.active_has_program() && self.engine.state() == PlaybackState::Paused {
            self.engine.seek(self.engine.position());
        }
    }

    /// Calls `listener` when the viewer starts or stops failing, from the engine's threads, and
    /// with every try to open a sound output and news of files too slow for their sound, from
    /// the audio thread. It must not wait or call this again.
    pub fn on_devices(&self, listener: impl Fn(DeviceReport) + Send + Sync + 'static) {
        let listener: Arc<OnDevices> = Arc::new(Box::new(listener));
        lock(&self.sink.trouble).on_devices = Some(Arc::clone(&listener));
        let late = Arc::clone(&listener);
        self.engine
            .on_late_sound(move |news| late(DeviceReport::LateSound(news)));
        self.engine
            .on_sound(move |sound| listener(DeviceReport::Sound(sound)));
    }

    /// Whether the viewer failed to show the last picture, or has no graphics device.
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
    /// its frame. Both programs are forgotten; loading new ones starts afresh. Their listeners
    /// hear that nothing plays: the engine says nothing about a program it no longer has.
    pub fn clear(&self) {
        self.engine.clear();
        self.engine.set_grade_bypass(false);
        let mut st = self.state.borrow_mut();
        st.active = None;
        st.programs = [None, None];
        st.times = [Time::ZERO; 2];
        let mut r = lock(&self.routing);
        r.active = None;
        r.expect = None;
        let stopped = TransportStatus {
            time: Time::ZERO,
            rate: Rational::ZERO,
        };
        for (_, l) in r.listeners.iter().flatten() {
            l(stopped);
        }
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

    /// Shows the LUT files as they are now, if another program replaced one.
    pub fn look_at_luts(&self) {
        self.engine.look_at_luts();
    }

    /// Calls `listener` from the engine's threads when what the viewer shows changes: at once,
    /// also when no position comes with it (a frame passed in a drag, the paused picture drawn
    /// again by a viewer that works again). Not for every frame. It must not wait.
    pub fn on_shown(&self, listener: impl Fn() + Send + Sync + 'static) {
        *lock(&self.sink.on_shown) = Some(Arc::new(listener));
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
        let old = self.state.borrow().active;
        if old == Some(slot) {
            return;
        }
        if let Some(old) = old {
            self.leave(old);
        }
        self.state.borrow_mut().active = Some(slot);
        self.enter(slot);
    }

    /// The engine is about to lose the program on screen, `slot`'s if it has one: pauses it and
    /// keeps its playhead.
    fn leave(&self, slot: Slot) {
        // Pausing reports the program's position to its own listeners.
        self.engine.pause();
        let mut st = self.state.borrow_mut();
        // Without one, the engine still has the program before it.
        if st.programs[slot as usize].is_some() {
            st.times[slot as usize] = self.engine.position();
        }
        drop(st);
        // Clip ids of the other program are its own.
        self.engine.end_grade_preview();
    }

    /// Gives the engine the program of `slot`, which is on screen, at its own playhead.
    fn enter(&self, slot: Slot) {
        let (loaded, target) = {
            let st = self.state.borrow();
            let slot = slot as usize;
            (st.programs[slot].clone(), st.times[slot])
        };
        {
            let mut r = lock(&self.routing);
            // Without a program, what the engine still reports is the one's before it.
            r.active = loaded.as_ref().map(|_| slot);
            r.expect = loaded.as_ref().map(|l| still_time(&l.seq, target));
        }
        match loaded {
            Some(l) => {
                self.engine.set_timeline(l.seq, l.resolver);
                self.engine.seek(target);
            }
            // The engine keeps the old one: the next to load must not be shown as its pair.
            None => self.engine.end_pair(),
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
        let (loaded, had, active) = {
            let st = hub.state.borrow();
            // The same program again (an edit or a catalog report that changed nothing it
            // shows): the engine already has it, so nothing is decoded again.
            let before = &st.programs[self.slot as usize];
            if before.as_ref().is_some_and(|l| l.program == program) {
                return;
            }
            let loaded = build(program, &st.resolver);
            (loaded, before.is_some(), st.active == Some(self.slot))
        };
        let Some(l) = loaded else {
            return self.unload();
        };
        hub.state.borrow_mut().programs[self.slot as usize] = Some(l.clone());
        if !active {
            return;
        }
        if !had {
            // The engine has another program, or none.
            return hub.enter(self.slot);
        }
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

    fn unload(&self) {
        let hub = &self.hub;
        let active = hub.is_active(self.slot);
        if active {
            // The engine keeps its last frame, but with no program the viewer hides it.
            hub.leave(self.slot);
        }
        hub.state.borrow_mut().programs[self.slot as usize] = None;
        if active {
            hub.enter(self.slot);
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

    fn show_pair(&self, left: Time, right: Time) -> bool {
        self.hub.is_active(self.slot)
            && self.hub.active_has_program()
            && self.hub.engine.show_pair(left, right)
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
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;
    use std::time::Duration;

    use fc_playback::FileVersion;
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
                version: None,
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
                rounded: None,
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
        /// More than its picture says, as for a file without one.
        fn audio(&self, media: MediaId, _: bool) -> Option<AudioSource> {
            (media == self.0).then(|| AudioSource {
                path: "x.wav".into(),
                version: None,
                stream: 1,
                start: Time::ZERO,
                format: Some(fc_media::AudioFormat::STEREO_48K),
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
        // The sound comes from the resolver itself, not from what the picture says.
        assert_eq!(
            r.audio(MediaId(1), false),
            One(MediaId(7)).audio(MediaId(7), false)
        );
        assert!(r.audio(MediaId(1), true).is_some());
        assert_eq!(r.audio(MediaId(7), false), None);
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
        fn target(&self, output: OutputEncoding) -> Target {
            Target {
                width: 640,
                height: 360,
                finish: fc_render::Finish {
                    output,
                    dither_bits: Some(8),
                },
                matte: [0.0; 3],
                device: 1,
                surface: 1,
            }
        }
        fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            if plan.is_gap() {
                self.gaps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(SinkPresent::default())
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
            Ok(SinkPresent::default())
        }
    }

    /// `len` frames of a color from frame `at` on, nothing before it.
    fn color(rate: FrameRate, at: i64, len: i64) -> Sequence {
        let mut p = Project::new();
        let seq = p.add_sequence("t", rate);
        let add = Edit::AddTrack {
            kind: TrackKind::Video,
            index: None,
        };
        let track = p.apply(seq, add).unwrap().track.unwrap();
        p.apply(
            seq,
            Edit::PlaceGenerator {
                tracks: vec![track],
                placement: fc_timeline::Placement::Overwrite(rate.time_of_frame(at)),
                generator: fc_timeline::Generator::solid_color([1.0, 0.0, 0.0]),
                duration: rate.time_of_frame(len),
            },
        )
        .unwrap();
        p.sequence(seq).unwrap().clone()
    }

    #[test]
    fn titles_and_colors_alone_are_something_to_show() {
        let profile = decide(
            &PowerObservation::DESKTOP,
            UserOverride::Automatic,
            MachineInfo::detect(),
        );
        let hub = PlaybackHub::new(
            Arc::new(CountingSink::default()),
            ProviderRegistry::new(),
            profile,
            Arc::new(One(MediaId(999))),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let rate = FrameRate::FPS_24;
        let timeline = hub.transport(Slot::Timeline);
        timeline.load(Program::Timeline(color(rate, 10, 10)));
        timeline.activate();
        let shows = |what: Shown| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while hub.shown() != Some(what) {
                assert!(std::time::Instant::now() < deadline, "{:?}", hub.shown());
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        shows(Shown::Gap);
        timeline.seek(rate.time_of_frame(12));
        shows(Shown::Graphics);
        timeline.seek(rate.time_of_frame(2));
        shows(Shown::Gap);
    }

    /// [`CountingSink`] with room for two pictures.
    #[derive(Debug, Default)]
    struct Split {
        single: CountingSink,
        /// Told of every single picture.
        singles: Mutex<Option<mpsc::Sender<()>>>,
    }
    impl VideoSink for Split {
        fn target(&self, output: OutputEncoding) -> Target {
            self.single.target(output)
        }
        fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            if let Some(singles) = &*lock(&self.singles) {
                let _ = singles.send(());
            }
            self.single.show_plan(plan)
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
            self.single.show_gap()
        }
        fn pair_target(&self, output: OutputEncoding) -> Option<Target> {
            Some(self.single.target(output))
        }
        fn show_pair(&self, _: [Option<&FramePlan<'_>>; 2]) -> Result<SinkPresent, SinkError> {
            Ok(SinkPresent::default())
        }
    }

    /// Two pictures side by side are something to show as soon as one is, and the playhead
    /// stays. Only the program on screen can ask for them.
    #[test]
    fn two_pictures_are_shown_for_the_program_on_screen() {
        let hub = PlaybackHub::new(
            Arc::new(Split::default()),
            ProviderRegistry::new(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(One(MediaId(999))),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let shows = |what: Shown| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while hub.shown() != Some(what) {
                assert!(std::time::Instant::now() < deadline, "{:?}", hub.shown());
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let at = |n| FrameRate::FPS_24.time_of_frame(n);
        let timeline = hub.transport(Slot::Timeline);
        assert!(!timeline.show_pair(at(9), at(10)), "not on screen");
        timeline.activate();
        assert!(!timeline.show_pair(at(9), at(10)), "no program");
        timeline.load(Program::Timeline(color(FrameRate::FPS_24, 10, 10)));
        timeline.seek(at(3));
        shows(Shown::Gap);
        assert!(!hub.transport(Slot::Source).show_pair(at(9), at(10)));
        assert!(timeline.show_pair(at(9), at(10)));
        shows(Shown::Graphics);
        assert!(timeline.show_pair(at(1), at(2)));
        shows(Shown::Gap);
        assert_eq!(timeline.status().time, at(3));
        timeline.seek(at(12));
        shows(Shown::Graphics);
        assert_eq!(timeline.status().time, at(12));
    }

    /// They are the program's that asked for them: another one starts with its own picture,
    /// also when it comes some time after its viewer.
    #[test]
    fn two_pictures_go_with_their_program() {
        let sink = Arc::new(Split::default());
        let hub = PlaybackHub::new(
            sink.clone(),
            ProviderRegistry::new(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(One(MediaId(999))),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let (tx, singles) = mpsc::channel();
        *lock(&sink.singles) = Some(tx);
        let single = || singles.recv_timeout(Duration::from_secs(10));
        let rate = FrameRate::FPS_24;
        let at = |n| rate.time_of_frame(n);
        let timeline = hub.transport(Slot::Timeline);
        timeline.load(Program::Timeline(color(rate, 0, 10)));
        timeline.activate();
        single().unwrap();
        assert!(timeline.show_pair(at(4), at(5)));
        // The source viewer, with nothing to show yet.
        let source = hub.transport(Slot::Source);
        source.activate();
        while singles.recv_timeout(Duration::from_millis(100)).is_ok() {}
        source.load(Program::Source {
            media: MediaId(7),
            frame_rate: rate,
            duration: at(10),
            has_video: true,
            has_audio: false,
            offset: Time::ZERO,
        });
        single().expect("one picture");
    }

    /// A viewer opened on a clip whose file is missing shows nothing. Once the file is there,
    /// the clip starts at its own playhead, not at the one of the program seen before.
    #[test]
    fn a_program_that_comes_after_its_viewer_starts_at_its_own_playhead() {
        let hub = PlaybackHub::new(
            Arc::new(CountingSink::default()),
            ProviderRegistry::new(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(One(MediaId(999))),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let rate = FrameRate::FPS_24;
        let at = |n| rate.time_of_frame(n);
        let clip = |frames| Program::Source {
            media: MediaId(7),
            frame_rate: rate,
            duration: at(frames),
            has_video: true,
            has_audio: false,
            offset: Time::ZERO,
        };
        let timeline = hub.transport(Slot::Timeline);
        let source = hub.transport(Slot::Source);
        let heard = recorder(&hub.routing, Slot::Source);
        let next = || heard.recv_timeout(Duration::from_secs(10)).unwrap().time;
        timeline.load(Program::Timeline(color(rate, 0, 100)));
        timeline.activate();
        timeline.seek(at(60));
        source.unload();
        source.seek(Time::ZERO);
        source.activate();
        assert_eq!(source.status().time, Time::ZERO);
        source.load(clip(80));
        assert_eq!(source.status().time, Time::ZERO);
        assert_eq!(next(), Time::ZERO);

        // The same when the file comes while the timeline is on screen again.
        source.unload();
        timeline.activate();
        assert_eq!(timeline.status().time, at(60));
        timeline.seek(at(70));
        source.activate();
        timeline.activate();
        source.load(clip(90));
        source.activate();
        assert_eq!(source.status().time, Time::ZERO);

        // Away and back: it is where it was left.
        source.seek(at(30));
        while next() != at(30) {}
        source.unload();
        assert_eq!(source.status().time, at(30));
        source.load(clip(80));
        assert_eq!(source.status().time, at(30));
    }

    /// A viewer whose device can be taken away, and that tells nobody when it has another.
    #[derive(Default)]
    struct FragileSink {
        broken: AtomicBool,
        device: AtomicU64,
        /// Pictures and gaps it was given.
        asked: AtomicU64,
        /// It has a device but can't draw.
        undrawable: AtomicBool,
        /// Who draws again when it is asked to.
        listener: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    }
    impl VideoSink for FragileSink {
        fn target(&self, output: OutputEncoding) -> Target {
            Target {
                device: self.device.load(Ordering::SeqCst),
                ..CountingSink::default().target(output)
            }
        }
        fn show_plan(&self, _: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            self.show_gap()
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
            let broken = self.broken.load(Ordering::SeqCst);
            self.asked.fetch_add(1, Ordering::SeqCst);
            if broken {
                Err(SinkError::DeviceLost("the graphics card was reset".into()))
            } else if self.undrawable.load(Ordering::SeqCst) {
                Err(SinkError::Failed("no swap chain".into()))
            } else {
                Ok(SinkPresent::default())
            }
        }
        fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
            *lock(&self.listener) = Some(listener);
        }
    }

    /// What is shown can change without a position: the viewer repaired itself and drew the
    /// paused frame again, or a drag passes frames on its way to the one wanted.
    #[test]
    fn a_picture_that_comes_back_without_a_position_is_told() {
        let sink = Arc::new(FragileSink::default());
        let hub = PlaybackHub::new(
            sink.clone(),
            ProviderRegistry::new(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(One(MediaId(999))),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let (tx, changes) = mpsc::channel();
        let tx = Mutex::new(tx);
        hub.on_shown(move || {
            let _ = lock(&tx).send(());
        });
        let told = |what: Shown| {
            changes.recv_timeout(Duration::from_secs(10)).expect("word");
            assert_eq!(hub.shown(), Some(what));
        };
        let positions = recorder(&hub.routing, Slot::Timeline);
        let rate = FrameRate::FPS_24;
        let timeline = hub.transport(Slot::Timeline);
        timeline.load(Program::Timeline(color(rate, 0, 10)));
        timeline.activate();
        told(Shown::Graphics);
        sink.undrawable.store(true, Ordering::SeqCst);
        timeline.seek(rate.time_of_frame(5));
        told(Shown::Gap);
        while positions
            .recv_timeout(Duration::from_secs(10))
            .expect("a position")
            .time
            != rate.time_of_frame(5)
        {}

        sink.undrawable.store(false, Ordering::SeqCst);
        let redraw = lock(&sink.listener).clone().expect("the engine listens");
        redraw();
        told(Shown::Graphics);
        assert!(positions.try_recv().is_err());
        // The same again is nothing new.
        timeline.seek(rate.time_of_frame(6));
        assert!(positions.recv_timeout(Duration::from_secs(10)).is_ok());
        assert!(changes.try_recv().is_err());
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
        sink.device.fetch_add(1, Ordering::SeqCst);
        hub.redraw();
        let report = reports.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(report, DeviceReport::Video(Ok(())));
        assert!(!hub.viewer_fails());
        assert!(reports.try_recv().is_err());

        // Playing without a device, nothing is drawn that could find another: asking does.
        sink.broken.store(true, Ordering::SeqCst);
        timeline.seek(rate.time_of_frame(7));
        let report = reports.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(report, DeviceReport::Video(Err(_))));
        let wait_until = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        wait_until("the engine knows", &|| hub.engine.device_loss().is_some());
        let asked = || sink.asked.load(Ordering::SeqCst);
        let before = asked();
        timeline.play(Rational::ONE);
        wait_until("Play asks once", &|| asked() > before);
        sink.broken.store(false, Ordering::SeqCst);
        sink.device.fetch_add(1, Ordering::SeqCst);
        hub.redraw();
        let report = reports.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(report, DeviceReport::Video(Ok(())));
        assert_eq!(hub.engine.state(), PlaybackState::Playing);
        assert!(reports.try_recv().is_err());
    }

    /// The engine may find the device lost while decoding, when the last picture was fine.
    #[test]
    fn a_lost_device_and_a_failed_picture_are_one_report() {
        let state = SinkState::default();
        let (tx, reports) = mpsc::channel();
        let tx = Mutex::new(tx);
        lock(&state.trouble).on_devices = Some(Arc::new(Box::new(move |r| {
            let _ = lock(&tx).send(r);
        })));
        let fails = || state.failing.load(Ordering::Acquire);
        let failed = Err(SinkError::DeviceLost("reset".into()));
        let drawn = Ok(SinkPresent::default());

        state.note_device(Some("removed"));
        state.note(&failed);
        assert!(fails());
        // A viewer may blank itself without a device; there is still no video.
        state.note(&drawn);
        assert!(fails());
        state.note(&failed);
        // Another device, and nothing to draw on it yet.
        state.note_device(None);
        assert!(!fails());
        // A picture that can't be drawn for another reason, until one can.
        state.note(&Err(SinkError::Failed("out of memory".into())));
        assert!(fails());
        state.note(&drawn);
        assert!(!fails());
        let video = |r: Result<(), &str>| DeviceReport::Video(r.map_err(str::to_string));
        assert_eq!(
            reports.try_iter().collect::<Vec<_>>(),
            [
                video(Err("removed")),
                video(Ok(())),
                video(Err("out of memory")),
                video(Ok(()))
            ]
        );
    }

    /// A project closed while it plays: the UI hears that nothing plays any more, also when the
    /// next project is empty and no picture of it ever comes.
    #[test]
    fn a_closed_project_no_longer_plays() {
        let profile = decide(
            &PowerObservation::DESKTOP,
            UserOverride::Automatic,
            MachineInfo::detect(),
        );
        let config = EngineConfig {
            audio: false,
            ..EngineConfig::default()
        };
        let hub = PlaybackHub::new(
            Arc::new(CountingSink::default()),
            ProviderRegistry::new(),
            profile,
            Arc::new(One(MediaId(999))),
            config,
        );
        let rate = FrameRate::FPS_24;
        let source = Program::Source {
            media: MediaId(3),
            frame_rate: rate,
            duration: Time::from_secs_int(60),
            has_video: true,
            has_audio: false,
            offset: Time::ZERO,
        };
        let programs = [Program::Timeline(color(rate, 0, 1440)), source];
        for (slot, program) in [Slot::Timeline, Slot::Source].into_iter().zip(programs) {
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            let transport = hub.transport(slot);
            let _sub = transport.subscribe(Box::new(move |s| {
                let _ = lock(&tx).send(s);
            }));
            transport.load(program);
            transport.activate();
            transport.play(Rational::ONE);
            let playing = |s: TransportStatus| !s.rate.is_zero() && s.time > Time::ZERO;
            while !playing(rx.recv_timeout(Duration::from_secs(10)).expect("it plays")) {}
            hub.clear();
            let last = std::iter::from_fn(|| rx.recv_timeout(Duration::from_millis(200)).ok());
            let stopped = TransportStatus {
                time: Time::ZERO,
                rate: Rational::ZERO,
            };
            assert_eq!(last.last(), Some(stopped));
            assert_eq!(transport.status(), stopped);
        }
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

    /// The file on disk, probed again each time it is resolved.
    #[derive(Debug)]
    struct File(std::path::PathBuf);
    impl SourceResolver for File {
        fn preview(&self, _: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            Some(ResolvedSource {
                path: self.0.clone(),
                version: FileVersion::read(&self.0),
                is_proxy: false,
                ..One(MediaId(1)).original(MediaId(1))?
            })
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

    /// Keeps the bytes of the last picture.
    #[derive(Default)]
    struct Picture(Mutex<Vec<u8>>);
    impl VideoSink for Picture {
        fn target(&self, output: OutputEncoding) -> Target {
            CountingSink::default().target(output)
        }
        fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            if let Some(p) = plan.top_picture()
                && let fc_media::FrameData::Cpu(planes) = &p.frame.frame().data
            {
                *lock(&self.0) = planes.plane(1).to_vec();
            }
            Ok(SinkPresent::default())
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
            Ok(SinkPresent::default())
        }
    }

    /// Another program wrote its new version into the clip, which looks the same but for its
    /// pictures. (Windows doesn't let one take the place of a file that is open.)
    #[test]
    fn a_file_replaced_on_disk_shows_once_it_was_read_again() {
        use crate::testing::{SampleClip, TempDir, registry, write_clip};
        let dir = TempDir::new("replaced");
        let (path, other) = (dir.path().join("a.mov"), dir.path().join("b.mov"));
        let clip = SampleClip {
            frames: 8,
            sound: false,
            ..SampleClip::default()
        };
        write_clip(&path, &clip);
        write_clip(
            &other,
            &SampleClip {
                rgb: [0.8, 0.2, 0.1],
                ..clip
            },
        );
        let sink = Arc::new(Picture::default());
        let hub = PlaybackHub::new(
            sink.clone(),
            registry(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(File(path.clone())),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let wait_until = |what: &str, done: &dyn Fn(&[u8]) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !done(&lock(&sink.0)) {
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let rate = FrameRate::FPS_24;
        let source = hub.transport(Slot::Source);
        source.load(Program::Source {
            media: MediaId(1),
            frame_rate: rate,
            duration: rate.time_of_frame(8),
            has_video: true,
            has_audio: false,
            offset: Time::ZERO,
        });
        source.activate();
        wait_until("the clip", &|p| !p.is_empty());
        let first = lock(&sink.0).clone();
        source.seek(rate.time_of_frame(3));
        wait_until("frame 3", &|p| p != first);
        let before = lock(&sink.0).clone();

        let read_again = |file: &Path| {
            hub.set_resolver(
                Arc::new(File(file.to_path_buf())),
                Some(&HashSet::from([MediaId(1)])),
            );
        };
        // Another path is another file.
        read_again(&other);
        wait_until("the other file", &|p| p != before);
        let after = lock(&sink.0).clone();
        read_again(&path);
        wait_until("the clip again", &|p| p == before);

        std::fs::write(&path, std::fs::read(&other).unwrap()).unwrap();
        read_again(&path);
        wait_until("the new version", &|p| p == after);
    }

    /// While the device is lost the clock and the sound go on, so the playhead must too.
    #[test]
    fn the_playhead_moves_on_without_a_device() {
        let sink = Arc::new(FragileSink::default());
        let hub = PlaybackHub::new(
            sink.clone(),
            ProviderRegistry::new(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(One(MediaId(999))),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let positions = recorder(&hub.routing, Slot::Timeline);
        let rate = FrameRate::FPS_24;
        let timeline = hub.transport(Slot::Timeline);
        timeline.load(Program::Timeline(color(rate, 0, 24 * 60)));
        timeline.activate();
        timeline.play(Rational::ONE);
        std::thread::sleep(Duration::from_millis(300));
        sink.broken.store(true, Ordering::SeqCst);
        let redraw = lock(&sink.listener).clone().expect("the engine listens");
        redraw();
        std::thread::sleep(Duration::from_millis(500));
        assert!(hub.engine.device_loss().is_some());
        let _ = positions.try_iter().count();
        std::thread::sleep(Duration::from_secs(1));
        let told = positions.try_iter().count();
        assert!(told > 0, "none in a second, at {:?}", hub.engine.position());
    }
}
