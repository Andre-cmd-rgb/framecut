//! Damage in files, found by whole sessions: clips from this crate's encoders with bytes
//! changed or cut off, and intact ones, which must never look damaged.

use std::path::Path;

use fc_core::{Rational, Time};
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, AudioSession, Container, DamageKind, DamagePolicy,
    DecodePreferences, EncodePreferences, MediaError, MediaProvider, Rgba16Picture, VideoSession,
    WriterSpec,
};

use crate::FfmpegProvider;
use crate::audio::FfmpegAudioSession;
use crate::testutil::*;
use crate::video::FfmpegVideoSession;

fn strict(threads: u16) -> DecodePreferences {
    DecodePreferences {
        damage: DamagePolicy::Report,
        ..software(threads)
    }
}

fn open(path: &Path, prefs: &DecodePreferences) -> FfmpegVideoSession {
    FfmpegVideoSession::open(path, 0, prefs).unwrap()
}

/// Reads to the end: the times of the pictures, and what was reported between them as
/// (pictures returned before, time, kind).
type Report = (usize, Time, DamageKind);
fn read(s: &mut FfmpegVideoSession) -> (Vec<Time>, Vec<Report>) {
    let (mut pts, mut reports) = (Vec::new(), Vec::new());
    loop {
        match s.next_frame() {
            Ok(Some(f)) => pts.push(f.pts),
            Ok(None) => return (pts, reports),
            Err(MediaError::Damaged {
                stream: 0,
                at,
                kind,
                ..
            }) => reports.push((pts.len(), at, kind)),
            Err(e) => panic!("{e}"),
        }
        assert!(reports.len() < 200, "never ends: {reports:?}");
    }
}

fn clips() -> Vec<(&'static str, Clip)> {
    let hevc = |params: &str| Clip::new(Encoder::Hevc).option("kvazaar-params", params);
    vec![
        ("h264", Clip::new(Encoder::H264)),
        // Groups of pictures with B-frames, open (the pictures shown before a keyframe need
        // the group before it) and closed.
        ("hevc", hevc("gop=8,period=16,owf=0")),
        ("hevc-closed", hevc("gop=8,period=16,owf=0,no-open-gop=1")),
        ("prores", Clip::new(Encoder::ProRes)),
    ]
}

#[test]
fn intact_files_are_never_damaged() {
    for (name, clip) in clips() {
        // With and without pictures hidden by an edit list, whose references they are.
        for hidden in [0, 5] {
            let clip = Clip {
                hidden,
                ..clip.clone()
            };
            let Some(f) = clip.write(&format!("intact-{name}-{hidden}")) else {
                continue;
            };
            let (reference, _) = read(&mut open(&f, &software(1)));
            assert_eq!(reference.len() as i64, clip.frames - hidden, "{name}");
            for threads in [1, 4] {
                let what = format!("{name}, {hidden} hidden, {threads} threads");
                let mut s = open(&f, &strict(threads));
                assert_eq!(read(&mut s), (reference.clone(), vec![]), "{what}");
                // Seeks anywhere, into the pictures before a keyframe too, and reading on
                // to the end after some of them.
                for (i, &t) in reference.iter().enumerate() {
                    s.seek(t).unwrap();
                    let got = s.next_frame().unwrap().unwrap().pts;
                    assert_eq!(got, t, "{what}: seek to picture {i}");
                    if i % 16 == 9 {
                        let (rest, reports) = read(&mut s);
                        assert_eq!(reports, [], "{what}: after picture {i}");
                        assert_eq!(rest, reference[i + 1..], "{what}: after picture {i}");
                    }
                }
            }
        }
    }
}

/// A packet's data overwritten: with zeros (an unwritten part of a disk), whole or from the
/// middle on, or with noise.
#[test]
fn damaged_packets_are_reported_in_their_place() {
    for (name, clip) in clips() {
        let Some(f) = clip.write(&format!("damaged-{name}")) else {
            continue;
        };
        let intact = std::fs::read(&*f).unwrap();
        let (reference, _) = read(&mut open(&f, &software(1)));
        let index = packets(&f, 0);
        // A reference picture, one of the pictures between, a keyframe, and the last packet.
        for victim in [3, 20, 24, index.len() - 1] {
            let p = &index[victim];
            let shown = index.iter().filter(|q| q.pts < p.pts).count();
            for damage in ["zeros", "half zeros"] {
                edit(&f, |b| {
                    b.clone_from(&intact);
                    let from = if damage == "zeros" { 0 } else { p.size / 2 };
                    b[p.pos + from..p.pos + p.size].fill(0);
                });
                for threads in [1, 4] {
                    let what = format!("{name}, packet {victim} {damage}, {threads} threads");
                    let (tolerated, none) = read(&mut open(&f, &software(threads)));
                    assert_eq!(none, []);
                    let (pts, reports) = read(&mut open(&f, &strict(threads)));
                    // Reporting changes what is said, not what is decoded.
                    assert_eq!(pts, tolerated, "{what}");
                    // The picture itself, or one before it that was built from it.
                    let lost = reference.iter().position(|t| !pts.contains(t));
                    let first = lost.map_or(shown, |l| l.min(shown));
                    let (before, at, _) = reports[0];
                    assert_eq!(at, reference[first], "{what}");
                    assert_eq!(before, first, "{what}: everything shown before comes first");
                }
            }
        }
    }
}

/// When the picture of packet `p` is shown.
fn shown_at(index: &[Pkt], reference: &[Time], p: &Pkt) -> Time {
    reference[index.iter().filter(|q| q.pts < p.pts).count()]
}

/// Files cut off, inside a packet and between two. The index at the front still lists every
/// packet.
#[test]
fn files_cut_short_are_reported() {
    for (name, clip) in clips() {
        let Some(f) = clip.write(&format!("cut-{name}")) else {
            continue;
        };
        let intact = std::fs::read(&*f).unwrap();
        let index = packets(&f, 0);
        let (reference, _) = read(&mut open(&f, &software(1)));
        let last = index.last().unwrap();
        assert_eq!(
            last.pos + last.size,
            intact.len(),
            "{name}: data comes last"
        );
        for (gone, inside) in [(1, true), (1, false), (20, true), (20, false), (40, false)] {
            let first_gone = &index[index.len() - gone];
            let half = if inside { first_gone.size / 2 } else { 0 };
            edit(&f, |b| {
                b.clone_from(&intact);
                b.truncate(first_gone.pos + half);
            });
            for threads in [1, 4] {
                let what = format!("{name}, {gone} gone, inside {inside}, {threads} threads");
                let (tolerated, none) = read(&mut open(&f, &software(threads)));
                assert_eq!(none, []);
                let mut s = open(&f, &strict(threads));
                let (pts, reports) = read(&mut s);
                assert_eq!(pts, tolerated, "{what}");
                let (_, at, kind) = reports[0];
                if inside {
                    // The first picture lost of those whose packets are there, whole or cut.
                    let there = &index[..=index.len() - gone];
                    let cut = shown_at(&index, &reference, first_gone);
                    let lost = there
                        .iter()
                        .map(|q| shown_at(&index, &reference, q))
                        .filter(|t| !pts.contains(t))
                        .min();
                    assert_eq!(at, lost.map_or(cut, |l| l.min(cut)), "{what}");
                    assert_ne!(kind, DamageKind::EndsEarly, "{what}");
                }
                let (before, at, kind) = *reports.last().unwrap();
                if !inside || gone > 1 {
                    // Everything there comes first, then the news that more was expected.
                    assert_eq!(kind, DamageKind::EndsEarly, "{what}");
                    assert_eq!(before, pts.len(), "{what}");
                    assert!(at > *pts.last().unwrap(), "{what}: {at}");
                    assert!(at <= *reference.last().unwrap(), "{what}: {at}");
                }
                // A seek to a picture that isn't there says so too.
                s.seek(*reference.last().unwrap()).unwrap();
                let (_, reports) = read(&mut s);
                assert!(!reports.is_empty(), "{what}: seek past the cut");
            }
        }
    }
}

/// HEVC's decoder ignores units of a type it doesn't know without a word: a flipped bit in
/// the type of a slice makes its picture vanish.
#[test]
fn pictures_the_decoder_drops_silently_are_reported() {
    let clip = Clip::new(Encoder::Hevc).option("kvazaar-params", "gop=0,period=16,owf=0");
    let Some(f) = clip.write("silent") else {
        return;
    };
    let index = packets(&f, 0);
    let last = index.last().unwrap();
    edit(&f, |b| {
        // A length of four bytes, then the unit's header with the type in bits 1 to 6. The
        // last packet: no other picture refers to it.
        let header = last.pos + 4;
        assert_eq!(b[header] >> 1, 1, "a picture others may refer to (TRAIL_R)");
        b[header] = 41 << 1;
    });
    for threads in [1, 4] {
        let (pts, none) = read(&mut open(&f, &software(threads)));
        assert_eq!((pts.len(), none), (47, vec![]));
        let (pts, reports) = read(&mut open(&f, &strict(threads)));
        assert_eq!(pts.len(), 47);
        assert_eq!(reports, [(47, at(47), DamageKind::Missing)]);
    }
}

/// A sample without data (the picture before it stays) is neither damage nor the end.
#[test]
fn samples_without_data_are_passed_over() {
    let Some(f) = Clip::new(Encoder::ProRes).write("empty") else {
        return;
    };
    let index = packets(&f, 0);
    edit(&f, |b| {
        // The table of sample sizes: version and flags, one size for all (0), the count and
        // a size for each. The writer puts these pictures into chunks; the last sample of
        // the file can shrink without moving another.
        let stsz = b.windows(4).position(|w| w == b"stsz").unwrap();
        let entry = stsz + 4 + 12 + 4 * (index.len() - 1);
        let size = u32::from_be_bytes(b[entry..entry + 4].try_into().unwrap());
        assert_eq!(size as usize, index.last().unwrap().size);
        b[entry..entry + 4].fill(0);
    });
    for prefs in [software(1), strict(1), strict(4)] {
        let (pts, reports) = read(&mut open(&f, &prefs));
        assert_eq!((pts.len(), reports), (47, vec![]));
    }
}

/// A movie with two seconds of sound, from the writer: AAC starts with priming samples and
/// ends with padding, both hidden by an edit list. `None` without the encoders.
pub(crate) fn movie(name: &str) -> Option<TempFile> {
    let clip = Clip::new(Encoder::ProRes);
    let file = TempFile::new(&format!("{name}.mov"));
    let spec = WriterSpec {
        container: Container::Mov,
        video: clip.encoding(),
        audio: Some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: AudioFormat::STEREO_48K,
            bitrate: 128_000,
        }),
        fast_start: true,
    };
    let provider = FfmpegProvider::new();
    let mut w = match provider.create_writer(&file, &spec, &EncodePreferences::default()) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("skipping: {e}");
            return None;
        }
    };
    let pixels = vec![30_000u16; (clip.width * clip.height * 4) as usize];
    for i in 0..clip.frames {
        let picture = Rgba16Picture {
            width: clip.width,
            height: clip.height,
            pixels: &pixels,
        };
        w.write_video(at(i), picture).unwrap();
        let tone: Vec<f32> = (0..2000)
            .flat_map(|n| {
                let t = (i * 2000 + n) as f32 / 48_000.0;
                let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.25;
                [s, s]
            })
            .collect();
        w.write_audio(&tone).unwrap();
    }
    w.finish().unwrap();
    Some(file)
}

fn open_audio(path: &Path, stream: u32, damage: DamagePolicy) -> FfmpegAudioSession {
    crate::init();
    FfmpegAudioSession::open(path, stream, AudioFormat::STEREO_48K, damage).unwrap()
}

/// Reads to the end: where the first block starts, the samples, and what was reported as
/// (frames returned before, time, kind).
fn listen(s: &mut FfmpegAudioSession) -> (Option<Time>, Vec<f32>, Vec<Report>) {
    let (mut start, mut samples, mut reports) = (None, Vec::new(), Vec::new());
    loop {
        match s.next_block() {
            Ok(Some(b)) => {
                start.get_or_insert(b.start);
                samples.extend_from_slice(&b.samples);
            }
            Ok(None) => return (start, samples, reports),
            Err(MediaError::Damaged { at, kind, .. }) => {
                reports.push((samples.len() / 2, at, kind));
            }
            Err(e) => panic!("{e}"),
        }
        assert!(reports.len() < 200, "never ends: {reports:?}");
    }
}

fn samples(n: i64) -> Time {
    Time::from_seconds(Rational::new(n, 48_000))
}

#[test]
fn intact_sound_is_never_damaged() {
    let Some(f) = movie("sound") else { return };
    let (start, reference, _) = listen(&mut open_audio(&f, 1, DamagePolicy::Tolerate));
    assert_eq!(start, Some(Time::ZERO));
    assert_eq!(reference.len() / 2, 96_000);
    let mut s = open_audio(&f, 1, DamagePolicy::Report);
    assert_eq!(listen(&mut s), (start, reference.clone(), vec![]));
    for frame in [0, 1, 1023, 1024, 40_000, 95_000, 95_999] {
        s.seek(samples(frame)).unwrap();
        let (from, rest, reports) = listen(&mut s);
        assert_eq!((from, reports), (Some(samples(frame)), vec![]));
        assert_eq!(rest.len() / 2, 96_000 - frame as usize, "from {frame}");
    }
    // Past the end there is nothing, which is not damage either.
    s.seek(samples(200_000)).unwrap();
    assert_eq!(listen(&mut s), (None, vec![], vec![]));
}

/// Seeks that a container refuses (FLAC's into its last frames), or that land after what was
/// asked for (MPEG program streams, where a packet starts inside a frame), and those to the
/// start of sound that is primed: the same samples come out as without a seek. (All but the
/// program stream, whose times are off by a frame or two until its next packet.)
#[test]
fn seeks_find_their_sound() {
    let files = [
        (tone(c"flac", c"flac", "seek.flac"), 0, true),
        (tone(c"mp2", c"mpeg", "seek.mpg"), 0, false),
        (tone(c"mp2", c"mpegts", "seek.ts"), 0, true),
        (movie("seek"), 1, true),
    ];
    for (file, stream, exact) in files {
        let Some(f) = file else { continue };
        let what = f.display();
        let mut s = open_audio(&f, stream, DamagePolicy::Report);
        let (start, all, reports) = listen(&mut s);
        assert_eq!(reports, [], "{what}");
        let (start, len) = (start.unwrap(), all.len() / 2);
        for from in [0, 1, 700, 20_000, 33_333, 50_000, len - 3000, len - 100] {
            s.seek(start + samples(from as i64)).unwrap();
            let (at, heard, reports) = listen(&mut s);
            assert_eq!(reports, [], "{what}, from {from}");
            assert_eq!(at, Some(start + samples(from as i64)), "{what}");
            if !exact {
                continue;
            }
            assert_eq!(heard.len(), all.len() - from * 2, "{what}, from {from}");
            let off = |(a, b): (&f32, &f32)| (a - b).abs() > 0.01;
            let wrong = heard.iter().zip(&all[from * 2..]).position(off);
            assert_eq!(wrong, None, "{what}, from {from}");
        }
    }
}

#[test]
fn damaged_sound_is_reported_where_it_is() {
    let Some(f) = movie("bad-sound") else { return };
    let index = packets(&f, 1);
    let victim = &index[40];
    edit(&f, |b| {
        b[victim.pos..victim.pos + victim.size].fill(0xff);
    });
    let (_, tolerated, none) = listen(&mut open_audio(&f, 1, DamagePolicy::Tolerate));
    assert_eq!(none, []);
    let mut s = open_audio(&f, 1, DamagePolicy::Report);
    let (_, heard, reports) = listen(&mut s);
    assert_eq!(heard, tolerated, "reporting changes nothing else");
    let when = samples(victim.pts);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let (before, at, kind) = reports[0];
    assert_eq!((at, kind), (when, DamageKind::Undecodable));
    assert_eq!(
        samples(before as i64),
        when,
        "every sample before comes first"
    );
    // Found on the way to a seek's target too, which is still reached.
    s.seek(samples(victim.pts + 1500)).unwrap();
    let (from, _, reports) = listen(&mut s);
    assert_eq!(reports, [(0, when, DamageKind::Undecodable)]);
    assert_eq!(from, Some(samples(victim.pts + 1500)));
}

#[test]
fn sound_that_ends_early_is_reported() {
    let Some(f) = movie("short-sound") else {
        return;
    };
    let intact = std::fs::read(&*f).unwrap();
    let index = packets(&f, 1);
    for (gone, inside) in [(1, true), (1, false), (30, true), (30, false)] {
        let what = format!("{gone} gone, inside {inside}");
        let first = &index[index.len() - gone];
        edit(&f, |b| {
            b.clone_from(&intact);
            b.truncate(first.pos + if inside { first.size / 2 } else { 0 });
        });
        let (_, tolerated, none) = listen(&mut open_audio(&f, 1, DamagePolicy::Tolerate));
        assert_eq!(none, []);
        let mut s = open_audio(&f, 1, DamagePolicy::Report);
        let (_, heard, reports) = listen(&mut s);
        assert_eq!(&heard[..], &tolerated[..heard.len()], "{what}");
        let when = samples(first.pts);
        let mut want = Vec::new();
        if inside {
            want.push((when, DamageKind::Undecodable));
        }
        if !inside || gone > 1 {
            let end = samples(first.pts + if inside { 1024 } else { 0 });
            want.push((end, DamageKind::EndsEarly));
        }
        let got: Vec<_> = reports.iter().map(|&(_, at, kind)| (at, kind)).collect();
        assert_eq!(got, want, "{what}");
        // Asked for sound after the cut: it's missing, not silent.
        s.seek(samples(95_000)).unwrap();
        assert!(!listen(&mut s).2.is_empty(), "{what}: past the cut");
    }
}

/// MP3 files are a plain row of frames, and what follows the last one varies: tags, padding,
/// half a frame. None of it is damage; a frame destroyed in the middle is.
#[test]
fn what_follows_an_mp3_is_not_damage() {
    // MPEG-1 layer III, 128 kbit/s, 44.1 kHz, stereo; without coefficients, so silent.
    let mut frame = vec![0u8; 417];
    frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
    let song = frame.repeat(100);
    let tag = |start: &[u8], len: usize| {
        let mut t = vec![b'x'; len];
        t[..start.len()].copy_from_slice(start);
        t
    };
    let ape = [tag(b"APETAGEX", 300), tag(b"APETAGEX", 32)].concat();
    let endings: [(&str, Vec<u8>); 7] = [
        ("nothing", vec![]),
        ("ID3v1", tag(b"TAG", 128)),
        ("APE", ape.clone()),
        ("APE and ID3v1", [ape, tag(b"TAG", 128)].concat()),
        ("zeros", vec![0; 1000]),
        ("text", vec![b'x'; 700]),
        ("half a frame", frame[..200].to_vec()),
    ];
    let f = TempFile::new("junk.mp3");
    for (name, end) in endings {
        std::fs::write(&*f, [&song[..], &end].concat()).unwrap();
        let (_, tolerated, _) = listen(&mut open_audio(&f, 0, DamagePolicy::Tolerate));
        assert!(tolerated.len() / 2 > 120_000, "{name}");
        let (_, heard, reports) = listen(&mut open_audio(&f, 0, DamagePolicy::Report));
        assert_eq!(reports, [], "{name}");
        assert_eq!(heard.len(), tolerated.len(), "{name}");
    }
    let mut broken = song.clone();
    broken[50 * 417..51 * 417].fill(b'x');
    std::fs::write(&*f, broken).unwrap();
    let (_, _, reports) = listen(&mut open_audio(&f, 0, DamagePolicy::Report));
    assert_eq!(reports.len(), 1, "{reports:?}");
}
