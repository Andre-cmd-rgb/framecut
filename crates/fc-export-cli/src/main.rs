//! `framecut-export`: exports a scripted test timeline from the original test media, with no
//! window and no sound, and reports speed, CPU use and what the written file contains.
//!
//! ```text
//! framecut-export [--script single:C075|cuts] [--seconds 10] [--fps 24|25|30|60|23.976|29.97|59.94]
//!                 [--preset all|master-4k-hevc10|share-1080p-h264|master-4k-prores-hq]
//!                 [--profile auto|battery|plugged] [--exclude ENCODER,...] [--lut FILE.cube]
//!                 [--decode-threads N] [--encode-threads N] [--encoder-options KEY=VALUE,...]
//!                 [--renderer gpu|cpu]
//!                 [--out DIR] [--keep] [--list]
//! ```
//!
//! `--list` only prints which presets this machine can export and with which encoder.
//! Files go to `--out` (default: `framecut-export` in the system temp folder) and are deleted
//! after the report unless `--keep` is given.
//!
//! `--renderer cpu` draws the pictures on the CPU, the way the GPU's shaders do: slow, exact,
//! and the only choice where Framecut has no GPU renderer yet (it is the default there).
//!
//! The test media is read from `media/` of the repository, and summaries go to its `traces/`:
//! `FRAMECUT_REPO` if set, else the source tree this was built from, else the current folder.
//!
//! For measurements: `--decode-threads` and `--encode-threads` replace the split of the
//! profile's thread budget (with one of them, the other side gets the rest), and
//! `--encoder-options` passes extra options to the video encoder by FFmpeg's names (for
//! example `quality=balanced,preanalysis=0,async_depth=8` for AMD's encoders) by setting
//! `FRAMECUT_ENCODER_OPTIONS`, which can also be set directly; options the encoder ignores
//! are reported as warnings.
//!
//! Every export writes a summary to `traces/export/<run id>-<preset>-<script>.summary.json`
//! (the run id is the UTC start time and the process id, so runs never overwrite each other)
//! and copies it to `traces/export-<preset>-<script>.summary.json`, the latest of its kind.
//! A summary records the revision (git commit, `-dirty` with uncommitted changes, or the
//! crate version without git), power source and profile, thread split, source files, LUT,
//! encoder and its settings, totals and per-frame times of every stage, and both
//! end-to-end and steady-state speed.

mod script;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fc_color::ProfileRegistry;
use fc_core::FrameRate;
use fc_export::{
    CpuFrameRenderer, ExportContext, ExportEvent, ExportFiles, ExportHandle, ExportJob,
    ExportThreads, Preset, available_presets, export_threads, suggests_queueing,
};
use fc_ffmpeg::{DamagedAudio, ENCODER_OPTIONS_ENV, FfmpegProvider, encoder_options_from_env};
use fc_media::ProviderRegistry;
use fc_playback::ProbeResolver;
use fc_playback::grade::GradeParams;
use fc_power::{ProfileKind, UserOverride};

/// What draws the pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Renderer {
    Gpu,
    Cpu,
}

impl Renderer {
    /// The GPU where there is a renderer for it.
    const DEFAULT: Renderer = if cfg!(windows) {
        Renderer::Gpu
    } else {
        Renderer::Cpu
    };
}

#[derive(Debug)]
struct Args {
    script: String,
    seconds: f64,
    fps: FrameRate,
    presets: Vec<Preset>,
    profile: String,
    exclude: Vec<String>,
    lut: Option<PathBuf>,
    decode_threads: Option<u16>,
    encode_threads: Option<u16>,
    encoder_options: Option<String>,
    renderer: Renderer,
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
        decode_threads: None,
        encode_threads: None,
        encoder_options: None,
        renderer: Renderer::DEFAULT,
        out: std::env::temp_dir().join("framecut-export"),
        keep: false,
        list: false,
    };
    let threads = |k: &str, v: String| -> Result<Option<u16>, String> {
        match v.parse::<u16>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!("{k} needs a number of threads, not {v}")),
        }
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
            "--decode-threads" => a.decode_threads = threads(&k, v()?)?,
            "--encode-threads" => a.encode_threads = threads(&k, v()?)?,
            "--encoder-options" => a.encoder_options = Some(v()?),
            "--renderer" => {
                a.renderer = match v()?.as_str() {
                    "gpu" => Renderer::Gpu,
                    "cpu" => Renderer::Cpu,
                    other => return Err(format!("unknown --renderer {other} (use gpu or cpu)")),
                }
            }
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

/// The repository: `FRAMECUT_REPO` if set; else the source tree this was built from, when it
/// exists here; else the current directory. Builds from GitHub
/// (`scripts/remote.sh --artifact release`) run from this checkout's root.
fn repo_root() -> PathBuf {
    root_from(
        std::env::var_os("FRAMECUT_REPO").map(PathBuf::from),
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
        std::env::current_dir().ok(),
    )
}

fn root_from(set: Option<PathBuf>, built: &Path, current: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = set {
        return dir;
    }
    if built.join("Cargo.toml").is_file() {
        return built.to_path_buf();
    }
    current.unwrap_or_else(|| built.to_path_buf())
}

/// UTC date and time of `t` as `YYYYMMDDTHHMMSSZ`.
fn utc_stamp(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// The checkout's revision: the commit, with `-dirty` when tracked files have uncommitted
/// changes, or the crate version when git can't tell.
fn revision() -> String {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo_root())
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    match git(&["rev-parse", "--short=12", "HEAD"]) {
        Some(rev) if !rev.is_empty() => {
            let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                .is_some_and(|s| !s.is_empty());
            format!("{rev}{}", if dirty { "-dirty" } else { "" })
        }
        _ => format!("fc-export-cli {}", env!("CARGO_PKG_VERSION")),
    }
}

/// The platform adapter's file operations for exports: a held temporary file, renames that
/// move only that file and replace only when asked, files compared by identity, and leftovers
/// removed only while nobody uses them.
const PLATFORM_FILES: ExportFiles = ExportFiles {
    create_held: fc_platform::create_held,
    release: fc_platform::release_hold,
    rename: fc_platform::rename_checked,
    same_file: |a, b| Ok(fc_platform::FileId::of_path(a)? == fc_platform::FileId::of_path(b)?),
    remove_unused: fc_platform::remove_unused,
    maker: fc_platform::user_on_machine,
    free_space: fc_platform::free_space,
    largest_file: fc_platform::largest_file,
};

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// Milliseconds per frame.
fn per_frame(d: Duration, frames: u64) -> f64 {
    d.as_secs_f64() * 1000.0 / frames.max(1) as f64
}

fn main() {
    if let Err(e) = run() {
        eprintln!("framecut-export: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if let Some(options) = &args.encoder_options {
        // SAFETY: nothing else runs yet: no thread has started and no FFmpeg code has run.
        unsafe { std::env::set_var(ENCODER_OPTIONS_ENV, options) };
    }
    let (extra_options, _) = encoder_options_from_env();
    let started_at = SystemTime::now();
    let run_id = format!("{}-{:x}", utc_stamp(started_at), std::process::id());
    let revision = revision();
    println!("run {run_id}, revision {revision}");
    let mut providers = ProviderRegistry::new();
    // An export must not skip sound it can't decode: it fails instead.
    providers.register(Arc::new(
        FfmpegProvider::new().with_damaged_audio(DamagedAudio::Fail),
    ));

    let observation = fc_platform::power_monitor().observe();
    let user = match args.profile.as_str() {
        "battery" => UserOverride::AlwaysBattery,
        "plugged" => UserOverride::AlwaysPluggedIn,
        "auto" => UserOverride::Automatic,
        other => return Err(format!("unknown --profile {other}")),
    };
    let profile = fc_power::decide(&observation, user, fc_platform::machine_info());
    let budget = export_threads(&profile);
    // Set by hand: one side given, the other gets the rest of the budget.
    let threads = match (args.decode_threads, args.encode_threads) {
        (None, None) => None,
        (d, e) => {
            let decode = d.unwrap_or_else(|| budget.saturating_sub(e.unwrap_or(0)).max(1));
            let encode = e.unwrap_or_else(|| budget.saturating_sub(decode).max(1));
            Some(ExportThreads { decode, encode })
        }
    };
    println!(
        "power: {:?}, profile {}, export threads {budget} ({}){}",
        observation.source,
        match profile.kind {
            ProfileKind::Battery => "battery",
            ProfileKind::PluggedIn => "plugged in",
        },
        match threads {
            Some(t) => format!("set by hand: {} decode, {} encode", t.decode, t.encode),
            None => "shared by what each export decodes and encodes in software".into(),
        },
        if suggests_queueing(&profile) {
            " (the app would offer to queue until plugged in)"
        } else {
            ""
        }
    );
    if !extra_options.is_empty() {
        println!("extra encoder options: {extra_options:?}");
    }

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
        files: PLATFORM_FILES,
        profile,
        excluded_encoders: args.exclude.clone(),
        share: Default::default(),
        threads,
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
        // Every file the run reads: the sources (whichever clips the script used) and the LUT.
        job.protected = script
            .media
            .iter()
            .map(|(_, p)| p.clone())
            .chain(args.lut.clone())
            .collect();
        println!("\n{} -> {}", preset.label(), out.display());
        let (cpu0, wall0) = (cpu_time(), Instant::now());
        let handle = spawn(job, ctx.clone(), args.renderer);
        let mut next_print = Instant::now();
        for e in handle.events().iter() {
            match e {
                ExportEvent::Started {
                    frames,
                    encoder,
                    pixel_format,
                    ..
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
                    let left = p.remaining.map(|d| format!(", {:.0} s left", secs(d)));
                    eprintln!(
                        "  {}/{} frames, {:.2}x real time{}",
                        p.frames_done,
                        p.frames_total,
                        p.speed,
                        left.unwrap_or_default()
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
                    "  threads: {} decode, {} encode",
                    r.threads.decode, r.threads.encode
                );
                if !r.encoder_options.is_empty() {
                    let o: Vec<String> = r
                        .encoder_options
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect();
                    println!("  encoder options: {}", o.join(" "));
                }
                for w in &r.warnings {
                    println!("  WARNING: {w}");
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
                let w = &t.writer;
                let n = r.frames;
                println!(
                    "  speed: {:.2}x end to end, {} steady; startup {:.2} s",
                    r.speed,
                    r.steady_speed
                        .map_or("n/a".to_string(), |s| format!("{s:.2}x")),
                    secs(t.startup)
                );
                println!(
                    "  export thread, ms/frame: decode wait {:.1}, render {:.1}, readback {:.1}, audio {:.1}, waiting for encoder {:.1}",
                    per_frame(t.decode, n),
                    per_frame(t.render, n),
                    per_frame(t.readback, n),
                    per_frame(t.audio, n),
                    per_frame(t.waiting_for_encoder, n),
                );
                println!(
                    "  encode thread, ms/frame: {:.1} busy = prepare {:.1} + convert {:.1} + submit {:.1} + drain {:.1} + mux {:.1} + audio {:.1}",
                    per_frame(t.encode, n),
                    per_frame(w.prepare, n),
                    per_frame(w.convert, n),
                    per_frame(w.submit, n),
                    per_frame(w.drain, n),
                    per_frame(w.mux, n),
                    per_frame(w.audio, n),
                );
                println!(
                    "  finish {:.2} s, validate {:.2} s",
                    secs(t.finish),
                    secs(t.validate)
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
                let spec = preset.writer_spec(args.fps);
                let stages = |f: fn(Duration, u64) -> f64| {
                    serde_json::json!({
                        "decode_wait": f(t.decode, n),
                        "render": f(t.render, n),
                        "readback": f(t.readback, n),
                        "audio_mix": f(t.audio, n),
                        "waiting_for_encoder": f(t.waiting_for_encoder, n),
                        "encode_thread": f(t.encode, n),
                        "prepare": f(w.prepare, n),
                        "convert": f(w.convert, n),
                        "encoder_submit": f(w.submit, n),
                        "encoder_drain": f(w.drain, n),
                        "mux": f(w.mux, n),
                        "audio_encode": f(w.audio, n),
                    })
                };
                let summary = serde_json::json!({
                    "run_id": run_id,
                    "started_utc": utc_stamp(started_at),
                    "revision": revision,
                    "tool": format!("fc-export-cli {}", env!("CARGO_PKG_VERSION")),
                    "preset": preset.id(),
                    "script": args.script,
                    "script_description": script.description,
                    "sources": script.sources.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "lut": args.lut.as_ref().map(|p| p.display().to_string()),
                    "fps": args.fps.as_f64(),
                    "resolution": [spec.video.width, spec.video.height],
                    "frames": n,
                    "power": {
                        "source": format!("{:?}", observation.source),
                        "battery_saver": observation.battery_saver,
                        "battery_percent": observation.battery_percent,
                        "requested_profile": args.profile,
                        "profile": format!("{:?}", profile.kind),
                        "export_threads": budget,
                        "decode_threads": r.threads.decode,
                        "encode_threads": r.threads.encode,
                        "threads_set_by_hand": threads.is_some(),
                    },
                    "encoder": {
                        "name": r.encoder.name,
                        "hardware": r.encoder.hardware,
                        "pixel_format": r.pixel_format,
                        "codec": spec.video.codec.to_string(),
                        "bit_depth": spec.video.bit_depth,
                        "chroma": format!("{:?}", spec.video.chroma),
                        "rate_control": format!("{:?}", spec.video.rate),
                        "keyframe_interval": spec.video.keyframe_interval,
                        "color": format!("{:?}", spec.video.color),
                        "audio": format!("{:?}", spec.audio),
                        "excluded": args.exclude,
                        "options": r.encoder_options.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
                        "extra_options": extra_options.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
                    },
                    "renderer": r.renderer,
                    "decode": r.decode,
                    "warnings": r.warnings,
                    "wall_seconds": secs(wall),
                    "speed": r.speed,
                    "steady_speed": r.steady_speed,
                    "startup_seconds": secs(t.startup),
                    "cpu_seconds": secs(cpu),
                    "cpu_cores": cores,
                    "bytes": r.bytes,
                    "stages_seconds": stages(|d, _| d.as_secs_f64()),
                    "stages_ms_per_frame": stages(per_frame),
                    "finish_seconds": secs(t.finish),
                    "validate_seconds": secs(t.validate),
                });
                let text = serde_json::to_string_pretty(&summary).unwrap_or_default();
                let traces = repo_root().join("traces");
                let runs = traces.join("export");
                let _ = std::fs::create_dir_all(&runs);
                let path = runs.join(format!("{run_id}-{name}.summary.json"));
                match std::fs::write(&path, &text) {
                    Ok(()) => println!("  summary: {}", path.display()),
                    Err(e) => println!("  summary not written: {}: {e}", path.display()),
                }
                // The latest run of this preset and script under a fixed name.
                let _ = std::fs::write(traces.join(format!("export-{name}.summary.json")), &text);
                if !args.keep {
                    let _ = std::fs::remove_file(&out);
                }
            }
            Err(e) => {
                failures += 1;
                // One line per problem when the check before the export refused it.
                println!("  FAILED: {}", e.to_string().replace('\n', "\n          "));
            }
        }
    }
    if failures > 0 {
        return Err(format!("{failures} export(s) failed"));
    }
    Ok(())
}

/// Exports on another thread with the chosen renderer.
fn spawn(job: ExportJob, ctx: ExportContext, renderer: Renderer) -> ExportHandle {
    match renderer {
        Renderer::Cpu => {
            let threads = export_threads(&ctx.profile);
            ExportHandle::spawn(job, ctx, move || Ok(CpuFrameRenderer::new(threads)))
        }
        #[cfg(windows)]
        Renderer::Gpu => ExportHandle::spawn(job, ctx, fc_export::d3d11::D3d11FrameRenderer::new),
        #[cfg(not(windows))]
        Renderer::Gpu => ExportHandle::spawn(job, ctx, || {
            Err::<CpuFrameRenderer, _>("there is no GPU renderer for this system yet".into())
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_is_found_wherever_this_was_built() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let elsewhere = Path::new("/built/on/another/machine");
        let current = || Some(PathBuf::from("current"));
        // Built elsewhere (its source folder isn't here): the current folder.
        assert_eq!(root_from(None, elsewhere, current()), Path::new("current"));
        assert_eq!(root_from(None, elsewhere, None), elsewhere);
        assert_eq!(root_from(None, &here, current()), here);
        let set = Some(PathBuf::from("set"));
        assert_eq!(root_from(set, &here, current()), Path::new("set"));
    }
}
