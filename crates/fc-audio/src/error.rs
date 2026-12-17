//! Errors and output health.

use fc_media::AudioFormat;

/// Health of the output stream, as last reported by the audio system.
///
/// Read it with [`AudioOutput::status`](crate::AudioOutput::status), or get it pushed through
/// [`OutputOptions::on_status`](crate::OutputOptions::on_status). Once a stream needs a
/// reopen it stays in that state; [`AudioOutput::reopen`](crate::AudioOutput::reopen) starts
/// a new stream with a clean status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputStatus {
    Ok,
    /// The system moved the stream to another device and it keeps playing. Latency may have
    /// changed; the clock follows the device's reports.
    Rerouted,
    /// The stream failed (for example a backend error or a busy device). Reopen.
    Failed,
    /// The stream is no longer valid, for example because the default device changed. Reopen
    /// to follow the new default.
    Invalidated,
    /// The device was disconnected. Reopen to use the new default device, if any.
    DeviceLost,
}

impl OutputStatus {
    /// Whether the engine must call [`AudioOutput::reopen`](crate::AudioOutput::reopen) before
    /// audio can play again.
    pub fn needs_reopen(self) -> bool {
        matches!(
            self,
            OutputStatus::Failed | OutputStatus::Invalidated | OutputStatus::DeviceLost
        )
    }

    /// Ordered by severity, so a worse status is never overwritten by a milder one.
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            OutputStatus::Ok => 0,
            OutputStatus::Rerouted => 1,
            OutputStatus::Failed => 2,
            OutputStatus::Invalidated => 3,
            OutputStatus::DeviceLost => 4,
        }
    }

    pub(crate) fn from_u8(v: u8) -> OutputStatus {
        match v {
            0 => OutputStatus::Ok,
            1 => OutputStatus::Rerouted,
            2 => OutputStatus::Failed,
            3 => OutputStatus::Invalidated,
            _ => OutputStatus::DeviceLost,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("no audio output device")]
    NoDevice,
    #[error("audio device error: {0}")]
    Device(String),
    #[error("the device's sample format {0} is not supported")]
    UnsupportedSampleFormat(String),
    #[error("audio is {got:?} but the output plays {expected:?}")]
    FormatMismatch {
        expected: AudioFormat,
        got: AudioFormat,
    },
    #[error("{len} samples is not a whole number of {channels}-channel frames")]
    PartialFrame { len: usize, channels: u16 },
    #[error("the output stream must be reopened ({0:?})")]
    NeedsReopen(OutputStatus),
}

impl AudioError {
    pub(crate) fn device(e: cpal::Error) -> AudioError {
        AudioError::Device(e.to_string())
    }
}
