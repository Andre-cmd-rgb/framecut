//! `framecut-bench`: plays a scripted timeline in a window and reports how well it went.
//!
//! ```text
//! framecut-bench [--script cuts|single:C076] [--fps 24|60|23.976|59.94] [--seconds 90]
//!                [--label NAME] [--profile auto|battery|plugged] [--size 1280x720] [--silent] [--headless]
//!                [--edit-every SECONDS]
//!
//! `--headless` renders offscreen with no window and no sound (safe while someone uses the
//! machine); presentation timing then excludes the display. `--edit-every` edits the timeline
//! while it plays, alternating a grade change on the clip under the playhead and one on the
//! last clip, as an editor working during playback would.
//! ```
//!
//! Writes `traces/<label>.jsonl` (one line per presented frame) and compares the run with the
//! saved baseline `traces/<label>.summary.json`. On a regression (more dropped frames,
//! underflows or hitches, or more than 10% more battery power) it exits with code 2 and keeps
//! the baseline, saving the run as `traces/<label>.regressed.summary.json`; otherwise the run
//! becomes the new baseline. Runs of a different script, length, rate, profile or mode
//! (headless or not) are not compared: the new run replaces the baseline. Delete the
//! baseline to accept a regression on purpose.

mod script;

use std::path::PathBuf;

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
    };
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
    if a.label.is_empty() {
        a.label = format!(
            "{}-{:.0}fps-{}",
            a.script.replace(':', "-"),
            a.fps.as_f64(),
            a.profile
        );
    }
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
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Why `now` measures different work from `prev`, if it does.
fn incomparable(prev: &RunReport, now: &RunReport) -> Option<String> {
    let differs = |what: &str, a: &dyn std::fmt::Display, b: &dyn std::fmt::Display| {
        Some(format!("{what}: {a} -> {b}"))
    };
    if prev.script != now.script {
        return differs("script", &prev.script, &now.script);
    }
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
    None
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
    if let (Some(a), Some(b)) = (prev.battery_power_mw, now.battery_power_mw)
        && b > a * 1.10
    {
        out.push(format!("battery power: {a:.0} mW -> {b:.0} mW"));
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
        let dir = repo_root().join("traces");
        let summary_path = dir.join(format!("{}.summary.json", report.label));
        let previous: Option<RunReport> = std::fs::read_to_string(&summary_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let json = serde_json::to_string_pretty(&report).unwrap_or_default();
        println!("{json}");
        let _ = std::fs::create_dir_all(&dir);
        match previous
            .as_ref()
            .map(|prev| (incomparable(prev, &report), regressions(prev, &report)))
        {
            Some((None, r)) if !r.is_empty() => {
                // Keep the baseline, so running again can't hide the regression.
                let rejected = dir.join(format!("{}.regressed.summary.json", report.label));
                let _ = std::fs::write(&rejected, json);
                eprintln!(
                    "REGRESSION against the last {} run:\n  {}\nkept the baseline; this run is in {}",
                    report.label,
                    r.join("\n  "),
                    rejected.display()
                );
                std::process::exit(2);
            }
            Some((None, _)) => eprintln!("no regression against the last {} run", report.label),
            Some((Some(why), _)) => {
                eprintln!(
                    "not compared with the last {} run ({why}); this run is the new baseline",
                    report.label
                )
            }
            None => {}
        }
        let _ = std::fs::write(&summary_path, json);
    }
    #[cfg(not(windows))]
    {
        let _ = args;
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
        }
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
    fn runs_of_different_work_are_not_compared() {
        let base = report(0, 0);
        assert_eq!(incomparable(&base, &report(5, 5)), None);
        let shorter = RunReport {
            script: "11 segments (10 cuts) over 30.0 s, cycling all test clips".into(),
            ..report(0, 0)
        };
        assert!(incomparable(&base, &shorter).is_some());
        assert!(
            incomparable(
                &base,
                &RunReport {
                    fps: 60.0,
                    ..report(0, 0)
                }
            )
            .is_some()
        );
        assert!(
            incomparable(
                &base,
                &RunReport {
                    profile: "battery".into(),
                    ..report(0, 0)
                }
            )
            .is_some()
        );
        assert!(
            incomparable(
                &base,
                &RunReport {
                    headless: false,
                    ..report(0, 0)
                }
            )
            .is_some()
        );
        // Summaries saved before the field existed read as windowed runs.
        let old = serde_json::to_string(&base)
            .unwrap()
            .replace(",\"headless\":true", "");
        assert!(!serde_json::from_str::<RunReport>(&old).unwrap().headless);
    }
}
