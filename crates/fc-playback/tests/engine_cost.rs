//! What playing and editing a timeline cost the engine: allocations and decoders are counted,
//! not timed, so the limits hold on a busy machine, and they are the same for a long film as
//! for a short one.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fc_color::{BitDepth, ProfileRegistry};
use fc_core::{ClipId, FrameRate, MediaId, Rounding, Time};
use fc_media::{
    AudioFormat, AudioSession, ChromaSubsampling, ColorTags, CpuPlanes, DecodePath,
    DecodePreferences, FrameData, MediaError, MediaProvider, PixelLayout, ProviderRegistry, Rect,
    SourceDescription, VideoFrame, VideoSession, VideoSessionInfo,
};
use fc_playback::plan::{FramePlan, Target};
use fc_playback::{
    AudioSource, Engine, EngineConfig, PlaybackState, ResolvedSource, SinkError, SinkPresent,
    SourceResolver, VideoSink,
};
use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride};
use fc_render::{ColorSetup, Finish, OutputEncoding};
use fc_timeline::{Edit, NewClip, Operation, Project, Sequence, TrackKind};

/// Counts what the engine's threads allocate; what the fakes here do is left out.
struct Counting;

/// By all threads: the engine works on several. So this file has one test.
static ALLOCS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static OURS: Cell<bool> = const { Cell::new(false) };
}

fn note() {
    if !OURS.try_with(Cell::get).unwrap_or(false) {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Runs `f` without counting its allocations.
fn uncounted<T>(f: impl FnOnce() -> T) -> T {
    let before = OURS.with(|o| o.replace(true));
    let out = f();
    OURS.with(|o| o.set(before));
    out
}

// SAFETY: forwards every call to the system allocator unchanged; counting touches only an atomic
// and a const-initialized thread local without a destructor, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is passed on.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const RATE: FrameRate = FrameRate::FPS_60;

#[derive(Debug)]
struct Planes;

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

#[derive(Debug, Default)]
struct Files {
    opens: AtomicUsize,
}

#[derive(Debug)]
struct Session {
    info: VideoSessionInfo,
    next: i64,
}

impl VideoSession for Session {
    fn info(&self) -> &VideoSessionInfo {
        &self.info
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.next = RATE.frame_at(time, Rounding::Down);
        Ok(())
    }
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        let n = self.next;
        self.next += 1;
        Ok(Some(uncounted(|| VideoFrame {
            stream: 0,
            pts: RATE.time_of_frame(n),
            duration: Some(RATE.frame_duration()),
            width: 1,
            height: 1,
            visible: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            layout: PixelLayout {
                format: String::new(),
                bit_depth: 8,
                chroma: ChromaSubsampling::Cs420,
                planar: true,
                alpha: false,
            },
            color: ColorTags::UNKNOWN,
            data: FrameData::Cpu(Arc::new(Planes)),
        })))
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
        _: &Path,
        _: u32,
        _: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        Ok(uncounted(|| {
            Box::new(Session {
                info: VideoSessionInfo {
                    provider: "files",
                    decoder: "fake".into(),
                    path: DecodePath::Software { threads: 1 },
                    fallback_reason: None,
                },
                next: 0,
            })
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

#[derive(Default)]
struct Screen {
    drawn: Mutex<u64>,
    changed: Condvar,
}

impl VideoSink for Screen {
    fn target(&self, output: OutputEncoding) -> Target {
        Target {
            width: 640,
            height: 360,
            finish: Finish {
                output,
                dither_bits: Some(8),
            },
            matte: [0.0; 3],
            device: 1,
            surface: 1,
        }
    }
    fn show_plan(&self, _: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        *self.drawn.lock().unwrap() += 1;
        self.changed.notify_all();
        Ok(SinkPresent::default())
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        Ok(SinkPresent::default())
    }
}

impl Screen {
    fn drawn(&self) -> u64 {
        *self.drawn.lock().unwrap()
    }

    /// Waits until `n` more frames were drawn.
    fn draw(&self, n: u64) {
        self.draw_to(self.drawn() + n);
    }

    /// Waits until `end` frames were drawn in all.
    fn draw_to(&self, end: u64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut drawn = self.drawn.lock().unwrap();
        while *drawn < end {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "nothing drawn for a long time");
            drawn = self.changed.wait_timeout(drawn, left).unwrap().0;
        }
    }
}

#[derive(Debug)]
struct Library(ResolvedSource);

impl SourceResolver for Library {
    fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
        let mut s = self.0.clone();
        s.path = format!("{}.mov", media.0).into();
        Some(s)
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

fn library() -> Arc<dyn SourceResolver> {
    let profiles = ProfileRegistry::with_builtins();
    let profile = &profiles.profiles().next().unwrap().profile;
    Arc::new(Library(ResolvedSource {
        path: "a.mov".into(),
        version: None,
        stream: 0,
        rotation: 0,
        color: ColorSetup::from_profile(profile, None, None, BitDepth::EIGHT),
        start: Time::ZERO,
        rounded: None,
        audio_stream: None,
        pixel_aspect: (1, 1),
        is_proxy: false,
    }))
}

struct Rig {
    engine: Engine,
    screen: Arc<Screen>,
    files: Arc<Files>,
    project: Project,
    seq: usize,
    last: ClipId,
    library: Arc<dyn SourceResolver>,
}

/// Frames of each clip.
const SHOT: i64 = 20;

/// An engine for a timeline of `clips` clips with sound, from 40 files. It isn't set yet.
fn rig(clips: usize) -> Rig {
    let mut project = Project::new();
    let media: Vec<_> = (0..40)
        .map(|i| project.add_media(format!("{i}.mov")))
        .collect();
    let seq = project.add_sequence("Film", RATE);
    let mut add = |kind| {
        project
            .apply(seq, Edit::AddTrack { kind, index: None })
            .unwrap()
            .track
            .unwrap()
    };
    let (v, a) = (add(TrackKind::Video), add(TrackKind::Audio));
    let edits = (0..clips)
        .map(|i| Edit::Append {
            tracks: vec![v, a],
            clip: NewClip::new(
                media[i % media.len()],
                RATE.time_of_frame((i * 7) as i64),
                RATE.time_of_frame(SHOT),
            ),
        })
        .collect();
    project.apply(seq, Edit::Batch { edits }).unwrap();
    let track = project.sequence(seq).unwrap().track(v).unwrap();
    let last = track.clips().last().unwrap().id;
    let files = Arc::new(Files::default());
    let mut providers = ProviderRegistry::new();
    providers.register(files.clone());
    let screen = Arc::new(Screen::default());
    let profile = fc_power::decide(
        &PowerObservation::DESKTOP,
        UserOverride::AlwaysPluggedIn,
        MachineInfo::detect(),
    );
    let config = EngineConfig {
        audio: false,
        ..EngineConfig::default()
    };
    let engine = Engine::new(screen.clone(), providers, profile, config);
    Rig {
        engine,
        screen,
        files,
        project,
        seq,
        last,
        library: library(),
    }
}

impl Rig {
    fn set_timeline(&self) {
        let seq: Sequence = self.project.sequence(self.seq).unwrap().clone();
        let seq = Arc::new(seq);
        self.engine.set_timeline(seq, Arc::clone(&self.library));
    }

    /// Changes the last clip, far from the playhead.
    fn edit(&mut self, n: u64) {
        let operations = vec![Operation::new(n, "test", 1, serde_json::json!({ "n": n }))];
        let clip = self.last;
        let edit = Edit::SetOperations { clip, operations };
        uncounted(|| self.project.apply(self.seq, edit)).unwrap();
        self.set_timeline();
    }

    fn opens(&self) -> u64 {
        self.files.opens.load(Ordering::SeqCst) as u64
    }

    /// The frame on screen.
    fn frame(&self) -> i64 {
        RATE.frame_at(self.engine.position(), Rounding::Down)
    }
}

fn allocs() -> u64 {
    ALLOCS.load(Ordering::SeqCst)
}

#[test]
fn the_engine_costs_the_same_however_long_the_film() {
    for clips in [100, 3000] {
        let mut r = rig(clips);
        let before = allocs();
        // Paused, it draws one frame, maybe before this thread goes on.
        let first = r.screen.drawn() + 1;
        r.set_timeline();
        r.screen.draw_to(first);
        let start = allocs() - before;
        assert!(start < 200, "{start} allocations to open {clips} clips");

        r.engine.play();
        // Queues and lists grow to their size first.
        r.screen.draw(60);
        let (before, opens, from) = (allocs(), r.opens(), r.frame());
        r.screen.draw(120);
        let (playing, opens) = (allocs() - before, r.opens() - opens);
        // On a busy machine frames may be left out, and a cut can come before its turn.
        let cuts = ((r.frame() - from) / SHOT) as u64 + 2;
        assert!(opens <= cuts, "{opens} decoders for {cuts} cuts");
        // None for a frame, some for a cut and the trace.
        let limit = 40 * cuts;
        assert!(playing < limit, "{playing} allocations, {cuts} cuts");

        let before = allocs();
        for n in 1..=10 {
            r.edit(n);
            r.screen.draw(2);
        }
        let edits = allocs() - before;
        assert!(edits < 1000, "{edits} allocations for 10 edits of {clips}");
        assert!(r.engine.state() == PlaybackState::Playing);
    }
}
