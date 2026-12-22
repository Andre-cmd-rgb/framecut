//! Seeking, and cancelling at any point, on clips from this crate's encoders: whatever was
//! cut short, the pictures returned are exactly the ones a session left alone returns.

use super::*;
use crate::testutil::*;

fn open(path: &Path, threads: u16) -> FfmpegVideoSession {
    FfmpegVideoSession::open(path, 0, &software(threads)).unwrap()
}

fn rest(s: &mut FfmpegVideoSession) -> Vec<Time> {
    let mut pts = Vec::new();
    while let Some(f) = s.next_frame().unwrap() {
        pts.push(f.pts);
    }
    pts
}

fn clips() -> Vec<(&'static str, Clip)> {
    let hevc = Clip::new(Encoder::Hevc).option("kvazaar-params", "gop=8,period=16,owf=0");
    let inside = |container| Clip {
        container,
        ..hevc.clone()
    };
    let (matroska, mpeg_ts) = (inside(Container::Matroska), inside(Container::MpegTs));
    vec![
        ("h264", Clip::new(Encoder::H264)),
        ("hevc", hevc),
        ("prores", Clip::new(Encoder::ProRes)),
        ("matroska", matroska),
        ("mpeg-ts", mpeg_ts),
    ]
}

/// A control that is cancelled at the `n`th check FFmpeg's I/O makes.
fn cancelled_in_io(s: &FfmpegVideoSession, n: u32) -> DecodeControl {
    s.interrupt.cancel_at.store(n, Ordering::Release);
    DecodeControl::current(&Arc::new(AtomicU64::new(0)))
}

/// Pictures shown before a keyframe can need the group before it (open groups, as cameras
/// write them): the keyframe before them in the file is not where decoding starts.
#[test]
fn seeks_find_every_picture() {
    for (name, clip) in clips() {
        for hidden in [0, 5] {
            if hidden > 0 && clip.container != Container::Mov {
                continue;
            }
            let clip = Clip {
                hidden,
                ..clip.clone()
            };
            let Some(f) = clip.write(&format!("seeks-{name}-{hidden}")) else {
                continue;
            };
            let mut s = open(&f, 2);
            let reference = rest(&mut s);
            for (i, &t) in reference.iter().enumerate().rev() {
                let what = format!("{name}, {hidden} hidden, picture {i}");
                s.seek(t).unwrap();
                // Decoders may show pictures without the ones they were made from, so they
                // must not get that far.
                let landing = s.seek.as_ref().and_then(|s| s.landing).unwrap();
                assert!(landing.pts.unwrap() <= t, "{what}: {landing:?}");
                assert_eq!(s.next_frame().unwrap().map(|f| f.pts), Some(t), "{what}");
                let next = reference.get(i + 1).copied();
                assert_eq!(s.next_frame().unwrap().map(|f| f.pts), next, "{what}");
                // Between two pictures the earlier one is on screen.
                s.seek(t + Time::from_seconds(Rational::new(1, 100)))
                    .unwrap();
                assert_eq!(s.next_frame().unwrap().map(|f| f.pts), Some(t), "{what}");
            }
            // Before the first picture there is only the first.
            s.seek(Time::from_secs_int(-1)).unwrap();
            assert_eq!(rest(&mut s), reference, "{name}: from before the start");
        }
    }
}

/// FFmpeg doesn't always say that it was interrupted: a read cut short can come back as a
/// packet with half its data, as the end of the file or as invalid data, and a file can open
/// with half its header.
#[test]
fn interruptions_inside_ffmpeg_change_nothing() {
    for (name, clip) in clips() {
        for fast_start in [true, false] {
            let clip = Clip {
                fast_start,
                ..clip.clone()
            };
            let Some(f) = clip.write(&format!("io-{name}-{fast_start}")) else {
                continue;
            };
            let reference = rest(&mut open(&f, 2));
            for n in (1..12).chain([17, 26, 39]) {
                let what = format!("{name}, fast start {fast_start}, every {n} checks");
                // Reading in order, interrupted again and again.
                let mut s = open(&f, 2);
                let (mut got, mut cuts) = (Vec::new(), 0);
                loop {
                    // Later and later, so it gets somewhere.
                    let control = cancelled_in_io(&s, n + cuts / 3);
                    match s.next_frame_with(&control) {
                        Ok(Some(f)) => got.push(f.pts),
                        Ok(None) => break,
                        Err(e) => {
                            assert!(e.is_cancelled(), "{what}: {e}");
                            cuts += 1;
                        }
                    }
                }
                assert_eq!(got, reference, "{what}");
                // A seek, the preroll and what follows.
                let k = 9 + n as usize % 30;
                let mut cuts = 0;
                s.interrupt.cancel_at.store(0, Ordering::Release);
                s.lose_place();
                while let Err(e) = {
                    let control = cancelled_in_io(&s, 1 + cuts);
                    s.seek_with(reference[k], &control)
                } {
                    assert!(e.is_cancelled(), "{what}: {e}");
                    cuts += 1;
                }
                s.interrupt.cancel_at.store(0, Ordering::Release);
                assert_eq!(rest(&mut s), reference[k..], "{what}: from {k}");
            }
        }
    }
}

/// Two pictures at one time are two pictures, also when the place is found again between
/// them; a seek there shows the second.
#[test]
fn pictures_of_the_same_time_are_all_returned() {
    // MOV seeks land on the first of two keyframes shown at one time, Matroska's on the last.
    for (encoder, container) in [
        (Encoder::ProRes, Container::Mov),
        (Encoder::H264, Container::Mov),
        (Encoder::ProRes, Container::Matroska),
    ] {
        let clip = Clip {
            container,
            // The last two are a keyframe and the picture before one (every 12th is).
            same_time: vec![3, 8, 9, 24, 35],
            ..Clip::new(encoder)
        };
        let Some(f) = clip.write(&format!("same-{encoder:?}-{container:?}")) else {
            continue;
        };
        let reference = rest(&mut open(&f, 2));
        assert_eq!(reference.len(), 48);
        assert_eq!(reference.windows(2).filter(|w| w[0] == w[1]).count(), 4);
        for at in 0..reference.len() {
            let mut s = open(&f, 2);
            let mut got = Vec::new();
            for _ in 0..at {
                got.push(s.next_frame().unwrap().unwrap().pts);
            }
            s.lose_place();
            got.extend(rest(&mut s));
            assert_eq!(
                got, reference,
                "{encoder:?} in {container:?}: found again after {at}"
            );
            // And after a seek.
            let t = reference[at];
            let last = reference.iter().rposition(|&r| r == t).unwrap();
            s.seek(t).unwrap();
            assert_eq!(s.next_frame().unwrap().map(|f| f.pts), Some(t));
            s.lose_place();
            assert_eq!(
                rest(&mut s),
                reference[last + 1..],
                "{encoder:?} in {container:?}: after {at}"
            );
        }
    }
}

/// A seek cut short before anything was decoded goes on toward an earlier target only if
/// that is known to be ahead still.
#[test]
fn a_seek_cut_short_turns_back_exactly() {
    for (name, clip) in clips() {
        let clip = Clip { gop: 3, ..clip };
        let Some(f) = clip.write(&format!("back-{name}")) else {
            continue;
        };
        let reference = rest(&mut open(&f, 2));
        for (from, to) in [(46, 1), (46, 44), (46, 20), (20, 18), (20, 40)] {
            for cut in 0..6 {
                let mut s = open(&f, 2);
                s.seek(reference[from]).unwrap();
                if cut > 0 {
                    let generation = Arc::new(AtomicU64::new(0));
                    s.cancel_after = Some((cut, Arc::clone(&generation)));
                    let control = DecodeControl::current(&generation);
                    if let Err(e) = s.next_frame_with(&control) {
                        assert!(e.is_cancelled(), "{e}");
                    }
                    s.cancel_after = None;
                }
                s.seek(reference[to]).unwrap();
                let what = format!("{name}: {from} -> {to}, cut after {cut}");
                assert_eq!(rest(&mut s), reference[to..], "{what}");
            }
        }
    }
}

/// The file is out of reach for a moment (a network drive) just when it has to be opened
/// again: that is an error, and reading goes on exactly where it was once the file is back.
#[test]
fn a_file_that_comes_back_goes_on_where_it_was() {
    let Some(f) = Clip::new(Encoder::H264).write("away") else {
        return;
    };
    let away = f.with_extension("away");
    let reference = rest(&mut open(&f, 2));
    for seek in [false, true] {
        let mut s = open(&f, 2);
        let next = if seek {
            s.seek(reference[30]).unwrap();
            30
        } else {
            for _ in 0..17 {
                s.next_frame().unwrap().unwrap();
            }
            17
        };
        s.lose_place();
        std::fs::rename(&*f, &away).unwrap();
        for _ in 0..2 {
            let e = s.next_frame().unwrap_err();
            assert!(matches!(e, MediaError::NotFound(_)), "{e}");
        }
        std::fs::rename(&away, &*f).unwrap();
        assert_eq!(rest(&mut s), reference[next..], "seek {seek}");
    }
}

/// Another file took the place of the one being read.
#[test]
fn a_file_replaced_meanwhile_is_an_error() {
    let Some(a) = Clip::new(Encoder::H264).write("replaced") else {
        return;
    };
    let Some(b) = Clip::new(Encoder::ProRes).write("replacement") else {
        return;
    };
    let mut s = open(&a, 2);
    s.next_frame().unwrap().unwrap();
    std::fs::copy(&*b, &*a).unwrap();
    s.lose_place();
    for _ in 0..2 {
        let e = s.next_frame().unwrap_err();
        assert!(e.to_string().contains("changed"), "{e}");
    }
}

/// Nothing at or after the keyframe before the target decodes: the picture on screen there
/// is the last one before the damage.
#[test]
fn a_seek_into_damage_shows_the_last_picture_before_it() {
    let Some(f) = Clip::new(Encoder::H264).write("into-damage") else {
        return;
    };
    let reference = rest(&mut open(&f, 2));
    let index = packets(&f, 0);
    edit(&f, |b| {
        for p in &index[36..] {
            b[p.pos..p.pos + p.size].fill(0);
        }
    });
    let mut s = open(&f, 2);
    s.seek(reference[40]).unwrap();
    assert_eq!(s.next_frame().unwrap().map(|f| f.pts), Some(reference[35]));
    assert!(s.next_frame().unwrap().is_none());
}

/// A session whose decoder was opened with a device that then doesn't take the stream: its
/// frames come out in software, as they do when a GPU lacks the profile. (No real device: the
/// decoder never sees it.)
pub(super) fn turned_down(
    path: &Path,
    hardware: HardwarePreference,
) -> (FfmpegVideoSession, DeviceKey) {
    static DEVICES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let mut s = open(path, 2);
    let kind = HwDeviceKind::PREFERENCE[0];
    let key = DeviceKey {
        kind,
        native: DEVICES.fetch_add(1, Ordering::Relaxed),
    };
    s.decoder.hw = Some(HwDevice {
        kind,
        key,
        buf: ptr::null_mut(),
    });
    // SAFETY: parameters of a stream of an open input.
    s.decoder.format = s
        .input
        .stream(0)
        .map(|st| FormatKey::of(unsafe { &*st.parameters().as_ptr() }));
    s.prefs.hardware = hardware;
    (s, key)
}

#[test]
fn a_rejection_is_found_once_and_loses_nothing() {
    let Some(f) = Clip::new(Encoder::H264).write("rejected") else {
        return;
    };
    let reference = rest(&mut open(&f, 2));
    for seek in [None, Some(0), Some(30)] {
        for n in 0..30 {
            let (mut s, key) = turned_down(&f, HardwarePreference::Prefer);
            let format = s.decoder.format.unwrap();
            let from = seek.unwrap_or(0);
            if let Some(k) = seek {
                s.seek(reference[k]).unwrap();
            }
            if n > 0 {
                // From the opening of the file on, so before the first picture too.
                s.lose_place();
            }
            let mut got = Vec::new();
            let (mut cuts, mut early) = (0, 0);
            loop {
                // Without a cancellation first, then at every point of the way.
                let control = match n {
                    0 => DecodeControl::none(),
                    _ => cancelled_in_io(&s, n + cuts / 2),
                };
                match s.next_frame_with(&control) {
                    Ok(Some(f)) => got.push(f.pts),
                    Ok(None) => break,
                    Err(e) => {
                        assert!(e.is_cancelled(), "{e}");
                        cuts += 1;
                        // Only a picture says that the device turned the stream down.
                        if s.counters().frames == 0 {
                            early += 1;
                            assert!(!hw::was_rejected(key, format), "after a cancellation");
                        }
                    }
                }
            }
            assert_eq!(got, reference[from..], "seek {seek:?}, cut at {n}");
            assert!(early > 0 || n != 1, "cancelled before a picture");
            assert!(hw::was_rejected(key, format));
            assert!(matches!(s.info().path, DecodePath::Software { .. }));
            assert!(s.info().fallback_reason.is_some());
        }
    }
}

#[test]
fn a_required_device_that_rejects_never_gives_software_frames() {
    let Some(f) = Clip::new(Encoder::H264).write("required") else {
        return;
    };
    let (mut s, _) = turned_down(&f, HardwarePreference::Require);
    for i in 0..3 {
        if i == 2 {
            s.seek(at(20)).unwrap();
        }
        let e = s.next_frame().unwrap_err();
        assert!(matches!(e, MediaError::PathUnavailable { .. }), "{e}");
    }
}

/// A header read in two parts, split between two boxes: interrupted there, FFmpeg takes the
/// file for one with an empty table of samples, and opens it.
#[test]
fn a_file_opened_with_half_its_header_is_opened_again() {
    let clip = Clip {
        fast_start: false,
        ..Clip::new(Encoder::H264)
    };
    let Some(f) = clip.write("half-header") else {
        return;
    };
    // FFmpeg reads this many bytes at a time.
    push_box(&f, b"stsz", 32 << 10);
    let reference = rest(&mut open(&f, 2));
    assert_eq!(reference.len(), 48);
    for n in 1..12 {
        let mut s = open(&f, 2);
        for _ in 0..20 {
            s.next_frame().unwrap().unwrap();
        }
        s.lose_place();
        let control = cancelled_in_io(&s, n);
        let mut got = Vec::new();
        match s.next_frame_with(&control) {
            Ok(f) => got.extend(f.map(|f| f.pts)),
            Err(e) => assert!(e.is_cancelled(), "check {n}: {e}"),
        }
        got.extend(rest(&mut s));
        assert_eq!(got, reference[20..], "check {n}");
    }
}

/// The disk fails under a read. FFmpeg returns what it has, down to nothing, as if the file
/// ended there; it must not pass for the end.
#[test]
fn a_failing_disk_is_not_the_end() {
    let Some(f) = Clip::new(Encoder::H264).write("disk") else {
        return;
    };
    let reference = rest(&mut open(&f, 2));
    let mut s = open(&f, 2);
    for _ in 0..20 {
        s.next_frame().unwrap().unwrap();
    }
    // SAFETY: the I/O context of an open input, as a failed read leaves it.
    unsafe { (*(*s.input.as_mut_ptr()).pb).error = ffi::AVERROR(5) };
    let e = s.next_frame().unwrap_err();
    assert!(!e.is_cancelled() && !e.is_damage(), "{e}");
    assert_eq!(
        rest(&mut s),
        reference[20..],
        "goes on when the disk is back"
    );
}

/// A container may land a seek on the last of two keyframes shown at one time.
#[test]
fn frames_of_one_time_are_counted_from_before_the_first() {
    let place = Place {
        pts: at(8),
        passed: 1,
    };
    assert!(Goal::After(place).is_late(at(8)));
    assert!(!Goal::After(place).is_late(at(7)));
    assert!(!Goal::At(at(8)).is_late(at(8)));
    assert!(Goal::At(at(8)).is_late(at(9)));
}

#[test]
fn a_seek_turns_back_only_as_far_as_it_landed() {
    let Some(f) = Clip::new(Encoder::H264).write("turns-back") else {
        return;
    };
    let mut s = open(&f, 1);
    s.start_seek(Goal::At(at(44)));
    s.restore(&DecodeControl::none()).unwrap();
    // At the keyframe before, picture 36, with nothing decoded: what is ahead starts there.
    assert!(!s.go_on_toward(at(35)));
    assert!(s.go_on_toward(at(36)));
    assert_eq!(s.next_frame().unwrap().unwrap().pts, at(36));
}
