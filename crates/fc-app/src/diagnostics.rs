//! Production diagnostics (`fc-diag`), wired into the app: rotating logs in the local data
//! folder (`FRAMECUT_LOG` sets the level), crash markers and the panic hook, the startup alert
//! about a session that crashed, opt-in crash dumps, and the diagnostic report the user can
//! save ("Help: Save diagnostic report…").
//!
//! The report is built and written on a background thread: it reads and redacts megabytes of
//! logs. By default every path, file and folder name, the user's and the computer's names and
//! the names of the project's media, of recent projects and of the last export are replaced
//! with placeholders; the user may choose to keep them, and to add crash dumps (binary, never
//! redacted).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use fc_diag::{
    BundleOptions, BundleReport, CrashKind, DiagConfig, Diagnostics, LevelFilter, PreviousCrash,
    Redactor, SessionInfo,
};

use crate::settings::Settings;

/// The environment variable that sets the log level (`error`, `warn`, `info`, `debug`,
/// `trace`, `off`).
pub const LOG_VAR: &str = "FRAMECUT_LOG";

/// Starts this session's diagnostics: the log folder (`paths::logs_dir`), the session
/// header with `os`, the `log` backend and the panic hook. `None` if there is no folder for
/// logs; Framecut runs without them.
pub fn start(os: String) -> Option<Diagnostics> {
    let dir = crate::paths::logs_dir()?;
    let mut config = DiagConfig::new(dir);
    config.level = fc_diag::level_from_env(LOG_VAR).unwrap_or(LevelFilter::Info);
    // Development builds keep a console; packaged builds have none.
    config.echo_stderr = cfg!(debug_assertions);
    let info = SessionInfo::new("Framecut", env!("CARGO_PKG_VERSION"), os);
    match Diagnostics::start(config, info) {
        Ok(diag) => {
            let _ = diag.install_logger();
            diag.install_panic_hook();
            Some(diag)
        }
        Err(e) => {
            // Not eprintln!, which panics on a closed stderr.
            let _ = writeln!(std::io::stderr(), "framecut: no logs this session ({e})");
            None
        }
    }
}

/// Turns the operating system's crash dumps of Framecut on or off, as the setting says, and
/// registers their folder for reports (only Framecut's dumps in it count). Turning them off
/// touches the system only if they are on. Errors are for the log and the user.
pub fn apply_crash_dumps(diag: Option<&Diagnostics>, on: bool) -> Result<(), String> {
    if on {
        let folder = fc_platform::crash_dumps::enable()?;
        if let Some(d) = diag {
            d.add_crash_dump_dir(folder, fc_platform::crash_dumps::is_own_dump);
        }
        Ok(())
    } else if fc_platform::crash_dumps::folder().is_some() {
        fc_platform::crash_dumps::disable()
    } else {
        Ok(())
    }
}

/// What the startup alert says about earlier sessions that didn't end cleanly; `None` when
/// there were none.
pub fn crash_text(crashes: &[PreviousCrash]) -> Option<String> {
    let latest = crashes.first()?;
    let what = match latest.kind {
        CrashKind::Panic(_) => "Framecut stopped after an internal error the last time it ran.",
        CrashKind::Unclean => "Framecut closed unexpectedly the last time it ran.",
    };
    let more = match crashes.len() {
        1 => String::new(),
        n => format!(" ({n} sessions ended this way.)"),
    };
    Some(format!(
        "{what}{more} A diagnostic report helps find out why."
    ))
}

/// The "Save diagnostic report" dialog's choices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReportDialog {
    /// Keep file and folder names, paths, and the user's and computer's names as they are.
    pub include_names: bool,
    /// Add crash dumps of Framecut.
    pub include_dumps: bool,
    /// Crash dumps of Framecut found, newest first.
    pub dumps: usize,
}

/// The computer's name, to redact where it appears.
fn computer_name() -> Option<String> {
    ["COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.trim().is_empty())
}

/// A redactor for the report: the user's home and name, the computer's name (`computer`),
/// and `names` (the project's media, by file name and without extension).
pub fn redactor(computer: Option<&str>, names: &[String]) -> Redactor {
    let mut r = Redactor::for_current_user();
    if let Some(host) = computer {
        r = r.secret(host, "<host>");
    }
    r.names(names.iter().map(String::as_str))
}

/// How a report is written: redacted unless `include_names`, with crash dumps if
/// `include_dumps`.
pub fn bundle_options(dialog: &ReportDialog, redactor: Redactor) -> BundleOptions {
    BundleOptions {
        redactor: (!dialog.include_names).then_some(redactor),
        include_crash_dumps: dialog.include_dumps,
        ..BundleOptions::default()
    }
}

/// `Framecut report 2026-12-18 1432.zip`, for the save dialog.
pub fn report_file_name(now: &jiff::Zoned) -> String {
    format!(
        "Framecut report {:04}-{:02}-{:02} {:02}{:02}.zip",
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute()
    )
}

/// `chosen` with `.zip` appended unless it has it.
pub fn zip_path(chosen: PathBuf) -> PathBuf {
    if chosen
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        return chosen;
    }
    let mut name = chosen.file_name().unwrap_or_default().to_os_string();
    name.push(".zip");
    chosen.with_file_name(name)
}

/// What the report adds to `fc-diag`'s bundle, read on the UI thread when it is asked for.
#[derive(Debug, Clone)]
pub struct ReportExtras {
    pub settings: Option<PathBuf>,
    /// Machine and session facts: cores, power profile, open project's size.
    pub machine: String,
    /// The project's name and its media's, for the redactor.
    pub names: Vec<String>,
}

/// Builds the report and writes it to `dest`. Reads and redacts logs: run it off the UI
/// thread.
pub fn write_report(
    diag: &Diagnostics,
    extras: &ReportExtras,
    dialog: &ReportDialog,
    dest: &Path,
) -> std::io::Result<BundleReport> {
    let mut bundle = diag.bundle();
    let mut names = extras.names.clone();
    if let Some(settings) = &extras.settings {
        bundle.add_text_file("settings.json", settings);
        names.extend(Settings::load(settings).names());
    }
    bundle.add_text("machine.txt", extras.machine.clone());
    let redactor = redactor(computer_name().as_deref(), &names);
    bundle.write_zip(dest, &bundle_options(dialog, redactor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn report_names_and_options() {
        let tz = jiff::tz::TimeZone::fixed(jiff::tz::offset(1));
        let now = jiff::Timestamp::from_second(1_797_516_000)
            .unwrap()
            .to_zoned(tz);
        assert_eq!(
            report_file_name(&now),
            "Framecut report 2026-12-17 1500.zip"
        );
        assert_eq!(
            zip_path(PathBuf::from("C:/Desktop/report")),
            PathBuf::from("C:/Desktop/report.zip")
        );
        assert_eq!(
            zip_path(PathBuf::from("C:/Desktop/report.ZIP")),
            PathBuf::from("C:/Desktop/report.ZIP")
        );
        let private = ReportDialog::default();
        let options = bundle_options(&private, Redactor::new());
        assert!(options.redactor.is_some(), "redacted unless asked");
        assert!(!options.include_crash_dumps);
        let open = ReportDialog {
            include_names: true,
            include_dumps: true,
            dumps: 2,
        };
        let options = bundle_options(&open, Redactor::new());
        assert!(options.redactor.is_none() && options.include_crash_dumps);

        let r = redactor(
            Some("STUDIO-PC"),
            &["Lagoon.mov".to_string(), "Lagoon".to_string()],
        );
        let text = r.redact("decoding Lagoon.mov on STUDIO-PC");
        assert!(
            !text.contains("Lagoon") && !text.contains("STUDIO-PC"),
            "{text}"
        );
        assert!(text.contains("<host>"), "{text}");
    }

    #[test]
    fn crash_alert_says_what_happened() {
        assert_eq!(crash_text(&[]), None);
        let crash = |kind| PreviousCrash {
            session: "1-2".into(),
            started_unix_ms: 0,
            details: String::new(),
            kind,
        };
        let one = crash_text(&[crash(CrashKind::Unclean)]).unwrap();
        assert!(one.starts_with("Framecut closed unexpectedly"), "{one}");
        let two = crash_text(&[
            crash(CrashKind::Panic("boom".into())),
            crash(CrashKind::Unclean),
        ])
        .unwrap();
        assert!(
            two.starts_with("Framecut stopped after an internal error"),
            "{two}"
        );
        assert!(two.contains("(2 sessions ended this way.)"), "{two}");
    }

    /// A report from a real session: logs and the extras, redacted, as a zip.
    #[test]
    fn a_report_is_written_redacted() {
        let dir = TempDir::new("report");
        let config = DiagConfig::new(dir.path().join("Logs"));
        let diag =
            Diagnostics::start(config, SessionInfo::new("Framecut", "0.1.0", "TestOS")).unwrap();
        diag.logger().write_line("decoding C:\\Films\\Lagoon.mov");
        let settings = dir.path().join("settings.json");
        let kept = r#"{"recent": ["/films/Trip to Rome.framecut"],
            "export": {"folder": "/films/Wedding Anna", "name": ["id", "Anna and Tom"]}}"#;
        std::fs::write(&settings, kept).unwrap();
        diag.logger()
            .write_line("Trip to Rome was the last project");
        let extras = ReportExtras {
            settings: Some(settings),
            machine: "cores: 8".into(),
            names: vec!["Lagoon".into()],
        };
        let dest = dir.path().join("report.zip");
        let report = write_report(&diag, &extras, &ReportDialog::default(), &dest).unwrap();
        assert!(report.redacted);
        assert!(report.files.contains(&"session.txt".to_string()));
        assert!(report.files.contains(&"settings.json".to_string()));
        assert!(report.files.contains(&"machine.txt".to_string()));
        let zip = std::fs::read(&dest).unwrap();
        for name in ["Lagoon", "Rome", "Wedding", "Anna", "Tom"] {
            let name = name.as_bytes();
            assert!(
                !zip.windows(name.len()).any(|w| w == name),
                "media, project and film names are redacted"
            );
        }
        diag.end_session();
    }
}
