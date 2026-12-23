use std::path::PathBuf;

use fc_core::MediaId;
use fc_media::MediaError;

/// Errors from the catalog. Messages are for people; match on the variant.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// A provider failed to probe or decode.
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The file probed fine but holds neither video nor audio.
    #[error("{0} has no audio or video stream")]
    NotMedia(PathBuf),
    /// Neither what the file says nor what is in it tells how long it is, without which nothing
    /// of it can be put into a film: pictures saved without a container, or a copy that lacks
    /// the index at the end.
    #[error("{0} doesn't say when its pictures are shown")]
    NoLength(PathBuf),
    /// The file's name or one of its folders' is not valid Unicode, which neither a saved
    /// project nor every provider can hold.
    #[error("the path {0:?} is not valid Unicode")]
    NotUnicode(PathBuf),
    /// The operation needs a video stream.
    #[error("{0} has no video stream")]
    NoVideo(PathBuf),
    /// The decoded picture uses a pixel layout the CPU thumbnail path cannot read.
    #[error("pixel layout {0} is not supported for thumbnails")]
    PixelLayout(String),
    #[error("{0} is not in the catalog")]
    UnknownMedia(MediaId),
    #[error("{0} is already in the catalog")]
    DuplicateId(MediaId),
    #[error(transparent)]
    Profile(#[from] fc_color::ProfileError),
    #[error("cancelled")]
    Cancelled,
    /// A bug or a provider failure that panicked; the message is the panic's.
    #[error("internal error: {0}")]
    Internal(String),
}

impl CatalogError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> CatalogError {
        let path = path.into();
        if source.kind() == std::io::ErrorKind::NotFound {
            CatalogError::Media(MediaError::NotFound(path))
        } else {
            CatalogError::Io { path, source }
        }
    }
}
