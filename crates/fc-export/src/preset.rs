//! Delivery presets.
//!
//! A preset is a complete, fixed description of the file: container, codec, size, bit depth,
//! chroma, color tags, rate and audio. Encoder *implementations* (a GPU encoder or a software
//! one) are interchangeable within a preset; the format never is.

use fc_core::{FrameRate, Rational};
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, ChromaSubsampling, ColorPrimaries, ColorRange,
    ColorTags, Container, EncodePreferences, EncoderInfo, EncoderProbe, MatrixCoefficients,
    ProResProfile, ProviderRegistry, RateControl, TransferCharacteristic, VideoCodec,
    VideoEncoding, WriterSpec,
};

/// SDR delivery: Rec.709 primaries, transfer and matrix, limited range.
pub const REC709_LIMITED: ColorTags = ColorTags {
    matrix: MatrixCoefficients::Bt709,
    primaries: ColorPrimaries::Bt709,
    transfer: TransferCharacteristic::Bt709,
    range: ColorRange::Limited,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preset {
    /// 3840x2160 HEVC Main 10, 4:2:0, in MP4 with AAC. The default master.
    Master4kHevc10,
    /// 1920x1080 H.264 High, 8-bit 4:2:0, in MP4 with AAC. For sharing and phones.
    Share1080pH264,
    /// 3840x2160 ProRes 422 HQ, 10-bit 4:2:2, in MOV with AAC. A master that needs no
    /// hardware encoder and no GPL software encoder.
    MasterProRes422Hq,
}

impl Preset {
    pub const ALL: [Preset; 3] = [
        Preset::Master4kHevc10,
        Preset::Share1080pH264,
        Preset::MasterProRes422Hq,
    ];

    /// Stable identifier for settings, scripts and the command line.
    pub fn id(self) -> &'static str {
        match self {
            Preset::Master4kHevc10 => "master-4k-hevc10",
            Preset::Share1080pH264 => "share-1080p-h264",
            Preset::MasterProRes422Hq => "master-4k-prores-hq",
        }
    }

    pub fn from_id(id: &str) -> Option<Preset> {
        Preset::ALL.into_iter().find(|p| p.id() == id)
    }

    /// Name shown to people.
    pub fn label(self) -> &'static str {
        match self {
            Preset::Master4kHevc10 => "4K HEVC 10-bit master",
            Preset::Share1080pH264 => "1080p H.264 for sharing",
            Preset::MasterProRes422Hq => "4K ProRes 422 HQ master",
        }
    }

    /// Output picture size. The timeline is letterboxed into it.
    pub fn size(self) -> (u32, u32) {
        match self {
            Preset::Master4kHevc10 | Preset::MasterProRes422Hq => (3840, 2160),
            Preset::Share1080pH264 => (1920, 1080),
        }
    }

    pub fn container(self) -> Container {
        match self {
            Preset::Master4kHevc10 | Preset::Share1080pH264 => Container::Mp4,
            Preset::MasterProRes422Hq => Container::Mov,
        }
    }

    pub fn extension(self) -> &'static str {
        self.container().extension()
    }

    /// The complete file description at the sequence's frame rate.
    ///
    /// Bitrates: the HEVC master averages 60 Mbit/s up to 30 fps and 100 Mbit/s above
    /// (peaks 1.5x), well above what the iPhone originals carry; the H.264 sharing copy
    /// averages 12 and 20 Mbit/s, the usual rates for 1080p SDR uploads. ProRes rates are
    /// fixed by its profile. Keyframes every second for masters (quick seeking when the
    /// file is edited again) and every two seconds for sharing.
    pub fn writer_spec(self, rate: FrameRate) -> WriterSpec {
        let high_rate = rate.as_rational() > Rational::from_int(31);
        let fps = rate.as_rational().round().max(1) as u32;
        let (w, h) = self.size();
        let vbr = |low: u64, high: u64| {
            let avg = if high_rate { high } else { low } * 1_000_000;
            RateControl::Vbr {
                average_bps: avg,
                peak_bps: avg * 3 / 2,
            }
        };
        let (codec, bit_depth, chroma, rate_control, keyframes, audio_bps) = match self {
            Preset::Master4kHevc10 => (
                VideoCodec::Hevc,
                10,
                ChromaSubsampling::Cs420,
                vbr(60, 100),
                fps,
                320_000,
            ),
            Preset::Share1080pH264 => (
                VideoCodec::H264,
                8,
                ChromaSubsampling::Cs420,
                vbr(12, 20),
                fps * 2,
                192_000,
            ),
            Preset::MasterProRes422Hq => (
                VideoCodec::ProRes(ProResProfile::Hq),
                10,
                ChromaSubsampling::Cs422,
                RateControl::CodecDefined,
                0,
                320_000,
            ),
        };
        WriterSpec {
            container: self.container(),
            video: VideoEncoding {
                codec,
                width: w,
                height: h,
                frame_rate: rate,
                bit_depth,
                chroma,
                color: REC709_LIMITED,
                rate: rate_control,
                keyframe_interval: keyframes,
            },
            audio: Some(AudioEncoding {
                codec: AudioCodec::Aac,
                format: AudioFormat::STEREO_48K,
                bitrate: audio_bps,
            }),
            fast_start: true,
        }
    }
}

impl std::fmt::Display for Preset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Whether a preset can be exported on this machine, and with which encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetStatus {
    pub preset: Preset,
    /// Every encoder candidate the providers checked, in preference order.
    pub probe: EncoderProbe,
}

impl PresetStatus {
    /// The encoder an export would use.
    pub fn encoder(&self) -> Option<&EncoderInfo> {
        self.probe.chosen()
    }

    pub fn is_available(&self) -> bool {
        self.probe.is_available()
    }

    /// Why the preset is unavailable, naming each candidate.
    pub fn reason(&self) -> String {
        self.probe.unavailable_reason()
    }
}

/// Checks every preset against the registered providers at the sequence's frame rate. Each
/// candidate encoder is opened and encodes a test picture once per process (about a second
/// in total the first time, then cached), so call this off the UI thread.
pub fn available_presets(
    providers: &ProviderRegistry,
    rate: FrameRate,
    prefs: &EncodePreferences,
) -> Vec<PresetStatus> {
    Preset::ALL
        .into_iter()
        .map(|preset| PresetStatus {
            preset,
            probe: providers.probe_encoder(&preset.writer_spec(rate).video, prefs),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        for p in Preset::ALL {
            assert_eq!(Preset::from_id(p.id()), Some(p));
        }
        assert_eq!(Preset::from_id("nope"), None);
    }

    #[test]
    fn specs_match_the_delivery_formats() {
        let m = Preset::Master4kHevc10.writer_spec(FrameRate::FPS_24);
        assert_eq!(
            (m.video.width, m.video.height, m.video.bit_depth),
            (3840, 2160, 10)
        );
        assert_eq!(m.video.codec, VideoCodec::Hevc);
        assert_eq!(m.video.chroma, ChromaSubsampling::Cs420);
        assert_eq!(m.video.color, REC709_LIMITED);
        assert_eq!(m.container, Container::Mp4);
        assert_eq!(m.video.keyframe_interval, 24);
        assert!(m.fast_start);
        let a = m.audio.unwrap();
        assert_eq!(
            (a.codec, a.format),
            (AudioCodec::Aac, AudioFormat::STEREO_48K)
        );

        let s = Preset::Share1080pH264.writer_spec(FrameRate::new(60000, 1001));
        assert_eq!(
            (s.video.width, s.video.height, s.video.bit_depth),
            (1920, 1080, 8)
        );
        assert_eq!(
            s.video.rate,
            RateControl::Vbr {
                average_bps: 20_000_000,
                peak_bps: 30_000_000
            }
        );
        assert_eq!(s.video.keyframe_interval, 120);

        let p = Preset::MasterProRes422Hq.writer_spec(FrameRate::FPS_25);
        assert_eq!(p.container, Container::Mov);
        assert_eq!(p.video.codec, VideoCodec::ProRes(ProResProfile::Hq));
        assert_eq!(p.video.chroma, ChromaSubsampling::Cs422);
        assert_eq!(p.video.rate, RateControl::CodecDefined);
    }
}
