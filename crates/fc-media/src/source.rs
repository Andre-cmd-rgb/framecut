//! What a source file contains, as reported by a provider's probe.
//!
//! Unknown or unusual values are preserved as `Other(raw)` rather than guessed, and user
//! overrides are stored separately by the catalog, never written back here.

use std::collections::BTreeMap;
use std::path::PathBuf;

use fc_core::{FrameRate, Time, TimeBase};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceDescription {
    pub path: PathBuf,
    /// Container short name as the provider reports it, for example `mov,mp4,m4a,3gp,3g2,mj2`.
    pub container: String,
    /// The file is a photo: a format for one still picture, however it is compressed. It is
    /// described like a film of one picture; a film that has only one is none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub photo: bool,
    pub duration: Option<Time>,
    pub streams: Vec<StreamDescription>,
    /// Container metadata such as `com.apple.quicktime.make` or `creation_time`.
    pub tags: BTreeMap<String, String>,
    /// Which provider produced this description, and its version.
    pub probed_by: String,
}

impl SourceDescription {
    /// The first video stream, if any.
    pub fn video(&self) -> Option<(&StreamDescription, &VideoStreamInfo)> {
        self.streams.iter().find_map(|s| match &s.kind {
            StreamKind::Video(v) => Some((s, v)),
            _ => None,
        })
    }

    /// The first audio stream, if any. A movie that was cut off before all of its sound, as one
    /// that stores it behind the pictures, is a movie without sound.
    pub fn audio(&self) -> Option<(&StreamDescription, &AudioStreamInfo)> {
        self.usable().find_map(|s| match &s.kind {
            StreamKind::Audio(a) => Some((s, a)),
            _ => None,
        })
    }

    /// From when on a picture or sound is missing at the end of the file, if one is (see
    /// [`StreamDescription::cut_off`]).
    pub fn cut_off(&self) -> Option<Time> {
        self.played().filter_map(|s| s.cut_off).min()
    }

    /// Up to when picture and sound are both there, if the file was cut off. Sound of which
    /// nothing is there (see [`SourceDescription::audio`]) doesn't count.
    pub fn complete_until(&self) -> Option<Time> {
        self.usable().filter_map(|s| s.cut_off).min()
    }

    /// Whether the file was cut off before any of the sound it had, in one stream or more.
    pub fn has_lost_sound(&self) -> bool {
        let sound = |s: &StreamDescription| matches!(s.kind, StreamKind::Audio(_));
        self.streams.iter().any(|s| sound(s) && s.is_gone())
    }

    fn played(&self) -> impl Iterator<Item = &StreamDescription> {
        let played = |k: &StreamKind| matches!(k, StreamKind::Video(_) | StreamKind::Audio(_));
        self.streams.iter().filter(move |s| played(&s.kind))
    }

    fn usable(&self) -> impl Iterator<Item = &StreamDescription> {
        let movie = self.video().is_some();
        let gone_sound =
            |s: &StreamDescription| s.is_gone() && matches!(s.kind, StreamKind::Audio(_));
        self.played().filter(move |s| !(movie && gone_sound(s)))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamDescription {
    pub index: u32,
    pub time_base: TimeBase,
    /// Presentation time of the first packet. Audio often starts later than video.
    pub start: Option<Time>,
    pub duration: Option<Time>,
    pub frame_count: Option<u64>,
    /// The file ends before the stream does, as a copy that stopped halfway leaves it: from
    /// this presentation time on, its data is not there. `duration` and `frame_count` are what
    /// the file says all the same. It may name a time a few pictures early where they are stored
    /// out of order, never one that is too late. `None` when nothing is missing, as far as the
    /// container tells without reading the media.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_off: Option<Time>,
    /// Codec short name as the provider reports it, for example `hevc`, `h264`, `prores`.
    pub codec: String,
    pub profile: Option<String>,
    /// Container codec tag such as `hvc1` or `apch`.
    pub codec_tag: Option<String>,
    pub kind: StreamKind,
    pub tags: BTreeMap<String, String>,
}

impl StreamDescription {
    /// Whether the file was cut off before any of it.
    fn is_gone(&self) -> bool {
        self.cut_off
            .is_some_and(|end| end <= self.start.unwrap_or(Time::ZERO))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StreamKind {
    Video(VideoStreamInfo),
    Audio(AudioStreamInfo),
    /// Timecode, metadata, cover art and other tracks that are no media to edit.
    Data,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoStreamInfo {
    /// Stored picture size before rotation.
    pub width: u32,
    pub height: u32,
    /// Clockwise rotation to apply for display: 0, 90, 180 or 270.
    pub rotation: u16,
    /// Rate the container declares (`r_frame_rate` in FFmpeg terms).
    pub nominal_rate: Option<FrameRate>,
    /// Frames divided by duration. Often slightly below nominal on phone footage.
    pub average_rate: Option<FrameRate>,
    pub pixel: PixelLayout,
    pub color: ColorTags,
    pub sample_aspect_ratio: Option<(u32, u32)>,
}

impl VideoStreamInfo {
    /// Picture size after rotation.
    pub fn display_size(&self) -> (u32, u32) {
        if self.rotation % 180 == 90 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChromaSubsampling {
    Cs420,
    Cs422,
    Cs444,
    /// Monochrome or packed RGB.
    None,
}

/// Pixel layout of a decoded picture.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PixelLayout {
    /// Provider's pixel format name, for example `yuv422p10le`, `p010le`, `nv12`.
    pub format: String,
    pub bit_depth: u8,
    pub chroma: ChromaSubsampling,
    pub planar: bool,
    pub alpha: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MatrixCoefficients {
    Bt601,
    Bt709,
    Bt2020Ncl,
    Bt2020Cl,
    Rgb,
    Unknown,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorPrimaries {
    Bt601,
    Bt709,
    Bt2020,
    DciP3,
    DisplayP3,
    Unknown,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransferCharacteristic {
    Bt709,
    Srgb,
    Linear,
    /// SMPTE ST 2084. Not handled yet; flag it.
    Pq,
    /// ARIB STD-B67. Not handled yet; flag it.
    Hlg,
    /// Untagged. Phone log footage is often untagged; the input profile decides.
    Unknown,
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorRange {
    /// Video ("tv") range, for example 64–940 at 10 bits.
    Limited,
    Full,
    Unknown,
}

/// Color metadata exactly as tagged in the file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ColorTags {
    pub matrix: MatrixCoefficients,
    pub primaries: ColorPrimaries,
    pub transfer: TransferCharacteristic,
    pub range: ColorRange,
}

impl ColorTags {
    pub const UNKNOWN: ColorTags = ColorTags {
        matrix: MatrixCoefficients::Unknown,
        primaries: ColorPrimaries::Unknown,
        transfer: TransferCharacteristic::Unknown,
        range: ColorRange::Unknown,
    };
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioStreamInfo {
    pub sample_rate: u32,
    pub channels: u16,
    /// Provider's layout name, for example `stereo`.
    pub channel_layout: Option<String>,
    /// Provider's sample format name, for example `fltp`.
    pub sample_format: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_swaps_display_size() {
        let mut v = VideoStreamInfo {
            width: 3840,
            height: 2160,
            rotation: 90,
            nominal_rate: Some(FrameRate::FPS_24),
            average_rate: None,
            pixel: PixelLayout {
                format: "yuv422p10le".into(),
                bit_depth: 10,
                chroma: ChromaSubsampling::Cs422,
                planar: true,
                alpha: false,
            },
            color: ColorTags::UNKNOWN,
            sample_aspect_ratio: None,
        };
        assert_eq!(v.display_size(), (2160, 3840));
        v.rotation = 180;
        assert_eq!(v.display_size(), (3840, 2160));
    }

    fn stream(index: u32, start: i64, cut_off: Option<i64>, kind: StreamKind) -> StreamDescription {
        StreamDescription {
            index,
            time_base: TimeBase::new(1, 1000),
            start: Some(Time::from_secs_int(start)),
            duration: Some(Time::from_secs_int(10)),
            frame_count: None,
            cut_off: cut_off.map(Time::from_secs_int),
            codec: String::new(),
            profile: None,
            codec_tag: None,
            kind,
            tags: BTreeMap::new(),
        }
    }

    #[test]
    fn a_movie_cut_off_before_its_sound_has_none() {
        let picture = || {
            StreamKind::Video(VideoStreamInfo {
                width: 64,
                height: 36,
                rotation: 0,
                nominal_rate: Some(FrameRate::FPS_24),
                average_rate: None,
                pixel: PixelLayout {
                    format: "yuv420p".into(),
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Cs420,
                    planar: true,
                    alpha: false,
                },
                color: ColorTags::UNKNOWN,
                sample_aspect_ratio: None,
            })
        };
        let sound = || {
            StreamKind::Audio(AudioStreamInfo {
                sample_rate: 48_000,
                channels: 2,
                sample_format: "s16".into(),
                channel_layout: None,
            })
        };
        let of = |streams| {
            let d = SourceDescription {
                path: PathBuf::new(),
                container: "mov".into(),
                photo: false,
                duration: None,
                streams,
                tags: BTreeMap::new(),
                probed_by: String::new(),
            };
            let heard = d.audio().map(|(s, _)| s.index);
            let secs = |t: Option<Time>| t.map(|t| t.as_secs_f64() as i64);
            let lost = d.has_lost_sound();
            (heard, secs(d.cut_off()), secs(d.complete_until()), lost)
        };
        let movie = |p, s| of(vec![stream(0, 0, p, picture()), stream(1, 1, s, sound())]);
        assert_eq!(movie(None, None), (Some(1), None, None, false));
        let some = |heard, cut_off, complete| (heard, Some(cut_off), complete, false);
        assert_eq!(movie(Some(5), Some(4)), some(Some(1), 4, Some(4)));
        assert_eq!(movie(Some(5), Some(6)), some(Some(1), 5, Some(5)));
        // From the sound's start on, all of it is missing.
        let none = |complete| (None, Some(1), complete, true);
        assert_eq!(movie(Some(5), Some(1)), none(Some(5)));
        assert_eq!(movie(None, Some(1)), none(None));
        // Music of which nothing is there is still music.
        let music = of(vec![stream(0, 0, Some(0), sound())]);
        assert_eq!(music, (Some(0), Some(0), Some(0), true));
        // Timecode doesn't count.
        let timecode = stream(2, 0, Some(2), StreamKind::Data);
        let all = of(vec![stream(0, 0, Some(5), picture()), timecode]);
        assert_eq!(all, (None, Some(5), Some(5), false));
    }
}
