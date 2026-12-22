//! Which file to decode for a timeline clip, and how to color it.
//!
//! The media catalog implements [`SourceResolver`] with verified proxy pairings and the
//! user's profile choices. [`ProbeResolver`] is a small stand-in that probes files directly,
//! for tests and tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fc_color::profile::hint_keys;
use fc_color::{BitDepth, ProfileRegistry, Range, SourceHints, UnhandledTransfer, YuvMatrix};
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
    /// What people call `media`, its file name, for messages. Resolvers that know offline
    /// media should name it too.
    fn name(&self, media: MediaId) -> Option<String> {
        let path = self.original(media)?.path;
        Some(path.file_name()?.to_string_lossy().into_owned())
    }
    /// Why an export of `media` would silently have wrong colors, if it would: its curve or
    /// gamut has no profile and the user hasn't chosen one. Preview shows it as it can;
    /// exports refuse it.
    fn unsupported_color(&self, media: MediaId) -> Option<String> {
        let _ = media;
        None
    }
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
        ProbeResolver {
            providers,
            profiles,
            paths: HashMap::new(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn insert(&mut self, media: MediaId, original: impl Into<PathBuf>) {
        self.paths.insert(media, original.into());
    }

    fn probe(&self, path: &Path) -> Option<SourceDescription> {
        self.providers.probe(path).ok()
    }

    fn resolve(
        &self,
        path: &Path,
        desc: &SourceDescription,
        color_from: &SourceDescription,
        is_proxy: bool,
    ) -> Option<ResolvedSource> {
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

    /// Whether `proxy` may stand in for `original`: the same number of frames (known on both
    /// sides) at the same rate, the same orientation and the same displayed shape (pixel
    /// aspect included: anamorphic proxies are fine).
    fn is_proxy_of(original: &SourceDescription, proxy: &SourceDescription) -> bool {
        let (Some((os, ov)), Some((ps, pv))) = (original.video(), proxy.video()) else {
            return false;
        };
        let shape = |v: &fc_media::VideoStreamInfo| {
            let (n, d) = v.sample_aspect_ratio.unwrap_or((1, 1));
            v.width as f64 * n as f64 / d as f64 / v.height.max(1) as f64
        };
        let same_aspect = (shape(ov) - shape(pv)).abs() < 0.01 * shape(ov);
        os.frame_count.is_some()
            && os.frame_count == ps.frame_count
            && ov.nominal_rate == pv.nominal_rate
            && ov.rotation == pv.rotation
            && same_aspect
    }

    /// Resolves once per media and kind. Failures are remembered too: an offline or
    /// unreadable file is probed once, not on every frame that asks for it.
    fn lookup(&self, media: MediaId, want_proxy: bool) -> Option<ResolvedSource> {
        let key = (media, want_proxy);
        if let Some(hit) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return hit.clone();
        }
        let original = self.paths.get(&media)?;
        let resolved = self.probe(original).and_then(|odesc| {
            if want_proxy {
                Self::camera_proxy(original).and_then(|proxy| {
                    let pdesc = self.probe(&proxy)?;
                    Self::is_proxy_of(&odesc, &pdesc)
                        .then(|| self.resolve(&proxy, &pdesc, &odesc, true))?
                })
            } else {
                None
            }
            .or_else(|| self.resolve(original, &odesc, &odesc, false))
        });
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, resolved.clone());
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

    fn name(&self, media: MediaId) -> Option<String> {
        let name = self.paths.get(&media)?.file_name()?;
        Some(name.to_string_lossy().into_owned())
    }

    fn unsupported_color(&self, media: MediaId) -> Option<String> {
        let desc = self.probe(self.paths.get(&media)?)?;
        desc.video()?;
        let selection = self.profiles.select(&color_hints(&desc), None).ok()?;
        if selection.profile.is_some() {
            return None;
        }
        Some(match selection.unhandled_transfer {
            Some(UnhandledTransfer::Pq) => "it is tagged PQ (HDR10)".into(),
            Some(UnhandledTransfer::Hlg) => "it is tagged HLG (HDR)".into(),
            None => "no input profile recognizes it".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use fc_core::FrameRate;
    use fc_media::{
        AudioFormat, AudioSession, DecodePreferences, MediaError, MediaProvider, VideoSession,
    };

    use super::*;
    use crate::test_support::{video_desc, video_info_mut};

    #[test]
    fn proxies_need_the_same_known_frames_rate_orientation_and_shape() {
        let rate = FrameRate::FPS_24;
        let original = video_desc(3840, 2160, Some(240), rate);
        let proxy = video_desc(1920, 1080, Some(240), rate);
        assert!(ProbeResolver::is_proxy_of(&original, &proxy));

        let shorter = video_desc(1920, 1080, Some(239), rate);
        assert!(!ProbeResolver::is_proxy_of(&original, &shorter));
        let unknown = video_desc(1920, 1080, None, rate);
        assert!(
            !ProbeResolver::is_proxy_of(&video_desc(3840, 2160, None, rate), &unknown),
            "unverifiable"
        );
        let other_rate = video_desc(1920, 1080, Some(240), FrameRate::FPS_25);
        assert!(!ProbeResolver::is_proxy_of(&original, &other_rate));
        let mut rotated = proxy.clone();
        video_info_mut(&mut rotated).rotation = 90;
        assert!(!ProbeResolver::is_proxy_of(&original, &rotated));
        let square = video_desc(1080, 1080, Some(240), rate);
        assert!(!ProbeResolver::is_proxy_of(&original, &square));
        // Anamorphic: half the width with 2:1 pixels shows the same shape.
        let mut anamorphic = video_desc(960, 1080, Some(240), rate);
        video_info_mut(&mut anamorphic).sample_aspect_ratio = Some((2, 1));
        assert!(ProbeResolver::is_proxy_of(&original, &anamorphic));
    }

    /// Describes every file that exists the same way.
    #[derive(Debug)]
    struct Described(SourceDescription);

    impl MediaProvider for Described {
        fn name(&self) -> &'static str {
            "described"
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
            match path.file_name() {
                Some(name) if name == "missing.mov" => Err(MediaError::NotFound(path.into())),
                _ => Ok(self.0.clone()),
            }
        }
        fn open_video(
            &self,
            _: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            Err(MediaError::Unsupported("only described".into()))
        }
        fn open_audio(
            &self,
            _: &Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            Err(MediaError::Unsupported("only described".into()))
        }
    }

    #[test]
    fn colors_no_profile_covers_are_named() {
        use fc_media::TransferCharacteristic as T;
        for (transfer, why) in [(T::Bt709, None), (T::Pq, Some("PQ")), (T::Hlg, Some("HLG"))] {
            let mut desc = video_desc(1920, 1080, Some(24), FrameRate::FPS_24);
            video_info_mut(&mut desc).color.transfer = transfer;
            let mut providers = ProviderRegistry::new();
            providers.register(Arc::new(Described(desc)));
            let mut r = ProbeResolver::new(providers, ProfileRegistry::with_builtins());
            r.insert(MediaId(1), "folder/beach.mov");
            r.insert(MediaId(2), "folder/missing.mov");
            assert_eq!(r.name(MediaId(1)).as_deref(), Some("beach.mov"));
            assert_eq!(r.name(MediaId(3)), None);
            let said = r.unsupported_color(MediaId(1));
            assert_eq!(said.is_some(), why.is_some(), "{said:?}");
            assert!(said.is_none_or(|s| s.contains(why.unwrap())));
            assert_eq!(r.original(MediaId(1)).is_some(), why.is_none());
            // A missing file is offline, not of an unknown color.
            assert_eq!(r.unsupported_color(MediaId(2)), None);
        }
    }

    /// Fails every probe and counts them.
    #[derive(Debug, Default)]
    struct Offline(AtomicU32);

    impl MediaProvider for Offline {
        fn name(&self) -> &'static str {
            "offline"
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(MediaError::Unsupported(format!(
                "{} is offline",
                path.display()
            )))
        }
        fn open_video(
            &self,
            _: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            Err(MediaError::Unsupported("offline".into()))
        }
        fn open_audio(
            &self,
            _: &Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            Err(MediaError::Unsupported("offline".into()))
        }
    }

    #[test]
    fn an_offline_file_is_probed_once() {
        let offline = Arc::new(Offline::default());
        let mut providers = ProviderRegistry::new();
        providers.register(offline.clone());
        let mut resolver = ProbeResolver::new(providers, ProfileRegistry::with_builtins());
        let mut project = fc_timeline::Project::new();
        let media = project.add_media("missing.mov");
        resolver.insert(media, "missing.mov");
        for _ in 0..10 {
            assert!(
                resolver
                    .preview(media, PreviewCeiling::ProxyAtViewerSize)
                    .is_none()
            );
        }
        assert_eq!(offline.0.load(Ordering::SeqCst), 1);
    }
}
