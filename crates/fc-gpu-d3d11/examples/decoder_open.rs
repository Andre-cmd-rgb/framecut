//! Headless: how long a hardware decoder takes to open on the shared device, by surface
//! pool size, and how long a concurrent decode stalls meanwhile.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fc_ffmpeg::FfmpegProvider;
use fc_gpu_d3d11::{AdapterPreference, D3d11Device};
use fc_media::{DecodePreferences, GpuDevice, MediaProvider};

fn main() {
    let dev = D3d11Device::new(AdapterPreference::MinimumPower).unwrap();
    let provider = FfmpegProvider::new();
    let media = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../media/iphone/Proxy");
    let a = media.join("A001_06150834_C076.mov");
    let b = media.join("A001_06150832_C075.mov");
    for held in [2u16, 8, 22] {
        let prefs = DecodePreferences {
            device: Some(dev.clone() as Arc<dyn GpuDevice>),
            frames_held: held,
            ..Default::default()
        };
        // A background decode loop on clip A, timing each frame.
        let stop = Arc::new(AtomicBool::new(false));
        let worst = {
            let (stop, prefs, a, provider) = (stop.clone(), prefs.clone(), a.clone(), provider);
            std::thread::spawn(move || {
                let mut s = provider.open_video(&a, 0, &prefs).unwrap();
                let mut worst = Duration::ZERO;
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    if s.next_frame().unwrap().is_none() {
                        break;
                    }
                    worst = worst.max(t.elapsed());
                    std::thread::sleep(Duration::from_millis(8));
                }
                worst
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        let mut s = provider.open_video(&b, 0, &prefs).unwrap();
        let open = t.elapsed();
        let t = Instant::now();
        let _ = s.next_frame().unwrap();
        let first = t.elapsed();
        std::thread::sleep(Duration::from_millis(200));
        stop.store(true, Ordering::Relaxed);
        let worst = worst.join().unwrap();
        println!(
            "frames_held {held:2}: open {:6.1} ms, first frame {:6.1} ms, worst concurrent frame {:6.1} ms",
            open.as_secs_f64() * 1e3,
            first.as_secs_f64() * 1e3,
            worst.as_secs_f64() * 1e3
        );
    }
}
