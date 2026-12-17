//! Measures how long opening a session and decoding its first frame takes per file.
use std::time::Instant;

use fc_ffmpeg::FfmpegProvider;
use fc_media::{DecodePreferences, MediaProvider};

fn main() {
    let provider = FfmpegProvider::new();
    for path in std::env::args().skip(1) {
        let p = std::path::Path::new(&path);
        let t = Instant::now();
        let probe = provider.probe(p).map(|_| ());
        let probe_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let mut s = provider
            .open_video(
                p,
                0,
                &DecodePreferences {
                    max_threads: 8,
                    ..Default::default()
                },
            )
            .unwrap();
        let open_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let _ = s.next_frame().unwrap();
        let first_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        s.seek(fc_core::Time::from_secs_int(1)).unwrap();
        let _ = s.next_frame().unwrap();
        let seek_ms = t.elapsed().as_secs_f64() * 1000.0;
        println!(
            "{:>40} probe {probe_ms:6.1} ms  open {open_ms:6.1} ms  first frame {first_ms:6.1} ms  seek 1s {seek_ms:6.1} ms  {:?} {:?}",
            p.file_name().unwrap().to_string_lossy(),
            s.info().path,
            probe.err()
        );
    }
}
