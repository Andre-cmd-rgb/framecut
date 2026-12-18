//! `framecut-bench`: plays a scripted timeline and reports how well it went.
//!
//! ```text
//! framecut-bench [--script NAME] [--fps 24|25|30|60|23.976|29.97|59.94] [--seconds 90]
//!                [--label NAME] [--profile auto|battery|plugged] [--size 1280x720] [--silent]
//!                [--headless] [--edit-every SECONDS] [--idle-seconds 5] [--strict]
//!                [--control LABEL | --no-control]
//!
//! Scripts: cuts, single:<clip>, dissolves, dissolve-cuts, same-file, dips, titles, opacity,
//! mixed-rate (24 fps sources; run at --fps 60), handles, film (the release gate's film; run
//! it with --seconds 600), and the controls <script>-cuts: the same shots with hard cuts.
//!
//! `--headless` renders offscreen with no window and no sound (safe while someone uses the
//! machine); presentation timing then excludes the display. `--edit-every` edits the timeline
//! while it plays, alternating a grade change on the clip under the playhead and one on the
//! last clip, as an editor working during playback would.
//!
//! Energy: where the machine has an energy counter (the platform or package rail, or the
//! battery while on battery), the run measures `--idle-seconds` idle first (0 skips it) and
//! reports net joules per playback minute on that named rail.
//!
//! Checks: every present is compared with the timeline (right file, last source frame at
//! or before the wanted time, no frozen picture, A/V offset within a frame when the audio
//! device times the run), per segment. `--strict` (the default for film) fails the run on
//! any failed check.
//! ```
//!
//! Writes `traces/<label>.jsonl` (one line per presented frame) and compares the run with the
//! saved baseline `traces/<label>.summary.json`: more dropped frames, underflows, hitches or
//! failed frame checks, more than 10% more battery power or net energy per minute (same rail
//! only) regress. A compositing script is also compared with its control's last run
//! (`traces/<control label>.summary.json`, e.g. `dissolve-cuts-24fps-auto`): it may not drop,
//! underflow, hitch or reduce quality more, nor use more than 10% more net energy.
//!
//! On a regression it exits with code 2 and keeps the baseline, saving the run as
//! `traces/<label>.regressed.summary.json`; otherwise the run becomes the new baseline. Runs
//! of a different script, length, rate, profile, size, adapter or mode (headless or not) are
//! not compared: the new run replaces the baseline. Energy measured on another rail or power
//! source is not compared (said so, never a regression). Delete the baseline to accept a
//! regression on purpose.

#![cfg_attr(not(windows), allow(dead_code))]

mod check;
mod energy;
mod script;

use std::path::{Path, PathBuf};

use fc_core::FrameRate;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
struct Args {
    script: String,
    fps: FrameRate,
    seconds: f64,
    label: String,
    profile: String,
    size: (u32, u32),
    silent: bool,
    headless: bool,
    /// Seconds between edits during playback, if any.
    edit_every: Option<f64>,
    /// Idle seconds measured before playing, for idle-adjusted energy.
    idle_seconds: f64,
    /// Fail on any failed frame check, whatever the baseline.
    strict: bool,
    /// The control run's label to compare with, if any.
    control: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        script: "cuts".into(),
        fps: FrameRate::FPS_24,
        seconds: 90.0,
        label: String::new(),
        profile: "auto".into(),
        size: (1280, 720),
        silent: false,
        headless: false,
        edit_every: None,
        idle_seconds: 5.0,
        strict: false,
        control: None,
    };
    let mut strict = false;
    let mut control: Option<Option<String>> = None;
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or_else(|| format!("{k} needs a value"));
        match k.as_str() {
            "--script" => a.script = v()?,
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
            "--seconds" => {
                a.seconds = v()?.parse().map_err(|e| format!("--seconds: {e}"))?;
                if !(a.seconds >= 1.0 && a.seconds.is_finite()) {
                    return Err("--seconds must be at least 1".into());
                }
            }
            "--label" => a.label = v()?,
            "--profile" => a.profile = v()?,
            "--silent" => a.silent = true,
            "--headless" => a.headless = true,
            "--strict" => strict = true,
            "--control" => control = Some(Some(v()?)),
            "--no-control" => control = Some(None),
            "--idle-seconds" => {
                a.idle_seconds = v()?.parse().map_err(|e| format!("--idle-seconds: {e}"))?;
                if !(a.idle_seconds >= 0.0 && a.idle_seconds <= 600.0) {
                    return Err("--idle-seconds must be 0 to 600".into());
                }
            }
            "--edit-every" => {
                let s: f64 = v()?.parse().map_err(|e| format!("--edit-every: {e}"))?;
                if !(s >= 0.5 && s.is_finite()) {
                    return Err("--edit-every must be at least 0.5 seconds".into());
                }
                a.edit_every = Some(s);
            }
            "--size" => {
                let s = v()?;
                let (w, h) = s.split_once('x').ok_or("--size WxH")?;
                a.size = (
                    w.parse().map_err(|_| "--size")?,
                    h.parse().map_err(|_| "--size")?,
                );
            }
            "-h" | "--help" => {
                println!(
                    "{}",
                    include_str!("main.rs")
                        .lines()
                        .take_while(|l| l.starts_with("//!"))
                        .map(|l| l.trim_start_matches("//!").trim_start_matches(' '))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let default_label = |script: &str| {
        format!(
            "{}-{:.0}fps-{}",
            script.replace(':', "-"),
            a.fps.as_f64(),
            a.profile
        )
    };
    let custom_label = !a.label.is_empty();
    if !custom_label {
        a.label = default_label(&a.script);
    }
    a.strict = strict || script::strict_by_default(&a.script);
    // The control's label follows the run's unless the label was chosen by hand.
    a.control = match control {
        Some(c) => c,
        None if custom_label => None,
        None => script::control_of(&a.script).map(|c| default_label(&c)),
    };
    Ok(a)
}

/// What one run measured. Saved next to the trace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub label: String,
    pub script: String,
    pub fps: f64,
    pub adapter: String,
    pub profile: String,
    pub power_source: String,
    pub trace: fc_playback::TraceSummary,
    /// Average CPU use in cores (1.0 = one core busy) over the measured part of the run.
    pub cpu_cores: f64,
    /// Battery energy used, when running on battery and the battery reports capacity.
    pub battery_energy_mwh: Option<f64>,
    /// Average battery discharge rate from the battery's own rate readings.
    pub battery_power_mw: Option<f64>,
    pub wall_seconds: f64,
    /// Video was timed by the audio device clock.
    #[serde(default)]
    pub audio_clock: bool,
    #[serde(default)]
    pub audio: Option<fc_playback::AudioStats>,
    /// Rendered offscreen without a window or sound.
    #[serde(default)]
    pub headless: bool,
    /// Edits made while playing.
    #[serde(default)]
    pub edits: u32,
    /// Script name and requested length, and the viewer size.
    #[serde(default)]
    pub script_name: Option<String>,
    #[serde(default)]
    pub seconds: Option<f64>,
    #[serde(default)]
    pub size: Option<(u32, u32)>,
    /// Energy on a named rail, idle-adjusted, where the machine has a counter.
    #[serde(default)]
    pub energy: Option<energy::EnergyReport>,
    /// What the presented frames need from compositing.
    #[serde(default)]
    pub coverage: Option<check::Coverage>,
    /// Presents checked against the timeline.
    #[serde(default)]
    pub checks: Option<check::FrameChecks>,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Why `now` measures different work from `prev`, if it does.
fn incomparable(prev: &RunReport, now: &RunReport) -> Option<String> {
    if prev.script != now.script {
        return Some(format!("script: {} -> {}", prev.script, now.script));
    }
    other_setup(prev, now)
}

/// Why `now` ran in another setup than `prev` (rate, profile, mode, adapter, size, length),
/// whatever their scripts.
fn other_setup(prev: &RunReport, now: &RunReport) -> Option<String> {
    let differs = |what: &str, a: &dyn std::fmt::Display, b: &dyn std::fmt::Display| {
        Some(format!("{what}: {a} -> {b}"))
    };
    if prev.fps != now.fps {
        return differs("fps", &prev.fps, &now.fps);
    }
    if prev.profile != now.profile {
        return differs("profile", &prev.profile, &now.profile);
    }
    if prev.headless != now.headless {
        return differs("headless", &prev.headless, &now.headless);
    }
    if prev.audio_clock != now.audio_clock {
        return differs("audio clock", &prev.audio_clock, &now.audio_clock);
    }
    if prev.adapter != now.adapter {
        return differs("adapter", &prev.adapter, &now.adapter);
    }
    // Older summaries have no size or length; they compare as before.
    if let (Some(a), Some(b)) = (prev.size, now.size)
        && a != b
    {
        return differs(
            "size",
            &format!("{}x{}", a.0, a.1),
            &format!("{}x{}", b.0, b.1),
        );
    }
    if let (Some(a), Some(b)) = (prev.seconds, now.seconds)
        && a != b
    {
        return differs("seconds", &a, &b);
    }
    None
}

fn check_failures(r: &RunReport) -> Option<u32> {
    r.checks.as_ref().map(check::FrameChecks::failures)
}

/// Compares with the previous run of the same label. Returns the reasons it regressed.
fn regressions(prev: &RunReport, now: &RunReport) -> Vec<String> {
    let mut out = Vec::new();
    let t = (&prev.trace, &now.trace);
    for (name, a, b) in [
        ("dropped frames", t.0.dropped, t.1.dropped),
        ("underflows", t.0.underflows, t.1.underflows),
        ("hitches", t.0.hitches, t.1.hitches),
    ] {
        if b > a {
            out.push(format!("{name}: {a} -> {b}"));
        }
    }
    if let (Some(a), Some(b)) = (check_failures(prev), check_failures(now))
        && b > a
    {
        out.push(format!("failed frame checks: {a} -> {b}"));
    }
    if let (Some(a), Some(b)) = (prev.battery_power_mw, now.battery_power_mw)
        && b > a * 1.10
    {
        out.push(format!("battery power: {a:.0} mW -> {b:.0} mW"));
    }
    out.extend(energy_against(prev, now).over(1.10, "the last run"));
    out
}

fn energy_against(base: &RunReport, now: &RunReport) -> energy::EnergyVerdict {
    energy::compare(
        base.energy.as_ref(),
        &base.power_source,
        now.energy.as_ref(),
        &now.power_source,
    )
}

/// Compares a compositing run with its control (the same shots with hard cuts): it may not
/// drop, underflow, hitch, skip or reduce quality more, fail more frame checks, or use more
/// than 10% more net energy per minute.
fn versus_control(control: &RunReport, now: &RunReport) -> Vec<String> {
    let mut out = Vec::new();
    let t = (&control.trace, &now.trace);
    for (name, a, b) in [
        ("dropped frames", t.0.dropped, t.1.dropped),
        ("underflows", t.0.underflows, t.1.underflows),
        ("hitches", t.0.hitches, t.1.hitches),
        ("skipped frames", t.0.skipped, t.1.skipped),
        (
            "reduced-quality frames",
            t.0.reduced_frames,
            t.1.reduced_frames,
        ),
    ] {
        if b > a {
            out.push(format!("{name} vs control: {a} -> {b}"));
        }
    }
    if let (Some(a), Some(b)) = (check_failures(control), check_failures(now))
        && b > a
    {
        out.push(format!("failed frame checks vs control: {a} -> {b}"));
    }
    out.extend(energy_against(control, now).over(1.10, "control"));
    out
}

/// The verdict on a finished run: what to say, and the exit code.
#[derive(Debug, Default)]
struct Outcome {
    code: i32,
    lines: Vec<String>,
}

fn read_report(path: &Path) -> Option<RunReport> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Judges `report` against the baseline in `dir` and, with `control`, against that label's
/// last run, then saves it: as the new baseline when it passed, beside the baseline (which
/// stays untouched) as `<label>.regressed.summary.json` when it failed (exit code 2).
fn conclude(dir: &Path, report: &RunReport, control: Option<&str>, strict: bool) -> Outcome {
    let summary = dir.join(format!("{}.summary.json", report.label));
    let mut out = Outcome::default();
    let mut failed = Vec::new();
    if strict && let Some(c) = &report.checks {
        failed.extend(
            c.problems(report.trace.frame_interval_ms)
                .into_iter()
                .map(|p| format!("frame check: {p}")),
        );
        if c.checked == 0 {
            failed.push("frame check: no present could be checked".into());
        }
    }
    match read_report(&summary) {
        None => out.lines.push(format!(
            "no earlier {} run; this run is the baseline",
            report.label
        )),
        Some(prev) => match incomparable(&prev, report) {
            Some(why) => out.lines.push(format!(
                "not compared with the last {} run ({why}); this run is the new baseline",
                report.label
            )),
            None => {
                let r = regressions(&prev, report);
                if r.is_empty() {
                    out.lines.push(format!(
                        "no regression against the last {} run",
                        report.label
                    ));
                }
                out.lines
                    .push(energy_against(&prev, report).describe("the last run"));
                failed.extend(r);
            }
        },
    }
    if let Some(label) = control {
        let path = dir.join(format!("{label}.summary.json"));
        match read_report(&path) {
            None => out.lines.push(format!(
                "no control run {label} yet; run its script with the same options to pair them"
            )),
            Some(c) => match other_setup(&c, report) {
                Some(why) => out
                    .lines
                    .push(format!("not compared with control {label} ({why})")),
                None => {
                    let r = versus_control(&c, report);
                    if r.is_empty() {
                        out.lines.push(format!("no worse than control {label}"));
                    }
                    out.lines
                        .push(energy_against(&c, report).describe("control"));
                    failed.extend(r);
                }
            },
        }
    }
    let json = serde_json::to_string_pretty(report).unwrap_or_default();
    let _ = std::fs::create_dir_all(dir);
    if failed.is_empty() {
        if let Err(e) = std::fs::write(&summary, json) {
            out.lines
                .push(format!("could not save {}: {e}", summary.display()));
        }
    } else {
        // Keep the baseline, so running again can't hide the regression.
        let rejected = dir.join(format!("{}.regressed.summary.json", report.label));
        let _ = std::fs::write(&rejected, json);
        out.lines.push(format!(
            "REGRESSION in {}:\n  {}\nkept the baseline; this run is in {}",
            report.label,
            failed.join("\n  "),
            rejected.display()
        ));
        out.code = 2;
    }
    out
}

#[cfg(windows)]
mod run;

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("framecut-bench: {e}");
            std::process::exit(1);
        }
    };
    #[cfg(windows)]
    {
        let report = match run::run(&args) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("framecut-bench: {e}");
                std::process::exit(1);
            }
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        let outcome = conclude(
            &repo_root().join("traces"),
            &report,
            args.control.as_deref(),
            args.strict,
        );
        for line in &outcome.lines {
            eprintln!("{line}");
        }
        std::process::exit(outcome.code);
    }
    #[cfg(not(windows))]
    {
        let _ = (args, repo_root);
        eprintln!("framecut-bench: no viewer adapter for this platform yet");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(dropped: u32, hitches: u32) -> RunReport {
        RunReport {
            label: "cuts-24fps-auto".into(),
            script: "31 segments (30 cuts) over 90.0 s, cycling all test clips".into(),
            fps: 24.0,
            adapter: "test".into(),
            profile: "plugged-in".into(),
            power_source: "Ac".into(),
            trace: fc_playback::TraceSummary {
                dropped,
                hitches,
                frame_interval_ms: 1000.0 / 24.0,
                ..Default::default()
            },
            cpu_cores: 0.05,
            battery_energy_mwh: None,
            battery_power_mw: None,
            wall_seconds: 89.5,
            audio_clock: false,
            audio: None,
            headless: true,
            edits: 0,
            script_name: Some("cuts".into()),
            seconds: Some(90.0),
            size: Some((1280, 720)),
            energy: None,
            coverage: None,
            checks: None,
        }
    }

    fn energy(rail: &str, joules: f64) -> Option<energy::EnergyReport> {
        Some(energy::EnergyReport {
            rail: rail.into(),
            kind: "Package".into(),
            joules,
            seconds: 60.0,
            idle_watts: Some(1.0),
            idle_seconds: 5.0,
        })
    }

    #[test]
    fn more_drops_or_hitches_regress_and_fewer_do_not() {
        let base = report(0, 1);
        assert!(regressions(&base, &report(0, 1)).is_empty());
        assert!(regressions(&base, &report(0, 0)).is_empty());
        assert_eq!(
            regressions(&base, &report(2, 1)),
            vec!["dropped frames: 0 -> 2"]
        );
        assert_eq!(regressions(&base, &report(0, 3)), vec!["hitches: 1 -> 3"]);
        let hungry = RunReport {
            battery_power_mw: Some(5600.0),
            ..report(0, 1)
        };
        let frugal = RunReport {
            battery_power_mw: Some(5000.0),
            ..report(0, 1)
        };
        assert!(
            regressions(&frugal, &hungry).len() == 1 && regressions(&hungry, &frugal).is_empty()
        );
    }

    #[test]
    fn more_net_energy_on_the_same_rail_regresses() {
        let base = RunReport {
            energy: energy("RAPL_Package0_PKG", 160.0), // 100 J net per minute
            ..report(0, 0)
        };
        let ok = RunReport {
            energy: energy("RAPL_Package0_PKG", 169.0),
            ..report(0, 0)
        };
        let hungry = RunReport {
            energy: energy("RAPL_Package0_PKG", 175.0),
            ..report(0, 0)
        };
        assert!(regressions(&base, &ok).is_empty());
        let r = regressions(&base, &hungry);
        assert_eq!(r.len(), 1);
        assert!(r[0].contains("100.0 -> 115.0 J"), "{r:?}");
    }

    #[test]
    fn energy_on_mismatched_rails_is_refused_not_a_regression() {
        let base = RunReport {
            energy: energy("RAPL_Package0_PKG", 160.0),
            ..report(0, 0)
        };
        let other = RunReport {
            energy: energy("battery", 900.0),
            ..report(0, 0)
        };
        assert!(regressions(&base, &other).is_empty());
        assert!(versus_control(&base, &other).is_empty());
        let dir = temp_dir("rails");
        write(&dir, &base);
        let out = conclude(&dir, &other, None, false);
        assert_eq!(out.code, 0);
        assert!(
            out.lines.iter().any(|l| l.contains("mismatched rails")),
            "{:?}",
            out.lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runs_of_different_work_are_not_compared() {
        let base = report(0, 0);
        assert_eq!(incomparable(&base, &report(5, 5)), None);
        let shorter = RunReport {
            script: "11 segments (10 cuts) over 30.0 s, cycling all test clips".into(),
            ..report(0, 0)
        };
        assert!(incomparable(&base, &shorter).is_some());
        for other in [
            RunReport {
                fps: 60.0,
                ..report(0, 0)
            },
            RunReport {
                profile: "battery".into(),
                ..report(0, 0)
            },
            RunReport {
                headless: false,
                ..report(0, 0)
            },
            RunReport {
                adapter: "another GPU".into(),
                ..report(0, 0)
            },
            RunReport {
                size: Some((1920, 1080)),
                ..report(0, 0)
            },
        ] {
            assert!(incomparable(&base, &other).is_some());
        }
        // Summaries saved before the field existed read as windowed runs.
        let old = serde_json::to_string(&base)
            .unwrap()
            .replace(",\"headless\":true", "");
        assert!(!serde_json::from_str::<RunReport>(&old).unwrap().headless);
        // And without size or length they still compare.
        let older = RunReport {
            size: None,
            seconds: None,
            ..report(0, 0)
        };
        assert_eq!(incomparable(&older, &base), None);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fc-bench-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, r: &RunReport) {
        let path = dir.join(format!("{}.summary.json", r.label));
        std::fs::write(path, serde_json::to_string_pretty(r).unwrap()).unwrap();
    }

    /// A deliberately failed run exits with code 2, keeps the baseline byte for byte and
    /// saves itself beside it; running it again still fails.
    #[test]
    fn a_regressed_run_exits_2_and_keeps_its_baseline() {
        let dir = temp_dir("regressed");
        let base = report(0, 0);
        write(&dir, &base);
        let summary = dir.join("cuts-24fps-auto.summary.json");
        let before = std::fs::read(&summary).unwrap();
        let bad = report(7, 3);
        for _ in 0..2 {
            let out = conclude(&dir, &bad, None, false);
            assert_eq!(out.code, 2, "{:?}", out.lines);
            assert_eq!(std::fs::read(&summary).unwrap(), before, "baseline kept");
            let kept = read_report(&dir.join("cuts-24fps-auto.regressed.summary.json")).unwrap();
            assert_eq!(kept.trace.dropped, 7);
        }
        // A good run then replaces the baseline.
        let out = conclude(&dir, &report(0, 0), None, false);
        assert_eq!(out.code, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn checks(stale: u32) -> Option<check::FrameChecks> {
        Some(check::FrameChecks {
            checked: 100,
            stale,
            ..Default::default()
        })
    }

    #[test]
    fn strict_runs_fail_on_any_failed_check_even_without_a_baseline() {
        let dir = temp_dir("strict");
        let bad = RunReport {
            checks: checks(1),
            ..report(0, 0)
        };
        let lenient = conclude(&dir, &bad, None, false);
        assert_eq!(lenient.code, 0, "first run: nothing to compare with");
        std::fs::remove_file(dir.join("cuts-24fps-auto.summary.json")).unwrap();
        let strict = conclude(&dir, &bad, None, true);
        assert_eq!(strict.code, 2);
        assert!(!dir.join("cuts-24fps-auto.summary.json").exists());
        // More failed checks than the baseline regress even when not strict.
        let good = RunReport {
            checks: checks(0),
            ..report(0, 0)
        };
        assert_eq!(conclude(&dir, &good, None, true).code, 0);
        assert_eq!(conclude(&dir, &bad, None, false).code, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compositing_runs_are_held_to_their_control() {
        let dir = temp_dir("control");
        let control = RunReport {
            label: "dissolve-cuts-24fps-auto".into(),
            script: "control".into(),
            energy: energy("PKG", 160.0),
            ..report(0, 1)
        };
        write(&dir, &control);
        let run = |dropped, joules| RunReport {
            label: "dissolves-24fps-auto".into(),
            script: "dissolves".into(),
            energy: energy("PKG", joules),
            ..report(dropped, 1)
        };
        let ok = conclude(
            &dir,
            &run(0, 165.0),
            Some("dissolve-cuts-24fps-auto"),
            false,
        );
        assert_eq!(ok.code, 0, "{:?}", ok.lines);
        assert!(ok.lines.iter().any(|l| l.contains("no worse than control")));
        let worse = conclude(
            &dir,
            &run(0, 180.0),
            Some("dissolve-cuts-24fps-auto"),
            false,
        );
        assert_eq!(worse.code, 2, "120 J net is +20% over control");
        // The first dissolves run passed, so it is the baseline: more drops regress against
        // it and the control.
        let drops = conclude(
            &dir,
            &run(3, 160.0),
            Some("dissolve-cuts-24fps-auto"),
            false,
        );
        assert_eq!(drops.code, 2);
        // A control in another setup is not compared.
        let other = RunReport {
            fps: 60.0,
            ..run(0, 400.0)
        };
        let out = conclude(&dir, &other, Some("dissolve-cuts-24fps-auto"), false);
        assert!(
            out.lines
                .iter()
                .any(|l| l.contains("not compared with control"))
        );
        // No control yet: said so, not a failure.
        let out = conclude(&dir, &run(0, 160.0), Some("missing"), false);
        assert_eq!(out.code, 0);
        assert!(out.lines.iter().any(|l| l.contains("no control run")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
