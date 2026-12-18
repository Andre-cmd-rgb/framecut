//! Edit previews: what an edit would do, without doing it, cheaply enough for every step of a
//! drag.

mod common;

use std::time::{Duration, Instant};

use common::{Fx, secs};
use fc_core::{ClipId, FrameRate, Rational, Time};
use fc_timeline::{
    Edge, Edit, EditError, Gain, Generator, NewClip, Opacity, Operation, Placement, Project,
    TrackKind, TransitionKind, TransitionSpec,
};
use serde_json::json;

/// A sequence like a real edit on six tracks: `pairs` linked picture and sound pairs on V1 and
/// A1 with grades, a dissolve (and crossfade) on every fourth cut and a dip on every seventh,
/// fades on some clips, titles on V2, solid colors on V3, music on A2 and effects on A3. With
/// 80 pairs it holds 200 clips. Built with plain `apply`, so large ones build quickly.
fn big(pairs: usize) -> (Fx, Vec<ClipId>) {
    let rate = FrameRate::new(24000, 1001);
    let f = |n: usize| rate.time_of_frame(n as i64);
    let mut fx = Fx::new(rate);
    let apply = |fx: &mut Fx, edit: Edit| fx.p.apply(0, edit).unwrap();
    let add = |kind| Edit::AddTrack { kind, index: None };
    let v3 = apply(&mut fx, add(TrackKind::Video)).track.unwrap();
    let a3 = apply(&mut fx, add(TrackKind::Audio)).track.unwrap();
    let (v1, v2, a1, a2, shot, music) = (fx.v1, fx.v2, fx.a1, fx.a2, fx.shot, fx.music);
    let mut pictures = Vec::new();
    for i in 0..pairs {
        let clip = NewClip::new(shot, f(48 + (i * 37) % 600), f(72 + (i % 5) * 12));
        let created = apply(
            &mut fx,
            Edit::Append {
                tracks: vec![v1, a1],
                clip,
            },
        );
        let (picture, sound) = (created.clips[0], created.clips[1]);
        let grade = json!({ "exposure": 0.25, "lift": [0.0, 0.01, 0.02], "lut": "look.cube" });
        apply(
            &mut fx,
            Edit::SetOperations {
                clip: picture,
                operations: vec![Operation::new(1, "color.grade", 2, grade)],
            },
        );
        if i % 9 == 0 {
            let opacity = Opacity::new(0.8).with_fades(f(6), f(6));
            apply(
                &mut fx,
                Edit::SetOpacity {
                    clip: picture,
                    opacity,
                },
            );
            let gain = Gain::new(-3.0).with_fades(f(4), f(4));
            apply(&mut fx, Edit::SetGain { clip: sound, gain });
        }
        pictures.push(picture);
    }
    // Cut `n` is between pictures `n - 1` and `n`.
    for (i, pair) in pictures.windows(2).enumerate() {
        let (n, outgoing) = (i + 1, pair[0]);
        let spec = if n % 4 == 0 {
            TransitionSpec::cross_dissolve(f(12))
        } else if n % 7 == 0 {
            TransitionSpec::new(TransitionKind::DipToBlack, f(8))
        } else {
            continue;
        };
        apply(
            &mut fx,
            Edit::AddTransition {
                clip: outgoing,
                transition: spec,
                with_linked: true,
            },
        );
    }
    let length = fx.seq().track(v1).unwrap().end();
    let place = |fx: &mut Fx, track, generator: Generator, n: usize, of: usize| {
        let at = length.scale(Rational::new(n as i64, of as i64 + 1));
        fx.p.apply(
            0,
            Edit::PlaceGenerator {
                tracks: vec![track],
                placement: Placement::Overwrite(at),
                generator,
                duration: f(96),
            },
        )
        .unwrap();
    };
    let titles = pairs / 5;
    for n in 0..titles {
        let title = Generator::title(1, json!({ "lines": [format!("Title {n}"), "Role"] }));
        place(&mut fx, v2, title, n, titles);
    }
    let others = pairs / 10;
    for n in 0..others {
        place(
            &mut fx,
            v3,
            Generator::solid_color([0.1, 0.1, 0.1]),
            n,
            others,
        );
        for (track, media) in [(a2, music), (a3, shot)] {
            let at = length.scale(Rational::new(n as i64, others as i64 + 1));
            let clip = NewClip::new(media, secs(1), f(120));
            apply(
                &mut fx,
                Edit::Overwrite {
                    tracks: vec![track],
                    at,
                    clip,
                },
            );
        }
    }
    (fx, pictures)
}

fn clip_count(fx: &Fx) -> usize {
    fx.seq().tracks().map(|t| t.clips().len()).sum()
}

/// Typical drag steps on clip `mid`, a few frames each, and one that goes too far.
fn drag_steps(fx: &Fx, mid: ClipId) -> Vec<(&'static str, Edit)> {
    let frames = |n| {
        fx.seq()
            .frame_rate()
            .frame_duration()
            .scale(Rational::from_int(n))
    };
    let end = fx.seq().track(fx.v1).unwrap().end();
    vec![
        (
            "trim",
            Edit::Trim {
                clip: mid,
                edge: Edge::Out,
                delta: frames(-3),
                with_linked: true,
            },
        ),
        (
            "ripple trim out",
            Edit::RippleTrim {
                clip: mid,
                edge: Edge::Out,
                delta: frames(-3),
                with_linked: true,
            },
        ),
        (
            "ripple trim in",
            Edit::RippleTrim {
                clip: mid,
                edge: Edge::In,
                delta: frames(2),
                with_linked: true,
            },
        ),
        (
            "roll",
            Edit::Roll {
                clip: mid,
                delta: frames(2),
                with_linked: true,
            },
        ),
        (
            "slip",
            Edit::Slip {
                clip: mid,
                delta: frames(2),
                with_linked: true,
            },
        ),
        (
            "slide",
            Edit::Slide {
                clip: mid,
                delta: frames(2),
                with_linked: true,
            },
        ),
        (
            "move",
            Edit::Move {
                clip: mid,
                to: end + secs(10),
                track: None,
                with_linked: true,
            },
        ),
        (
            "refused trim",
            Edit::Trim {
                clip: mid,
                edge: Edge::Out,
                delta: secs(100),
                with_linked: true,
            },
        ),
    ]
}

#[test]
fn previews_match_apply_and_change_nothing() {
    let (mut fx, pictures) = big(24);
    fx.p.apply(
        0,
        Edit::RenameTrack {
            track: fx.v1,
            name: Some("Picture".into()),
        },
    )
    .unwrap();
    let mid = pictures[12];
    let mut edits = drag_steps(&fx, mid);
    edits.push((
        "new track",
        Edit::PlaceGeneratorOnNewTrack {
            index: None,
            placement: Placement::Append,
            generator: Generator::title(1, json!({ "text": "New" })),
            duration: secs(2),
        },
    ));
    edits.push((
        "split",
        Edit::Split {
            clip: mid,
            at: fx.clip(mid).timeline_start + secs(1),
            with_linked: true,
        },
    ));
    edits.push((
        "batch",
        Edit::Batch {
            edits: vec![
                Edit::AddTrack {
                    kind: TrackKind::Audio,
                    index: None,
                },
                Edit::RippleDelete {
                    clip: mid,
                    with_linked: true,
                },
            ],
        },
    ));
    edits.push((
        "nothing",
        Edit::Slip {
            clip: mid,
            delta: Time::ZERO,
            with_linked: true,
        },
    ));
    let json = fx.p.to_json().unwrap();
    let labels = (fx.p.undo_label(), fx.p.redo_label());
    let mut refused = 0;
    for (name, edit) in edits {
        let preview = fx.p.preview(0, &edit);
        assert_eq!(fx.p.to_json().unwrap(), json, "{name} changed the project");
        assert_eq!((fx.p.undo_label(), fx.p.redo_label()), labels, "{name}");
        // The same result, created IDs included, as applying it now.
        let mut applied = fx.p.clone();
        let result = applied
            .apply(0, edit)
            .map(|created| (applied.sequence(0).unwrap().clone(), created));
        assert_eq!(preview, result, "{name}");
        refused += usize::from(preview.is_err());
        if let Ok((seq, _)) = &preview {
            common::assert_invariants(seq);
        }
    }
    assert_eq!(refused, 1);
    assert_eq!(
        fx.p.preview(3, &Edit::Batch { edits: vec![] }),
        Err(EditError::NoSuchSequence(3))
    );
}

/// A preview copies only the tracks the edit changes; the others are the project's own.
#[test]
fn previews_share_the_tracks_an_edit_leaves_alone() {
    let (fx, pictures) = big(24);
    let mid = pictures[12];
    let shared = |edit: &Edit| -> Vec<bool> {
        let (seq, _) = fx.p.preview(0, edit).unwrap();
        fx.seq()
            .tracks()
            .zip(seq.tracks())
            .map(|(old, new)| std::ptr::eq(old, new))
            .collect()
    };
    let v1_only = Edit::Slip {
        clip: mid,
        delta: secs(1),
        with_linked: false,
    };
    // Tracks in order: V1 V2 V3 A1 A2 A3.
    let order: Vec<_> = fx.seq().tracks().map(|t| t.id()).collect();
    assert_eq!(order[0], fx.v1);
    assert_eq!(order[3], fx.a1);
    assert_eq!(shared(&v1_only), [false, true, true, true, true, true]);
    let linked = Edit::RippleTrim {
        clip: mid,
        edge: Edge::Out,
        delta: secs(-1),
        with_linked: true,
    };
    assert_eq!(shared(&linked), [false, true, true, false, true, true]);
}

/// Prints how long previews take on a 200-clip, 6-track sequence (and a ten times larger
/// one), against cloning the whole project and applying the edit. Run with
/// `cargo test --release -p fc-timeline --test preview -- --ignored --nocapture`.
#[test]
#[ignore = "timing; run in release with --ignored --nocapture"]
fn preview_timing() {
    for pairs in [80, 800] {
        let (mut fx, pictures) = big(pairs);
        // A project as the app holds it: a full undo history and catalog descriptions for
        // a hundred files.
        let v3 = fx.seq().tracks_of(TrackKind::Video).nth(2).unwrap().id();
        for i in 0..1000 {
            let name = Some(format!("Colors {}", i % 2));
            fx.p.apply(0, Edit::RenameTrack { track: v3, name })
                .unwrap();
        }
        for i in 0..100 {
            let id = fx.p.add_media(format!("shots/B{i:03}.mov"));
            let streams: Vec<_> = (0..4)
                .map(|s| json!({ "index": s, "codec": "hevc", "time_base": [1, 600], "color": { "primaries": "bt2020", "transfer": "arib-std-b67" }, "tags": { "handler": "Core Media Video", "encoder": "HEVC" } }))
                .collect();
            fx.p.media_mut(id).unwrap().metadata =
                json!({ "streams": streams, "duration": [61, 1] });
        }
        let mid = pictures[pairs / 2];
        println!(
            "{} clips on {} tracks, {} undo steps:",
            clip_count(&fx),
            fx.seq().tracks().count(),
            1000
        );
        println!(
            "  {:<22} {:>10} {:>10} {:>16}",
            "edit", "median", "p99", "clone + apply"
        );
        let mut steps = drag_steps(&fx, mid);
        // A rename of V3 copies only pairs / 10 clips and checks the whole sequence.
        let name = Some("Colors".to_owned());
        steps.push(("rename V3 (checks)", Edit::RenameTrack { track: v3, name }));
        for (name, edit) in steps {
            // Dropping the previous preview is part of the cost of the next.
            let (median, p99) = sample(|| {
                std::hint::black_box(fx.p.preview(0, &edit)).ok();
            });
            let (cloned, _) = sample(|| {
                let mut copy = fx.p.clone();
                let result = copy
                    .apply(0, edit.clone())
                    .map(|created| (copy.sequence(0).unwrap().clone(), created));
                std::hint::black_box(result).ok();
            });
            println!("  {name:<22} {median:>7.1} µs {p99:>7.1} µs {cloned:>13.1} µs");
        }
        // And copying the clips of V1, which an edit on it does once.
        let v1 = fx.seq().track(fx.v1).unwrap();
        let (median, p99) = sample(|| drop(std::hint::black_box(v1.clone())));
        println!("  {:<22} {median:>7.1} µs {p99:>7.1} µs", "copy of V1");
    }
}

/// Median and nearest-rank 99th percentile of 400 runs of `f`, in microseconds.
fn sample(mut f: impl FnMut()) -> (f64, f64) {
    let mut runs: Vec<Duration> = (0..400)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .collect();
    runs.sort();
    let micros = |d: Duration| d.as_secs_f64() * 1e6;
    let mid = runs.len() / 2;
    let median = (micros(runs[mid - 1]) + micros(runs[mid])) / 2.0;
    let rank = (99 * runs.len()).div_ceil(100);
    (median, micros(runs[rank - 1]))
}

#[test]
fn the_timing_sample_has_200_clips_on_6_tracks() {
    let (fx, _) = big(80);
    assert_eq!(clip_count(&fx), 200);
    assert_eq!(fx.seq().tracks().count(), 6);
    assert!(
        fx.seq()
            .tracks()
            .map(|t| t.transitions().len())
            .sum::<usize>()
            > 30,
        "dissolves and dips on picture and sound"
    );
    common::assert_invariants(fx.seq());
    let _ = Project::from_json(&fx.p.to_json().unwrap()).unwrap();
}
