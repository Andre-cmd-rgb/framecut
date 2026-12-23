//! Keyframes decoded alone: each is exactly the picture the file shows at its time, and
//! whatever was asked for in between, decoding goes on where it was.

use super::*;
use crate::testutil::*;

fn open(path: &Path, threads: u16) -> FfmpegVideoSession {
    FfmpegVideoSession::open(path, 0, &software(threads)).unwrap()
}

fn rest(s: &mut FfmpegVideoSession) -> Vec<Seen> {
    let mut out = Vec::new();
    while let Some(f) = s.next_frame().unwrap() {
        out.push(seen(&f));
    }
    out
}

/// Clips whose container lists its keyframes, at once or after the first seek.
fn clips() -> Vec<(&'static str, Clip)> {
    let hevc = |params: &str| Clip::new(Encoder::Hevc).option("kvazaar-params", params);
    let open = hevc("gop=8,period=16,owf=0");
    let hidden = |clip: &Clip| Clip {
        hidden: 5,
        ..clip.clone()
    };
    let h264 = Clip::new(Encoder::H264);
    let matroska = Clip {
        container: Container::Matroska,
        ..open.clone()
    };
    vec![
        ("h264-hidden", hidden(&h264)),
        ("h264", h264),
        ("hevc-hidden", hidden(&open)),
        ("hevc", open),
        ("hevc-closed", hevc("gop=8,period=16,owf=0,no-open-gop=1")),
        ("prores", Clip::new(Encoder::ProRes)),
        ("matroska", matroska),
    ]
}

/// The clip, its pictures, and which of them are keyframes.
fn written(name: &str, clip: &Clip) -> Option<(TempFile, Vec<Seen>, Vec<usize>)> {
    let f = clip.write(&format!("keyframes-{name}"))?;
    let mut s = open(&f, 1);
    let tb = s.tb;
    let all = rest(&mut s);
    let keys = packets(&f, 0).into_iter().filter(|p| p.key);
    let times: Vec<Time> = keys.map(|p| convert::time(p.pts, tb).unwrap()).collect();
    let keys = (0..all.len()).filter(|&i| times.contains(&all[i].0));
    let keys: Vec<usize> = keys.collect();
    assert!(keys.len() > 1, "{name}: {times:?}");
    Some((f, all, keys))
}

fn away(a: Time, b: Time) -> Time {
    if a > b { a - b } else { b - a }
}

/// Encoders reorder at most this many pictures here, by which an index may be off.
const REORDERED: i64 = 8;

#[test]
fn a_keyframe_alone_is_the_picture_shown_at_its_time() {
    for (name, clip) in clips() {
        let Some((f, all, keys)) = written(name, &clip) else {
            continue;
        };
        for threads in [1, 4] {
            let mut s = open(&f, threads);
            // The first seek reads Matroska's index, and tells how a container counts time.
            s.seek(all.last().unwrap().0).unwrap();
            s.next_frame().unwrap().unwrap();
            for (i, &(t, ..)) in all.iter().enumerate().rev() {
                let what = format!("{name}, {threads} threads, near picture {i}");
                let around = s.keyframes_around(t).expect(&what);
                let real = |t: Time| keys.iter().map(|&k| away(all[k].0, t)).min().unwrap();
                let found = around.nearest(t).unwrap();
                // Not a hidden one, and off by the pictures reordered at most.
                assert!(real(found) <= at(REORDERED), "{what}: {around:?}");
                assert!(
                    away(found, t) <= real(t) + at(REORDERED),
                    "{what}: {around:?}"
                );
                let counted = s.counters();
                let got = s.keyframe_with(t, &DecodeControl::none()).unwrap();
                let got = seen(&got.unwrap_or_else(|| panic!("{what}: none")));
                assert_eq!(s.counters().frames - counted.frames, 1, "{what}");
                assert!(keys.iter().any(|&k| all[k] == got), "{what}: {got:?}");
                assert!(away(got.0, t) <= real(t) + at(REORDERED), "{what}: {got:?}");
            }
        }
    }
}

/// Before anything was decoded, in the middle, right after a seek and at the end.
#[test]
fn decoding_goes_on_where_it_was() {
    let control = DecodeControl::none();
    for (name, clip) in clips() {
        let Some((f, all, _)) = written(name, &clip) else {
            continue;
        };
        let n = all.len();
        for (i, at) in [0, 1, 11, 12, 17, 30, n - 1, n].into_iter().enumerate() {
            let what = format!("{name}, {at} decoded");
            let mut s = open(&f, 1 + 2 * (i as u16 % 2));
            for want in &all[..at] {
                assert_eq!(&seen(&s.next_frame().unwrap().unwrap()), want, "{what}");
            }
            if at == n {
                assert!(s.next_frame().unwrap().is_none(), "{what}");
            }
            for near in [0, at.min(n - 1), n - 1, n / 2] {
                s.keyframe_with(all[near].0, &control).unwrap();
            }
            assert_eq!(rest(&mut s), all[at..], "{what}");
            if let Some((t, ..)) = all.get(at) {
                s.seek(*t).unwrap();
                s.keyframe_with(all[n / 2].0, &control).unwrap();
                assert_eq!(rest(&mut s), all[at..], "{what}: after a seek");
            }
        }
    }
}

/// Cut short at any point, also inside FFmpeg, nothing changes but the picture not returned.
#[test]
fn a_keyframe_cut_short_changes_nothing() {
    let mut all_cuts = 0;
    for (name, clip) in clips() {
        let Some((f, all, keys)) = written(name, &clip) else {
            continue;
        };
        for at in [0, 7, 30] {
            let mut cuts = 0;
            loop {
                let what = format!("{name}, after {at}, cut at check {}", cuts + 1);
                let mut s = open(&f, 2);
                for _ in 0..at {
                    s.next_frame().unwrap().unwrap();
                }
                s.interrupt.cancel_at.store(cuts + 1, Ordering::Release);
                let control = DecodeControl::current(&Arc::new(AtomicU64::new(0)));
                let near = all[keys[1]].0;
                let whole = |got: Option<VideoFrame>| {
                    // Matroska's index comes with the first seek.
                    let Some(got) = got.map(|f| seen(&f)) else {
                        return assert_eq!(name, "matroska", "{what}");
                    };
                    assert!(keys.iter().any(|&k| all[k] == got), "{what}: {got:?}");
                };
                let cut = match s.keyframe_with(near, &control) {
                    Ok(got) => {
                        whole(got);
                        false
                    }
                    Err(e) => {
                        assert!(e.is_cancelled(), "{what}: {e}");
                        true
                    }
                };
                s.interrupt.cancel_at.store(0, Ordering::Release);
                if cuts % 2 == 0 {
                    whole(s.keyframe_with(near, &DecodeControl::none()).unwrap());
                }
                assert_eq!(rest(&mut s), all[at..], "{what}");
                if !cut {
                    break;
                }
                cuts += 1;
            }
            all_cuts += cuts;
        }
    }
    assert!(all_cuts > 20, "{all_cuts}");
}

/// Seeks, keyframes and pictures one after another in any order and cut short at any point: what
/// comes is always what the file shows there.
#[test]
fn keyframes_between_seeks_cut_short_change_nothing() {
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut below = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let (mut shown, mut cuts) = (0, 0);
    for (name, clip) in clips() {
        let Some((f, all, keys)) = written(name, &clip) else {
            continue;
        };
        for threads in [1, 3] {
            let mut s = open(&f, threads);
            // The picture that comes next.
            let mut next = 0;
            let mut done = Vec::new();
            for _ in 0..100 {
                let (what, to) = (below(4), below(all.len()));
                let cut = if below(2) == 0 { 0 } else { 1 + below(8) };
                done.push((what, to, cut));
                s.interrupt.cancel_at.store(cut as u32, Ordering::Release);
                let control = DecodeControl::current(&Arc::new(AtomicU64::new(0)));
                let near = all[to].0;
                let result = match what {
                    0 => s.seek_with(near, &control).map(|()| next = to),
                    1 => s.keyframe_with(near, &control).map(|got| {
                        let got = got.map(|f| seen(&f));
                        let known = got.iter().all(|g| keys.iter().any(|&k| all[k] == *g));
                        assert!(known, "{name}, {threads} threads, {done:?}: {got:?}");
                    }),
                    _ => s.next_frame_with(&control).map(|got| {
                        let got = got.map(|f| seen(&f));
                        assert_eq!(
                            got.as_ref(),
                            all.get(next),
                            "{name}, {threads} threads, {done:?}"
                        );
                        next = (next + 1).min(all.len());
                        shown += 1;
                    }),
                };
                s.interrupt.cancel_at.store(0, Ordering::Release);
                if let Err(e) = result {
                    assert!(e.is_cancelled(), "{name}, {done:?}: {e}");
                    cuts += 1;
                    if what == 0 {
                        // Whether it had begun isn't told: ask again.
                        s.seek(near).unwrap();
                        next = to;
                    }
                }
            }
        }
    }
    assert!(shown == 0 || (shown > 300 && cuts > 50), "{shown}, {cuts}");
}

/// Containers without an index don't know their keyframes, and a session that reports
/// damage can't leave out what is around one.
#[test]
fn some_sessions_know_no_keyframes() {
    let ts = Clip {
        container: Container::MpegTs,
        ..Clip::new(Encoder::H264)
    };
    let strict = DecodePreferences {
        damage: DamagePolicy::Report,
        ..software(2)
    };
    for (clip, prefs) in [(ts, software(2)), (Clip::new(Encoder::H264), strict)] {
        let Some(f) = clip.write("no-keyframes") else {
            continue;
        };
        let all = rest(&mut open(&f, 1));
        let mut s = FfmpegVideoSession::open(&f, 0, &prefs).unwrap();
        for seek in [false, true] {
            if seek {
                s.seek(all[20].0).unwrap();
            }
            assert_eq!(s.keyframes_around(all[20].0), None);
            let got = s.keyframe_with(all[20].0, &DecodeControl::none()).unwrap();
            assert!(got.is_none());
        }
        assert_eq!(rest(&mut s), all[20..]);
    }
}

/// A damaged keyframe isn't shown as something it isn't, and doesn't stop the session.
#[test]
fn a_damaged_keyframe_is_none() {
    for encoder in [Encoder::H264, Encoder::Hevc] {
        let clip = Clip::new(encoder).option("kvazaar-params", "gop=8,period=16,owf=0");
        let Some((f, all, keys)) = written("damaged", &clip) else {
            continue;
        };
        let key = all[keys[1]].0;
        let mut index = packets(&f, 0).into_iter().filter(|p| p.key);
        let packet = index.nth(1).unwrap();
        edit(&f, |b| b[packet.pos + 4..packet.pos + packet.size].fill(0));
        let mut s = open(&f, 2);
        let mut near = |t| s.keyframe_with(t, &DecodeControl::none()).unwrap();
        // How the container counts time is known from another one.
        near(all[keys[2]].0).unwrap();
        assert!(near(key).is_none(), "{encoder:?}");
        assert_eq!(seen(&s.next_frame().unwrap().unwrap()), all[0]);
        let first = s.keyframe_with(all[0].0, &DecodeControl::none()).unwrap();
        assert_eq!(first.map(|f| seen(&f)), Some(all[0].clone()), "{encoder:?}");
    }
}

/// A decoder that goes on with another file knows that file's keyframes, and only those.
#[test]
fn another_file_has_its_own_keyframes() {
    let long = Clip {
        gop: 24,
        ..Clip::new(Encoder::H264)
    };
    let (Some((a, all_a, _)), Some((b, all_b, keys_b))) = (
        written("switch-a", &Clip::new(Encoder::H264)),
        written("switch-b", &Clip { hidden: 5, ..long }),
    ) else {
        return;
    };
    let mut s = open(&a, 2);
    s.keyframe_with(all_a[12].0, &DecodeControl::none())
        .unwrap()
        .unwrap();
    assert!(s.switch_source(&b, 0).unwrap());
    let last = all_b.last().unwrap().0;
    let got = s.keyframe_with(last, &DecodeControl::none()).unwrap();
    let want = &all_b[*keys_b.last().unwrap()];
    assert_eq!(got.map(|f| seen(&f)).as_ref(), Some(want));
    assert_eq!(rest(&mut s), all_b);
}
