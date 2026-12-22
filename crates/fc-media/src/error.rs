use std::path::PathBuf;

use fc_core::Time;

/// What is wrong at a damaged place in a stream (see [`MediaError::Damaged`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DamageKind {
    /// A packet the decoder refused, or one whose data is cut short or missing.
    Undecodable,
    /// A picture or block of sound that decoded with errors: part of it is wrong.
    Corrupt,
    /// A picture whose packet was read never came out of the decoder.
    Missing,
    /// The data ends before the last packet the container lists.
    EndsEarly,
}

impl std::fmt::Display for DamageKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DamageKind::Undecodable => "a packet can't be decoded",
            DamageKind::Corrupt => "it decoded with errors",
            DamageKind::Missing => "a picture is missing",
            DamageKind::EndsEarly => "the data ends before the container says it does",
        })
    }
}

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
    /// The file is damaged, and the session was asked to say so
    /// ([`crate::DamagePolicy::Report`], which describes what counts). `at` is the damaged
    /// place in the stream's own presentation time, as near as the decoder tells.
    #[error("stream {stream} is damaged at {at}: {kind} ({detail})")]
    Damaged {
        stream: u32,
        at: Time,
        kind: DamageKind,
        /// The provider's own words, for logs and details.
        detail: String,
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

    /// The file is damaged there (see [`MediaError::Damaged`]).
    pub fn is_damage(&self) -> bool {
        matches!(self, MediaError::Damaged { .. })
    }
}
