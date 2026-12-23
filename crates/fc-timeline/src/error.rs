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
    #[error("{0} is used by clips on a timeline")]
    MediaInUse(MediaId),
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
    /// The frame rate can change only while [`crate::Sequence::frame_rate_is_free`].
    #[error("the frame rate can only change while the timeline has no shots")]
    SequenceNotEmpty,
    #[error("{0} Hz is not a supported audio sample rate")]
    InvalidSampleRate(u32),
    /// An edit would give a clip more of something than a project file may hold
    /// ([`crate::LoadLimits`]), so the project could not be saved.
    #[error("the clip would have more {what} than the {limit} a project file holds")]
    TooComplex { what: &'static str, limit: u64 },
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
    /// A time beyond [`crate::MAX_TIME`] either way, so far from any real footage that frame,
    /// sample and tick numbers computed from it could overflow.
    #[error("{0} is beyond the longest time Framecut supports")]
    TimeOutOfRange(Time),
    /// A ripple would move `moved` by a different amount than `partner`, a clip linked to it,
    /// and change how their picture and sound line up (a J- or L-cut's sound left behind by
    /// its picture, say). Include the linked clips in the edit, or unlink them first.
    #[error("the ripple would move {moved} out of sync with its linked {partner}")]
    BreaksSync { moved: ClipId, partner: ClipId },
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
    /// The file is not a Framecut project at all: a movie, a picture, a LUT, another
    /// program's file. Loading stops after reading its first bytes.
    #[error("not a Framecut project: {0}")]
    NotAProject(NotProject),
    /// Larger than any project Framecut writes ([`crate::LoadLimits::max_bytes`]).
    #[error("the file is {size} bytes, more than the {limit} bytes Framecut reads as a project")]
    TooLarge { size: u64, limit: u64 },
    /// More of something than [`crate::LoadLimits`] allows.
    #[error("the project has more {what} than the {limit} Framecut reads")]
    TooComplex { what: &'static str, limit: u64 },
    /// Projects are saved only to names ending in `.framecut` ([`crate::PROJECT_EXTENSION`]).
    #[error("{} is not a project file name; project files end in .framecut", .path.display())]
    NotProjectPath { path: PathBuf },
    /// A save would have replaced `path`, which is not a Framecut project. Nothing was
    /// written.
    #[error("{} is not a Framecut project ({reason}); it was left as it is", .path.display())]
    WouldReplace { path: PathBuf, reason: NotProject },
    /// The app's [`crate::SaveFs::is_protected`] says `path` is one of the project's source
    /// files (an original, a proxy, a LUT), whatever name it goes by. Nothing was written.
    #[error("{} is a source file of the project; it was left as it is", .path.display())]
    Protected { path: PathBuf },
    /// Saving to a new name ([`crate::Expect::New`]) found a Framecut project there. Nothing
    /// was written; ask before replacing it ([`crate::Expect::AnyProject`]).
    #[error("{} already exists", .path.display())]
    Exists { path: PathBuf },
    /// The file is not what Framecut last read or wrote ([`crate::Expect::Unchanged`]):
    /// another program or another Framecut changed it (`gone`: moved or deleted it), or it
    /// changed while this save was being written. Nothing was replaced; ask before saving
    /// over it ([`crate::Expect::AnyProject`]).
    #[error("{} changed on disk since Framecut last read or saved it", .path.display())]
    ChangedOnDisk { path: PathBuf, gone: bool },
}

/// Why a file is not a Framecut project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotProject {
    /// Nothing in it, or only spaces.
    Empty,
    /// Binary data: a movie, a picture, a sound.
    Binary,
    /// Text that is not a project, such as a LUT or another program's settings.
    Text,
    /// JSON without the `format_version` every project starts with.
    NoVersion,
    /// Larger than any project ([`crate::LoadLimits::max_bytes`]).
    TooLarge,
    /// A folder.
    Folder,
}

impl std::fmt::Display for NotProject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NotProject::Empty => "the file is empty",
            NotProject::Binary => "it holds binary data, such as a movie or a picture",
            NotProject::Text => "it holds other text, such as a LUT",
            NotProject::NoVersion => "it is JSON without a project format version",
            NotProject::TooLarge => "it is larger than any project",
            NotProject::Folder => "it is a folder",
        })
    }
}
