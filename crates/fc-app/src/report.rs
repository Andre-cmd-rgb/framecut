//! Help commands: saving a diagnostic report, the crash dump setting and the startup alert
//! about a crashed session. The report's contents and wording are in `diagnostics.rs`; its
//! dialog is drawn in `ui/report_dialog.rs`.

use std::path::PathBuf;

use gpui::{Context, Window};

use crate::alerts::AlertKind;
use crate::diagnostics::{self, ReportDialog, ReportExtras};
use crate::notice::{LONG_TIME, Notice};
use crate::project_save::Problem;
use crate::workspace::Workspace;

impl Workspace {
    /// "Help: Save diagnostic report…": shows what the report holds and its two choices.
    pub fn open_report_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(diag) = &self.diag else {
            self.show_message(
                "There are no logs this session: Framecut couldn't open its log folder.",
                true,
                cx,
            );
            return;
        };
        self.report = Some(ReportDialog {
            dumps: diag.crash_dumps_since(0).len(),
            ..ReportDialog::default()
        });
        self.palette = None;
        self.menu = None;
        window.focus(&self.report_focus, cx);
        cx.notify();
    }

    pub fn close_report_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.report = None;
        window.focus(&self.editor_focus, cx);
        cx.notify();
    }

    pub fn toggle_report_names(&mut self, cx: &mut Context<Self>) {
        if let Some(r) = &mut self.report {
            r.include_names = !r.include_names;
            cx.notify();
        }
    }

    pub fn toggle_report_dumps(&mut self, cx: &mut Context<Self>) {
        if let Some(r) = &mut self.report
            && r.dumps > 0
        {
            r.include_dumps = !r.include_dumps;
            cx.notify();
        }
    }

    /// What the report adds to the logs: settings, this machine and the open project's size,
    /// and the media names the redactor must know.
    fn report_extras(&self) -> ReportExtras {
        let machine = fc_platform::machine_info();
        let clips: usize = self
            .project
            .sequences()
            .iter()
            .flat_map(|s| s.tracks())
            .map(|t| t.clips().len())
            .sum();
        let text = format!(
            "cores: {} physical, {} logical\npower profile: {}\nvideo surface: {}\n\
             sound output: {}\nproject: {} media files, {} sequences, {clips} clips\n",
            machine.physical_cores,
            machine.logical_cpus,
            self.power_label(),
            self.video_label(),
            self.devices.sound_label(),
            self.project.media().len(),
            self.project.sequences().len(),
        );
        let mut names = vec![self.file.name().to_string()];
        for m in &self.media {
            names.push(m.name.clone());
            if let Some(file) = m.path.file_name() {
                names.push(file.to_string_lossy().into_owned());
            }
        }
        ReportExtras {
            settings: self.settings_path.clone(),
            machine: text,
            names,
        }
    }

    /// Asks where to save the report, then builds and writes it on a background thread.
    /// The crashes it reports count as dealt with once it is saved.
    pub fn save_report(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.report.take() else {
            return;
        };
        window.focus(&self.editor_focus, cx);
        cx.notify();
        let Some(diag) = self.diag.clone() else {
            return;
        };
        let extras = self.report_extras();
        let dir = dirs::desktop_dir()
            .or_else(dirs::document_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let name = diagnostics::report_file_name(&jiff::Zoned::now());
        let chosen = cx.prompt_for_new_path(&dir, Some(&name));
        self.report_task = Some(cx.spawn_in(window, async move |this, cx| {
            let chosen = chosen.await;
            let Ok(Some(chosen)) = this.update(cx, |this, cx| this.picked(chosen, cx)) else {
                return;
            };
            let dest = diagnostics::zip_path(chosen.clone());
            // The save dialog asked before replacing the name it returned, not this one.
            if dest != chosen && dest.exists() {
                let _ = this.update_in(cx, |this, window, cx| {
                    let problem = Problem {
                        title: "Framecut didn't save the diagnostic report.".to_string(),
                        detail: format!("{} already exists. Choose another name.", dest.display()),
                        retry: None,
                    };
                    this.show_problem(problem, window, cx);
                });
                return;
            }
            let _ = this.update_in(cx, |this, _, cx| {
                this.show_message("Saving the diagnostic report\u{2026}", false, cx)
            });
            let target = dest.clone();
            let result = cx
                .background_executor()
                .spawn(async move { diagnostics::write_report(&diag, &extras, &dialog, &target) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.report_task = None;
                match result {
                    Ok(report) => {
                        log::info!(
                            "diagnostic report saved: {} files, {} bytes, redacted: {}",
                            report.files.len(),
                            report.bytes,
                            report.redacted
                        );
                        this.dismiss_previous_crashes(cx);
                        let text = format!("Saved the diagnostic report to {}", dest.display());
                        this.show_notice(Notice::info(text).held(LONG_TIME), cx);
                    }
                    Err(e) => {
                        log::warn!("diagnostic report failed: {e}");
                        let problem = Problem {
                            title: "Framecut couldn't save the diagnostic report.".to_string(),
                            detail: format!("{}: {e}.", dest.display()),
                            retry: None,
                        };
                        this.show_problem(problem, window, cx);
                    }
                }
            });
        }));
    }

    /// At startup: earlier sessions that ended without a clean quit are offered for a report
    /// in the alert bar.
    pub(crate) fn offer_crash_report(&mut self) {
        let Some(diag) = &self.diag else {
            return;
        };
        let crashes = diag.previous_crashes();
        if let Some(text) = diagnostics::crash_text(&crashes) {
            log::warn!(
                "{} earlier session(s) ended without a clean quit",
                crashes.len()
            );
            self.alerts.set(AlertKind::PreviousCrash, text);
        }
    }

    /// The startup alert's Dismiss, and a saved report: the crashed sessions are not reported
    /// again.
    pub fn dismiss_previous_crashes(&mut self, cx: &mut Context<Self>) {
        if let Some(diag) = &self.diag
            && let Err(e) = diag.dismiss_previous_crashes()
        {
            log::warn!("can't dismiss the earlier crashes: {e}");
        }
        if self.alerts.clear(AlertKind::PreviousCrash) {
            cx.notify();
        }
    }

    /// "Help: Write crash dumps (on / off)": the operating system writes a dump when Framecut
    /// crashes (Windows Error Reporting), kept on this computer for diagnostic reports.
    pub fn toggle_crash_dumps(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let on = !self.crash_dumps;
        match diagnostics::apply_crash_dumps(self.diag.as_ref(), on) {
            Ok(()) => {
                self.crash_dumps = on;
                self.save_settings();
                log::info!("crash dumps {}", if on { "on" } else { "off" });
                let text = if on {
                    "Crash dumps are on: if Framecut crashes, Windows keeps a dump on this \
                     computer for a diagnostic report."
                } else {
                    "Crash dumps are off."
                };
                self.show_notice(Notice::info(text).held(LONG_TIME), cx);
            }
            Err(e) => {
                log::warn!("crash dumps: {e}");
                self.show_message(
                    format!("Can't change the crash dump setting: {e}"),
                    true,
                    cx,
                );
            }
        }
    }
}
