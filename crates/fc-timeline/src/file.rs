//! Project files: versioned JSON, saved atomically with a backup of the previous file.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::FileError;
use crate::model::{FormatVersion, Project};

impl Project {
    /// The project as pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, FileError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Reads a project from JSON.
    ///
    /// Refuses newer major versions, keeps unknown operations and fields, checks the timeline
    /// invariants and makes sure new IDs never collide with saved ones.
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
    /// copies the previous file to [`Project::backup_path`], then renames the new file into
    /// place. If anything fails, the previous file is left as it was.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), FileError> {
        let json = self.to_json()?;
        write_atomic(path.as_ref(), json.as_bytes())
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Project, FileError> {
        let path = path.as_ref();
        let json = fs::read_to_string(path).map_err(io("read", path))?;
        Project::from_json(&json)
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
    let tmp = with_suffix(path, &format!(".{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = File::create(&tmp).map_err(io("create", &tmp))?;
        file.write_all(bytes).map_err(io("write", &tmp))?;
        file.sync_all().map_err(io("flush", &tmp))?;
        drop(file);
        if path.is_file() {
            let backup = Project::backup_path(path);
            fs::copy(path, &backup).map_err(io("back up to", &backup))?;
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

/// Flushes the directory entry where the platform allows opening a directory as a file.
/// Elsewhere (Windows) this does nothing; the rename is still atomic.
fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && let Ok(dir) = File::open(dir)
    {
        let _ = dir.sync_all();
    }
}
