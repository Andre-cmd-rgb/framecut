//! Runs the `scrub` script: the engine and a sink without a window, driven by
//! [`crate::scrub::plan`] and [`crate::drags::plan`]. Never plays sound.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fc_color::ProfileRegistry;
use fc_core::{Rounding, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{DecodeControl, FrameTimes, ProviderRegistry};
use fc_playback::trace::{Fate, Interaction, SeekIntent};
use fc_playback::{Engine, EngineConfig, ProbeResolver, SourceResolver};
use fc_power::{PowerMonitor, PreviewCeiling, ProfileKind, UserOverride};
use fc_timeline::Sequence;

use crate::check::top_file;
use crate::drags::{self, DragRun, Place, Shape, Shown};
use crate::screen::{Drawn, Recorder, Screen, cpu_seconds};
use crate::script::Script;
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
/// machine shows as latency rather than as a missing picture. A keyframe every ten seconds of
/// 4K HEVC takes that long to decode through where nothing helps with it.
const PATIENCE: Duration = Duration::from_secs(40);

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

/// Cores busy since `t0`, when the process had used `cpu0`.
fn cores(cpu0: Option<f64>, t0: Instant) -> Option<f64> {
    let used = cpu_seconds()? - cpu0?;
    Some(used / t0.elapsed().as_secs_f64().max(1e-9))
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

/// The timeline to scrub: over the files given with `--file`, or the test media.
fn script_of(args: &Args, providers: &ProviderRegistry) -> Result<Script, String> {
    if args.files.is_empty() {
        let media = repo_root().join("media");
        return script::build("scrub", args.fps, args.seconds, &media, false);
    }
    let mut files = Vec::new();
    for path in &args.files {
        let failed = |e: String| format!("{}: {e}", path.display());
        let desc = providers.probe(path).map_err(|e| failed(e.to_string()))?;
        let (video, _) = desc.video().ok_or_else(|| failed("no video".into()))?;
        let length = video.duration.or(desc.duration);
        files.push((
            path.clone(),
            length.ok_or_else(|| failed("no length".into()))?,
        ));
    }
    script::over_files(&files, args.fps, args.seconds)
}

/// Where pictures belong on the timeline, told from the files' own picture times.
struct Places<'a> {
    seq: &'a Sequence,
    /// The first frame of each shot.
    starts: &'a [i64],
    resolver: &'a dyn SourceResolver,
    preview: PreviewCeiling,
    providers: &'a ProviderRegistry,
    times: HashMap<PathBuf, FrameTimes>,
}

impl Places<'_> {
    fn playhead(&self, index: i64) -> Place {
        Place {
            shot: self
                .starts
                .partition_point(|s| *s <= index)
                .saturating_sub(1),
            time: self.seq.frame_rate().time_of_frame(index),
        }
    }

    /// The file under frame `index` and the media time it is asked for there.
    fn wanted(&self, index: i64) -> Option<(fc_playback::ResolvedSource, Time)> {
        let (media, source_time) = top_file(self.seq, index)?;
        let source = self.resolver.preview(media, self.preview)?;
        let at = source.start + source_time;
        let wanted = source.rounded.as_ref().map_or(at, |r| r.time_for(at));
        Some((source, wanted))
    }

    /// Where a picture drawn for frame `index` belongs: as far from it as its presentation
    /// time is from the one wanted there (shots play at normal speed).
    fn of(&self, index: i64, pts: Time) -> Option<Place> {
        let (_, wanted) = self.wanted(index)?;
        let mut place = self.playhead(index);
        place.time += pts - wanted;
        Some(place)
    }

    fn drawn(&self, d: &Drawn) -> Option<Place> {
        self.of(d.index, d.pts?)
    }

    /// The exact picture for frame `index`: the last one of the file at or before the time
    /// wanted.
    fn exact(&mut self, index: i64) -> Result<Exact, String> {
        let (source, wanted) = self.wanted(index).ok_or("no file under the playhead")?;
        if !self.times.contains_key(&source.path) {
            let times = self
                .providers
                .frame_times(&source.path, source.stream, &DecodeControl::none())
                .map_err(|e| format!("{}: {e}", source.path.display()))?;
            self.times.insert(source.path.clone(), times);
        }
        let times = &self.times[&source.path];
        let (mut lo, mut hi) = (0, times.len());
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if times.time(mid) <= wanted {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let pts = times.time(lo);
        Ok(Exact {
            place: (self.of(index, pts)).ok_or("no file under the playhead")?,
            path: source.path,
            pts,
        })
    }

    /// Whether `d` drew that very picture, for whatever frame: the same one isn't drawn again.
    fn drew(&self, d: &Drawn, exact: &Exact) -> bool {
        let file = self.wanted(d.index).map(|(source, _)| source.path);
        d.pts == Some(exact.pts) && file.as_ref() == Some(&exact.path)
    }
}

/// The picture a drag should end with: where it belongs, and which one of its file it is.
struct Exact {
    place: Place,
    path: PathBuf,
    pts: Time,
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
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(FfmpegProvider::new()));
    let script = script_of(args, &providers)?;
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
    let screen = Screen::open(args.size)?;
    let recorder = Recorder::new(screen.sink.clone());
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
    let engine = Engine::new(recorder.clone(), providers.clone(), profile, config);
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
        |id: u64| engine.interaction(id).is_some_and(|i| finished(&i)) || screen.held().is_err();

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
    let mut plan = scrub::plan(frames, &starts, script.media.len(), rate, args.seed);
    if args.drags_only {
        plan.isolated.clear();
        plan.gestures.clear();
    }
    let at = |index: i64| rate.time_of_frame(index);

    let t_start = Instant::now();
    engine.set_timeline(seq.clone(), resolver.clone());
    if !shows.wait(Duration::from_secs(10), || *shows.count.lock().unwrap() > 0) {
        screen.held()?;
        return Err("the first picture never came".into());
    }
    engine.reset_interactions();

    // Cold: every file once.
    let mut cold = Vec::new();
    for &f in &plan.cold {
        let id = request(&engine, at(f), None);
        shows.wait(PATIENCE, || done(id));
        screen.held()?;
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
        screen.held()?;
        isolated.push(SeekRun { id });
        std::thread::sleep(Duration::from_millis(40));
    }
    let cpu_cores_isolated = cores(cpu0, t0);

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
        screen.held()?;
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
    let cpu_cores_gestures = cores(cpu0, t0);
    let records = engine.interactions();

    // Long drags, judged by what the sink was given.
    let mut places = Places {
        seq: &seq,
        starts: &starts,
        resolver: &*resolver,
        preview: profile.preview,
        providers: &providers,
        times: HashMap::new(),
    };
    let mut on_screen = recorder.take().pop();
    let mut drag_runs = Vec::new();
    let mut drag_lines = String::new();
    for d in &drags::plan(frames, rate, args.seed) {
        let press = d.shape == Shape::Press;
        if !press {
            let id = request(&engine, at(d.start), None);
            shows.wait(PATIENCE, || done(id));
            screen.held()?;
            std::thread::sleep(Duration::from_millis(150));
            on_screen = recorder.take().pop().or(on_screen);
        }
        engine.reset_interactions();
        let cpu0 = cpu_seconds();
        let begin = Instant::now();
        let ms = |at: Instant| at.saturating_duration_since(begin).as_secs_f64() * 1000.0;
        let tick = |k: usize| begin + Duration::from_secs(1) * k as u32 / drags::HZ;
        let mut moves = vec![(0.0, places.playhead(d.start))];
        let mut last = d.start;
        if press {
            request(&engine, at(d.start), None);
        }
        for (k, target) in d.ticks.iter().enumerate() {
            sleep_until(tick(k));
            if let Some(f) = *target {
                moves.push((ms(Instant::now()), places.playhead(f)));
                request(&engine, at(f), drag);
                last = f;
            }
        }
        sleep_until(tick(d.ticks.len()));
        let release_ms = ms(Instant::now());
        let id = request(&engine, at(last), drag.map(|_| SeekIntent::Settle));
        shows.wait(PATIENCE, || done(id));
        screen.held()?;
        let (cpu1, wall_s) = (cpu_seconds(), begin.elapsed().as_secs_f64());
        // Anything shown late would show here: a stale picture after the final one.
        std::thread::sleep(Duration::from_millis(150));
        let mut drawn = recorder.take();
        let exact = places.exact(last)?;
        let requests = engine.interactions();
        let decoded = requests.iter().map(|i| u64::from(i.frames)).sum();
        let shown: Vec<Shown> = drawn
            .iter()
            .map(|d| Shown {
                at_ms: ms(d.at),
                picture: places.drawn(d),
                exact: places.drew(d, &exact),
            })
            .collect();
        let before = on_screen;
        let run = DragRun {
            shape: d.shape,
            moves,
            release_ms,
            before: before.as_ref().and_then(|d| places.drawn(d)),
            before_exact: before.as_ref().is_some_and(|d| places.drew(d, &exact)),
            shown,
            exact: exact.place,
            decoded,
            cpu_s: cpu0.zip(cpu1).map(|(a, b)| b - a),
            wall_s,
        };
        drag_lines += &format!("{}\n", drags::trace_line(&run, &requests));
        drag_runs.push(run);
        on_screen = drawn.pop().or(before);
    }
    let assessment = scrub::assess(&records, &cold, &isolated, &gestures);
    let report = ScrubReport {
        label: args.label.clone(),
        script: if args.originals {
            format!("{}, originals", script.description)
        } else {
            script.description.clone()
        },
        fps: args.fps.as_f64(),
        adapter: screen.adapter.clone(),
        profile: match profile.kind {
            ProfileKind::Battery => "battery".into(),
            ProfileKind::PluggedIn => "plugged-in".into(),
        },
        power_source: format!("{:?}", observation.source),
        seed: args.seed,
        mode: if args.seek_only { "seek" } else { "scrub" }.into(),
        cpu_cores_isolated,
        cpu_cores_gestures,
        wall_seconds: t_start.elapsed().as_secs_f64(),
        assessment,
        drags: drags::report(&drag_runs),
    };
    drop(engine);
    print_report(&report);
    let dir = root.join("traces");
    let _ = std::fs::create_dir_all(&dir);
    let summary = dir.join(format!("{}.scrub.json", report.label));
    let trace = dir.join(format!("{}.interactions.jsonl", report.label));
    let drags = dir.join(format!("{}.drags.jsonl", report.label));
    let json = serde_json::to_string_pretty(&report).unwrap_or_default();
    for (path, text) in [(&summary, json), (&drags, drag_lines)] {
        match std::fs::write(path, text) {
            Ok(()) => eprintln!("saved {}", path.display()),
            Err(e) => eprintln!("could not save {}: {e}", path.display()),
        }
    }
    match fc_playback::trace::write_interactions(&records, &trace) {
        Ok(()) => eprintln!("saved {}", trace.display()),
        Err(e) => eprintln!("could not save {}: {e}", trace.display()),
    }
    let mut failures = report.assessment.failures.clone();
    failures.extend(report.drags.failures.iter().cloned());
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
    if a.isolated.seeks > 0 {
        print_requests(r, &seeks, &lat);
    }
    let drag = |name: &str, s: &drags::DragStats| {
        eprintln!(
            "{name}: first new {} | {:.1} new/s, longest wait p50 {:.0} p95 {:.0} ms | {:.2} s from the playhead ({:.2} s when new, {:.2} s with other shots), other shot {:.0}%, {} steps back | release->exact {}, {} wrong | {:.1} decoded/request, {:.2} cores",
            lat(&s.first_new),
            s.new_per_second,
            s.longest_wait.p50_ms,
            s.longest_wait.p95_ms,
            s.behind_s,
            s.distance_s,
            s.away_s,
            s.other_shot * 100.0,
            s.steps_back,
            lat(&s.release_to_exact),
            s.wrong,
            s.decoded_per_request,
            s.cpu_cores
        )
    };
    let d = &r.drags;
    drag("drags", &d.all);
    drag("  slow (to 2x)", &d.slow);
    drag("  medium (4x, 8x)", &d.medium);
    drag("  fast (16x to 64x)", &d.fast);
    drag("  stop and go", &d.stop_and_go);
    drag("  reversals", &d.reversals);
    drag("  homing in", &d.homing);
    drag("  press and drag", &d.press);
    eprintln!("{:.0} s in all", r.wall_seconds);
}

/// The isolated seeks and short gestures.
fn print_requests(
    r: &ScrubReport,
    seeks: &dyn Fn(&str, &scrub::SeekStats),
    lat: &dyn Fn(&scrub::Latency) -> String,
) {
    let a = &r.assessment;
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
    let cores = |c: Option<f64>| c.map_or("unknown".into(), |c| format!("{c:.3} cores"));
    eprintln!(
        "cpu: {} during isolated seeks, {} during gestures",
        cores(r.cpu_cores_isolated),
        cores(r.cpu_cores_gestures)
    );
}
