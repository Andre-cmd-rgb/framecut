//! The playback engine.
//!
//! Given a timeline, the engine decodes only the frames that will be shown, keeps a short
//! queue ahead of the playhead and presents each frame when the clock reaches it:
//!
//! - a **decode thread** walks timeline frames ahead of the playhead, resolves each to a source
//!   (proxy or original, per the power profile), and keeps one decode session per source so
//!   consecutive frames decode sequentially;
//! - a **present thread** sleeps until the next frame is due on the [`Clock`], drops frames
//!   that are already late, and hands the due frame to a [`VideoSink`] (the platform viewer).
//!
//! Both threads block when paused: no wakeups, no polling. A seek or edit while paused decodes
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
pub mod plan;
pub mod resolve;
mod sound;
#[cfg(test)]
mod test_support;
pub mod trace;

pub use clock::{Clock, MonotonicClock};
pub use engine::{Engine, EngineConfig, PlaybackState, SinkPresent, VideoSink};
pub use health::{PlaybackHealth, PreviewQuality};
pub use resolve::{ProbeResolver, ResolvedAudio, ResolvedSource, SourceResolver};
pub use sound::SoundOutput;
pub use trace::{TraceEvent, TraceSummary};
