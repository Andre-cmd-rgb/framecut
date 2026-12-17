//! `framecut-bench`: plays a scripted timeline in a window and reports how well it went.
//!
//! ```text
//! framecut-bench [--script cuts|single:C076] [--fps 24|60|23.976|59.94] [--seconds 90]
//!                [--label NAME] [--profile auto|battery|plugged] [--size 1280x720] [--silent] [--headless]
//!
//! `--headless` renders offscreen with no window and no sound (safe while someone uses the
//! machine); presentation timing then excludes the display.
//! ```
//!
//! Writes `traces/<label>.jsonl` (one line per presented frame) and
//! `traces/<label>.summary.json`, compares with the previous summary of the same label and
//! exits with code 2 on a regression (more dropped frames, underflows or hitches, or more
//! than 10% more energy).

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
            "--seconds" => a.seconds = v()?.parse().map_err(|e| format!("--seconds: {e}"))?,
            "--label" => a.label = v()?,
            "--profile" => a.profile = v()?,
            "--silent" => a.silent = true,
            "--headless" => a.headless = true,
            "--size" => {
                let s = v()?;
                let (w, h) = s.split_once('x').ok_or("--size WxH")?;
                a.size = (w.parse().map_err(|_| "--size")?, h.parse().map_err(|_| "--size")?);
            }
            "-h" | "--help" => {
                println!("{}", include_str!("main.rs").lines().take_while(|l| l.starts_with("//!")).map(|l| l.trim_start_matches("//!").trim_start_matches(' ')).collect::<Vec<_>>().join("\n"));
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if a.label.is_empty() {
        a.label = format!("{}-{:.0}fps-{}", a.script.replace(':', "-"), a.fps.as_f64(), a.profile);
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
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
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
        let previous: Option<RunReport> =
            std::fs::read_to_string(&summary_path).ok().and_then(|s| serde_json::from_str(&s).ok());
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&summary_path, serde_json::to_string_pretty(&report).unwrap());
        if let Some(prev) = previous {
            let r = regressions(&prev, &report);
            if !r.is_empty() {
                eprintln!("REGRESSION against the last {} run:\n  {}", report.label, r.join("\n  "));
                std::process::exit(2);
            }
            eprintln!("no regression against the last {} run", report.label);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        eprintln!("framecut-bench: no viewer adapter for this platform yet");
        std::process::exit(1);
    }
}
