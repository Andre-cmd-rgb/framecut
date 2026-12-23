//! `framecut-setup`: installs Framecut for the current user, no administrator rights needed.
//! The same program, without program files, is the installation's `uninstall.exe`.
//!
//! ```text
//! Framecut-Setup.exe                     install, update, or (same version) repair/uninstall
//!   --quiet                              no dialogs; the result is the exit code (lib.rs `exit`)
//!   --dir <folder>                       install somewhere else (new installations only)
//!   --log <file>                         append what happened to a log file
//!   --allow-downgrade                    with --quiet: replace a newer installed version
//! uninstall.exe --uninstall [--quiet]    remove Framecut; projects, settings, caches stay
//! uninstall.exe --repair [--quiet]       restore missing or damaged files (from setup\)
//! uninstall.exe --maintain               ask: Repair or Uninstall (Add/Remove Programs' Modify)
//! uninstall.exe --verify [--quiet]       check every file's SHA-256 against manifest.txt
//! ```
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("framecut-setup runs on Windows only");
    std::process::exit(fc_installer::exit::USAGE);
}

#[cfg(windows)]
fn main() {
    std::process::exit(app::main());
}

#[cfg(windows)]
mod app {
    use std::cmp::Ordering;
    use std::ffi::OsString;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write as _;
    use std::path::{Path, PathBuf};

    use fc_installer::files::{self, CopyFile};
    use fc_installer::layout::{self, APP_EXE, LAUNCHER, SETUP_CACHE, UNINSTALLER, fixed};
    use fc_installer::manifest::{Depth, Manifest};
    use fc_installer::payload::Payload;
    use fc_installer::win::dialog::{self, Answer, Dialog, Dismiss, Icon, ProgressSink};
    use fc_installer::win::register::{self, Installed};
    use fc_installer::win::{self, OnlyOne};
    use fc_installer::{exit, version};

    const TITLE: &str = "Framecut Setup";
    const INSTALL: i32 = 101;
    const REPAIR: i32 = 102;
    const UNINSTALL: i32 = 103;
    const RETRY: i32 = 104;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Mode {
        #[default]
        Install,
        Uninstall,
        Repair,
        Maintain,
        Verify,
    }

    #[derive(Debug, Default)]
    struct Options {
        mode: Mode,
        quiet: bool,
        dir: Option<PathBuf>,
        log: Option<PathBuf>,
        allow_downgrade: bool,
    }

    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
        let mut o = Options::default();
        while let Some(arg) = args.next() {
            let s = arg.to_string_lossy().to_ascii_lowercase();
            let mut value = |name: &str| {
                args.next()
                    .map(PathBuf::from)
                    .ok_or_else(|| format!("{name} needs a value"))
            };
            match s.as_str() {
                "--quiet" | "/s" | "/quiet" => o.quiet = true,
                "--dir" => o.dir = Some(value("--dir")?),
                "--log" => o.log = Some(value("--log")?),
                "--allow-downgrade" => o.allow_downgrade = true,
                "--uninstall" => o.mode = Mode::Uninstall,
                "--repair" => o.mode = Mode::Repair,
                "--maintain" => o.mode = Mode::Maintain,
                "--verify" => o.mode = Mode::Verify,
                _ => return Err(format!("unknown option {}", arg.to_string_lossy())),
            }
        }
        Ok(o)
    }

    /// Dialogs (unless quiet) and the log file.
    struct Ui {
        quiet: bool,
        log: Option<File>,
    }

    impl Ui {
        fn log(&mut self, line: &str) {
            if let Some(f) = &mut self.log {
                let _ = writeln!(f, "{line}");
            }
        }

        fn ask(&mut self, d: Dialog) -> Answer {
            if self.quiet {
                return Answer {
                    button: d.default_button,
                    checked: false,
                };
            }
            dialog::show(&Dialog { title: TITLE, ..d })
        }

        /// Logs the failure, shows it unless quiet, and returns `code`.
        fn fail(
            &mut self,
            code: i32,
            instruction: &str,
            content: &str,
            details: Option<&str>,
        ) -> i32 {
            self.log(&format!(
                "error {code}: {instruction} {content} {}",
                details.unwrap_or("")
            ));
            if !self.quiet {
                dialog::error(TITLE, instruction, content, details);
            }
            code
        }

        fn done(&mut self, instruction: &str, content: &str) {
            self.log(instruction);
            if !self.quiet {
                dialog::show(&Dialog {
                    title: TITLE,
                    instruction,
                    content,
                    dismiss: Dismiss::Close,
                    ..Dialog::default()
                });
            }
        }

        /// Waits until no other setup or uninstaller is open. `None` when the user gives up (or,
        /// quiet, right away).
        fn claim(&mut self) -> Option<OnlyOne> {
            loop {
                if let Some(alone) = OnlyOne::claim() {
                    return Some(alone);
                }
                self.log("another setup is running");
                if self.quiet {
                    return None;
                }
                let a = self.ask(Dialog {
                    instruction: "Framecut Setup is already open",
                    content: "Finish or close the other window of Framecut Setup, then choose Retry.",
                    buttons: &[(RETRY, "Retry")],
                    default_button: RETRY,
                    icon: Icon::Warning,
                    ..Dialog::default()
                });
                if a.button != RETRY {
                    return None;
                }
            }
        }

        /// Waits until Framecut in `dir` isn't running. False when the user gives up (or, quiet,
        /// after a moment).
        fn wait_until_closed(&mut self, dir: &Path) -> bool {
            loop {
                let running = [APP_EXE, LAUNCHER]
                    .iter()
                    .any(|p| win::is_in_use(&fixed(p).under(dir)));
                if !running {
                    return true;
                }
                self.log("Framecut is running");
                if self.quiet {
                    return false;
                }
                let a = self.ask(Dialog {
                    instruction: "Close Framecut to continue",
                    content: "Framecut is running. Save your work and close it, then choose Retry.",
                    buttons: &[(RETRY, "Retry")],
                    default_button: RETRY,
                    icon: Icon::Warning,
                    ..Dialog::default()
                });
                if a.button != RETRY {
                    return false;
                }
            }
        }
    }

    pub fn main() -> i32 {
        win::init_process();
        let mut opts = match parse(std::env::args_os().skip(1)) {
            Ok(o) => o,
            Err(e) => {
                dialog::error(TITLE, "Unknown option", &e, Some(USAGE));
                return exit::USAGE;
            }
        };
        let log = opts
            .log
            .as_ref()
            .and_then(|p| OpenOptions::new().create(true).append(true).open(p).ok());
        let mut ui = Ui {
            quiet: opts.quiet,
            log,
        };
        // Started by a double click in the installation's folder, that is the current folder,
        // and Windows deletes no folder that is somebody's current one: uninstalling would
        // leave it. So be somewhere else, once `--dir` no longer depends on it.
        opts.dir = opts.dir.map(|d| abs(&d));
        let _ = std::env::set_current_dir(win::system_dir());
        ui.log(&format!(
            "framecut-setup {} {opts:?}",
            env!("CARGO_PKG_VERSION"),
        ));
        // Verifying only reads. Anything else has the installation to itself, from the first look
        // at what is installed on.
        let _alone = if opts.mode == Mode::Verify {
            None
        } else {
            match ui.claim() {
                Some(alone) => Some(alone),
                None => {
                    return if ui.quiet {
                        exit::RUNNING
                    } else {
                        cancelled(&mut ui)
                    };
                }
            }
        };
        remove_old_uninstallers();
        let code = match opts.mode {
            Mode::Install => install(&opts, &mut ui),
            Mode::Repair => match installed_dir(&opts) {
                Some(dir) => repair(&mut ui, &dir),
                None => not_installed(&mut ui, &opts),
            },
            Mode::Uninstall => match installed_dir(&opts) {
                Some(dir) => uninstall(&mut ui, &dir),
                None => not_installed(&mut ui, &opts),
            },
            Mode::Maintain => match installed_dir(&opts) {
                Some(dir) => maintain(&mut ui, &dir),
                None => not_installed(&mut ui, &opts),
            },
            Mode::Verify => match installed_dir(&opts) {
                Some(dir) => verify(&mut ui, &dir),
                None => not_installed(&mut ui, &opts),
            },
        };
        ui.log(&format!("exit {code}"));
        code
    }

    const USAGE: &str = "Framecut-Setup.exe [--quiet] [--dir <folder>] [--log <file>] [--allow-downgrade]\n\
                         uninstall.exe --uninstall | --repair | --maintain | --verify [--quiet] [--log <file>]";

    fn not_installed(ui: &mut Ui, opts: &Options) -> i32 {
        let content = match &opts.dir {
            Some(dir) => format!(
                "{} holds no installation of Framecut, so nothing there was changed.",
                abs(dir).display()
            ),
            None => "There is no installation of Framecut for this account.".to_string(),
        };
        ui.fail(exit::FAILED, "Framecut isn't installed", &content, None)
    }

    fn own_exe() -> PathBuf {
        std::env::current_exe().unwrap_or_default()
    }

    /// Whether `dir` is the installation registered in Add/Remove Programs.
    fn is_registered(dir: &Path) -> bool {
        register::installed().is_some_and(|r| win::same_path(&r.dir, dir))
    }

    /// The installation to act on: `--dir`, the folder this `uninstall.exe` sits in, or the
    /// registered one. Only a folder with a readable `manifest.txt`, or the registered one, is
    /// an installation: uninstall and repair never act on any other folder.
    fn installed_dir(opts: &Options) -> Option<PathBuf> {
        if let Some(dir) = &opts.dir {
            let dir = abs(dir);
            return (Manifest::read(&dir).is_ok() || is_registered(&dir)).then_some(dir);
        }
        let exe = own_exe();
        if let Some(dir) = exe.parent()
            && exe
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(UNINSTALLER))
            && Manifest::read(dir).is_ok()
        {
            return Some(dir.to_path_buf());
        }
        register::installed().map(|i| i.dir)
    }

    /// Why Framecut can't be installed in `dir`, if it can't.
    fn check_folder(dir: &Path, manifest: &Manifest) -> Result<(), String> {
        let text = dir.as_os_str().to_string_lossy();
        if dir.to_str().is_none() {
            return Err(format!(
                "{text} contains characters Windows can't record for an installation. Choose another folder."
            ));
        }
        if !dir.is_absolute() {
            return Err(format!(
                "{text} isn't a full path. Choose a folder such as C:\\Users\\you\\Programs\\Framecut."
            ));
        }
        // Compare the folder as spelled and as Windows reaches it (8.3 names, junctions).
        let real = win::resolve(dir);
        let either = |f: &dyn Fn(&Path) -> bool| f(dir) || f(&real);
        if either(&|d: &Path| win::is_network(d)) {
            return Err("Install Framecut on this computer, not on a network path.".into());
        }
        if dir.parent().is_none() || real.parent().is_none() {
            return Err("Choose a folder, not the root of a drive.".into());
        }
        if let Some(data) = win::data_dirs().into_iter().find(|d| {
            either(&|p: &Path| win::is_within(p, d) || win::is_within(p, &win::resolve(d)))
        }) {
            return Err(format!(
                "{} holds Framecut's autosaves, settings or caches. Choose another folder.",
                data.display()
            ));
        }
        if let Some(windows) = std::env::var_os("SystemRoot")
            && either(&|p: &Path| win::is_within(p, Path::new(&windows)))
        {
            return Err("Choose a folder outside the Windows folder.".into());
        }
        if win::shared_dirs().iter().any(|d| {
            either(&|p: &Path| win::same_path(p, d) || win::same_path(p, &win::resolve(d)))
        }) {
            return Err(format!(
                "{text} holds other things. Choose a folder of its own for Framecut, such as {}.",
                dir.join(layout::DEFAULT_DIR_NAME).display()
            ));
        }
        if dir.is_file() {
            return Err(format!("{text} is a file."));
        }
        // Both spellings: a short (8.3) name can stand for a much longer path.
        for root in [dir, real.as_path()] {
            if let Some((path, len)) = files::too_long(root, manifest)
                .into_iter()
                .max_by_key(|(_, len)| *len)
            {
                return Err(format!(
                    "The folder's path is too long: {} would be {len} characters, and Windows can't \
                     start programs from paths longer than {}. Choose a shorter folder.",
                    path.under(root).display(),
                    layout::MAX_FULL_PATH
                ));
            }
        }
        Ok(())
    }

    /// Where to install: the folder asked for (`--dir`), else where Framecut is installed, else
    /// (`None`) the default folder. There is one installation for each user, so asking for
    /// another folder is an error, with the one there is; unless that one is gone (its folder
    /// was deleted, or its drive isn't connected), or nobody could install or uninstall any more.
    fn choose_dir(
        asked: Option<PathBuf>,
        registered: Option<&Installed>,
    ) -> Result<Option<PathBuf>, &Installed> {
        match (asked, registered) {
            (Some(d), Some(r)) if !win::same_path(&d, &r.dir) && !win::is_gone(&r.dir) => Err(r),
            (Some(d), _) => Ok(Some(d)),
            (None, Some(r)) if !win::is_drive_missing(&r.dir) => Ok(Some(r.dir.clone())),
            (None, _) => Ok(None),
        }
    }

    enum Kind {
        Install,
        Update(String),
        Same,
        Downgrade(String),
    }

    fn install(opts: &Options, ui: &mut Ui) -> i32 {
        let exe = own_exe();
        let payload = match Payload::open(&exe) {
            Ok(Some(p)) => p,
            // The installed uninstall.exe, started without options: offer what it can do.
            Ok(None) => {
                return match installed_dir(opts) {
                    Some(dir) => maintain(ui, &dir),
                    None => ui.fail(
                        exit::FAILED,
                        "This setup has no program files",
                        "Download Framecut again and run the setup you downloaded.",
                        None,
                    ),
                };
            }
            Err(e) => {
                return ui.fail(
                    exit::FAILED,
                    "The setup can't be read",
                    &e.to_string(),
                    None,
                );
            }
        };
        let manifest = payload.manifest();
        let registered = register::installed();
        let dir = match choose_dir(opts.dir.as_deref().map(abs), registered.as_ref()) {
            Ok(Some(dir)) => dir,
            Ok(None) => match win::default_install_dir() {
                Ok(d) => d,
                Err(e) => {
                    return ui.fail(exit::FAILED, "No folder for programs", &e.to_string(), None);
                }
            },
            Err(r) => {
                return ui.fail(
                    exit::BAD_FOLDER,
                    "Framecut is already installed",
                    &format!(
                        "Framecut {} is installed in {}. Uninstall it first to install somewhere else.",
                        r.version,
                        r.dir.display()
                    ),
                    None,
                );
            }
        };
        let (registered, elsewhere) = match registered {
            Some(r) if win::same_path(&r.dir, &dir) => (Some(r), None),
            other => (None, other),
        };
        if let Some(r) = &elsewhere {
            ui.log(&format!("{} is registered, but not there", r.dir.display()));
        }
        if let Err(why) = check_folder(&dir, &manifest) {
            return ui.fail(
                exit::BAD_FOLDER,
                "Framecut can't be installed in this folder",
                &why,
                None,
            );
        }
        // Without a manifest saying what belongs to an installation, only a folder that is
        // empty (or holds what an interrupted run of this setup left) is used.
        if Manifest::read(&dir).is_err()
            && let Some(file) = files::foreign_file(&dir, &manifest)
        {
            return ui.fail(
                exit::BAD_FOLDER,
                "Framecut can't be installed in this folder",
                &format!(
                    "{} already holds files that aren't Framecut's, such as {}. Setup never replaces or \
                     removes files it didn't install. Choose an empty folder, or a new one such as {}.",
                    dir.display(),
                    file.display(),
                    dir.join(layout::DEFAULT_DIR_NAME).display()
                ),
                None,
            );
        }
        // An installation the registry doesn't know (its entry was removed) still counts.
        let installed_version = registered
            .map(|r| r.version)
            .or_else(|| Manifest::read(&dir).ok().map(|m| m.version));
        let kind = match installed_version {
            None => Kind::Install,
            Some(old) => match version::compare(&payload.version, &old) {
                Ordering::Greater => Kind::Update(old),
                Ordering::Equal => Kind::Same,
                Ordering::Less => Kind::Downgrade(old),
            },
        };
        let v = payload.version.clone();
        let place = dir.display().to_string();
        let verb = match &kind {
            Kind::Install => {
                let mut content = format!(
                    "Framecut will be installed for your account in:\n{place}\n\n\
                     No administrator rights are needed. Setup never changes your projects or media."
                );
                if let Some(r) = elsewhere.filter(|r| win::is_drive_missing(&r.dir)) {
                    content.push_str(&format!(
                        "\n\nThe Framecut {} in {} can't be reached: its drive isn't connected. To update \
                         that one instead, connect the drive and start this setup again.",
                        r.version,
                        r.dir.display()
                    ));
                }
                let a = ui.ask(Dialog {
                    instruction: &format!("Install Framecut {v}"),
                    content: &content,
                    buttons: &[(INSTALL, "Install")],
                    default_button: INSTALL,
                    ..Dialog::default()
                });
                if a.button != INSTALL {
                    return cancelled(ui);
                }
                "Installing"
            }
            Kind::Update(old) => {
                let content = format!(
                    "Framecut in {place} will be updated. Your projects, settings, autosaves and caches are kept."
                );
                let a = ui.ask(Dialog {
                    instruction: &format!("Update Framecut {old} to {v}"),
                    content: &content,
                    buttons: &[(INSTALL, "Update")],
                    default_button: INSTALL,
                    ..Dialog::default()
                });
                if a.button != INSTALL {
                    return cancelled(ui);
                }
                "Updating"
            }
            Kind::Same if !ui.quiet => {
                let a = ui.ask(Dialog {
                    instruction: &format!("Framecut {v} is already installed"),
                    content: &format!("It is in {place}."),
                    buttons: &[
                        (REPAIR, "Repair\nCheck every file and restore any that are missing or damaged."),
                        (UNINSTALL, "Uninstall\nRemove Framecut. Your projects, settings and caches are kept."),
                    ],
                    links: true,
                    default_button: REPAIR,
                    ..Dialog::default()
                });
                match a.button {
                    REPAIR => "Repairing",
                    UNINSTALL => return uninstall_confirmed(ui, &dir),
                    _ => return cancelled(ui),
                }
            }
            Kind::Same => "Repairing",
            Kind::Downgrade(newer) => {
                if ui.quiet && !opts.allow_downgrade {
                    return ui.fail(
                        exit::NEWER_INSTALLED,
                        "A newer Framecut is installed",
                        &format!("Framecut {newer} is installed; this setup has {v}. Use --allow-downgrade to replace it."),
                        None,
                    );
                }
                let content = format!(
                    "Framecut {newer} is installed in {place}. Replace it with the older {v}? Projects saved \
                     by a newer version may not open in an older one."
                );
                let label = format!("Install {v}");
                let a = ui.ask(Dialog {
                    instruction: "A newer Framecut is installed",
                    content: &content,
                    buttons: &[(INSTALL, label.as_str())],
                    default_button: if ui.quiet { INSTALL } else { dialog::CANCEL },
                    icon: Icon::Warning,
                    ..Dialog::default()
                });
                if a.button != INSTALL {
                    return cancelled(ui);
                }
                "Installing"
            }
        };
        let copies = [CopyFile {
            path: fixed(SETUP_CACHE),
            from: exe,
        }];
        put_files(ui, &dir, &payload, verb, &copies)
    }

    fn abs(dir: &Path) -> PathBuf {
        std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf())
    }

    fn cancelled(ui: &mut Ui) -> i32 {
        ui.log("cancelled; nothing changed");
        exit::CANCELLED
    }

    /// Unpacks, swaps and registers; the common part of install, update and repair.
    fn put_files(
        ui: &mut Ui,
        dir: &Path,
        payload: &Payload,
        verb: &str,
        copies: &[CopyFile],
    ) -> i32 {
        if !ui.wait_until_closed(dir) {
            return if ui.quiet {
                exit::RUNNING
            } else {
                cancelled(ui)
            };
        }
        let v = payload.version.clone();
        ui.log(&format!("{verb} {v} in {}", dir.display()));
        let work = |sink: &ProgressSink| {
            files::install(dir, payload, copies, &|| sink.cancelled(), &mut |p| {
                sink.set(p.done, p.total)
            })
        };
        let result = if ui.quiet {
            work(&ProgressSink::none())
        } else {
            dialog::with_progress(
                TITLE,
                &format!("{verb} Framecut {v}"),
                &format!("{verb} files in {}…", dir.display()),
                work,
            )
        };
        let outcome = match result {
            Ok(o) => o,
            Err(files::Error::Cancelled) => {
                ui.log("cancelled while unpacking; nothing changed");
                return exit::CANCELLED;
            }
            Err(e @ files::Error::Incomplete { .. }) => {
                return ui.fail(
                    exit::INCOMPLETE,
                    "Framecut couldn't be installed completely",
                    "A file couldn't be put in place, and not every change could be undone. Close \
                     programs that may use Framecut's files (or wait for your antivirus software), \
                     then run the setup again to repair it. Your projects and settings are not affected.",
                    Some(&e.to_string()),
                );
            }
            Err(e) => {
                return ui.fail(
                    exit::FAILED,
                    "Framecut couldn't be installed",
                    "Nothing was changed: the installed version (if any) is as it was.",
                    Some(&e.to_string()),
                );
            }
        };
        ui.log(&format!(
            "wrote {} files, {} unchanged, removed {}",
            outcome.written.len(),
            outcome.unchanged,
            outcome.removed.len()
        ));
        for path in &outcome.written {
            ui.log(&format!("  wrote {path}"));
        }
        for path in &outcome.removed {
            ui.log(&format!("  removed {path}"));
        }
        for path in &outcome.leftovers {
            ui.log(&format!("  left {} (in use)", path.display()));
        }
        let cache_size = fs::metadata(fixed(SETUP_CACHE).under(dir))
            .map(|m| m.len())
            .unwrap_or(0);
        let size = payload.manifest().total_size() + cache_size;
        if let Err(e) = register::register(dir, &v, size) {
            return ui.fail(
                exit::INCOMPLETE,
                "Framecut's files are in place, but Windows couldn't register it",
                "The Start menu shortcut, the .framecut file type or the Add/Remove Programs entry may be \
                 missing. Run the setup again to retry.",
                Some(&e.to_string()),
            );
        }
        ui.log("registered");
        if !ui.quiet {
            let done = match verb {
                "Repairing" => format!("Framecut {v} is repaired"),
                "Updating" => format!("Framecut is updated to {v}"),
                _ => format!("Framecut {v} is installed"),
            };
            let a = dialog::show(&Dialog {
                title: TITLE,
                instruction: &done,
                content: "Start it from the Start menu, or open a .framecut project.",
                check: Some(("Start Framecut now", true)),
                dismiss: Dismiss::Close,
                ..Dialog::default()
            });
            if a.checked {
                let launcher = fixed(LAUNCHER).under(dir);
                if let Err(e) = win::start(&launcher, &[], dir) {
                    ui.log(&format!("couldn't start {}: {e}", launcher.display()));
                }
            }
        }
        exit::OK
    }

    fn repair(ui: &mut Ui, dir: &Path) -> i32 {
        let exe = own_exe();
        let cached = fixed(SETUP_CACHE).under(dir);
        let payload = match Payload::open(&exe) {
            Ok(Some(p)) => Ok(p),
            _ => Payload::open(&cached)
                .map_err(|e| e.to_string())
                .and_then(|p| p.ok_or_else(|| "no program files".into())),
        };
        let payload = match payload {
            Ok(p) => p,
            Err(e) => {
                return ui.fail(
                    exit::FAILED,
                    "Repair needs the Framecut setup",
                    "The copy of the setup kept for repairs is missing or damaged. Download Framecut again \
                     and run its setup; your projects and settings are kept.",
                    Some(&e),
                );
            }
        };
        let copies = [CopyFile {
            path: fixed(SETUP_CACHE),
            from: payload.path().to_path_buf(),
        }];
        put_files(ui, dir, &payload, "Repairing", &copies)
    }

    fn maintain(ui: &mut Ui, dir: &Path) -> i32 {
        let version = Manifest::read(dir).map(|m| m.version).unwrap_or_default();
        let a = ui.ask(Dialog {
            instruction: &format!("Framecut {version}"),
            content: &format!("Installed in {}.", dir.display()),
            buttons: &[
                (
                    REPAIR,
                    "Repair\nCheck every file and restore any that are missing or damaged.",
                ),
                (
                    UNINSTALL,
                    "Uninstall\nRemove Framecut. Your projects, settings and caches are kept.",
                ),
            ],
            links: true,
            default_button: REPAIR,
            ..Dialog::default()
        });
        match a.button {
            REPAIR => repair(ui, dir),
            UNINSTALL => uninstall_confirmed(ui, dir),
            _ => cancelled(ui),
        }
    }

    fn verify(ui: &mut Ui, dir: &Path) -> i32 {
        let manifest = match Manifest::read(dir) {
            Ok(m) => m,
            Err(e) => {
                return ui.fail(
                    exit::DAMAGED,
                    "Framecut's manifest can't be read",
                    &e.to_string(),
                    None,
                );
            }
        };
        let problems = manifest.check(dir, Depth::Contents, |_| true);
        if problems.is_empty() {
            ui.done(
                &format!(
                    "All {} files of Framecut {} are intact",
                    manifest.entries.len(),
                    manifest.version
                ),
                "",
            );
            return exit::OK;
        }
        let list: Vec<String> = problems.iter().map(|p| p.to_string()).collect();
        ui.fail(
            exit::DAMAGED,
            "Some of Framecut's files are missing or damaged",
            "Repair restores them.",
            Some(&list.join("\n")),
        )
    }

    fn uninstall(ui: &mut Ui, dir: &Path) -> i32 {
        let version = Manifest::read(dir).map(|m| m.version).unwrap_or_default();
        let content = format!(
            "Framecut will be removed from {}. Your projects, settings, autosaves and caches stay on this computer.",
            dir.display()
        );
        let a = ui.ask(Dialog {
            instruction: &format!("Uninstall Framecut {version}?"),
            content: &content,
            buttons: &[(UNINSTALL, "Uninstall")],
            default_button: UNINSTALL,
            ..Dialog::default()
        });
        if a.button != UNINSTALL {
            return cancelled(ui);
        }
        uninstall_confirmed(ui, dir)
    }

    fn uninstall_confirmed(ui: &mut Ui, dir: &Path) -> i32 {
        if !ui.wait_until_closed(dir) {
            return if ui.quiet {
                exit::RUNNING
            } else {
                cancelled(ui)
            };
        }
        ui.log(&format!("uninstalling from {}", dir.display()));
        // What to remove: the manifest, else (only for the registered installation, whose
        // manifest was lost) the cached setup's list, else the fixed names.
        let manifest = Manifest::read(dir).ok();
        if manifest.is_none() && !is_registered(dir) {
            return ui.fail(
                exit::FAILED,
                "Framecut isn't installed here",
                &format!(
                    "{} holds no manifest.txt, so it isn't a Framecut installation. Nothing was changed.",
                    dir.display()
                ),
                None,
            );
        }
        let manifest = manifest
            .or_else(|| {
                Payload::open(&fixed(SETUP_CACHE).under(dir))
                    .ok()
                    .flatten()
                    .map(|p| p.manifest())
            })
            .unwrap_or_else(|| Manifest {
                version: String::new(),
                entries: [LAUNCHER, APP_EXE, UNINSTALLER]
                    .iter()
                    .map(|p| fc_installer::Entry {
                        path: fixed(p),
                        size: 0,
                        sha256: [0; 32],
                    })
                    .collect(),
            });
        let mut problems = register::unregister(dir);
        // A running program can't be deleted, but it can be renamed: move this uninstaller out
        // of the folder so the folder can go.
        let exe = own_exe();
        if win::is_within(&exe, dir)
            && let Err(e) = move_out(&exe, dir)
        {
            problems.push(format!("{}: {e}", exe.display()));
        }
        let removal = files::remove(dir, &manifest);
        for (path, e) in &removal.failed {
            problems.push(format!("{path}: {e}"));
        }
        for p in &problems {
            ui.log(&format!("  couldn't remove {p}"));
        }
        ui.log(&format!(
            "removed {} files; folder removed: {}",
            removal.removed, removal.folder_removed
        ));
        if !problems.is_empty() {
            return ui.fail(
                exit::INCOMPLETE,
                "Framecut was removed, but some parts were left",
                &format!("You can delete what is left in {} yourself.", dir.display()),
                Some(&problems.join("\n")),
            );
        }
        let mut content = String::from(
            "Your projects, settings, autosaves and caches were kept. To remove those too, delete the \
             Framecut folders in %APPDATA% and %LOCALAPPDATA%.",
        );
        if !removal.folder_removed {
            content.push_str(&format!(
                "\n\n{} still holds files Framecut didn't install; they were left as they are.",
                dir.display()
            ));
        }
        ui.done("Framecut is uninstalled", &content);
        exit::OK
    }

    const OLD_UNINSTALLER_PREFIX: &str = "Framecut-uninstall-";

    /// Renames the running uninstaller out of `dir`: into the temporary folder, or next to
    /// `dir` when that is on another drive. It is deleted the next time a setup runs.
    fn move_out(exe: &Path, dir: &Path) -> std::io::Result<()> {
        let name = format!("{OLD_UNINSTALLER_PREFIX}{}.tmp", std::process::id());
        match fs::rename(exe, std::env::temp_dir().join(&name)) {
            Ok(()) => Ok(()),
            Err(_) => fs::rename(exe, dir.parent().unwrap_or(dir).join(format!(".{name}"))),
        }
    }

    /// Deletes uninstallers earlier uninstalls moved out of their folder (see `move_out`).
    fn remove_old_uninstallers() {
        let mut places = vec![std::env::temp_dir()];
        if let Ok(dir) = win::default_install_dir()
            && let Some(parent) = dir.parent()
        {
            places.push(parent.to_path_buf());
        }
        for place in places {
            let Ok(items) = fs::read_dir(&place) else {
                continue;
            };
            for item in items.flatten() {
                let name = item.file_name();
                let name = name.to_string_lossy();
                let name = name.trim_start_matches('.');
                if name.starts_with(OLD_UNINSTALLER_PREFIX) && name.ends_with(".tmp") {
                    let _ = fs::remove_file(item.path());
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_options() {
            let args =
                ["--quiet", "--dir", r"C:\Ü x", "--LOG", "l.txt", "--repair"].map(OsString::from);
            let o = parse(args.into_iter()).unwrap();
            assert!(o.quiet);
            assert_eq!(o.mode, Mode::Repair);
            assert_eq!(o.dir.as_deref(), Some(Path::new(r"C:\Ü x")));
            assert_eq!(o.log.as_deref(), Some(Path::new("l.txt")));
            assert!(parse([OsString::from("--dir")].into_iter()).is_err());
            assert!(parse([OsString::from("--what")].into_iter()).is_err());
            assert!(parse([OsString::from("/S")].into_iter()).unwrap().quiet);
        }

        #[test]
        fn refuses_unusable_folders() {
            let m = Manifest {
                version: "1".into(),
                entries: vec![],
            };
            assert!(check_folder(Path::new("relative"), &m).is_err());
            assert!(check_folder(Path::new(r"\\server\share\Framecut"), &m).is_err());
            assert!(check_folder(Path::new(r"C:\"), &m).is_err());
            let windows = std::env::var("SystemRoot").unwrap();
            assert!(check_folder(&Path::new(&windows).join("Framecut"), &m).is_err());
            for data in win::data_dirs() {
                assert!(check_folder(&data.join("Programs"), &m).is_err());
            }
            let long = PathBuf::from(format!(r"C:\{}", "d".repeat(240)));
            assert!(check_folder(&long, &m).unwrap_err().contains("too long"));
            assert!(
                check_folder(Path::new(r"C:\Users\Ünïcødé 测试\Programs\Framecut"), &m).is_ok()
            );
            // The user's own folders and Windows' program folders themselves: refused, however
            // they are spelled; a folder inside one is fine.
            for shared in win::shared_dirs() {
                assert!(check_folder(&shared, &m).is_err(), "{}", shared.display());
                let upper = PathBuf::from(shared.to_string_lossy().to_uppercase());
                assert!(check_folder(&upper, &m).is_err(), "{}", upper.display());
            }
            let docs = std::env::var("USERPROFILE").unwrap() + r"\Documents";
            assert!(check_folder(&Path::new(&docs).join("Framecut"), &m).is_ok());
            let default = win::default_install_dir().unwrap();
            assert!(check_folder(&default, &m).is_ok());
            // Names Windows can't store in the registry as given.
            use std::os::windows::ffi::OsStringExt;
            let mut bad = OsString::from(r"C:\Users\x");
            bad.push(OsString::from_wide(&[0xD800]));
            assert!(check_folder(Path::new(&bad), &m).is_err());
        }

        /// An installation on a USB disk that isn't plugged in, or whose folder was deleted,
        /// can't be uninstalled: it holds up no other.
        #[test]
        fn an_installation_out_of_reach_holds_up_no_other() {
            let dir = std::env::temp_dir().join(format!("fc-setup-place-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let at = |dir: &Path| Installed {
                dir: dir.to_path_buf(),
                version: "1.0.0".into(),
            };
            let new = PathBuf::from(r"C:\Somewhere else\Framecut");
            assert_eq!(choose_dir(None, None), Ok(None));
            assert_eq!(choose_dir(Some(new.clone()), None), Ok(Some(new.clone())));

            let here = at(&dir);
            assert_eq!(choose_dir(None, Some(&here)), Ok(Some(dir.clone())));
            assert_eq!(
                choose_dir(Some(dir.clone()), Some(&here)),
                Ok(Some(dir.clone()))
            );
            assert_eq!(choose_dir(Some(new.clone()), Some(&here)), Err(&here));

            let deleted = at(&dir.join("deleted"));
            assert_eq!(
                choose_dir(None, Some(&deleted)),
                Ok(Some(dir.join("deleted")))
            );
            assert_eq!(
                choose_dir(Some(new.clone()), Some(&deleted)),
                Ok(Some(new.clone()))
            );

            let missing = ('D'..='Z')
                .map(|letter| PathBuf::from(format!(r"{letter}:\Framecut")))
                .find(|p| win::is_drive_missing(p))
                .expect("a free drive letter");
            let unplugged = at(&missing);
            assert_eq!(choose_dir(None, Some(&unplugged)), Ok(None));
            assert_eq!(
                choose_dir(Some(new.clone()), Some(&unplugged)),
                Ok(Some(new))
            );
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn only_installations_are_acted_on() {
            let dir = std::env::temp_dir().join(format!("fc-setup-dir-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(UNINSTALLER), b"someone's").unwrap();
            let opts = Options {
                dir: Some(dir.clone()),
                ..Options::default()
            };
            assert_eq!(
                installed_dir(&opts),
                None,
                "no manifest: not an installation"
            );
            let manifest = Manifest {
                version: "1.0.0".into(),
                entries: vec![],
            };
            fs::write(dir.join(layout::MANIFEST), manifest.to_text()).unwrap();
            assert_eq!(installed_dir(&opts), Some(dir.clone()));
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
