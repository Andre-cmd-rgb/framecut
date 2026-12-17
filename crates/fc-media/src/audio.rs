//! Decoded audio.
//!
//! Providers convert to the mix format at this boundary, outside the audio callback, so
//! mixing never allocates or decodes.

use std::fmt::Debug;
use std::sync::Arc;

use fc_core::Time;

use crate::MediaError;

/// The engine's mix format: interleaved `f32` at a fixed rate and channel count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioFormat {
    pub const STEREO_48K: AudioFormat = AudioFormat {
        sample_rate: 48_000,
        channels: 2,
    };
}

#[derive(Debug, Clone)]
pub struct AudioBlock {
    pub stream: u32,
    /// Presentation time of the first sample.
    pub start: Time,
    pub format: AudioFormat,
    /// Interleaved samples, `frames * channels` long.
    pub samples: Arc<[f32]>,
}

impl AudioBlock {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.format.channels.max(1) as usize
    }
}

/// Sequential audio decoding in the mix format.
pub trait AudioSession: Send + Debug {
    fn format(&self) -> AudioFormat;
    /// Positions the session so the next block contains `time`.
    fn seek(&mut self, time: Time) -> Result<(), MediaError>;
    /// The next block, or `None` at the end of the stream.
    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError>;
}
