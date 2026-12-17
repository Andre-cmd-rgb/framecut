//! Providers and the registry the engine queries.
//!
//! Every provider registers once at startup. The engine never names a provider, codec or
//! vendor; it asks the registry, which tries providers in registration order.

use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;

use fc_core::Time;

use crate::{AudioFormat, AudioSession, GpuDevice, MediaError, SourceDescription, VideoFrame};

/// Whether to try the GPU decoder. The power policy and playback planner set this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HardwarePreference {
    /// Use hardware when a verified path exists, else software.
    Prefer,
    /// Fail with [`MediaError::PathUnavailable`] rather than fall back.
    Require,
    /// Software only, for example for reference comparisons.
    Avoid,
}

/// Build with `..Default::default()` so new fields don't break callers.
#[derive(Debug, Clone)]
pub struct DecodePreferences {
    pub hardware: HardwarePreference,
    /// Upper bound on decoder threads, from the power profile. 0 lets the provider choose.
    pub max_threads: u16,
    /// When hardware decodes, keep frames on the GPU instead of copying them to the CPU.
    pub keep_on_gpu: bool,
    /// Decode on this device so the renderer can sample frames directly. When `None`, a
    /// provider may open its own device, and GPU frames may need a copy before rendering.
    pub device: Option<Arc<dyn GpuDevice>>,
    /// Extra frames the consumer holds at once (render queue, history). Hardware decoders
    /// with fixed surface pools grow them by this much.
    pub frames_held: u16,
}

impl Default for DecodePreferences {
    fn default() -> Self {
        DecodePreferences {
            hardware: HardwarePreference::Prefer,
            max_threads: 0,
            keep_on_gpu: true,
            device: None,
            frames_held: 4,
        }
    }
}

/// How an open session actually decodes. Recorded in every playback trace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DecodePath {
    Software {
        threads: u16,
    },
    /// `device` is the provider's name for the hardware path, for example `d3d11va`.
    Hardware {
        device: String,
        gpu_frames: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSessionInfo {
    pub provider: &'static str,
    pub decoder: String,
    pub path: DecodePath,
    /// Why a preferred hardware path was not used, if it wasn't.
    pub fallback_reason: Option<String>,
}

/// Sequential video decoding with exact seeking.
pub trait VideoSession: Send + Debug {
    fn info(&self) -> &VideoSessionInfo;
    /// After this call, [`VideoSession::next_frame`] returns the frame displayed at `time`
    /// (the last frame whose pts is at or before `time`), then the frames after it.
    fn seek(&mut self, time: Time) -> Result<(), MediaError>;
    /// The next frame in presentation order, or `None` at the end of the stream.
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError>;
    /// Continues with another file of the same format, keeping the decoder (and its
    /// hardware surfaces), which avoids the cost of creating a decoder at a cut. Returns
    /// `Ok(false)` and changes nothing when the formats differ or the provider can't switch.
    /// After a switch, seek before reading frames.
    fn switch_source(&mut self, path: &std::path::Path, stream: u32) -> Result<bool, MediaError> {
        let _ = (path, stream);
        Ok(false)
    }
}

pub trait MediaProvider: Send + Sync + Debug {
    /// Stable short name, for example `ffmpeg`.
    fn name(&self) -> &'static str;
    /// Library and provider version, recorded with probe results and caches.
    fn version(&self) -> String;
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError>;
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError>;
    fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError>;
    /// This provider's encoder candidates for `video` in preference order, each verified by
    /// opening it and encoding a test picture. Providers that don't encode report none.
    fn probe_encoder(
        &self,
        video: &crate::VideoEncoding,
        prefs: &crate::EncodePreferences,
    ) -> crate::EncoderProbe {
        let _ = (video, prefs);
        crate::EncoderProbe::default()
    }
    /// Opens a writer for `spec` at `path`, using the first candidate that
    /// [`MediaProvider::probe_encoder`] verified. Never substitutes another format.
    fn create_writer(
        &self,
        path: &Path,
        spec: &crate::WriterSpec,
        prefs: &crate::EncodePreferences,
    ) -> Result<Box<dyn crate::MediaWriter>, MediaError> {
        let _ = (path, spec, prefs);
        Err(MediaError::Unsupported(format!(
            "{} does not write files",
            self.name()
        )))
    }
}

/// The providers available in this process, in preference order.
#[derive(Debug, Default, Clone)]
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn MediaProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> ProviderRegistry {
        ProviderRegistry::default()
    }

    pub fn register(&mut self, provider: Arc<dyn MediaProvider>) {
        self.providers.push(provider);
    }

    pub fn providers(&self) -> &[Arc<dyn MediaProvider>] {
        &self.providers
    }

    /// Probes with each provider in order and returns the first success. If all fail, returns
    /// the first provider's error, which is usually the most informative.
    pub fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        self.first_ok(|p| p.probe(path))
    }

    pub fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.first_ok(|p| p.open_video(path, stream, prefs))
    }

    pub fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.first_ok(|p| p.open_audio(path, stream, format))
    }

    fn first_ok<T>(
        &self,
        mut f: impl FnMut(&dyn MediaProvider) -> Result<T, MediaError>,
    ) -> Result<T, MediaError> {
        let mut first_err = None;
        for p in &self.providers {
            match f(p.as_ref()) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err
            .unwrap_or_else(|| MediaError::Unsupported("no media providers registered".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Debug)]
    struct Fake {
        name: &'static str,
        accepts: &'static str,
    }

    impl MediaProvider for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
            if path.extension().is_some_and(|e| e == self.accepts) {
                Ok(SourceDescription {
                    path: path.into(),
                    container: self.accepts.into(),
                    duration: None,
                    streams: vec![],
                    tags: BTreeMap::new(),
                    probed_by: self.name.into(),
                })
            } else {
                Err(MediaError::Unsupported(format!(
                    "{} rejects {}",
                    self.name,
                    path.display()
                )))
            }
        }
        fn open_video(
            &self,
            _: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            Err(MediaError::Unsupported("no video".into()))
        }
        fn open_audio(
            &self,
            _: &Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            Err(MediaError::Unsupported("no audio".into()))
        }
    }

    #[test]
    fn registry_tries_providers_in_order() {
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(Fake {
            name: "a",
            accepts: "mov",
        }));
        reg.register(Arc::new(Fake {
            name: "b",
            accepts: "mxf",
        }));
        assert_eq!(reg.probe(Path::new("x.mov")).unwrap().probed_by, "a");
        assert_eq!(reg.probe(Path::new("x.mxf")).unwrap().probed_by, "b");
        let err = reg.probe(Path::new("x.avi")).unwrap_err().to_string();
        assert!(err.contains("a rejects"), "{err}");
    }

    #[test]
    fn empty_registry_reports_clearly() {
        let err = ProviderRegistry::new()
            .probe(Path::new("x.mov"))
            .unwrap_err();
        assert!(matches!(err, MediaError::Unsupported(_)));
    }
}
