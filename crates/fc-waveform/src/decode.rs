//! Decoding a stream into a summary, through whatever provider the registry picks.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use fc_core::Time;
use fc_media::{
    AudioFormat, AudioSession, AudioStreamInfo, ProviderRegistry, SourceDescription, StreamKind,
};

use crate::WaveformError;
use crate::summary::{Waveform, WaveformBuilder, base_bucket};

/// Channels beyond this are folded in by the provider. Keeps a summary's memory bounded for
/// unusual many-channel files.
pub const MAX_CHANNELS: u16 = 16;

/// What to summarize: one audio stream of one file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WaveformSpec {
    pub path: PathBuf,
    pub stream: u32,
    /// The stream's own rate and channel count, from the probe. `None` probes the file
    /// first; pass it when you have a probe to save that work.
    pub format: Option<AudioFormat>,
    /// The stream's duration, for progress. Not part of the summary's identity.
    pub duration: Option<Time>,
}

impl WaveformSpec {
    /// A spec that probes the file to find the stream's format.
    pub fn new(path: impl Into<PathBuf>, stream: u32) -> WaveformSpec {
        WaveformSpec {
            path: path.into(),
            stream,
            format: None,
            duration: None,
        }
    }

    /// Stream `index` of a probed source, if it is audio.
    pub fn for_stream(desc: &SourceDescription, index: u32) -> Option<WaveformSpec> {
        let stream = desc.streams.iter().find(|s| s.index == index)?;
        let StreamKind::Audio(info) = &stream.kind else {
            return None;
        };
        Some(WaveformSpec {
            path: desc.path.clone(),
            stream: index,
            format: Some(native_format(info)),
            duration: stream.duration,
        })
    }

    /// The first audio stream of a probed source.
    pub fn first_audio(desc: &SourceDescription) -> Option<WaveformSpec> {
        let (stream, _) = desc.audio()?;
        WaveformSpec::for_stream(desc, stream.index)
    }
}

/// The format to decode a stream in: its own rate and channels, so nothing is resampled or
/// remixed. Unknown values fall back to 48 kHz stereo.
pub fn native_format(info: &AudioStreamInfo) -> AudioFormat {
    AudioFormat {
        sample_rate: if info.sample_rate == 0 {
            48_000
        } else {
            info.sample_rate
        },
        channels: match info.channels {
            0 => 2,
            n => n.min(MAX_CHANNELS),
        },
    }
}

/// Probes `path` for stream `stream`'s native format and duration.
pub fn probe_format(
    registry: &ProviderRegistry,
    path: &Path,
    stream: u32,
) -> Result<(AudioFormat, Option<Time>), WaveformError> {
    let desc = registry.probe(path)?;
    let spec = WaveformSpec::for_stream(&desc, stream).ok_or_else(|| WaveformError::NotAudio {
        path: path.to_path_buf(),
        stream,
    })?;
    Ok((
        spec.format.unwrap_or(AudioFormat::STEREO_48K),
        spec.duration,
    ))
}

/// Decodes stream `stream` of `path` in `format` and summarizes it. Checks `cancel` before
/// every block and calls `progress` with the duration summarized after each one.
pub fn summarize(
    registry: &ProviderRegistry,
    path: &Path,
    stream: u32,
    format: AudioFormat,
    cancel: &AtomicBool,
    progress: impl FnMut(Time),
) -> Result<Waveform, WaveformError> {
    let mut session = registry.open_audio(path, stream, format)?;
    summarize_session(session.as_mut(), cancel, progress)
}

/// Summarizes an open session from its current position to the end.
pub fn summarize_session(
    session: &mut dyn AudioSession,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Time),
) -> Result<Waveform, WaveformError> {
    let format = session.format();
    let mut builder = WaveformBuilder::new(format, base_bucket(format.sample_rate))?;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(WaveformError::Cancelled);
        }
        let Some(block) = session.next_block()? else {
            break;
        };
        builder.push(&block)?;
        progress(builder.summarized());
    }
    Ok(builder.finish())
}
