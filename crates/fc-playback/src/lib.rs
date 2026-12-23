//! The playback engine.
//!
//! Given a timeline, the engine decodes only the frames that will be shown, keeps a short
//! queue ahead of the playhead and presents each frame when the clock reaches it:
//!
//! - a **decode thread** walks timeline frames ahead of the playhead and plans each one (see
//!   [`plan`]): the layers it shows, the file each comes from (proxy or original, per the power
//!   profile) and their decoded pictures, with one decode session per continuous shot so
//!   consecutive frames decode sequentially. An **opener thread** prepares decoders, files and
//!   LUTs for clips coming up, and a title worker rasterizes titles;
//! - a **present thread** sleeps until the next frame is due on the [`Clock`], drops frames
//!   that are already late, binds the due frame with the newest grades and titles and hands it
//!   to a [`VideoSink`] (the platform viewer), unless that shows the same picture already.
//!
//! All of them block when paused: no wakeups, no polling. A seek or edit while paused decodes
//! and presents exactly one frame. Every presented frame is recorded in a [`trace`].

mod audio;
pub mod mixdown;
pub use audio::AudioStats;
pub use mixdown::TimelineAudio;
pub mod clock;
mod cursor;
mod engine;
pub mod grade;
mod health;
mod late_sound;
pub mod plan;
pub mod resolve;
mod rounding;
mod sink;
mod sound;
#[cfg(test)]
mod test_support;
pub mod trace;

pub use clock::{Clock, MonotonicClock};
pub use engine::{Engine, EngineConfig, PlaybackState};
pub use health::{PlaybackHealth, PreviewQuality};
pub use late_sound::LateSound;
pub use resolve::{AudioSource, FileVersion, ProbeResolver, ResolvedSource, SourceResolver};
pub use rounding::RoundedTimes;
pub use sink::{SinkError, SinkPresent, VideoSink};
pub use sound::SoundOutput;
pub use trace::{TraceEvent, TraceSummary};
