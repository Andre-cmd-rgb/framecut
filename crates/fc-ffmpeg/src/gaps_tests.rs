//! Holes between pictures: the ones files cut without encoding have, and pictures that were
//! lost. Needs no footage.

use std::path::Path;

use fc_core::{FrameRate, Rounding, Time};
use fc_media::{
    DamagePolicy, DecodePreferences, MediaError, MediaProvider as _, VideoSession as _,
};

use crate::FfmpegProvider;
use crate::testutil::{Clip, Container, Encoder, TempFile, at, edit, join, packets, software};
use crate::video::FfmpegVideoSession;

/// The kinds of files there are: with a list of all packets, without, and in pieces that each
/// have their own.
const FILES: [(Container, bool); 4] = [
    (Container::Mov, false),
    (Container::MpegTs, false),
    (Container::Matroska, false),
    (Container::Mov, true),
];

/// Pictures in groups of 16, each shown before most of the ones it was decoded after.
fn reordered((container, fragmented): (Container, bool), packets: usize) -> Clip {
    Clip {
        container,
        fragmented,
        frames: 40,
        packets,
        ..Clip::new(Encoder::Hevc).option("kvazaar-params", "gop=8,period=16,owf=0,vps-period=1")
    }
}

/// When the pictures of a file are shown, decoded by a session that reports damage, until it
/// does.
fn shown_until(path: &Path, threads: u16) -> (Vec<Time>, Option<MediaError>) {
    let prefs = DecodePreferences {
        damage: DamagePolicy::Report,
        ..software(threads)
    };
    let mut s = FfmpegVideoSession::open(path, 0, &prefs).unwrap();
    let mut times = Vec::new();
    loop {
        match s.next_frame() {
            Ok(Some(f)) => times.push(f.pts),
            Ok(None) => return (times, None),
            Err(e) => return (times, Some(e)),
        }
    }
}

/// When the pictures of a file are shown, without a complaint.
fn shown(path: &Path, threads: u16) -> Vec<Time> {
    let (times, damage) = shown_until(path, threads);
    assert!(damage.is_none(), "{damage:?}");
    times
}

/// How many frames two pictures are apart. Matroska rounds their times to milliseconds.
fn apart(a: Time, b: Time) -> i64 {
    FrameRate::FPS_24.frame_at(b - a, Rounding::Nearest)
}

/// Checks every hole in `times` against the file, and that there is no other: a picture left
/// out of them was there. Returns how many frames each hole is long.
fn holes(path: &Path, times: &[Time], what: &str) -> Vec<i64> {
    let provider = FfmpegProvider::new();
    let is_gap = |a, b| provider.is_gap(path, 0, a, b).unwrap();
    for t in times.windows(3).filter(|t| apart(t[0], t[2]) == 2) {
        assert!(!is_gap(t[0], t[2]), "{what}: {} is there", t[1]);
    }
    let missing = times.windows(2).filter(|t| apart(t[0], t[1]) != 1);
    let holes = missing.map(|t| {
        assert!(is_gap(t[0], t[1]), "{what}: nothing after {}", t[0]);
        // Neighbours only: neither has to be the exact time of a picture in another file.
        assert!(!is_gap(t[0] + at(1), t[1]), "{what}: no such picture");
        apart(t[0], t[1]) - 1
    });
    holes.collect()
}

/// Wherever a file is cut, its decoder finds nothing wrong, and what is missing near its end
/// is told from pictures that are there.
#[test]
fn files_cut_without_encoding_lack_pictures_near_the_end() {
    for kind in FILES {
        let mut longest = 0;
        for packets in 24..=33 {
            let what = format!("{packets} packets in {kind:?}");
            let Some(f) = reordered(kind, packets).write(&format!("cut-{packets}")) else {
                return;
            };
            let times = shown(&f, 1);
            assert_eq!(times, shown(&f, 4), "{what}");
            assert_eq!(times.len(), packets, "{what}: all of them decode");
            let holes = holes(&f, &times, &what);
            longest = holes.into_iter().fold(longest, i64::max);
            // The catalog's clips end with the last one, however early it comes.
            let span = FfmpegProvider::new().stream_times(&f, 0).unwrap();
            assert_eq!((span.first, span.last), (times[0], *times.last().unwrap()));
        }
        assert!(longest >= 3, "{kind:?}: no hole to speak of");
    }
}

/// Trimming tools join such files without encoding, too.
#[test]
fn joined_files_keep_the_holes_of_each() {
    for kind in &FILES[..2] {
        let write = |packets, name| reordered(*kind, packets).write(name);
        let (Some(a), Some(b)) = (write(26, "joined-a"), write(27, "joined-b")) else {
            return;
        };
        let parts = [&a, &b].map(|f| holes(f, &shown(f, 1), "a part"));
        assert!(parts.iter().all(|holes| !holes.is_empty()), "{parts:?}");
        let f = join(&[&a, &b], "joined");
        let joined = holes(&f, &shown(&f, 1), "joined");
        assert_eq!(joined, parts.concat(), "{kind:?}");
    }
}

/// A container without a list of its packets has the same hole where some were lost. Pictures
/// go on without errors from the next keyframe.
#[test]
fn packets_lost_in_a_stream_are_no_gap() {
    let clip = Clip {
        container: Container::MpegTs,
        gop: 12,
        ..Clip::new(Encoder::H264)
    };
    let Some(f) = clip.write("lost") else {
        return;
    };
    let whole = shown(&f, 1);
    let there = packets(&f, 0);
    // The three pictures before the third keyframe.
    let lost = there[21].pos..there[24].pos;
    let hurt = TempFile::new("lost-some.ts");
    std::fs::copy(&f.0, &hurt.0).unwrap();
    edit(&hurt, |bytes| {
        bytes.drain(lost);
    });
    let provider = FfmpegProvider::new();
    let is_gap = |path: &Path| provider.is_gap(path, 0, whole[20], whole[24]).unwrap();
    let left: Vec<i64> = packets(&hurt, 0).iter().map(|p| p.pts).collect();
    let expected = there.iter().map(|p| p.pts).enumerate();
    let expected: Vec<i64> = expected
        .filter(|(i, _)| !(21..24).contains(i))
        .map(|(_, t)| t)
        .collect();
    assert_eq!(left, expected, "only those are gone");
    assert!(!is_gap(&f), "they were there");
    assert!(!is_gap(&hurt), "and may have been");
}

/// What `path` lacks between pictures before its decoder complains, and whether the file is said
/// to be made that way.
fn lacks(path: &Path) -> Vec<(Time, Time, bool)> {
    let provider = FfmpegProvider::new();
    let (times, _) = shown_until(path, 1);
    let missing = times.windows(2).filter(|t| apart(t[0], t[1]) > 1);
    let missing = missing.map(|t| {
        let made_so = provider.is_gap(path, 0, t[0], t[1]).unwrap();
        (t[0], t[1], made_so)
    });
    missing.collect()
}

/// Nothing in the file tells of packets lost before it was written, and nothing may refer to
/// them: many decoders go on without an error.
#[test]
fn pictures_lost_in_the_middle_of_a_group_are_no_gap() {
    let hevc = |kind| reordered(kind, usize::MAX);
    let other = |encoder, (container, fragmented)| Clip {
        container,
        fragmented,
        ..Clip::new(encoder)
    };
    let mut quiet = 0;
    for kind in &FILES[1..] {
        // The second group has the packets from 9 to 24. What is shown before the next keyframe
        // but stored after it tells that the file wasn't cut there.
        let pyramid = [12, 15, 20, 23, 24].map(|n| (hevc(*kind), n..n + 1));
        let h264 = [15..16, 16..19].map(|lost| (other(Encoder::H264, *kind), lost));
        let prores = [20..21, 30..33].map(|lost| (other(Encoder::ProRes, *kind), lost));
        for (clip, lost) in pyramid.into_iter().chain(h264).chain(prores) {
            let what = format!("{:?} without {lost:?} in {kind:?}", clip.encoder);
            if clip.encoder == Encoder::ProRes && clip.container == Container::MpegTs {
                continue;
            }
            let Some(f) = (Clip { lost, ..clip }).write("lost-in-group") else {
                return;
            };
            let holes = lacks(&f);
            for (after, before, made_so) in holes {
                assert!(!made_so, "{what}: {after} to {before}");
                quiet += 1;
            }
        }
    }
    assert!(quiet >= 12, "only {quiet} without an error");
}

/// A file in pieces lists what is in each only: one whose index is damaged is skipped.
#[test]
fn a_lost_piece_of_a_file_is_no_gap() {
    for encoder in [Encoder::H264, Encoder::ProRes] {
        let clip = Clip {
            fragmented: true,
            ..Clip::new(encoder)
        };
        let Some(f) = clip.write("piece") else {
            continue;
        };
        assert_eq!(lacks(&f), [], "{encoder:?}");
        edit(&f, |b| {
            let indexes: Vec<usize> = (0..b.len() - 4)
                .filter(|at| b[*at..].starts_with(b"moof"))
                .collect();
            b[indexes[1]..][..4].copy_from_slice(b"free");
        });
        let lost = lacks(&f);
        assert_eq!(lost.len(), 1, "{encoder:?}: {lost:?}");
        assert!(!lost[0].2, "{encoder:?}: {lost:?}");
    }
}
