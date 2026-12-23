//! `Framecut.exe`: what the Start menu shortcut and `.framecut` files start. It checks the app
//! and its FFmpeg DLLs against `manifest.txt` (existence and size: a few metadata reads), then
//! starts `app\framecut.exe` with the same arguments and no console window, and exits.
//!
//! Without it, a missing or wrong DLL shows Windows' loader error ("The code execution cannot
//! proceed because avcodec-63.dll was not found"), or worse, loads a different FFmpeg found on
//! `PATH`. With it, the user gets a dialog naming the files and a Repair button.
//!
//! It waits up to ten seconds for the app (blocked in the kernel, no polling): if Windows
//! refuses to load it in that time (a DLL or entry point missing, a damaged image), it finds
//! the missing file by walking the import tables and says which. The launcher sets
//! `SEM_FAILCRITICALERRORS`, which the app inherits, so Windows' own loader message box doesn't
//! appear first. If the app ends with an error within those seconds (a startup crash), the
//! launcher says so instead of leaving the user wondering why nothing opened.
//!
//! For tests and support: `FRAMECUT_LAUNCHER_REPORT=<file>` writes the outcome to the file
//! instead of showing dialogs (exit codes in `fc_installer::launcher_exit`), and
//! `FRAMECUT_LAUNCHER_CHECK_ONLY=1` checks without starting the app.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("the Framecut launcher runs on Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(app::main());
}

#[cfg(windows)]
mod app {
    use std::collections::{HashSet, VecDeque};
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};

    use fc_installer::launcher_exit as exit;
    use fc_installer::layout::{APP_DIR, APP_EXE, MANIFEST, SETUP_CACHE, UNINSTALLER, fixed};
    use fc_installer::manifest::{Depth, Manifest, Problem};
    use fc_installer::pe;
    use fc_installer::win;
    use fc_installer::win::dialog::{self, Dialog, Dismiss, Icon};
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetErrorMode, SEM_FAILCRITICALERRORS, SetErrorMode,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};
    use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

    const TITLE: &str = "Framecut";
    const REPAIR: i32 = 101;
    const START_ANYWAY: i32 = 102;
    /// How long to watch the app for a loader failure. Windows resolves imports before any of
    /// the app's code runs, well within this even from a slow disk.
    const WATCH_MS: u32 = 10_000;

    /// Where the outcome goes: dialogs, or a report file for tests.
    struct Out {
        report: Option<PathBuf>,
    }

    impl Out {
        fn report(&self, lines: &[String]) {
            if let Some(path) = &self.report {
                let _ = fs::write(path, lines.join("\r\n") + "\r\n");
            }
        }
    }

    pub fn main() -> i32 {
        // SAFETY: plain call; the app started below doesn't inherit it.
        unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
        let out = Out {
            report: std::env::var_os("FRAMECUT_LAUNCHER_REPORT").map(PathBuf::from),
        };
        let check_only = std::env::var_os("FRAMECUT_LAUNCHER_CHECK_ONLY").is_some();
        let exe = std::env::current_exe().unwrap_or_default();
        let root = exe.parent().unwrap_or(Path::new(".")).to_path_buf();

        let problems = match Manifest::read(&root) {
            Ok(m) => m.check(&root, Depth::Sizes, |e| e.path.is_inside(APP_DIR)),
            Err(e) => vec![Problem::Unreadable {
                path: fixed(MANIFEST),
                error: e.to_string(),
            }],
        };
        if !problems.is_empty() && !damaged(&out, &root, &problems) {
            return exit::DAMAGED;
        }
        if check_only {
            out.report(&["ok".into()]);
            return exit::OK;
        }

        // Inherited by the app: Windows reports a failed load as an exit code instead of its
        // own message box, and the launcher explains it.
        // SAFETY: plain calls.
        unsafe { SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS) };
        let app = fixed(APP_EXE).under(&root);
        let child = Command::new(&app)
            .args(std::env::args_os().skip(1).map(from_anywhere))
            // Not the folder of the project that was double-clicked: Windows refuses to rename,
            // move or eject a folder that is some program's current one, and the app would keep
            // it until it ends, long after another project was opened.
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Debug builds of the app are console programs: no console window next to it.
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                let detail = format!("{}: {e}", app.display());
                out.report(&["start-failed".into(), detail.clone()]);
                if out.report.is_none() {
                    explain(
                        &root,
                        "Framecut couldn't start",
                        "Its program file can't be started.",
                        &detail,
                    );
                }
                return exit::START_FAILED;
            }
        };
        // SAFETY: plain call; failing only means the window may open behind others.
        unsafe { AllowSetForegroundWindow(child.id()) };

        match early_exit(&mut child) {
            Some(code) if is_loader_failure(code) => {
                let missing = diagnose(&root);
                let status = format!("0x{code:08X}");
                let mut lines = vec![format!("loader-failed {status}")];
                lines.extend(missing.iter().map(|m| format!("missing {m}")));
                out.report(&lines);
                if out.report.is_none() {
                    let content = if missing.is_empty() {
                        "Windows couldn't load Framecut or one of the libraries it needs."
                            .to_string()
                    } else {
                        format!(
                            "Windows couldn't find {}.\n\nIf a file named here isn't part of Framecut, it belongs to \
                             Windows or a driver: make sure Windows is up to date.",
                            missing.join(", ")
                        )
                    };
                    let detail = format!(
                        "{} ended with {status} ({}).",
                        app.display(),
                        status_name(code)
                    );
                    explain(&root, "Framecut couldn't start", &content, &detail);
                }
                exit::LOADER_FAILED
            }
            // It couldn't open its window, and said so.
            Some(code) if code == fc_installer::APP_EXPLAINED => {
                out.report(&[format!("exited 0x{code:08X}")]);
                exit::EXITED
            }
            // Ended by itself within seconds: say so, or the user sees nothing happen.
            Some(code) if code != 0 => {
                let status = format!("0x{code:08X}");
                out.report(&[format!("exited {status}")]);
                if out.report.is_none() {
                    let content = format!(
                        "It stopped right after starting ({}). Starting it again may work; if it keeps \
                         happening, please report it with the details below.",
                        exit_name(code)
                    );
                    let detail = format!("{} ended with exit code {status}.", app.display());
                    dialog::show(&Dialog {
                        title: TITLE,
                        instruction: "Framecut closed while starting",
                        content: &content,
                        icon: Icon::Error,
                        dismiss: Dismiss::Close,
                        details: Some(&detail),
                        ..Dialog::default()
                    });
                }
                exit::EXITED
            }
            Some(_) => {
                out.report(&["exited 0x00000000".into()]);
                exit::OK
            }
            None => {
                out.report(&["started".into()]);
                exit::OK
            }
        }
    }

    /// An argument for the app, which starts in another folder: a relative path (anything but an
    /// `--option`) made absolute.
    fn from_anywhere(arg: OsString) -> OsString {
        if arg.as_encoded_bytes().starts_with(b"--") {
            return arg;
        }
        std::path::absolute(&arg).map_or(arg, PathBuf::into_os_string)
    }

    /// What an early exit code means, in words.
    fn exit_name(code: u32) -> &'static str {
        match code {
            101 => "an internal error",
            0xC000_0005 => "an access violation",
            0xC000_0374 => "heap corruption",
            0xC000_0409 => "a fatal check failed",
            0xC000_00FD => "a stack overflow",
            _ => "an error",
        }
    }

    /// Reports damaged files. True when the user chose to start anyway.
    fn damaged(out: &Out, root: &Path, problems: &[Problem]) -> bool {
        let lines: Vec<String> = problems.iter().map(|p| p.to_string()).collect();
        if out.report.is_some() {
            let mut report = vec!["damaged".to_string()];
            report.extend(lines);
            out.report(&report);
            return false;
        }
        // Different (not missing) files may be the user's own FFmpeg build, which the LGPL lets
        // them use: offer to start anyway.
        let replaced = problems
            .iter()
            .all(|p| matches!(p, Problem::WrongSize { .. } | Problem::WrongContent(_)));
        let shown: Vec<String> = lines.iter().take(8).map(|l| format!("• {l}")).collect();
        let more = if lines.len() > 8 {
            format!("\n…and {} more", lines.len() - 8)
        } else {
            String::new()
        };
        let can_repair = repair_available(root);
        let restore = if can_repair {
            "Repair puts the original files back; your projects and settings are not affected."
        } else {
            "Run the Framecut setup again (or extract the Framecut download again) to restore them; your \
             projects and settings are not affected."
        };
        let why = if replaced {
            format!(
                "If you use your own build of these libraries on purpose, choose Start anyway. Otherwise: {restore}"
            )
        } else {
            format!("Antivirus software sometimes quarantines files like these. {restore}")
        };
        let content = format!("{}{more}\n\n{why}", shown.join("\n"));
        let mut buttons = Vec::new();
        if can_repair {
            buttons.push((REPAIR, "Repair"));
        }
        if replaced {
            buttons.push((START_ANYWAY, "Start anyway"));
        }
        let a = dialog::show(&Dialog {
            title: TITLE,
            instruction: if replaced {
                "Some of Framecut's files differ from the installed version"
            } else {
                "Some of Framecut's files are missing"
            },
            content: &content,
            buttons: &buttons,
            default_button: if can_repair { REPAIR } else { dialog::CANCEL },
            icon: Icon::Warning,
            dismiss: Dismiss::Close,
            ..Dialog::default()
        });
        match a.button {
            REPAIR => {
                start_repair(root);
                false
            }
            START_ANYWAY => true,
            _ => false,
        }
    }

    /// An error dialog with a Repair button when a repair is possible.
    fn explain(root: &Path, instruction: &str, content: &str, detail: &str) {
        let can_repair = repair_available(root);
        let content = if can_repair {
            format!(
                "{content}\n\nRepair restores Framecut's own files; your projects and settings are not affected."
            )
        } else {
            content.to_string()
        };
        let buttons: &[(i32, &str)] = if can_repair {
            &[(REPAIR, "Repair")]
        } else {
            &[]
        };
        let a = dialog::show(&Dialog {
            title: TITLE,
            instruction,
            content: &content,
            buttons,
            default_button: if can_repair { REPAIR } else { dialog::CANCEL },
            icon: Icon::Error,
            dismiss: Dismiss::Close,
            details: Some(detail),
            ..Dialog::default()
        });
        if a.button == REPAIR {
            start_repair(root);
        }
    }

    fn repair_available(root: &Path) -> bool {
        fixed(UNINSTALLER).under(root).is_file() && fixed(SETUP_CACHE).under(root).is_file()
    }

    fn start_repair(root: &Path) {
        let uninstaller = fixed(UNINSTALLER).under(root);
        // This installation, even when its manifest is what's damaged (without `--dir`, the
        // uninstaller would fall back to the registered installation, which may be another).
        let args = [
            OsStr::new("--repair"),
            OsStr::new("--dir"),
            root.as_os_str(),
        ];
        if let Err(e) = win::start(&uninstaller, &args, root) {
            dialog::error(
                TITLE,
                "Repair couldn't start",
                &format!("{}: {e}", uninstaller.display()),
                None,
            );
        }
    }

    /// The app's exit code if it ended within [`WATCH_MS`].
    fn early_exit(child: &mut Child) -> Option<u32> {
        // SAFETY: the handle belongs to `child`, which outlives the wait.
        let waited = unsafe { WaitForSingleObject(child.as_raw_handle(), WATCH_MS) };
        if waited != WAIT_OBJECT_0 {
            return None;
        }
        child
            .try_wait()
            .ok()
            .flatten()
            .and_then(|s| s.code())
            .map(|c| c as u32)
    }

    const STATUS_DLL_NOT_FOUND: u32 = 0xC000_0135;
    const STATUS_ENTRYPOINT_NOT_FOUND: u32 = 0xC000_0139;
    const STATUS_ORDINAL_NOT_FOUND: u32 = 0xC000_0138;
    const STATUS_INVALID_IMAGE_FORMAT: u32 = 0xC000_007B;
    const STATUS_DLL_INIT_FAILED: u32 = 0xC000_0142;

    fn is_loader_failure(code: u32) -> bool {
        matches!(
            code,
            STATUS_DLL_NOT_FOUND
                | STATUS_ENTRYPOINT_NOT_FOUND
                | STATUS_ORDINAL_NOT_FOUND
                | STATUS_INVALID_IMAGE_FORMAT
                | STATUS_DLL_INIT_FAILED
        )
    }

    fn status_name(code: u32) -> &'static str {
        match code {
            STATUS_DLL_NOT_FOUND => "a DLL was not found",
            STATUS_ENTRYPOINT_NOT_FOUND => "a DLL lacks a function the app needs: a wrong version",
            STATUS_ORDINAL_NOT_FOUND => "a DLL lacks an ordinal the app needs: a wrong version",
            STATUS_INVALID_IMAGE_FORMAT => "a DLL or the app is damaged or for another processor",
            STATUS_DLL_INIT_FAILED => "a DLL failed to initialize",
            _ => "unknown",
        }
    }

    /// The DLLs the app needs that are neither in `app\` nor in System32, as
    /// "name (needed by module)". Follows imports through the app's own DLLs; Windows' API sets
    /// (`api-ms-…`, `ext-ms-…`) are resolved by Windows itself and skipped.
    fn diagnose(root: &Path) -> Vec<String> {
        let app_dir = root.join(APP_DIR);
        let system = win::system_dir();
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([fixed(APP_EXE).under(root)]);
        while let Some(module) = queue.pop_front() {
            let module_name = module
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let imports = match File::open(&module)
                .map_err(pe::Error::from)
                .and_then(|mut f| pe::imports(&mut f))
            {
                Ok(i) => i,
                Err(e) => {
                    missing.push(format!("{module_name} can't be read: {e}"));
                    continue;
                }
            };
            for name in imports {
                let lower = name.to_ascii_lowercase();
                if lower.starts_with("api-ms-")
                    || lower.starts_with("ext-ms-")
                    || !seen.insert(lower)
                {
                    continue;
                }
                let local = app_dir.join(&name);
                if local.is_file() {
                    queue.push_back(local);
                } else if !system.join(&name).is_file() {
                    missing.push(format!("{name} (needed by {module_name})"));
                }
            }
        }
        missing
    }
}
