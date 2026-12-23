//! Registering an installation with Windows for the current user: the Add/Remove Programs
//! entry, the `.framecut` file type and the Start menu shortcut. All of it lives under
//! `HKEY_CURRENT_USER` and the user's Start menu, so no administrator rights are needed, and
//! [`unregister`] removes only what still points at the installation being removed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::null;

use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

use super::registry::{self, Key};
use super::{shortcut, start_menu_programs};
use crate::layout::{self, APP_USER_MODEL_ID, PRODUCT, PROJECT_EXTENSION, PROJECT_PROG_ID};

const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Framecut";

/// Made by Framecut, not by setup, while its crash dumps are on (again at every start).
const CRASH_DUMPS_KEY: &str =
    r"Software\Microsoft\Windows\Windows Error Reporting\LocalDumps\framecut.exe";

fn classes(sub: &str) -> String {
    format!(r"Software\Classes\{sub}")
}

/// The registered installation, from its Add/Remove Programs entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub dir: PathBuf,
    pub version: String,
}

pub fn installed() -> Option<Installed> {
    let key = Key::open(UNINSTALL_KEY).ok()??;
    let dir = key.get("InstallLocation").ok()??;
    let version = key.get("DisplayVersion").ok()?.unwrap_or_default();
    (!dir.is_empty()).then(|| Installed {
        dir: PathBuf::from(dir),
        version,
    })
}

/// `<Start menu>\Programs\Framecut.lnk`.
pub fn shortcut_path() -> io::Result<PathBuf> {
    Ok(start_menu_programs()?.join(format!("{PRODUCT}.lnk")))
}

/// Registers the installation in `dir` (replacing an earlier registration).
pub fn register(dir: &Path, version: &str, size_bytes: u64) -> io::Result<()> {
    let launcher = layout::fixed(layout::LAUNCHER).under(dir);
    let uninstaller = layout::fixed(layout::UNINSTALLER).under(dir);
    let (launcher, uninstaller, dir_s) = (
        launcher.display().to_string(),
        uninstaller.display().to_string(),
        dir.display().to_string(),
    );

    let arp = Key::create(UNINSTALL_KEY)?;
    arp.set("DisplayName", PRODUCT)?;
    arp.set("DisplayVersion", version)?;
    arp.set("Publisher", PRODUCT)?;
    arp.set("DisplayIcon", &format!("{launcher},0"))?;
    arp.set("InstallLocation", &dir_s)?;
    arp.set("InstallDate", &super::today())?;
    arp.set("UninstallString", &format!("\"{uninstaller}\" --uninstall"))?;
    arp.set(
        "QuietUninstallString",
        &format!("\"{uninstaller}\" --uninstall --quiet"),
    )?;
    // "Modify" offers Repair or Uninstall (Windows shows Repair only for MSI packages).
    arp.set("ModifyPath", &format!("\"{uninstaller}\" --maintain"))?;
    arp.set_dword("NoRepair", 1)?;
    arp.set_dword(
        "EstimatedSize",
        u32::try_from(size_bytes / 1024).unwrap_or(u32::MAX),
    )?;

    // `.framecut` opens with the launcher, unless another program that still exists claims the
    // type: then Framecut only joins "Open with". Other programs can add themselves there too.
    let ext = Key::create(&classes(PROJECT_EXTENSION))?;
    if may_claim(ext.get("")?.as_deref(), registry::class_exists) {
        ext.set("", PROJECT_PROG_ID)?;
    }
    drop(ext);
    Key::create(&classes(&format!(r"{PROJECT_EXTENSION}\OpenWithProgids")))?
        .set(PROJECT_PROG_ID, "")?;
    let prog = Key::create(&classes(PROJECT_PROG_ID))?;
    prog.set("", "Framecut project")?;
    prog.set("FriendlyTypeName", "Framecut project")?;
    Key::create(&classes(&format!(r"{PROJECT_PROG_ID}\DefaultIcon")))?
        .set("", &format!("{launcher},0"))?;
    Key::create(&classes(&format!(r"{PROJECT_PROG_ID}\shell\open\command")))?
        .set("", &format!("\"{launcher}\" \"%1\""))?;

    let lnk = shortcut_path()?;
    if let Some(parent) = lnk.parent() {
        fs::create_dir_all(parent)?;
    }
    shortcut::create(
        &lnk,
        Path::new(&launcher),
        dir,
        "Edit videos",
        APP_USER_MODEL_ID,
    )?;
    notify_associations();
    Ok(())
}

/// Removes what [`register`] wrote for the installation in `dir`, and Framecut's crash dump
/// setting, leaving anything that now belongs to another installation alone. Returns what
/// couldn't be removed.
pub fn unregister(dir: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    let mut note = |what: &str, r: io::Result<()>| {
        if let Err(e) = r {
            problems.push(format!("{what}: {e}"));
        }
    };
    let points_here = |value: Option<String>| value.is_some_and(|v| mentions(&v, dir));

    // The file type, if its open command starts this installation's launcher.
    let command = Key::open(&classes(&format!(r"{PROJECT_PROG_ID}\shell\open\command")))
        .ok()
        .flatten()
        .and_then(|k| k.get("").ok().flatten());
    let ours = points_here(command);
    if ours {
        note(
            "file type",
            registry::delete_tree(&classes(PROJECT_PROG_ID)),
        );
        if let Ok(Some(ext)) = Key::open(&classes(PROJECT_EXTENSION)) {
            if ext.get("").ok().flatten().as_deref() == Some(PROJECT_PROG_ID) {
                note(".framecut", ext.delete_value(""));
            }
            if let Ok(Some(open_with)) =
                Key::open(&classes(&format!(r"{PROJECT_EXTENSION}\OpenWithProgids")))
            {
                note(".framecut", open_with.delete_value(PROJECT_PROG_ID));
                if open_with.is_empty() {
                    drop(open_with);
                    note(
                        ".framecut",
                        registry::delete_tree(&classes(&format!(
                            r"{PROJECT_EXTENSION}\OpenWithProgids"
                        ))),
                    );
                }
            }
            if ext.is_empty() {
                drop(ext);
                note(
                    ".framecut",
                    registry::delete_tree(&classes(PROJECT_EXTENSION)),
                );
            }
        }
        notify_associations();
    }

    // The Add/Remove Programs entry, if it is this installation's.
    let location = Key::open(UNINSTALL_KEY)
        .ok()
        .flatten()
        .and_then(|k| k.get("InstallLocation").ok().flatten());
    let entry_ours = location.is_some_and(|l| {
        super::is_within(Path::new(&l), dir) && super::is_within(dir, Path::new(&l))
    });
    if entry_ours {
        note(
            "Add/Remove Programs entry",
            registry::delete_tree(UNINSTALL_KEY),
        );
        note("crash dump setting", registry::delete_tree(CRASH_DUMPS_KEY));
    }

    // The shortcut. It is ours by name and removed together with the registration it belongs
    // to (reading its target back would take more COM for no gain).
    if (ours || entry_ours)
        && let Ok(lnk) = shortcut_path()
        && let Err(e) = fs::remove_file(&lnk)
        && e.kind() != io::ErrorKind::NotFound
    {
        note("Start menu shortcut", Err(e));
    }
    problems
}

/// Whether setup may make `.framecut` open with Framecut, given the type's current default
/// ProgID: when there is none, it is Framecut's, or the program it names is gone (its ProgID no
/// longer exists). Another program's claim is left alone.
fn may_claim(current: Option<&str>, prog_id_exists: impl Fn(&str) -> bool) -> bool {
    match current.map(str::trim) {
        None | Some("") => true,
        Some(p) if p.eq_ignore_ascii_case(PROJECT_PROG_ID) => true,
        Some(p) => !prog_id_exists(p),
    }
}

/// Whether a registry command or icon string names a file inside `dir`.
fn mentions(value: &str, dir: &Path) -> bool {
    let path = value.trim_start_matches('"');
    let path = path.split('"').next().unwrap_or(path);
    let path = path.split(',').next().unwrap_or(path);
    super::is_within(Path::new(path.trim()), dir)
}

fn notify_associations() {
    // SAFETY: documented call with no items.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_commands_for_a_folder() {
        let dir = Path::new(r"C:\Users\Ü\AppData\Local\Programs\Framecut");
        assert!(mentions(
            r#""C:\Users\Ü\AppData\Local\Programs\Framecut\Framecut.exe" "%1""#,
            dir
        ));
        assert!(mentions(
            r"c:\users\ü\appdata\local\programs\framecut\Framecut.exe,0",
            dir
        ));
        assert!(!mentions(
            r#""C:\Users\Ü\AppData\Local\Programs\Framecut2\Framecut.exe" "%1""#,
            dir
        ));
        assert!(!mentions(r#""D:\dev\framecut.exe" "%1""#, dir));
    }

    #[test]
    fn claims_the_file_type_only_when_nobody_else_holds_it() {
        let exists = |p: &str| p == "Other.Editor";
        assert!(may_claim(None, exists));
        assert!(may_claim(Some(""), exists));
        assert!(may_claim(Some(PROJECT_PROG_ID), exists));
        assert!(may_claim(Some("framecut.project"), exists));
        assert!(
            may_claim(Some("Gone.Editor"), exists),
            "a removed program's claim"
        );
        assert!(!may_claim(Some("Other.Editor"), exists));
        assert!(registry::class_exists(".txt") || registry::class_exists("txtfile"));
        assert!(!registry::class_exists("Framecut.Test.Missing.ProgId"));
    }
}
