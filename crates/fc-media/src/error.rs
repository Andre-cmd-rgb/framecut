use std::path::PathBuf;

/// Errors a provider can report. Messages are for people; match on the variant.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("file not found: {0}")]
    NotFound(PathBuf),
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// No registered provider can handle this file or stream.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// The requested path (for example hardware decoding) is not available; another may be.
    #[error("{path} unavailable: {reason}")]
    PathUnavailable { path: &'static str, reason: String },
    #[error("stream {index} not found in {file}")]
    NoSuchStream { file: PathBuf, index: u32 },
    #[error("{provider}: {message}")]
    Provider {
        provider: &'static str,
        message: String,
    },
    /// The caller cancelled the work through a [`crate::DecodeControl`]. Not a failure: the
    /// file and the decoder are fine, and the session goes on from where it stopped.
    #[error("cancelled")]
    Cancelled,
}

impl MediaError {
    /// The work was cancelled, not failed (see [`MediaError::Cancelled`]).
    pub fn is_cancelled(&self) -> bool {
        matches!(self, MediaError::Cancelled)
    }
}
