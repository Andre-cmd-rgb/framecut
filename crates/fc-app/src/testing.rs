//! Helpers for the app's unit tests: the real FFmpeg provider and the iPhone test footage.
//! Tests that need footage skip quietly when `media/` is missing (see testdata/README.md).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_catalog::{Importer, ProbeCache};
use fc_color::ProfileRegistry;
use fc_ffmpeg::FfmpegProvider;
use fc_media::ProviderRegistry;

/// Clips the app's tests use, each with its camera proxy.
const CLIPS: &[&str] = &[
    "A001_06150832_C075.mov",
    "A001_06150834_C076.mov",
    "A001_07201956_C119.mov",
];

/// `media/iphone`, if the clips the tests use are there.
pub fn footage() -> Option<PathBuf> {
    // The run-time value first: tests run from a prebuilt archive (scripts/run-tests.sh)
    // get this checkout, while env! holds the build machine's path.
    let crate_dir =
        std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    let dir = Path::new(&crate_dir).join("../../media/iphone");
    for name in CLIPS {
        for p in [dir.join(name), dir.join("Proxy").join(name)] {
            if !p.exists() {
                eprintln!("skipping: {} not present", p.display());
                return None;
            }
        }
    }
    Some(dir)
}

pub fn registry() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(FfmpegProvider::new()));
    r
}

pub fn profiles() -> ProfileRegistry {
    ProfileRegistry::with_builtins()
}

/// An importer without an on-disk cache, so tests never write outside their own folders.
pub fn importer() -> Importer {
    Importer::new(registry(), Arc::new(profiles()), ProbeCache::disabled())
}

/// Writes a WAV file with `seconds` of silence (48 kHz stereo).
pub fn write_silence(path: &Path, seconds: u32) {
    let data = 48_000 * 4 * seconds;
    let mut wav = Vec::from(*b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    wav.extend(48_000u32.to_le_bytes());
    wav.extend((48_000u32 * 4).to_le_bytes());
    wav.extend(b"\x04\0\x10\0data");
    wav.extend(data.to_le_bytes());
    wav.resize(wav.len() + data as usize, 0);
    std::fs::write(path, wav).expect("write a WAV file");
}

/// Runs a future on this thread, parking between wakeups (no executor dependency).
pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Arc::new(Unpark(std::thread::current())).into();
    let mut cx = std::task::Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park_timeout(std::time::Duration::from_secs(1));
    }
}

/// A fresh folder under the system temp dir, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "framecut-app-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
