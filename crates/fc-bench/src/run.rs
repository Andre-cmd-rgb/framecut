//! The Windows run: a window, the Direct3D 11 viewer and the engine.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fc_color::ProfileRegistry;
use fc_ffmpeg::FfmpegProvider;
use fc_gpu_d3d11::{AdapterPreference, D3d11Device, OffscreenSink, Viewer};
use fc_media::{GpuDevice, ProviderRegistry};
use fc_playback::plan::{FramePlan, Target};
use fc_playback::{
    Engine, EngineConfig, PlaybackState, PreviewQuality, ProbeResolver, SinkError, SinkPresent,
    SourceResolver, VideoSink,
};
use fc_power::{GpuPreference, PowerMonitor, ProfileKind, UserOverride};
use fc_render::OutputEncoding;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcess;
#[cfg(target_arch = "x86_64")]
use windows::Win32::System::WindowsProgramming::QueryProcessCycleTime;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use fc_core::{FrameRate, Rounding, Time};

use crate::check::{self, Picture, Resolved, Shown};
use crate::energy::{EnergyReport, RailMeter};
use crate::{Args, RunReport, repo_root, script};

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_window(size: (u32, u32), title: &str) -> windows::core::Result<HWND> {
    // SAFETY: standard window class registration and creation on this thread.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("FramecutBench"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: size.0 as i32,
            bottom: size.1 as i32,
        };
        let _ = AdjustWindowRectEx(&mut rect, style, false, WINDOW_EX_STYLE(0));
        let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FramecutBench"),
            windows::core::PCWSTR(title.as_ptr()),
            style | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

/// Timestamp counter ticks per second, measured once against the monotonic clock.
#[cfg(target_arch = "x86_64")]
fn tsc_hz() -> f64 {
    static HZ: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *HZ.get_or_init(|| {
        // SAFETY: reading the timestamp counter, which every x86-64 processor has.
        let (c0, t0) = (unsafe { core::arch::x86_64::_rdtsc() }, Instant::now());
        std::thread::sleep(Duration::from_millis(200));
        let (c1, dt) = (
            // SAFETY: as above.
            unsafe { core::arch::x86_64::_rdtsc() },
            t0.elapsed().as_secs_f64(),
        );
        (c1 - c0) as f64 / dt
    })
}

/// Process CPU time from cycle counts. Unlike `GetProcessTimes`, which is charged per
/// 15.6 ms timer tick and misses short bursts, cycle counts are exact. They tick at the
/// timestamp counter's rate on x86-64.
#[cfg(target_arch = "x86_64")]
pub(crate) fn cpu_seconds() -> f64 {
    let mut cycles = 0u64;
    // SAFETY: plain out-parameter call on our own process.
    unsafe {
        let _ = QueryProcessCycleTime(GetCurrentProcess(), &mut cycles);
    }
    cycles as f64 / tsc_hz()
}

/// Process CPU time from `GetProcessTimes`: kernel plus user time, in 100 ns units. Coarser
/// than cycle counts (charged per timer tick), but needs no counter rate.
#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn cpu_seconds() -> f64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: plain out-parameter call on our own process.
    let _ = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    (ticks(kernel) + ticks(user)) as f64 * 1e-7
}

/// Battery samples taken while the run is measured, and the energy rail.
#[derive(Default)]
struct EnergyLog {
    start_mwh: Option<u32>,
    end_mwh: Option<u32>,
    rates: Vec<i32>,
    /// Joules and seconds on the rail while idle, then while playing.
    idle: Option<(f64, f64)>,
    playing: Option<(f64, f64)>,
}

/// Passes every call to the real sink and, while armed, notes which source frame (the topmost
/// file's) was on screen for each timeline frame, for the frame checks. One push into
/// preallocated room per frame.
///
/// The engine reports each frame's position right after drawing it (on the same present
/// thread, after the trace event), or after finding the same picture on screen and drawing
/// nothing. So the last picture drawn is what is on screen for the frame reported, and the
/// checks pair trace events and pictures by index, exactly.
struct RecordingSink {
    inner: Arc<dyn VideoSink>,
    rate: FrameRate,
    armed: AtomicBool,
    log: Mutex<ShownLog>,
}

#[derive(Default)]
struct ShownLog {
    /// The picture on screen, once there is one.
    on_screen: Option<Option<Picture>>,
    shown: Vec<Shown>,
}

impl RecordingSink {
    fn note(&self, picture: Option<Picture>) {
        self.log.lock().unwrap().on_screen = Some(picture);
    }

    /// The engine reported `due` after a frame (or a pause or stop, which don't count).
    fn presented(&self, due: Time, state: PlaybackState) {
        let mut log = self.log.lock().unwrap();
        let Some(picture) = log.on_screen else {
            return;
        };
        if state == PlaybackState::Playing && self.armed.load(Ordering::SeqCst) {
            let index = self.rate.frame_at(due, Rounding::Down);
            log.shown.push((index, picture));
        }
    }
}

impl VideoSink for RecordingSink {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        self.inner.device()
    }
    fn target(&self, output: OutputEncoding) -> Target {
        self.inner.target(output)
    }
    fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), SinkError> {
        self.inner.prepare_plan(plan)
    }
    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        let present = self.inner.show_plan(plan)?;
        self.note(plan.top_picture().map(|p| Picture {
            pts: p.actual_pts,
            duration: p.frame.frame().duration,
        }));
        Ok(present)
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        let present = self.inner.show_gap()?;
        self.note(None);
        Ok(present)
    }
    fn pair_target(&self, output: OutputEncoding) -> Option<Target> {
        self.inner.pair_target(output)
    }
    fn show_pair(&self, plans: [Option<&FramePlan<'_>>; 2]) -> Result<SinkPresent, SinkError> {
        self.inner.show_pair(plans)
    }
    fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
        self.inner.set_preview_quality(quality, redraw)
    }
    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.inner.on_target_change(listener)
    }
}

/// Samples `rail` every 2 s for `seconds`, from a restart. Joules and seconds, `None` if a
/// reading failed.
fn measure_idle(rail: &mut RailMeter, seconds: f64) -> Option<(f64, f64)> {
    rail.restart();
    let t0 = Instant::now();
    let end = Duration::from_secs_f64(seconds);
    while t0.elapsed() < end {
        std::thread::sleep(end.saturating_sub(t0.elapsed()).min(Duration::from_secs(2)));
        rail.sample();
    }
    rail.total()
}

/// Plays the script and measures it: the report and the traced presents.
pub fn run(args: &Args) -> Result<(RunReport, Vec<fc_playback::TraceEvent>), String> {
    // Calibrate before measuring.
    #[cfg(target_arch = "x86_64")]
    tsc_hz();
    let root = repo_root();
    let mut script = script::build(
        &args.script,
        args.fps,
        args.seconds,
        &root.join("media"),
        !args.silent,
    )?;
    if let Some(every) = args.edit_every {
        script.description = format!("{}, an edit every {every} s", script.description);
    }
    eprintln!("script: {}", script.description);

    // Power state and profile.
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

    // Device, viewer and window.
    let adapter = match profile.gpu {
        GpuPreference::Integrated => AdapterPreference::MinimumPower,
        GpuPreference::DiscreteWhenBeneficial => AdapterPreference::MinimumPower,
    };
    let device = D3d11Device::new(adapter).map_err(|e| format!("Direct3D 11: {e}"))?;
    // Headless: offscreen rendering, no window, no sound. Otherwise a real window and viewer.
    let (hwnd, sink): (Option<HWND>, Arc<dyn VideoSink>) = if args.headless {
        (
            None,
            OffscreenSink::new(device.clone(), args.size).map_err(|e| e.to_string())?,
        )
    } else {
        let hwnd = create_window(args.size, &format!("Framecut bench: {}", args.label))
            .map_err(|e| e.to_string())?;
        let viewer = Viewer::new(device.clone(), hwnd.0 as isize).map_err(|e| e.to_string())?;
        let mut client = RECT::default();
        // SAFETY: reading our window's client size.
        unsafe {
            let _ = GetClientRect(hwnd, &mut client);
        }
        viewer.set_bounds(0, 0, client.right as u32, client.bottom as u32);
        viewer.set_visible(true);
        (Some(hwnd), viewer)
    };

    // Engine.
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(FfmpegProvider::new()));
    let mut resolver = ProbeResolver::new(providers.clone(), ProfileRegistry::with_builtins());
    for (id, path) in &script.media {
        resolver.insert(*id, path);
    }
    let resolver: Arc<dyn SourceResolver> = Arc::new(resolver);
    let editor = args.edit_every.map(|every| Editor {
        project: script.project.clone(),
        sequence: script.sequence,
        resolver: resolver.clone(),
        every: Duration::from_secs_f64(every),
        edits: 0,
    });
    let edits = Arc::new(Mutex::new(0u32));
    let config = EngineConfig {
        audio: !args.headless && !args.silent,
        ..EngineConfig::default()
    };
    // Room for every present of the run, so recording allocates nothing while playing.
    let room = (args.seconds * args.fps.as_f64() * 1.1) as usize + 64;
    let seq = Arc::new(script.project.sequence(script.sequence).unwrap().clone());
    let recorder = Arc::new(RecordingSink {
        inner: sink,
        rate: seq.frame_rate(),
        armed: AtomicBool::new(false),
        log: Mutex::new(ShownLog {
            on_screen: None,
            shown: Vec::with_capacity(room),
        }),
    });
    let engine = Arc::new(Engine::new(recorder.clone(), providers, profile, config));
    {
        let recorder = recorder.clone();
        engine.on_position(move |due, state| recorder.presented(due, state));
    }
    let duration = seq.duration().as_secs_f64();

    // The energy rail, if the machine has one (the battery only on battery power).
    let on_battery = observation.source == fc_power::PowerSource::Battery;
    let rail = RailMeter::open(fc_platform::energy_meter(), on_battery);
    let rail_name = rail.as_ref().map(|r| (r.name().to_string(), r.kind()));
    match &rail_name {
        Some((name, kind)) => eprintln!("energy: rail {name} ({kind})"),
        None => eprintln!("energy: no usable counter; energy unverified"),
    }

    // Show the first frame, let decoders warm up, then measure from a clean trace.
    engine.set_timeline(seq.clone(), resolver.clone());
    let finished = Arc::new(AtomicBool::new(false));
    let audio_driven = Arc::new(AtomicBool::new(false));
    let energy = Arc::new(Mutex::new(EnergyLog::default()));
    let measured = Arc::new(Mutex::new((0.0f64, 0.0f64)));
    let runner = {
        let engine = engine.clone();
        let finished = finished.clone();
        let energy = energy.clone();
        let monitor = monitor.clone();
        let measured = measured.clone();
        let audio_driven = audio_driven.clone();
        let hwnd_raw = hwnd.map(|h| h.0 as isize);
        let seconds = args.seconds.min(duration);
        let mut editor = editor;
        let edits = edits.clone();
        let recorder = recorder.clone();
        let device = device.clone();
        let mut rail = rail;
        let idle_seconds = args.idle_seconds;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            // Idle with the first frame shown: what net energy subtracts.
            if let Some(r) = rail.as_mut()
                && idle_seconds > 0.0
            {
                energy.lock().unwrap().idle = measure_idle(r, idle_seconds);
            }
            engine.play();
            std::thread::sleep(Duration::from_millis(500));
            recorder.log.lock().unwrap().shown.clear();
            recorder.armed.store(true, Ordering::SeqCst);
            engine.reset_trace();
            if let Some(r) = rail.as_mut() {
                r.restart();
            }
            audio_driven.store(engine.audio_driven(), Ordering::SeqCst);
            let cpu0 = cpu_seconds();
            let t0 = Instant::now();
            energy.lock().unwrap().start_mwh = monitor.battery().map(|b| b.capacity_mwh);
            // The bench samples the battery every 2 s; the app itself never polls.
            let mut next_sample = Duration::from_secs(2);
            let mut next_edit = editor.as_ref().map(|e| e.every);
            while t0.elapsed().as_secs_f64() < seconds - 0.5
                && engine.state() == PlaybackState::Playing
                && device.lost().is_none()
            {
                let end = Duration::from_secs_f64(seconds);
                let wake = next_sample.min(next_edit.unwrap_or(end)).min(end);
                std::thread::sleep(
                    wake.saturating_sub(t0.elapsed())
                        .max(Duration::from_millis(1)),
                );
                if let (Some(e), Some(at)) = (editor.as_mut(), next_edit)
                    && t0.elapsed() >= at
                {
                    e.edit(&engine);
                    next_edit = Some(at + e.every);
                }
                if t0.elapsed() >= next_sample {
                    next_sample += Duration::from_secs(2);
                    if let Some(r) = rail.as_mut() {
                        r.sample();
                    }
                    if let Some(b) = monitor.battery()
                        && let Some(r) = b.rate_mw
                    {
                        energy.lock().unwrap().rates.push(r);
                    }
                }
            }
            *edits.lock().unwrap() = editor.as_ref().map_or(0, |e| e.edits);
            let wall = t0.elapsed().as_secs_f64();
            *measured.lock().unwrap() = (cpu_seconds() - cpu0, wall);
            {
                let mut e = energy.lock().unwrap();
                e.end_mwh = monitor.battery().map(|b| b.capacity_mwh);
                e.playing = rail.as_mut().and_then(RailMeter::total);
            }
            engine.pause();
            // After the pause, so every traced present is in the log; the checks pair them.
            recorder.armed.store(false, Ordering::SeqCst);
            finished.store(true, Ordering::SeqCst);
            if let Some(h) = hwnd_raw {
                // SAFETY: posting to a window owned by the main thread is allowed from any thread.
                unsafe {
                    let _ = PostMessageW(Some(HWND(h as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        })
    };

    if hwnd.is_some() {
        // Message loop until the run thread closes the window.
        // SAFETY: standard message loop on the window's thread.
        unsafe {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    let _ = runner.join();
    if !finished.load(Ordering::SeqCst) {
        return Err("window closed before the run finished".into());
    }
    device_held(&device)?;

    // Saved with the summary once the run is judged (a failed run must not replace the
    // baseline's trace).
    let events = engine.trace_events();
    let trace = engine.trace_summary();

    // What the frames need from compositing, and whether each showed what the timeline
    // asks for.
    let coverage = check::coverage(&seq, events.iter().map(|e| e.index));
    let shown = std::mem::take(&mut recorder.log.lock().unwrap().shown);
    let resolve = |media: fc_core::MediaId| {
        let r = resolver.preview(media, profile.preview)?;
        Some(Resolved {
            name: r.path.file_name()?.to_string_lossy().into_owned(),
            start: r.start,
            rounded: r.rounded,
        })
    };
    let audio_clock = audio_driven.load(Ordering::SeqCst);
    let checks = check::check_frames(&seq, &events, &shown, &resolve, audio_clock);
    if coverage.needs_compositing > 0 {
        eprintln!(
            "compositing: {} of {} frames need it",
            coverage.needs_compositing, coverage.frames
        );
    }
    let problems = checks.problems(trace.frame_interval_ms);
    if problems.is_empty() {
        eprintln!(
            "frame checks: {} presents match the timeline ({} unchecked, {} repeats)",
            checks.checked, checks.unchecked, checks.repeated
        );
    } else {
        eprintln!("frame checks failed:\n  {}", problems.join("\n  "));
    }

    let (cpu, wall) = *measured.lock().unwrap();
    let e = energy.lock().unwrap();
    let energy_report = match (&rail_name, e.playing) {
        (Some((rail, kind)), Some((joules, seconds))) => Some(EnergyReport {
            rail: rail.clone(),
            kind: kind.clone(),
            joules,
            seconds,
            idle_watts: e.idle.filter(|(_, s)| *s > 0.0).map(|(j, s)| j / s),
            idle_seconds: e.idle.map_or(0.0, |(_, s)| s),
        }),
        _ => None,
    };
    if let Some(r) = &energy_report {
        match r.net_per_minute() {
            Some(net) => eprintln!(
                "energy: {:.1} J over {:.1} s on {}, idle {:.2} W, net {net:.1} J per playback minute",
                r.joules,
                r.seconds,
                r.rail,
                r.idle_watts.unwrap_or_default()
            ),
            None => eprintln!(
                "energy: {:.1} J over {:.1} s on {}; net unverified: {}",
                r.joules,
                r.seconds,
                r.rail,
                r.unmeasured().unwrap_or_default()
            ),
        }
    }
    let battery_energy_mwh = match (e.start_mwh, e.end_mwh) {
        (Some(a), Some(b)) if on_battery => Some(a as f64 - b as f64),
        _ => None,
    };
    let battery_power_mw = (on_battery && !e.rates.is_empty())
        .then(|| -(e.rates.iter().map(|&r| r as f64).sum::<f64>() / e.rates.len() as f64));
    let report = RunReport {
        label: args.label.clone(),
        script: script.description,
        fps: args.fps.as_f64(),
        adapter: device.adapter_name().to_string(),
        profile: match profile.kind {
            ProfileKind::Battery => "battery".into(),
            ProfileKind::PluggedIn => "plugged-in".into(),
        },
        power_source: format!("{:?}", observation.source),
        trace,
        cpu_cores: if wall > 0.0 { cpu / wall } else { 0.0 },
        battery_energy_mwh,
        battery_power_mw,
        wall_seconds: wall,
        audio_clock,
        audio: engine.audio_stats(),
        headless: args.headless,
        edits: *edits.lock().unwrap(),
        script_name: Some(args.script.clone()),
        seconds: Some(args.seconds),
        size: Some(args.size),
        energy: energy_report,
        coverage: Some(coverage),
        checks: Some(checks),
    };
    Ok((report, events))
}

/// Fails when the graphics device was lost since the run began. Also when the sink has another
/// one by now: what the run measured includes the change, and is no use to compare.
pub(crate) fn device_held(device: &D3d11Device) -> Result<(), String> {
    device.lost().map_or(Ok(()), |loss| {
        Err(format!(
            "the graphics device was lost during the run ({loss}); measure again"
        ))
    })
}

/// Edits the timeline during playback: a grade change on the clip under the playhead (it
/// shows on the next frame, with the frames queued ahead), then one on the last clip (nothing
/// near the playhead changes), in turn.
struct Editor {
    project: fc_timeline::Project,
    sequence: usize,
    resolver: Arc<dyn SourceResolver>,
    every: Duration,
    edits: u32,
}

impl Editor {
    fn edit(&mut self, engine: &Engine) {
        let Some(seq) = self.project.sequence(self.sequence) else {
            return;
        };
        let under_playhead = self.edits.is_multiple_of(2);
        let clip = if under_playhead {
            seq.at(engine.position()).video.first().map(|l| l.clip)
        } else {
            seq.tracks_of(fc_timeline::TrackKind::Video)
                .next()
                .and_then(|t| t.clips().last())
                .map(|c| c.id)
        };
        let Some(clip) = clip else { return };
        self.edits += 1;
        let grade = fc_playback::grade::GradeParams {
            exposure: f64::from(self.edits % 3) * 0.1,
            ..Default::default()
        };
        let edit = fc_timeline::Edit::SetOperations {
            clip,
            operations: vec![grade.to_operation(1)],
        };
        if self.project.apply(self.sequence, edit).is_ok()
            && let Some(seq) = self.project.sequence(self.sequence)
        {
            engine.set_timeline(Arc::new(seq.clone()), self.resolver.clone());
        }
    }
}
