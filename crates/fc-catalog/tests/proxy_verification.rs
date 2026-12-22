//! Proxy verification against generated files: only a proxy whose pictures sit at exactly the
//! original's times may be verified, whether its span comes from packet timestamps (every
//! power profile) or from decoding (providers without packet times). Needs no footage: the
//! files are small ProRes clips written by the FFmpeg provider.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{TempDir, on_battery, plugged_in};
use fc_catalog::import::verification_preferences;
use fc_catalog::pairing::{decode_frame_span, packet_frame_span};
use fc_catalog::{
    Catalog, ImportEvent, ImportOptions, ImportSummary, Importer, PairingIssue, PairingStatus,
    ProbeCache,
};
use fc_color::ProfileRegistry;
use fc_core::{FrameRate, IdAllocator, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioFormat, AudioSession, ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, Container,
    DecodePreferences, EncodePreferences, MatrixCoefficients, MediaError, MediaProvider,
    ProResProfile, ProviderRegistry, RateControl, Rgba16Picture, SourceDescription,
    TransferCharacteristic, VideoCodec, VideoEncoding, VideoSession, WriterSpec,
};
use fc_power::PowerProfile;

const FRAMES: i64 = 24;

fn ffmpeg() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(FfmpegProvider::new()));
    r
}

/// FFmpeg without packet times, so every span is decoded.
#[derive(Debug)]
struct DecodeOnly(FfmpegProvider);

impl MediaProvider for DecodeOnly {
    fn name(&self) -> &'static str {
        "ffmpeg-decode-only"
    }
    fn version(&self) -> String {
        self.0.version()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        self.0.probe(path)
    }
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.0.open_video(path, stream, prefs)
    }
    fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.0.open_audio(path, stream, format)
    }
}

fn decode_only() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(DecodeOnly(FfmpegProvider::new())));
    r
}

/// Writes a ProRes clip with one picture at each of `times`, declared at `rate`. Returns
/// false when this machine cannot encode ProRes.
fn write(path: &Path, (w, h): (u32, u32), rate: FrameRate, times: &[Time]) -> bool {
    let spec = WriterSpec {
        container: Container::Mov,
        video: VideoEncoding {
            codec: VideoCodec::ProRes(ProResProfile::Proxy),
            width: w,
            height: h,
            frame_rate: rate,
            bit_depth: 10,
            chroma: ChromaSubsampling::Cs422,
            color: ColorTags {
                matrix: MatrixCoefficients::Bt709,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferCharacteristic::Bt709,
                range: ColorRange::Limited,
            },
            rate: RateControl::CodecDefined,
            keyframe_interval: 1,
        },
        audio: None,
        fast_start: false,
    };
    let prefs = EncodePreferences {
        max_threads: 1,
        ..Default::default()
    };
    let mut writer = match ffmpeg().create_writer(path, &spec, &prefs) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("skipping: no ProRes encoder ({e})");
            return false;
        }
    };
    let grey: Vec<u16> = (0..w * h)
        .flat_map(|_| [30000, 30000, 30000, 65535])
        .collect();
    for &t in times {
        writer
            .write_video(
                t,
                Rgba16Picture {
                    width: w,
                    height: h,
                    pixels: &grey,
                },
            )
            .unwrap();
    }
    writer.finish().unwrap();
    true
}

fn frames(rate: FrameRate, range: std::ops::Range<i64>) -> Vec<Time> {
    range.map(|i| rate.time_of_frame(i)).collect()
}

/// Every case: a proxy name, its frame rate and picture times, and whether it may verify.
/// The writer times pictures in whole frames, so every shift is at least one frame.
fn cases() -> Vec<(&'static str, FrameRate, Vec<Time>, bool)> {
    let r24 = FrameRate::FPS_24;
    // Same count, rate and start, duration within one frame: only the last picture moved,
    // so the metadata cannot tell and the timestamp check must.
    let mut last_moved = frames(r24, 0..FRAMES - 1);
    last_moved.push(r24.time_of_frame(FRAMES));
    vec![
        ("same", r24, frames(r24, 0..FRAMES), true),
        ("trimmed-end", r24, frames(r24, 0..FRAMES - 1), false),
        ("trimmed-start", r24, frames(r24, 1..FRAMES), false),
        ("one-frame-late", r24, frames(r24, 1..FRAMES + 1), false),
        ("last-moved", r24, last_moved, false),
        (
            "25fps",
            FrameRate::new(25, 1),
            frames(FrameRate::new(25, 1), 0..FRAMES),
            false,
        ),
    ]
}

/// Originals in `folder`, proxies in `folder/Proxy`, one pair per case. `None` without ProRes.
fn card(folder: &Path) -> Option<Vec<(&'static str, bool)>> {
    let proxies = folder.join("Proxy");
    std::fs::create_dir_all(&proxies).unwrap();
    let mut expected = Vec::new();
    for (name, rate, times, ok) in cases() {
        let file = format!("{name}.mov");
        let r24 = FrameRate::FPS_24;
        if !write(&folder.join(&file), (128, 72), r24, &frames(r24, 0..FRAMES))
            || !write(&proxies.join(&file), (64, 36), rate, &times)
        {
            return None;
        }
        expected.push((name, ok));
    }
    Some(expected)
}

fn importer(registry: ProviderRegistry, cache: &Path) -> Importer {
    Importer::new(
        registry,
        Arc::new(ProfileRegistry::with_builtins()),
        ProbeCache::new(cache),
    )
}

fn import(importer: &Importer, folder: &Path, power: &PowerProfile) -> (Catalog, ImportSummary) {
    let (mut catalog, mut ids) = (Catalog::new(), IdAllocator::new());
    let mut summary = None;
    for event in importer
        .import_folder(folder, power, ImportOptions::default())
        .wait()
    {
        if let ImportEvent::Failed { path, error, .. } = &event {
            panic!("{}: {error}", path.display());
        }
        catalog.apply(&event, &mut ids);
        if let ImportEvent::Finished(s) = event {
            summary = Some(s);
        }
    }
    (catalog, summary.expect("Finished event"))
}

fn status_of(catalog: &Catalog, name: &str) -> (bool, Vec<PairingIssue>) {
    let entry = catalog
        .entries()
        .find(|e| e.file_name() == format!("{name}.mov"))
        .unwrap_or_else(|| panic!("{name} missing"));
    let pairing = entry.proxy.as_ref().expect("a proxy");
    match pairing.status() {
        PairingStatus::Verified => (true, vec![]),
        PairingStatus::NotUsable(issues) => (false, issues.to_vec()),
        PairingStatus::Unverified => panic!("{name}: left unverified"),
    }
}

#[test]
fn only_an_exactly_matching_proxy_verifies() {
    let (folder, cache) = (
        TempDir::new("adversarial"),
        TempDir::new("adversarial-cache"),
    );
    let Some(expected) = card(folder.path()) else {
        return;
    };
    let n = expected.len();
    let runs = [
        ("packet times on battery", ffmpeg(), on_battery()),
        ("packet times plugged in", ffmpeg(), plugged_in()),
        // Decoding is deferred on battery; plugged in it verifies everything during import.
        ("decoded plugged in", decode_only(), plugged_in()),
    ];
    for (i, (label, registry, power)) in runs.into_iter().enumerate() {
        let cache = cache.join(&format!("run-{i}"));
        let (catalog, summary) = import(&importer(registry, &cache), folder.path(), &power);
        assert_eq!(
            (summary.clips, summary.proxies, summary.verified),
            (n, n, 1),
            "{label}: {summary:?}"
        );
        assert_eq!(summary.not_usable, n - 1, "{label}: {summary:?}");
        eprintln!("{label}: {summary:?}");
        for &(name, ok) in &expected {
            let (verified, issues) = status_of(&catalog, name);
            assert_eq!(verified, ok, "{label}: {name}: {issues:?}");
        }
        // The one proxy the metadata cannot tell apart is caught by its last timestamp.
        let (_, issues) = status_of(&catalog, "last-moved");
        assert!(
            matches!(issues[..], [PairingIssue::LastTimestamp { .. }]),
            "{label}: {issues:?}"
        );
    }
}

#[test]
fn packet_spans_equal_decoded_spans() {
    let folder = TempDir::new("adversarial-spans");
    if card(folder.path()).is_none() {
        return;
    }
    let registry = ffmpeg();
    let prefs = verification_preferences(&on_battery());
    let mut checked = 0;
    for dir in [folder.path().to_path_buf(), folder.join("Proxy")] {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "mov") {
                continue;
            }
            let packets = packet_frame_span(&registry, &path, 0).unwrap();
            let decoded = decode_frame_span(&registry, &path, 0, None, &prefs).unwrap();
            assert_eq!(packets, decoded, "{}", path.display());
            checked += 1;
        }
    }
    assert_eq!(checked, 2 * cases().len());
}
