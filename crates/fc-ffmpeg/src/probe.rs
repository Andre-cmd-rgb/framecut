//! Probing: container and stream metadata without decoding.

use std::collections::BTreeMap;
use std::path::Path;

use fc_core::{Time, TimeBase};
use fc_media::{
    AudioStreamInfo, MediaError, SourceDescription, StreamDescription, StreamKind, VideoStreamInfo,
};
use ffmpeg_next::ffi;
use ffmpeg_next::media::Type as Medium;

use crate::convert::{self, cstr};
use crate::open_input;

fn dict(d: ffmpeg_next::DictionaryRef<'_>) -> BTreeMap<String, String> {
    d.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Clockwise display rotation in degrees (0, 90, 180, 270) from the display matrix side data.
fn rotation(par: &ffi::AVCodecParameters) -> u16 {
    // SAFETY: `coded_side_data` has `nb_coded_side_data` entries, owned by the parameters.
    let sd = unsafe {
        ffi::av_packet_side_data_get(
            par.coded_side_data,
            par.nb_coded_side_data,
            ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
        )
    };
    if sd.is_null() {
        return 0;
    }
    // SAFETY: display matrix side data holds nine i32 values.
    let sd = unsafe { &*sd };
    if sd.size < 9 * 4 || sd.data.is_null() {
        return 0;
    }
    // `av_display_rotation_get` is counterclockwise; negate for the clockwise display turn.
    let ccw = unsafe { ffi::av_display_rotation_get(sd.data as *const i32) };
    if ccw.is_nan() {
        return 0;
    }
    let cw = (-ccw).round() as i64;
    (((cw % 360) + 360) % 360) as u16 / 90 * 90
}

pub fn probe(path: &Path, probed_by: String) -> Result<SourceDescription, MediaError> {
    let input = open_input(path)?;
    let container = input.format().name().to_string();
    // SAFETY: the format context is valid while `input` lives.
    let raw_duration = unsafe { (*input.as_ptr()).duration };
    let duration = convert::ts(raw_duration, TimeBase::new(1, ffi::AV_TIME_BASE as i64));

    let mut streams = Vec::new();
    for stream in input.streams() {
        let Some(tb) = convert::time_base(stream.time_base().into()) else {
            continue;
        };
        let params = stream.parameters();
        // SAFETY: parameters stay valid while `input` lives.
        let par = unsafe { &*params.as_ptr() };
        let codec = cstr(unsafe { ffi::avcodec_get_name(par.codec_id) }).unwrap_or_default();
        let profile = (par.profile != ffi::AV_PROFILE_UNKNOWN)
            .then(|| cstr(unsafe { ffi::avcodec_profile_name(par.codec_id, par.profile) }))
            .flatten();
        let codec_tag = (par.codec_tag != 0).then(|| {
            let b = par.codec_tag.to_le_bytes();
            b.iter()
                .map(|&c| if c.is_ascii_graphic() { c as char } else { '?' })
                .collect::<String>()
        });

        let kind = match params.medium() {
            Medium::Video => {
                // SAFETY: for video parameters `format` is an AVPixelFormat value.
                let pix: ffi::AVPixelFormat = unsafe { std::mem::transmute(par.format) };
                let sar = convert::rational(par.sample_aspect_ratio)
                    .filter(|r| r.is_positive())
                    .map(|r| (r.num() as u32, r.den() as u32));
                StreamKind::Video(VideoStreamInfo {
                    width: par.width.max(0) as u32,
                    height: par.height.max(0) as u32,
                    rotation: rotation(par),
                    nominal_rate: convert::frame_rate(stream.rate().into()),
                    average_rate: convert::frame_rate(stream.avg_frame_rate().into()),
                    pixel: convert::pixel_layout(pix),
                    color: convert::color_tags(
                        par.color_space,
                        par.color_primaries,
                        par.color_trc,
                        par.color_range,
                    ),
                    sample_aspect_ratio: sar,
                })
            }
            Medium::Audio => {
                // SAFETY: for audio parameters `format` is an AVSampleFormat value.
                let fmt: ffi::AVSampleFormat = unsafe { std::mem::transmute(par.format) };
                let mut layout_buf = [0 as std::os::raw::c_char; 64];
                let n = unsafe {
                    ffi::av_channel_layout_describe(
                        &par.ch_layout,
                        layout_buf.as_mut_ptr(),
                        layout_buf.len(),
                    )
                };
                StreamKind::Audio(AudioStreamInfo {
                    sample_rate: par.sample_rate.max(0) as u32,
                    channels: par.ch_layout.nb_channels.max(0) as u16,
                    channel_layout: (n > 0).then(|| cstr(layout_buf.as_ptr())).flatten(),
                    sample_format: cstr(unsafe { ffi::av_get_sample_fmt_name(fmt) })
                        .unwrap_or_default(),
                })
            }
            Medium::Data | Medium::Attachment | Medium::Subtitle => StreamKind::Data,
            _ => StreamKind::Unknown,
        };

        let frames = stream.frames();
        streams.push(StreamDescription {
            index: stream.index() as u32,
            time_base: tb,
            start: convert::ts(stream.start_time(), tb),
            duration: convert::ts(stream.duration(), tb).filter(|d| *d > Time::ZERO),
            frame_count: (frames > 0).then_some(frames as u64),
            codec,
            profile,
            codec_tag,
            kind,
            tags: dict(stream.metadata()),
        });
    }

    Ok(SourceDescription {
        path: path.to_path_buf(),
        container,
        duration,
        streams,
        tags: dict(input.metadata()),
        probed_by,
    })
}
