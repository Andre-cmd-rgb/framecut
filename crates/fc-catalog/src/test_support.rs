//! Source descriptions for unit tests.

use std::collections::BTreeMap;
use std::path::PathBuf;

use fc_core::{FrameRate, Time, TimeBase};
use fc_media::{
    AudioStreamInfo, ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, MatrixCoefficients,
    PixelLayout, SourceDescription, StreamDescription, StreamKind, TransferCharacteristic,
    VideoStreamInfo,
};

pub(crate) fn tb() -> TimeBase {
    TimeBase::new(1, 480)
}

/// A one-stream video description tagged like the iPhone Apple Log test clips.
pub(crate) fn video_desc(
    width: u32,
    height: u32,
    frames: u64,
    rate: FrameRate,
) -> SourceDescription {
    let duration = rate.time_of_frame(frames as i64);
    SourceDescription {
        path: PathBuf::from("x.mov"),
        container: "test".into(),
        photo: false,
        duration: Some(duration),
        streams: vec![StreamDescription {
            index: 0,
            time_base: tb(),
            start: Some(Time::ZERO),
            duration: Some(duration),
            frame_count: Some(frames),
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
                    matrix: MatrixCoefficients::Bt2020Ncl,
                    primaries: ColorPrimaries::Bt2020,
                    transfer: TransferCharacteristic::Unknown,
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

/// `d` with a second stream of stereo sound as long as the first.
pub(crate) fn with_sound(mut d: SourceDescription) -> SourceDescription {
    d.streams.push(StreamDescription {
        index: 1,
        frame_count: None,
        codec: "aac".into(),
        kind: StreamKind::Audio(AudioStreamInfo {
            sample_rate: 48_000,
            channels: 2,
            channel_layout: None,
            sample_format: "fltp".into(),
        }),
        ..d.streams[0].clone()
    });
    d
}

pub(crate) fn info_mut(d: &mut SourceDescription) -> &mut VideoStreamInfo {
    match &mut d.streams[0].kind {
        StreamKind::Video(v) => v,
        _ => unreachable!("test descriptions start with a video stream"),
    }
}
