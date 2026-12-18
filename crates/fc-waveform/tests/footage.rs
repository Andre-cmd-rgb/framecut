//! Real clips from `media/iphone`, through the FFmpeg provider. Skips quietly when the
//! footage is missing.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use common::{TempDir, plugged_in, ready};
use fc_core::{Rational, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{AudioFormat, MediaProvider, ProviderRegistry};
use fc_waveform::summary::{peak_value, quantize_peak};
use fc_waveform::{
    Channels, WAVEFORM_DIR, WaveformPriority, WaveformService, WaveformSpec, summarize,
};

fn originals() -> Vec<PathBuf> {
    // The run-time value first: tests run from a prebuilt archive (scripts/run-tests.sh)
    // get this checkout, while env! holds the build machine's path.
    let dir = Path::new(
        &std::env::var_os("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into()),
    )
    .join("../../media/iphone");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("skipping: {} not present", dir.display());
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mov")))
        .collect();
    files.sort();
    files
}

fn registry() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(FfmpegProvider::new()) as Arc<dyn MediaProvider>);
    r
}

/// Min, max, sum of squares and count of the samples in one window, all channels.
#[derive(Debug, Clone, Copy)]
struct Window {
    min: f32,
    max: f32,
    sum_sq: f64,
    n: u64,
}

impl Window {
    fn rms(&self) -> f64 {
        (self.sum_sq / self.n as f64).sqrt()
    }
}

/// Decodes the stream directly and measures every `len`-sample window from the first sample.
fn reference(
    registry: &ProviderRegistry,
    path: &Path,
    stream: u32,
    len: u64,
) -> (Time, u64, Vec<Window>) {
    let mut session = registry
        .open_audio(path, stream, AudioFormat::STEREO_48K)
        .unwrap();
    let mut windows: Vec<Window> = Vec::new();
    let mut start = None;
    let mut n = 0u64;
    while let Some(block) = session.next_block().unwrap() {
        let first = *start.get_or_insert(block.start);
        // The reference assumes contiguous blocks; check that it holds.
        assert_eq!(
            block.start,
            first + Time::from_seconds(Rational::new(n as i64, 48_000)),
            "{}: block at sample {n}",
            path.display()
        );
        for frame in block.samples.as_chunks::<2>().0 {
            let k = (n / len) as usize;
            if k == windows.len() {
                windows.push(Window {
                    min: f32::INFINITY,
                    max: f32::NEG_INFINITY,
                    sum_sq: 0.0,
                    n: 0,
                });
            }
            let w = &mut windows[k];
            for &s in frame {
                w.min = w.min.min(s);
                w.max = w.max.max(s);
                w.sum_sq += f64::from(s) * f64::from(s);
            }
            w.n += 2;
            n += 1;
        }
    }
    (start.unwrap(), n, windows)
}

/// Each clip's summary starts at the audio stream's first timestamp, lasts as long as the
/// probe says, and agrees exactly with a direct decode on every half-second window: the
/// same peaks, the same loudness, so loud parts are louder.
#[test]
fn real_clips_match_a_direct_decode() {
    let registry = registry();
    for path in originals() {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let desc = registry.probe(&path).unwrap();
        let spec = WaveformSpec::first_audio(&desc).expect("audio");
        let (stream, _) = desc.audio().unwrap();
        assert_eq!(spec.format, Some(AudioFormat::STEREO_48K), "{name}");
        let clock = Instant::now();
        let w = summarize(
            &registry,
            &path,
            spec.stream,
            AudioFormat::STEREO_48K,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        let took = clock.elapsed();

        // The summary starts at the stream's first timestamp, which differs per clip:
        // 800/48000 s in C075, 7/1200 s in C053, 0 in C076.
        assert_eq!(Some(w.start()), stream.start, "{name}");
        if name.contains("C075") {
            assert_eq!(
                w.start(),
                Time::from_seconds(Rational::new(800, 48_000)),
                "{name}"
            );
        }
        let probed = stream.duration.expect("stream duration");
        let off = (w.duration() - probed).as_secs_f64().abs();
        assert!(
            off <= 1024.0 / 48_000.0,
            "{name}: {} vs {}",
            w.duration(),
            probed
        );

        // 96 buckets (0.512 s) per window, so windows are whole buckets.
        let len = 96 * 256;
        let (start, frames, windows) = reference(&registry, &path, spec.stream, len);
        assert_eq!((start, frames), (w.start(), w.frames()), "{name}");
        let mut summary_rms = Vec::new();
        for (k, win) in windows.iter().enumerate() {
            let k = k as i64;
            let at = |i: i64| w.start() + Time::from_seconds(Rational::new(i * len as i64, 48_000));
            let p = w.peak(at(k)..at(k + 1), Channels::All).unwrap();
            assert_eq!(
                (p.min, p.max),
                (
                    peak_value(quantize_peak(win.min)),
                    peak_value(quantize_peak(win.max))
                ),
                "{name} window {k}"
            );
            assert!(
                (f64::from(p.rms) - win.rms()).abs() < 2e-4 + win.rms() * 1e-3,
                "{name} window {k}: {} vs {}",
                p.rms,
                win.rms()
            );
            summary_rms.push(f64::from(p.rms));
        }
        // Loud parts are louder: whenever one window is clearly louder in the samples, it
        // is louder in the summary too.
        let loudest = windows.iter().map(Window::rms).fold(0.0, f64::max);
        assert!(loudest > 0.001, "{name} is silent");
        for (i, a) in windows.iter().enumerate() {
            for (j, b) in windows.iter().enumerate() {
                if a.rms() > 1.5 * b.rms() + 1e-3 {
                    assert!(
                        summary_rms[i] > summary_rms[j],
                        "{name}: windows {i} and {j}"
                    );
                }
            }
        }
        let quietest = windows.iter().map(Window::rms).fold(f64::MAX, f64::min);
        eprintln!(
            "{name}: starts {:?}, {:.2} s of audio (probe {:.2} s) in {:.1} ms, loudest window rms {loudest:.4}, quietest {quietest:.4}",
            w.start().seconds(),
            w.duration().as_secs_f64(),
            probed.as_secs_f64(),
            took.as_secs_f64() * 1000.0
        );
    }
}

/// The 25-second clip through the service: decoded once, then read from the disk cache.
#[test]
fn real_clip_round_trips_through_the_cache() {
    let Some(path) = originals()
        .into_iter()
        .find(|p| p.to_string_lossy().contains("C076"))
    else {
        return;
    };
    let cache = TempDir::new("footage-cache");
    let registry = registry();
    let desc = registry.probe(&path).unwrap();
    let spec = WaveformSpec::first_audio(&desc).unwrap();

    let (service, rx) = WaveformService::new(registry.clone(), Some(cache.path()), &plugged_in());
    let clock = Instant::now();
    let ticket = service.request(spec.clone(), WaveformPriority::Visible);
    let (first, cached) = ready(&rx, ticket.id());
    let decoded_in = clock.elapsed();
    assert!(!cached);
    drop(service);

    let (service, rx) = WaveformService::new(registry, Some(cache.path()), &plugged_in());
    let clock = Instant::now();
    let ticket = service.request(spec, WaveformPriority::Visible);
    let (second, cached) = ready(&rx, ticket.id());
    let loaded_in = clock.elapsed();
    assert!(cached);
    assert_eq!(*first, *second);

    let file = std::fs::read_dir(cache.join(WAVEFORM_DIR))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let bytes = file.metadata().unwrap().len();
    let minutes = first.duration().as_secs_f64() / 60.0;
    eprintln!(
        "C076: {:.2} s decoded in {:.1} ms, loaded in {:.1} ms; {bytes} bytes on disk \
         ({:.0} KiB per minute), {} bytes in memory, {} levels",
        first.duration().as_secs_f64(),
        decoded_in.as_secs_f64() * 1000.0,
        loaded_in.as_secs_f64() * 1000.0,
        bytes as f64 / minutes / 1024.0,
        first.memory_bytes(),
        first.level_count()
    );
    // Stereo at six bytes per 256 samples per channel, plus a header.
    let payload = first.frames().div_ceil(256) * 2 * 6;
    assert!(bytes > payload && bytes < payload + 1024, "{bytes}");
}
