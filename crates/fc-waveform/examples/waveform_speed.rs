//! Measures summary speed and size on real clips, headless:
//!
//! ```text
//! cargo run --release -p fc-waveform --example waveform_speed [folder]
//! ```
//!
//! For each `.mov` in the folder (default `media/iphone`), decodes the first audio stream
//! once without summarizing (the provider's cost alone), then summarizes it, and reports
//! seconds of audio per second of work, the cost per source and the cache size.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use fc_ffmpeg::FfmpegProvider;
use fc_media::{MediaProvider, ProviderRegistry};
use fc_waveform::{FileStamp, WaveformKey, WaveformSpec, cache, providers_key, summarize};

fn main() {
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../media/iphone"));
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mov")))
            .collect(),
        Err(e) => {
            eprintln!("{}: {e}", dir.display());
            return;
        }
    };
    files.sort();
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(FfmpegProvider::new()) as Arc<dyn MediaProvider>);
    let providers = providers_key(&registry);

    println!(
        "{:<28} {:>8} {:>10} {:>10} {:>9} {:>9} {:>9} {:>9}",
        "file", "audio s", "probe ms", "decode ms", "sum ms", "x rt", "bytes", "KiB/min"
    );
    let (mut audio, mut work, mut decode_only, mut bytes_total) =
        (0.0, Duration::ZERO, Duration::ZERO, 0u64);
    for path in &files {
        let clock = Instant::now();
        let desc = match registry.probe(path) {
            Ok(d) => d,
            Err(e) => {
                println!("{}: {e}", path.display());
                continue;
            }
        };
        let probe = clock.elapsed();
        let Some(spec) = WaveformSpec::first_audio(&desc) else {
            continue;
        };
        let format = spec.format.unwrap();

        // The provider alone: decode every block, touch nothing.
        let clock = Instant::now();
        let mut session = registry.open_audio(path, spec.stream, format).unwrap();
        let mut frames = 0usize;
        while let Some(b) = session.next_block().unwrap() {
            frames += b.frames();
        }
        drop(session);
        let decode = clock.elapsed();

        let clock = Instant::now();
        let w = summarize(
            &registry,
            path,
            spec.stream,
            format,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        let took = clock.elapsed();
        assert_eq!(frames as u64, w.frames());

        let key = WaveformKey::new(
            path,
            FileStamp::read(path).unwrap(),
            spec.stream,
            &providers,
            format,
        );
        let bytes = cache::encode(&key, &w).map_or(0, |b| b.len() as u64);
        let secs = w.duration().as_secs_f64();
        println!(
            "{:<28} {:>8.2} {:>10.1} {:>10.1} {:>9.1} {:>9.0} {:>9} {:>9.0}",
            path.file_name().unwrap().to_string_lossy(),
            secs,
            probe.as_secs_f64() * 1000.0,
            decode.as_secs_f64() * 1000.0,
            took.as_secs_f64() * 1000.0,
            secs / took.as_secs_f64(),
            bytes,
            bytes as f64 / (secs / 60.0) / 1024.0
        );
        audio += secs;
        work += took;
        decode_only += decode;
        bytes_total += bytes;
    }
    if audio > 0.0 {
        println!(
            "total: {audio:.1} s of audio summarized in {:.1} ms ({:.0}x real time; decode alone {:.0}x), \
             {bytes_total} bytes ({:.0} KiB per minute)",
            work.as_secs_f64() * 1000.0,
            audio / work.as_secs_f64(),
            audio / decode_only.as_secs_f64(),
            bytes_total as f64 / (audio / 60.0) / 1024.0
        );
    }
}
