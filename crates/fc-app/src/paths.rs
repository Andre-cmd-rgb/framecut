//! Where Framecut keeps its own files: settings in the user's config folder, autosaved copies
//! and logs in the local data folder, probe and thumbnail caches in the cache folder, each in
//! a `Framecut` folder.
//!
//! `FRAMECUT_DATA_DIR` puts all of them in one folder instead (settings and data in it,
//! caches in its `Cache` folder): for checks and tests that run the app and must never touch
//! the user's own settings, autosaved copies or logs.

use std::path::PathBuf;

/// The variable that moves every Framecut folder.
pub const DATA_DIR_VAR: &str = "FRAMECUT_DATA_DIR";

fn overridden() -> Option<PathBuf> {
    std::env::var_os(DATA_DIR_VAR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `<config dir>/Framecut`: settings.
pub fn config_dir() -> Option<PathBuf> {
    overridden().or_else(|| dirs::config_dir().map(|d| d.join("Framecut")))
}

/// `<local data dir>/Framecut`: autosaved copies and logs, which stay on this machine.
pub fn data_dir() -> Option<PathBuf> {
    overridden().or_else(|| dirs::data_local_dir().map(|d| d.join("Framecut")))
}

/// `<cache dir>/Framecut`: probe, thumbnail and waveform caches (`cache_limits.rs` keeps them
/// small). Safe to delete.
pub fn cache_dir() -> Option<PathBuf> {
    match overridden() {
        Some(dir) => Some(dir.join("Cache")),
        None => dirs::cache_dir().map(|d| d.join("Framecut")),
    }
}

/// `<local data dir>/Framecut/Logs`: rotating logs and session markers (`fc-diag`).
pub fn logs_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("Logs"))
}
