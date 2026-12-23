//! Frame plans (`fc_playback::plan`): the plan equals the timeline at every frame, covered
//! layers are skipped, runs decode with their own cursors, handles are prepared ahead, stale
//! opener replies are rejected, the ledger stays within its ceilings, and warm planning,
//! scheduling, binding and decoding allocate nothing (counted by a global allocator).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use fc_color::{BitDepth, ProfileRegistry};
use fc_core::{ClipId, FrameRate, MediaId, Rational, Rounding, Time, TimeBase, TrackId};
use fc_media::{
    AudioFormat, AudioSession, ChromaSubsampling, ColorTags, CpuPlanes, DecodePath,
    DecodePreferences, Fallback, FallbackCause, FrameData, GpuApi, GpuSurface, MediaError,
    MediaProvider, NativeTexture, PixelLayout, ProviderRegistry, Rect, SourceDescription,
    StreamDescription, StreamKind, VideoFrame, VideoSession, VideoSessionInfo, VideoStreamInfo,
};
use fc_playback::grade::{GradeParams, LutCache};
use fc_playback::plan::Resolve;
use fc_playback::plan::{
    Accepted, CursorPool, Evaluator, Horizon, Input, LookTable, Mix, PicIx, PictureState, Prewarm,
    Program, RunError, RunId, Slot, Sources, Target, TitleBindings, TitleHolder, TitleId,
    TitleNeed, TitlePrep, bind, decode_slot, open_run, wanted_frames,
};
use fc_playback::{AudioSource, ResolvedSource, RoundedTimes, SourceResolver};
use fc_power::{CompositionLimits, PreviewCeiling};
use fc_render::{ColorSetup, Finish};
use fc_timeline::{
    Alignment, ClipLayer, ClipSource, Edit, Generator, LayerContent, NewClip, Opacity, Placement,
    Project, Sequence, TrackFlags, TrackKind, TransitionKind, TransitionSpec,
};
use fc_titles::{Template, TitleCache, TitleSpec};

// ----------------------------------------------------------------------------------------
// Allocation counting
// ----------------------------------------------------------------------------------------

/// Counts allocations per thread, so tests running side by side don't see each other's.
struct Counting;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn bump() {
    let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: forwards every call to the system allocator unchanged; counting touches only a
// const-initialized thread local without a destructor, which never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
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

/// Allocations `f` made on this thread, and its result.
fn counted<T>(f: impl FnOnce() -> T) -> (u64, T) {
    let before = ALLOCS.with(Cell::get);
    let out = f();
    (ALLOCS.with(Cell::get) - before, out)
}

// ----------------------------------------------------------------------------------------
// Fake files
// ----------------------------------------------------------------------------------------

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

/// A fake file: prebuilt frames, each with its own buffer, so decoding one allocates nothing.
/// A frame's width is the file's number and `visible.x` its frame number.
#[derive(Debug)]
struct FakeFile {
    frames: Vec<VideoFrame>,
    /// Frame that fails to decode.
    fail_at: Option<usize>,
    /// The GPU's decoder gives up at this frame, and the CPU goes on.
    turned_down_at: Option<usize>,
    opens: AtomicUsize,
    seeks: AtomicUsize,
}

fn frame(file: u32, n: usize, pts: Time, duration: Option<Time>) -> VideoFrame {
    VideoFrame {
        stream: 0,
        pts,
        duration,
        width: file,
        height: 1,
        visible: Rect {
            x: n as u32,
            y: 0,
            width: file,
            height: 1,
        },
        layout: PixelLayout {
            // Empty: cloning a frame then allocates nothing, like a provider that interns it.
            format: String::new(),
            bit_depth: 8,
            chroma: ChromaSubsampling::Cs420,
            planar: true,
            alpha: false,
        },
        color: ColorTags::UNKNOWN,
        data: FrameData::Cpu(Arc::new(Planes)),
    }
}

impl FakeFile {
    /// `count` frames at `rate` from media time `origin`.
    fn regular(file: u32, rate: FrameRate, count: usize, origin: Time) -> FakeFile {
        let frames = (0..count)
            .map(|n| {
                frame(
                    file,
                    n,
                    origin + rate.time_of_frame(n as i64),
                    Some(rate.frame_duration()),
                )
            })
            .collect();
        FakeFile::with_frames(frames)
    }

    /// Frames at the given presentation times.
    fn variable(file: u32, pts: &[Time]) -> FakeFile {
        let frames = pts
            .iter()
            .enumerate()
            .map(|(n, &t)| frame(file, n, t, None))
            .collect();
        FakeFile::with_frames(frames)
    }

    fn with_frames(frames: Vec<VideoFrame>) -> FakeFile {
        FakeFile {
            frames,
            fail_at: None,
            turned_down_at: None,
            opens: AtomicUsize::new(0),
            seeks: AtomicUsize::new(0),
        }
    }

    fn seeks(&self) -> usize {
        self.seeks.load(Ordering::SeqCst)
    }

    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Default)]
struct Library {
    files: HashMap<PathBuf, Arc<FakeFile>>,
    /// Decoder sessions open now.
    sessions: AtomicUsize,
}

#[derive(Debug)]
struct Session {
    info: VideoSessionInfo,
    file: Arc<FakeFile>,
    lib: Arc<Library>,
    next: usize,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.lib.sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

impl VideoSession for Session {
    fn info(&self) -> &VideoSessionInfo {
        &self.info
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.file.seeks.fetch_add(1, Ordering::SeqCst);
        self.next = self
            .file
            .frames
            .partition_point(|f| f.pts <= time)
            .saturating_sub(1);
        Ok(())
    }
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        let Some(f) = self.file.frames.get(self.next) else {
            return Ok(None);
        };
        if self.file.fail_at == Some(self.next) {
            return Err(MediaError::Unsupported("corrupt frame".into()));
        }
        if self.file.turned_down_at == Some(self.next) {
            self.info.path = DecodePath::Software { threads: 1 };
            self.info.fallback_reason = Some(turned_down());
        }
        self.next += 1;
        Ok(Some(f.clone()))
    }
    fn switch_source(&mut self, path: &Path, _: u32) -> Result<bool, MediaError> {
        match self.lib.files.get(path) {
            Some(file) => {
                self.file = Arc::clone(file);
                self.next = 0;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

fn turned_down() -> Fallback {
    Fallback::new(FallbackCause::Format, "the fake device turned it down")
}

#[derive(Debug)]
struct Files(Arc<Library>);

impl MediaProvider for Files {
    fn name(&self) -> &'static str {
        "fake"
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
        let file = self
            .0
            .files
            .get(path)
            .ok_or_else(|| MediaError::Unsupported(format!("{} is missing", path.display())))?;
        file.opens.fetch_add(1, Ordering::SeqCst);
        self.0.sessions.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Session {
            info: VideoSessionInfo {
                provider: "fake",
                decoder: "fake".into(),
                path: match file.turned_down_at {
                    Some(_) => DecodePath::Hardware {
                        device: "fake".into(),
                        gpu_frames: true,
                    },
                    None => DecodePath::Software { threads: 1 },
                },
                fallback_reason: None,
            },
            file: Arc::clone(file),
            lib: Arc::clone(&self.0),
            next: 0,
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

fn color() -> ColorSetup {
    let profiles = ProfileRegistry::with_builtins();
    let profile = &profiles
        .profiles()
        .next()
        .expect("a built-in profile")
        .profile;
    ColorSetup::from_profile(profile, None, None, BitDepth::EIGHT)
}

/// Resolves media to fake files by name, with each file's time origin.
#[derive(Debug, Default)]
struct Names(Vec<(MediaId, PathBuf, Time)>);

impl SourceResolver for Names {
    fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
        let (_, path, start) = self.0.iter().find(|(m, _, _)| *m == media)?;
        Some(ResolvedSource {
            path: path.clone(),
            version: None,
            stream: 0,
            rotation: 0,
            color: color(),
            start: *start,
            rounded: None,
            audio_stream: None,
            pixel_aspect: (1, 1),
            is_proxy: false,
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

// ----------------------------------------------------------------------------------------
// Timelines
// ----------------------------------------------------------------------------------------

/// A project with one sequence at `rate` and `tracks` video tracks (V1 first).
struct Tl {
    p: Project,
    rate: FrameRate,
    v: Vec<TrackId>,
    names: Names,
    lib: Library,
}

impl Tl {
    fn new(rate: FrameRate, tracks: usize) -> Tl {
        let mut p = Project::new();
        assert_eq!(p.add_sequence("t", rate), 0);
        let v = (0..tracks)
            .map(|_| {
                p.apply(
                    0,
                    Edit::AddTrack {
                        kind: TrackKind::Video,
                        index: None,
                    },
                )
                .unwrap()
                .track
                .unwrap()
            })
            .collect();
        Tl {
            p,
            rate,
            v,
            names: Names::default(),
            lib: Library::default(),
        }
    }

    fn f(&self, n: i64) -> Time {
        self.rate.time_of_frame(n)
    }

    /// A 60 s file at the sequence's rate, starting at media time `origin`.
    fn file(&mut self, name: &str, origin: Time) -> MediaId {
        let file = FakeFile::regular(
            self.names.0.len() as u32 + 1,
            self.rate,
            (60 * self.rate.as_f64().ceil() as usize) + 1,
            origin,
        );
        self.add_file(name, origin, file)
    }

    fn add_file(&mut self, name: &str, origin: Time, file: FakeFile) -> MediaId {
        let media = self.p.add_media(name);
        self.p.media_mut(media).unwrap().duration = Some(Time::from_secs_int(60));
        self.names.0.push((media, PathBuf::from(name), origin));
        self.lib.files.insert(PathBuf::from(name), Arc::new(file));
        media
    }

    fn edit(&mut self, edit: Edit) -> fc_timeline::Created {
        self.p
            .apply(0, edit.clone())
            .unwrap_or_else(|e| panic!("{edit:?}: {e}"))
    }

    /// Appends `frames` frames of `media` from source frame `from` on track `t`.
    fn append(&mut self, t: usize, media: MediaId, from: i64, frames: i64) -> ClipId {
        let clip = NewClip::new(media, self.f(from), self.f(frames));
        self.edit(Edit::Append {
            tracks: vec![self.v[t]],
            clip,
        })
        .clips[0]
    }

    /// Places `frames` frames of `media` from source frame `from` at frame `at` on track `t`.
    fn place(&mut self, t: usize, media: MediaId, from: i64, at: i64, frames: i64) -> ClipId {
        let clip = NewClip::new(media, self.f(from), self.f(frames));
        self.edit(Edit::Overwrite {
            tracks: vec![self.v[t]],
            at: self.f(at),
            clip,
        })
        .clips[0]
    }

    fn generator(&mut self, t: usize, generator: Generator, at: i64, frames: i64) -> ClipId {
        let (at, duration) = (self.f(at), self.f(frames));
        self.edit(Edit::PlaceGenerator {
            tracks: vec![self.v[t]],
            placement: Placement::Overwrite(at),
            generator,
            duration,
        })
        .clips[0]
    }

    fn transition(&mut self, clip: ClipId, kind: TransitionKind, frames: i64, al: Alignment) {
        let spec = TransitionSpec::new(kind, self.f(frames)).with_alignment(al);
        self.edit(Edit::AddTransition {
            clip,
            transition: spec,
            with_linked: false,
        });
    }

    fn opacity(&mut self, clip: ClipId, opacity: Opacity) {
        self.edit(Edit::SetOpacity { clip, opacity });
    }

    fn seq(&self) -> Arc<Sequence> {
        Arc::new(self.p.sequence(0).unwrap().clone())
    }

    fn program(&self) -> Program {
        Program::compile(self.seq(), None)
    }

    fn providers(&self) -> (ProviderRegistry, Arc<Library>) {
        let lib = Arc::new(Library {
            files: self.lib.files.clone(),
            sessions: AtomicUsize::new(0),
        });
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Files(Arc::clone(&lib))));
        (providers, lib)
    }

    fn fake(&self, name: &str) -> Arc<FakeFile> {
        Arc::clone(&self.lib.files[Path::new(name)])
    }
}

fn title(text: &str, fade_in: Time, fade_out: Time) -> Generator {
    let mut spec = TitleSpec::new(Template::LowerThird, [text, "Guide"]);
    spec.fade_in = fade_in;
    spec.fade_out = fade_out;
    Generator::title(fc_titles::FORMAT_VERSION, spec.to_value())
}

fn prefs() -> DecodePreferences {
    DecodePreferences::default()
}

/// The source frame a picture shows: its frame number in its file.
fn shown(slot: &Slot, side: &fc_playback::plan::Side) -> Option<(u32, i64)> {
    let Input::File { picture, .. } = side.input else {
        return None;
    };
    let p = slot.picture(picture)?;
    let f = p.frame.frame();
    Some((f.width, i64::from(f.visible.x)))
}

/// Evaluates, resolves and decodes frame `n`.
#[allow(clippy::too_many_arguments)]
fn produce(
    eval: &mut Evaluator<'_>,
    sources: &mut Sources,
    pool: &mut CursorPool,
    names: &Names,
    providers: &ProviderRegistry,
    slot: &mut Slot,
    n: i64,
    epoch: u64,
) {
    eval.evaluate_into(n, epoch, slot);
    sources.resolve_slot(slot, names);
    decode_slot(slot, sources, pool, providers).expect("nothing is opening");
}

// ----------------------------------------------------------------------------------------
// Timeline parity
// ----------------------------------------------------------------------------------------

/// What the timeline says a side is, computed here independently of the evaluator.
struct RefSide {
    clip: ClipId,
    source_time: Time,
    opacity: f32,
    weight: f32,
    drawable: bool,
    file_or_solid: bool,
}

fn ref_side(seq: &Sequence, c: &ClipLayer<'_>, weight: f32, time: Time) -> RefSide {
    let (opacity, drawable, file_or_solid) = match c.source {
        ClipSource::Media(_) => (c.opacity, true, true),
        ClipSource::Generator(g) if g.solid_rgb().is_some() => (c.opacity, true, true),
        ClipSource::Generator(g) if g.is_title() => {
            let track = seq.track_of(c.clip).unwrap();
            let clip = seq.clip(c.clip).unwrap();
            let mut spec = TitleSpec::from_value(g.params.clone()).unwrap();
            let lead = track.transition_to(c.clip).map(|tr| tr.around_cut().0);
            let tail = track.transition_from(c.clip).map(|tr| tr.around_cut().1);
            if lead.is_some() {
                spec.fade_in = Time::ZERO;
            }
            if tail.is_some() {
                spec.fade_out = Time::ZERO;
            }
            let (lead, tail) = (lead.unwrap_or(Time::ZERO), tail.unwrap_or(Time::ZERO));
            let start = clip.timeline_start - lead;
            let fade = spec.opacity_at(time - start, clip.duration + lead + tail);
            (c.opacity * fade, true, false)
        }
        ClipSource::Generator(_) => (c.opacity, false, false),
    };
    RefSide {
        clip: c.clip,
        source_time: c.source_time,
        opacity,
        weight,
        drawable,
        file_or_solid,
    }
}

impl RefSide {
    fn active(&self) -> bool {
        self.weight > 0.0 && self.opacity > 0.0 && self.drawable
    }

    fn covering(&self) -> bool {
        self.weight <= 0.0 || (self.opacity >= 1.0 && self.file_or_solid)
    }
}

fn check_side(n: i64, got: &fc_playback::plan::Side, want: &RefSide) {
    assert_eq!(got.clip, want.clip, "frame {n}");
    assert_eq!(got.source_time, want.source_time, "frame {n}");
    assert_eq!(
        got.opacity.to_bits(),
        want.opacity.to_bits(),
        "frame {n}: opacity {} vs {}",
        got.opacity,
        want.opacity
    );
    assert_eq!(got.input.is_active(), want.active(), "frame {n} {:?}", got);
}

/// Checks every frame of `program` against the timeline's own composite query.
fn check_parity(program: &Program) {
    let seq = program.sequence();
    let mut eval = Evaluator::new(program);
    let mut slot = program.slot();
    let mut layers_seen = 0;
    for n in 0..program.frames() {
        eval.evaluate_into(n, 1, &mut slot);
        assert_eq!(slot.index, n);
        assert_eq!(slot.time, program.frame_rate().time_of_frame(n));
        let comp = seq.composite_at_frame(n);
        let mut want = Vec::new();
        for vl in &comp.layers {
            let (sides, join) = match &vl.content {
                LayerContent::Clip(c) => (vec![ref_side(seq, c, 1.0, comp.time)], None),
                LayerContent::Transition(t) => {
                    let (wa, wb) = t.weights();
                    (
                        vec![
                            ref_side(seq, &t.outgoing, wa, comp.time),
                            ref_side(seq, &t.incoming, wb, comp.time),
                        ],
                        Some(t),
                    )
                }
            };
            let dip = join.map_or(0.0, |t| match t.kind.dip_color() {
                Some(_) => {
                    let (wa, wb) = t.weights();
                    (1.0 - wa - wb).clamp(0.0, 1.0)
                }
                None => 0.0,
            });
            if !sides.iter().any(RefSide::active) && dip <= 0.0 {
                continue;
            }
            let covers = vl.opaque || sides.iter().all(RefSide::covering);
            want.push((vl.track, sides, join.cloned(), covers));
            if covers {
                break;
            }
        }
        assert_eq!(
            slot.layers.len(),
            want.len(),
            "frame {n}: {:?}",
            slot.layers
        );
        layers_seen += want.len();
        for (got, (track, sides, join, covers)) in slot.layers.iter().zip(&want) {
            assert_eq!(got.track, *track, "frame {n}");
            assert_eq!(got.opaque, *covers, "frame {n}");
            check_side(n, &got.a, &sides[0]);
            match (join, got.mix, &got.b) {
                (None, Mix::Single, None) => {}
                (
                    Some(t),
                    Mix::Join {
                        id,
                        progress,
                        turn,
                        weights,
                        dip_rgb,
                    },
                    Some(b),
                ) => {
                    check_side(n, b, &sides[1]);
                    let (wa, wb) = t.weights();
                    assert_eq!(id, t.transition, "frame {n}");
                    assert_eq!(progress, t.progress, "frame {n}");
                    assert_eq!(turn, t.turn, "frame {n}");
                    assert_eq!(weights[0].to_bits(), wa.to_bits(), "frame {n}");
                    assert_eq!(weights[1].to_bits(), wb.to_bits(), "frame {n}");
                    assert_eq!(dip_rgb, t.kind.dip_color(), "frame {n}");
                }
                other => panic!("frame {n}: mixes differ: {other:?}"),
            }
            // Every active file side points at a request for its media and source time.
            for side in got.sides() {
                if let Input::File { media, picture, .. } = side.input {
                    let r = &slot.requests[usize::from(picture.0)];
                    assert_eq!((r.media, r.source_time), (media, side.source_time));
                }
            }
        }
    }
    assert!(layers_seen > 0);
}

/// Two tracks of cuts, dissolves and dips at every alignment, titles with fades over a cut
/// and into a transition, translucent files and solids with fades, a hidden track.
fn busy(rate: FrameRate) -> Tl {
    let mut tl = Tl::new(rate, 3);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::from_seconds(Rational::new(1, 2)));
    let x = tl.append(0, a, 24, 48);
    let y = tl.append(0, b, 240, 48);
    tl.transition(x, TransitionKind::CrossDissolve, 12, Alignment::Center);
    let z = tl.append(0, a, 600, 30);
    tl.transition(y, TransitionKind::DipToBlack, 7, Alignment::StartAtCut);
    let w = tl.append(0, b, 48, 40);
    // Odd and centered: starts half a frame off the grid.
    tl.transition(z, TransitionKind::CrossDissolve, 5, Alignment::Center);
    tl.append(0, a, 30, 20);
    tl.transition(w, TransitionKind::DipToWhite, 3, Alignment::EndAtCut);

    let fade = tl.f(6);
    let t1 = tl.generator(1, title("Amina", fade, fade), 30, 40);
    tl.generator(1, title("Haddad", fade, fade), 70, 20);
    tl.transition(t1, TransitionKind::CrossDissolve, 6, Alignment::Center);
    let solid = tl.generator(1, Generator::solid_color([0.2, 0.4, 0.6]), 100, 20);
    let (f4, f8) = (tl.f(4), tl.f(8));
    tl.opacity(solid, Opacity::new(0.5).with_fades(f4, f4));
    let m = tl.place(1, b, 1000, 130, 30);
    tl.opacity(m, Opacity::new(0.75).with_fades(f8, Time::ZERO));
    tl.generator(
        1,
        Generator::new("particles", 1, serde_json::json!({})),
        160,
        10,
    );

    // A hidden track over everything changes nothing.
    tl.place(2, a, 0, 0, 200);
    let v3 = tl.v[2];
    tl.edit(Edit::SetTrackFlags {
        track: v3,
        flags: TrackFlags {
            muted: true,
            ..TrackFlags::default()
        },
    });
    tl
}

#[test]
fn plans_match_the_timeline_at_every_frame() {
    for rate in [
        FrameRate::FPS_24,
        FrameRate::FPS_60,
        FrameRate::new(24000, 1001),
    ] {
        let program = busy(rate).program();
        assert!(program.problems().is_empty(), "{:?}", program.problems());
        check_parity(&program);
    }
}

#[test]
fn titles_keep_showing_in_their_handles() {
    let tl = busy(FrameRate::FPS_24);
    let program = tl.program();
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    // T1 ends at 70 with a six-frame dissolve into T2: frames 67..73. In its handle (70..73)
    // the outgoing title still shows at the strength it had before the dissolve.
    for n in 67..73 {
        eval.evaluate_into(n, 1, &mut slot);
        let titles = &slot.layers[0];
        let Mix::Join { weights, .. } = titles.mix else {
            panic!("frame {n}: {:?}", titles.mix)
        };
        assert!(weights[0] > 0.0);
        assert!(
            (titles.a.opacity - 1.0).abs() < 1e-6,
            "frame {n}: the out-edge fade gives way to the dissolve, {}",
            titles.a.opacity
        );
        let Some(b) = titles.b else { panic!() };
        if n > 67 {
            assert!(b.input.is_active() && b.opacity > 0.99, "frame {n}: {b:?}");
        }
    }
    // Two titles that look the same would share an image; these two don't.
    assert_eq!(program.titles().len(), 2);
}

#[test]
fn joins_weigh_as_the_design_says() {
    for kind in [TransitionKind::CrossDissolve, TransitionKind::DipToBlack] {
        let mut tl = Tl::new(FrameRate::FPS_24, 1);
        let a = tl.file("a.mov", Time::ZERO);
        let b = tl.file("b.mov", Time::ZERO);
        let x = tl.append(0, a, 0, 24);
        tl.append(0, b, 100, 24);
        tl.transition(x, kind.clone(), 4, Alignment::StartAtCut);
        let program = tl.program();
        let mut eval = Evaluator::new(&program);
        let mut slot = program.slot();
        let dip = kind.is_dip();
        let expected: [(i64, [f32; 2]); 3] = if dip {
            [(0, [1.0, 0.0]), (2, [0.0, 0.0]), (3, [0.0, 0.5])]
        } else {
            [(0, [1.0, 0.0]), (2, [0.5, 0.5]), (3, [0.25, 0.75])]
        };
        for (offset, weights) in expected {
            eval.evaluate_into(24 + offset, 1, &mut slot);
            assert_eq!(slot.layers.len(), 1);
            let layer = slot.layers[0];
            let Mix::Join { weights: got, .. } = layer.mix else {
                panic!("{kind:?} offset {offset}: {:?}", layer.mix)
            };
            assert_eq!(got, weights, "{kind:?} offset {offset}");
            assert!(layer.opaque, "{kind:?} offset {offset}");
            let b = layer.b.unwrap();
            assert_eq!(layer.a.input.is_active(), weights[0] > 0.0);
            assert_eq!(b.input.is_active(), weights[1] > 0.0);
            // Only the sides with weight are decoded.
            let active = usize::from(weights[0] > 0.0) + usize::from(weights[1] > 0.0);
            assert_eq!(slot.requests.len(), active, "{kind:?} offset {offset}");
        }
        // Offset 4: the incoming clip alone.
        eval.evaluate_into(28, 1, &mut slot);
        assert_eq!(slot.layers[0].mix, Mix::Single);
        assert_eq!(slot.requests.len(), 1);
    }

    // A three-frame dip from the cut turns on its second frame, a third of the way.
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let a = tl.file("a.mov", Time::ZERO);
    let x = tl.append(0, a, 0, 24);
    let y = tl.append(0, a, 100, 24);
    tl.transition(x, TransitionKind::DipToBlack, 3, Alignment::StartAtCut);
    tl.append(0, a, 300, 24);
    tl.transition(y, TransitionKind::DipToWhite, 1, Alignment::StartAtCut);
    let program = tl.program();
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    eval.evaluate_into(25, 1, &mut slot);
    let Mix::Join { turn, weights, .. } = slot.layers[0].mix else {
        panic!()
    };
    assert_eq!(turn, Rational::new(1, 3));
    assert_eq!(weights, [0.0, 0.0]);
    // A one-frame dip is its color alone: nothing decoded, nothing below shows.
    eval.evaluate_into(48, 1, &mut slot);
    let layer = slot.layers[0];
    let Mix::Join {
        weights, dip_rgb, ..
    } = layer.mix
    else {
        panic!("{:?}", layer.mix)
    };
    assert_eq!((weights, dip_rgb), ([0.0, 0.0], Some([1.0, 1.0, 1.0])));
    assert_eq!(layer.mix.dip_weight(), 1.0);
    assert!(layer.opaque && slot.requests.is_empty());
}

#[test]
fn covered_layers_are_skipped() {
    let mut tl = Tl::new(FrameRate::FPS_24, 3);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::ZERO);
    let c = tl.file("c.mov", Time::ZERO);
    tl.place(0, a, 0, 0, 96);
    // V2: an opaque clip, then a dissolve into a translucent one, then a fade from nothing.
    let x = tl.place(1, b, 0, 0, 24);
    let y = tl.place(1, c, 100, 24, 24);
    tl.transition(x, TransitionKind::CrossDissolve, 4, Alignment::StartAtCut);
    tl.opacity(y, Opacity::new(0.5));
    let z = tl.place(1, b, 500, 60, 24);
    let f4 = tl.f(4);
    tl.opacity(z, Opacity::default().with_fades(f4, Time::ZERO));
    let program = tl.program();
    let (runs_a, runs_b) = (
        program.run_of(program.sequence().track(tl.v[0]).unwrap().clips()[0].id),
        program.run_of(x),
    );
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    let tracks = |slot: &Slot| slot.layers.iter().map(|l| l.track).collect::<Vec<_>>();

    // An opaque V2 hides V1: V1 is never requested.
    eval.evaluate_into(10, 1, &mut slot);
    assert_eq!(tracks(&slot), [tl.v[1]]);
    assert!(slot.requests.iter().all(|r| Some(r.run) == runs_b));

    // The dissolve's first frame: the translucent incoming clip has no weight yet, so the
    // layer still covers although the timeline doesn't call it opaque.
    assert!(!program.sequence().composite_at_frame(24).layers[0].opaque);
    eval.evaluate_into(24, 1, &mut slot);
    assert_eq!(tracks(&slot), [tl.v[1]]);
    assert!(slot.layers[0].opaque);
    // Once it has weight, V1 shows through.
    eval.evaluate_into(26, 1, &mut slot);
    assert_eq!(tracks(&slot), [tl.v[1], tl.v[0]]);
    assert!(slot.requests.iter().any(|r| Some(r.run) == runs_a));

    // A clip fading in from nothing is skipped on its first frame: nothing of it to decode.
    eval.evaluate_into(60, 1, &mut slot);
    assert_eq!(tracks(&slot), [tl.v[0]]);
    assert_eq!(slot.requests.len(), 1);
    eval.evaluate_into(61, 1, &mut slot);
    assert_eq!(tracks(&slot), [tl.v[1], tl.v[0]]);
    assert_eq!(slot.requests.len(), 2);
}

// ----------------------------------------------------------------------------------------
// Cursors
// ----------------------------------------------------------------------------------------

#[test]
fn splits_and_grades_rebind_only_the_active_look() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let media = tl.file("a.mov", Time::ZERO);
    let left = tl.append(0, media, 100, 48);
    let first = tl.program();
    let run = RunId(left.0);
    assert_eq!(first.run_of(left), Some(run));
    let (providers, _) = tl.providers();
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    let mut sources = Sources::new(Resolve::Original);
    let cache = LutCache::default();
    let names = Names(tl.names.0.clone());
    let mut snapshot = |program: &Program, epoch, previous| {
        let mut slot = program.slot();
        pool.begin(program.id(), epoch);
        produce(
            &mut Evaluator::new(program),
            &mut sources,
            &mut pool,
            &names,
            &providers,
            &mut slot,
            30,
            epoch,
        );
        assert_eq!(shown(&slot, &slot.layers[0].a), Some((1, 130)));
        let mut looks = LookTable::new(program, previous);
        assert!(looks.prepare(&slot, program, &sources, &cache));
        (slot, looks)
    };
    let (original, looks) = snapshot(&first, 1, None);
    let titles = TitleBindings::empty();
    let tgt = target(160, 90);
    let before = bind(&original, &looks, &titles, tgt);
    let right = tl
        .edit(Edit::Split {
            clip: left,
            at: tl.f(24),
            with_linked: false,
        })
        .clips[0];
    let split = Program::compile(tl.seq(), Some(&first));
    assert_eq!(split.run_of(right), Some(run));
    assert_eq!(split.run_of(left), Some(run));
    let (after, rebound) = snapshot(&split, 2, Some(&looks));
    let Input::File { look, .. } = after.layers[0].a.input else {
        panic!()
    };
    assert_eq!(after.layers[0].a.clip, right);
    assert!(before.same_composition(&bind(&after, &rebound, &titles, tgt)));
    assert!(!before.same_composition(&bind(
        &after,
        &rebound,
        &titles,
        Target { surface: 2, ..tgt }
    )));
    let grade = |clip| Edit::SetOperations {
        clip,
        operations: vec![
            GradeParams {
                exposure: 1.0,
                ..Default::default()
            }
            .to_operation(1),
        ],
    };
    tl.edit(grade(left));
    let away = Program::compile(tl.seq(), Some(&split));
    let (still, offscreen) = snapshot(&away, 3, Some(&rebound));
    assert!(before.same_composition(&bind(&still, &offscreen, &titles, tgt)));
    tl.edit(grade(right));
    let graded = Program::compile(tl.seq(), Some(&away));
    let (changed, active) = snapshot(&graded, 4, Some(&offscreen));
    assert!(!before.same_composition(&bind(&changed, &active, &titles, tgt)));
    assert!(
        bind(&after, &active, &titles, tgt)
            .appearance(look)
            .is_none()
    );
    assert_eq!(tl.fake("a.mov").seeks(), 1);
    assert_eq!(tl.fake("a.mov").opens(), 1);

    for speed in [Rational::from_int(2), Rational::ONE] {
        tl.edit(Edit::SetSpeed {
            clip: right,
            speed,
            ripple: true,
            with_linked: false,
        });
        let edited = tl.program();
        assert_eq!(edited.run_of(left), Some(run));
        assert_eq!(
            edited.run_of(right),
            Some(if speed == Rational::ONE {
                run
            } else {
                RunId(right.0)
            })
        );
    }
}

#[test]
fn resolving_again_shares_aliases_and_discards_relinked_pictures() {
    let mut tl = Tl::new(FrameRate::FPS_24, 2);
    let origin = tl.f(10);
    let a = tl.file("a.mov", origin);
    let b = tl.file("b.mov", origin);
    tl.append(0, a, 16, 24);
    let top = tl.append(1, b, 16, 24);
    tl.opacity(top, Opacity::new(0.5));
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    sources.insert(b, tl.names.original(a).unwrap());
    let mut slot = program.slot();
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    pool.begin(program.id(), 1);
    produce(
        &mut Evaluator::new(&program),
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        2,
        1,
    );
    assert_eq!(slot.requests.len(), 1);
    assert_eq!(slot.requests[0].wanted_pts, tl.f(28));
    assert_eq!(shown(&slot, &slot.layers[0].a), Some((1, 18)));
    assert_eq!(shown(&slot, &slot.layers[1].a), Some((1, 18)));
    let old = slot.requests[0].source.unwrap();
    sources = Sources::new(Resolve::Original);
    sources.resolve_slot(&mut slot, &tl.names);
    assert!(sources.get(old).is_none());
    assert!(!slot.is_sealed());
    assert_eq!(slot.requests.len(), 2);
    assert!(slot.requests.iter().all(|r| r.wanted_pts == tl.f(28)));
    decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
    assert_eq!(shown(&slot, &slot.layers[0].a), Some((2, 18)));
    assert_eq!(shown(&slot, &slot.layers[1].a), Some((1, 18)));
    let mut broken = tl.names.original(b).unwrap();
    broken.path = "missing.mov".into();
    sources.insert(b, broken);
    sources.resolve_slot(&mut slot, &tl.names);
    decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
    let failure = slot.error.clone().expect("the top picture failed");
    sources.insert(a, tl.names.original(b).unwrap());
    sources.resolve_slot(&mut slot, &tl.names);
    assert_eq!(
        slot.error.as_ref(),
        Some(&failure),
        "the unchanged side is still failed"
    );
    sources.invalidate();
    sources.resolve_slot(&mut slot, &Names::default());
    assert!(slot.error.is_some() && slot.is_sealed());
    sources.invalidate();
    sources.resolve_slot(&mut slot, &tl.names);
    assert!(slot.error.is_none() && !slot.is_sealed());
}

#[test]
fn fractional_speed_handles_use_the_first_contributing_pts() {
    let mut tl = Tl::new(FrameRate::new(24000, 1001), 1);
    let origin = Time::from_seconds(Rational::new(7, 10));
    let m = tl.file("a.mov", origin);
    let x = tl.append(0, m, 10, 24);
    let speed = Rational::new(2, 5);
    let y = tl
        .edit(Edit::Append {
            tracks: vec![tl.v[0]],
            clip: NewClip::new(m, tl.f(100), tl.f(30)).with_speed(speed),
        })
        .clips[0];
    tl.transition(x, TransitionKind::CrossDissolve, 5, Alignment::Center);
    let program = tl.program();
    let mut horizon = Horizon::new(&program, Duration::from_secs(2));
    let mut eval = Evaluator::new(&program);
    let mut runs = Vec::new();
    horizon.seed(1, 0);
    horizon.advance(&mut eval, 0, &mut runs, &mut Vec::new());
    // The join starts at 21.5, so the first sample is two timeline frames before the cut.
    let incoming = runs.iter().find(|r| r.clip == y).unwrap();
    assert_eq!(incoming.frame, 22);
    assert_eq!(incoming.source_time, tl.f(100) - tl.f(2).scale(speed));
    let mut sources = Sources::new(Resolve::Original);
    let (providers, _) = tl.providers();
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    pool.begin(program.id(), 1);
    let job = pool
        .prepare(
            incoming.run,
            sources.resolve(m, &tl.names).unwrap(),
            origin + incoming.source_time,
            incoming.frame,
        )
        .unwrap();
    assert_eq!(job.at, origin + incoming.source_time);
    assert_eq!(
        pool.accept(open_run(job, &providers, &|_| false)),
        Accepted::Ready
    );
    let mut slot = program.slot();
    for (n, frame) in (22..28).zip([99, 99, 100, 100, 100, 101]) {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        let l = slot.layers[0];
        let side = l.b.unwrap_or(l.a);
        assert_eq!(side.speed, speed);
        assert_eq!(side.source_time, tl.f(100) + tl.f(n - 24).scale(speed));
        assert_eq!(shown(&slot, &side), Some((1, frame)), "timeline frame {n}");
    }
    assert_eq!(tl.fake("a.mov").seeks(), 2);
}

#[test]
fn render_groups_keep_bottom_first_order_and_outgoing_incoming_factors() {
    let mut tl = Tl::new(FrameRate::FPS_60, 2);
    tl.generator(0, Generator::solid_color([0.0, 0.0, 1.0]), 0, 48);
    let a = tl.generator(1, Generator::solid_color([1.0, 0.0, 0.0]), 0, 24);
    let b = tl.generator(1, Generator::solid_color([0.0, 1.0, 0.0]), 24, 24);
    tl.opacity(a, Opacity::new(0.5));
    tl.opacity(b, Opacity::new(0.25));
    tl.transition(a, TransitionKind::CrossDissolve, 4, Alignment::StartAtCut);
    let program = tl.program();
    let mut slot = program.slot();
    Evaluator::new(&program).evaluate_into(27, 1, &mut slot);
    let mut groups = Vec::new();
    bind(
        &slot,
        &LookTable::new(&program, None),
        &TitleBindings::empty(),
        target(80, 60),
    )
    .groups_into(&mut groups);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].a.input, fc_render::Input::Solid([0.0, 0.0, 1.0]));
    assert_eq!(groups[1].a.input, fc_render::Input::Solid([1.0, 0.0, 0.0]));
    assert_eq!(groups[1].b.input, fc_render::Input::Solid([0.0, 1.0, 0.0]));
    assert_eq!(groups[1].factors(), [0.125, 0.1875, 0.0]);
}

#[test]
fn a_same_file_dissolve_decodes_with_two_cursors_without_seeking_again() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let c = tl.file("c.mov", Time::ZERO);
    // C at 1 s and C at 13 s, three seconds each, with a half-second dissolve between.
    let x = tl.append(0, c, 24, 72);
    let y = tl.append(0, c, 312, 72);
    tl.transition(x, TransitionKind::CrossDissolve, 12, Alignment::Center);
    let program = tl.program();
    let (run_x, run_y) = (program.run_of(x).unwrap(), program.run_of(y).unwrap());
    assert_ne!(run_x, run_y, "two parts of one file are two runs");
    let (providers, lib) = tl.providers();
    let file = tl.fake("c.mov");
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 7, prefs());
    let mut sources = Sources::new(Resolve::Preview(PreviewCeiling::ProxyAtViewerSize));
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    let mut both = 0;
    for n in 0..program.frames() {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        assert!(
            slot.is_sealed() && slot.error.is_none(),
            "frame {n}: {:?}",
            slot.error
        );
        let layer = slot.layers[0];
        let out = shown(&slot, &layer.a);
        let inc = layer.b.and_then(|b| shown(&slot, &b));
        let expect = |clip_from: i64, clip_start: i64| (1, clip_from + n - clip_start);
        match layer.mix {
            Mix::Single if n < 72 => assert_eq!(out, Some(expect(24, 0)), "frame {n}"),
            Mix::Single => assert_eq!(out, Some(expect(312, 72)), "frame {n}"),
            Mix::Join { .. } => {
                if layer.a.input.is_active() {
                    assert_eq!(out, Some(expect(24, 0)), "frame {n}");
                }
                if let Some(inc) = inc {
                    // Before its in point: the handle.
                    assert_eq!(inc, expect(312, 72), "frame {n}");
                    both += 1;
                }
            }
        }
        assert!(pool.sessions() <= 2);
    }
    assert_eq!(both, 11, "frames showing both parts");
    assert_eq!(file.opens(), 2, "one session per run");
    assert_eq!(file.seeks(), 2, "each session seeks once, when it opens");
    assert_eq!(pool.stats().opens, 2);
    drop(pool);
    assert_eq!(lib.sessions.load(Ordering::SeqCst), 0);
}

#[test]
fn pictures_are_the_last_frame_at_or_before_the_wanted_time() {
    // Variable frame times from a nonzero stream origin.
    let origin = Time::from_seconds(Rational::new(7, 10));
    let pts: Vec<Time> = [0, 30, 70, 80, 130, 200, 210, 260, 300, 340, 400, 450, 500]
        .iter()
        .map(|&ms| origin + Time::from_seconds(Rational::new(ms, 1000)))
        .collect();
    let mut tl = Tl::new(FrameRate::FPS_60, 1);
    let v = tl.add_file("v.mov", origin, FakeFile::variable(9, &pts));
    tl.append(0, v, 0, 30);
    let program = tl.program();
    let (providers, _lib) = tl.providers();
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 18, prefs());
    let mut sources = Sources::new(Resolve::Preview(PreviewCeiling::ProxyAtViewerSize));
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    let mut keys = Vec::new();
    for n in 0..30 {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        let wanted = origin + tl.f(n);
        let Input::File {
            wanted_pts,
            picture,
            ..
        } = slot.layers[0].a.input
        else {
            panic!()
        };
        assert_eq!(
            wanted_pts, wanted,
            "the source's start plus the source time"
        );
        let p = slot.picture(picture).unwrap();
        let expect = *pts.iter().rev().find(|&&t| t <= wanted).unwrap();
        assert_eq!(p.actual_pts, expect, "frame {n}");
        keys.push((p.key, p.frame.clone()));
    }
    // A picture shown on several frames is one lease and one key.
    for pair in keys.windows(2) {
        let ((k0, l0), (k1, l1)) = (&pair[0], &pair[1]);
        assert_eq!(k0 == k1, l0.same(l1));
    }
    assert!(keys.windows(2).any(|w| w[0].0 == w[1].0));
}

#[test]
fn handles_are_prepared_before_a_transition() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::ZERO);
    let c = tl.file("c.mov", Time::ZERO);
    let x = tl.append(0, a, 0, 96);
    let y = tl.append(0, b, 240, 96);
    tl.transition(x, TransitionKind::CrossDissolve, 24, Alignment::Center);
    // A short clip between two cuts, well inside one window.
    let s = tl.append(0, c, 50, 6);
    tl.append(0, a, 1000, 48);
    let program = tl.program();
    let (run_b, run_s) = (program.run_of(y).unwrap(), program.run_of(s).unwrap());
    let window = Duration::from_millis(1500);
    assert_eq!(wanted_frames(window, FrameRate::FPS_24), 36);

    let mut horizon = Horizon::new(&program, window);
    let mut eval = Evaluator::new(&program);
    horizon.seed(1, 0);
    let mut prewarms: Vec<(i64, Prewarm)> = Vec::new();
    let mut titles: Vec<TitleNeed> = Vec::new();
    let mut found = Vec::new();
    for playhead in 0..program.frames() {
        found.clear();
        horizon.advance(&mut eval, playhead, &mut found, &mut titles);
        prewarms.extend(found.iter().map(|p| (playhead, *p)));
    }
    assert!(titles.is_empty());
    // The incoming clip first contributes one frame into the dissolve (84..108), from its
    // handle half a second before its in point, and is named 36 frames ahead.
    let (asked, pb) = prewarms.iter().find(|(_, p)| p.run == run_b).unwrap();
    assert_eq!(pb.frame, 85);
    assert_eq!(*asked, 85 - 36);
    assert_eq!(pb.clip, y);
    assert_eq!(
        pb.source_time,
        tl.f(240) - tl.f(12) + tl.f(1),
        "in the handle, at the first frame with weight"
    );
    // The short clip is not missed.
    assert!(prewarms.iter().any(|(_, p)| p.run == run_s));
    // Deadline order.
    assert!(prewarms.windows(2).all(|w| w[0].1.frame <= w[1].1.frame));
    assert_eq!(horizon.peak(), 2, "the dissolve needs two runs at once");

    // Prepared on the opener's side, the incoming run shows without another seek.
    let (providers, _lib) = tl.providers();
    let file_b = tl.fake("b.mov");
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 7, prefs());
    let mut sources = Sources::new(Resolve::Preview(PreviewCeiling::ProxyAtViewerSize));
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    assert_eq!(pool.expect(horizon.peak()), Ok(7));
    for n in 0..program.frames() {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        if n == *asked {
            let source = sources.resolve(pb.media, &tl.names).unwrap().clone();
            let job = pool
                .prepare(pb.run, &source, pb.media_time(&source), pb.frame)
                .unwrap();
            assert!(pool.is_opening(run_b));
            let reply = open_run(job, &providers, &|_| false);
            assert_eq!(pool.accept(reply), Accepted::Ready);
            assert!(pool.is_ready(run_b));
            assert_eq!(file_b.seeks(), 1, "positioned once, by the opener");
        }
    }
    assert_eq!(file_b.opens(), 1);
    assert_eq!(file_b.seeks(), 1, "no seek when the incoming run starts");
    // Later cuts switch the decoders their runs no longer need instead of opening more.
    assert_eq!(pool.stats().opens, 1, "a here; b by the opener");
    assert_eq!(pool.stats().switches, 2, "a's decoder to c, b's to a");
}

#[test]
fn stale_opener_replies_are_rejected() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::ZERO);
    tl.append(0, a, 0, 48);
    let y = tl.append(0, b, 100, 48);
    let program = tl.program();
    let run_b = program.run_of(y).unwrap();
    let (providers, lib) = tl.providers();
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 7, prefs());
    let mut sources = Sources::new(Resolve::Preview(PreviewCeiling::ProxyAtViewerSize));
    let source = sources.resolve(b, &tl.names).unwrap().clone();

    // A seek arrives while the run opens: the reply is stale and doesn't count as prepared.
    pool.begin(program.id(), 1);
    let job = pool.prepare(run_b, &source, tl.f(100), 48).unwrap();
    let reply = open_run(job, &providers, &|_| false);
    pool.begin(program.id(), 2);
    assert_eq!(reply.ticket.epoch, 1);
    assert_eq!(pool.accept(reply), Accepted::Stale);
    assert!(!pool.is_ready(run_b) && !pool.is_opening(run_b));
    assert_eq!(pool.stats().stale_replies, 1);
    // Its session is kept idle and still serves the run, at the new position.
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        70,
        2,
    );
    assert_eq!(shown(&slot, &slot.layers[0].a), Some((2, 122)));
    assert_eq!(tl.fake("b.mov").opens(), 1);

    // A program switch makes pending opens stale too, and so does a cancelled job.
    let edited = Program::compile(tl.seq(), Some(&program));
    assert_ne!(edited.id(), program.id());
    pool.begin(program.id(), 3);
    pool.release(run_b);
    let job = pool.prepare(run_b, &source, tl.f(100), 48).unwrap();
    pool.begin(edited.id(), 3);
    assert_eq!(
        pool.accept(open_run(job, &providers, &|_| false)),
        Accepted::Stale
    );
    let job = pool.prepare(run_b, &source, tl.f(100), 48).unwrap();
    let cancelled = open_run(job, &providers, &|_| true);
    pool.begin(edited.id(), 4);
    assert_eq!(pool.accept(cancelled), Accepted::Stale);

    // A reply for a session the pool closed meanwhile is closed.
    pool.begin(edited.id(), 5);
    let job = pool.prepare(run_b, &source, tl.f(100), 48).unwrap();
    pool.clear();
    assert_eq!(
        pool.accept(open_run(job, &providers, &|_| false)),
        Accepted::Stale
    );
    assert_eq!(pool.sessions(), 0);
    assert_eq!(
        lib.sessions.load(Ordering::SeqCst),
        0,
        "every decoder closed"
    );

    // A current reply prepares the run.
    let job = pool.prepare(run_b, &source, tl.f(100), 48).unwrap();
    assert_eq!(
        pool.accept(open_run(job, &providers, &|_| false)),
        Accepted::Ready
    );
    assert!(pool.is_ready(run_b));
}

#[test]
fn opener_cancellation_is_stale_even_without_an_epoch_change() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let m = tl.file("a.mov", Time::ZERO);
    let run = RunId(tl.append(0, m, 0, 48).0);
    let program = tl.program();
    let (providers, lib) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let src = sources.resolve(m, &tl.names).unwrap();
    let make_pool = || {
        let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
        pool.begin(program.id(), 1);
        pool
    };
    let mut pool = make_pool();
    let job = |p: &mut CursorPool| p.prepare(run, src, Time::ZERO, 0).unwrap();
    // Same program, epoch, run, source and first job, but a different pool.
    let mut old = make_pool();
    let foreign = open_run(job(&mut old), &providers, &|_| false);
    let current = job(&mut pool);
    assert_eq!(pool.accept(foreign), Accepted::Stale);
    assert!(pool.is_opening(run));
    assert_eq!(
        pool.accept(open_run(current, &providers, &|_| true)),
        Accepted::Stale
    );
    assert_eq!(pool.sessions(), 0);
    let reply = open_run(job(&mut pool), &providers, &|_| false);
    assert_eq!(pool.accept(reply), Accepted::Ready);
    // Cancelled after its session opened, a job gives the session back idle: opening is the
    // expensive part, and it is positioned again when used.
    pool.release(run);
    let reused = job(&mut pool);
    assert_eq!(
        pool.accept(open_run(reused, &providers, &|_| true)),
        Accepted::Stale
    );
    assert!(!pool.is_ready(run) && !pool.is_opening(run));
    assert_eq!(pool.sessions(), 1);
    let file = tl.fake("a.mov");
    let opens = file.opens();
    let again = open_run(job(&mut pool), &providers, &|_| false);
    assert_eq!(pool.accept(again), Accepted::Ready);
    assert_eq!(file.opens(), opens);
    pool.clear();
    assert_eq!(lib.sessions.load(Ordering::SeqCst), 0);
    let before = file.seeks();
    let primed = open_run(job(&mut pool), &providers, &|_| file.seeks() > before);
    assert_eq!(pool.accept(primed), Accepted::Stale);
    assert!(!pool.is_ready(run));
    assert_eq!(pool.stats().failures, 0);
    assert_eq!(lib.sessions.load(Ordering::SeqCst), 1);
    // Even if transport revisits an earlier epoch number, its old reply stays stale.
    let stale = open_run(job(&mut pool), &providers, &|_| false);
    pool.begin(program.id(), 2);
    pool.begin(program.id(), 1);
    assert_eq!(pool.accept(stale), Accepted::Stale);
    let late = open_run(job(&mut pool), &providers, &|_| false);
    pool.set_prefs(DecodePreferences {
        keep_on_gpu: false,
        ..prefs()
    });
    assert_eq!(pool.accept(late), Accepted::Stale);
    assert_eq!(pool.sessions(), 0);
}

#[test]
fn a_failed_prime_consumes_only_the_first_attempt() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let mut bad = FakeFile::regular(1, tl.rate, 10, Time::ZERO);
    bad.fail_at = Some(0);
    let m = tl.add_file("bad.mov", Time::ZERO, bad);
    let run = RunId(tl.append(0, m, 0, 8).0);
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    pool.begin(program.id(), 1);
    let job = pool
        .prepare(run, sources.resolve(m, &tl.names).unwrap(), Time::ZERO, 0)
        .unwrap();
    assert!(
        matches!(pool.accept(open_run(job, &providers, &|_| false)), Accepted::Failed(e) if e.contains("corrupt"))
    );
    assert!(!pool.is_ready(run));
    let mut slot = program.slot();
    produce(
        &mut Evaluator::new(&program),
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        0,
        1,
    );
    assert!(slot.error.as_ref().unwrap().contains("corrupt"));
    assert_eq!(tl.fake("bad.mov").opens(), 2);
    assert_eq!(pool.stats().failures, 2);
    // A structural edit can reuse the epoch number and the first clip's run.
    let edited = Program::compile(tl.seq(), Some(&program));
    pool.begin(edited.id(), 1);
    produce(
        &mut Evaluator::new(&edited),
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        3,
        1,
    );
    assert!(slot.error.is_none());
}

#[test]
fn prewarm_skips_expired_deadlines_and_rounds_up_submicrosecond_remainders() {
    let mut tl = Tl::new(FrameRate::FPS_60, 1);
    assert_eq!(
        wanted_frames(Duration::from_nanos(300_000_001), tl.rate),
        19
    );
    assert_eq!(wanted_frames(Duration::from_millis(300), tl.rate), 18);
    let a = tl.file("a.mov", Time::ZERO);
    tl.append(0, a, 0, 24);
    tl.append(0, a, 300, 24);
    let last = tl.append(0, a, 600, 24);
    let program = tl.program();
    let mut horizon = Horizon::new(&program, Duration::from_millis(100));
    horizon.seed(1, 0);
    let mut eval = Evaluator::new(&program);
    let mut runs = Vec::new();
    horizon.advance(&mut eval, 0, &mut runs, &mut Vec::new());
    runs.clear();
    horizon.advance(&mut eval, 55, &mut runs, &mut Vec::new());
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (runs[0].clip, runs[0].frame, runs[0].source_time),
        (last, 55, tl.f(607))
    );
}

#[test]
fn fixed_decoder_pools_bound_the_queue_across_pressure_changes() {
    let mut tl = Tl::new(FrameRate::FPS_60, 2);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::ZERO);
    let bottom = tl.append(0, a, 20, 96);
    let top = tl.place(1, b, 60, 24, 48);
    tl.opacity(top, Opacity::new(0.5));
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 18, prefs());
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        23,
        1,
    );
    assert_eq!(pool.held_surfaces(), 23);
    pool.set_limits(CompositionLimits::UNDER_PRESSURE);
    assert_eq!(
        pool.expect(2),
        Ok(4),
        "32 minus the fixed 23 and 5 overhead"
    );
    let job = pool
        .prepare(
            RunId(top.0),
            sources.resolve(b, &tl.names).unwrap(),
            tl.f(60),
            24,
        )
        .unwrap();
    assert_eq!(job.prefs.frames_held, 9);
    assert_eq!(
        pool.accept(open_run(job, &providers, &|_| false)),
        Accepted::Ready
    );
    for n in 24..27 {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        assert!(slot.error.is_none());
        assert_eq!(pool.held_surfaces(), 32);
        assert_eq!(pool.queue_depth(), 4);
        pool.set_limits(CompositionLimits::STARTING);
    }
    assert_eq!(pool.cursor(RunId(bottom.0)).unwrap().seeks(), 1);
    assert_eq!(tl.fake("b.mov").seeks(), 1);
    pool.set_prefs(DecodePreferences {
        keep_on_gpu: false,
        ..prefs()
    });
    assert_eq!(pool.sessions(), 0);
    assert_eq!(
        pool.held_surfaces(),
        2,
        "both visible pictures are still leased"
    );
    drop(slot);
    pool.sweep();
    assert_eq!(pool.held_surfaces(), 0);
}

#[test]
fn one_held_surface_per_distinct_picture_even_after_close() {
    let mut tl = Tl::new(FrameRate::FPS_60, 1);
    let file = FakeFile::regular(1, FrameRate::FPS_24, 24, Time::ZERO);
    let a = tl.add_file("a.mov", Time::ZERO, file);
    tl.append(0, a, 0, 60);
    tl.generator(0, Generator::solid_color([1.0; 3]), 61, 1);
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let limits = CompositionLimits {
        max_extra_surfaces: 8,
        ..CompositionLimits::STARTING
    };
    let mut pool = CursorPool::new(limits, 3, prefs());
    let mut eval = Evaluator::new(&program);
    pool.begin(program.id(), 1);
    let mut queued = Vec::new();
    let mut looks = LookTable::new(&program, None);
    let titles = TitleBindings::empty();
    let cache = LutCache::default();
    for n in 0..18 {
        let mut slot = program.slot();
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        assert!(slot.error.is_none());
        looks.prepare(&slot, &program, &sources, &cache);
        if let Some(prev) = queued.last() {
            let tgt = target(160, 90);
            assert_eq!(
                bind(prev, &looks, &titles, tgt)
                    .same_composition(&bind(&slot, &looks, &titles, tgt)),
                n * 2 / 5 == (n - 1) * 2 / 5,
                "frame {n}"
            );
        }
        queued.push(slot);
    }
    assert_eq!(pool.frames().leased(), 7);
    let mut next = program.slot();
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut next,
        18,
        1,
    );
    assert!(
        matches!(next.pictures[0], PictureState::Failed(_)),
        "no room for the next pair"
    );
    assert_eq!(pool.stats().failures, 0);
    assert_eq!(pool.frames().overflow(), 0);
    pool.clear();
    assert_eq!(pool.held_surfaces(), 7);
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut next,
        60,
        1,
    );
    assert!(
        next.is_empty() && next.error.is_none(),
        "a gap needs no decoder"
    );
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut next,
        61,
        1,
    );
    assert!(
        !next.is_empty() && next.error.is_none(),
        "a solid needs no decoder"
    );
    queued.drain(..3);
    assert_eq!(pool.held_surfaces(), 6);
    drop(queued);
    pool.sweep();
    assert_eq!(pool.held_surfaces(), 0);
}

#[test]
fn a_pending_speculation_delays_a_live_slot_without_failing_it() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::ZERO);
    tl.append(0, a, 10, 48);
    let future = RunId(tl.append(0, b, 40, 24).0);
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let limits = CompositionLimits {
        max_sessions: 1,
        ..CompositionLimits::STARTING
    };
    let mut pool = CursorPool::new(limits, 8, prefs());
    pool.begin(program.id(), 1);
    let job = pool
        .prepare(future, sources.resolve(b, &tl.names).unwrap(), tl.f(40), 48)
        .unwrap();
    let mut slot = program.slot();
    Evaluator::new(&program).evaluate_into(4, 1, &mut slot);
    sources.resolve_slot(&mut slot, &tl.names);
    assert_eq!(
        decode_slot(&mut slot, &sources, &mut pool, &providers),
        Err(RunError::Opening(future))
    );
    assert!(!slot.is_sealed() && slot.error.is_none());
    assert_eq!(
        pool.accept(open_run(job, &providers, &|_| false)),
        Accepted::Ready
    );
    decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
    assert!(slot.is_sealed() && slot.error.is_none());
    assert_eq!(shown(&slot, &slot.layers[0].a), Some((1, 14)));
    assert_eq!(pool.stats().evictions, 1);
}

#[test]
fn live_reservations_protect_later_requests_and_drop_the_farthest_preparation() {
    let mut tl = Tl::new(FrameRate::FPS_24, 2);
    let m = tl.file("a.mov", Time::ZERO);
    let bottom = RunId(tl.append(0, m, 30, 48).0);
    let top = tl.place(1, m, 240, 24, 24);
    tl.opacity(top, Opacity::new(0.5));
    let near = RunId(tl.append(0, m, 300, 24).0);
    let far = RunId(tl.append(0, m, 480, 24).0);
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut pool = CursorPool::new(
        CompositionLimits {
            max_sessions: 3,
            ..CompositionLimits::STARTING
        },
        8,
        prefs(),
    );
    let mut sources = Sources::new(Resolve::Original);
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    let src = sources.resolve(m, &tl.names).unwrap();
    // The bottom run will be requested second. Neither its ready decoder nor the nearer
    // future cut should be sacrificed for the first request.
    for (run, at, deadline) in [(bottom, 54, 24), (far, 480, 72), (near, 300, 48)] {
        let job = pool.prepare(run, src, tl.f(at), deadline).unwrap();
        assert_eq!(
            pool.accept(open_run(job, &providers, &|_| false)),
            Accepted::Ready
        );
    }
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        24,
        1,
    );
    assert!(slot.error.is_none());
    assert!(pool.is_ready(near) && !pool.is_ready(far));
    assert_eq!(pool.cursor(bottom).unwrap().seeks(), 1);
    assert_eq!(shown(&slot, &slot.layers[1].a), Some((1, 54)));
    assert_eq!(shown(&slot, &slot.layers[0].a), Some((1, 240)));
}

/// Decoders opened while fewer layers showed hold more surfaces each than there are when all
/// of them do. They make room: no layer is left out that fits.
#[test]
fn a_layer_more_finds_room_beside_the_ones_before_it() {
    let limits = CompositionLimits::STARTING;
    for (rate, queue) in [(FrameRate::FPS_24, 8), (FrameRate::FPS_60, 18)] {
        let mut tl = Tl::new(rate, 4);
        for t in 0..4 {
            let m = tl.file(["a.mov", "b.mov", "c.mov", "d.mov"][t], Time::ZERO);
            let clip = tl.place(t, m, 100, 10 * t as i64, 100);
            tl.opacity(clip, Opacity::new(0.5));
        }
        let program = tl.program();
        let (providers, _) = tl.providers();
        let mut pool = CursorPool::new(limits, queue, prefs());
        let mut sources = Sources::new(Resolve::Original);
        let mut eval = Evaluator::new(&program);
        let mut on_screen = program.slot();
        for (epoch, n) in (1..).zip([5, 15, 25, 35, 36, 5, 35]) {
            pool.begin(program.id(), epoch);
            let mut slot = program.slot();
            produce(
                &mut eval,
                &mut sources,
                &mut pool,
                &tl.names,
                &providers,
                &mut slot,
                n,
                epoch,
            );
            assert_eq!(slot.error, None, "frame {n} at {rate:?}: {pool:#?}");
            assert_eq!(slot.requests.len(), 4.min(n as usize / 10 + 1));
            assert!(pool.held_surfaces() <= u32::from(limits.max_extra_surfaces));
            assert!(pool.sessions() <= usize::from(limits.max_sessions));
            on_screen = slot;
        }
        drop(on_screen);
    }
}

#[test]
fn the_ledger_stays_within_its_ceilings() {
    let limits = CompositionLimits::UNDER_PRESSURE;
    let mut tl = Tl::new(FrameRate::FPS_24, 3);
    let files: Vec<MediaId> = ["a.mov", "b.mov", "c.mov", "d.mov"]
        .iter()
        .map(|n| tl.file(n, Time::ZERO))
        .collect();
    // Cuts through four files, then three translucent layers at once.
    for (i, &m) in files.iter().enumerate() {
        tl.append(0, m, 10 * i as i64, 24);
    }
    let x = tl.place(0, files[0], 500, 120, 24);
    let y = tl.place(1, files[1], 500, 120, 24);
    let z = tl.place(2, files[2], 500, 120, 24);
    for clip in [y, z] {
        tl.opacity(clip, Opacity::new(0.5));
    }
    let program = tl.program();
    let (providers, lib) = tl.providers();
    let mut pool = CursorPool::new(limits, 7, prefs());
    let mut sources = Sources::new(Resolve::Preview(PreviewCeiling::ProxyAtViewerSize));
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    for n in 0..96 {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        assert!(slot.error.is_none(), "frame {n}: {:?}", slot.error);
        assert!(
            pool.sessions() <= usize::from(limits.max_sessions),
            "frame {n}"
        );
        assert!(
            pool.held_surfaces() <= u32::from(limits.max_extra_surfaces),
            "frame {n}"
        );
        assert!(lib.sessions.load(Ordering::SeqCst) <= usize::from(limits.max_sessions));
    }
    assert_eq!(
        pool.stats().opens,
        2,
        "the file just left stays open while there is room"
    );
    assert_eq!(pool.stats().switches, 2, "later files switch the older one");

    // Two live runs fill the ledger: a speculative open waits.
    let source = sources.resolve(files[3], &tl.names).unwrap().clone();
    eval.evaluate_into(130, 1, &mut slot);
    sources.resolve_slot(&mut slot, &tl.names);
    assert_eq!(slot.requests.len(), 3);
    let err = pool.reserve(&slot).unwrap_err();
    assert_eq!(err, RunError::Overload { live: 3 });
    // Decoding what fits, the third layer fails as overload and is said so.
    decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
    let failed = slot
        .pictures
        .iter()
        .filter(|p| matches!(p, PictureState::Failed(_)))
        .count();
    assert_eq!(failed, 1);
    assert!(slot.error.is_some());
    assert!(pool.sessions() <= usize::from(limits.max_sessions));
    let run_x = program.run_of(x).unwrap();
    assert!(
        pool.prepare(RunId(run_x.0 + 1000), &source, Time::ZERO, 200)
            .is_none()
    );
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        95,
        1,
    );
    assert!(
        slot.error.is_none(),
        "one overload must not poison later frames"
    );
    // Starting ceilings fit all three.
    pool.set_limits(CompositionLimits::STARTING);
    pool.begin(program.id(), 2);
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        130,
        2,
    );
    assert!(slot.error.is_none(), "{:?}", slot.error);
    assert!(pool.held_surfaces() <= u32::from(CompositionLimits::STARTING.max_extra_surfaces));
}

#[test]
fn a_failing_run_is_retried_once_per_epoch() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let mut bad = FakeFile::regular(5, FrameRate::FPS_24, 100, Time::ZERO);
    bad.fail_at = Some(10);
    let m = tl.add_file("bad.mov", Time::ZERO, bad);
    tl.append(0, m, 0, 48);
    let program = tl.program();
    let (providers, _lib) = tl.providers();
    let file = tl.fake("bad.mov");
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 7, prefs());
    let mut sources = Sources::new(Resolve::Preview(PreviewCeiling::ProxyAtViewerSize));
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    // Reading ahead already fails at frame 9, which still shows.
    for n in 0..10 {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        assert!(slot.error.is_none());
    }
    // At frame 10 the session fails, and a fresh one fails too.
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        10,
        1,
    );
    let error = slot.error.clone().expect("the run failed");
    assert!(error.contains("corrupt frame"), "{error}");
    assert_eq!(file.opens(), 2);
    for n in 11..20 {
        produce(
            &mut eval,
            &mut sources,
            &mut pool,
            &tl.names,
            &providers,
            &mut slot,
            n,
            1,
        );
        assert!(matches!(slot.pictures[0], PictureState::Failed(_)));
    }
    assert_eq!(file.opens(), 2, "no retry loop");
    // The next epoch tries again.
    pool.begin(program.id(), 2);
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        0,
        2,
    );
    assert!(slot.error.is_none());
    assert_eq!(file.opens(), 3);
}

#[test]
fn an_edit_that_keeps_playing_keeps_what_is_prepared_and_the_pictures() {
    let mut tl = Tl::new(FrameRate::FPS_24, 2);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::ZERO);
    let c = tl.file("c.mov", Time::ZERO);
    tl.append(0, a, 0, 48);
    let y = tl.append(0, b, 100, 48);
    let z = tl.append(0, c, 40, 48);
    let program = tl.program();
    let (run_b, run_c) = (program.run_of(y).unwrap(), program.run_of(z).unwrap());
    let (providers, _) = tl.providers();
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 7, prefs());
    let mut sources = Sources::new(Resolve::Original);
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    pool.begin(program.id(), 1);
    produce(
        &mut eval,
        &mut sources,
        &mut pool,
        &tl.names,
        &providers,
        &mut slot,
        5,
        1,
    );
    let source = |s: &mut Sources, m| s.resolve(m, &tl.names).unwrap().clone();
    let (sb, sc) = (source(&mut sources, b), source(&mut sources, c));
    let ready = pool.prepare(run_b, &sb, tl.f(100), 48).unwrap();
    assert_eq!(
        pool.accept(open_run(ready, &providers, &|_| false)),
        Accepted::Ready
    );
    let pending = pool.prepare(run_c, &sc, tl.f(40), 96).unwrap();

    // A title goes over the picture while c is still opening.
    tl.generator(1, title("Amina", Time::ZERO, Time::ZERO), 0, 48);
    let edited = Program::compile(tl.seq(), Some(&program));
    sources.refresh();
    pool.rebase(edited.id());
    assert!(pool.is_ready(run_b), "prepared for the same run");
    assert_eq!(
        pool.accept(open_run(pending, &providers, &|_| false)),
        Accepted::Ready,
        "and so is one that was still opening"
    );
    // The queued picture serves the edited frame: the same file at the same time.
    let mut again = edited.slot();
    Evaluator::new(&edited).evaluate_into(5, 1, &mut again);
    sources.resolve_slot(&mut again, &tl.names);
    assert!(!again.is_sealed());
    assert!(again.adopt(&slot));
    assert_eq!(again.layers.len(), 2);
    assert_eq!(shown(&again, &again.layers[1].a), Some((1, 5)));
    // Another frame's picture doesn't.
    let mut next = edited.slot();
    Evaluator::new(&edited).evaluate_into(6, 1, &mut next);
    sources.resolve_slot(&mut next, &tl.names);
    assert!(!next.adopt(&slot));
}

// ----------------------------------------------------------------------------------------
// Titles
// ----------------------------------------------------------------------------------------

#[test]
fn titles_in_view_stay_resident_whatever_else_is_rasterized() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    for i in 0..8 {
        tl.generator(0, title(&format!("Name {i}"), Time::ZERO, Time::ZERO), i, 1);
    }
    let program = tl.program();
    let ids: Vec<TitleId> = (0..8).map(TitleId).collect();
    // A budget no image fits in: only pinned ones (and the newest) stay.
    let prep = TitlePrep::new(Arc::new(TitleCache::new(1)), 1, || {});
    let bind_ready = |holder, ids: &[TitleId]| {
        prep.bind_titles(holder, &program, ids, 192, 108);
        prep.wait_idle();
        prep.bind_titles(holder, &program, ids, 192, 108)
    };
    let screen = bind_ready(TitleHolder::Screen, &ids[..2]);
    assert!(ids[..2].iter().all(|&id| screen.is_ready(id)));
    assert!(!screen.is_ready(ids[2]) && screen.get(ids[2]).is_none());
    // The titles ahead come and go without taking the ones on screen.
    for pair in ids[2..].chunks(2) {
        let ahead = bind_ready(TitleHolder::Ahead, pair);
        assert!(pair.iter().all(|&id| ahead.is_ready(id)));
        let again = prep.bind_titles(TitleHolder::Screen, &program, &ids[..2], 192, 108);
        assert!(ids[..2].iter().all(|&id| again.is_ready(id)));
        assert!(Arc::ptr_eq(
            again.get(ids[0]).unwrap().image,
            screen.get(ids[0]).unwrap().image
        ));
    }
    // Another set of the same holder lets the earlier one go.
    let last = bind_ready(TitleHolder::Screen, &ids[7..]);
    assert!(last.is_ready(ids[7]) && !last.is_ready(ids[0]));
    assert!(!prep.request(&program, ids[0], 192, 108), "evicted");
    prep.wait_idle();
}

#[test]
fn title_batches_finish_beyond_queue_capacity_and_unpin_old_sizes() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    for i in 0..36 {
        tl.generator(0, title(&format!("Name {i}"), Time::ZERO, Time::ZERO), i, 1);
    }
    let program = tl.program();
    assert_eq!(program.titles().len(), 36);
    let cache = Arc::new(TitleCache::default());
    // Nothing unpinned fits. The batch must survive until its first snapshot.
    let prep = TitlePrep::new(Arc::clone(&cache), 0, || {});
    prep.request_all(&program, 192, 108);
    prep.wait_idle();
    let titles = prep.bindings(&program, 192, 108);
    assert!(titles.is_complete());
    assert!(prep.resident_bytes() > 0);
    prep.request_all(&program, 192, 108);
    prep.wait_idle();
    assert_eq!(cache.renders(), 36);
    assert_eq!(
        prep.generation(),
        36,
        "no duplicate work for resident titles"
    );

    let mut slot = program.slot();
    Evaluator::new(&program).evaluate_into(35, 1, &mut slot);
    let Input::Title(id) = slot.layers[0].a.input else {
        panic!()
    };
    let looks = LookTable::new(&program, None);
    let mut groups = Vec::new();
    bind(&slot, &looks, &titles, target(384, 216)).groups_into(&mut groups);
    assert!(
        !groups[0].contributes(),
        "never draw an old crop on a resized target"
    );
    let resized = prep.bindings(&program, 384, 216);
    assert!(!resized.is_complete());
    assert_eq!(
        prep.resident_bytes(),
        0,
        "resize releases unpinned images immediately"
    );
    assert!(
        titles.get(id).is_some(),
        "an old in-flight snapshot stays alive"
    );

    let single = TitlePrep::new(cache, 0, || {});
    single.request(&program, id, 192, 108);
    single.wait_idle();
    assert!(single.bindings(&program, 192, 108).get(id).is_some());
}

#[test]
fn export_takes_the_titles_of_one_frame_at_a_time() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    tl.generator(0, title("One", Time::ZERO, Time::ZERO), 0, 10);
    tl.generator(0, title("Two", Time::ZERO, Time::ZERO), 10, 10);
    let program = tl.program();
    let cache = TitleCache::default();
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    let mut titles = TitleBindings::empty();
    for n in 0..20 {
        eval.evaluate_into(n, 0, &mut slot);
        assert_eq!(titles.cover(&slot), n % 10 != 0, "frame {n}");
        if !titles.cover(&slot) {
            titles = TitleBindings::for_slot(&program, &slot, 192, 108, &cache);
        }
        let Input::Title(id) = slot.layers[0].a.input else {
            panic!()
        };
        assert!(titles.get(id).is_some(), "ready at once");
        assert!(!titles.is_complete(), "only what the frame shows");
    }
    assert_eq!(cache.renders(), 2);
    // Bindings of another program cover nothing, whatever the title's number.
    assert!(!titles.cover(&{
        let other = tl.program();
        let mut slot = other.slot();
        Evaluator::new(&other).evaluate_into(19, 0, &mut slot);
        slot
    }));
}

#[test]
fn a_transition_replaces_only_the_joined_title_fade() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let spec = title("Guide", tl.f(8), tl.f(4));
    let a = tl.generator(0, spec.clone(), 0, 24);
    tl.generator(0, spec, 24, 24);
    tl.transition(a, TransitionKind::CrossDissolve, 6, Alignment::Center);
    let program = tl.program();
    assert_eq!(program.titles().len(), 1);
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    for (n, expected) in [(4, 0.5), (20, 1.0), (27, 1.0), (46, 0.5), (47, 0.25)] {
        eval.evaluate_into(n, 1, &mut slot);
        assert_eq!(slot.layers[0].a.opacity, expected, "frame {n}");
    }
    for n in 22..27 {
        eval.evaluate_into(n, 1, &mut slot);
        let l = slot.layers[0];
        assert_eq!((l.a.opacity, l.b.unwrap().opacity), (1.0, 1.0));
    }
}

#[test]
fn titles_rasterize_once_per_size_off_the_caller_thread() {
    let mut tl = Tl::new(FrameRate::FPS_24, 2);
    let fade = tl.f(6);
    let a = tl.file("a.mov", Time::ZERO);
    tl.append(0, a, 0, 96);
    tl.generator(1, title("Amina", fade, fade), 0, 24);
    tl.generator(1, title("Amina", Time::ZERO, Time::ZERO), 24, 24);
    tl.generator(1, title("Haddad", fade, fade), 48, 24);
    let mut empty = TitleSpec::new(Template::LowerThird, Vec::<String>::new());
    empty.fade_in = Time::ZERO;
    empty.fade_out = Time::ZERO;
    let empty = Generator::title(fc_titles::FORMAT_VERSION, empty.to_value());
    tl.generator(1, empty, 72, 24);
    let program = tl.program();
    // Fades don't change the picture: the first two share one image.
    assert_eq!(program.titles().len(), 3);

    let cache = Arc::new(TitleCache::default());
    let woken = Arc::new(AtomicUsize::new(0));
    let prep = {
        let woken = Arc::clone(&woken);
        TitlePrep::new(Arc::clone(&cache), 64 << 20, move || {
            woken.fetch_add(1, Ordering::SeqCst);
        })
    };
    let (w, h) = (192, 108);
    let mut horizon = Horizon::new(&program, Duration::from_millis(1500));
    let mut eval = Evaluator::new(&program);
    horizon.seed(1, 0);
    let (mut runs, mut needs) = (Vec::new(), Vec::new());
    for playhead in 0..program.frames() {
        horizon.advance(&mut eval, playhead, &mut runs, &mut needs);
    }
    // Fading in from nothing, the first two show from their second frame.
    assert_eq!(
        needs
            .iter()
            .map(|n| (n.title.0, n.frame))
            .collect::<Vec<_>>(),
        [(0, 1), (1, 49), (2, 72)],
        "each title once, as it comes into view"
    );
    for need in &needs {
        prep.request(&program, need.title, w, h);
        prep.request(&program, need.title, w, h);
    }
    prep.wait_idle();
    assert_eq!(cache.renders(), 3, "one raster per appearance and size");
    assert!(prep.generation() >= 3);
    let bindings = prep.bindings(&program, w, h);
    assert!(bindings.is_complete());
    let view = bindings
        .get(needs[0].title)
        .expect("a title with text draws");
    assert!(view.crop.width > 0 && view.crop.width <= w);
    assert_eq!(
        view.pixels.len(),
        view.crop.width as usize * view.crop.height as usize * 4
    );
    assert!(
        bindings.get(needs[2].title).is_none(),
        "an empty title draws nothing"
    );
    // Asked again at the same size: nothing new to do.
    assert!(prep.request(&program, needs[0].title, w, h));
    // A frame plan binds it: the title side's crop, at the title's opacity.
    let mut slot = program.slot();
    eval.evaluate_into(12, 1, &mut slot);
    let looks = LookTable::new(&program, None);
    let plan = bind(&slot, &looks, &bindings, target(w, h));
    let mut groups = Vec::new();
    plan.groups_into(&mut groups);
    assert_eq!(groups.len(), 2);
    assert_eq!(
        groups[1].a.input,
        fc_render::Input::Title { crop: view.crop },
        "titles over the picture"
    );
    assert_eq!(groups[1].a.opacity, 1.0);
}

fn target(width: u32, height: u32) -> Target {
    Target {
        width,
        height,
        finish: Finish::DELIVERY,
        matte: [0.0; 3],
        device: 1,
        surface: 1,
    }
}

// ----------------------------------------------------------------------------------------
// Allocations
// ----------------------------------------------------------------------------------------

#[test]
fn warm_planning_scheduling_binding_and_decoding_allocate_nothing() {
    let mut tl = Tl::new(FrameRate::FPS_60, 2);
    let a = tl.file("a.mov", Time::ZERO);
    let b = tl.file("b.mov", Time::from_seconds(Rational::new(1, 4)));
    let x = tl.append(0, a, 60, 120);
    let y = tl.append(0, b, 600, 120);
    tl.transition(x, TransitionKind::CrossDissolve, 30, Alignment::Center);
    tl.opacity(y, Opacity::default().with_fades(Time::ZERO, tl.f(20)));
    let fade = tl.f(10);
    tl.generator(1, title("Amina", fade, fade), 90, 60);
    let program = tl.program();
    let (providers, _lib) = tl.providers();
    let luts = LutCache::default();
    let prep = TitlePrep::new(Arc::new(TitleCache::default()), 64 << 20, || {});
    prep.request_all(&program, 128, 72);
    prep.wait_idle();
    let titles: TitleBindings = prep.bindings(&program, 128, 72);
    assert!(titles.is_complete());

    let mut pool = CursorPool::new(CompositionLimits::STARTING, 18, prefs());
    let mut sources = Sources::new(Resolve::Preview(PreviewCeiling::ProxyAtViewerSize));
    let mut looks = LookTable::new(&program, None);
    let mut eval = Evaluator::new(&program);
    let mut horizon = Horizon::new(&program, Duration::from_millis(1500));
    let mut slots = [program.slot(), program.slot()];
    let mut groups = Vec::with_capacity(program.video_tracks());
    let mut prewarms = Vec::with_capacity(16);
    let mut needs = Vec::with_capacity(16);
    let tgt = target(128, 72);

    // Counts per stage: evaluate, resolve, decode, looks, bind/groups/compare, horizon.
    let mut pass = |epoch: u64| -> [u64; 6] {
        let mut counts = [0u64; 6];
        pool.begin(program.id(), epoch);
        horizon.seed(epoch, 0);
        for n in 0..program.frames() {
            let (cur, prev) = {
                let (l, r) = slots.split_at_mut(1);
                if n % 2 == 0 {
                    (&mut l[0], &r[0])
                } else {
                    (&mut r[0], &l[0])
                }
            };
            counts[0] += counted(|| eval.evaluate_into(n, epoch, cur)).0;
            counts[1] += counted(|| sources.resolve_slot(cur, &tl.names)).0;
            let (c, decoded) = counted(|| decode_slot(cur, &sources, &mut pool, &providers));
            decoded.expect("nothing opening");
            assert!(cur.error.is_none(), "frame {n}: {:?}", cur.error);
            counts[2] += c;
            counts[3] += counted(|| looks.prepare(cur, &program, &sources, &luts)).0;
            counts[4] += counted(|| {
                let plan = bind(cur, &looks, &titles, tgt);
                plan.groups_into(&mut groups);
                let before = bind(prev, &looks, &titles, tgt);
                std::hint::black_box(plan.same_composition(&before));
            })
            .0;
            counts[5] += counted(|| {
                prewarms.clear();
                needs.clear();
                horizon.advance(&mut eval, n, &mut prewarms, &mut needs);
            })
            .0;
        }
        counts
    };
    let warm = pass(1);
    assert!(
        warm.iter().sum::<u64>() > 0,
        "the first pass grows the buffers"
    );
    // A second pass settles how many frame cells are in use at once.
    pass(2);
    let steady = pass(3);
    assert_eq!(
        steady, [0; 6],
        "allocations per stage: evaluate, resolve, decode, looks, bind, horizon"
    );
    assert_eq!(pool.frames().overflow(), 0);
    assert_eq!(pool.stats().opens, 2);
}

// ----------------------------------------------------------------------------------------
// Pictures kept to show again
// ----------------------------------------------------------------------------------------

/// A surface of a decoder's pool.
#[derive(Debug)]
struct Surface;

// SAFETY: returns only a null handle, which nothing dereferences.
unsafe impl GpuSurface for Surface {
    fn api(&self) -> GpuApi {
        GpuApi::Vulkan
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn native(&self) -> NativeTexture {
        NativeTexture {
            handle: std::ptr::null_mut(),
            slice: 0,
        }
    }
}

/// `file` with its frames on the GPU.
fn on_gpu(mut file: FakeFile) -> FakeFile {
    for f in &mut file.frames {
        f.data = FrameData::Gpu(Arc::new(Surface));
    }
    file
}

/// The surfaces of `file` something holds besides the file.
fn surfaces_held(file: &FakeFile) -> usize {
    let held = |f: &&VideoFrame| match &f.data {
        FrameData::Gpu(s) => Arc::strong_count(s) > 1,
        FrameData::Cpu(_) => false,
    };
    file.frames.iter().filter(held).count()
}

#[test]
fn surfaces_are_kept_only_in_what_their_decoder_has_to_spare() {
    let mut tl = Tl::new(FrameRate::FPS_60, 1);
    let file = on_gpu(FakeFile::regular(1, FrameRate::FPS_60, 600, Time::ZERO));
    let a = tl.add_file("a.mov", Time::ZERO, file);
    tl.append(0, a, 0, 600);
    let file = tl.fake("a.mov");
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    pool.set_history(1);
    let reserved = CompositionLimits::STARTING.held_per_run(8);
    let spare = usize::from(reserved - CompositionLimits::STARTING.held_per_run(0));
    let mut eval = Evaluator::new(&program);
    pool.begin(program.id(), 1);
    let mut decode = |pool: &mut CursorPool, slot: &mut Slot, n: i64| {
        produce(
            &mut eval,
            &mut sources,
            pool,
            &tl.names,
            &providers,
            slot,
            n,
            1,
        );
        assert!(slot.error.is_none(), "frame {n}: {:?}", slot.error);
        assert_eq!(shown(slot, &slot.layers[0].a), Some((1, n)));
        assert_eq!(pool.held_surfaces(), u32::from(reserved), "frame {n}");
        // What the GPU may still be drawing is never counted on.
        let most = reserved - CompositionLimits::STARTING.submissions_in_flight;
        assert!(surfaces_held(&file) <= usize::from(most), "frame {n}");
    };

    // Paused, one frame at a time: the last few passed are kept.
    let mut slot = program.slot();
    decode(&mut pool, &mut slot, 0);
    decode(&mut pool, &mut slot, 60);
    assert_eq!(pool.kept_pictures(), spare);
    let (seeks, returned) = (
        file.seeks(),
        pool.cursor(slot.requests[0].run).unwrap().decoded(),
    );
    for n in (61 - spare as i64..60).rev() {
        decode(&mut pool, &mut slot, n);
    }
    let cursor = pool.cursor(slot.requests[0].run).unwrap();
    assert_eq!(
        (file.seeks(), cursor.decoded()),
        (seeks, returned),
        "nothing decoded"
    );

    // Playing, the queue gets the surfaces it was promised.
    let mut queue = Vec::new();
    for n in 100..108 {
        let mut slot = program.slot();
        decode(&mut pool, &mut slot, n);
        queue.push(slot);
    }

    // A closed decoder leaves only what is on screen.
    drop(slot);
    queue.truncate(1);
    pool.clear();
    assert_eq!((pool.kept_pictures(), pool.held_surfaces()), (0, 1));
    assert_eq!(surfaces_held(&file), 1);
}

/// The picture before one that can't be read shows for its own time, also from the history: it
/// never stands in for the ones after it.
#[test]
fn a_kept_picture_does_not_stand_in_for_one_that_cannot_be_read() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let mut file = FakeFile::regular(1, tl.rate, 48, Time::ZERO);
    file.fail_at = Some(6);
    let a = tl.add_file("a.mov", Time::ZERO, file);
    tl.append(0, a, 0, 40);
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    pool.set_history(1 << 20);
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    for (epoch, n) in (1..).zip([4, 5, 6, 5, 7, 5]) {
        pool.begin(program.id(), epoch);
        eval.evaluate_into(n, epoch, &mut slot);
        sources.resolve_slot(&mut slot, &tl.names);
        decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
        let picture = shown(&slot, &slot.layers[0].a).map(|(_, n)| n);
        // One past the damage is found by seeking there.
        let expected = (n != 6).then_some(n);
        assert_eq!(picture, expected, "frame {n}: {:?}", slot.error);
        assert_eq!(slot.error.is_some(), n == 6, "frame {n}");
    }
}

/// A decoder that hands over to the CPU says so with its pictures, those kept for going back
/// too.
#[test]
fn pictures_say_how_they_were_decoded() {
    let mut tl = Tl::new(FrameRate::FPS_24, 1);
    let mut file = FakeFile::regular(1, tl.rate, 48, Time::ZERO);
    file.turned_down_at = Some(0);
    let a = tl.add_file("a.mov", Time::ZERO, file);
    tl.append(0, a, 0, 40);
    let program = tl.program();
    let (providers, _) = tl.providers();
    let mut sources = Sources::new(Resolve::Original);
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    pool.set_history(1 << 20);
    let mut eval = Evaluator::new(&program);
    let mut slot = program.slot();
    for (epoch, n) in (1..).zip([0, 1, 5, 2]) {
        pool.begin(program.id(), epoch);
        eval.evaluate_into(n, epoch, &mut slot);
        sources.resolve_slot(&mut slot, &tl.names);
        decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
        let picture = slot.picture(PicIx(0)).expect("a picture");
        assert_eq!(
            picture.decoded.path,
            DecodePath::Software { threads: 1 },
            "frame {n}"
        );
        assert_eq!(
            picture.decoded.fallback_reason,
            Some(turned_down()),
            "frame {n}"
        );
        let cursor = pool.cursor(slot.requests[0].run).expect("a decoder");
        assert_eq!(&**cursor.label(), "sw:1", "frame {n}");
    }
}

// ----------------------------------------------------------------------------------------
// Rounded timestamps
// ----------------------------------------------------------------------------------------

/// The names, for files whose timestamps are rounded.
#[derive(Debug)]
struct Rounded<'a>(&'a Names, Option<RoundedTimes>);

impl SourceResolver for Rounded<'_> {
    fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource> {
        let rounded = self.1;
        let source = self.0.preview(media, ceiling)?;
        Some(ResolvedSource { rounded, ..source })
    }
    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        self.preview(media, PreviewCeiling::ProxyAtViewerSize)
    }
    fn unsupported_color(&self, media: MediaId) -> Option<String> {
        self.0.unsupported_color(media)
    }
    fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
        self.0.audio(media, original)
    }
}

/// What a probe says about a stream at `rate`, stamped in `base` from `start`.
fn stamped(rate: FrameRate, base: TimeBase, start: Time) -> StreamDescription {
    StreamDescription {
        index: 0,
        time_base: base,
        start: Some(start),
        duration: None,
        cut_off: None,
        frame_count: None,
        codec: "test".into(),
        profile: None,
        codec_tag: None,
        kind: StreamKind::Video(VideoStreamInfo {
            width: 1,
            height: 1,
            rotation: 0,
            nominal_rate: Some(rate),
            average_rate: Some(rate),
            pixel: PixelLayout {
                format: String::new(),
                bit_depth: 8,
                chroma: ChromaSubsampling::Cs420,
                planar: true,
                alpha: false,
            },
            color: ColorTags::UNKNOWN,
            sample_aspect_ratio: None,
        }),
        tags: Default::default(),
    }
}

/// When a file's picture `n` is stamped.
type Stamps<'a> = &'a dyn Fn(i64) -> Time;

/// Which picture each of the first `frames` frames of a timeline at `timeline` shows, of a file
/// at `rate` whose picture `n` is stamped `stamps(n)` in `base`, played at `speed`.
fn pictures_shown(
    timeline: FrameRate,
    rate: FrameRate,
    base: TimeBase,
    stamps: Stamps<'_>,
    speed: Rational,
    frames: i64,
) -> Vec<i64> {
    let mut tl = Tl::new(timeline, 1);
    let pts: Vec<Time> = (0..frames * 2 + 2).map(stamps).collect();
    let start = pts[0];
    let m = tl.add_file("m", start, FakeFile::variable(1, &pts));
    tl.p.media_mut(m).unwrap().duration = Some(Time::from_secs_int(600));
    let clip = NewClip::new(m, Time::ZERO, tl.f(frames)).with_speed(speed);
    tl.edit(Edit::Append {
        tracks: vec![tl.v[0]],
        clip,
    });
    let program = tl.program();
    let (providers, _) = tl.providers();
    let names = Rounded(&tl.names, RoundedTimes::of(&stamped(rate, base, start)));
    let mut eval = Evaluator::new(&program);
    let mut sources = Sources::new(Resolve::Original);
    let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
    pool.begin(program.id(), 1);
    let mut slot = program.slot();
    (0..frames)
        .map(|n| {
            eval.evaluate_into(n, 1, &mut slot);
            sources.resolve_slot(&mut slot, &names);
            decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
            shown(&slot, &slot.layers[0].a).expect("a picture").1
        })
        .collect()
}

#[test]
fn rounded_timestamps_show_every_picture_in_turn() {
    let film = FrameRate::new(24000, 1001);
    let ms = TimeBase::new(1, 1000);
    let shown = |timeline, rate: FrameRate, base, rounding, from: i64, frames| {
        // The file's first picture is due `from` pictures into its clock.
        let stamp = |n| {
            let ticks = rate.time_of_frame(from + n).to_ticks(base, rounding);
            Time::from_ticks(ticks, base)
        };
        pictures_shown(timeline, rate, base, &stamp, Rational::ONE, frames)
    };
    let in_turn: Vec<i64> = (0..1200).collect();
    for rounding in [Rounding::Nearest, Rounding::Down] {
        for from in [0, 1, 2] {
            let own = shown(film, film, ms, rounding, from, 1200);
            assert_eq!(own, in_turn, "23.976 fps from picture {from}, {rounding:?}");
            let own = shown(
                FrameRate::FPS_24,
                FrameRate::FPS_24,
                ms,
                rounding,
                from,
                1200,
            );
            assert_eq!(own, in_turn, "24 fps from picture {from}, {rounding:?}");

            // One picture in 1001 is held for a frame to fill a timeline at 24 fps, and none is
            // left out.
            let faster = shown(FrameRate::FPS_24, film, ms, rounding, from, 1200);
            let steps: Vec<i64> = faster.windows(2).map(|w| w[1] - w[0]).collect();
            assert!(steps.iter().all(|s| (0..=1).contains(s)), "{faster:?}");
            let held = steps.iter().filter(|s| **s == 0).count();
            assert!((1..=2).contains(&held), "{held} held, from picture {from}");

            // Two or three frames each at 60 fps.
            let faster = shown(FrameRate::FPS_60, film, ms, rounding, from, 1200);
            for n in 1..*faster.last().unwrap() {
                let frames = faster.iter().filter(|p| **p == n).count();
                assert!((2..=3).contains(&frames), "picture {n}: {frames} frames");
            }
        }
        // A Matroska recording remade as MP4 keeps its milliseconds, in 1/16000 s.
        let stamp = |n| {
            let ticks = FrameRate::FPS_60.time_of_frame(n).to_ticks(ms, rounding);
            Time::from_ticks(ticks, ms)
        };
        let remade = pictures_shown(
            FrameRate::FPS_60,
            FrameRate::FPS_60,
            TimeBase::new(1, 16_000),
            &stamp,
            Rational::ONE,
            1200,
        );
        assert_eq!(remade, in_turn, "60 fps remade, {rounding:?}");
        let fast = FrameRate::new(60000, 1001);
        let own = shown(fast, fast, TimeBase::new(1, 90_000), rounding, 0, 1200);
        assert_eq!(own, in_turn, "59.94 fps in 90 kHz, {rounding:?}");
    }
}

#[test]
fn exact_and_variable_timestamps_show_what_their_stamps_say() {
    let film = FrameRate::new(24000, 1001);
    let ms = TimeBase::new(1, 1000);
    let last_by =
        |stamp: Stamps<'_>, t: Time| (0..).take_while(|&n| stamp(n) <= t).last().unwrap_or(0);
    let exact = |n| film.time_of_frame(n);
    let uneven = |n: i64| Time::from_ticks(n * 41 + n * n % 23, ms);
    let half = Rational::new(1, 2);
    let cases: [(&str, Stamps<'_>, _, Rational); 3] = [
        ("exact", &exact, TimeBase::new(1, 24000), Rational::ONE),
        ("exact, slowed down", &exact, TimeBase::new(1, 24000), half),
        ("variable", &uneven, ms, Rational::ONE),
    ];
    for (what, stamp, base, speed) in cases {
        for timeline in [film, FrameRate::FPS_24, FrameRate::FPS_30] {
            // A variable-rate file has an average rate of its own.
            let rate = if what == "variable" {
                FrameRate::FPS_25
            } else {
                film
            };
            let shown = pictures_shown(timeline, rate, base, stamp, speed, 200);
            let expected: Vec<i64> = (0..200)
                .map(|n| last_by(stamp, timeline.time_of_frame(n).scale(speed)))
                .collect();
            assert_eq!(shown, expected, "{what} at {timeline:?}");
        }
    }
}

/// In slow motion every picture is held for as many frames, and sped up as many are left out each
/// time, as if the file's timestamps were exact.
#[test]
fn rounded_timestamps_keep_an_even_step_at_every_speed() {
    let film = FrameRate::new(24000, 1001);
    let ms = TimeBase::new(1, 1000);
    for rounding in [Rounding::Nearest, Rounding::Down] {
        let stamp = |n| Time::from_ticks(film.time_of_frame(n).to_ticks(ms, rounding), ms);
        let shown = |speed| pictures_shown(film, film, ms, &stamp, speed, 600);
        let every = |n: i64, d| (0..600).map(|f| f * n / d).collect::<Vec<i64>>();
        assert_eq!(shown(Rational::new(1, 2)), every(1, 2), "{rounding:?}");
        assert_eq!(shown(Rational::new(1, 4)), every(1, 4), "{rounding:?}");
        assert_eq!(shown(Rational::from_int(2)), every(2, 1), "{rounding:?}");
        assert_eq!(shown(Rational::new(5, 4)), every(5, 4), "{rounding:?}");
    }
}

/// A clip can start at a picture's own timestamp (marked while looking at the file), and its
/// decoder is positioned on that picture ahead of the cut.
#[test]
fn a_clip_from_a_rounded_picture_starts_with_it() {
    let film = FrameRate::new(24000, 1001);
    let ms = TimeBase::new(1, 1000);
    let stamp = |n| Time::from_ticks(film.time_of_frame(n).to_ticks(ms, Rounding::Nearest), ms);
    let pts: Vec<Time> = (0..400).map(stamp).collect();
    for first in 0..48 {
        let mut tl = Tl::new(film, 1);
        let m = tl.add_file("m", Time::ZERO, FakeFile::variable(1, &pts));
        tl.append(0, m, 200, 24);
        let clip = NewClip::new(m, stamp(first), tl.f(48));
        tl.edit(Edit::Append {
            tracks: vec![tl.v[0]],
            clip,
        });
        let program = tl.program();
        let (providers, lib) = tl.providers();
        let names = Rounded(&tl.names, RoundedTimes::of(&stamped(film, ms, Time::ZERO)));
        let (mut runs, mut titles) = (Vec::new(), Vec::new());
        let mut eval = Evaluator::new(&program);
        let mut horizon = Horizon::new(&program, Duration::from_secs(3));
        horizon.seed(1, 0);
        horizon.advance(&mut eval, 0, &mut runs, &mut titles);
        let ahead = runs.iter().find(|r| r.frame == 24).unwrap();
        let mut sources = Sources::new(Resolve::Original);
        let source = sources.resolve(m, &names).unwrap().clone();
        let mut pool = CursorPool::new(CompositionLimits::STARTING, 8, prefs());
        pool.begin(program.id(), 1);
        let at = ahead.media_time(&source);
        let job = pool.prepare(ahead.run, &source, at, ahead.frame).unwrap();
        assert_eq!(
            pool.accept(open_run(job, &providers, &|_| false)),
            Accepted::Ready
        );
        let mut slot = program.slot();
        for n in 24..72 {
            eval.evaluate_into(n, 1, &mut slot);
            sources.resolve_slot(&mut slot, &names);
            if n == 24 {
                assert_eq!(slot.requests[0].wanted_pts, at);
            }
            decode_slot(&mut slot, &sources, &mut pool, &providers).unwrap();
            let picture = shown(&slot, &slot.layers[0].a).unwrap().1;
            assert_eq!(picture, first + n - 24, "from picture {first}");
        }
        assert_eq!(lib.files[Path::new("m")].seeks(), 1, "by the opener");
    }
}
