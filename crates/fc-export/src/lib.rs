//! Export: render a range of a timeline from the original media and write a delivery file.
//!
//! An [`ExportJob`] holds an immutable snapshot of a sequence, a range, a [`Preset`] and an
//! output path. [`preflight`] checks the whole range first and reports every problem at once.
//! [`export`] then renders each output frame from the originals: the same frame plans as
//! playback ([`fc_playback::plan`]: layers, transitions, titles, grades), drawn by a
//! [`FrameRenderer`]. It mixes the sound with [`fc_playback::TimelineAudio`], encodes through
//! the provider registry, then checks the written file by probing it ([`Validation`]) and only
//! then moves it into place. A failed, cancelled or invalid export leaves no file at the
//! output path; one that crashed leaves a temporary file that the next export removes
//! ([`sweep_leftovers`]).
//!
//! - **Nothing is substituted.** A missing original, LUT or sound, an effect this version
//!   can't apply, or a clip longer than its source stops the export with the clip, what is
//!   wrong and where; it never becomes a frozen picture, silence or another color.
//! - **Presets never change silently.** [`available_presets`] reports, before anything
//!   starts, which presets have a working encoder on this machine and why the others don't.
//!   An export whose encoder is missing fails with [`ExportError::PresetUnavailable`]; it
//!   never writes another format instead.
//! - **Power.** The job runs within the [`fc_power::PowerProfile`]'s export thread budget
//!   ([`export_threads`]), and within its [`ExportShare`] of that while other work needs the
//!   machine too, which may change at any time; [`suggests_queueing`] tells the UI to offer
//!   queueing on battery.
//! - **Exact time.** Output frame `i` shows timeline time `start + i / rate`; sound is cut
//!   at exact sample positions derived from the same rational times, so it never drifts.
//! - **Portable.** Nothing here names a codec library, GPU API or OS, except the Windows
//!   renderer glue in [`d3d11`], which wires the platform adapter to [`FrameRenderer`].
//!   [`CpuFrameRenderer`] draws the same pictures without a GPU, slower.

mod coverage;
mod cpu;
mod error;
mod files;
mod job;
mod preflight;
mod preset;
mod render;
mod run;
mod validate;

#[cfg(windows)]
pub mod d3d11;

pub use cpu::CpuFrameRenderer;
pub use error::ExportError;
pub use files::{PARTIAL_MARKER, is_partial_of, sweep_leftovers};
pub use job::{
    CancelToken, ExportContext, ExportFiles, ExportJob, ExportShare, ExportThreads, ExportWork,
    MayReplace, export_threads, suggests_queueing,
};
pub use preflight::{Preflight, Problem, ProblemKind, estimated_bytes, preflight};
pub use preset::{Preset, PresetStatus, REC709_LIMITED, available_presets};
pub use render::FrameRenderer;
pub use run::{ExportEvent, ExportHandle, ExportProgress, ExportReport, StageTimes, export};
pub use validate::{AudioCheck, Validation};
