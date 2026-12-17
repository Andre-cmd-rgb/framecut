//! Checks a written file against what was asked for, by probing it with the providers.

use std::path::Path;

use fc_core::{FrameRate, Time};
use fc_media::{ChromaSubsampling, ColorTags, Container, ProviderRegistry, WriterSpec};

/// What the written file turned out to contain.
#[derive(Debug, Clone, PartialEq)]
pub struct Validation {
    pub codec: String,
    pub profile: Option<String>,
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub chroma: ChromaSubsampling,
    pub frames: u64,
    pub duration: Time,
    pub color: ColorTags,
    pub audio: Option<AudioCheck>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioCheck {
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration: Time,
}

fn within_frame(a: Time, b: Time, rate: FrameRate) -> bool {
    let d = if a > b { a - b } else { b - a };
    d <= rate.frame_duration()
}

/// Probes `path` and compares it with `spec` and the expected frame count. Every mismatch is
/// reported, not just the first.
pub(crate) fn validate(
    path: &Path,
    providers: &ProviderRegistry,
    spec: &WriterSpec,
    frames: u64,
) -> Result<Validation, String> {
    let desc = providers
        .probe(path)
        .map_err(|e| format!("can't read it back: {e}"))?;
    let v = &spec.video;
    let rate = v.frame_rate;
    let expected = rate.time_of_frame(frames as i64);
    let mut problems = Vec::new();

    let Some((vs, video)) = desc.video() else {
        return Err("no video stream".into());
    };
    if vs.codec != v.codec.short_name() {
        problems.push(format!(
            "codec {} instead of {}",
            vs.codec,
            v.codec.short_name()
        ));
    }
    if (video.width, video.height) != (v.width, v.height) {
        problems.push(format!(
            "size {}x{} instead of {}x{}",
            video.width, video.height, v.width, v.height
        ));
    }
    // Pictures are rendered upright; a rotation tag would turn them again in players.
    if video.rotation != 0 {
        problems.push(format!("tagged to rotate by {}°", video.rotation));
    }
    if video.sample_aspect_ratio.is_some_and(|(n, d)| n != d) {
        problems.push(format!("non-square pixels {:?}", video.sample_aspect_ratio));
    }
    if video.pixel.bit_depth != v.bit_depth {
        problems.push(format!(
            "{}-bit instead of {}-bit",
            video.pixel.bit_depth, v.bit_depth
        ));
    }
    if video.pixel.chroma != v.chroma {
        problems.push(format!(
            "chroma {:?} instead of {:?}",
            video.pixel.chroma, v.chroma
        ));
    }
    if video.color != v.color {
        problems.push(format!(
            "color tags {:?} instead of {:?}",
            video.color, v.color
        ));
    }
    match vs.frame_count {
        Some(n) if n == frames => {}
        Some(n) => problems.push(format!("{n} frames instead of {frames}")),
        None => problems.push("frame count unknown".into()),
    }
    let duration = vs.duration.or(desc.duration).unwrap_or(Time::ZERO);
    if !within_frame(duration, expected, rate) {
        problems.push(format!("video lasts {duration} instead of {expected}"));
    }
    let brand = desc.tags.get("major_brand").map(|b| b.trim().to_string());
    match (spec.container, brand.as_deref()) {
        (Container::Mov, Some(b)) if b != "qt" => {
            problems.push(format!("container brand {b} instead of QuickTime"))
        }
        (Container::Mp4, Some("qt")) => problems.push("QuickTime container instead of MP4".into()),
        _ => {}
    }

    let audio = match (&spec.audio, desc.audio()) {
        (None, _) => None,
        (Some(_), None) => {
            problems.push("no audio stream".into());
            None
        }
        (Some(want), Some((s, a))) => {
            if s.codec != want.codec.short_name() {
                problems.push(format!(
                    "audio codec {} instead of {}",
                    s.codec,
                    want.codec.short_name()
                ));
            }
            if (a.sample_rate, a.channels) != (want.format.sample_rate, want.format.channels) {
                problems.push(format!(
                    "audio {} Hz {} ch instead of {} Hz {} ch",
                    a.sample_rate, a.channels, want.format.sample_rate, want.format.channels
                ));
            }
            let d = s.duration.unwrap_or(Time::ZERO);
            if !within_frame(d, expected, rate) {
                problems.push(format!("audio lasts {d} instead of {expected}"));
            }
            Some(AudioCheck {
                codec: s.codec.clone(),
                sample_rate: a.sample_rate,
                channels: a.channels,
                duration: d,
            })
        }
    };

    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    Ok(Validation {
        codec: vs.codec.clone(),
        profile: vs.profile.clone(),
        width: video.width,
        height: video.height,
        bit_depth: video.pixel.bit_depth,
        chroma: video.pixel.chroma,
        frames,
        duration,
        color: video.color.clone(),
        audio,
    })
}
