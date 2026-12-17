//! Real-time audio output and the playback clock.
//!
//! The player presents video against a [`PlaybackClock`]. With audio, that is the
//! [`AudioClock`]: the timeline time of the sample at the speaker right now, derived from the
//! samples the device has consumed and its reported output latency. Without audio (a silent
//! clip, or no output device) it is a [`MonotonicClock`]. Both are cheap, lock-free to read
//! and cloneable across threads.
//!
//! # Pieces
//!
//! - [`AudioOutput`] opens the default output device at its own mix rate and channel count.
//!   Ask decoders for exactly [`AudioOutput::format`], so nothing is resampled in the
//!   callback. It is also the producer: one feeding thread owns it, pushes interleaved `f32`
//!   samples tagged with the timeline time of their first sample, and calls `play`, `pause`
//!   and `flush_to` (for seeks).
//! - [`AudioClock`] and [`MonotonicClock`] implement [`PlaybackClock`].
//! - [`mix`] sums [`AudioBlock`](fc_media::AudioBlock)s with per-source gain into one
//!   buffer, sample-accurately and with a soft limiter.
//!
//! # Rules this crate keeps
//!
//! - The device callback never allocates, blocks, decodes or logs. It copies from a
//!   wait-free ring, converts the sample type if the device needs it, and publishes one clock
//!   anchor. Control calls that must touch the callback's state (flush, pause, play) take a
//!   try-lock the callback never waits on: if the callback finds it held, it outputs silence
//!   for that one period.
//! - Paused means the device stream is paused, so no callbacks run. There are no threads of
//!   our own and no polling.
//! - Positions are exact: the clock reports `base + n / (rate * 256)` for an integer `n`,
//!   where `base` is the time given to the last `flush_to`.
//!
//! # Underruns
//!
//! The clock follows the samples actually played. If the feeder falls behind, the callback
//! pads with silence, counts an underrun, and the clock holds at the last real sample until
//! more audio is audible, so video waits for audio rather than drifting from it. Feed
//! silence explicitly for silent timeline ranges, and call [`AudioOutput::finish`] at the end
//! so running dry is not counted.

mod clock;
mod error;
mod feed;
mod mix;
mod output;

pub use clock::{AudioClock, MonotonicClock, PlaybackClock};
pub use error::{AudioError, OutputStatus};
pub use mix::{LIMITER_THRESHOLD, MixError, MixInput, MixReport, mix};
pub use output::{AudioOutput, OutputOptions, StatusCallback, Underruns};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn handles_cross_threads() {
        fn send<T: Send>() {}
        fn send_sync<T: Send + Sync>() {}
        // The feeding thread owns the output; clocks are shared with the presenter and UI.
        send::<AudioOutput>();
        send_sync::<AudioClock>();
        send_sync::<MonotonicClock>();
        send_sync::<Arc<dyn PlaybackClock>>();
    }
}
