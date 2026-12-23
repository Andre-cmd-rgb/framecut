//! Playback beside an export and beside background work, before and after the CPU is divided
//! between them ([`WorkBudget`]). A measurement, not a check: it takes minutes and its numbers
//! depend on the machine and on what else that is doing, so it runs on request and prints them:
//!
//! `cargo nextest run --release -p fc-export --test film --run-ignored only --no-capture beside`
//!
//! The rounds alternate between the cases. `ROUNDS`, `LENGTH` (of one case) and `HEIGHT` (of
//! the source) change what is measured.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fc_color::ProfileRegistry;
use fc_core::{FrameRate, Time};
use fc_export::{
    ExportContext, ExportEvent, ExportHandle, ExportJob, ExportShare, FrameRenderer, Preset,
    REC709_LIMITED, export_threads,
};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{DecodePreferences, GpuDevice, MediaProvider, Rgba16Picture};
use fc_playback::plan::{FramePlan, Target};
use fc_playback::trace::TraceSummary;
use fc_playback::{Engine, EngineConfig, ProbeResolver, SinkError, SinkPresent, VideoSink};
use fc_power::{
    Claim, MachineInfo, PowerObservation, PowerProfile, UserOverride, WorkBudget, WorkDemand,
    Workers, decide,
};
use fc_render::{Finish, OutputEncoding};
use fc_timeline::{Edit, NewClip, Project, Sequence, TrackKind};

use crate::synthetic::{context, prores, providers, scratch};

const RATE: FrameRate = FrameRate::FPS_24;
/// Pictures in a file, all of which a shot shows.
const FRAMES: i64 = 48;

struct Screen;

impl VideoSink for Screen {
    fn target(&self, output: OutputEncoding) -> Target {
        Target {
            width: 1280,
            height: 720,
            finish: Finish {
                output,
                dither_bits: Some(8),
            },
            matte: [0.0; 3],
            device: 1,
            surface: 1,
        }
    }
    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        assert_eq!(plan.slot.error, None, "frame {}", plan.slot.index);
        Ok(SinkPresent::default())
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        Ok(SinkPresent::default())
    }
}

/// Takes the CPU a GPU renderer takes: it copies a picture.
struct Copier(Vec<u16>);

impl FrameRenderer for Copier {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String> {
        let n = plan.target.width as usize * plan.target.height as usize * 4;
        if self.0.len() != n {
            let mut x = 1u32;
            self.0 = (0..n)
                .map(|i| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (i / 97) as u16 ^ (x >> 20) as u16
                })
                .collect();
        }
        Ok(())
    }
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        out.clear();
        out.extend_from_slice(&self.0);
        Ok(())
    }
    fn describe(&self) -> String {
        "a copy".into()
    }
}

/// Two shots of two files, over and over.
fn film(files: &[PathBuf]) -> (Arc<Sequence>, ExportContext) {
    let mut project = Project::new();
    let seq = project.add_sequence("Film", RATE);
    let mut resolver = ProbeResolver::new(providers(), ProfileRegistry::with_builtins());
    let media: Vec<_> = files.iter().map(|f| project.add_media(f)).collect();
    for (media, file) in media.iter().zip(files) {
        resolver.insert(*media, file);
    }
    let kind = TrackKind::Video;
    let track = Edit::AddTrack { kind, index: None };
    let track = project.apply(seq, track).unwrap().track.unwrap();
    for media in media.iter().cycle().take(40) {
        let clip = NewClip::new(*media, Time::ZERO, RATE.time_of_frame(FRAMES));
        let tracks = vec![track];
        project.apply(seq, Edit::Append { tracks, clip }).unwrap();
    }
    let seq = Arc::new(project.sequence(seq).unwrap().clone());
    (seq, context(Arc::new(resolver)))
}

/// A file as heavy to decode as footage: a gradient under grain that moves.
fn grain(path: &Path, (w, h): (usize, usize)) {
    let mut spec = prores(w as u32, h as u32, RATE, REC709_LIMITED);
    spec.audio = None;
    let mut writer = FfmpegProvider::new()
        .create_writer(path, &spec, &Default::default())
        .unwrap();
    let mut x = 7u32;
    let noise: Vec<u16> = (0..1 << 20)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((x >> 16) % 6000) as u16
        })
        .collect();
    let mut pixels = vec![u16::MAX; w * h * 4];
    for n in 0..FRAMES {
        for (i, p) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let base = 12_000 + (i / w * 16 + i % w * 4) as u16;
            let grain = noise[(i * 3 + n as usize * 77_777) % noise.len()];
            p[0] = base + grain;
            p[1] = base + 3000 - grain / 2;
            p[2] = 20_000 + grain;
        }
        let picture = Rgba16Picture {
            width: w as u32,
            height: h as u32,
            pixels: &pixels,
        };
        writer.write_video(RATE.time_of_frame(n), picture).unwrap();
    }
    writer.finish().unwrap();
}

/// What runs at once, and what each may use.
struct Case {
    name: &'static str,
    playback: bool,
    /// An export, with this share of the CPU (`None`: all that the profile allows).
    export: Option<Option<u16>>,
    /// Thumbnails being made, one thread each.
    workers: u16,
}

fn cases(profile: &PowerProfile, machine: MachineInfo) -> [Case; 7] {
    let budget = WorkBudget::for_profile(profile, machine);
    let software = |software| {
        Some(Claim {
            hardware: 0,
            software,
        })
    };
    let share = |playback, export, workers: Workers| {
        budget.split(&WorkDemand {
            playback,
            export,
            on_screen: workers.on_screen,
            background: workers.background,
            playback_at_risk: false,
        })
    };
    let nobody = Workers::default();
    let thumbnails = Workers::alone(profile, true);
    let beside = share(software(1), None, thumbnails);
    let case = |name, playback, export, workers| Case {
        name,
        playback,
        export,
        workers,
    };
    let exporting = |playback| Some(share(playback, software(2), nobody).export.threads);
    [
        case("playback", true, None, 0),
        case("playback, export: before", true, Some(None), 0),
        case(
            "playback, export: after",
            true,
            Some(exporting(software(1))),
            0,
        ),
        case(
            "playback, thumbnails: before",
            true,
            None,
            thumbnails.on_screen + thumbnails.background,
        ),
        case(
            "playback, thumbnails: after",
            true,
            None,
            beside.on_screen + beside.background,
        ),
        case("export: before", false, Some(None), 0),
        case("export: after", false, Some(exporting(None)), 0),
    ]
}

/// What a case came to.
struct Measured {
    playback: Option<TraceSummary>,
    /// Pictures the export wrote a second.
    export: Option<f64>,
}

fn measure(
    case: &Case,
    (seq, ctx): &(Arc<Sequence>, ExportContext),
    files: &[PathBuf],
    time: Duration,
) -> Measured {
    let export = case.export.map(|threads| {
        let mut ctx = ctx.clone();
        ctx.share = ExportShare::default();
        if let Some(threads) = threads {
            ctx.share.set(threads);
        }
        let out = files[0].with_file_name("film.mp4");
        let job = ExportJob::whole(Arc::clone(seq), Preset::Share1080pH264, out);
        let export = ExportHandle::spawn(job, ctx, || Ok(Copier(Vec::new())));
        assert!(progress(&export).next().is_some(), "the export runs");
        export
    });
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..case.workers)
        .zip(files.iter().cycle())
        .map(|(_, file)| {
            let (stop, file) = (Arc::clone(&stop), file.clone());
            std::thread::spawn(move || {
                let prefs = DecodePreferences {
                    max_threads: 1,
                    ..Default::default()
                };
                while !stop.load(Ordering::Relaxed) {
                    let mut file = FfmpegProvider::new().open_video(&file, 0, &prefs).unwrap();
                    file.next_frame().unwrap();
                }
            })
        })
        .collect();
    let playback = case.playback.then(|| {
        let config = EngineConfig {
            audio: false,
            ..Default::default()
        };
        let engine = Engine::new(Arc::new(Screen), providers(), ctx.profile, config);
        engine.set_timeline(Arc::clone(seq), Arc::clone(&ctx.resolver));
        // Its first picture, and the next shot opened.
        std::thread::sleep(Duration::from_millis(700));
        engine.reset_trace();
        engine.play();
        std::thread::sleep(time);
        engine.pause();
        engine.trace_summary()
    });
    if playback.is_none() {
        std::thread::sleep(time);
    }
    stop.store(true, Ordering::Relaxed);
    for worker in workers {
        worker.join().unwrap();
    }
    let export = export.map(|export| {
        export.cancel();
        let speed = progress(&export).last().expect("it got on");
        let _ = export.wait();
        speed
    });
    Measured { playback, export }
}

/// Pictures a second, as the export reports them.
fn progress(export: &ExportHandle) -> impl Iterator<Item = f64> {
    export.events().iter().filter_map(|e| match e {
        ExportEvent::Progress(p) => Some(p.frames_done as f64 / p.elapsed.as_secs_f64()),
        _ => None,
    })
}

#[test]
#[ignore = "a measurement"]
fn beside() {
    let number = |name, usual| std::env::var(name).map_or(usual, |n| n.parse().unwrap());
    let (rounds, seconds, height) = (
        number("ROUNDS", 4),
        number("LENGTH", 5),
        number("HEIGHT", 1440),
    );
    let dir = scratch("beside");
    let files = ["a.mov", "b.mov"].map(|name| dir.join(name));
    for file in &files {
        grain(file, (height * 16 / 9, height));
    }
    let mut film = film(&files);
    let machine = fc_platform::machine_info();
    film.1.profile = decide(&PowerObservation::DESKTOP, UserOverride::Automatic, machine);
    let cases = cases(&film.1.profile, machine);
    for round in 1..=rounds {
        for case in &cases {
            let time = Duration::from_secs(seconds as u64);
            let m = measure(case, &film, &files, time);
            print!("{round} {:30}", case.name);
            if let Some(share) = case.export {
                let threads = share.unwrap_or(export_threads(&film.1.profile));
                print!(" {threads} threads for the export;");
            }
            if case.workers > 0 {
                print!(" {} thumbnails at once;", case.workers);
            }
            if let Some(p) = m.playback {
                print!(
                    " {} pictures, {} dropped, {} late, {} hitches, decoded in {:.0} ms (p95);",
                    p.frames, p.dropped, p.late_frames, p.hitches, p.p95_decode_ms
                );
            }
            match m.export {
                Some(speed) => println!(" exported {speed:.1} a second"),
                None => println!(),
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
