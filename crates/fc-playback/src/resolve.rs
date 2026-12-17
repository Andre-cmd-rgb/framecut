//! Which file to decode for a timeline clip, and how to color it.
//!
//! The media catalog implements [`SourceResolver`] with verified proxy pairings and the
//! user's profile choices. [`ProbeResolver`] is a small stand-in that probes files directly,
//! for tests and tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fc_color::profile::hint_keys;
use fc_color::{BitDepth, ProfileRegistry, Range, SourceHints, YuvMatrix};
use fc_core::{MediaId, Time};
use fc_media::{ColorRange, MatrixCoefficients, ProviderRegistry, SourceDescription};
use fc_power::PreviewCeiling;
use fc_render::ColorSetup;

/// A decodable source for a timeline media reference.
#[derive(Debug, Clone)]
pub struct ResolvedSource {
    pub path: PathBuf,
    pub stream: u32,
    /// Clockwise display rotation.
    pub rotation: u16,
    pub color: ColorSetup,
    /// Media time of source time zero: the video stream's first presentation time.
    pub start: Time,
    /// The audio stream to play, if the file has one.
    pub audio_stream: Option<u32>,
    /// Sample aspect ratio, width:height.
    pub pixel_aspect: (u32, u32),
    /// This is a proxy, not the original.
    pub is_proxy: bool,
}

pub trait SourceResolver: Send + Sync + std::fmt::Debug {
    /// The source to preview `media` with under `ceiling`.
    fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource>;
    /// The original, for export and full-quality inspection.
    fn original(&self, media: MediaId) -> Option<ResolvedSource>;
}

/// Resolves by probing: originals from a path table, camera proxies from a `Proxy/`
/// folder next to them when frame counts and rotation match.
#[derive(Debug)]
pub struct ProbeResolver {
    providers: ProviderRegistry,
    profiles: ProfileRegistry,
    paths: HashMap<MediaId, PathBuf>,
    cache: Mutex<HashMap<(MediaId, bool), Option<ResolvedSource>>>,
}

fn color_hints(desc: &SourceDescription) -> SourceHints {
    let mut hints = SourceHints::new();
    for (k, v) in &desc.tags {
        hints.insert(k.clone(), v.clone());
    }
    if let Some((stream, video)) = desc.video() {
        use fc_media::{ColorPrimaries as P, TransferCharacteristic as T};
        hints.insert(hint_keys::CODEC, stream.codec.clone());
        // FFmpeg's tag names, which profile match rules use.
        let primaries = match &video.color.primaries {
            P::Bt601 => "smpte170m".to_string(),
            P::Bt709 => "bt709".into(),
            P::Bt2020 => "bt2020".into(),
            P::DciP3 => "smpte431".into(),
            P::DisplayP3 => "smpte432".into(),
            P::Unknown => "unknown".into(),
            P::Other(s) => s.clone(),
        };
        let matrix = match &video.color.matrix {
            MatrixCoefficients::Bt601 => "smpte170m".to_string(),
            MatrixCoefficients::Bt709 => "bt709".into(),
            MatrixCoefficients::Bt2020Ncl => "bt2020nc".into(),
            MatrixCoefficients::Bt2020Cl => "bt2020c".into(),
            MatrixCoefficients::Rgb => "gbr".into(),
            MatrixCoefficients::Unknown => "unknown".into(),
            MatrixCoefficients::Other(s) => s.clone(),
        };
        let transfer = match &video.color.transfer {
            T::Bt709 => "bt709".to_string(),
            T::Srgb => "iec61966-2-1".into(),
            T::Linear => "linear".into(),
            T::Pq => "smpte2084".into(),
            T::Hlg => "arib-std-b67".into(),
            T::Unknown => "unknown".into(),
            T::Other(s) => s.clone(),
        };
        hints.insert(hint_keys::COLOR_PRIMARIES, primaries);
        hints.insert(hint_keys::COLOR_MATRIX, matrix);
        hints.insert(hint_keys::COLOR_TRANSFER, transfer);
    }
    hints
}

impl ProbeResolver {
    pub fn new(providers: ProviderRegistry, profiles: ProfileRegistry) -> ProbeResolver {
        ProbeResolver { providers, profiles, paths: HashMap::new(), cache: Mutex::new(HashMap::new()) }
    }

    pub fn insert(&mut self, media: MediaId, original: impl Into<PathBuf>) {
        self.paths.insert(media, original.into());
    }

    fn probe(&self, path: &Path) -> Option<SourceDescription> {
        self.providers.probe(path).ok()
    }

    fn resolve(&self, path: &Path, desc: &SourceDescription, color_from: &SourceDescription, is_proxy: bool) -> Option<ResolvedSource> {
        let (stream, video) = desc.video()?;
        let hints = color_hints(color_from);
        let selection = self.profiles.select(&hints, None).ok()?;
        let profile = selection.profile?;
        let matrix = match video.color.matrix {
            MatrixCoefficients::Bt709 => Some(YuvMatrix::Bt709),
            MatrixCoefficients::Bt2020Ncl => Some(YuvMatrix::Bt2020Ncl),
            MatrixCoefficients::Bt601 => Some(YuvMatrix::Bt601),
            _ => None,
        };
        let range = match video.color.range {
            ColorRange::Limited => Some(Range::Limited),
            ColorRange::Full => Some(Range::Full),
            ColorRange::Unknown => None,
        };
        let depth = BitDepth::new(video.pixel.bit_depth.max(8))?;
        Some(ResolvedSource {
            path: path.to_path_buf(),
            stream: stream.index,
            rotation: video.rotation,
            color: ColorSetup::from_profile(profile, matrix, range, depth),
            start: stream.start.unwrap_or(Time::ZERO),
            audio_stream: desc.audio().map(|(s, _)| s.index),
            pixel_aspect: video.sample_aspect_ratio.unwrap_or((1, 1)),
            is_proxy,
        })
    }

    fn camera_proxy(original: &Path) -> Option<PathBuf> {
        let p = original.parent()?.join("Proxy").join(original.file_name()?);
        p.exists().then_some(p)
    }

    fn lookup(&self, media: MediaId, want_proxy: bool) -> Option<ResolvedSource> {
        let key = (media, want_proxy);
        if let Some(hit) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return hit.clone();
        }
        let original = self.paths.get(&media)?;
        let odesc = self.probe(original)?;
        let resolved = if want_proxy {
            Self::camera_proxy(original).and_then(|proxy| {
                let pdesc = self.probe(&proxy)?;
                let (os, ov) = odesc.video()?;
                let (ps, pv) = pdesc.video()?;
                // Same frames, same orientation and the same displayed shape (pixel aspect
                // included: anamorphic proxies are fine), or not a proxy.
                let shape = |v: &fc_media::VideoStreamInfo| {
                    let (n, d) = v.sample_aspect_ratio.unwrap_or((1, 1));
                    v.width as f64 * n as f64 / d as f64 / v.height as f64
                };
                let same_aspect = (shape(ov) - shape(pv)).abs() < 0.01 * shape(ov);
                if os.frame_count != ps.frame_count || ov.rotation != pv.rotation || !same_aspect {
                    return None;
                }
                self.resolve(&proxy, &pdesc, &odesc, true)
            })
        } else {
            None
        }
        .or_else(|| self.resolve(original, &odesc, &odesc, false));
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, resolved.clone());
        resolved
    }
}

impl SourceResolver for ProbeResolver {
    fn preview(&self, media: MediaId, _ceiling: PreviewCeiling) -> Option<ResolvedSource> {
        // A verified proxy is always the cheapest path. Originals in preview need proof that
        // the GPU decodes them in hardware, which the catalog records; this stand-in doesn't.
        self.lookup(media, true)
    }

    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        self.lookup(media, false)
    }
}
