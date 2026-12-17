use std::path::PathBuf;

use fc_media::MediaError;

/// Why a waveform could not be made. Messages are for people; match on the variant.
#[derive(Debug, thiserror::Error)]
pub enum WaveformError {
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("stream {stream} of {path} is not audio")]
    NotAudio { path: PathBuf, stream: u32 },
    /// The provider returned blocks this summary can't take, such as a format change mid-stream.
    #[error("unusable audio: {0}")]
    Format(String),
    #[error("cancelled")]
    Cancelled,
}
