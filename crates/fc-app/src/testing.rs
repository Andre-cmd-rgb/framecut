//! Helpers for the app's unit tests: the real FFmpeg provider, small clips made with its
//! writer, and the iPhone test footage. Tests that need footage skip quietly when `media/` is
//! missing (see testdata/README.md).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fc_catalog::{Importer, ProbeCache};
use fc_color::ProfileRegistry;
use fc_core::{FrameRate, Rounding, Time, TimeBase};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, ChromaSubsampling, ColorPrimaries, ColorRange,
    ColorTags, Container, EncodePreferences, MatrixCoefficients, ProResProfile, ProviderRegistry,
    RateControl, Rgba16Picture, TransferCharacteristic, VideoCodec, VideoEncoding, WriterSpec,
};
use fc_timeline::{Edit, NewClip, Project, TrackKind};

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

/// Checks that `work`, which says how long it took for a number of items, grows in proportion
/// to them: for four times as many it takes about four times as long, not sixteen. A busy
/// machine gets more tries, most of them with fewer items: there, work of more than a millisecond
/// or two is interrupted every time and never shows how long it takes by itself.
pub fn assert_linear(items: usize, work: impl Fn(usize) -> Duration) {
    let mut seen = Vec::new();
    for (items, tries) in [(items, 3), (items / 4, 20)] {
        let (mut few, mut many) = (Duration::MAX, Duration::MAX);
        for _ in 0..tries {
            few = few.min(work(items));
            many = many.min(work(4 * items));
            if many < few * 7 {
                return;
            }
        }
        seen.push(format!(
            "{items} take {few:?} but {} take {many:?}",
            4 * items
        ));
    }
    panic!("{}", seen.join(", "));
}

/// A film of `shots` shots, each a picture and its sound, one after the other.
pub fn long_film(shots: usize) -> Project {
    let mut p = Project::new();
    let media = p.add_media("a001.mov");
    p.add_sequence("Film", FrameRate::FPS_24);
    let mut track = |kind| {
        let add = Edit::AddTrack { kind, index: None };
        p.apply(0, add).unwrap().track.unwrap()
    };
    let tracks = vec![track(TrackKind::Video), track(TrackKind::Audio)];
    let second = Time::from_secs_int(1);
    let edits = (0..shots).map(|_| Edit::Append {
        tracks: tracks.clone(),
        clip: NewClip::new(media, second, second),
    });
    let edits = edits.collect();
    p.apply(0, Edit::Batch { edits }).unwrap();
    p
}

/// Repeatable numbers from 0, below the one asked for.
pub struct Dice(pub u64);

impl Dice {
    pub fn roll(&mut self, n: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.0 >> 33) as i64) % n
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

/// A clip to make for a test: a gradient in one color with a bar that moves with time.
#[derive(Debug, Clone, Copy)]
pub struct SampleClip {
    pub width: u32,
    pub height: u32,
    pub rate: FrameRate,
    pub frames: i64,
    pub rgb: [f32; 3],
    pub sound: bool,
    /// Tagged HLG (HDR) instead of Rec.709.
    pub hlg: bool,
}

impl Default for SampleClip {
    fn default() -> Self {
        SampleClip {
            width: 320,
            height: 180,
            rate: FrameRate::FPS_24,
            frames: 24,
            rgb: [0.2, 0.5, 0.7],
            sound: true,
            hlg: false,
        }
    }
}

/// Writes `clip` to `path` as ProRes in a MOV, with Framecut's own writer.
pub fn write_clip(path: &Path, clip: &SampleClip) {
    let spec = WriterSpec {
        container: Container::Mov,
        video: VideoEncoding {
            codec: VideoCodec::ProRes(ProResProfile::Standard),
            width: clip.width,
            height: clip.height,
            frame_rate: clip.rate,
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
        audio: clip.sound.then_some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: AudioFormat::STEREO_48K,
            bitrate: 128_000,
        }),
        fast_start: true,
    };
    let mut writer = registry()
        .create_writer(path, &spec, &EncodePreferences::default())
        .expect("a writer for test clips");
    let (w, h) = (clip.width, clip.height);
    let mut sounded = 0;
    for i in 0..clip.frames {
        let bar = (i * i64::from(w) / clip.frames.max(1)) as u32;
        let pixels: Vec<u16> = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let light = 0.35 + 0.65 * (1.0 - y as f32 / h as f32);
                let lit = x.abs_diff(bar) < w / 40 + 1;
                let v = |c: f32| {
                    let c = if lit { 0.95 } else { c * light };
                    (c.clamp(0.0, 1.0) * 65535.0) as u16
                };
                [v(clip.rgb[0]), v(clip.rgb[1]), v(clip.rgb[2]), u16::MAX]
            })
            .collect();
        writer
            .write_video(
                clip.rate.time_of_frame(i),
                Rgba16Picture {
                    width: w,
                    height: h,
                    pixels: &pixels,
                },
            )
            .expect("write a test picture");
        if clip.sound {
            let end = clip
                .rate
                .time_of_frame(i + 1)
                .to_ticks(TimeBase::new(1, 48_000), Rounding::Down);
            let tone: Vec<f32> = (sounded..end)
                .flat_map(|n| {
                    let s = (n as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin() * 0.2;
                    [s, s]
                })
                .collect();
            sounded = end;
            writer.write_audio(&tone).expect("write a test tone");
        }
    }
    writer.finish().expect("finish a test clip");
    if clip.hlg {
        retag_hlg(path);
    }
}

/// Rewrites the color tags of a MOV (its `colr` atom: primaries, transfer, matrix) to BT.2020
/// HLG. The pictures stay what they were; only what the file says about them changes.
fn retag_hlg(path: &Path) {
    let mut bytes = std::fs::read(path).expect("read a test clip");
    let at = bytes
        .windows(8)
        .position(|w| w == b"colrnclc")
        .expect("a colr atom");
    bytes[at + 8..at + 14].copy_from_slice(&[0, 9, 0, 18, 0, 9]);
    std::fs::write(path, bytes).expect("write a test clip");
}

/// Writes a 48 kHz stereo WAV: music without a picture.
pub fn write_music(path: &Path, seconds: u32) {
    let frames = 48_000 * seconds;
    let data = frames * 4;
    let mut wav = Vec::with_capacity(44 + data as usize);
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(48_000u32.to_le_bytes());
    wav.extend((48_000u32 * 4).to_le_bytes());
    wav.extend(4u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    for n in 0..frames {
        let s = (n as f32 / 48_000.0 * 220.0 * std::f32::consts::TAU).sin() * 8_000.0;
        wav.extend((s as i16).to_le_bytes());
        wav.extend((s as i16).to_le_bytes());
    }
    std::fs::write(path, wav).expect("write test music");
}

/// Writes a two-second stem of a mix: silence, then sound of its own (`voice`), then silence.
pub fn write_stem(path: &Path, voice: u8) {
    write_music(path, 2);
    let mut wav = std::fs::read(path).expect("read a test stem");
    let ends = 80 * 1024;
    let len = wav.len();
    wav[44..ends].fill(0);
    wav[len - ends..].fill(0);
    for b in wav[ends..len - ends].iter_mut().step_by(2) {
        *b = b.wrapping_mul(voice);
    }
    std::fs::write(path, wav).expect("write a test stem");
}

/// Writes a small shoot into `FRAMECUT_SAMPLES`, to look at the app with real files:
/// `FRAMECUT_SAMPLES=<folder> cargo nextest run -p fc-app --run-ignored only write_samples`.
#[test]
#[ignore = "writes sample media to the folder in FRAMECUT_SAMPLES"]
fn write_samples() {
    let Some(dir) = std::env::var_os("FRAMECUT_SAMPLES").map(PathBuf::from) else {
        eprintln!("skipping: FRAMECUT_SAMPLES names no folder");
        return;
    };
    std::fs::create_dir_all(&dir).expect("create the sample folder");
    let base = SampleClip {
        width: 640,
        height: 360,
        frames: 72,
        ..SampleClip::default()
    };
    let clips = [
        ("Harbor morning.mov", base),
        (
            "Market walk.mov",
            SampleClip {
                rgb: [0.8, 0.45, 0.2],
                ..base
            },
        ),
        (
            "Drone pass 60fps.mov",
            SampleClip {
                rgb: [0.25, 0.65, 0.35],
                rate: FrameRate::new(60_000, 1_001),
                frames: 180,
                sound: false,
                ..base
            },
        ),
        (
            "Phone sunset HLG.mov",
            SampleClip {
                rgb: [0.85, 0.35, 0.4],
                hlg: true,
                ..base
            },
        ),
    ];
    for (name, clip) in clips {
        write_clip(&dir.join(name), &clip);
    }
    write_music(&dir.join("Theme music.wav"), 20);
    write_project(&dir, &clips.map(|(name, _)| name));
    std::fs::write(dir.join("Broken card.mov"), b"not a movie").expect("write a broken file");
    std::fs::write(dir.join("Notes.txt"), b"call sheet").expect("write a note");
}

/// Saves a project beside `dir` with its clips `names` one after another and the music, as the
/// app would, to try missing and replaced files with. The first clip's LUT is missing.
fn write_project(dir: &Path, names: &[&str]) {
    use crate::append::{Place, Streams, placed_part, placement};
    use crate::library::{media_item, sync_media_ref};
    use fc_catalog::Catalog;
    let mut project = crate::demo::empty();
    let mut catalog = Catalog::new();
    let rate = project.sequence(0).expect("a sequence").frame_rate();
    for name in names.iter().chain(&["Theme music.wav"]) {
        let path = dir.join(name);
        let id = project.add_media(&path);
        let clip = importer().relink_clip(&path).expect("read a sample");
        catalog.insert(id, clip).expect("a new entry");
        let entry = catalog.get(id).expect("the entry");
        sync_media_ref(&mut project, entry);
        let item = media_item(entry, &profiles());
        let part = placed_part(&item, Default::default(), rate).expect("a usable clip");
        let streams = Streams {
            video: item.has_video,
            audio: item.has_audio,
        };
        let seq = project.sequence(0).expect("a sequence");
        let edits = placement(seq, &[(streams, part)], None, Place::Append).expect("open tracks");
        for edit in edits {
            project.apply(0, edit).expect("place a sample");
        }
    }
    // A LUT that isn't there, on the first clip.
    let seq = project.sequence(0).expect("a sequence");
    let first = seq.tracks().find_map(|t| t.clips().first());
    let first = first.expect("a clip on the timeline");
    let mut grade = crate::grade::clip_grade(first);
    grade.lut = Some(dir.join("Film look.cube"));
    let edit = crate::grade::grade_edit(first, &grade).expect("a new LUT");
    project.apply(0, edit).expect("grade a sample");
    project
        .save(dir.with_extension("framecut"))
        .expect("save the sample project");
}

/// The samples probe as what they claim to be, so tests built on them test what they say.
#[test]
fn samples_are_what_they_claim() {
    let dir = TempDir::new("samples");
    let clip = dir.path().join("clip.mov");
    write_clip(&clip, &SampleClip::default());
    let entry = importer().import_clip(&clip, None).expect("import");
    let (_, video) = entry.original.video().expect("a picture");
    assert_eq!((video.width, video.height), (320, 180));
    assert_eq!(entry.original.duration(), Some(Time::from_secs_int(1)));
    assert!(entry.original.description.audio().is_some());

    let hlg = dir.path().join("hlg.mov");
    let tagged = SampleClip {
        sound: false,
        hlg: true,
        ..SampleClip::default()
    };
    write_clip(&hlg, &tagged);
    let entry = importer().import_clip(&hlg, None).expect("import");
    let (_, video) = entry.original.video().expect("a picture");
    assert_eq!(video.color.transfer, TransferCharacteristic::Hlg);
    assert!(entry.original.description.audio().is_none());

    let music = dir.path().join("music.wav");
    write_music(&music, 2);
    let entry = importer().import_clip(&music, None).expect("import");
    assert!(entry.original.video().is_none());
    assert_eq!(entry.original.duration(), Some(Time::from_secs_int(2)));
}
