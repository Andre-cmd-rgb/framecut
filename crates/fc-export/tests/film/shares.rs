//! An export whose part of the machine changes while it runs: it follows, and writes the same
//! file, bit for bit, as one that is left alone.

use std::path::Path;
use std::sync::{Arc, Mutex};

use fc_core::{FrameRate, Time};
use fc_export::{
    CancelToken, CpuFrameRenderer, ExportContext, ExportError, ExportEvent, ExportJob, ExportShare,
    ExportThreads, ExportWork, FrameRenderer, Preset, REC709_LIMITED,
};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioFormat, AudioSession, DecodePreferences, EncodePreferences, GpuDevice, MediaError,
    MediaProvider, MediaWriter, ProviderRegistry, Rgba16Picture, VideoSession, WriteSummary,
    WriterInfo, WriterSpec,
};
use fc_playback::ProbeResolver;
use fc_playback::plan::FramePlan;
use fc_power::ExportPolicy;
use fc_timeline::{Edit, NewClip, Project, Sequence, TrackKind};

use crate::pass_on;
use crate::synthetic::*;

const RATE: FrameRate = FrameRate::FPS_24;
/// Pictures in the film: two shots.
const FRAMES: i64 = 48;
/// What the profile allows the export, on any machine: 3 threads for each side.
const ALLOWED: u16 = 6;

/// What the sides of an export were told.
#[derive(Debug, Clone, Default, PartialEq)]
struct Told {
    /// Threads each decoder was opened with.
    decoders: Vec<u16>,
    /// Threads the encoder was opened with, and the writer was given afterwards.
    encoder: u16,
    writer: Vec<u16>,
    renderer: Vec<u16>,
}

#[derive(Debug)]
struct Listening {
    inner: FfmpegProvider,
    told: Arc<Mutex<Told>>,
    /// The encoder fails at this picture.
    breaks_at: Option<Time>,
}

impl MediaProvider for Listening {
    pass_on!(about);
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.told.lock().unwrap().decoders.push(prefs.max_threads);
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
    fn open_audio_with(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
        damage: fc_media::DamagePolicy,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.inner.open_audio_with(path, stream, format, damage)
    }
    fn create_writer(
        &self,
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
    ) -> Result<Box<dyn MediaWriter>, MediaError> {
        self.told.lock().unwrap().encoder = prefs.max_threads;
        Ok(Box::new(Writer {
            inner: self.inner.create_writer(path, spec, prefs)?,
            told: Arc::clone(&self.told),
            breaks_at: self.breaks_at,
        }))
    }
}

#[derive(Debug)]
struct Writer {
    inner: Box<dyn MediaWriter>,
    told: Arc<Mutex<Told>>,
    breaks_at: Option<Time>,
}

impl MediaWriter for Writer {
    fn info(&self) -> &WriterInfo {
        self.inner.info()
    }
    fn write_video(&mut self, pts: Time, picture: Rgba16Picture<'_>) -> Result<(), MediaError> {
        if self.breaks_at == Some(pts) {
            return Err(MediaError::Provider {
                provider: "test",
                message: "the encoder broke".into(),
            });
        }
        self.inner.write_video(pts, picture)
    }
    fn write_audio(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        self.inner.write_audio(samples)
    }
    fn set_threads(&mut self, threads: u16) {
        self.told.lock().unwrap().writer.push(threads);
        self.inner.set_threads(threads);
    }
    fn finish(self: Box<Self>) -> Result<WriteSummary, MediaError> {
        self.inner.finish()
    }
}

/// Draws on the CPU and calls `at` with the number of each picture it drew.
struct Drawing<'a> {
    inner: CpuFrameRenderer,
    drawn: usize,
    told: Arc<Mutex<Told>>,
    at: &'a mut dyn FnMut(usize),
}

impl FrameRenderer for Drawing<'_> {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String> {
        self.inner.begin_plan(plan)
    }
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        self.inner.finish(out)?;
        (self.at)(self.drawn);
        self.drawn += 1;
        Ok(())
    }
    fn set_threads(&mut self, threads: u16) {
        self.told.lock().unwrap().renderer.push(threads);
        self.inner.set_threads(threads);
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
}

struct Film {
    seq: Arc<Sequence>,
    ctx: ExportContext,
}

fn film(dir: &Path) -> Film {
    let mut project = Project::new();
    let seq = project.add_sequence("shares", RATE);
    let mut resolver = ProbeResolver::new(providers(), fc_color::ProfileRegistry::with_builtins());
    let tracks: Vec<_> = [TrackKind::Video, TrackKind::Audio]
        .map(|kind| Edit::AddTrack { kind, index: None })
        .map(|track| project.apply(seq, track).unwrap().track.unwrap())
        .to_vec();
    for (id, name) in [(0, "a.mov"), (1, "b.mov")] {
        let path = Source::new(name, id, RATE, FRAMES / 2).write(dir);
        let media = project.add_media(&path);
        resolver.insert(media, &path);
        let clip = NewClip::new(media, Time::ZERO, RATE.time_of_frame(FRAMES / 2));
        let tracks = tracks.clone();
        project.apply(seq, Edit::Append { tracks, clip }).unwrap();
    }
    let mut ctx = context(Arc::new(resolver));
    ctx.profile.export = ExportPolicy::Run { threads: ALLOWED };
    Film {
        seq: Arc::new(project.sequence(seq).unwrap().clone()),
        ctx,
    }
}

impl Film {
    /// Exports it with `share`, calling `at` after each picture.
    fn export(
        &self,
        preset: Preset,
        out: &Path,
        share: &ExportShare,
        breaks_at: Option<Time>,
        cancel: &CancelToken,
        at: &mut dyn FnMut(usize),
    ) -> (Result<(), ExportError>, Told) {
        let told = Arc::new(Mutex::new(Told::default()));
        let mut ctx = self.ctx.clone();
        ctx.providers = ProviderRegistry::new();
        ctx.providers.register(Arc::new(Listening {
            inner: FfmpegProvider::new(),
            told: Arc::clone(&told),
            breaks_at,
        }));
        ctx.share = share.clone();
        let mut job = ExportJob::whole(Arc::clone(&self.seq), preset, out);
        let mut format = preset.writer_spec(RATE);
        (format.video.width, format.video.height) = (320, 180);
        job.format = Some(format);
        let mut renderer = Drawing {
            inner: CpuFrameRenderer::new(ALLOWED),
            drawn: 0,
            told: Arc::clone(&told),
            at,
        };
        let done = fc_export::export(&job, &ctx, &mut renderer, None, cancel);
        let told = told.lock().unwrap().clone();
        (done.map(|r| assert_eq!(r.frames, FRAMES as u64)), told)
    }
}

#[test]
fn a_share_that_changes_on_the_way_changes_nothing_in_the_file() {
    let dir = scratch("shares");
    let film = film(&dir);
    for (preset, ext) in [
        (Preset::MasterProRes422Hq, "mov"),
        (Preset::Share1080pH264, "mp4"),
    ] {
        let alone = dir.join(format!("alone.{ext}"));
        let share = ExportShare::default();
        let token = CancelToken::new();
        let (done, told) = film.export(preset, &alone, &share, None, &token, &mut |_| {});
        done.unwrap();
        assert_eq!(told.encoder, ALLOWED / 2);
        assert_eq!((told.writer, told.renderer), (vec![], vec![]));
        assert_eq!(told.decoders.last(), Some(&(ALLOWED / 2)));

        // Down to nothing, where the sides take turns, up past what it was opened with, and
        // back, every few pictures.
        let shares = [2, 1, 8, 3, 1, 12, 5, 4];
        let shared = dir.join(format!("shared.{ext}"));
        let share = ExportShare::default();
        let mut change = |n: usize| {
            if n.is_multiple_of(5) {
                share.set(shares[n / 5 % shares.len()]);
            }
        };
        let (done, told) = film.export(preset, &shared, &share, None, &token, &mut change);
        done.unwrap();
        assert_eq!(told.encoder, ALLOWED / 2, "open for when it has more");
        assert!(told.writer.len() >= 3, "{told:?}");
        assert!(told.renderer.len() >= 6, "{told:?}");
        let [alone, shared] = [&alone, &shared].map(|file| std::fs::read(file).unwrap());
        assert!(alone == shared, "{preset:?}: another file");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Given little before it starts, it starts with that. Its decoders and its encoder, which stay
/// open, are ready for more: nothing else speeds it up once playback stops.
#[test]
fn an_export_that_starts_small_is_ready_for_more() {
    let dir = scratch("small-share");
    let film = film(&dir);
    let share = ExportShare::default();
    share.set(2);
    let out = dir.join("film.mov");
    let (done, told) = film.export(
        Preset::MasterProRes422Hq,
        &out,
        &share,
        None,
        &CancelToken::new(),
        &mut |_| {},
    );
    done.unwrap();
    assert_eq!((&told.writer[..], &told.renderer[..]), (&[1][..], &[2][..]));
    // The last two are the shots'; the checks before opened others.
    let allowed = ALLOWED / 2;
    assert!(told.decoders.ends_with(&[allowed; 2]), "{told:?}");
    assert_eq!(told.encoder, allowed);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The two sides wait for each other when there is too little for both. Neither waits for ever
/// when the other stops.
#[test]
fn taking_turns_ends_with_a_cancel_and_with_a_failure() {
    let dir = scratch("turns");
    let film = film(&dir);
    let out = dir.join("film.mov");
    let share = ExportShare::default();
    share.set(1);
    let run = |breaks_at, cancel: &CancelToken, at: &mut dyn FnMut(usize)| {
        let preset = Preset::MasterProRes422Hq;
        let (done, _) = film.export(preset, &out, &share, breaks_at, cancel, at);
        assert!(!out.exists());
        done.unwrap_err()
    };
    let token = CancelToken::new();
    let stopped = run(None, &token, &mut |n| {
        if n == 9 {
            token.cancel();
        }
    });
    assert!(matches!(stopped, ExportError::Cancelled), "{stopped}");
    let broken = RATE.time_of_frame(9);
    let failed = run(Some(broken), &CancelToken::new(), &mut |_| {});
    assert!(failed.to_string().contains("the encoder broke"), "{failed}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Whoever divides the machine learns what the export does on the CPU, and a split somebody
/// measures stays whatever the share says.
#[test]
fn an_export_says_what_it_does_and_keeps_a_measured_split() {
    let dir = scratch("measured");
    let film = film(&dir);
    let mut ctx = film.ctx.clone();
    ctx.threads = Some(ExportThreads {
        decode: 1,
        encode: 2,
    });
    ctx.share.set(9);
    let out = dir.join("film.mov");
    let mut job = ExportJob::whole(Arc::clone(&film.seq), Preset::MasterProRes422Hq, out);
    job.format = Some(prores(320, 180, RATE, REC709_LIMITED));
    let told = Arc::new(Mutex::new(Told::default()));
    let mut renderer = Drawing {
        inner: CpuFrameRenderer::new(1),
        drawn: 0,
        told: Arc::clone(&told),
        at: &mut |_| {},
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = CancelToken::new();
    let report = fc_export::export(&job, &ctx, &mut renderer, Some(&tx), &cancel).unwrap();
    assert_eq!(Some(report.threads), ctx.threads);
    assert!(told.lock().unwrap().renderer.is_empty());
    let work = rx.try_iter().find_map(|e| match e {
        ExportEvent::Started { work, .. } => Some(work),
        _ => None,
    });
    assert_eq!(
        work,
        Some(ExportWork {
            software_decode: true,
            software_encode: true
        })
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
