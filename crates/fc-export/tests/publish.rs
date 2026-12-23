//! How an export reserves, publishes and cleans up its files. Runs anywhere FFmpeg is
//! available: the timelines are gaps (black pictures, silence), so nothing is decoded or
//! rendered, and the ProRes master needs no GPU.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_color::ProfileRegistry;
use fc_core::{FrameRate, Time};
use fc_export::{
    CancelToken, ExportContext, ExportError, ExportFiles, ExportJob, FrameRenderer, MayReplace,
    PARTIAL_MARKER, Preset, ProblemKind, is_partial_of,
};
use fc_ffmpeg::{DamagedAudio, FfmpegProvider};
use fc_media::{
    AudioFormat, AudioSession, DecodePreferences, EncodePreferences, EncoderProbe, GpuDevice,
    MediaError, MediaProvider, MediaWriter, ProviderRegistry, SourceDescription, StreamTimes,
    VideoEncoding, VideoFrame, VideoSession, VideoSessionInfo, WriterSpec,
};
use fc_playback::grade::GradeParams;
use fc_playback::plan::FramePlan;
use fc_playback::{ProbeResolver, SourceResolver};
use fc_power::PreviewCeiling;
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
    fn begin_plan(&mut self, _: &FramePlan<'_>) -> Result<(), String> {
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

/// The standard library's file operations, with the temporary file held on Windows the way
/// the platform adapter holds it (no delete sharing). Renaming without replacing links.
const FILES: ExportFiles = ExportFiles {
    #[cfg(windows)]
    create_held: |path| {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .open(path)
    },
    ..ExportFiles::PORTABLE
};

fn context(providers: ProviderRegistry, resolver: Arc<dyn SourceResolver>) -> ExportContext {
    ExportContext {
        providers,
        resolver,
        files: FILES,
        profile: fc_power::decide(
            &fc_power::PowerObservation::DESKTOP,
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        ),
        excluded_encoders: Vec::new(),
        share: Default::default(),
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

/// The same as a small picture, for tests that export often.
fn small_job(out: &Path) -> ExportJob {
    let mut job = gap_job(sequence(|_, _, _| {}), out);
    let mut spec = job.writer_spec();
    (spec.video.width, spec.video.height) = (320, 180);
    job.format = Some(spec);
    job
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
/// validation does) calls `act` first: what happens to the folder during an export.
struct OnValidation<F> {
    inner: FfmpegProvider,
    act: F,
}

impl<F> std::fmt::Debug for OnValidation<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnValidation")
    }
}

/// A context whose exports call `act` when they validate their file.
fn context_with(act: impl Fn() + Send + Sync + 'static) -> ExportContext {
    let providers = registry(Arc::new(OnValidation {
        inner: FfmpegProvider::new().with_damaged_audio(DamagedAudio::Fail),
        act,
    }));
    let resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    context(providers, Arc::new(resolver))
}

impl<F: Fn() + Send + Sync + 'static> MediaProvider for OnValidation<F> {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn version(&self) -> String {
        self.inner.version()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        if path.to_string_lossy().contains(PARTIAL_MARKER) {
            (self.act)();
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
        // Or finishing would move the whole file to make room for its index.
        assert_eq!(prefs.pictures, Some(3), "it knows how long the film is");
        self.inner.create_writer(path, spec, prefs)
    }
}

#[test]
fn cancelling_during_validation_keeps_the_existing_file() {
    let dir = scratch("cancel-validate");
    let out = dir.join("delivery.mov");
    std::fs::write(&out, b"the previous delivery").unwrap();
    let cancel = CancelToken::new();
    let ctx = context_with({
        let cancel = cancel.clone();
        move || cancel.cancel()
    });
    let mut job = gap_job(sequence(|_, _, _| {}), &out);
    job.overwrite = true;
    let r = run(&job, &ctx, &cancel);
    assert!(matches!(r, Err(ExportError::Cancelled)), "{r:?}");
    assert!(cancel.is_cancelled(), "validation ran");
    assert_eq!(std::fs::read(&out).unwrap(), b"the previous delivery");
    assert!(partials(&out).is_empty(), "{:?}", partials(&out));
    let _ = std::fs::remove_dir_all(dir);
}

/// Another program takes the name while the film renders. The work isn't lost, and neither is
/// the other file.
#[test]
fn a_name_taken_during_the_export_moves_it_to_the_next_one() {
    let dir = scratch("taken");
    let out = dir.join("film.mov");
    let next = dir.join("film (2).mov");
    std::fs::write(&next, b"an older one").unwrap();
    let ctx = context_with({
        let out = out.clone();
        move || std::fs::write(&out, b"someone else's").unwrap()
    });
    let mut job = small_job(&out);
    let export =
        |job: &ExportJob| fc_export::export(job, &ctx, &mut NoRenderer, None, &CancelToken::new());
    // Unless the job says so, nothing is written elsewhere.
    let r = export(&job);
    assert!(matches!(r, Err(ExportError::OutputExists(_))), "{r:?}");
    std::fs::remove_file(&out).unwrap();

    job.or_next_name = true;
    let report = export(&job).unwrap();
    assert_eq!(report.output, dir.join("film (3).mov"));
    let said = report.warnings.last().expect("it says so");
    assert!(
        said.contains("film.mov") && said.contains("film (3).mov"),
        "{said}"
    );
    let desc = FfmpegProvider::new().probe(&report.output).unwrap();
    assert!(desc.video().is_some());
    // Taken before it starts: the same.
    assert_eq!(export(&job).unwrap().output, dir.join("film (4).mov"));
    assert_eq!(std::fs::read(&out).unwrap(), b"someone else's");
    assert_eq!(std::fs::read(&next).unwrap(), b"an older one");
    assert!(partials(&out).is_empty(), "{:?}", partials(&out));
    let _ = std::fs::remove_dir_all(dir);
}

/// The file an export was told to replace is asked about again when the film is finished.
#[test]
fn only_a_file_that_may_still_be_replaced_is() {
    let dir = scratch("may-replace");
    let out = dir.join("film.mov");
    std::fs::write(&out, b"the previous one").unwrap();
    let ctx = ffmpeg_context();
    let mut job = small_job(&out);
    job.overwrite = true;
    job.or_next_name = true;
    let export = |job: &ExportJob| {
        fc_export::export(job, &ctx, &mut NoRenderer, None, &CancelToken::new()).unwrap()
    };
    let asked = out.clone();
    job.may_replace = Some(MayReplace::new(move |path| {
        assert_eq!(path, asked);
        false
    }));
    assert_eq!(export(&job).output, dir.join("film (2).mov"));
    assert_eq!(std::fs::read(&out).unwrap(), b"the previous one");
    job.may_replace = Some(MayReplace::new(|_| true));
    let report = export(&job);
    assert_eq!(report.output, out);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_ne!(std::fs::read(&out).unwrap(), b"the previous one");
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

/// Panics once an export asks for a clip's first picture.
#[derive(Debug)]
struct PanicOnSeek(Box<dyn VideoSession>);

impl VideoSession for PanicOnSeek {
    fn info(&self) -> &VideoSessionInfo {
        self.0.info()
    }
    fn seek(&mut self, _: Time) -> Result<(), MediaError> {
        panic!("a decoder bug");
    }
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        self.0.next_frame()
    }
}

/// The FFmpeg provider, except that its video decoders panic.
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
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        let session = self.0.open_video(path, stream, prefs)?;
        Ok(Box::new(PanicOnSeek(session)))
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
    let ctx = context(providers, Arc::new(resolver));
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

/// A 48 kHz stereo WAV of a constant level.
fn write_wav(path: &Path, frames: u32, level: i16) {
    let data = frames * 4;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(48_000u32.to_le_bytes());
    wav.extend((48_000u32 * 4).to_le_bytes());
    wav.extend(4u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    for _ in 0..frames * 2 {
        wav.extend(level.to_le_bytes());
    }
    std::fs::write(path, wav).unwrap();
}

/// Music has no picture: it exports on its own under black, and is a source file like any
/// other, never the export's target.
#[test]
fn music_without_a_picture_exports_and_is_protected() {
    let dir = scratch("music");
    let ctx = ffmpeg_context();
    let music = dir.join("music.wav");
    write_wav(&music, 48_000, 8_000);
    let before = std::fs::read(&music).unwrap();
    let mut id = None;
    let seq = sequence(|p, seq, tracks| {
        let media = p.add_media(&music);
        id = Some(media);
        p.apply(
            seq,
            Edit::Append {
                tracks: vec![tracks[1]],
                clip: NewClip::new(media, Time::ZERO, frames(3)),
            },
        )
        .unwrap();
    });
    let mut resolver = ProbeResolver::new(ctx.providers.clone(), ProfileRegistry::with_builtins());
    resolver.insert(id.unwrap(), &music);
    let ctx = ExportContext {
        resolver: Arc::new(resolver),
        ..ctx
    };
    let out = dir.join("film.mov");
    assert_eq!(
        run(&gap_job(seq.clone(), &out), &ctx, &CancelToken::new()).unwrap(),
        3
    );
    let probe = ctx.providers.probe(&out).unwrap();
    let (stream, _) = probe.audio().unwrap();
    let mut sound = ctx
        .providers
        .open_audio(&out, stream.index, fc_media::AudioFormat::STEREO_48K)
        .unwrap();
    let mut peak = 0f32;
    while let Some(block) = sound.next_block().unwrap() {
        peak = block.samples.iter().fold(peak, |p, s| p.max(s.abs()));
    }
    assert!((peak - 8_000.0 / 32_768.0).abs() < 0.05, "peak {peak}");

    let mut over = gap_job(seq, &music);
    over.overwrite = true;
    let r = run(&over, &ctx, &CancelToken::new());
    assert!(
        matches!(r, Err(ExportError::WouldOverwriteSource(_))),
        "{r:?}"
    );
    assert_eq!(std::fs::read(&music).unwrap(), before);

    std::fs::remove_file(&music).unwrap();
    let r = run(
        &gap_job(
            // The same timeline with its music gone.
            sequence(|p, seq, tracks| {
                let media = p.add_media(&music);
                p.apply(
                    seq,
                    Edit::Append {
                        tracks: vec![tracks[1]],
                        clip: NewClip::new(media, Time::ZERO, frames(3)),
                    },
                )
                .unwrap();
            }),
            &dir.join("silent.mov"),
        ),
        &ctx,
        &CancelToken::new(),
    );
    let Err(ExportError::Problems(problems)) = r else {
        panic!("{r:?}");
    };
    assert_eq!(problems[0].kind, ProblemKind::Offline);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn every_file_of_the_project_is_protected() {
    let dir = scratch("inventory");
    // Media of the project no sequence uses, and its proxy: not in this export at all.
    let unused = dir.join("unused.mov");
    std::fs::write(&unused, b"an original").unwrap();
    let project_file = dir.join("film.framecut");
    std::fs::write(&project_file, b"{}").unwrap();
    // Offline media keeps its name protected too, in any case.
    let offline = dir.join("Offline.mov");
    let ctx = ffmpeg_context();
    for out in [
        unused.clone(),
        project_file.clone(),
        dir.join("OFFLINE.MOV"),
    ] {
        let mut job = gap_job(sequence(|_, _, _| {}), &out);
        job.overwrite = true;
        job.protected = vec![unused.clone(), project_file.clone(), offline.clone()];
        let r = run(&job, &ctx, &CancelToken::new());
        assert!(
            matches!(r, Err(ExportError::WouldOverwriteSource(_))),
            "{}: {r:?}",
            out.display()
        );
    }
    assert_eq!(std::fs::read(&unused).unwrap(), b"an original");
    assert_eq!(std::fs::read(&project_file).unwrap(), b"{}");
    assert!(!dir.join("OFFLINE.MOV").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(windows)]
/// What a writer saw when it tried to move or delete its own file, as another program might.
type Attempts = Arc<std::sync::Mutex<Vec<(&'static str, bool)>>>;

#[cfg(windows)]
/// The FFmpeg writer, which once it has closed its file tries to move it away and to replace
/// it (by name, as anyone could).
#[derive(Debug)]
struct Meddling {
    inner: Box<dyn MediaWriter>,
    path: PathBuf,
    attempts: Attempts,
}

#[cfg(windows)]
impl MediaWriter for Meddling {
    fn info(&self) -> &fc_media::WriterInfo {
        self.inner.info()
    }
    fn write_video(
        &mut self,
        pts: Time,
        picture: fc_media::Rgba16Picture<'_>,
    ) -> Result<(), MediaError> {
        self.inner.write_video(pts, picture)
    }
    fn write_audio(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        self.inner.write_audio(samples)
    }
    fn set_threads(&mut self, threads: u16) {
        self.inner.set_threads(threads);
    }
    fn finish(self: Box<Self>) -> Result<fc_media::WriteSummary, MediaError> {
        let summary = self.inner.finish();
        // The codec library has closed the file; validation and publishing are next.
        meddle(&self.path, "after writing", &self.attempts);
        summary
    }
}

#[cfg(windows)]
/// Tries, as another program could, to move `path` away and to put another file in its
/// place (undoing a move that worked, so the export goes on), and records whether each did.
fn meddle(path: &Path, when: &'static str, attempts: &Attempts) {
    let moved = path.with_extension("moved");
    let renamed = std::fs::rename(path, &moved).is_ok();
    if renamed {
        std::fs::rename(&moved, path).unwrap();
    }
    let other = path.with_extension("other");
    std::fs::write(&other, b"not the export").unwrap();
    let replaced = std::fs::rename(&other, path).is_ok();
    let _ = std::fs::remove_file(&other);
    let mut a = attempts.lock().unwrap();
    a.push((when, renamed));
    a.push((when, replaced));
}

#[cfg(windows)]
#[derive(Debug)]
struct MeddlingProvider {
    inner: FfmpegProvider,
    attempts: Attempts,
}

#[cfg(windows)]
impl MediaProvider for MeddlingProvider {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn version(&self) -> String {
        self.inner.version()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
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
        // The export has created the file; the codec library is about to open it by name.
        meddle(path, "before writing", &self.attempts);
        Ok(Box::new(Meddling {
            inner: self.inner.create_writer(path, spec, prefs)?,
            path: path.to_path_buf(),
            attempts: self.attempts.clone(),
        }))
    }
}

#[test]
#[cfg(windows)]
fn the_temporary_file_is_held_while_it_is_written() {
    let dir = scratch("held");
    let out = dir.join("film.mov");
    let attempts = Attempts::default();
    let providers = registry(Arc::new(MeddlingProvider {
        inner: FfmpegProvider::new(),
        attempts: attempts.clone(),
    }));
    let resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    let ctx = context(providers, Arc::new(resolver));
    assert_eq!(
        run(
            &gap_job(sequence(|_, _, _| {}), &out),
            &ctx,
            &CancelToken::new()
        )
        .unwrap(),
        3
    );
    let attempts = attempts.lock().unwrap().clone();
    assert_eq!(attempts.len(), 4, "{attempts:?}");
    // Nobody could move the file away or put another in its place, before the codec library
    // opened it by name or after it closed it.
    assert!(attempts.iter().all(|(_, worked)| !worked), "{attempts:?}");
    let desc = FfmpegProvider::new().probe(&out).unwrap();
    assert!(desc.video().is_some());
    assert!(partials(&out).is_empty(), "{:?}", partials(&out));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_clip_past_the_end_of_its_source_stops_and_says_where() {
    let dir = scratch("coverage");
    // A three-frame source.
    let source = dir.join("short.mov");
    let made = run(
        &gap_job(sequence(|_, _, _| {}), &source),
        &ffmpeg_context(),
        &CancelToken::new(),
    );
    assert_eq!(made.unwrap(), 3);

    // A clip one second in that starts a picture after the source's pictures end (one picture
    // past is rounding): every frame of it would hold the last picture.
    let mut project_media = None;
    let seq = sequence(|p, seq, tracks| {
        let media = p.add_media(&source);
        project_media = Some(media);
        p.apply(
            seq,
            Edit::Overwrite {
                tracks: vec![tracks[0]],
                at: frames(24),
                clip: NewClip::new(media, frames(4), frames(2)),
            },
        )
        .unwrap();
    });
    let ctx = ffmpeg_context();
    let mut resolver = ProbeResolver::new(ctx.providers.clone(), ProfileRegistry::with_builtins());
    resolver.insert(project_media.unwrap(), &source);
    let ctx = ExportContext {
        resolver: Arc::new(resolver),
        ..ctx
    };
    let out = dir.join("film.mov");
    let job = ExportJob::new(seq, frames(24)..frames(26), PRESET, &out);
    let err = run(&job, &ctx, &CancelToken::new()).unwrap_err();
    let msg = err.to_string();
    // Found before anything is written, so nothing rendered or decoded either.
    let ExportError::Problems(problems) = &err else {
        panic!("{msg}");
    };
    assert_eq!(problems.len(), 1, "{msg}");
    assert_eq!(problems[0].kind, ProblemKind::Coverage);
    assert_eq!(problems[0].at, Some(frames(24)));
    assert!(
        msg.contains("short.mov") && msg.contains("1.000 s on the timeline"),
        "names the clip and when: {msg}"
    );
    assert!(msg.contains("end at 0.125 s"), "{msg}");
    assert!(!out.exists() && partials(&out).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}
