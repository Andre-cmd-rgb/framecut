//! Timeline sound through the public mixer (`fc_playback::TimelineAudio`): real files decoded
//! by FFmpeg land at their exact place, rate and speed, and mixing a prepared block allocates
//! nothing (counted by a global allocator).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_color::ProfileRegistry;
use fc_core::{FrameRate, MediaId, Rational, Time, TimeBase};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, ChromaSubsampling, ColorPrimaries, ColorRange,
    ColorTags, Container, EncodePreferences, MatrixCoefficients, ProResProfile, ProviderRegistry,
    RateControl, Rgba16Picture, TransferCharacteristic, VideoCodec, VideoEncoding, WriterSpec,
};
use fc_playback::{ProbeResolver, SourceResolver, TimelineAudio};
use fc_timeline::{
    Edit, Gain, NewClip, Project, Sequence, TrackKind, TransitionKind, TransitionSpec,
};

/// Counts allocations and frees per thread, so tests running side by side don't see each
/// other's.
struct Counting;

thread_local! {
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

fn bump() {
    let _ = CALLS.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: forwards every call to the system allocator unchanged; counting touches only a
// const-initialized thread local without a destructor, which never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        bump();
        // SAFETY: the caller's contract is passed on.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations and frees `f` made on this thread.
fn counted(f: impl FnOnce()) -> u64 {
    let before = CALLS.with(Cell::get);
    f();
    CALLS.with(Cell::get) - before
}

const STEREO: AudioFormat = AudioFormat::STEREO_48K;

/// A folder for one test's files, removed with them.
struct Folder(PathBuf);

impl Folder {
    fn new(test: &str) -> Folder {
        let dir =
            std::env::temp_dir().join(format!("framecut-audio-mix-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn providers() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(FfmpegProvider::new()));
    r
}

fn secs(num: i64, den: i64) -> Time {
    Time::from_seconds(Rational::new(num, den))
}

fn samples(n: i64) -> Time {
    Time::from_ticks(n, TimeBase::new(1, 48_000))
}

/// `hz` at `t` seconds, at half of full scale.
fn tone(hz: f64, t: f64) -> f64 {
    (2.0 * PI * hz * t).sin() * 0.5
}

/// Writes a 16-bit PCM WAV file: `seconds` of `hz`, the second channel (if any) silent.
fn write_wav(path: &Path, rate: u32, channels: u16, hz: f64, seconds: u32) {
    let frames = rate * seconds;
    let block = u32::from(channels) * 2;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + frames * block).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * block).to_le_bytes());
    out.extend_from_slice(&(block as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(frames * block).to_le_bytes());
    for n in 0..frames {
        let s = (tone(hz, f64::from(n) / f64::from(rate)) * 32767.0).round() as i16;
        out.extend_from_slice(&s.to_le_bytes());
        for _ in 1..channels {
            out.extend_from_slice(&0i16.to_le_bytes());
        }
    }
    std::fs::write(path, out).unwrap();
}

/// One audio track of clips: (file, source in, length, speed).
fn timeline(clips: &[(&Path, Time, Time, Rational)]) -> (Project, ProbeResolver) {
    let mut project = Project::new();
    let seq = project.add_sequence("t", FrameRate::FPS_24);
    let track = project
        .apply(
            seq,
            Edit::AddTrack {
                kind: TrackKind::Audio,
                index: None,
            },
        )
        .unwrap()
        .track
        .unwrap();
    let mut resolver = ProbeResolver::new(providers(), ProfileRegistry::with_builtins());
    let mut known: Vec<(&Path, MediaId)> = Vec::new();
    for &(path, source_in, len, speed) in clips {
        let media = known
            .iter()
            .find_map(|(p, m)| (*p == path).then_some(*m))
            .unwrap_or_else(|| {
                let media = project.add_media(path);
                known.push((path, media));
                resolver.insert(media, path);
                media
            });
        project
            .apply(
                seq,
                Edit::Append {
                    tracks: vec![track],
                    clip: NewClip::new(media, source_in, len).with_speed(speed),
                },
            )
            .unwrap();
    }
    (project, resolver)
}

fn sequence(project: &Project) -> Sequence {
    project.sequence(0).unwrap().clone()
}

/// Mixes `[0, total)` samples in blocks of `block`.
fn render(seq: &Sequence, resolver: &dyn SourceResolver, total: i64, block: i64) -> Vec<f32> {
    let mut mixer = TimelineAudio::new(providers(), true);
    let (mut all, mut out) = (Vec::new(), Vec::new());
    let mut at = 0;
    while at < total {
        let n = block.min(total - at);
        mixer.render(seq, resolver, STEREO, samples(at), samples(n), &mut out);
        all.extend_from_slice(&out);
        at += n;
    }
    assert_eq!(mixer.decode_errors, 0, "{:?}", mixer.failure());
    all
}

/// The largest difference between `out`'s left channel in `range` (in samples) and `ideal`
/// (given seconds since the range's start).
fn worst(out: &[f32], range: std::ops::Range<usize>, ideal: impl Fn(f64) -> f64) -> f64 {
    range
        .clone()
        .map(|n| {
            let t = (n - range.start) as f64 / 48_000.0;
            (f64::from(out[n * 2]) - ideal(t)).abs()
        })
        .fold(0.0, f64::max)
}

#[test]
fn files_without_a_picture_play_at_their_own_level_rate_and_speed() {
    let folder = Folder::new("wav");
    let (mono, stereo) = (folder.file("mono.wav"), folder.file("stereo.wav"));
    write_wav(&mono, 44_100, 1, 997.0, 10);
    write_wav(&stereo, 48_000, 2, 440.0, 4);
    let one = Rational::ONE;
    let (project, resolver) = timeline(&[
        (&mono, secs(5, 7), secs(1, 1), one),
        (&stereo, secs(1, 3), secs(1, 1), one),
        (&mono, secs(5, 7), secs(1, 1), Rational::new(2, 5)),
        (&mono, secs(5, 7), secs(1, 1), Rational::new(2, 1)),
        // Longer than what is left of the file.
        (&stereo, secs(7, 2), secs(1, 1), one),
    ]);
    let seq = sequence(&project);
    let out = render(&seq, &resolver, 48_000 * 5, 2000);
    let second = |i: usize| i * 48_000..(i + 1) * 48_000;
    // 16 bits hold a level to about 3e-5; the filter adds less than 1e-4.
    let mono_at = |speed: f64| move |t: f64| tone(997.0, 5.0 / 7.0 + t * speed);
    assert!(worst(&out, second(0), mono_at(1.0)) < 1.3e-4);
    assert!(worst(&out, second(1), |t| tone(440.0, 1.0 / 3.0 + t)) < 4e-5);
    assert!(worst(&out, second(2), mono_at(0.4)) < 1.3e-4);
    assert!(worst(&out, second(3), mono_at(2.0)) < 1.3e-4);
    // A mono file is on both sides, a stereo one keeps its sides.
    assert!(out[..96_000].chunks(2).all(|f| f[0] == f[1]));
    assert!(out[96_000..192_000].chunks(2).all(|f| f[1] == 0.0));
    let tail = &out[48_000 * 4 * 2..];
    assert!(
        worst(&out, 48_000 * 4..48_000 * 4 + 24_000, |t| tone(
            440.0,
            3.5 + t
        )) < 4e-5
    );
    assert!(tail[48_000..].iter().all(|&s| s == 0.0));
    // The same samples whatever the blocks.
    let other = render(&seq, &resolver, 48_000 * 5, 961);
    assert!(out == other);
}

#[test]
fn a_camera_files_sound_stays_with_its_picture() {
    // One second of pictures with AAC sound from our own writer.
    let folder = Folder::new("mov");
    let path = folder.file("clip.mov");
    let (width, height) = (64u32, 64u32);
    let spec = WriterSpec {
        container: Container::Mov,
        video: VideoEncoding {
            codec: VideoCodec::ProRes(ProResProfile::Proxy),
            width,
            height,
            frame_rate: FrameRate::FPS_24,
            bit_depth: 10,
            chroma: ChromaSubsampling::Cs422,
            color: ColorTags {
                matrix: MatrixCoefficients::Bt709,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferCharacteristic::Bt709,
                range: ColorRange::Limited,
            },
            rate: RateControl::CodecDefined,
            keyframe_interval: 24,
        },
        audio: Some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: STEREO,
            bitrate: 256_000,
        }),
        fast_start: false,
    };
    let writer = providers().create_writer(&path, &spec, &EncodePreferences::default());
    let mut writer = match writer {
        Ok(w) => w,
        Err(e) => return eprintln!("skipped: no ProRes or AAC encoder here ({e})"),
    };
    let pixels = vec![32_768u16; (width * height * 4) as usize];
    for i in 0..48 {
        writer
            .write_video(
                FrameRate::FPS_24.time_of_frame(i),
                Rgba16Picture {
                    width,
                    height,
                    pixels: &pixels,
                },
            )
            .unwrap();
        let sound: Vec<f32> = (0..2000)
            .flat_map(|n| [tone(440.0, (i * 2000 + n) as f64 / 48_000.0) as f32; 2])
            .collect();
        writer.write_audio(&sound).unwrap();
    }
    writer.finish().unwrap();

    let (project, resolver) = timeline(&[
        (&path, Time::ZERO, secs(1, 1), Rational::ONE),
        (&path, secs(1, 2), secs(1, 1), Rational::new(1, 2)),
    ]);
    let out = render(&sequence(&project), &resolver, 96_000, 2002);
    // AAC keeps a steady tone to better than one percent; a sample's shift would be six.
    // (Not right at the file's start, where the tone begins from nothing.)
    let first = worst(&out, 4800..48_000, |t| tone(440.0, 0.1 + t));
    assert!(first < 0.006, "{first}");
    let slow = worst(&out, 48_000..96_000, |t| tone(440.0, 0.5 + t / 2.0));
    assert!(slow < 0.006, "{slow}");
}

#[test]
fn mixing_a_prepared_block_allocates_nothing() {
    let folder = Folder::new("alloc");
    let (mono, stereo) = (folder.file("mono.wav"), folder.file("stereo.wav"));
    write_wav(&mono, 44_100, 1, 997.0, 10);
    write_wav(&stereo, 48_000, 2, 440.0, 10);
    let (mut project, resolver) = timeline(&[
        (&stereo, secs(1, 1), secs(1, 1), Rational::ONE),
        (&stereo, secs(7, 1), secs(1, 1), Rational::ONE),
        (&mono, secs(1, 1), secs(1, 1), Rational::new(2, 5)),
        (&stereo, secs(1, 1), secs(1, 1), Rational::new(3, 1)),
        (&mono, secs(1, 1), secs(1, 1), Rational::ONE),
    ]);
    let clips: Vec<_> = sequence(&project)
        .tracks_of(TrackKind::Audio)
        .flat_map(|t| t.clips())
        .map(|c| c.id)
        .collect();
    for (i, clip) in clips.iter().enumerate() {
        project
            .apply(
                0,
                Edit::SetGain {
                    clip: *clip,
                    gain: Gain::new(6.0).with_fades(secs(1, 4), secs(1, 4)),
                },
            )
            .unwrap();
        if i + 1 < clips.len() {
            project
                .apply(
                    0,
                    Edit::AddTransition {
                        clip: *clip,
                        transition: TransitionSpec::new(TransitionKind::CrossDissolve, secs(1, 2)),
                        with_linked: false,
                    },
                )
                .unwrap();
        }
    }
    let seq = sequence(&project);
    for channels in [2, 1, 6] {
        let format = AudioFormat { channels, ..STEREO };
        let mut mixer = TimelineAudio::new(providers(), false);
        let mut out = vec![0.0; 960 * usize::from(channels)];
        let mut heard = 0;
        for block in 0..5 * 50 {
            let start = samples(block * 960);
            let n = mixer.prepare(&seq, &resolver, format, start, samples(960));
            assert_eq!(n, out.len());
            let calls = counted(|| {
                mixer.mix(&mut out);
            });
            assert_eq!(calls, 0, "block {block}, {channels} channels");
            heard += out.iter().filter(|s| **s != 0.0).count();
        }
        assert_eq!(mixer.decode_errors, 0);
        assert!(heard > 50_000, "{heard}");
    }
}
