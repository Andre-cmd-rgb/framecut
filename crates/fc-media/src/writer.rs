//! Encoding and container writing.
//!
//! The engine describes *what* to write ([`WriterSpec`]: container, codec, size, rate, bit
//! depth, color tags, rate control, audio) and *how* it may be done ([`EncodePreferences`]:
//! hardware or software, thread budget, encoders to skip). Providers decide which of their
//! encoders can do it, verify each candidate by actually opening it and encoding a test
//! picture, and report what they tried ([`EncoderProbe`]), so the UI can show which delivery
//! formats are available before an export starts.
//!
//! A provider never substitutes a different format: if no encoder for the requested codec,
//! bit depth and chroma works, writing fails with [`MediaError::PathUnavailable`]. Choosing
//! between implementations of the *same* format (a GPU encoder or a software one) is the
//! provider's job and is reported in [`WriterInfo`].
//!
//! Pictures go in as 16-bit RGBA ([`Rgba16Picture`]) that is already in the output's color
//! space and transfer (for example the Rec.709 display signal); the writer converts to the
//! encoder's Y′CbCr layout with the tagged matrix and range. Audio goes in as interleaved
//! `f32` in the spec's [`AudioFormat`], continuous from output time zero.

use std::fmt::{self, Debug};
use std::path::Path;
use std::time::Duration;

use fc_core::{FrameRate, Time};

use crate::provider::{HardwarePreference, ProviderRegistry};
use crate::{AudioFormat, ChromaSubsampling, ColorTags, MediaError};

/// The file format written around the streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Container {
    /// ISO base media file (`.mp4`).
    Mp4,
    /// QuickTime (`.mov`).
    Mov,
}

impl Container {
    /// The usual file extension, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Mov => "mov",
        }
    }
}

/// Apple ProRes 422 family members, by data rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProResProfile {
    Proxy,
    Lt,
    Standard,
    Hq,
}

/// Video codecs a writer can be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    Hevc,
    ProRes(ProResProfile),
    Av1,
}

impl VideoCodec {
    /// The short name providers report for this codec in [`crate::StreamDescription::codec`]
    /// when probing a file, for checking written files.
    pub fn short_name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::ProRes(_) => "prores",
            VideoCodec::Av1 => "av1",
        }
    }
}

impl AudioCodec {
    /// The short name providers report for this codec when probing a file.
    pub fn short_name(self) -> &'static str {
        match self {
            AudioCodec::Aac => "aac",
        }
    }
}

impl fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VideoCodec::H264 => f.write_str("H.264"),
            VideoCodec::Hevc => f.write_str("HEVC"),
            VideoCodec::ProRes(p) => write!(
                f,
                "ProRes 422{}",
                match p {
                    ProResProfile::Proxy => " Proxy",
                    ProResProfile::Lt => " LT",
                    ProResProfile::Standard => "",
                    ProResProfile::Hq => " HQ",
                }
            ),
            VideoCodec::Av1 => f.write_str("AV1"),
        }
    }
}

/// How the encoder spends bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateControl {
    /// Variable bitrate around `average_bps`, never above `peak_bps` over a one-second window.
    Vbr { average_bps: u64, peak_bps: u64 },
    /// The codec's own fixed-quality rate (ProRes profiles).
    CodecDefined,
}

/// The video stream to produce.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VideoEncoding {
    pub codec: VideoCodec,
    /// Coded size, which is also the size of every [`Rgba16Picture`]. Even numbers.
    pub width: u32,
    pub height: u32,
    pub frame_rate: FrameRate,
    /// Bits per sample of the encoded Y′CbCr: 8 or 10.
    pub bit_depth: u8,
    pub chroma: ChromaSubsampling,
    /// Tagged on the stream and in the container, and used for the RGB to Y′CbCr matrix and
    /// range. Pictures must already be in these primaries and this transfer.
    pub color: ColorTags,
    pub rate: RateControl,
    /// Maximum frames between keyframes. 0 lets the encoder choose.
    pub keyframe_interval: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    Aac,
}

/// The audio stream to produce. Samples arrive in `format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioEncoding {
    pub codec: AudioCodec,
    pub format: AudioFormat,
    pub bitrate: u32,
}

/// A complete output description.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WriterSpec {
    pub container: Container,
    pub video: VideoEncoding,
    pub audio: Option<AudioEncoding>,
    /// Put the index at the front of MP4 and MOV files so players can start before the whole
    /// file has arrived. Unless [`EncodePreferences::pictures`] says how many come, that costs
    /// one extra pass over the file in [`MediaWriter::finish`].
    pub fast_start: bool,
}

/// How encoding may be done. Build with `..Default::default()` so new fields don't break
/// callers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodePreferences {
    /// [`HardwarePreference::Prefer`] tries GPU encoders first, then software ones.
    pub hardware: HardwarePreference,
    /// Upper bound on encoder and conversion threads, from the power profile. 0 lets the
    /// provider choose.
    pub max_threads: u16,
    /// Encoders not to use, by the names [`EncoderProbe`] reports: a user setting, a known
    /// bad driver, or a test simulating a missing encoder.
    pub excluded: Vec<String>,
    /// How many pictures will be written, if known: the file takes no more, and sound for as
    /// long. The index of a [`WriterSpec::fast_start`] file then gets its place at the front
    /// before the first picture, and nothing has to move when the file is finished.
    pub pictures: Option<u64>,
}

impl Default for EncodePreferences {
    fn default() -> Self {
        EncodePreferences {
            hardware: HardwarePreference::Prefer,
            max_threads: 0,
            excluded: Vec::new(),
            pictures: None,
        }
    }
}

/// An encoder a provider can use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EncoderInfo {
    pub provider: &'static str,
    /// The provider's name for it, for example `hevc_amf` or `prores_ks`.
    pub name: String,
    /// Runs on a GPU or another dedicated encoder block.
    pub hardware: bool,
}

/// One candidate a provider considered, and why it was or wasn't usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderCheck {
    pub encoder: EncoderInfo,
    /// `Ok` when it opened and encoded a test picture with the requested settings.
    pub result: Result<(), String>,
}

/// What providers found for one [`VideoEncoding`]: every candidate in preference order and
/// the one that would be used.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EncoderProbe {
    pub tried: Vec<EncoderCheck>,
}

impl EncoderProbe {
    /// The first candidate that worked.
    pub fn chosen(&self) -> Option<&EncoderInfo> {
        self.tried
            .iter()
            .find(|c| c.result.is_ok())
            .map(|c| &c.encoder)
    }

    pub fn is_available(&self) -> bool {
        self.chosen().is_some()
    }

    /// Why nothing is available, naming every candidate, for error messages.
    pub fn unavailable_reason(&self) -> String {
        if self.tried.is_empty() {
            return "no registered provider has an encoder for it".into();
        }
        self.tried
            .iter()
            .filter_map(|c| {
                c.result
                    .as_ref()
                    .err()
                    .map(|e| format!("{}: {e}", c.encoder.name))
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// A picture to encode: 16-bit RGBA, row by row, `width * 4` values per row, already in the
/// output's primaries and transfer with full-range code values (0 = black, 65535 = white).
/// Alpha is ignored.
#[derive(Clone, Copy)]
pub struct Rgba16Picture<'a> {
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u16],
}

impl Debug for Rgba16Picture<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Rgba16Picture({}x{})", self.width, self.height)
    }
}

/// What an open writer actually uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterInfo {
    pub video_encoder: EncoderInfo,
    /// The provider's name for the encoder's input layout, for example `p010le`.
    pub pixel_format: String,
    pub audio_encoder: Option<String>,
    /// Encoder or conversion threads in use.
    pub threads: u16,
    /// Encoder options set beyond the spec, by the provider's names, for reports.
    pub encoder_options: Vec<(String, String)>,
    /// Problems that didn't stop the writer, for example encoder options it ignored.
    pub warnings: Vec<String>,
}

/// Where a writer's time went while pictures and sound were written, summed over the file
/// (finishing it is not included). Providers fill in the stages they have; the rest stay
/// zero, for example `prepare` and `convert` for pictures that need no conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WriterTimes {
    /// Preparing pictures for conversion (for example a correction applied before it).
    pub prepare: Duration,
    /// Converting pictures to the encoder's input layout.
    pub convert: Duration,
    /// Handing pictures to the video encoder, including any wait while its queue was full.
    pub submit: Duration,
    /// Taking finished packets from the video encoder.
    pub drain: Duration,
    /// Writing video packets into the container.
    pub mux: Duration,
    /// Encoding sound and writing its packets.
    pub audio: Duration,
}

/// Totals reported by [`MediaWriter::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WriteSummary {
    pub video_frames: u64,
    /// Audio sample frames (one per channel group).
    pub audio_frames: u64,
    pub bytes: u64,
    pub times: WriterTimes,
}

/// Writes one file. Dropping a writer without calling [`MediaWriter::finish`] abandons the
/// file: its contents are incomplete and the caller deletes it.
///
/// A file never lacks something silently. A picture or sound that is refused before anything
/// was done with it (a wrong size, a time that doesn't fit) is [`MediaError::Unsupported`],
/// and the caller may go on. After any other error the file can't be completed, and every
/// call, [`MediaWriter::finish`] included, fails. When the file itself can't be written the
/// error is [`MediaError::Io`], with the kind [`std::io::ErrorKind::StorageFull`] for a full
/// disk.
pub trait MediaWriter: Send + Debug {
    fn info(&self) -> &WriterInfo;
    /// Encodes one picture shown from `pts` (output time, starting at zero) until the next
    /// picture. Times must increase, by a frame at least; they are rounded to the nearest one.
    fn write_video(&mut self, pts: Time, picture: Rgba16Picture<'_>) -> Result<(), MediaError>;
    /// Appends interleaved samples in the spec's audio format. Audio is continuous from time
    /// zero; write it as video progresses so the file interleaves well.
    fn write_audio(&mut self, samples: &[f32]) -> Result<(), MediaError>;
    /// Uses up to `threads` threads from the next picture on where it can: to convert
    /// pictures. An open encoder keeps the ones it was given
    /// ([`EncodePreferences::max_threads`]). The file comes out the same.
    fn set_threads(&mut self, threads: u16);
    /// Flushes the encoders, writes the index and closes the file. Fails when the encoder
    /// left out a picture.
    fn finish(self: Box<Self>) -> Result<WriteSummary, MediaError>;
}

impl ProviderRegistry {
    /// Every provider's encoder candidates for `video`, in provider order, each verified by
    /// a real open and test encode.
    pub fn probe_encoder(&self, video: &VideoEncoding, prefs: &EncodePreferences) -> EncoderProbe {
        let mut probe = EncoderProbe::default();
        for p in self.providers() {
            probe.tried.extend(p.probe_encoder(video, prefs).tried);
        }
        probe
    }

    /// Opens a writer with the first provider that has a working encoder for `spec.video`.
    /// Fails with [`MediaError::PathUnavailable`], naming every candidate, when none has.
    pub fn create_writer(
        &self,
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
    ) -> Result<Box<dyn MediaWriter>, MediaError> {
        let mut first_err = None;
        for p in self.providers() {
            if !p.probe_encoder(&spec.video, prefs).is_available() {
                continue;
            }
            match p.create_writer(path, spec, prefs) {
                Ok(w) => return Ok(w),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err.unwrap_or_else(|| MediaError::PathUnavailable {
            path: "video encoder",
            reason: format!(
                "no working {} encoder for {}x{} {}-bit {:?}: {}",
                spec.video.codec,
                spec.video.width,
                spec.video.height,
                spec.video.bit_depth,
                spec.video.chroma,
                self.probe_encoder(&spec.video, prefs).unavailable_reason()
            ),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, ok: bool) -> EncoderCheck {
        EncoderCheck {
            encoder: EncoderInfo {
                provider: "x",
                name: name.into(),
                hardware: false,
            },
            result: if ok { Ok(()) } else { Err("failed".into()) },
        }
    }

    #[test]
    fn probe_picks_first_working_candidate() {
        let p = EncoderProbe {
            tried: vec![check("a", false), check("b", true), check("c", true)],
        };
        assert_eq!(p.chosen().unwrap().name, "b");
        let none = EncoderProbe {
            tried: vec![check("a", false), check("c", false)],
        };
        assert!(!none.is_available());
        assert_eq!(none.unavailable_reason(), "a: failed; c: failed");
        assert!(
            EncoderProbe::default()
                .unavailable_reason()
                .contains("no registered provider")
        );
    }

    #[test]
    fn codec_names_read_well() {
        assert_eq!(
            VideoCodec::ProRes(ProResProfile::Hq).to_string(),
            "ProRes 422 HQ"
        );
        assert_eq!(VideoCodec::Hevc.to_string(), "HEVC");
        assert_eq!(Container::Mov.extension(), "mov");
    }
}
