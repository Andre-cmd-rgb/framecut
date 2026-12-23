//! Files with bytes changed at random, the same ones every time: whatever they say, reading
//! them ends, in a result or an error, and what it returns can be used.

use std::path::Path;
use std::time::Instant;

use fc_core::Time;
use fc_media::{
    AudioFormat, DamagePolicy, DecodeControl, DecodePreferences, FrameData, MediaError,
    MediaProvider, StreamKind, VideoFrame,
};

use crate::testutil::*;
use crate::{FfmpegProvider, probe};

/// Changed files per clip. `FRAMECUT_MUTATIONS=<from>..<to>` tries others, and says which.
const MUTATIONS: std::ops::Range<u64> = 0..60;

/// Xorshift: small, and the same on every machine.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Changes a few fields. Most changes go to the headers (`header`, a byte range), where
/// sizes, counts, times and formats are; the rest anywhere.
fn mutate(bytes: &mut Vec<u8>, header: &std::ops::Range<usize>, r: &mut Random) {
    for _ in 0..1 + r.below(4) {
        let at = if r.below(4) > 0 {
            header.start + r.below(header.len())
        } else {
            r.below(bytes.len())
        };
        let field = match r.below(8) {
            0 => vec![0; 4],
            1 => vec![0xff; 4],
            2 => vec![0x7f, 0xff, 0xff, 0xff],
            3 => vec![0x80, 0, 0, 0],
            4 => r.next().to_be_bytes().to_vec(),
            5 => vec![r.next() as u8; 2],
            _ => vec![r.next() as u8],
        };
        for (b, v) in bytes[at..].iter_mut().zip(field) {
            *b = v;
        }
    }
    if r.below(12) == 0 {
        bytes.truncate(r.below(bytes.len()));
    }
}

/// Everything a consumer does with a picture.
fn use_picture(f: &VideoFrame) {
    let _ = f.end();
    let FrameData::Cpu(planes) = &f.data else {
        panic!("not a software frame");
    };
    assert!(f.width > 0 && f.height > 0);
    for i in 0..planes.plane_count() {
        let (stride, plane) = (planes.stride(i), planes.plane(i));
        assert!(stride > 0 && !plane.is_empty(), "plane {i} of {f:?}");
        assert_eq!(plane.len() % stride, 0);
        std::hint::black_box(plane[0] ^ plane[plane.len() - 1]);
    }
}

/// Counts what a file gave, so that the test knows it isn't refusing everything.
#[derive(Debug, Default)]
struct Got {
    descriptions: u32,
    pictures: u32,
    blocks: u32,
    errors: u32,
}

impl Got {
    fn check<T>(&mut self, r: Result<T, MediaError>) -> Option<T> {
        self.errors += u32::from(r.is_err());
        r.inspect_err(|e| assert!(!e.to_string().is_empty())).ok()
    }

    fn video(&mut self, path: &Path, stream: u32, damage: DamagePolicy) {
        let prefs = DecodePreferences {
            damage,
            ..software(2)
        };
        let Some(mut s) = self.check(FfmpegProvider::new().open_video(path, stream, &prefs)) else {
            return;
        };
        for seek in [None, Some(at(9)), Some(Time::from_secs_int(1 << 40))] {
            if let Some(t) = seek {
                self.check(s.seek(t));
            }
            let mut errors = 0;
            for _ in 0..16 {
                match self.check(s.next_frame()) {
                    Some(Some(f)) => {
                        use_picture(&f);
                        self.pictures += 1;
                    }
                    Some(None) => break,
                    None => errors += 1,
                }
                if errors > 4 {
                    break;
                }
            }
        }
    }

    fn audio(&mut self, path: &Path, stream: u32, damage: DamagePolicy) {
        let provider = FfmpegProvider::new();
        let opened = provider.open_audio_with(path, stream, AudioFormat::STEREO_48K, damage);
        let Some(mut s) = self.check(opened) else {
            return;
        };
        for seek in [None, Some(at(9)), Some(Time::from_secs_int(1 << 40))] {
            if let Some(t) = seek {
                self.check(s.seek(t));
            }
            for _ in 0..16 {
                match self.check(s.next_block()) {
                    Some(Some(b)) => {
                        assert!(b.frames() < 1 << 22, "{} samples at once", b.frames());
                        self.blocks += 1;
                    }
                    _ => break,
                }
            }
        }
    }

    fn all(&mut self, path: &Path) {
        let provider = FfmpegProvider::new();
        let probed = self.check(provider.probe(path));
        self.check(probe::probe_full(path, String::new()));
        self.descriptions += u32::from(probed.is_some());
        for stream in probed.iter().flat_map(|d| &d.streams) {
            for damage in [DamagePolicy::Tolerate, DamagePolicy::Report] {
                match &stream.kind {
                    StreamKind::Video(_) => self.video(path, stream.index, damage),
                    StreamKind::Audio(_) => self.audio(path, stream.index, damage),
                    _ => {}
                }
            }
            if let Some(times) = self.check(provider.stream_times(path, stream.index)) {
                self.check(provider.is_gap(path, stream.index, times.first, times.last));
            }
            let control = DecodeControl::none();
            if let Some(times) = self.check(provider.frame_times(path, stream.index, &control)) {
                let end = times.index_at(times.end());
                assert!(times.time(end) <= times.end() && end < times.len());
            }
        }
    }
}

#[test]
fn changed_files_end_in_results_or_errors() {
    let asked = std::env::var("FRAMECUT_MUTATIONS").ok().map(|range| {
        let (from, to) = range.split_once("..").expect("a range");
        from.parse().unwrap()..to.parse().unwrap()
    });
    let small = |encoder| Clip {
        frames: 12,
        gop: 6,
        ..Clip::new(encoder)
    };
    let files = [
        crate::damage_tests::movie("changed-movie"),
        small(Encoder::H264).write("changed-h264"),
        small(Encoder::Hevc).write("changed-hevc"),
        small(Encoder::ProRes).write("changed-prores"),
    ];
    for file in files.into_iter().flatten() {
        let intact = std::fs::read(&*file).unwrap();
        // The index: from `moov` to the end, or to the samples.
        let find = |name: &[u8]| intact.windows(4).position(|w| w == name).unwrap() - 4;
        let (moov, mdat) = (find(b"moov"), find(b"mdat"));
        let header = moov..if mdat > moov { mdat } else { intact.len() };
        let mut got = Got::default();
        let copy = TempFile::new(&format!(
            "changed-{}",
            file.file_name().unwrap().to_string_lossy()
        ));
        for seed in asked.clone().unwrap_or(MUTATIONS) {
            let mut bytes = intact.clone();
            mutate(
                &mut bytes,
                &header,
                &mut Random((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
            );
            std::fs::write(&*copy, &bytes).unwrap();
            // For finding the change after a crash.
            if asked.is_some() {
                eprintln!("{} {seed}", file.display());
            }
            let from = Instant::now();
            got.all(&copy);
            assert!(
                from.elapsed().as_secs() < 20,
                "change {seed} takes too long"
            );
        }
        eprintln!("{}: {got:?}", file.display());
        assert!(got.descriptions > 0 && got.errors > 0 && got.pictures > 0);
    }
}

/// A picture that would fill the memory several times over, when every decoding thread makes
/// a few, is refused before anything is allocated for it.
#[test]
fn pictures_too_large_to_be_true_are_refused() {
    let clip = Clip {
        frames: 2,
        ..Clip::new(Encoder::ProRes)
    };
    let Some(f) = clip.write("too-large") else {
        return;
    };
    // The size in a ProRes frame's header, after its box and 8 bytes of header.
    let (width, height) = (16_384u16, 12_288u16);
    for p in packets(&f, 0) {
        edit(&f, |b| {
            b[p.pos + 16..p.pos + 18].copy_from_slice(&width.to_be_bytes());
            b[p.pos + 18..p.pos + 20].copy_from_slice(&height.to_be_bytes());
        });
    }
    let provider = FfmpegProvider::new();
    let prefs = DecodePreferences {
        damage: DamagePolicy::Report,
        ..software(1)
    };
    let mut s = provider.open_video(&f, 0, &prefs).unwrap();
    assert!(s.next_frame().unwrap_err().is_damage());
}
