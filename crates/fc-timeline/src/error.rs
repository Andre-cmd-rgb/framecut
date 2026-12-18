//! Error types.

use std::path::PathBuf;

use fc_core::{ClipId, FrameRate, MediaId, Rational, Time, TrackId};

use crate::{Edge, FormatVersion, TrackKind, TransitionId};

/// Why an edit was refused. A refused edit leaves the project unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EditError {
    #[error("sequence {0} does not exist")]
    NoSuchSequence(usize),
    #[error("{0} does not exist")]
    NoSuchTrack(TrackId),
    #[error("{0} does not exist")]
    NoSuchClip(ClipId),
    #[error("{0} is not in the project")]
    NoSuchMedia(MediaId),
    #[error("the edit names no tracks or clips")]
    NoTarget,
    #[error("{0} is named more than once")]
    DuplicateTrack(TrackId),
    #[error("{0} is locked")]
    TrackLocked(TrackId),
    #[error("{track} is not a {expected} track")]
    WrongTrackKind { track: TrackId, expected: TrackKind },
    #[error("{first} and {second} would overlap on {track}")]
    Overlap {
        track: TrackId,
        first: ClipId,
        second: ClipId,
    },
    #[error("a clip must last longer than zero")]
    EmptyClip,
    #[error("speed must be positive, got {0}")]
    InvalidSpeed(Rational),
    #[error("{0} is before the start of the timeline")]
    NegativeTime(Time),
    #[error("source range {start}..{end} is outside {media}")]
    OutsideMedia {
        media: MediaId,
        start: Time,
        end: Time,
    },
    #[error("{at} is not inside {clip}")]
    NotInsideClip { clip: ClipId, at: Time },
    #[error("linking needs at least two clips")]
    LinkNeedsTwo,
    /// Two linked trims on one track, or a link across the ripple boundary on a
    /// trimmed track, would require shifting and keeping the same material.
    #[error("the linked clips cannot stay in sync across this cut")]
    RippleConflict(TrackId),
    #[error("operation {id} appears more than once on {clip}")]
    DuplicateOperation { clip: ClipId, id: u64 },
    #[error("{0} is used more than once")]
    DuplicateId(String),
    #[error("time arithmetic overflowed")]
    Overflow,
    #[error("{0} is not a supported sequence frame rate")]
    InvalidFrameRate(FrameRate),
    #[error("{0} Hz is not a supported audio sample rate")]
    InvalidSampleRate(u32),
    #[error("saved IDs reach {0}, beyond the supported range")]
    IdOutOfRange(u64),
    #[error("no clip starts where {0} ends")]
    NotAdjacent(ClipId),
    #[error("{0} is already on that cut")]
    TransitionExists(TransitionId),
    #[error("{0} does not exist")]
    NoSuchTransition(TransitionId),
    #[error("a transition must last longer than zero")]
    EmptyTransition,
    #[error("{0} joins clips that do not meet on its track")]
    TransitionNotAdjacent(TransitionId),
    /// The part of `transition` on `clip`, with the clip's other transition, would be longer
    /// than the clip. After a cut inside the transition `clip` may be the new piece, which
    /// the refused edit did not keep.
    #[error("{transition} does not fit in {clip}")]
    TransitionDoesNotFit {
        transition: TransitionId,
        clip: ClipId,
    },
    /// The source material beyond `clip`'s edit point (its handle) is shorter than the part
    /// of the transition that plays it. Times are timeline durations.
    #[error(
        "{transition} needs {needed} beyond the {edge:?} point of {clip}, which has {available}"
    )]
    NotEnoughHandles {
        transition: TransitionId,
        clip: ClipId,
        edge: Edge,
        needed: Time,
        available: Time,
    },
    #[error("{0} is not a generator clip")]
    NotAGenerator(ClipId),
    #[error("generator {0:?} has invalid parameters")]
    InvalidGenerator(String),
    #[error("opacity of {clip} must be between 0 and 1")]
    InvalidOpacity { clip: ClipId },
    #[error("gain of {clip} must be finite and at most +24 dB")]
    InvalidGain { clip: ClipId },
    #[error("fades of {clip} must not be negative or together longer than the clip")]
    InvalidFade { clip: ClipId },
}

/// Why a project could not be saved or loaded.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FileError {
    #[error("cannot {action} {}: {source}", .path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("project file is not valid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("project file has no readable format_version")]
    MissingVersion,
    #[error(
        "project format {found} is newer than this Framecut supports ({supported}); update Framecut to open it"
    )]
    NewerVersion {
        found: FormatVersion,
        supported: FormatVersion,
    },
    #[error("project format {0} is not supported")]
    UnsupportedVersion(FormatVersion),
    #[error("project is inconsistent: {0}")]
    Invalid(#[source] EditError),
}
