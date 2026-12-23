//! Audio waveform summaries for the timeline and the media browser.
//!
//! A [`Waveform`] holds, per channel, the minimum, maximum and RMS of every 256 samples
//! (at 48 kHz; about 5.3 ms at any rate) plus coarser levels that each combine four buckets
//! of the level below. [`Waveform::peaks`] turns an exact source time range and a pixel
//! width into one min/max/RMS column per pixel, exact to the base bucket at any zoom, at a
//! cost of a few buckets per level per column. Times are source presentation times, so the
//! stream's start offset (800/48000 s for AAC in some iPhone clips, 0 in others) is respected.
//!
//! - [`summary`]: the summary, its builder and the query.
//! - [`decode`]: decoding one stream through the [`fc_media::ProviderRegistry`], in the
//!   stream's own rate and channel count so nothing is resampled.
//! - [`cache`]: summaries on disk (about 132 KiB per minute of stereo), keyed by path, size,
//!   modified time, stream and provider versions.
//! - [`WaveformService`]: requests with priority and cancellation, results and progress as
//!   [`WaveformEvent`]s on a channel.
//!
//! # Work and power
//!
//! Each stream is decoded once: requests for it share one job, and later ones are answered
//! from memory or the disk cache. Work runs on short-lived threads that exit when nothing
//! is runnable; nothing polls. Visible requests (on screen, or asked for) have workers of
//! their own beside background ones (project media not on screen). The service starts with
//! what the [`fc_power::PowerProfile`] allows, background work only plugged in, and takes
//! other numbers of [`fc_power::Workers`] while it runs. Work that gets no worker waits,
//! holding no thread; a job already decoding parks after its current block until it may
//! continue.
//!
//! The crate names no codec, provider or operating system and builds on every platform.

pub mod cache;
pub mod decode;
mod error;
mod hash;
pub mod service;
pub mod summary;

pub use cache::{
    FileStamp, WAVEFORM_DIR, WAVEFORM_FORMAT, WaveformCache, WaveformKey, providers_key,
};
pub use decode::{WaveformSpec, native_format, summarize, summarize_session};
pub use error::WaveformError;
pub use service::{
    WaveformEvent, WaveformOptions, WaveformPriority, WaveformService, WaveformTicket,
};
pub use summary::{
    BASE_BUCKET_48K, Bucket, Channels, LEVEL_FACTOR, Peak, Waveform, WaveformBuilder, base_bucket,
};
