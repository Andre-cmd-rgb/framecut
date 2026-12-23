//! Windows distribution for Framecut: a per-user installer that needs no administrator rights,
//! a launcher that checks Framecut's files before starting it, and the packer that builds both.
//!
//! An installation (default `%LOCALAPPDATA%\Programs\Framecut`, see [`layout`]):
//!
//! ```text
//! Framecut.exe          launcher: checks app\ against manifest.txt, then starts app\framecut.exe
//! app\                  framecut.exe and the FFmpeg DLLs it imports
//! licenses\             FFmpeg's licenses, source and libraries, font licenses, Rust notices
//! uninstall.exe         the setup without program files: uninstall, repair, modify
//! setup\                a copy of the full setup, so Repair works offline
//! manifest.txt          every file above with its size and SHA-256
//! ```
//!
//! Projects, settings, autosaves and caches live elsewhere (`%APPDATA%\Framecut`,
//! `%LOCALAPPDATA%\Framecut`), so updating and uninstalling never touch them. Uninstall removes
//! only the files the manifest names.
//!
//! The portable parts (manifest, payload format, file transaction, PE reading) are plain Rust
//! and tested everywhere; [`win`] holds the Windows glue (registry, shortcut, dialogs).

pub mod files;
pub mod layout;
pub mod manifest;
pub mod notices;
pub mod payload;
pub mod pe;
pub mod version;
#[cfg(windows)]
pub mod win;

pub use layout::RelPath;
pub use manifest::{Digest, Entry, Manifest, Problem};
pub use payload::Payload;

/// Process exit codes of `framecut-setup` (and `uninstall.exe`).
pub mod exit {
    pub const OK: i32 = 0;
    pub const FAILED: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const CANCELLED: i32 = 3;
    /// Framecut, or another setup, is running; close it and try again.
    pub const RUNNING: i32 = 4;
    /// A newer version is installed and `--allow-downgrade` wasn't given.
    pub const NEWER_INSTALLED: i32 = 5;
    /// `--verify` found missing or damaged files.
    pub const DAMAGED: i32 = 6;
    /// Some files couldn't be removed (uninstall) or put in place; details in the log.
    pub const INCOMPLETE: i32 = 7;
    /// The installation folder can't be used (too long, a data folder, a network path).
    pub const BAD_FOLDER: i32 = 8;
}

/// The app's exit code when it ended before its window opened and told the user why itself
/// (`fc-app`, `no_window.rs`).
pub const APP_EXPLAINED: u32 = 70;

/// Process exit codes of the launcher when `FRAMECUT_LAUNCHER_REPORT` names a report file.
pub mod launcher_exit {
    /// Started Framecut (or, with `FRAMECUT_LAUNCHER_CHECK_ONLY`, found every file).
    pub const OK: i32 = 0;
    /// Files in `app\` are missing or differ from the manifest; Framecut wasn't started.
    pub const DAMAGED: i32 = 10;
    /// Windows couldn't load Framecut (a DLL or entry point missing).
    pub const LOADER_FAILED: i32 = 11;
    /// `app\framecut.exe` couldn't be started at all.
    pub const START_FAILED: i32 = 12;
    /// The app started but ended with an error within the first seconds (a startup crash).
    pub const EXITED: i32 = 13;
}

/// A fresh, empty folder for one test.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("fc-installer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
