//! Shared pieces for unit tests: sources and descriptions without real files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fc_color::{BitDepth, ProfileRegistry};
use fc_core::{FrameRate, Time, TimeBase};
use fc_media::{
    AudioStreamInfo, ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, MatrixCoefficients,
    PixelLayout, SourceDescription, StreamDescription, StreamKind, TransferCharacteristic,
    VideoStreamInfo,
};
use fc_render::ColorSetup;

use crate::resolve::ResolvedSource;

/// Any valid color setup: tests here don't look at color.
pub(crate) fn color_setup() -> ColorSetup {
    let profiles = ProfileRegistry::with_builtins();
    let profile = &profiles
        .profiles()
        .next()
        .expect("a built-in profile")
        .profile;
    ColorSetup::from_profile(profile, None, None, BitDepth::EIGHT)
}

/// A silent source at `path` whose media time starts at zero.
pub(crate) fn source(path: &Path) -> ResolvedSource {
    ResolvedSource {
        path: path.to_path_buf(),
        version: None,
        stream: 0,
        rotation: 0,
        color: color_setup(),
        start: Time::ZERO,
        rounded: None,
        audio_stream: None,
        pixel_aspect: (1, 1),
        is_proxy: false,
    }
}

/// A one-stream video description.
pub(crate) fn video_desc(
    width: u32,
    height: u32,
    frames: Option<u64>,
    rate: FrameRate,
) -> SourceDescription {
    let duration = frames.map(|f| rate.time_of_frame(f as i64));
    SourceDescription {
        path: PathBuf::from("x.mov"),
        container: "test".into(),
        photo: false,
        duration,
        streams: vec![StreamDescription {
            index: 0,
            time_base: TimeBase::new(1, 600),
            start: Some(Time::ZERO),
            duration,
            frame_count: frames,
            cut_off: None,
            codec: "hevc".into(),
            profile: None,
            codec_tag: None,
            kind: StreamKind::Video(VideoStreamInfo {
                width,
                height,
                rotation: 0,
                nominal_rate: Some(rate),
                average_rate: Some(rate),
                pixel: PixelLayout {
                    format: "test".into(),
                    bit_depth: 10,
                    chroma: ChromaSubsampling::Cs420,
                    planar: true,
                    alpha: false,
                },
                color: ColorTags {
                    matrix: MatrixCoefficients::Bt709,
                    primaries: ColorPrimaries::Bt709,
                    transfer: TransferCharacteristic::Bt709,
                    range: ColorRange::Limited,
                },
                sample_aspect_ratio: None,
            }),
            tags: BTreeMap::new(),
        }],
        tags: BTreeMap::new(),
        probed_by: "test".into(),
    }
}

/// Adds a sound stream at `rate` whose first sample is at `start`.
pub(crate) fn add_audio(d: &mut SourceDescription, start: Time, rate: u32, channels: u16) {
    d.streams.push(StreamDescription {
        index: d.streams.len() as u32,
        time_base: TimeBase::new(1, i64::from(rate)),
        start: Some(start),
        duration: d.duration,
        frame_count: None,
        cut_off: None,
        codec: "aac".into(),
        profile: None,
        codec_tag: None,
        kind: StreamKind::Audio(AudioStreamInfo {
            sample_rate: rate,
            channels,
            channel_layout: None,
            sample_format: "fltp".into(),
        }),
        tags: BTreeMap::new(),
    });
}

pub(crate) fn video_info_mut(d: &mut SourceDescription) -> &mut VideoStreamInfo {
    match &mut d.streams[0].kind {
        StreamKind::Video(v) => v,
        _ => unreachable!("test descriptions start with a video stream"),
    }
}
