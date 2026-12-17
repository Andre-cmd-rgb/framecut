//! `framecut-export`: exports a scripted test timeline from the original test media, with no
//! window and no sound, and reports speed, CPU use and what the written file contains.
//!
//! ```text
//! framecut-export [--script single:C075|cuts] [--seconds 10] [--fps 24|25|30|60|23.976|29.97|59.94]
//!                 [--preset all|master-4k-hevc10|share-1080p-h264|master-4k-prores-hq]
//!                 [--profile auto|battery|plugged] [--exclude ENCODER,...] [--lut FILE.cube]
//!                 [--out DIR] [--keep] [--list]
//! ```
//!
//! `--list` only prints which presets this machine can export and with which encoder.
//! Files go to `--out` (default: `framecut-export` in the system temp folder) and are deleted
//! after the report unless `--keep` is given. A summary of each run is written to
//! `traces/export-<preset>-<script>.summary.json`.

mod script;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_color::ProfileRegistry;
use fc_core::FrameRate;
use fc_export::{
    ExportContext, ExportEvent, ExportHandle, ExportJob, Preset, available_presets, export_threads,
    suggests_queueing,
};
use fc_ffmpeg::FfmpegProvider;
use fc_media::ProviderRegistry;
use fc_playback::ProbeResolver;
use fc_playback::grade::GradeParams;
use fc_power::{ProfileKind, UserOverride};

#[derive(Debug)]
struct Args {
    script: String,
    seconds: f64,
    fps: FrameRate,
    presets: Vec<Preset>,
    profile: String,
    exclude: Vec<String>,
    lut: Option<PathBuf>,
    out: PathBuf,
    keep: bool,
    list: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        script: "single:C075".into(),
        seconds: 10.0,
        fps: FrameRate::FPS_24,
        presets: Preset::ALL.to_vec(),
        profile: "auto".into(),
        exclude: Vec::new(),
        lut: None,
        out: std::env::temp_dir().join("framecut-export"),
        keep: false,
        list: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or_else(|| format!("{k} needs a value"));
        match k.as_str() {
            "--script" => a.script = v()?,
            "--seconds" => a.seconds = v()?.parse().map_err(|e| format!("--seconds: {e}"))?,
            "--fps" => {
                a.fps = match v()?.as_str() {
                    "24" => FrameRate::FPS_24,
                    "25" => FrameRate::FPS_25,
                    "30" => FrameRate::FPS_30,
                    "60" => FrameRate::FPS_60,
                    "23.976" => FrameRate::new(24000, 1001),
                    "29.97" => FrameRate::new(30000, 1001),
                    "59.94" => FrameRate::new(60000, 1001),
                    other => return Err(format!("unsupported --fps {other}")),
                }
            }
            "--preset" => {
                let p = v()?;
                a.presets = if p == "all" {
                    Preset::ALL.to_vec()
                } else {
                    p.split(',')
                        .map(|id| Preset::from_id(id).ok_or_else(|| format!("unknown preset {id}")))
                        .collect::<Result<_, _>>()?
                };
            }
            "--profile" => a.profile = v()?,
            "--exclude" => a.exclude = v()?.split(',').map(str::to_string).collect(),
            "--lut" => a.lut = Some(PathBuf::from(v()?)),
            "--out" => a.out = PathBuf::from(v()?),
            "--keep" => a.keep = true,
            "--list" => a.list = true,
            "-h" | "--help" => {
                let doc: Vec<&str> = include_str!("main.rs")
                    .lines()
                    .take_while(|l| l.starts_with("//!"))
                    .map(|l| l.trim_start_matches("//!").trim_start_matches(' '))
                    .collect();
                println!("{}", doc.join("\n"));
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

/// CPU time used by this process so far (all threads, user and kernel).
fn cpu_time() -> Duration {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
        // SAFETY: plain out-parameter call on our own process.
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        if ok != 0 {
            let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
            return Duration::from_nanos((t(k) + t(u)) * 100);
        }
    }
    Duration::ZERO
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn main() {
    if let Err(e) = run() {
        eprintln!("framecut-export: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(FfmpegProvider::new()));

    let observation = fc_platform::power_monitor().observe();
    let user = match args.profile.as_str() {
        "battery" => UserOverride::AlwaysBattery,
        "plugged" => UserOverride::AlwaysPluggedIn,
        "auto" => UserOverride::Automatic,
        other => return Err(format!("unknown --profile {other}")),
    };
    let profile = fc_power::decide(&observation, user, fc_platform::machine_info());
    println!(
        "power: {:?}, profile {}, export threads {}{}",
        observation.source,
        match profile.kind {
            ProfileKind::Battery => "battery",
            ProfileKind::PluggedIn => "plugged in",
        },
        export_threads(&profile),
        if suggests_queueing(&profile) {
            " (the app would offer to queue until plugged in)"
        } else {
            ""
        }
    );

    let ctx_prefs = fc_media::EncodePreferences {
        excluded: args.exclude.clone(),
        ..Default::default()
    };
    let t = Instant::now();
    let statuses = available_presets(&providers, args.fps, &ctx_prefs);
    println!(
        "presets at {} fps (checked in {:.2} s):",
        args.fps,
        t.elapsed().as_secs_f64()
    );
    for s in &statuses {
        match s.encoder() {
            Some(e) => println!(
                "  {:<22} {:<26} {} ({})",
                s.preset.id(),
                s.preset.label(),
                e.name,
                if e.hardware { "hardware" } else { "software" }
            ),
            None => println!(
                "  {:<22} {:<26} unavailable: {}",
                s.preset.id(),
                s.preset.label(),
                s.reason()
            ),
        }
    }
    if args.list {
        return Ok(());
    }

    let grade = args.lut.as_ref().map(|lut| GradeParams {
        lut: Some(lut.clone()),
        ..Default::default()
    });
    let script = script::build(
        &args.script,
        args.fps,
        args.seconds,
        &repo_root().join("media"),
        grade.as_ref(),
    )?;
    println!("script: {}", script.description);
    let mut resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    for (id, path) in &script.media {
        resolver.insert(*id, path);
    }
    let ctx = ExportContext {
        providers,
        resolver: Arc::new(resolver),
        profile,
        excluded_encoders: args.exclude.clone(),
    };
    let seq = Arc::new(
        script
            .project
            .sequence(script.sequence)
            .ok_or("no sequence")?
            .clone(),
    );

    let mut failures = 0;
    for preset in &args.presets {
        let name = format!("{}-{}", preset.id(), args.script.replace(':', "-"));
        let out = args.out.join(format!("{name}.{}", preset.extension()));
        let mut job = ExportJob::whole(seq.clone(), *preset, &out);
        job.overwrite = true;
        println!("\n{} -> {}", preset.label(), out.display());
        let (cpu0, wall0) = (cpu_time(), Instant::now());
        let handle = spawn(job, ctx.clone());
        let mut next_print = Instant::now();
        for e in handle.events().iter() {
            match e {
                ExportEvent::Started {
                    frames,
                    encoder,
                    pixel_format,
                } => {
                    println!(
                        "  started: {frames} frames, {} ({pixel_format})",
                        encoder.name
                    )
                }
                ExportEvent::Progress(p)
                    if Instant::now() >= next_print || p.frames_done == p.frames_total =>
                {
                    next_print = Instant::now() + Duration::from_secs(1);
                    eprintln!(
                        "  {}/{} frames, {:.2}x real time",
                        p.frames_done, p.frames_total, p.speed
                    );
                }
                ExportEvent::Validating => eprintln!("  finishing and validating"),
                _ => {}
            }
        }
        let result = handle.wait();
        let (cpu, wall) = (cpu_time() - cpu0, wall0.elapsed());
        match result {
            Ok(r) => {
                let cores = cpu.as_secs_f64() / wall.as_secs_f64().max(1e-9);
                let v = &r.validation;
                println!(
                    "  encoder: {} ({}), renderer: {}",
                    r.encoder.name, r.pixel_format, r.renderer
                );
                for d in &r.decode {
                    println!("  decode: {d}");
                }
                println!(
                    "  {} frames ({:.3} s) in {:.2} s: {:.2}x real time; CPU {:.1} s = {:.1} cores average; {:.1} MB",
                    r.frames,
                    r.duration.as_secs_f64(),
                    wall.as_secs_f64(),
                    r.speed,
                    cpu.as_secs_f64(),
                    cores,
                    r.bytes as f64 / 1e6
                );
                let t = &r.times;
                println!(
                    "  stages: decode {:.2} s, render {:.2} s, audio {:.2} s, waiting for encoder {:.2} s | encode thread {:.2} s, finish {:.2} s, validate {:.2} s",
                    t.decode.as_secs_f64(),
                    t.render.as_secs_f64(),
                    t.audio.as_secs_f64(),
                    t.waiting_for_encoder.as_secs_f64(),
                    t.encode.as_secs_f64(),
                    t.finish.as_secs_f64(),
                    t.validate.as_secs_f64()
                );
                println!(
                    "  validated: {} {} {}x{} {}-bit {:?}, {} frames, {:.3} s, {:?}/{:?}/{:?} {:?} range; audio {}",
                    v.codec,
                    v.profile.as_deref().unwrap_or(""),
                    v.width,
                    v.height,
                    v.bit_depth,
                    v.chroma,
                    v.frames,
                    v.duration.as_secs_f64(),
                    v.color.primaries,
                    v.color.transfer,
                    v.color.matrix,
                    v.color.range,
                    v.audio
                        .as_ref()
                        .map(|a| format!(
                            "{} {} Hz {} ch {:.3} s",
                            a.codec,
                            a.sample_rate,
                            a.channels,
                            a.duration.as_secs_f64()
                        ))
                        .unwrap_or_else(|| "none".into())
                );
                let summary = serde_json::json!({
                    "preset": preset.id(),
                    "script": script.description,
                    "fps": args.fps.as_f64(),
                    "frames": r.frames,
                    "encoder": r.encoder.name,
                    "hardware_encoder": r.encoder.hardware,
                    "renderer": r.renderer,
                    "decode": r.decode,
                    "threads": r.threads,
                    "wall_seconds": wall.as_secs_f64(),
                    "speed": r.speed,
                    "cpu_seconds": cpu.as_secs_f64(),
                    "cpu_cores": cores,
                    "bytes": r.bytes,
                    "power_source": format!("{:?}", observation.source),
                    "stages": {
                        "decode": t.decode.as_secs_f64(),
                        "render": t.render.as_secs_f64(),
                        "audio": t.audio.as_secs_f64(),
                        "waiting_for_encoder": t.waiting_for_encoder.as_secs_f64(),
                        "encode": t.encode.as_secs_f64(),
                        "finish": t.finish.as_secs_f64(),
                        "validate": t.validate.as_secs_f64(),
                    },
                });
                let dir = repo_root().join("traces");
                let _ = std::fs::create_dir_all(&dir);
                let path = dir.join(format!("export-{name}.summary.json"));
                let _ = std::fs::write(
                    &path,
                    serde_json::to_string_pretty(&summary).unwrap_or_default(),
                );
                if !args.keep {
                    let _ = std::fs::remove_file(&out);
                }
            }
            Err(e) => {
                failures += 1;
                println!("  FAILED: {e}");
            }
        }
    }
    if failures > 0 {
        return Err(format!("{failures} export(s) failed"));
    }
    Ok(())
}

#[cfg(windows)]
fn spawn(job: ExportJob, ctx: ExportContext) -> ExportHandle {
    ExportHandle::spawn(job, ctx, fc_export::d3d11::D3d11FrameRenderer::new)
}

#[cfg(not(windows))]
fn spawn(_job: ExportJob, _ctx: ExportContext) -> ExportHandle {
    eprintln!("framecut-export: no GPU renderer for this platform yet");
    std::process::exit(1);
}
