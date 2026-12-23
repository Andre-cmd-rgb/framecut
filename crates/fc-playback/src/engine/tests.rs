//! Tests of the engine with fake files and a fake screen.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use fc_core::{FrameRate, MediaId, Rational};
use fc_media::{
    AudioFormat, AudioSession, ChromaSubsampling, ColorTags, CpuPlanes, DecodePath,
    DecodePreferences, FrameData, Keyframes, MediaError, MediaProvider, PixelLayout, Rect,
    SourceDescription, VideoFrame, VideoSession, VideoSessionInfo,
};
use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride};
use fc_render::Finish;
use fc_timeline::{Edit, NewClip, Project, TrackKind};

use super::present::MAX_LEAD;
use super::*;
use crate::plan::{FramePlan, Input, Side, Target};
use crate::resolve::{AudioSource, ResolvedSource};
use crate::sink::{SinkError, SinkPresent};
use crate::test_support::source;
use crate::trace::DecoderUse;

mod anything;
mod devices;
mod drags;
mod history;
mod paced;
mod pair;
mod plans;
mod quitting;
mod together;
mod waiting;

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

/// Holds up whoever comes to it, like a file on a drive that doesn't answer: number `n`
/// passes once the gate is open beyond it. Open for all at first.
#[derive(Debug)]
struct Gate {
    /// The first number held up, and the numbers waiting.
    state: Mutex<(i64, Vec<i64>)>,
    changed: Condvar,
}

impl Default for Gate {
    fn default() -> Self {
        Gate {
            state: Mutex::new((i64::MAX, Vec::new())),
            changed: Condvar::new(),
        }
    }
}

impl Gate {
    fn pass(&self, n: i64) {
        let mut s = self.state.lock().unwrap();
        if n >= s.0 {
            s.1.push(n);
            drop(self.changed.wait_while(s, |s| n >= s.0).unwrap());
        }
    }

    fn hold_from(&self, n: i64) {
        let mut s = self.state.lock().unwrap();
        s.0 = n;
        // Whoever can go on isn't waiting, though its thread may not have noticed yet.
        s.1.retain(|&w| w >= n);
        self.changed.notify_all();
    }

    fn open(&self) {
        self.hold_from(i64::MAX);
    }

    fn waiting(&self) -> usize {
        self.state.lock().unwrap().1.len()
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
    /// Which source frames can be decoded.
    gate: Gate,
    /// How long opening a decoder takes, in milliseconds.
    open_ms: AtomicU64,
    /// Which decoders can open, by the number opened before.
    open_gate: Gate,
    /// Frames from one keyframe to the next: a seek decodes from the keyframe at or before
    /// its target (1: every frame is one).
    gop: AtomicI64,
    /// The files know their keyframes and can decode one alone, except this one.
    keyframes: AtomicBool,
    damaged_key: AtomicI64,
    /// Files list keyframes by when they are decoded, so many frames before they show, which a
    /// session finds out when it reads one.
    listed_early: AtomicI64,
    /// The first frame there is a picture for, a keyframe: nothing decodes before it.
    first: AtomicI64,
    /// The keyframes decoded alone, by source and frame.
    keys: Mutex<Vec<(u32, i64)>>,
    /// Decoding a frame moves this timer on by so much.
    takes: Mutex<Option<(Timer, Duration)>>,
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
            gate: Gate::default(),
            open_ms: AtomicU64::new(0),
            open_gate: Gate::default(),
            gop: AtomicI64::new(1),
            keyframes: AtomicBool::new(false),
            damaged_key: AtomicI64::new(-1),
            listed_early: AtomicI64::new(0),
            first: AtomicI64::new(0),
            keys: Mutex::default(),
            takes: Mutex::default(),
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
/// decoder can't switch to them, `*.film` files 24 fps, in `*.intra` files every frame is a
/// keyframe, and `*.proxy` files stand in for originals. Frame `fail_at` of `bad.mov` fails to decode.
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

fn file_rate(path: &Path) -> FrameRate {
    if path.extension().is_some_and(|e| e == "film") {
        FrameRate::FPS_24
    } else {
        RATE
    }
}

fn is_intra(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "intra")
}

#[derive(Debug)]
struct Session {
    info: VideoSessionInfo,
    id: u32,
    alt: bool,
    intra: bool,
    rate: FrameRate,
    next: i64,
    frames: i64,
    counts: Arc<Counts>,
    /// The frame a seek asked for, while its preroll is decoded.
    target: Option<i64>,
    /// Frames this session decoded.
    decoded: u64,
    /// It read a keyframe of this file.
    landed: bool,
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
        let target = self
            .rate
            .frame_at(time, Rounding::Down)
            .clamp(0, self.frames - 1);
        if self.target == Some(target) {
            return Ok(());
        }
        self.counts.seeks.fetch_add(1, Ordering::SeqCst);
        let first = self.counts.first.load(Ordering::SeqCst);
        self.next = (target - target % self.gop()).max(first);
        self.landed = true;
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
        self.intra = is_intra(path);
        self.rate = file_rate(path);
        self.target = None;
        self.landed = false;
        Ok(true)
    }
    fn keyframes_around(&self, time: Time) -> Option<Keyframes> {
        if !self.counts.keyframes.load(Ordering::SeqCst) {
            return None;
        }
        let early = match self.landed {
            true => 0,
            false => self.counts.listed_early.load(Ordering::SeqCst),
        };
        let n = self.rate.frame_at(time, Rounding::Down) + early;
        let before = n - n % self.gop();
        let after = before + self.gop();
        let listed = |key: i64| self.rate.time_of_frame((key - early).max(0));
        Some(Keyframes {
            before: Some(listed(before)),
            after: (after < self.frames).then(|| listed(after)),
        })
    }
    fn keyframe_with(
        &mut self,
        near: Time,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        control.check()?;
        let Some(key) = self.keyframes_around(near).and_then(|k| k.nearest(near)) else {
            return Ok(None);
        };
        // The listed time is at most a few frames before a keyframe.
        let key = self.rate.frame_at(key, Rounding::Down) + self.gop() - 1;
        self.next = key - key % self.gop();
        self.landed = true;
        self.target = None;
        self.counts.keys.lock().unwrap().push((self.id, self.next));
        if self.next == self.counts.damaged_key.load(Ordering::SeqCst) {
            return Err(MediaError::Unsupported("damaged keyframe".into()));
        }
        let frame = self.decode()?;
        control.check()?;
        Ok(frame)
    }
}

impl Session {
    fn gop(&self) -> i64 {
        if self.intra {
            1
        } else {
            self.counts.gop.load(Ordering::SeqCst).max(1)
        }
    }

    fn decode(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if self.next >= self.frames {
            return Ok(None);
        }
        if self.id == 99 && self.next == FAIL_AT {
            return Err(MediaError::Unsupported("corrupt frame".into()));
        }
        let c = &self.counts;
        c.gate.pass(self.next);
        // No sleep at all without a delay: even a zero sleep yields the thread's time
        // slice, which on a busy machine makes a fast decoder slow.
        let delay = c.delay_us.load(Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(Duration::from_micros(delay));
        }
        if let Some((timer, takes)) = &*c.takes.lock().unwrap() {
            timer.advance(*takes);
        }
        let n = self.next;
        self.next += 1;
        self.decoded += 1;
        c.decoded.fetch_add(1, Ordering::SeqCst);
        c.live.fetch_add(1, Ordering::SeqCst);
        Ok(Some(VideoFrame {
            stream: 0,
            pts: self.rate.time_of_frame(n),
            duration: Some(self.rate.frame_duration()),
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
        let before = self.counts.opens.fetch_add(1, Ordering::SeqCst);
        self.counts.open_gate.pass(before as i64);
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
            intra: is_intra(path),
            rate: file_rate(path),
            next: 0,
            frames: self.frames,
            counts: self.counts.clone(),
            target: None,
            decoded: 0,
            landed: false,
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

/// What a side of a drawn layer was filled with.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fill {
    /// A source's frame, with the exposure it was graded with and whether through a LUT.
    File(u32, i64, f64, bool),
    /// A title, by the size of its image.
    Title(u32, u32),
    Solid([f32; 3]),
    Nothing,
}

/// A drawn layer: what fills it with which share (opacity times weight), and a dip's color
/// with its share.
#[derive(Debug, Clone, PartialEq)]
struct Drawn {
    sides: Vec<(Fill, f32)>,
    dip: f32,
}

/// The target's size and the layers drawn, top first.
type DrawnFrame = ((u32, u32), Vec<Drawn>);

/// A viewer that records what it is told to draw.
struct Screen {
    /// The topmost file's (source, source frame) of each picture, or `None` for a gap.
    shown: Mutex<Vec<Option<(u32, i64)>>>,
    /// What each picture was drawn with, and the frame it is of.
    drawn: Mutex<Vec<DrawnFrame>>,
    plans: Mutex<Vec<(i64, Vec<Drawn>)>>,
    /// Times the engine asked it to let go of everything.
    cleared: AtomicUsize,
    changed: Condvar,
    size: Mutex<(u32, u32)>,
    surface: AtomicU64,
    device: AtomicU64,
    /// The device stopped working: every draw fails until [`Screen::replace_device`].
    broken: std::sync::atomic::AtomicBool,
    listener: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The output encoding of the last frame.
    output: Mutex<Option<OutputEncoding>>,
    /// Quality requests: (quality, redraw).
    quality: Mutex<Vec<(PreviewQuality, bool)>>,
    /// The sink can render at reduced quality, and does now.
    scales: bool,
    reduced: std::sync::atomic::AtomicBool,
    /// How long each draw takes, like a stalled GPU.
    draw_time: Mutex<Duration>,
    /// Which draws can finish, by the number of pictures shown before.
    gate: Gate,
}

impl Default for Screen {
    fn default() -> Self {
        Screen {
            shown: Mutex::default(),
            drawn: Mutex::default(),
            plans: Mutex::default(),
            cleared: AtomicUsize::new(0),
            changed: Condvar::new(),
            size: Mutex::new((640, 360)),
            surface: AtomicU64::new(1),
            device: AtomicU64::new(1),
            broken: false.into(),
            listener: Mutex::default(),
            output: Mutex::default(),
            quality: Mutex::default(),
            scales: false,
            reduced: false.into(),
            draw_time: Mutex::default(),
            gate: Gate::default(),
        }
    }
}

struct Sink(Arc<Screen>);

impl VideoSink for Sink {
    fn target(&self, output: OutputEncoding) -> Target {
        let quality = if self.0.reduced.load(Ordering::SeqCst) {
            PreviewQuality::Reduced
        } else {
            PreviewQuality::Full
        };
        let (width, height) = quality.render_size(*self.0.size.lock().unwrap());
        Target {
            width,
            height,
            finish: Finish {
                output,
                dither_bits: Some(8),
            },
            matte: [0.0; 3],
            device: self.0.device.load(Ordering::SeqCst),
            surface: self.0.surface.load(Ordering::SeqCst),
        }
    }
    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        std::thread::sleep(*self.0.draw_time.lock().unwrap());
        self.0.gate.pass(self.0.shown().len() as i64);
        if self.0.broken.load(Ordering::SeqCst) {
            return Err(SinkError::DeviceLost("the driver stopped".into()));
        }
        if plan.target != self.target(plan.target.finish.output) {
            return Err(SinkError::TargetChanged);
        }
        let side = |s: &Side, weight: f32| {
            let fill = match s.input {
                Input::File { look, .. } => plan.picture(s).map_or(Fill::Nothing, |p| {
                    let f = p.frame.frame();
                    let look = plan.appearance(look).expect("a look for every file");
                    let grade = &look.grade;
                    let lut = grade.lut.is_some();
                    Fill::File(f.width, i64::from(f.visible.x), grade.exposure_stops, lut)
                }),
                Input::Title(id) => {
                    let title = plan.titles.get(id).expect("every title is there");
                    Fill::Title(title.crop.width, title.crop.height)
                }
                Input::Solid(rgb) => Fill::Solid(rgb),
                Input::Inactive => Fill::Nothing,
            };
            let share = if fill == Fill::Nothing {
                0.0
            } else {
                s.opacity * weight
            };
            (fill, share)
        };
        let layers = plan.slot.layers.iter().map(|l| {
            let [a, b] = l.mix.weights();
            let sides = std::iter::once(side(&l.a, a)).chain(l.b.iter().map(|s| side(s, b)));
            Drawn {
                sides: sides.collect(),
                dip: l.mix.dip_weight(),
            }
        });
        let size = (plan.target.width, plan.target.height);
        let layers: Vec<Drawn> = layers.collect();
        (self.0.plans.lock().unwrap()).push((plan.slot.index, layers.clone()));
        self.0.drawn.lock().unwrap().push((size, layers));
        *self.0.output.lock().unwrap() = Some(plan.target.finish.output);
        let top = plan.top_picture().map(|p| {
            let f = p.frame.frame();
            (f.width, i64::from(f.visible.x))
        });
        self.0.shown.lock().unwrap().push(top);
        self.0.changed.notify_all();
        Ok(SinkPresent::default())
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        if self.0.broken.load(Ordering::SeqCst) {
            return Err(SinkError::DeviceLost("the driver stopped".into()));
        }
        self.0.cleared.fetch_add(1, Ordering::SeqCst);
        self.0.shown.lock().unwrap().push(None);
        self.0.changed.notify_all();
        Ok(SinkPresent::default())
    }
    fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
        self.0.quality.lock().unwrap().push((quality, redraw));
        let reduced = self.0.scales && quality == PreviewQuality::Reduced;
        if self.0.reduced.swap(reduced, Ordering::SeqCst) != reduced {
            self.0.surface.fetch_add(1, Ordering::SeqCst);
            self.0.notify();
        }
        self.0.scales
    }
    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        *self.0.listener.lock().unwrap() = Some(listener);
    }
}

impl Screen {
    /// Tells the engine that the picture must be drawn again.
    fn notify(&self) {
        let listener = self.listener.lock().unwrap().clone();
        listener.expect("the engine listens")();
    }

    fn resize(&self, width: u32, height: u32) {
        *self.size.lock().unwrap() = (width, height);
        self.surface.fetch_add(1, Ordering::SeqCst);
        self.notify();
    }

    fn replace_device(&self) {
        self.device.fetch_add(1, Ordering::SeqCst);
        self.broken.store(false, Ordering::SeqCst);
        self.notify();
    }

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
        (*name != "offline.mov").then(|| ResolvedSource {
            is_proxy: name.ends_with(".proxy"),
            ..source(Path::new(name))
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

/// Keeps no decoded pictures to show again, so tests can count what is decoded and held.
fn profile() -> PowerProfile {
    let machine = MachineInfo {
        physical_cores: 4,
        logical_cpus: 8,
    };
    PowerProfile {
        frame_cache_bytes: 0,
        ..fc_power::decide(
            &PowerObservation::DESKTOP,
            UserOverride::AlwaysPluggedIn,
            machine,
        )
    }
}

fn rig_on(screen: Screen, decode_delay: Duration, config: EngineConfig) -> Rig {
    rig_by(Timer::default(), None, screen, decode_delay, config)
}

/// A rig that goes by `timer`, and by a clock without sound unless there is a `clock`.
fn rig_by(
    timer: Timer,
    clock: Option<EngineClock>,
    screen: Screen,
    decode_delay: Duration,
    config: EngineConfig,
) -> Rig {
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
    let clock = clock.unwrap_or_else(|| {
        let link = ClockLink::by(timer.clone());
        EngineClock::new(None, Arc::new(link))
    });
    let sink = Arc::new(Sink(screen.clone()));
    let engine = Engine::by(timer, clock, None, sink, providers, profile(), config);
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

/// The present thread may be held up while it reports a frame. Who listens goes by the last
/// report: it must not say that a paused film plays.
#[test]
fn a_frame_reported_late_does_not_undo_the_pause() {
    let r = rig();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let (begun, begins) = std::sync::mpsc::channel();
    let (seen, held) = (reports.clone(), AtomicBool::new(false));
    r.engine.on_position(move |_, state| {
        if state == PlaybackState::Playing && !held.swap(true, Ordering::SeqCst) {
            begun.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
        seen.lock().unwrap().push(state);
    });
    let (seq, resolver) = timeline(&[("a.mov", 600)]);
    r.engine.set_timeline(seq, resolver);
    r.screen.wait(|s| s.len() == 1);
    r.engine.play();
    begins.recv_timeout(Duration::from_secs(5)).unwrap();
    r.engine.pause();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(r.engine.state(), PlaybackState::Paused);
    let reports = reports.lock().unwrap();
    assert!(reports.contains(&PlaybackState::Playing));
    assert_eq!(reports.last(), Some(&PlaybackState::Paused), "{reports:?}");
}

/// A recording cut out of a longer one starts in the middle of a group: a second of sound may
/// go by before its first picture, which is shown meanwhile. It is looked for once.
#[test]
fn a_first_picture_that_comes_late_is_looked_for_once() {
    let r = rig();
    r.counts.first.store(40, Ordering::SeqCst);
    let (seq, resolver) = timeline(&[("a.mov", 60)]);
    r.engine.set_timeline(seq, resolver);
    r.screen.wait(|s| s.len() == 1);
    r.engine.play();
    wait_until("the end", || r.engine.state() == PlaybackState::Paused);
    assert_eq!(r.screen.shown().first(), Some(&Some((1, 40))));
    assert_eq!(r.screen.shown().last(), Some(&Some((1, 59))));
    let count = |n: &AtomicUsize| n.load(Ordering::SeqCst);
    let (seeks, decoded) = (count(&r.counts.seeks), count(&r.counts.decoded));
    // One for the still. Frames 40 to 60, and what a stall of this machine skips.
    assert_eq!((seeks, decoded), (1, 21));
    // Going back before it is another seek, and forward to it none.
    r.engine.seek(RATE.time_of_frame(10));
    shown_request(&r.engine, last_id(&r.engine));
    r.engine.seek(RATE.time_of_frame(39));
    shown_request(&r.engine, last_id(&r.engine));
    r.engine.seek(RATE.time_of_frame(41));
    shown_request(&r.engine, last_id(&r.engine));
    assert_eq!(count(&r.counts.seeks), 2);
    assert_eq!(r.screen.shown().last(), Some(&Some((1, 41))));
}

/// The app plays for hours and reads no trace: what is on screen is the same without one.
#[test]
fn a_trace_nobody_reads_is_not_kept() {
    let shown = |trace| {
        let config = EngineConfig {
            trace,
            ..EngineConfig::default()
        };
        let r = rig_with(Duration::ZERO, config);
        let (seq, resolver) = timeline(&[("a.mov", 12)]);
        r.engine.set_timeline(seq, resolver);
        r.screen.wait(|s| s.len() == 1);
        r.engine.play();
        wait_for_state(&r.engine, PlaybackState::Paused);
        let last = r.screen.shown().last().cloned().flatten();
        (last.map(|s| s.1), r.engine.trace_events().len())
    };
    let ((last, kept), (last_without, kept_without)) = (shown(true), shown(false));
    assert_eq!((last, last_without), (Some(11), Some(11)));
    assert!(kept > 0);
    assert_eq!(kept_without, 0);
}

/// Waits for the first still to be on screen and recorded.
fn shown_first(r: &Rig) {
    r.screen.wait(|s| s.len() == 1);
    wait_until("the first still recorded", || {
        let st = r.engine.shared.lock();
        !st.still_pending && !st.drawing
    });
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
    // Not only drawn: recorded as on screen, which follows the draw.
    shown_request(&r.engine, last_id(&r.engine));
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
        fn target(&self, output: OutputEncoding) -> Target {
            self.0.target(output)
        }
        fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            std::thread::sleep(Duration::from_millis(150));
            self.0.show_plan(plan)
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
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

/// A settle on the frame a drag already asked for leaves no still of an earlier move to be
/// shown after it: not one waiting for the screen, nor one decoded at that very moment.
#[test]
fn settling_drops_earlier_moves_waiting_or_just_decoded() {
    let r = rig();
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    // While frame 100 is drawn, frame 200 is decoded and waits; the drag moves on to 3000,
    // which is decoded after the draw.
    r.counts.gate.hold_from(3000);
    r.screen.gate.hold_from(1);
    r.engine
        .scrub(RATE.time_of_frame(100), SeekIntent::Dragging);
    let first = last_id(&r.engine);
    let decoded = |id| {
        wait_until("decoding", || {
            r.engine
                .interaction(id)
                .is_some_and(|i| i.decoded_ms.is_some())
        })
    };
    decoded(first);
    wait_until("frame 100 being drawn", || r.screen.gate.waiting() == 1);
    r.engine
        .scrub(RATE.time_of_frame(200), SeekIntent::Dragging);
    decoded(first + 1);
    r.engine
        .scrub(RATE.time_of_frame(3000), SeekIntent::Dragging);
    r.engine.scrub(RATE.time_of_frame(3000), SeekIntent::Settle);
    r.screen.gate.open();
    r.screen.wait(|s| s.len() == 2);
    r.counts.gate.open();
    shown_request(&r.engine, last_id(&r.engine));
    assert_eq!(
        r.screen.shown(),
        vec![Some((1, 0)), Some((1, 100)), Some((1, 3000))]
    );

    // The release arrives between the end of the decode and its publication.
    let (reached, at_publish) = std::sync::mpsc::channel();
    let (go_on, released) = std::sync::mpsc::channel::<()>();
    *r.engine.shared.publish_hook.lock().unwrap() = Some(Box::new(move || {
        let _ = reached.send(());
        // Later frames pass: the other end is gone.
        let _ = released.recv();
    }));
    r.engine
        .scrub(RATE.time_of_frame(3010), SeekIntent::Dragging);
    at_publish.recv_timeout(Duration::from_secs(5)).unwrap();
    r.engine
        .scrub(RATE.time_of_frame(3020), SeekIntent::Dragging);
    r.engine.scrub(RATE.time_of_frame(3020), SeekIntent::Settle);
    drop(go_on);
    shown_request(&r.engine, last_id(&r.engine));
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(r.screen.shown()[3..], [Some((1, 3020))]);
}

/// A seek or pause during a slow draw: the frame drawn meanwhile doesn't report its position
/// after theirs.
#[test]
fn a_frame_drawn_across_a_seek_or_pause_reports_no_position() {
    let r = rig();
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 5);
    *r.screen.draw_time.lock().unwrap() = Duration::from_millis(100);
    std::thread::sleep(Duration::from_millis(50));
    let reported = positions(&r.engine);
    r.engine.seek(RATE.time_of_frame(3000));
    std::thread::sleep(Duration::from_millis(250));
    let after: Vec<Time> = std::mem::take(&mut *reported.lock().unwrap());
    assert!(!after.is_empty());
    assert!(
        after.iter().all(|&t| t >= RATE.time_of_frame(3000)),
        "{after:?}"
    );
    r.engine.pause();
    let at_pause = reported.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(reported.lock().unwrap().len(), at_pause, "nothing after it");
}

/// Dropping the engine stops the decoder being prepared for the next cut between steps,
/// instead of positioning it first.
#[test]
fn shutting_down_stops_the_opener() {
    let r = rig_with(
        Duration::from_millis(3),
        EngineConfig {
            prewarm: Duration::from_millis(400),
            ..EngineConfig::default()
        },
    );
    let mut p = Project::new();
    let (a, b) = (p.add_media("a.mov"), p.add_media("b.alt"));
    let seq = p.add_sequence("t", RATE);
    let kind = TrackKind::Video;
    let v = p.apply(seq, Edit::AddTrack { kind, index: None }).unwrap();
    // b starts 900 frames into a long group of pictures: 2.7 s to position.
    for (media, from, frames) in [(a, 0, 60), (b, 900, 60)] {
        let clip = NewClip::new(media, RATE.time_of_frame(from), RATE.time_of_frame(frames));
        let tracks = v.track.into_iter().collect();
        p.apply(seq, Edit::Append { tracks, clip }).unwrap();
    }
    r.counts.gop.store(1000, Ordering::SeqCst);
    let seq = Arc::new(p.sequence(seq).unwrap().clone());
    r.engine
        .set_timeline(seq, Arc::new(Names(vec![(a, "a.mov"), (b, "b.alt")])));
    shown_first(&r);
    r.engine.play();
    wait_until("the opener to open b", || {
        r.counts.sessions.load(Ordering::SeqCst) == 2
    });
    let start = Instant::now();
    drop(r.engine);
    assert!(
        start.elapsed() < Duration::from_millis(1000),
        "{:?}",
        start.elapsed()
    );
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
    // Only the frame on screen stays, and the decoder's current and next ones.
    assert!(
        r.counts.live.load(Ordering::SeqCst) <= 3,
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

/// A timeline of titles and music can still get another rate.
#[test]
fn another_frame_rate_leaves_the_paused_playhead_at_its_time() {
    let r = rig();
    let colors = |rate| {
        let mut p = Project::new();
        let seq = p.add_sequence("t", rate);
        let edit = Edit::PlaceGeneratorOnNewTrack {
            index: None,
            placement: fc_timeline::Placement::Append,
            generator: fc_timeline::Generator::solid_color([0.5; 3]),
            duration: Time::from_secs_int(20),
        };
        p.apply(seq, edit).unwrap();
        Arc::new(p.sequence(seq).unwrap().clone())
    };
    let at = Time::from_secs_int(10);
    r.engine
        .set_timeline(colors(FrameRate::FPS_24), Arc::new(Names(Vec::new())));
    r.engine.seek(at);
    for rate in [FrameRate::FPS_60, FrameRate::FPS_25, FrameRate::FPS_24] {
        r.engine
            .set_timeline(colors(rate), Arc::new(Names(Vec::new())));
        assert_eq!(r.engine.position(), at, "{rate:?}");
    }
    // Between two frames of the new rate: the one the time is in, as for a seek.
    let ntsc = FrameRate::new(30_000, 1001);
    r.engine
        .set_timeline(colors(ntsc), Arc::new(Names(Vec::new())));
    assert_eq!(r.engine.position(), ntsc.time_of_frame(299));
}

fn grade(exposure: f64) -> fc_timeline::Operation {
    GradeParams {
        exposure,
        ..GradeParams::default()
    }
    .to_operation(1)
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

fn healthy_changes(r: &Rig) -> Arc<Mutex<Vec<PlaybackHealth>>> {
    let changes = Arc::new(Mutex::new(Vec::new()));
    let c = changes.clone();
    r.engine.on_health(move |h| c.lock().unwrap().push(h));
    changes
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

/// Resolves like [`Names`], but the first lookup of each media takes `delay` and passes the
/// `gate`, like a resolver probing a file it hasn't seen.
#[derive(Debug)]
struct Probing {
    names: Names,
    delay: Duration,
    /// Its numbers are the media seen before.
    gate: Gate,
    seen: Mutex<HashSet<MediaId>>,
    /// Lookups made on the engine's decode thread.
    on_decode_thread: AtomicUsize,
}

impl SourceResolver for Probing {
    fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource> {
        if std::thread::current().name() == Some("framecut-decode") {
            self.on_decode_thread.fetch_add(1, Ordering::SeqCst);
        }
        let before = {
            let mut seen = self.seen.lock().unwrap();
            let before = seen.len() as i64;
            seen.insert(media).then_some(before)
        };
        if let Some(before) = before {
            std::thread::sleep(self.delay);
            self.gate.pass(before);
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
        gate: Gate::default(),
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
        gate: Gate::default(),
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
        fn target(&self, output: OutputEncoding) -> Target {
            self.0.target(output)
        }
        fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            std::thread::sleep(Duration::from_millis(20));
            self.0.show_plan(plan)?;
            Ok(SinkPresent {
                cpu_time: Duration::from_millis(20),
                ..SinkPresent::default()
            })
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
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
