//! Project and timeline model for Framecut.
//!
//! Owns source media references, multi-track sequences, edits with undo and redo, and
//! versioned project files. Its contract with the rest of the app: given a timeline time,
//! return the source times, the visible video layers (top to bottom) and the audible ranges.
//! There is no codec, GPU, UI or OS code here, so everything runs in plain tests.
//!
//! - All times are exact [`fc_core::Time`] values. A clip's source times are seconds from the
//!   start of its media (0 is the first presentation time). The media catalog maps them to
//!   stream timestamps, including stream start offsets.
//! - Every change to a sequence goes through [`Project::apply`] with an [`Edit`]. Each applied
//!   edit is one undo step. A failed edit returns an [`EditError`] and changes nothing.
//!   [`Project::preview`] shows what an edit would do (for drags) without applying it.
//! - [`Sequence`] clones are cheap (tracks are shared copy-on-write), so playback and export
//!   can hold an immutable snapshot while editing continues.
//! - Compositing: [`Transition`]s join adjacent clips on a track, generator clips
//!   ([`Generator`]) draw titles and colors, and clips carry an [`Opacity`] or a [`Gain`] with
//!   fades. [`Sequence::composite_at`] and [`Sequence::audio_parts`] report what to blend and
//!   mix; [`Sequence::at`] and [`Sequence::audible`] remain for single-layer playback.

mod composite;
mod edit;
mod error;
mod file;
mod generator;
mod history;
mod levels;
mod math;
mod model;
mod query;
mod transition;
mod validate;

pub use composite::{
    AudioPart, ClipLayer, Composite, Envelope, LayerContent, Ramp, TransitionLayer, VideoLayer,
};
pub use edit::{Created, Edge, Edit, NewClip, Placement};
pub use error::{EditError, FileError};
pub use file::DroppedTransition;
pub use generator::{ClipSource, Generator, NO_MEDIA};
pub use history::DEFAULT_UNDO_LIMIT;
pub use levels::{Gain, Opacity};
pub use model::{
    Clip, FormatVersion, LinkGroup, MediaRef, Operation, Project, Sequence, Track, TrackFlags,
    TrackKind,
};
pub use query::{AudibleRange, Layer, Moment};
pub use transition::{Alignment, Transition, TransitionId, TransitionKind, TransitionSpec};
