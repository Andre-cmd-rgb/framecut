//! The Windows run of the `scrub` script: the offscreen Direct3D 11 sink and the engine,
//! driven by [`crate::scrub::plan`]. Never opens a window or plays sound.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fc_color::ProfileRegistry;
use fc_core::{Rounding, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_gpu_d3d11::{AdapterPreference, D3d11Device, OffscreenSink};
use fc_media::ProviderRegistry;
use fc_playback::trace::{Fate, Interaction, SeekIntent};
use fc_playback::{Engine, EngineConfig, ProbeResolver, SourceResolver, VideoSink};
use fc_power::{PowerMonitor, ProfileKind, UserOverride};

use crate::run::{cpu_seconds, device_held};
use crate::scrub::{self, GestureRun, ScrubReport, SeekRun};
use crate::{Args, repo_root, script};

/// Bumped on every position report (after every picture the engine shows), so the run waits
/// for pictures without polling.
#[derive(Default)]
struct Shows {
    count: Mutex<u64>,
    cv: Condvar,
}

impl Shows {
    fn bump(&self) {
        *self.count.lock().unwrap() += 1;
        self.cv.notify_all();
    }

    /// Waits until `done` holds, checking again after each picture, for at most `limit`.
    fn wait(&self, limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        let mut seen = *self.count.lock().unwrap();
        loop {
            if done() {
                return true;
            }
            let mut c = self.count.lock().unwrap();
            while *c == seen {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    drop(c);
                    return done();
                }
                c = self.cv.wait_timeout(c, left).unwrap().0;
            }
            seen = *c;
        }
    }
}

/// How long the run waits for a picture before calling it missing: long, so a stall of the
/// machine shows as latency rather than as a missing picture.
const PATIENCE: Duration = Duration::from_secs(10);

/// Resolves every preview to the original file (`--originals`): scrubbing the camera files
/// themselves, with their long decodes and groups of pictures, instead of proxies.
#[derive(Debug)]
struct Originals(Arc<dyn SourceResolver>);

impl SourceResolver for Originals {
    fn preview(
        &self,
        media: fc_core::MediaId,
        _: fc_power::PreviewCeiling,
    ) -> Option<fc_playback::ResolvedSource> {
        self.0.original(media)
    }
    fn original(&self, media: fc_core::MediaId) -> Option<fc_playback::ResolvedSource> {
        self.0.original(media)
    }
    fn name(&self, media: fc_core::MediaId) -> Option<String> {
        self.0.name(media)
    }
    fn unsupported_color(&self, media: fc_core::MediaId) -> Option<String> {
        self.0.unsupported_color(media)
    }
    fn audio(&self, media: fc_core::MediaId, _: bool) -> Option<fc_playback::AudioSource> {
        self.0.audio(media, true)
    }
}

fn sleep_until(at: Instant) {
    let now = Instant::now();
    if at > now {
        std::thread::sleep(at - now);
    }
}

fn finished(i: &Interaction) -> bool {
    i.shown_ms.is_some() || i.fate == Fate::Failed
}

/// Sends one request and returns its id: an exact seek, or a scrub with `intent`.
fn request(engine: &Engine, t: Time, intent: Option<SeekIntent>) -> u64 {
    match intent {
        Some(intent) => engine.scrub(t, intent),
        None => engine.seek(t),
    }
    engine.last_interaction().map_or(0, |i| i.id)
}

/// Runs the scrub script and returns the exit code.
pub fn run(args: &Args) -> i32 {
    match run_inner(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("framecut-bench: {e}");
            1
        }
    }
}

fn run_inner(args: &Args) -> Result<i32, String> {
    // Calibrate the CPU counter before measuring.
    cpu_seconds();
    let root = repo_root();
    let script = script::build("scrub", args.fps, args.seconds, &root.join("media"), false)?;
    eprintln!("script: {}", script.description);
    let monitor: Arc<dyn PowerMonitor> = Arc::from(fc_platform::power_monitor());
    let observation = monitor.observe();
    let user = match args.profile.as_str() {
        "battery" => UserOverride::AlwaysBattery,
        "plugged" => UserOverride::AlwaysPluggedIn,
        _ => UserOverride::Automatic,
    };
    let profile = fc_power::decide(&observation, user, fc_platform::machine_info());
    eprintln!(
        "power: {:?}, profile {:?}",
        observation.source, profile.kind
    );
    let device = D3d11Device::new(AdapterPreference::MinimumPower)
        .map_err(|e| format!("Direct3D 11: {e}"))?;
    let sink: Arc<dyn VideoSink> =
        OffscreenSink::new(device.clone(), args.size).map_err(|e| e.to_string())?;
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(FfmpegProvider::new()));
    let mut resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    for (id, path) in &script.media {
        resolver.insert(*id, path);
    }
    let resolver: Arc<dyn SourceResolver> = if args.originals {
        Arc::new(Originals(Arc::new(resolver)))
    } else {
        Arc::new(resolver)
    };
    let config = EngineConfig {
        audio: false,
        ..EngineConfig::default()
    };
    let engine = Engine::new(sink, providers, profile, config);
    let shows = Arc::new(Shows::default());
    {
        let shows = shows.clone();
        engine.on_position(move |_, _| shows.bump());
    }
    // Without a device no picture comes: the waits end at once, and the run after them.
    {
        let shows = shows.clone();
        engine.on_device_loss(move |_| shows.bump());
    }
    let done =
        |id: u64| engine.interaction(id).is_some_and(|i| finished(&i)) || device.lost().is_some();

    let seq = Arc::new(
        script
            .project
            .sequence(script.sequence)
            .ok_or("no sequence")?
            .clone(),
    );
    let rate = seq.frame_rate();
    let frames = rate.frame_at(seq.duration(), Rounding::Up);
    let starts: Vec<i64> = seq
        .tracks_of(fc_timeline::TrackKind::Video)
        .next()
        .map(|t| {
            t.clips()
                .iter()
                .map(|c| rate.frame_at(c.timeline_start, Rounding::Nearest))
                .collect()
        })
        .unwrap_or_default();
    let plan = scrub::plan(frames, &starts, script::CLIPS.len(), rate, args.seed);
    let at = |index: i64| rate.time_of_frame(index);

    let t_start = Instant::now();
    engine.set_timeline(seq.clone(), resolver.clone());
    if !shows.wait(Duration::from_secs(10), || *shows.count.lock().unwrap() > 0) {
        device_held(&device)?;
        return Err("the first picture never came".into());
    }
    engine.reset_interactions();

    // Cold: every file once.
    let mut cold = Vec::new();
    for &f in &plan.cold {
        let id = request(&engine, at(f), None);
        shows.wait(PATIENCE, || done(id));
        device_held(&device)?;
        cold.push(SeekRun { id });
        std::thread::sleep(Duration::from_millis(50));
    }

    // Isolated exact seeks, each waited for.
    let mut isolated = Vec::new();
    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    for &f in &plan.isolated {
        let id = request(&engine, at(f), None);
        shows.wait(PATIENCE, || done(id));
        device_held(&device)?;
        isolated.push(SeekRun { id });
        std::thread::sleep(Duration::from_millis(40));
    }
    let (isolated_cpu, isolated_wall) = (cpu_seconds() - cpu0, t0.elapsed().as_secs_f64());

    // Gestures: drags (or, with --seek-only, exact seeks as the app sent before scrub
    // intents).
    let drag = (!args.seek_only).then_some(SeekIntent::Dragging);
    let mut gestures = Vec::new();
    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    for g in &plan.gestures {
        let interval = Duration::from_secs_f64(1.0 / f64::from(g.hz));
        let begin = Instant::now();
        let mut first_id = 0;
        let mut last_move_id = 0;
        for (k, &f) in g.targets.iter().enumerate() {
            sleep_until(begin + interval * k as u32);
            last_move_id = request(&engine, at(f), drag);
            if k == 0 {
                first_id = last_move_id;
            }
        }
        // The release, one input interval after the last move.
        sleep_until(begin + interval * g.targets.len() as u32);
        let final_index = *g.targets.last().unwrap_or(&0);
        let last_id = match drag {
            Some(_) => request(&engine, at(final_index), Some(SeekIntent::Settle)),
            None => last_move_id,
        };
        let release_ms = engine
            .interaction(last_move_id)
            .map_or(0.0, |i| i.submit_ms + interval.as_secs_f64() * 1000.0);
        shows.wait(PATIENCE, || done(last_id));
        device_held(&device)?;
        // Anything shown late would show here: a stale picture after the final one.
        std::thread::sleep(Duration::from_millis(120));
        gestures.push(GestureRun {
            kind: g.kind,
            hz: g.hz,
            first_id,
            last_move_id,
            last_id,
            final_index,
            release_ms,
        });
        std::thread::sleep(Duration::from_millis(60));
    }
    let (gesture_cpu, gesture_wall) = (cpu_seconds() - cpu0, t0.elapsed().as_secs_f64());

    let records = engine.interactions();
    let assessment = scrub::assess(&records, &cold, &isolated, &gestures);
    let report = ScrubReport {
        label: args.label.clone(),
        script: if args.originals {
            format!("{}, originals", script.description)
        } else {
            script.description.clone()
        },
        fps: args.fps.as_f64(),
        adapter: device.adapter_name().to_string(),
        profile: match profile.kind {
            ProfileKind::Battery => "battery".into(),
            ProfileKind::PluggedIn => "plugged-in".into(),
        },
        power_source: format!("{:?}", observation.source),
        seed: args.seed,
        mode: if args.seek_only { "seek" } else { "scrub" }.into(),
        cpu_cores_isolated: isolated_cpu / isolated_wall.max(1e-9),
        cpu_cores_gestures: gesture_cpu / gesture_wall.max(1e-9),
        wall_seconds: t_start.elapsed().as_secs_f64(),
        assessment,
    };
    drop(engine);
    print_report(&report);
    let dir = root.join("traces");
    let _ = std::fs::create_dir_all(&dir);
    let summary = dir.join(format!("{}.scrub.json", report.label));
    let trace = dir.join(format!("{}.interactions.jsonl", report.label));
    match std::fs::write(
        &summary,
        serde_json::to_string_pretty(&report).unwrap_or_default(),
    ) {
        Ok(()) => eprintln!("saved {}", summary.display()),
        Err(e) => eprintln!("could not save {}: {e}", summary.display()),
    }
    match fc_playback::trace::write_interactions(&records, &trace) {
        Ok(()) => eprintln!("saved {}", trace.display()),
        Err(e) => eprintln!("could not save {}: {e}", trace.display()),
    }
    let failures = &report.assessment.failures;
    if failures.is_empty() {
        Ok(0)
    } else {
        eprintln!(
            "FAILED: {} problems:\n  {}",
            failures.len(),
            failures
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n  ")
        );
        Ok(2)
    }
}

fn print_report(r: &ScrubReport) {
    let a = &r.assessment;
    let lat = |l: &scrub::Latency| {
        format!(
            "p50 {:.1} p95 {:.1} max {:.1} ms (n {})",
            l.p50_ms, l.p95_ms, l.max_ms, l.n
        )
    };
    let seeks = |name: &str, s: &scrub::SeekStats| {
        eprintln!(
            "{name}: {} | {:.1} frames/seek ({:.1} hidden), {:.1} packets, {:.2} decoder seeks, {} opens, {} missing, {} inexact",
            lat(&s.latency),
            s.frames_per_seek,
            s.hidden_per_seek,
            s.packets_per_seek,
            s.decoder_seeks_per_seek,
            s.decoder_opens,
            s.missing,
            s.inexact
        )
    };
    seeks("cold seeks", &a.cold);
    seeks("isolated exact seeks", &a.isolated);
    let release = |name: &str, s: &scrub::ReleaseStats| {
        eprintln!(
            "{name}: release->exact {} | last move->exact p50 {:.1} p95 {:.1} | previews {:.1}/s, longest wait p50 {:.0} p95 {:.0} ms | {} missing, {} wrong",
            lat(&s.release_to_exact),
            s.last_move_to_exact.p50_ms,
            s.last_move_to_exact.p95_ms,
            s.preview_fps,
            s.preview_gap.p50_ms,
            s.preview_gap.p95_ms,
            s.missing,
            s.wrong
        )
    };
    release("gestures", &a.release);
    release("  30 Hz", &a.release_30hz);
    release("  60 Hz", &a.release_60hz);
    for (k, s) in &a.release_by_kind {
        release(&format!("  {k:?}"), s);
    }
    let q = &a.gesture_requests;
    eprintln!(
        "gesture requests ({}): {} | shown {}, previews {}, replaced {}, discarded {}, cancelled {}, failed {}, pending {} | {:.1} frames/request ({:.1} hidden)",
        r.mode,
        q.requests,
        q.shown,
        q.previews,
        q.replaced,
        q.discarded,
        q.cancelled,
        q.failed,
        q.pending,
        q.frames_per_request,
        q.hidden_per_request
    );
    eprintln!(
        "cpu: {:.3} cores during isolated seeks, {:.3} during gestures; {:.0} s in all",
        r.cpu_cores_isolated, r.cpu_cores_gestures, r.wall_seconds
    );
}
