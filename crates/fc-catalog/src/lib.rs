//! Framecut's media catalog.
//!
//! The catalog knows every source a project uses: what each file is, when it was recorded,
//! which camera proxy stands in for it, how to convert its colors, what its thumbnail looks
//! like and where it went if it moved. It works only through the [`fc_media::ProviderRegistry`]
//! and [`fc_color::ProfileRegistry`] it is given, so it never names a codec library, camera
//! vendor or operating system, and it builds on every platform.
//!
//! - [`discover`]: folders to candidate files. Extensions are only hints; the probe decides.
//!   Camera proxies in a `Proxy/` subfolder are paired, never imported on their own.
//! - [`Importer`]: probes through an on-disk [`ProbeCache`] (keyed by path, size, modified
//!   time and provider versions), so re-importing is instant, and reports each clip through
//!   an [`ImportJob`]'s channel as soon as it is probed.
//! - [`pairing`]: proxy checks in two stages, metadata then decoded first/last timestamps, and
//!   the [`TimeMapping`] from original to proxy time once verified.
//! - [`day`]: the recording day from local-time tags, the camera clip name or UTC tags.
//! - [`location`]: where a clip was recorded, from the position cameras write into its tags.
//! - [`suggest`]: input profile suggestion from color tags and raw container tags, and the
//!   [`ProfileDiagnosis`] that says whether a profile is known, assumed or unsupported (HDR).
//! - [`thumbnail`]: small display-ready pictures through `fc_color`'s reference pipeline,
//!   cached on disk, requested with priority and cancellation through a [`Thumbnailer`].
//! - [`identity`]: each original's [`SourceIdentity`] (size, duration, stream layout,
//!   creation tag and a hash of its first and last 64 KiB), saved with the project through
//!   [`SavedSource`], and [`Importer::check_source`]: is the file at a path still that source?
//! - [`relink`]: finding moved or renamed originals by identity, as proposals for the user
//!   to review, and the [`Invalidation`] a relink causes.
//! - [`Catalog`]: the entries by stable [`fc_core::MediaId`], with user overrides kept apart
//!   from probed data, grouped by recording day.
//!
//! # Work and power
//!
//! Work runs on short-lived threads that exit when their queue is empty; nothing polls.
//! Everything starts with the workers the [`fc_power::PowerProfile`] it is given allows and
//! takes another number while it runs, at the next job boundary:
//!
//! - Probing a folder starts with `background_threads` workers in every profile and always
//!   keeps one, since the user asked for the import and a probe reads only headers.
//! - Decoding timestamps to verify proxies runs only when the profile allows offscreen work
//!   (plugged in), and otherwise on demand. Cached results are used in every profile.
//! - Thumbnails, visible ones and others, run on as many [`fc_power::Workers`] as they are
//!   given, one decoder thread each, and wait while they get none.

pub mod cache;
pub mod catalog;
pub mod day;
pub mod discover;
pub mod error;
pub mod file;
mod hash;
pub mod identity;
pub mod import;
pub mod location;
pub mod pairing;
mod pool;
pub mod qoi;
pub mod relink;
pub mod suggest;
pub mod thumbnail;

#[cfg(test)]
mod test_support;

pub use cache::{ProbeCache, ProbeKey, ProbeRecord, providers_key};
pub use catalog::{
    Catalog, CatalogEntry, DayGroup, EntryWarning, PreviewSource, SavedSource, SourceRole,
    UserOverrides,
};
pub use day::{CalendarDate, DaySource, RecordingDay};
pub use discover::DiscoveryHints;
pub use error::CatalogError;
pub use file::{FileStamp, FileTime, SourceFile};
pub use identity::{
    IdentityCheck, IdentityDifference, SourceCheck, SourceIdentity, StreamSignature,
};
pub use import::{
    FailureKind, ImportControl, ImportEvent, ImportJob, ImportOptions, ImportSummary, ImportedClip,
    Importer, SkipReason, VerifyPolicy,
};
pub use location::Location;
pub use pairing::{
    FrameSpan, PairingIssue, PairingStatus, PictureShape, ProxyPairing, Side, TimeMapping,
};
pub use relink::{Invalidation, LostSource, MatchQuality, RelinkCandidate, RelinkProposal};
pub use suggest::{
    AssumedBasis, ExportGate, KnownBasis, ProfileDiagnosis, ProfileSuggestion, SuggestionReason,
    UnsupportedColor,
};
pub use thumbnail::{
    Thumbnail, ThumbnailCache, ThumbnailColor, ThumbnailEvent, ThumbnailPriority, ThumbnailSize,
    ThumbnailSpec, ThumbnailTicket, Thumbnailer,
};
