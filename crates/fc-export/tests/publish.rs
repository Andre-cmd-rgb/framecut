//! How an export reserves, publishes and cleans up its files. Runs anywhere FFmpeg is
//! available: the timelines are gaps (black pictures, silence), so nothing is decoded or
//! rendered, and the ProRes master needs no GPU.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_color::ProfileRegistry;
use fc_core::{FrameRate, Time};
use fc_export::{
    CancelToken, ExportContext, ExportError, ExportJob, ExportThreads, FrameRenderer,
    PARTIAL_MARKER, Preset, is_partial_of,
};
use fc_ffmpeg::{DamagedAudio, FfmpegProvider};
use fc_media::{
    AudioFormat, AudioSession, DecodePreferences, EncodePreferences, EncoderProbe, GpuDevice,
    MediaError, MediaProvider, MediaWriter, ProviderRegistry, SourceDescription, StreamTimes,
    VideoEncoding, VideoFrame, VideoSession, WriterSpec,
};
use fc_playback::grade::GradeParams;
use fc_playback::{ProbeResolver, SourceResolver};
use fc_power::PreviewCeiling;
use fc_render::RenderLook;
use fc_timeline::{Edit, NewClip, Project, Sequence, TrackKind};

const PRESET: Preset = Preset::MasterProRes422Hq;
const RATE: FrameRate = FrameRate::FPS_24;

fn frames(n: i64) -> Time {
    RATE.time_of_frame(n)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("framecut-publish-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Temporary files of exports to `out` left next to it.
fn partials(out: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(out.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_partial_of(p, out))
        .collect()
}

/// Renders nothing: every frame in these tests is a gap.
#[derive(Debug)]
struct NoRenderer;

impl FrameRenderer for NoRenderer {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin(&mut self, _: &VideoFrame, _: &RenderLook, _: u32, _: u32) -> Result<(), String> {
        panic!("nothing should render");
    }
    fn finish(&mut self, _: &mut Vec<u16>) -> Result<(), String> {
        panic!("nothing should render");
    }
    fn describe(&self) -> String {
        "none".into()
    }
}

fn registry(provider: Arc<dyn MediaProvider>) -> ProviderRegistry {
    let mut p = ProviderRegistry::new();
    p.register(provider);
    p
}

fn context(providers: ProviderRegistry, resolver: Arc<dyn SourceResolver>) -> ExportContext {
    ExportContext {
        providers,
        resolver,
        profile: fc_power::decide(
            &fc_power::PowerObservation::DESKTOP,
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        ),
        excluded_encoders: Vec::new(),
        threads: None,
    }
}

/// A sequence with a video and an audio track; `layout` may add clips.
fn sequence(layout: impl FnOnce(&mut Project, usize, Vec<fc_core::TrackId>)) -> Arc<Sequence> {
    let mut project = Project::new();
    let seq = project.add_sequence("publish", RATE);
    let mut tracks = Vec::new();
    for kind in [TrackKind::Video, TrackKind::Audio] {
        let t = project
            .apply(seq, Edit::AddTrack { kind, index: None })
            .unwrap()
            .track
            .unwrap();
        tracks.push(t);
    }
    layout(&mut project, seq, tracks);
    Arc::new(project.sequence(seq).unwrap().clone())
}

/// Three black frames from an empty sequence.
fn gap_job(seq: Arc<Sequence>, out: &Path) -> ExportJob {
    ExportJob::new(seq, Time::ZERO..frames(3), PRESET, out)
}

fn ffmpeg_context() -> ExportContext {
    let providers = registry(Arc::new(
        FfmpegProvider::new().with_damaged_audio(DamagedAudio::Fail),
    ));
    let resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    context(providers, Arc::new(resolver))
}

fn run(job: &ExportJob, ctx: &ExportContext, cancel: &CancelToken) -> Result<u64, ExportError> {
    fc_export::export(job, ctx, &mut NoRenderer, None, cancel).map(|r| r.frames)
}

#[test]
fn a_file_at_the_old_temporary_name_survives() {
    let dir = scratch("sentinel");
    let out = dir.join("film.mov");
    // The name exports used before (and anything else that looks like it) is someone's file.
    let old = dir.join("film.framecut-partial.mov");
    std::fs::write(&old, b"someone else's").unwrap();
    let ctx = ffmpeg_context();
    let seq = sequence(|_, _, _| {});
    assert_eq!(
        run(&gap_job(seq.clone(), &out), &ctx, &CancelToken::new()).unwrap(),
        3
    );
    assert_eq!(std::fs::read(&old).unwrap(), b"someone else's");
    assert!(out.exists());
    assert!(partials(&out).is_empty(), "{:?}", partials(&out));

    // A cancelled export doesn't touch it either.
    let cancel = CancelToken::new();
    cancel.cancel();
    let mut job = gap_job(seq, &out);
    job.overwrite = true;
    assert!(matches!(
        run(&job, &ctx, &cancel),
        Err(ExportError::Cancelled)
    ));
    assert_eq!(std::fs::read(&old).unwrap(), b"someone else's");
    assert!(partials(&out).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn concurrent_exports_to_one_folder() {
    let dir = scratch("concurrent");
    let ctx = ffmpeg_context();
    let seq = sequence(|_, _, _| {});
    let both = |a: PathBuf, b: PathBuf| {
        std::thread::scope(|s| {
            let ja = s.spawn(|| run(&gap_job(seq.clone(), &a), &ctx, &CancelToken::new()));
            let jb = s.spawn(|| run(&gap_job(seq.clone(), &b), &ctx, &CancelToken::new()));
            (ja.join().unwrap(), jb.join().unwrap())
        })
    };

    // Different names: both finish, each with its own file.
    let (a, b) = (dir.join("a.mov"), dir.join("b.mov"));
    let (ra, rb) = both(a.clone(), b.clone());
    assert_eq!((ra.unwrap(), rb.unwrap()), (3, 3));
    assert!(a.exists() && b.exists());
    assert!(partials(&a).is_empty() && partials(&b).is_empty());

    // The same name without overwriting: exactly one wins, the other reports the file.
    let same = dir.join("same.mov");
    let (r1, r2) = both(same.clone(), same.clone());
    let wins = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
    assert_eq!(wins, 1, "{r1:?} {r2:?}");
    for r in [&r1, &r2] {
        assert!(
            matches!(r, Ok(3) | Err(ExportError::OutputExists(_))),
            "{r:?}"
        );
    }
    let desc = FfmpegProvider::new().probe(&same).unwrap();
    assert!(desc.video().is_some(), "the winner's file is complete");
    assert!(partials(&same).is_empty(), "{:?}", partials(&same));
    let _ = std::fs::remove_dir_all(dir);
}

/// The FFmpeg provider, except that probing an export's temporary file (which only
/// validation does) cancels the export first.
#[derive(Debug)]
struct CancelOnValidation {
    inner: FfmpegProvider,
    cancel: CancelToken,
}

impl MediaProvider for CancelOnValidation {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn version(&self) -> String {
        self.inner.version()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        if path.to_string_lossy().contains(PARTIAL_MARKER) {
            self.cancel.cancel();
        }
        self.inner.probe(path)
    }
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.inner.open_video(path, stream, prefs)
    }
    fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.inner.open_audio(path, stream, format)
    }
    fn stream_times(&self, path: &Path, stream: u32) -> Result<StreamTimes, MediaError> {
        self.inner.stream_times(path, stream)
    }
    fn probe_encoder(&self, video: &VideoEncoding, prefs: &EncodePreferences) -> EncoderProbe {
        self.inner.probe_encoder(video, prefs)
    }
    fn create_writer(
        &self,
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
    ) -> Result<Box<dyn MediaWriter>, MediaError> {
        self.inner.create_writer(path, spec, prefs)
    }
}

#[test]
fn cancelling_during_validation_keeps_the_existing_file() {
    let dir = scratch("cancel-validate");
    let out = dir.join("delivery.mov");
    std::fs::write(&out, b"the previous delivery").unwrap();
    let cancel = CancelToken::new();
    let providers = registry(Arc::new(CancelOnValidation {
        inner: FfmpegProvider::new(),
        cancel: cancel.clone(),
    }));
    let resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    let ctx = context(providers, Arc::new(resolver));
    let mut job = gap_job(sequence(|_, _, _| {}), &out);
    job.overwrite = true;
    let r = run(&job, &ctx, &cancel);
    assert!(matches!(r, Err(ExportError::Cancelled)), "{r:?}");
    assert!(cancel.is_cancelled(), "validation ran");
    assert_eq!(std::fs::read(&out).unwrap(), b"the previous delivery");
    assert!(partials(&out).is_empty(), "{:?}", partials(&out));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn never_replaces_a_file_of_a_clip_outside_the_range() {
    let dir = scratch("protect");
    let ctx = ffmpeg_context();
    // A real file to stand in for an original, and its camera proxy next to it.
    let source = dir.join("source.mov");
    let made = run(
        &gap_job(sequence(|_, _, _| {}), &source),
        &ctx,
        &CancelToken::new(),
    );
    assert_eq!(made.unwrap(), 3);
    std::fs::create_dir_all(dir.join("Proxy")).unwrap();
    let proxy = dir.join("Proxy").join("source.mov");
    std::fs::copy(&source, &proxy).unwrap();
    let before = std::fs::read(&source).unwrap();

    // And a LUT its grade uses.
    let lut = dir.join("look.cube");
    std::fs::write(&lut, b"LUT_3D_SIZE 2\n").unwrap();

    // Its clip sits two seconds in; the export covers only the first three frames.
    let mut project_media = None;
    let seq = sequence(|p, seq, tracks| {
        let media = p.add_media(&source);
        project_media = Some(media);
        let placed = p
            .apply(
                seq,
                Edit::Overwrite {
                    tracks: vec![tracks[0]],
                    at: frames(48),
                    clip: NewClip::new(media, Time::ZERO, frames(3)),
                },
            )
            .unwrap();
        let grade = GradeParams {
            lut: Some(lut.clone()),
            ..Default::default()
        };
        p.apply(
            seq,
            Edit::SetOperations {
                clip: placed.clips[0],
                operations: vec![grade.to_operation(1)],
            },
        )
        .unwrap();
    });
    let media = project_media.unwrap();
    let mut resolver = ProbeResolver::new(ctx.providers.clone(), ProfileRegistry::with_builtins());
    resolver.insert(media, &source);
    let paired = resolver
        .preview(media, PreviewCeiling::ProxyAtViewerSize)
        .is_some_and(|s| s.is_proxy);
    let ctx = ExportContext {
        resolver: Arc::new(resolver),
        ..ctx
    };
    let mut targets = vec![
        source.clone(),
        dir.join(".").join("source.mov"),
        lut.clone(),
    ];
    if paired {
        targets.push(proxy.clone());
    } else {
        eprintln!("the proxy wasn't paired; checking the original only");
    }
    for out in targets {
        let mut job = gap_job(seq.clone(), &out);
        job.overwrite = true;
        let r = run(&job, &ctx, &CancelToken::new());
        assert!(
            matches!(r, Err(ExportError::WouldOverwriteSource(_))),
            "{}: {r:?}",
            out.display()
        );
    }
    assert_eq!(std::fs::read(&source).unwrap(), before);
    assert_eq!(std::fs::read(&proxy).unwrap(), before);
    assert_eq!(std::fs::read(&lut).unwrap(), b"LUT_3D_SIZE 2\n");
    assert!(partials(&source).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// The FFmpeg provider, except that opening a video decoder panics.
#[derive(Debug)]
struct PanicOnDecode(FfmpegProvider);

impl MediaProvider for PanicOnDecode {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn version(&self) -> String {
        self.0.version()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        self.0.probe(path)
    }
    fn open_video(
        &self,
        _: &Path,
        _: u32,
        _: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        panic!("a decoder bug");
    }
    fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.0.open_audio(path, stream, format)
    }
    fn stream_times(&self, path: &Path, stream: u32) -> Result<StreamTimes, MediaError> {
        self.0.stream_times(path, stream)
    }
    fn probe_encoder(&self, video: &VideoEncoding, prefs: &EncodePreferences) -> EncoderProbe {
        self.0.probe_encoder(video, prefs)
    }
    fn create_writer(
        &self,
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
    ) -> Result<Box<dyn MediaWriter>, MediaError> {
        self.0.create_writer(path, spec, prefs)
    }
}

#[test]
fn a_panic_while_encoding_leaves_no_file() {
    let dir = scratch("panic");
    // A real file for the clip.
    let source = dir.join("source.mov");
    let made = run(
        &gap_job(sequence(|_, _, _| {}), &source),
        &ffmpeg_context(),
        &CancelToken::new(),
    );
    assert_eq!(made.unwrap(), 3);

    // Two black frames go to the encoder, then decoding the clip's first frame panics while
    // the encode thread still has the file open.
    let mut project_media = None;
    let seq = sequence(|p, seq, tracks| {
        let media = p.add_media(&source);
        project_media = Some(media);
        p.apply(
            seq,
            Edit::Overwrite {
                tracks: vec![tracks[0]],
                at: frames(2),
                clip: NewClip::new(media, Time::ZERO, frames(1)),
            },
        )
        .unwrap();
    });
    let providers = registry(Arc::new(PanicOnDecode(FfmpegProvider::new())));
    let mut resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    resolver.insert(project_media.unwrap(), &source);
    let ctx = ExportContext {
        // Set by hand, so nothing opens a decoder before the export starts writing.
        threads: Some(ExportThreads {
            decode: 1,
            encode: 1,
        }),
        ..context(providers, Arc::new(resolver))
    };
    let out = dir.join("film.mov");
    let job = gap_job(seq, &out);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(&job, &ctx, &CancelToken::new())
    }));
    assert!(r.is_err(), "the decoder panicked: {r:?}");
    // The encode thread stopped and closed the file before it was deleted.
    assert!(!out.exists());
    assert!(partials(&out).is_empty(), "{:?}", partials(&out));
    let _ = std::fs::remove_dir_all(dir);
}
