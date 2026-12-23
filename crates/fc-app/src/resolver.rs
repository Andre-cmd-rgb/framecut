//! The playback engine's [`SourceResolver`] over the media catalog.
//!
//! The engine asks from its own threads, once per clip and again after an edit, so the resolver
//! is an immutable snapshot built when the catalog changes: lookups take no lock and do no
//! probing. Preview
//! uses the camera proxy once the catalog has verified it, with the catalog's time mapping;
//! originals are used for export, when there is no usable proxy, or when the user asked for
//! full quality and the power profile allows it. Colors come from the catalog's diagnosis of
//! the input profile (the user's choice, a recognized one, or one that is only assumed, which
//! the media browser and the inspector say). Sound comes from the file that is previewed, or
//! from the original when its proxy was made without sound.

use std::collections::HashMap;
use std::time::SystemTime;

use fc_catalog::{Catalog, CatalogEntry, ExportGate, SourceFile, SourceRole};
use fc_color::{BitDepth, InputProfile, ProfileRegistry, Range, YuvMatrix};
use fc_core::{MediaId, Time};
use fc_media::{ColorRange, MatrixCoefficients};
use fc_playback::{AudioSource, FileVersion, ResolvedSource, RoundedTimes, SourceResolver};
use fc_power::PreviewCeiling;
use fc_render::ColorSetup;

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

    /// What the picture of `media` would preview from under `ceiling`, if it has one to show.
    pub fn shown_from(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<&'static str> {
        Some(match self.previews_proxy(media, ceiling)? {
            true => "Camera proxy",
            false => "Original media",
        })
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
        // The mixer doesn't know the power profile. The proxy's sound is the original's on the
        // same clock, so which of the two files plays is not heard.
        proxy.or(s.sound.as_ref()).cloned()
    }
}

fn sources_of(entry: &CatalogEntry, profiles: &ProfileRegistry) -> Sources {
    let profile = entry
        .profile_diagnosis(profiles)
        .preview_profile()
        .and_then(|id| profiles.get(id));
    let original_start = entry
        .original
        .video()
        .and_then(|(s, _)| s.start)
        .unwrap_or(Time::ZERO);
    let original = resolve(&entry.original, profile, original_start, false);
    let sound = sound_of(&entry.original, None);
    let preview = entry.preview_source();
    let (proxy, proxy_sound) = match preview.role {
        SourceRole::Proxy => {
            // Source time zero is the original's first presentation time; the mapping says
            // where that is on the proxy's clock.
            let start = preview.mapping.to_proxy(original_start);
            (
                resolve(preview.file, profile, start, true),
                sound_of(preview.file, Some(start)),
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

/// The version of `file` that the catalog knows. When a file is replaced on disk and read again,
/// playback lets go of everything it has of the one before.
fn version(file: &SourceFile) -> FileVersion {
    FileVersion {
        size: file.stamp.size,
        modified: file.stamp.modified.map(SystemTime::from),
    }
}

fn sound_of(file: &SourceFile, start: Option<Time>) -> Option<AudioSource> {
    AudioSource::of(file.path(), Some(version(file)), &file.description, start)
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
        version: Some(version(file)),
        stream: stream.index,
        rotation: video.rotation,
        color: ColorSetup::from_profile(profile, matrix, range, depth),
        start,
        rounded: RoundedTimes::of(stream),
        audio_stream: file.description.audio().map(|(s, _)| s.index),
        pixel_aspect: video.sample_aspect_ratio.unwrap_or((1, 1)),
        is_proxy,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        SampleClip, TempDir, footage, importer, profiles, write_clip, write_music,
    };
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

    /// A catalog of made clips, with their proxies verified.
    fn catalog_of_files(files: &[(&std::path::Path, Option<&std::path::Path>)]) -> Catalog {
        let importer = importer();
        let power = decide(
            &PowerObservation::DESKTOP,
            UserOverride::Automatic,
            MachineInfo::detect(),
        );
        let mut catalog = Catalog::new();
        let mut ids = IdAllocator::new();
        for (original, proxy) in files {
            let mut clip = importer
                .import_clip(original, *proxy)
                .expect("import a clip");
            if let Some(p) = &clip.proxy {
                let (o, p) =
                    importer.verify_pairing(&clip.original, p, &verification_preferences(&power));
                clip.original = o;
                clip.proxy = Some(p);
            }
            catalog.add(clip, &mut ids);
        }
        catalog
    }

    #[test]
    fn music_has_sound_and_no_picture() {
        let dir = TempDir::new("resolver-music");
        let music = dir.path().join("theme.wav");
        write_music(&music, 1);
        let catalog = catalog_of_files(&[(&music, None)]);
        let r = CatalogResolver::build(&catalog, &profiles(), false);
        let id = catalog.entries().next().unwrap().id;
        assert!(r.preview(id, PreviewCeiling::ProxyAtViewerSize).is_none());
        assert_eq!(r.shown_from(id, PreviewCeiling::ProxyAtViewerSize), None);
        assert!(r.original(id).is_none());
        for original in [false, true] {
            let sound = r.audio(id, original).expect("its sound");
            assert_eq!(sound.path, catalog.get(id).unwrap().path());
            assert_eq!(sound.start, Time::ZERO);
            let format = sound.format.expect("its own format");
            assert_eq!((format.sample_rate, format.channels), (48_000, 2));
        }
        assert!(r.audio(MediaId(9999), false).is_none());
    }

    #[test]
    fn a_proxy_made_without_sound_plays_the_originals() {
        let dir = TempDir::new("resolver-silent-proxy");
        let (original, proxy) = (dir.path().join("a.mov"), dir.path().join("p.mov"));
        write_clip(&original, &SampleClip::default());
        let silent = SampleClip {
            width: 160,
            height: 90,
            sound: false,
            ..SampleClip::default()
        };
        write_clip(&proxy, &silent);
        let catalog = catalog_of_files(&[(&original, Some(&proxy))]);
        let entry = catalog.entries().next().unwrap();
        assert!(entry.usable_proxy().is_some(), "{:?}", entry.proxy);
        let full = PreviewCeiling::OriginalsAtViewerSize;
        for (originals, label) in [(false, "Camera proxy"), (true, "Original media")] {
            let r = CatalogResolver::build(&catalog, &profiles(), originals);
            assert_eq!(r.shown_from(entry.id, full), Some(label));
        }
        let r = CatalogResolver::build(&catalog, &profiles(), false);
        let shown = r
            .preview(entry.id, PreviewCeiling::ProxyAtViewerSize)
            .unwrap();
        assert!(shown.is_proxy);
        assert_eq!(shown.audio_stream, None);
        let sound = r.audio(entry.id, false).expect("the original's sound");
        assert_eq!(sound.path, entry.path());
        // Each says which version of its file it means.
        assert!(shown.version.is_some() && shown.version != sound.version);
        assert_eq!(shown.version, FileVersion::read(&shown.path));
        assert_eq!(sound.version, FileVersion::read(&sound.path));
    }
}
