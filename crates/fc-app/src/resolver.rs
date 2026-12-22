//! The playback engine's [`SourceResolver`] over the media catalog.
//!
//! The engine asks for a source on every decoded frame, so the resolver is an immutable
//! snapshot built when the catalog changes: lookups take no lock and do no probing. Preview
//! uses the camera proxy once the catalog has verified it, with the catalog's time mapping;
//! originals are used for export, when there is no usable proxy, or when the user asked for
//! full quality and the power profile allows it. Colors come from the catalog's selected input
//! profile (the user's choice, else the suggestion).

use std::collections::HashMap;

use fc_catalog::{Catalog, CatalogEntry, ExportGate, SourceFile, SourceRole};
use fc_color::{BitDepth, InputProfile, ProfileRegistry, Range, YuvMatrix};
use fc_core::{MediaId, Time};
use fc_media::{ColorRange, MatrixCoefficients};
use fc_playback::{AudioSource, ResolvedSource, SourceResolver};
use fc_power::PreviewCeiling;
use fc_render::ColorSetup;

/// Profile used for sources no profile matched: show the signal as a Rec.709 display picture,
/// which is what an unmanaged player would do.
const FALLBACK_PROFILE: &str = "rec709";

#[derive(Debug, Clone)]
struct Sources {
    original: Option<ResolvedSource>,
    /// The verified, enabled camera proxy.
    proxy: Option<ResolvedSource>,
    name: String,
    /// Why it can't be exported until the user chooses an input profile.
    unsupported_color: Option<String>,
    /// The original's sound; also of files without a picture.
    sound: Option<AudioSource>,
    /// The proxy's sound, if it has any.
    proxy_sound: Option<AudioSource>,
}

/// A snapshot of where every catalogued source is and how to color it.
#[derive(Debug, Default)]
pub struct CatalogResolver {
    sources: HashMap<MediaId, Sources>,
    /// The user asked to preview originals. Honoured only under a profile whose ceiling
    /// allows originals (plugged in).
    prefer_originals: bool,
}

impl CatalogResolver {
    pub fn build(
        catalog: &Catalog,
        profiles: &ProfileRegistry,
        prefer_originals: bool,
    ) -> CatalogResolver {
        let sources = catalog
            .entries()
            .map(|e| (e.id, sources_of(e, profiles)))
            .collect();
        CatalogResolver {
            sources,
            prefer_originals,
        }
    }

    /// Whether `media` would preview from its proxy under `ceiling`.
    pub fn previews_proxy(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<bool> {
        self.preview(media, ceiling).map(|s| s.is_proxy)
    }
}

impl SourceResolver for CatalogResolver {
    fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource> {
        let s = self.sources.get(&media)?;
        if self.prefer_originals
            && ceiling == PreviewCeiling::OriginalsAtViewerSize
            && let Some(o) = &s.original
        {
            return Some(o.clone());
        }
        s.proxy.clone().or_else(|| s.original.clone())
    }

    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        self.sources.get(&media)?.original.clone()
    }

    fn name(&self, media: MediaId) -> Option<String> {
        Some(self.sources.get(&media)?.name.clone())
    }

    fn unsupported_color(&self, media: MediaId) -> Option<String> {
        self.sources.get(&media)?.unsupported_color.clone()
    }

    fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
        let s = self.sources.get(&media)?;
        let proxy = s.proxy_sound.as_ref().filter(|_| !original);
        proxy.or(s.sound.as_ref()).cloned()
    }
}

fn sources_of(entry: &CatalogEntry, profiles: &ProfileRegistry) -> Sources {
    let profile = entry
        .input_profile()
        .and_then(|id| profiles.get(id))
        .or_else(|| profiles.get(FALLBACK_PROFILE));
    let original_start = entry
        .original
        .video()
        .and_then(|(s, _)| s.start)
        .unwrap_or(Time::ZERO);
    let original = resolve(&entry.original, profile, original_start, false);
    let sound = AudioSource::of(entry.original.path(), &entry.original.description, None);
    let preview = entry.preview_source();
    let (proxy, proxy_sound) = match preview.role {
        SourceRole::Proxy => {
            // Source time zero is the original's first presentation time; the mapping says
            // where that is on the proxy's clock.
            let start = preview.mapping.to_proxy(original_start);
            (
                resolve(preview.file, profile, start, true),
                AudioSource::of(preview.file.path(), &preview.file.description, Some(start)),
            )
        }
        SourceRole::Original => (None, None),
    };
    let diagnosis = entry.profile_diagnosis(profiles);
    Sources {
        original,
        proxy,
        name: entry.file_name(),
        unsupported_color: (diagnosis.export_gate() == ExportGate::Block)
            .then(|| diagnosis.explanation()),
        sound,
        proxy_sound,
    }
}

fn resolve(
    file: &SourceFile,
    profile: Option<&InputProfile>,
    start: Time,
    is_proxy: bool,
) -> Option<ResolvedSource> {
    let (stream, video) = file.video()?;
    let profile = profile?;
    let matrix = match &video.color.matrix {
        MatrixCoefficients::Bt601 => Some(YuvMatrix::Bt601),
        MatrixCoefficients::Bt709 => Some(YuvMatrix::Bt709),
        MatrixCoefficients::Bt2020Ncl => Some(YuvMatrix::Bt2020Ncl),
        MatrixCoefficients::Other(tag) => YuvMatrix::from_tag(tag),
        _ => None,
    };
    let range = match video.color.range {
        ColorRange::Limited => Some(Range::Limited),
        ColorRange::Full => Some(Range::Full),
        ColorRange::Unknown => None,
    };
    let depth = BitDepth::new(video.pixel.bit_depth.max(8))?;
    Some(ResolvedSource {
        path: file.path().to_path_buf(),
        stream: stream.index,
        rotation: video.rotation,
        color: ColorSetup::from_profile(profile, matrix, range, depth),
        start,
        audio_stream: file.description.audio().map(|(s, _)| s.index),
        pixel_aspect: video.sample_aspect_ratio.unwrap_or((1, 1)),
        is_proxy,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{footage, importer, profiles};
    use fc_catalog::import::verification_preferences;
    use fc_core::IdAllocator;
    use fc_power::{MachineInfo, PowerObservation, UserOverride, decide};

    fn catalog_of(names: &[&str]) -> Option<(Catalog, Vec<MediaId>)> {
        let dir = footage()?;
        let importer = importer();
        let power = decide(
            &PowerObservation::DESKTOP,
            UserOverride::Automatic,
            MachineInfo::detect(),
        );
        let mut catalog = Catalog::new();
        let mut ids = IdAllocator::new();
        let mut out = Vec::new();
        for name in names {
            let original = dir.join(name);
            let proxy = dir.join("Proxy").join(name);
            let mut clip = importer
                .import_clip(&original, Some(&proxy))
                .expect("import test clip");
            if let Some(p) = &clip.proxy
                && p.needs_verification()
            {
                let (o, p) =
                    importer.verify_pairing(&clip.original, p, &verification_preferences(&power));
                clip.original = o;
                clip.proxy = Some(p);
            }
            out.push(catalog.add(clip, &mut ids));
        }
        Some((catalog, out))
    }

    #[test]
    fn verified_proxy_for_preview_original_for_export() {
        let Some((catalog, ids)) = catalog_of(&["A001_06150832_C075.mov"]) else {
            return;
        };
        let r = CatalogResolver::build(&catalog, &profiles(), false);
        let id = ids[0];
        let entry = catalog.get(id).unwrap();
        let preview = r.preview(id, PreviewCeiling::ProxyAtViewerSize).unwrap();
        assert!(preview.is_proxy);
        assert!(preview.path.ends_with("Proxy/A001_06150832_C075.mov"));
        // Verified proxies share the original's clock.
        let (ostream, _) = entry.original.video().unwrap();
        assert_eq!(preview.start, ostream.start.unwrap_or(Time::ZERO));
        assert!(preview.audio_stream.is_some());
        let sound = r.audio(id, false).unwrap();
        assert_eq!((&sound.path, sound.start), (&preview.path, preview.start));
        assert_eq!(Some(sound.stream), preview.audio_stream);
        assert_eq!(r.audio(id, true).unwrap().path, entry.path());
        assert_eq!(preview.rotation, 0);
        assert_eq!(preview.pixel_aspect, (1, 1));
        // Apple Log through the selected profile, with the proxy's own 10-bit tags.
        assert_eq!(entry.input_profile(), Some("apple-log"));
        let apple = profiles();
        let apple = apple.get("apple-log").unwrap();
        assert_eq!(preview.color.transfer, apple.transfer);
        assert_eq!(preview.color.space, apple.space());

        let original = r.original(id).unwrap();
        assert!(!original.is_proxy);
        assert_eq!(original.path, entry.path());
        assert_eq!(original.stream, ostream.index);

        // Originals in preview only when asked for and the profile allows it.
        let full = CatalogResolver::build(&catalog, &profiles(), true);
        assert!(
            full.preview(id, PreviewCeiling::ProxyAtViewerSize)
                .unwrap()
                .is_proxy
        );
        assert!(
            !full
                .preview(id, PreviewCeiling::OriginalsAtViewerSize)
                .unwrap()
                .is_proxy
        );
        assert_eq!(
            r.previews_proxy(id, PreviewCeiling::OriginalsAtViewerSize),
            Some(true)
        );
        assert!(
            r.preview(MediaId(9999), PreviewCeiling::ProxyAtViewerSize)
                .is_none()
        );
    }

    #[test]
    fn rotation_and_anamorphic_proxies() {
        let Some((catalog, ids)) =
            catalog_of(&["A001_06150834_C076.mov", "A001_07201956_C119.mov"])
        else {
            return;
        };
        let r = CatalogResolver::build(&catalog, &profiles(), false);
        // Portrait: the proxy keeps the original's rotation.
        let portrait = r
            .preview(ids[0], PreviewCeiling::ProxyAtViewerSize)
            .unwrap();
        assert!(portrait.is_proxy);
        assert_eq!(portrait.rotation, 90);
        // C119's proxy is stored 16:9 with 3:4 pixels and shows the original's 4:3 picture:
        // it pairs, and preview uses it with its own pixel aspect.
        let anamorphic = r
            .preview(ids[1], PreviewCeiling::ProxyAtViewerSize)
            .unwrap();
        assert!(anamorphic.is_proxy);
        assert_eq!(anamorphic.pixel_aspect, (3, 4));
        assert_ne!(anamorphic.path, catalog.get(ids[1]).unwrap().path());
    }

    #[test]
    fn user_proxy_override_is_honoured() {
        let Some((mut catalog, ids)) = catalog_of(&["A001_06150832_C075.mov"]) else {
            return;
        };
        catalog.overrides_mut(ids[0]).unwrap().disable_proxy = true;
        let r = CatalogResolver::build(&catalog, &profiles(), false);
        assert!(
            !r.preview(ids[0], PreviewCeiling::ProxyAtViewerSize)
                .unwrap()
                .is_proxy
        );
    }

    #[test]
    fn files_without_a_picture_have_sound() {
        let dir = crate::testing::TempDir::new("resolver-sound");
        let path = dir.path().join("music.wav");
        // A tenth of a second of 44.1 kHz stereo, 16-bit.
        let data = vec![0u8; 4410 * 4];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for field in [16u32, 1 | 2 << 16, 44_100, 44_100 * 4, 4 | 16 << 16] {
            wav.extend_from_slice(&field.to_le_bytes());
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(&path, wav).unwrap();

        let clip = importer().import_clip(&path, None).expect("import music");
        let mut catalog = Catalog::new();
        let id = catalog.add(clip, &mut IdAllocator::new());
        let r = CatalogResolver::build(&catalog, &profiles(), false);
        assert!(
            r.original(id).is_none() && r.preview(id, PreviewCeiling::ProxyAtViewerSize).is_none()
        );
        for original in [false, true] {
            let sound = r.audio(id, original).expect("its sound");
            assert_eq!(sound.path, catalog.get(id).unwrap().path());
            assert_eq!(sound.start, Time::ZERO);
            let format = sound.format.unwrap();
            assert_eq!((format.sample_rate, format.channels), (44_100, 2));
        }
        assert!(r.audio(MediaId(9999), false).is_none());
    }
}
