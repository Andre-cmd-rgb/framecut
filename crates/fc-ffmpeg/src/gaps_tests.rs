//! Holes between pictures: the ones files cut without encoding have, and pictures that were
//! lost. Needs no footage.

use std::path::Path;

use fc_core::Time;
use fc_media::{DamagePolicy, DecodePreferences, MediaProvider as _, VideoSession as _};

use crate::FfmpegProvider;
use crate::testutil::{Clip, Container, Encoder, TempFile, at, edit, join, packets, software};
use crate::video::FfmpegVideoSession;

/// Pictures in groups of 16, each shown before most of the ones it was decoded after.
fn reordered(container: Container, frames: i64, packets: usize) -> Clip {
    Clip {
        container,
        frames,
        packets,
        ..Clip::new(Encoder::Hevc).option("kvazaar-params", "gop=8,period=16,owf=0,vps-period=1")
    }
}

/// When the pictures of a file are shown, decoded by a session that reports damage.
fn shown(path: &Path, threads: u16) -> Vec<Time> {
    let prefs = DecodePreferences {
        damage: DamagePolicy::Report,
        ..software(threads)
    };
    let mut s = FfmpegVideoSession::open(path, 0, &prefs).unwrap();
    std::iter::from_fn(|| s.next_frame().unwrap())
        .map(|f| f.pts)
        .collect()
}

/// Checks every hole in `times` against the file, and that there is no other: a picture left
/// out of them was there. Returns how many frames each hole is long.
fn holes(path: &Path, times: &[Time], what: &str) -> Vec<i64> {
    let provider = FfmpegProvider::new();
    let is_gap = |a, b| provider.is_gap(path, 0, a, b).unwrap();
    for t in times.windows(3).filter(|t| t[2] - t[0] == at(2)) {
        assert!(!is_gap(t[0], t[2]), "{what}: {} is there", t[1]);
    }
    let missing = times.windows(2).filter(|t| t[1] - t[0] != at(1));
    let holes = missing.map(|t| {
        assert!(is_gap(t[0], t[1]), "{what}: nothing after {}", t[0]);
        // Neighbours only: neither has to be the exact time of a picture in another file.
        assert!(!is_gap(t[0] + at(1), t[1]), "{what}: no such picture");
        fc_core::FrameRate::FPS_24.frame_at(t[1] - t[0], fc_core::Rounding::Nearest) - 1
    });
    holes.collect()
}

/// Wherever a file is cut, its decoder finds nothing wrong, and what is missing near its end
/// is told from pictures that are there.
#[test]
fn files_cut_without_encoding_lack_pictures_near_the_end() {
    for container in [Container::Mov, Container::MpegTs] {
        let mut longest = 0;
        for packets in 24..=33 {
            let what = format!("{packets} packets in {container:?}");
            let Some(f) = reordered(container, 48, packets).write(&format!("cut-{packets}")) else {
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
        assert!(longest >= 3, "{container:?}: no hole to speak of");
    }
}

/// Trimming tools join such files without encoding, too.
#[test]
fn joined_files_keep_the_holes_of_each() {
    let write = |packets, name| reordered(Container::Mov, 48, packets).write(name);
    let (Some(a), Some(b)) = (write(26, "joined-a"), write(27, "joined-b")) else {
        return;
    };
    let parts = [&a, &b].map(|f| holes(f, &shown(f, 1), "a part"));
    assert!(parts.iter().all(|holes| !holes.is_empty()), "{parts:?}");
    let f = join(&[&a, &b], "joined");
    assert_eq!(holes(&f, &shown(&f, 1), "joined"), parts.concat());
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
