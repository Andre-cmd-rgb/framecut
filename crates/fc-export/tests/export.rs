//! Exports of the C075 test clip (Apple Log, graded neutral) through the Direct3D 11
//! renderer and the FFmpeg provider. Needs `media/` and a Direct3D 11 GPU; each test skips
//! quietly without them. Exports run one at a time: they share the GPU and its encoder.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fc_color::ProfileRegistry;
use fc_core::{FrameRate, MediaId, Time, TrackId};
use fc_export::d3d11::D3d11FrameRenderer;
use fc_export::{
    ExportContext, ExportError, ExportEvent, ExportFiles, ExportHandle, ExportJob, FrameRenderer,
    Preset, ProblemKind, REC709_LIMITED, available_presets, is_partial_of,
};
use fc_ffmpeg::{DamagedAudio, FfmpegProvider};
use fc_media::{
    ChromaSubsampling, DecodePreferences, EncodePreferences, FrameData, GpuDevice,
    HardwarePreference, MediaProvider, ProviderRegistry, VideoFrame,
};
use fc_playback::ProbeResolver;
use fc_playback::plan::FramePlan;
use fc_render::{GradeSettings, OutputEncoding, RenderLook};
use fc_timeline::{Edit, NewClip, Project, Sequence, TrackKind};

static GPU: Mutex<()> = Mutex::new(());

const C075: &str = "iphone/A001_06150832_C075.mov";

fn c075() -> Option<PathBuf> {
    // Read at run time: a test archive built elsewhere runs here with the variable remapped.
    let p = Path::new(
        &std::env::var_os("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into()),
    )
    .join("../../media")
    .join(C075);
    if p.exists() {
        Some(p)
    } else {
        eprintln!("skipping: {} missing", p.display());
        None
    }
}

/// No temporary file of an export to `out` is left next to it.
fn no_partials(out: &Path) -> bool {
    std::fs::read_dir(out.parent().unwrap())
        .map(|d| d.flatten().all(|e| !is_partial_of(&e.path(), out)))
        .unwrap_or(true)
}

fn out_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("framecut-export-tests-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn renderer() -> Option<D3d11FrameRenderer> {
    match D3d11FrameRenderer::new() {
        Ok(r) => Some(r),
        Err(e) => {
            // CI's Windows jobs set it, so a runner without a device can't pass by skipping.
            assert!(
                std::env::var_os("FRAMECUT_REQUIRE_D3D11").is_none_or(|v| v != "1"),
                "FRAMECUT_REQUIRE_D3D11=1, but there is no Direct3D 11 device: {e}"
            );
            eprintln!("skipping: no Direct3D 11 device ({e})");
            None
        }
    }
}

fn providers() -> ProviderRegistry {
    let mut p = ProviderRegistry::new();
    p.register(Arc::new(
        FfmpegProvider::new().with_damaged_audio(DamagedAudio::Fail),
    ));
    p
}

fn frames(n: i64) -> Time {
    FrameRate::FPS_24.time_of_frame(n)
}

struct Fixture {
    seq: Arc<Sequence>,
    ctx: ExportContext,
    media: MediaId,
}

/// A 24 fps sequence with C075 on V1 and A1, laid out by `layout`.
fn fixture(layout: impl FnOnce(&mut Project, usize, [TrackId; 2], MediaId)) -> Option<Fixture> {
    let path = c075()?;
    let mut project = Project::new();
    let seq = project.add_sequence("export test", FrameRate::FPS_24);
    let v1 = project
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
    let a1 = project
        .apply(
            seq,
            Edit::AddTrack {
                kind: TrackKind::Audio,
                index: None,
            },
        )
        .unwrap()
        .track
        .unwrap();
    let media = project.add_media(&path);
    layout(&mut project, seq, [v1, a1], media);
    let providers = providers();
    let mut resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    resolver.insert(media, &path);
    let profile = fc_power::decide(
        &fc_power::PowerObservation::DESKTOP,
        fc_power::UserOverride::Automatic,
        fc_power::MachineInfo::detect(),
    );
    Some(Fixture {
        seq: Arc::new(project.sequence(seq).unwrap().clone()),
        ctx: ExportContext {
            providers,
            resolver: Arc::new(resolver),
            files: ExportFiles::PORTABLE,
            profile,
            excluded_encoders: Vec::new(),
            share: Default::default(),
            threads: None,
        },
        media,
    })
}

/// C075 from source 0 for three seconds.
fn three_seconds(p: &mut Project, seq: usize, tracks: [TrackId; 2], media: MediaId) {
    let clip = NewClip::new(media, Time::ZERO, frames(72));
    p.apply(
        seq,
        Edit::Append {
            tracks: tracks.to_vec(),
            clip,
        },
    )
    .unwrap();
}

fn software() -> DecodePreferences {
    DecodePreferences {
        hardware: HardwarePreference::Avoid,
        keep_on_gpu: false,
        max_threads: 8,
        ..Default::default()
    }
}

fn decode_at(path: &Path, t: Time) -> VideoFrame {
    let mut s = FfmpegProvider::new()
        .open_video(path, 0, &software())
        .unwrap();
    s.seek(t).unwrap();
    s.next_frame().unwrap().unwrap()
}

const TILES: usize = 4;

/// Mean display RGB of a 4x4 grid of tiles, from a decoded BT.709 limited-range frame.
fn tiles_of_decoded(f: &VideoFrame) -> Vec<[f64; 3]> {
    let FrameData::Cpu(planes) = &f.data else {
        panic!("cpu frame")
    };
    let depth = f.layout.bit_depth;
    let wide = depth > 8;
    let scale = f64::from(1u32 << (depth - 8));
    let read = |plane: usize, x: usize, y: usize| -> f64 {
        let row = &planes.plane(plane)[y * planes.stride(plane)..];
        let v = if wide {
            u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) as f64
        } else {
            row[x] as f64
        };
        v / scale
    };
    let (w, h) = (f.width as usize, f.height as usize);
    let cy = |y: usize| {
        if f.layout.chroma == ChromaSubsampling::Cs420 {
            y / 2
        } else {
            y
        }
    };
    tiles(w, h, |x, y| {
        let yy = (read(0, x, y) - 16.0) / 219.0;
        let cb = (read(1, x / 2, cy(y)) - 128.0) / 224.0;
        let cr = (read(2, x / 2, cy(y)) - 128.0) / 224.0;
        [
            yy + 1.5748 * cr,
            yy - 0.187_324 * cb - 0.468_124 * cr,
            yy + 1.8556 * cb,
        ]
    })
}

fn tiles_of_image(pixels: &[u16], w: usize, h: usize) -> Vec<[f64; 3]> {
    tiles(w, h, |x, y| {
        let p = &pixels[(y * w + x) * 4..];
        [
            p[0] as f64 / 65535.0,
            p[1] as f64 / 65535.0,
            p[2] as f64 / 65535.0,
        ]
    })
}

fn tiles(w: usize, h: usize, rgb: impl Fn(usize, usize) -> [f64; 3]) -> Vec<[f64; 3]> {
    let mut out = [[0.0; 3]; TILES * TILES];
    let mut n = [0.0; TILES * TILES];
    for y in (0..h).step_by(5) {
        for x in (0..w).step_by(5) {
            let t = (y * TILES / h) * TILES + x * TILES / w;
            let c = rgb(x, y);
            for k in 0..3 {
                out[t][k] += c[k];
            }
            n[t] += 1.0;
        }
    }
    for (t, c) in out.iter_mut().enumerate() {
        for v in c.iter_mut() {
            *v /= n[t];
        }
    }
    out.to_vec()
}

/// The export's picture before encoding: the original frame at `t` through the same look.
fn preview(fx: &Fixture, r: &mut D3d11FrameRenderer, t: Time, size: (u32, u32)) -> Vec<u16> {
    let src = fx.ctx.resolver.original(fx.media).unwrap();
    let frame = decode_at(&src.path, src.start + t);
    let look = RenderLook {
        color: src.color.clone(),
        grade: GradeSettings::default(),
        rotation: src.rotation,
        pixel_aspect: src.pixel_aspect,
        output: OutputEncoding::Rec709,
    };
    let mut out = Vec::new();
    r.renderer()
        .render_to_rgba16(&frame, &look, size.0, size.1, &mut out)
        .unwrap();
    out
}

#[test]
fn exports_every_available_preset_from_the_original() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let (Some(fx), Some(mut r)) = (fixture(three_seconds), renderer()) else {
        return;
    };
    eprintln!("renderer: {}", r.describe());
    let statuses = available_presets(
        &fx.ctx.providers,
        FrameRate::FPS_24,
        &fx.ctx.encode_preferences(),
    );
    for s in &statuses {
        match s.encoder() {
            Some(e) => eprintln!(
                "{}: {} ({})",
                s.preset.label(),
                e.name,
                if e.hardware { "hardware" } else { "software" }
            ),
            None => eprintln!("{}: unavailable: {}", s.preset.label(), s.reason()),
        }
    }
    assert!(
        statuses
            .iter()
            .any(|s| s.preset == Preset::MasterProRes422Hq && s.is_available()),
        "the ProRes master needs no hardware"
    );

    for status in statuses.iter().filter(|s| s.is_available()) {
        let preset = status.preset;
        let out = out_dir().join(format!("c075-{}.{}", preset.id(), preset.extension()));
        let mut job = ExportJob::whole(fx.seq.clone(), preset, &out);
        job.overwrite = true;
        let (tx, rx) = std::sync::mpsc::channel();
        let report = fc_export::export(
            &job,
            &fx.ctx,
            &mut r,
            Some(&tx),
            &fc_export::CancelToken::new(),
        )
        .unwrap();
        drop(tx);
        let events: Vec<ExportEvent> = rx.iter().collect();
        assert!(
            matches!(
                events.first(),
                Some(ExportEvent::Started { frames: 72, .. })
            ),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ExportEvent::Progress(p) if p.frames_done == 72))
        );
        eprintln!(
            "{}: {} frames with {} ({}) in {:.2} s = {:.2}x real time, {:.1} MB\n  decode {:?}\n  times {:?}",
            preset.label(),
            report.frames,
            report.encoder.name,
            report.pixel_format,
            report.wall.as_secs_f64(),
            report.speed,
            report.bytes as f64 / 1e6,
            report.decode,
            report.times
        );

        // What the file says about itself.
        let v = &report.validation;
        let spec = preset.writer_spec(FrameRate::FPS_24);
        assert_eq!(
            report.encoder,
            *status.encoder().unwrap(),
            "the probed encoder is the one used"
        );
        assert_eq!(v.codec, spec.video.codec.short_name());
        assert_eq!((v.width, v.height), preset.size());
        assert_eq!(v.frames, 72);
        assert!(
            (v.duration.as_secs_f64() - 3.0).abs() <= 1.0 / 24.0,
            "{:?}",
            v.duration
        );
        assert_eq!(v.color, REC709_LIMITED);
        assert_eq!(
            (v.bit_depth, v.chroma),
            (spec.video.bit_depth, spec.video.chroma)
        );
        if preset == Preset::Master4kHevc10 {
            assert_eq!(v.profile.as_deref(), Some("Main 10"));
        }
        let a = v.audio.as_ref().expect("audio");
        assert_eq!(
            (a.codec.as_str(), a.sample_rate, a.channels),
            ("aac", 48_000, 2)
        );
        assert!(
            (a.duration.as_secs_f64() - 3.0).abs() <= 1.0 / 24.0,
            "audio {:?}",
            a.duration
        );
        assert!(out.exists() && no_partials(&out));

        // The middle frame decodes and matches the renderer's picture of the same frame.
        let t = frames(36);
        let decoded = decode_at(&out, t);
        assert_eq!(decoded.pts, t, "frame 36 sits at its exact time");
        let got = tiles_of_decoded(&decoded);
        let (w, h) = preset.size();
        let want = tiles_of_image(&preview(&fx, &mut r, t, (w, h)), w as usize, h as usize);
        let worst = got
            .iter()
            .zip(&want)
            .flat_map(|(g, w)| (0..3).map(move |c| (g[c] - w[c]).abs()))
            .fold(0.0, f64::max);
        eprintln!(
            "  middle frame: worst tile difference {:.4} (mean {:?} vs {:?})",
            worst, got[5], want[5]
        );
        assert!(worst < 0.01, "{preset:?}: tiles differ by {worst}");
        let _ = std::fs::remove_file(&out);
    }
}

/// A renderer for tests that must fail before rendering.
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

#[test]
fn a_missing_encoder_fails_clearly_and_affects_only_its_preset() {
    let Some(mut fx) = fixture(three_seconds) else {
        return;
    };
    let rate = FrameRate::FPS_24;
    let before = available_presets(&fx.ctx.providers, rate, &EncodePreferences::default());
    // Turn off every encoder the sharing preset could use, one after another.
    let mut excluded = Vec::new();
    loop {
        let prefs = EncodePreferences {
            excluded: excluded.clone(),
            ..Default::default()
        };
        let spec = Preset::Share1080pH264.writer_spec(rate);
        match fx.ctx.providers.probe_encoder(&spec.video, &prefs).chosen() {
            Some(e) => excluded.push(e.name.clone()),
            None => break,
        }
    }
    assert!(!excluded.is_empty(), "this machine has an H.264 encoder");
    fx.ctx.excluded_encoders = excluded.clone();
    let after = available_presets(&fx.ctx.providers, rate, &fx.ctx.encode_preferences());
    for (b, a) in before.iter().zip(&after) {
        if a.preset == Preset::Share1080pH264 {
            assert!(!a.is_available());
        } else {
            assert_eq!(a.is_available(), b.is_available(), "{:?} changed", a.preset);
        }
    }

    let out = out_dir().join("never.mp4");
    let job = ExportJob::whole(fx.seq.clone(), Preset::Share1080pH264, &out);
    let err = fc_export::export(
        &job,
        &fx.ctx,
        &mut NoRenderer,
        None,
        &fc_export::CancelToken::new(),
    )
    .unwrap_err();
    let msg = err.to_string();
    eprintln!("{msg}");
    assert!(
        matches!(err, ExportError::PresetUnavailable { .. }),
        "{msg}"
    );
    assert!(msg.contains("1080p H.264"), "{msg}");
    for name in &excluded {
        assert!(msg.contains(&format!("{name}: excluded")), "{msg}");
    }
    assert!(
        !out.exists() && no_partials(&out),
        "nothing written, no other format"
    );
}

#[test]
fn cancelling_leaves_no_file() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Some(fx) = fixture(three_seconds) else {
        return;
    };
    if renderer().is_none() {
        return;
    }
    let out = out_dir().join("cancelled.mov");
    let mut job = ExportJob::whole(fx.seq.clone(), Preset::MasterProRes422Hq, &out);
    job.overwrite = true;
    let handle = ExportHandle::spawn(job, fx.ctx.clone(), D3d11FrameRenderer::new);
    let mut last = None;
    for e in handle.events().iter() {
        if matches!(e, ExportEvent::Progress(_)) {
            handle.cancel();
        }
        let end = matches!(
            e,
            ExportEvent::Finished(_) | ExportEvent::Failed(_) | ExportEvent::Cancelled
        );
        last = Some(e);
        if end {
            break;
        }
    }
    assert!(matches!(last, Some(ExportEvent::Cancelled)), "{last:?}");
    assert!(matches!(handle.wait(), Err(ExportError::Cancelled)));
    assert!(!out.exists() && no_partials(&out));
}

#[test]
fn gaps_are_black_and_offline_media_stops_the_export() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    // Half a second of C075, a one-second gap, then another half second.
    let layout = |p: &mut Project, seq: usize, tracks: [TrackId; 2], media: MediaId| {
        let clip = NewClip::new(media, Time::ZERO, frames(12));
        p.apply(
            seq,
            Edit::Append {
                tracks: tracks.to_vec(),
                clip: clip.clone(),
            },
        )
        .unwrap();
        p.apply(
            seq,
            Edit::Overwrite {
                tracks: tracks.to_vec(),
                at: frames(36),
                clip,
            },
        )
        .unwrap();
    };
    let (Some(fx), Some(mut r)) = (fixture(layout), renderer()) else {
        return;
    };
    let preset = Preset::Share1080pH264;
    if !available_presets(
        &fx.ctx.providers,
        FrameRate::FPS_24,
        &fx.ctx.encode_preferences(),
    )[1]
    .is_available()
    {
        eprintln!("skipping: no H.264 encoder");
        return;
    }
    let out = out_dir().join("gap.mp4");
    let mut job = ExportJob::whole(fx.seq.clone(), preset, &out);
    job.overwrite = true;
    let report =
        fc_export::export(&job, &fx.ctx, &mut r, None, &fc_export::CancelToken::new()).unwrap();
    assert_eq!(report.frames, 48);
    let gap = tiles_of_decoded(&decode_at(&out, frames(24)));
    assert!(
        gap.iter().flatten().all(|v| v.abs() < 0.01),
        "gap is black: {gap:?}"
    );
    let picture = tiles_of_decoded(&decode_at(&out, frames(40)));
    assert!(
        picture.iter().flatten().any(|v| *v > 0.05),
        "the second clip has picture"
    );

    // An existing file is not replaced unless asked.
    job.overwrite = false;
    let err =
        fc_export::export(&job, &fx.ctx, &mut r, None, &fc_export::CancelToken::new()).unwrap_err();
    assert!(matches!(err, ExportError::OutputExists(_)), "{err}");
    let _ = std::fs::remove_file(&out);

    // A clip whose original can't be resolved stops the export before anything is written.
    let offline = ExportContext {
        resolver: Arc::new(ProbeResolver::new(
            providers(),
            ProfileRegistry::with_builtins(),
        )),
        ..fx.ctx.clone()
    };
    let err = fc_export::export(&job, &offline, &mut r, None, &fc_export::CancelToken::new())
        .unwrap_err();
    let ExportError::Problems(problems) = &err else {
        panic!("{err}");
    };
    // Its picture and its sound: one file to relink, one problem.
    assert_eq!(problems.len(), 1, "{err}");
    assert_eq!(problems[0].kind, ProblemKind::Offline);
    assert_eq!(problems[0].media, Some(fx.media));
    assert!(!out.exists() && no_partials(&out));
}

#[test]
fn never_writes_over_a_source() {
    // A copy of a small clip stands in for the original, so even a failure here can't touch
    // the test media.
    let Some(c075) = c075() else {
        return;
    };
    let proxy = c075
        .parent()
        .unwrap()
        .join("Proxy")
        .join(c075.file_name().unwrap());
    if !proxy.exists() {
        return;
    }
    let dir = out_dir();
    let source = dir.join("source-copy.mov");
    std::fs::copy(&proxy, &source).unwrap();
    let before = std::fs::read(&source).unwrap();

    let mut project = Project::new();
    let seq = project.add_sequence("source", FrameRate::FPS_24);
    let v1 = project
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
    let media = project.add_media(&source);
    project
        .apply(
            seq,
            Edit::Append {
                tracks: vec![v1],
                clip: NewClip::new(media, Time::ZERO, frames(12)),
            },
        )
        .unwrap();
    let mut resolver = ProbeResolver::new(providers(), ProfileRegistry::with_builtins());
    resolver.insert(media, &source);
    let ctx = ExportContext {
        providers: providers(),
        resolver: Arc::new(resolver),
        files: ExportFiles::PORTABLE,
        profile: fc_power::decide(
            &fc_power::PowerObservation::DESKTOP,
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        ),
        excluded_encoders: Vec::new(),
        share: Default::default(),
        threads: None,
    };
    let seq = Arc::new(project.sequence(seq).unwrap().clone());

    // Straight onto the source, even with overwriting allowed, and spelled differently.
    for output in [source.clone(), dir.join(".").join("source-copy.mov")] {
        let mut job = ExportJob::whole(seq.clone(), Preset::MasterProRes422Hq, &output);
        job.overwrite = true;
        let err =
            fc_export::export(&job, &ctx, &mut NoRenderer, None, &Default::default()).unwrap_err();
        assert!(matches!(err, ExportError::WouldOverwriteSource(_)), "{err}");
    }
    // (Temporary files are always new files, so they can't be a source; `tests/publish.rs`
    // covers them.)
    assert_eq!(std::fs::read(&source).unwrap(), before);
    let _ = std::fs::remove_file(&source);
}
