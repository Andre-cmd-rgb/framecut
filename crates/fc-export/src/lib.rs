//! Export: render a range of a timeline from the original media and write a delivery file.
//!
//! An [`ExportJob`] holds an immutable snapshot of a sequence, a range, a [`Preset`] and an
//! output path. [`export`] renders every output frame from the originals through a
//! [`FrameRenderer`] (the same grade shader as the viewer), mixes the sound with
//! [`fc_playback::TimelineAudio`], encodes through the provider registry, then checks the
//! written file by probing it ([`Validation`]) and only then moves it into place. A failed,
//! cancelled or invalid export leaves no file at the output path.
//!
//! - **Presets never change silently.** [`available_presets`] reports, before anything
//!   starts, which presets have a working encoder on this machine and why the others don't.
//!   An export whose encoder is missing fails with [`ExportError::PresetUnavailable`]; it
//!   never writes another format instead.
//! - **Power.** The job runs within the [`fc_power::PowerProfile`]'s export thread budget
//!   ([`export_threads`]); [`suggests_queueing`] tells the UI to offer queueing on battery.
//! - **Exact time.** Output frame `i` shows timeline time `start + i / rate`; sound is cut
//!   at exact sample positions derived from the same rational times, so it never drifts.
//! - **Portable.** Nothing here names a codec library, GPU API or OS, except the Windows
//!   renderer glue in [`d3d11`], which wires the platform adapter to [`FrameRenderer`].

mod cursor;
mod error;
mod job;
mod preset;
mod render;
mod run;
mod validate;

#[cfg(windows)]
pub mod d3d11;

pub use error::ExportError;
pub use job::{
    CancelToken, ExportContext, ExportFiles, ExportJob, ExportThreads, ExportWork, export_threads,
    suggests_queueing,
};
pub use preset::{Preset, PresetStatus, REC709_LIMITED, available_presets};
pub use render::FrameRenderer;
pub use run::{
    ExportEvent, ExportHandle, ExportProgress, ExportReport, PARTIAL_MARKER, StageTimes, export,
    is_partial_of,
};
pub use validate::{AudioCheck, Validation};
