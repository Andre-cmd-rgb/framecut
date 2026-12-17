use std::path::PathBuf;

use fc_core::MediaId;
use fc_media::MediaError;

/// Why an export did not produce a file. Messages are for people; match on the variant.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// No working encoder for the preset on this machine. Nothing was written.
    #[error("{preset} is not available on this machine: {reason}")]
    PresetUnavailable {
        preset: &'static str,
        reason: String,
    },
    #[error("nothing to export: the range holds no frames")]
    EmptyRange,
    /// The original of a clip in the range can't be found. Relink it, then export again.
    #[error("the original of {0} is offline; relink it before exporting")]
    MediaOffline(MediaId),
    #[error("{0} already exists")]
    OutputExists(PathBuf),
    #[error("refusing to write over source media {0}")]
    WouldOverwriteSource(PathBuf),
    #[error("decoding {path}: {message}")]
    Decode { path: PathBuf, message: String },
    #[error("rendering: {0}")]
    Render(String),
    #[error("writing: {0}")]
    Write(#[from] MediaError),
    /// The file was written but doesn't match what was asked for; it was deleted.
    #[error("the written file failed validation: {0}")]
    Validation(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("export cancelled")]
    Cancelled,
}
