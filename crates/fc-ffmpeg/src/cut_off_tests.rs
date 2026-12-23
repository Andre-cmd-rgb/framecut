//! Movies that were cut off and store their pictures out of order (B-frames), with and without
//! an edit list. `tests/cut_off.rs` has the other files.

use std::path::Path;

use fc_core::Time;

use crate::convert;
use crate::testutil::{Clip, Container, Encoder, TempFile, at, edit, packets};

/// The place named is never after the first picture that is missing, so nothing is promised that
/// isn't there, and hardly before it.
#[test]
fn pictures_stored_out_of_order_are_missing_from_the_first_one_on() {
    let hevc = |params: &str| Clip::new(Encoder::Hevc).option("kvazaar-params", params);
    let clips = [
        ("in-order", Clip::new(Encoder::H264), 0),
        ("deep", hevc("gop=8,period=16,owf=0"), 8),
    ];
    for (name, clip, reordered) in clips {
        for hidden in [0, 5] {
            let clip = Clip {
                hidden,
                ..clip.clone()
            };
            let Some(whole) = clip.write(&format!("cut-off-{name}-{hidden}")) else {
                continue;
            };
            let probed = |path| crate::probe::probe(path, "test".into()).unwrap();
            let desc = probed(&whole);
            assert_eq!(desc.cut_off(), None);
            let tb = desc.streams[0].time_base;
            let all = packets(&whole, 0);
            let bytes = std::fs::read(&*whole).unwrap();
            let cut = TempFile::new(&format!("cut-off-{name}-{hidden}-part.mov"));
            for p in &all {
                // In the middle of this picture's data.
                std::fs::write(&*cut, &bytes[..p.pos + p.size / 2]).unwrap();
                let missing = all.iter().filter(|q| q.pos >= p.pos).map(|q| q.pts);
                let missing = convert::time(missing.min().unwrap(), tb).unwrap();
                let found = probed(&cut).streams[0].cut_off.expect("it is cut off");
                let early = missing - found;
                assert!(
                    early >= Time::ZERO && early <= at(reordered),
                    "{name}, {hidden} hidden: {found} for {missing}"
                );
            }
        }
    }
}

/// MXF lists its pictures in parts, so a half-copied file seems whole until its end is read.
#[test]
fn pictures_that_end_before_the_file_says_were_cut_off() {
    let clip = |encoder| Clip {
        container: Container::Mxf,
        frames: 96,
        ..Clip::new(encoder)
    };
    let times = |path: &Path| crate::times::stream_times(path, 0, None);
    let cut = TempFile::new("says-longer-part.mxf");
    if let Some(whole) = clip(Encoder::ProRes).write("says-longer") {
        let found = times(&whole).unwrap();
        assert_eq!((found.last, found.cut_off), (at(95), false));
        let bytes = std::fs::read(&*whole).unwrap();
        let all = packets(&whole, 0);
        for part in [2, 5, 8] {
            let len = bytes.len() * part / 10;
            std::fs::write(&*cut, &bytes[..len]).unwrap();
            // The probe finds nothing wrong.
            let desc = crate::probe::probe(&cut, "test".into()).unwrap();
            assert_eq!((desc.cut_off(), desc.duration), (None, Some(at(96))));
            let there = all.iter().filter(|p| p.pos + p.size <= len).count();
            let found = times(&cut).unwrap();
            // Not the picture that is only half there.
            assert_eq!((found.last, found.cut_off), (at(there as i64 - 1), true));
        }
    }
    // The index that says in which order pictures are shown comes after them.
    if let Some(whole) = clip(Encoder::H264).write("says-longer-reordered") {
        assert!(!times(&whole).unwrap().cut_off);
        let bytes = std::fs::read(&*whole).unwrap();
        std::fs::write(&*cut, &bytes[..bytes.len() / 2]).unwrap();
        let error = times(&cut).unwrap_err().to_string();
        assert!(error.contains("copy it again"), "{error}");
    }
}

/// Movies in fragments declare how long they take to decode, and pictures stored out of order
/// are decoded as much earlier as the first ones are shown.
#[test]
fn whole_movies_in_fragments_are_not_cut_off() {
    let hevc = Clip::new(Encoder::Hevc).option("kvazaar-params", "gop=8,period=16,owf=0");
    for clip in [Clip::new(Encoder::H264), hevc] {
        let name = format!("whole-fragments-{:?}", clip.encoder);
        let clip = Clip {
            fragmented: true,
            first_slide: 72,
            ..clip
        };
        let Some(whole) = clip.write(&name) else {
            continue;
        };
        let all = packets(&whole, 0);
        let last = all.iter().map(|p| p.pts).max().unwrap();
        let desc = crate::probe::probe(&whole, "test".into()).unwrap();
        let last = convert::time(last, desc.streams[0].time_base).unwrap();
        let found = crate::times::stream_times(&whole, 0, None).unwrap();
        assert_eq!(all.len(), 48);
        assert_eq!((found.last, found.cut_off), (last, false), "{name}");
    }
}

/// What a whole MXF file ends with was copied last. Then nothing is missing, however long the
/// file says its pictures are, as a part of a longer recording may.
#[test]
fn an_mxf_file_with_its_end_is_not_cut_off() {
    let clip = Clip {
        container: Container::Mxf,
        ..Clip::new(Encoder::ProRes)
    };
    let Some(file) = clip.write("says-too-much") else {
        return;
    };
    edit(&file, |b| {
        let lengths: Vec<usize> = (0..b.len() - 12)
            .filter(|&i| b[i..i + 12] == [2, 2, 0, 8, 0, 0, 0, 0, 0, 0, 0, 48])
            .collect();
        assert!(lengths.len() > 4, "{lengths:?}");
        for i in lengths {
            b[i + 11] = 96;
        }
    });
    let desc = crate::probe::probe(&file, "test".into()).unwrap();
    assert_eq!(desc.duration, Some(at(96)));
    let times = || crate::times::stream_times(&file, 0, None).unwrap();
    assert_eq!((times().last, times().cut_off), (at(47), false));
    edit(&file, |b| b.truncate(b.len() - 1));
    assert_eq!((times().last, times().cut_off), (at(47), true));
}

/// The last picture is the last whole one, also when the file ends in a keyframe, or in the
/// second picture of all.
#[test]
fn a_file_ends_with_its_last_whole_picture() {
    let clips = [
        (Container::Avi, Encoder::H264),
        (Container::Mov, Encoder::H264),
        (Container::Mov, Encoder::ProRes),
        (Container::Mxf, Encoder::ProRes),
    ];
    for (container, encoder) in clips {
        let clip = Clip {
            container,
            ..Clip::new(encoder)
        };
        let Some(whole) = clip.write(&format!("last-whole-{container:?}")) else {
            continue;
        };
        let bytes = std::fs::read(&*whole).unwrap();
        let all = packets(&whole, 0);
        let extension = whole.extension().unwrap().to_str().unwrap();
        let cut = TempFile::new(&format!("last-whole-part.{extension}"));
        for (i, p) in all.iter().enumerate().skip(1) {
            std::fs::write(&*cut, &bytes[..p.pos + p.size / 2]).unwrap();
            let found = crate::times::stream_times(&cut, 0, None).unwrap();
            let last = at(i as i64 - 1);
            assert_eq!(found.last, last, "{container:?}, {encoder:?}, picture {i}");
        }
    }
}

/// Why these aren't said to be cut off: what is left of them is a whole file, as long as its
/// pictures go. The catalog takes a length the stream declares, or measures it as here.
#[test]
fn half_copied_streams_are_as_long_as_what_is_left() {
    for container in [Container::Matroska, Container::MpegTs] {
        let clip = Clip {
            container,
            frames: 96,
            ..Clip::new(Encoder::H264)
        };
        let Some(whole) = clip.write(&format!("half-stream-{container:?}")) else {
            return;
        };
        let bytes = std::fs::read(&*whole).unwrap();
        let extension = whole.extension().unwrap().to_str().unwrap();
        let cut = TempFile::new(&format!("half-stream-{container:?}-part.{extension}"));
        std::fs::write(&*cut, &bytes[..bytes.len() * 3 / 5]).unwrap();
        let desc = crate::probe::probe(&cut, "test".into()).unwrap();
        assert_eq!(desc.cut_off(), None);
        let stream = &desc.streams[0];
        let start = stream.start.unwrap_or_default();
        let length = match stream.duration {
            Some(length) => length,
            None => {
                let times = crate::times::stream_times(&cut, 0, None).unwrap();
                times.last + at(1) - start
            }
        };
        let there = packets(&cut, 0).iter().map(|p| p.pts).max().unwrap();
        let there = convert::time(there, stream.time_base).unwrap() + at(1) - start;
        assert!(there > at(24) && there < at(72), "{there} of it is there");
        let off = length - there;
        assert!(
            off <= at(1) && -off <= at(1),
            "{container:?}: {length} for {there}"
        );
    }
}

/// Of a recording that starts between two keyframes, nothing can be decoded until the next one,
/// which can be further into the file than FFmpeg looks by itself.
#[test]
fn a_recording_can_start_long_before_its_first_keyframe() {
    let clip = Clip {
        container: Container::Raw,
        ..Clip::new(Encoder::H264)
    };
    let Some(file) = clip.write("starts-late") else {
        return;
    };
    let whole = crate::probe::probe(&file, "test".into()).unwrap();
    let all = packets(&file, 0);
    edit(&file, |bytes| {
        // A picture of 6 MB, nearly all of it filler (NAL unit type 12).
        let mut start = bytes[all[1].pos..all[2].pos].to_vec();
        start.extend([0, 0, 0, 1, 12]);
        start.resize(6 << 20, 0xff);
        start.push(0x80);
        bytes.splice(..all[2].pos, start);
    });
    let late = crate::probe::probe(&file, "test".into()).unwrap();
    let ((_, whole), (_, late)) = (whole.video().unwrap(), late.video().unwrap());
    assert_eq!((late.width, late.height), (whole.width, whole.height));
    assert_eq!(late.pixel, whole.pixel);
}
