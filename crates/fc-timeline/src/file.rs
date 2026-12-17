//! Project files: versioned JSON, saved atomically with a backup of the previous file.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fc_core::TrackId;
use serde_json::Value;

use crate::model::{FormatVersion, Project};
use crate::transition::Transition;
use crate::{EditError, FileError};

/// A transition that loading removed because it no longer fit its clips.
///
/// A Framecut that predates transitions (format 1.0) keeps them as unknown fields when it
/// edits a newer file, and saves them back unchanged after moving, trimming or deleting the
/// clips they join. Rather than refuse such a project, loading drops each transition whose
/// clips no longer meet or lack the handles or length it needs, and lists it here so the app
/// can tell the user. Saving the project leaves them out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedTransition {
    /// Index of the sequence it was in.
    pub sequence: usize,
    pub track: TrackId,
    /// The transition as saved.
    pub transition: Transition,
    /// Why it no longer fit: [`EditError::TransitionNotAdjacent`],
    /// [`EditError::NotEnoughHandles`] or [`EditError::TransitionDoesNotFit`].
    pub reason: EditError,
}

impl Project {
    /// The project as pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, FileError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Reads a project from JSON.
    ///
    /// Refuses newer major versions, keeps unknown operations and fields, checks the timeline
    /// invariants and makes sure new IDs never collide with saved ones. Transitions that no
    /// longer fit their clips are dropped and listed in [`Project::dropped_transitions`].
    pub fn from_json(json: &str) -> Result<Project, FileError> {
        let value: Value = serde_json::from_str(json)?;
        let version: FormatVersion = value
            .get("format_version")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .ok_or(FileError::MissingVersion)?;
        if version.major > FormatVersion::CURRENT.major {
            return Err(FileError::NewerVersion {
                found: version,
                supported: FormatVersion::CURRENT,
            });
        }
        if version.major < FormatVersion::CURRENT.major {
            // Version 1 is the first format. Migrations from older majors would go here.
            return Err(FileError::UnsupportedVersion(version));
        }
        let mut project: Project = serde_json::from_value(value)?;
        project.format_version = version.max(FormatVersion::CURRENT);
        project.validate_loaded().map_err(FileError::Invalid)?;
        Ok(project)
    }

    /// Saves atomically: writes a temporary file in the same directory, flushes it to disk,
    /// copies the previous file to [`Project::backup_path`] (also through a temporary file),
    /// then renames the new file into place. If anything fails, the previous file is left as
    /// it was. Saves may run on several threads at once; each writes its own temporary file.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), FileError> {
        let json = self.to_json()?;
        write_atomic(path.as_ref(), json.as_bytes())
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Project, FileError> {
        let path = path.as_ref();
        let json = fs::read_to_string(path).map_err(io("read", path))?;
        Project::from_json(&json)
    }

    /// Transitions loading removed because they no longer fit their clips (see
    /// [`DroppedTransition`]). Empty for a project made in this session or loaded intact.
    /// The project then differs from its file, so the app should offer to save it.
    pub fn dropped_transitions(&self) -> &[DroppedTransition] {
        &self.dropped
    }

    /// Where [`Project::save`] keeps the previous version: `<file name>.bak` next to it.
    pub fn backup_path(path: impl AsRef<Path>) -> PathBuf {
        with_suffix(path.as_ref(), ".bak")
    }
}

fn io(action: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> FileError {
    let path = path.to_path_buf();
    move |source| FileError::Io {
        action,
        path,
        source,
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), FileError> {
    if path.file_name().is_none() {
        let source = std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name");
        return Err(FileError::Io {
            action: "save to",
            path: path.to_path_buf(),
            source,
        });
    }
    let tmp = temp_path(path);
    let result = (|| {
        let mut file = File::create(&tmp).map_err(io("create", &tmp))?;
        file.write_all(bytes).map_err(io("write", &tmp))?;
        file.sync_all().map_err(io("flush", &tmp))?;
        drop(file);
        if path.is_file() {
            back_up(path)?;
        }
        fs::rename(&tmp, path).map_err(io("replace", path))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    } else {
        sync_parent(path);
    }
    result
}

/// A temporary name next to `path`, unique per call, so saves running at once (an autosave
/// and a manual save, say) never write into the same file.
fn temp_path(path: &Path) -> PathBuf {
    static SAVES: AtomicU64 = AtomicU64::new(0);
    let n = SAVES.fetch_add(1, Ordering::Relaxed);
    with_suffix(path, &format!(".{}-{n}.tmp", std::process::id()))
}

/// Copies `path` to its backup through a temporary file, so the backup is always a whole
/// file even if copying is interrupted.
fn back_up(path: &Path) -> Result<(), FileError> {
    let backup = Project::backup_path(path);
    let tmp = temp_path(&backup);
    let result = fs::copy(path, &tmp)
        .map_err(io("back up to", &tmp))
        .and_then(|_| fs::rename(&tmp, &backup).map_err(io("replace", &backup)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Flushes the directory entry where the platform allows opening a directory as a file.
/// Elsewhere (Windows) this does nothing; the rename is still atomic.
fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && let Ok(dir) = File::open(dir)
    {
        let _ = dir.sync_all();
    }
}
