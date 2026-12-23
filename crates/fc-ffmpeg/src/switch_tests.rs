//! One decoder for several files: after a switch, pictures and their colors must be exactly
//! what a session opened on that file returns, whatever was decoded before.

use super::*;
use crate::testutil::*;
use fc_media::{
    ChromaSubsampling, ColorPrimaries, ColorTags, MatrixCoefficients, TransferCharacteristic,
};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

const REC601: ColorTags = ColorTags {
    matrix: MatrixCoefficients::Bt601,
    primaries: ColorPrimaries::Bt601,
    transfer: TransferCharacteristic::Srgb,
    range: fc_media::ColorRange::Full,
};

fn open(path: &Path, threads: u16) -> FfmpegVideoSession {
    FfmpegVideoSession::open(path, 0, &software(threads)).unwrap()
}

/// Time, color and a hash of the visible samples.
type Seen = (Time, ColorTags, u64);

fn seen(f: &VideoFrame) -> Seen {
    let FrameData::Cpu(planes) = &f.data else {
        panic!("not a software frame");
    };
    let bytes = if f.layout.bit_depth > 8 { 2 } else { 1 };
    let mut hash = DefaultHasher::new();
    for i in 0..planes.plane_count() {
        let half = i > 0 && f.layout.chroma != ChromaSubsampling::Cs444;
        let w = f.width as usize * bytes / if half { 2 } else { 1 };
        let mut rows = 0;
        for row in planes.plane(i).chunks_exact(planes.stride(i).max(1)) {
            row[..w].hash(&mut hash);
            rows += 1;
        }
        assert!(rows > 0, "plane {i} is empty");
    }
    (f.pts, f.color.clone(), hash.finish())
}

fn rest(s: &mut FfmpegVideoSession) -> Vec<Seen> {
    let mut out = Vec::new();
    while let Some(f) = s.next_frame().unwrap() {
        out.push(seen(&f));
    }
    out
}

/// Clips of one codec that differ in what the stream and the container say about color.
fn colored(encoder: Encoder) -> Vec<(&'static str, TempFile, Vec<Seen>)> {
    let unknown = ColorTags::UNKNOWN;
    let mut out = Vec::new();
    for (name, stream, container) in [
        ("untagged", &unknown, &unknown),
        ("tagged", &REC709, &REC709),
        ("stream-only", &REC709, &unknown),
        ("container-only", &unknown, &REC709),
        ("at-odds", &REC601, &REC709),
        ("other-container", &unknown, &REC601),
        ("other", &REC601, &REC601),
    ] {
        let clip = Clip {
            frames: 16,
            color: stream.clone(),
            container_color: Some(container.clone()),
            ..Clip::new(encoder)
        };
        if let Some(f) = clip.write(&format!("switch-{encoder:?}-{name}")) {
            let fresh = rest(&mut open(&f, 1));
            assert_eq!(fresh.len(), 16);
            out.push((name, f, fresh));
        }
    }
    out
}

#[test]
fn pictures_never_take_the_last_clips_colors() {
    for encoder in [Encoder::H264, Encoder::Hevc, Encoder::ProRes] {
        let clips = colored(encoder);
        for (from, a, old) in &clips {
            for (to, b, fresh) in &clips {
                for (threads, before, sent) in [
                    (1, 0, false),
                    (3, 0, true),
                    (1, 1, false),
                    (3, 1, false),
                    (3, 16, false),
                ] {
                    let what = format!("{encoder:?}, {threads} threads: {before} of {from}, {to}");
                    let mut s = open(a, threads);
                    if sent {
                        // A decoding thread knows more than the session.
                        s.read(&DecodeControl::none()).unwrap();
                        s.send(&mut 0).unwrap();
                    }
                    for _ in 0..before {
                        s.next_frame().unwrap().unwrap();
                    }
                    let switched = s.switch_source(b, 0).unwrap();
                    // The common cases must keep their decoder: clips of one camera, and
                    // codecs that always say what their colors are. (Full range is another
                    // pixel format.)
                    let same_range = old[0].1.range == fresh[0].1.range;
                    if from == to || encoder != Encoder::H264 && same_range {
                        assert!(switched, "{what}: not switched");
                    }
                    if switched {
                        s.seek(Time::ZERO).unwrap();
                        assert_eq!(rest(&mut s), *fresh, "{what}");
                    }
                }
            }
        }
    }
}

/// Clips of one codec and size whose parameter sets differ, or aren't stored alike.
#[test]
fn every_source_is_decoded_with_its_own_parameter_sets() {
    let in_stream = |clip: Clip| Clip {
        container: Container::MpegTs,
        ..clip
    };
    let h264 = |coder| Clip {
        frames: 16,
        ..Clip::new(Encoder::H264).option("coder", coder)
    };
    let hevc = |params| Clip {
        frames: 16,
        ..Clip::new(Encoder::Hevc).option("kvazaar-params", params)
    };
    let sets = [
        vec![h264("cabac"), h264("cavlc"), in_stream(h264("cavlc"))],
        vec![
            hevc("gop=0,signhide=1"),
            hevc("gop=0,signhide=0"),
            in_stream(hevc("gop=0,signhide=0")),
        ],
    ];
    for clips in sets {
        let files: Vec<_> = clips
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let f = c.write(&format!("sets-{:?}-{i}", c.encoder))?;
                let fresh = rest(&mut open(&f, 1));
                Some((f, fresh))
            })
            .collect();
        let n = files.len();
        let mut switches = 0;
        for (order, pass) in (0..n * n * n).flat_map(|o| [(o, false), (o, true)]) {
            let order = [order % n, order / n % n, order / n / n];
            let mut s = open(&files[order[0]].0, 2);
            for (at, &i) in order.iter().enumerate() {
                let (file, fresh) = &files[i];
                if at > 0 {
                    if !s.switch_source(file, 0).unwrap() {
                        break;
                    }
                    switches += 1;
                    if at == 1 && pass {
                        // Switched away again before its parameter sets were used.
                        continue;
                    }
                }
                s.seek(Time::ZERO).unwrap();
                assert_eq!(
                    rest(&mut s),
                    *fresh,
                    "{:?}, {order:?}, {at}, {pass}",
                    clips[i].encoder
                );
            }
        }
        assert!(n == 0 || switches >= 2 * n, "{switches} switches");
    }
}

/// A file whose parameter sets change half way, as recorders that join takes write them. The
/// demuxer sends the new ones when it crosses the change, and only then.
#[test]
fn parameter_sets_that_change_inside_a_file_are_kept_track_of() {
    let clip = |hide: &str| {
        let params = format!("gop=0,period=4,signhide={hide}");
        let clip = Clip {
            frames: 16,
            ..Clip::new(Encoder::Hevc).option("kvazaar-params", &params)
        };
        clip.write(&format!("part-{hide}"))
    };
    let (Some(a), Some(b)) = (clip("1"), clip("0")) else {
        return;
    };
    let joined = join(&[&a, &b], "joined");
    let hashes = |seen: &[Seen]| seen.iter().map(|s| s.2).collect::<Vec<_>>();
    let (first, second) = (rest(&mut open(&a, 1)), rest(&mut open(&b, 1)));
    let all = rest(&mut open(&joined, 2));
    assert_eq!(
        hashes(&all),
        hashes(&[first.clone(), second.clone()].concat())
    );

    for at in 0..all.len() {
        let mut s = open(&joined, 2);
        s.seek(all[at].0).unwrap();
        assert_eq!(seen(&s.next_frame().unwrap().unwrap()), all[at], "{at}");
        s.lose_place();
        assert_eq!(rest(&mut s), all[at + 1..], "reopened after picture {at}");
        s.lose_place();
        // (The first packet of all has parameter sets in it besides.)
        s.seek(all[4].0).unwrap();
        assert_eq!(rest(&mut s), all[4..], "reopened at the end");

        for (file, fresh) in [(&a, &first), (&b, &second)] {
            let mut s = open(&joined, 2);
            s.seek(all[at].0).unwrap();
            s.next_frame().unwrap().unwrap();
            assert!(s.switch_source(file, 0).unwrap(), "{at}");
            s.seek(Time::ZERO).unwrap();
            assert_eq!(rest(&mut s), *fresh, "switched after picture {at}");
        }

        let (mut s, _) = super::cancel_tests::turned_down(&joined, HardwarePreference::Prefer);
        s.seek(all[at].0).unwrap();
        assert_eq!(rest(&mut s), all[at..], "turned down at picture {at}");
    }
}

/// The hardware may take one clip of a format and turn down the next.
#[test]
fn a_rejection_after_a_switch_is_noticed() {
    let (Some(a), Some(b)) = (
        Clip::new(Encoder::ProRes).write("accepted"),
        Clip::new(Encoder::ProRes).write("turned-down"),
    ) else {
        return;
    };
    for (hardware, falls_back) in [
        (HardwarePreference::Prefer, true),
        (HardwarePreference::Require, false),
    ] {
        let fresh = rest(&mut open(&b, 1));
        let (mut s, _) = super::cancel_tests::turned_down(&a, hardware);
        // As if pictures of the first clip had come from the device.
        s.verified = true;
        assert!(s.switch_source(&b, 0).unwrap());
        s.seek(Time::ZERO).unwrap();
        if falls_back {
            assert_eq!(rest(&mut s), fresh);
            assert!(matches!(s.info().path, DecodePath::Software { .. }));
        } else {
            let e = s.next_frame().unwrap_err();
            assert!(matches!(e, MediaError::PathUnavailable { .. }), "{e}");
        }
    }
}

#[test]
fn a_decoder_is_not_reused_for_streams_it_could_not_be_told_about() {
    let Some(f) = Clip::new(Encoder::H264).write("told") else {
        return;
    };
    let s = open(&f, 1);
    let params = s.input.stream(0).unwrap().parameters();
    // SAFETY: copies of live parameters whose pointers are only read, while they live.
    let own = || unsafe { ptr::read(params.as_ptr()) };
    let color = s.container_color;
    assert!(s.takes(&own(), color));
    let mut reordered = own();
    reordered.video_delay = 2;
    assert!(!s.takes(&reordered, color), "pictures out of order");
    let mut bare = own();
    bare.extradata_size = 0;
    assert!(
        !s.takes(&bare, color),
        "no parameter sets to replace the old ones"
    );
    let mut other = own();
    other.extradata_size -= 1;
    other.codec_id = ffi::AVCodecID::AV_CODEC_ID_MPEG4;
    assert!(!s.takes(&other, color), "a decoder that takes no new ones");
}
