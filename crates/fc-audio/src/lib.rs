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
//!   Mix at exactly its rate, so nothing is resampled in the callback. It is also the producer: one feeding thread owns it, pushes interleaved `f32`
//!   samples tagged with the timeline time of their first sample, and calls `play`, `pause`
//!   and `flush_to` (for seeks).
//! - [`AudioClock`] and [`MonotonicClock`] implement [`PlaybackClock`].
//! - [`Mix`] is the mix kernel: it adds slices of samples into one block, each placed
//!   sample-accurately on the timeline with its own gain envelope (clip gain, quarter-sine
//!   fades, equal-power crossfades), and [`Mix::finish`] limits the sum once ([`limit`]).
//!   [`mix`] does the same for whole [`AudioBlock`](fc_media::AudioBlock)s at a constant
//!   gain.
//! - [`SourceMap`] says exactly which source sample is heard when, and [`Sinc`] reads a source
//!   at another rate: sample-rate conversion and clip speeds in one step, pitch following the
//!   speed, the same samples however the timeline is cut into blocks.
//! - [`SlotRing`] passes reusable buffers between a producer and a consumer thread without
//!   locks, allocations or polling.
//!
//! # Rules this crate keeps
//!
//! - The device callback never allocates, locks, blocks, decodes or logs. It owns its state,
//!   copies from a lock-free ring, converts the sample type if the device needs it, and
//!   publishes one clock anchor. Control calls (flush, pause, play) never wait for it either:
//!   they hold the clock at once, in a new generation that makes any racing callback write
//!   stale, and leave a command the callback applies at its next period.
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

#[cfg(test)]
mod alloc_count;
mod clock;
mod error;
mod feed;
mod kernel;
mod mix;
mod output;
mod resample;
mod ring;
mod slots;

pub use clock::{AudioClock, MonotonicClock, PlaybackClock};
pub use error::{AudioError, OutputStatus};
pub use kernel::{Envelope, Mix, MixPart, Ramp, frames_in, quarter_sine};
pub use mix::{LIMITER_THRESHOLD, LimitReport, MixError, MixInput, MixReport, limit, mix};
pub use output::{AudioOutput, OutputOptions, StatusCallback, Underruns};
pub use resample::{MAX_RATIO, Sinc, SourceMap, Stride};
pub use slots::{Notify, SlotConsumer, SlotProducer, SlotRing};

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
        // Slot rings: each end moves to its own thread.
        send::<SlotProducer<Vec<f32>>>();
        send::<SlotConsumer<Vec<f32>>>();
    }
}
