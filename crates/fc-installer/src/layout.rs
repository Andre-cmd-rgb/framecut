//! Where things live in an installation, and the relative paths the manifest and payload use.

use std::fmt;
use std::path::{Path, PathBuf};

/// The product name in the Start menu, Add/Remove Programs and dialogs.
pub const PRODUCT: &str = "Framecut";
/// The launcher. The Start menu shortcut and the `.framecut` association start it.
pub const LAUNCHER: &str = "Framecut.exe";
/// The folder holding the app and the FFmpeg DLLs it imports.
pub const APP_DIR: &str = "app";
/// The app itself, inside [`APP_DIR`].
pub const APP_EXE: &str = "app/framecut.exe";
/// The setup without program files: uninstall, repair (from [`SETUP_CACHE`]) and modify.
pub const UNINSTALLER: &str = "uninstall.exe";
/// Every installed file with its size and SHA-256.
pub const MANIFEST: &str = "manifest.txt";
/// A copy of the full setup that installed this version, so Repair works offline. Not in the
/// manifest: it is the setup itself, written next to the files it carries.
pub const SETUP_CACHE: &str = "setup/Framecut-Setup.exe";
/// Where a new version is unpacked before it replaces the old one.
pub const STAGING: &str = ".setup-new";
/// Where replaced files wait until the update has finished (and come back from on failure).
pub const BACKUP: &str = ".setup-old";
/// Default folder name under the per-user program files folder.
pub const DEFAULT_DIR_NAME: &str = "Framecut";
/// The application user model ID on the Start menu shortcut. When the app sets the same ID on
/// its process, the taskbar groups its window with the shortcut, and pinning it relaunches
/// through the launcher.
pub const APP_USER_MODEL_ID: &str = "Framecut.Framecut";
/// The file type the app opens.
pub const PROJECT_EXTENSION: &str = ".framecut";
/// The ProgID behind [`PROJECT_EXTENSION`].
pub const PROJECT_PROG_ID: &str = "Framecut.Project";

/// The longest full path (in UTF-16 units, without the terminating NUL) an installed file may
/// have. Windows starts programs and loads DLLs only from paths shorter than `MAX_PATH` (260),
/// whatever the long-path setting says.
pub const MAX_FULL_PATH: usize = 259;

/// Whether `name` (one path component) is a folder setup itself creates and removes again:
/// [`STAGING`], [`BACKUP`], or `BACKUP-<n>`. Nothing else in a folder is ever removed as a
/// whole.
pub fn is_work_folder(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == STAGING
        || name == BACKUP
        || name
            .strip_prefix(BACKUP)
            .and_then(|n| n.strip_prefix('-'))
            .is_some_and(|n| !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Names Windows maps to devices in every folder (`NUL`, `con.txt`, `COM1`…).
fn is_device_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.len() == 4
        && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

/// A validated path relative to the installation folder: `/`-separated, no empty, `.` or `..`
/// components, no drive or stream (`:`), no device names, nothing a Windows file name can't
/// hold. Uninstall removes exactly these paths under the installation folder, so nothing a
/// manifest names can point outside it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath(String);

#[derive(Debug, thiserror::Error)]
#[error("not a relative installation path: {0:?}")]
pub struct BadPath(pub String);

impl RelPath {
    /// Accepts `/` or `\` separators.
    pub fn new(path: &str) -> Result<RelPath, BadPath> {
        let norm = path.replace('\\', "/");
        let bad = || BadPath(path.to_string());
        if norm.is_empty() {
            return Err(bad());
        }
        for part in norm.split('/') {
            let invalid_char = part
                .chars()
                .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 32);
            if part.is_empty()
                || part == "."
                || part == ".."
                || invalid_char
                || part.ends_with(' ')
                || part.ends_with('.')
                || is_device_name(part)
            {
                return Err(bad());
            }
        }
        Ok(RelPath(norm))
    }

    /// The `/`-separated form.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The `\`-separated form, as shown to Windows users.
    pub fn display_windows(&self) -> String {
        self.0.replace('/', "\\")
    }

    /// The path under `root`.
    pub fn under(&self, root: &Path) -> PathBuf {
        let mut path = root.to_path_buf();
        for part in self.0.split('/') {
            path.push(part);
        }
        path
    }

    /// A key that compares the way Windows compares file names (ASCII case-insensitively,
    /// which covers every name Framecut ships).
    pub fn key(&self) -> String {
        self.0.to_ascii_lowercase()
    }

    /// Whether this path lies inside the folder `dir` (a relative folder path).
    pub fn is_inside(&self, dir: &str) -> bool {
        let s = self.0.as_bytes();
        s.len() > dir.len() && s[dir.len()] == b'/' && self.0[..dir.len()].eq_ignore_ascii_case(dir)
    }

    /// The parent folders, innermost first (`a/b/c` → `a/b`, `a`).
    pub fn parents(&self) -> impl Iterator<Item = &str> {
        let s = self.0.as_str();
        s.match_indices('/').rev().map(move |(i, _)| &s[..i])
    }

    /// The last component.
    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_windows())
    }
}

/// A fixed layout path such as [`APP_EXE`].
pub fn fixed(path: &str) -> RelPath {
    RelPath::new(path).expect("layout constants are valid relative paths")
}

/// UTF-16 length of `root\rel`, as Windows counts it.
pub fn full_path_len(root: &Path, rel: &RelPath) -> usize {
    rel.under(root)
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_are_validated() {
        assert_eq!(
            RelPath::new(r"app\avcodec-63.dll").unwrap().as_str(),
            "app/avcodec-63.dll"
        );
        assert_eq!(
            RelPath::new("licenses/Ünïcødé 测试.txt")
                .unwrap()
                .file_name(),
            "Ünïcødé 测试.txt"
        );
        for bad in [
            "",
            "/abs",
            "C:/x",
            "a//b",
            "a/../b",
            "./a",
            "a/b:stream",
            "a/",
            "trail.",
            "x?",
            "a\0b",
            "..",
            r"..\x",
            r"app\..\..\x",
            r"\\server\share\x",
            r"\\?\C:\x",
            "C:x",
            "NUL",
            "app/con.txt",
            "Com1",
            "lpt9.dll",
            "aux .txt",
        ] {
            assert!(RelPath::new(bad).is_err(), "{bad:?} should be rejected");
        }
        for fine in ["console.txt", "COM10", "com0", "nul-x.txt", "LPT"] {
            assert!(RelPath::new(fine).is_ok(), "{fine:?} should be accepted");
        }
        for layout in [
            LAUNCHER,
            APP_EXE,
            UNINSTALLER,
            MANIFEST,
            SETUP_CACHE,
            STAGING,
            BACKUP,
        ] {
            fixed(layout);
        }
    }

    #[test]
    fn only_setups_own_work_folders_count() {
        for ours in [
            ".setup-new",
            ".setup-old",
            ".SETUP-OLD",
            ".setup-old-2",
            ".setup-old-17",
        ] {
            assert!(is_work_folder(ours), "{ours}");
        }
        for theirs in [
            ".setup-",
            ".setup-mine",
            ".setup-old-",
            ".setup-old-x",
            ".setup-old-2b",
            ".setup-new2",
            ".setup-old-1234567890",
            "setup",
        ] {
            assert!(!is_work_folder(theirs), "{theirs}");
        }
    }

    #[test]
    fn folders_and_parents() {
        let p = RelPath::new("app/plugins/x.dll").unwrap();
        assert!(p.is_inside("app"));
        assert!(p.is_inside("APP"));
        assert!(p.is_inside("app/plugins"));
        assert!(!p.is_inside("ap"));
        assert!(!fixed("application.txt").is_inside("app"));
        assert_eq!(p.parents().collect::<Vec<_>>(), ["app/plugins", "app"]);
        assert_eq!(p.key(), "app/plugins/x.dll");
        assert_eq!(p.to_string(), r"app\plugins\x.dll");
    }

    #[test]
    fn full_path_length_counts_utf16_units() {
        let root = Path::new("C:/X");
        // "C:/X" + separator + "😀.txt" ("😀" is two UTF-16 units).
        assert_eq!(
            full_path_len(root, &RelPath::new("😀.txt").unwrap()),
            4 + 1 + 2 + 4
        );
    }
}
