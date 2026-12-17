//! Property-style test: random edits keep the invariants, refused edits change nothing, and
//! undo and redo walk back and forth through exactly the same states.

mod common;

use std::collections::HashSet;

use common::{Fx, assert_invariants, t};
use fc_core::{ClipId, FrameRate, Rational, Time, TrackId};
use fc_timeline::{Edge, Edit, NewClip, Operation, Project, Sequence, TrackFlags, TrackKind};
use serde_json::json;

/// xorshift64*: deterministic, no dependencies.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        (!items.is_empty()).then(|| items[self.below(items.len() as u64) as usize])
    }

    /// A time on the 24 fps grid, sometimes on a 1/60 grid, sometimes negative.
    fn time(&mut self, max_seconds: i64) -> Time {
        let den = if self.chance(80) { 24 } else { 60 };
        let n = self.below((max_seconds * den) as u64) as i64;
        let sign = if self.chance(3) { -1 } else { 1 };
        t(sign * n, den)
    }

    fn delta(&mut self) -> Time {
        let n = self.below(97) as i64 - 48;
        t(n, 24)
    }

    fn speed(&mut self) -> Rational {
        *[
            Rational::ONE,
            Rational::new(2, 5),
            Rational::from_int(2),
            Rational::new(1001, 1000),
            Rational::ZERO,
        ]
        .get(self.below(5) as usize)
        .unwrap()
    }
}

const EVERY_EDIT: [&str; 16] = [
    "Edits",
    "Append",
    "Insert",
    "Overwrite",
    "Split",
    "Trim",
    "Delete",
    "Ripple delete",
    "Move",
    "Change speed",
    "Add track",
    "Remove track",
    "Track settings",
    "Link",
    "Unlink",
    "Change effects",
];

fn clips(seq: &Sequence) -> Vec<ClipId> {
    seq.tracks().flat_map(|t| t.clips()).map(|c| c.id).collect()
}

fn tracks(seq: &Sequence) -> Vec<TrackId> {
    seq.tracks().map(|t| t.id()).collect()
}

/// A single edit, or sometimes a batch of a few (all chosen from the current state, so later
/// steps may name clips an earlier one removed).
fn random_edit(rng: &mut Rng, fx: &Fx) -> Edit {
    if rng.chance(12) {
        let n = 1 + rng.below(3);
        Edit::Batch {
            edits: (0..n).map(|_| random_single_edit(rng, fx)).collect(),
        }
    } else {
        random_single_edit(rng, fx)
    }
}

fn random_single_edit(rng: &mut Rng, fx: &Fx) -> Edit {
    let seq = fx.seq();
    let all_clips = clips(seq);
    let all_tracks = tracks(seq);
    let clip = rng.pick(&all_clips).unwrap_or(ClipId(0));
    let track = rng.pick(&all_tracks).unwrap_or(TrackId(0));
    let new_clip = || NewClip::new(fx.shot, Time::ZERO, Time::ZERO);
    let mut new = new_clip();
    new.source_in = rng.time(50);
    new.duration = rng.time(6);
    new.speed = if rng.chance(80) {
        Rational::ONE
    } else {
        rng.speed()
    };
    if rng.chance(10) {
        new.media = fx.music;
    }
    let targets = match rng.below(3) {
        0 => vec![track],
        1 => {
            let video = seq
                .tracks_of(TrackKind::Video)
                .map(|t| t.id())
                .collect::<Vec<_>>();
            let audio = seq
                .tracks_of(TrackKind::Audio)
                .map(|t| t.id())
                .collect::<Vec<_>>();
            [rng.pick(&video), rng.pick(&audio)]
                .into_iter()
                .flatten()
                .collect()
        }
        _ => vec![track, track],
    };
    let with_linked = rng.chance(80);
    match rng.below(17) {
        0 | 1 => Edit::Append {
            tracks: targets,
            clip: new,
        },
        2 | 3 => Edit::Insert {
            tracks: targets,
            at: rng.time(30),
            clip: new,
        },
        4 => Edit::Overwrite {
            tracks: targets,
            at: rng.time(30),
            clip: new,
        },
        5 => Edit::Split {
            clip,
            at: rng.time(30),
            with_linked,
        },
        6 => {
            let edge = if rng.chance(50) { Edge::In } else { Edge::Out };
            Edit::Trim {
                clip,
                edge,
                delta: rng.delta(),
                with_linked,
            }
        }
        7 => Edit::Delete {
            clips: vec![clip],
            with_linked,
        },
        8 => Edit::RippleDelete { clip, with_linked },
        9 => Edit::Move {
            clip,
            to: rng.time(30),
            track: rng.chance(30).then_some(track),
            with_linked,
        },
        10 => Edit::SetSpeed {
            clip,
            speed: rng.speed(),
            ripple: rng.chance(50),
            with_linked,
        },
        11 => {
            let kind = if rng.chance(50) {
                TrackKind::Video
            } else {
                TrackKind::Audio
            };
            Edit::AddTrack {
                kind,
                index: rng.chance(50).then(|| rng.below(4) as usize),
            }
        }
        12 if all_tracks.len() > 3 => Edit::RemoveTrack { track },
        13 => {
            let flags = TrackFlags {
                muted: rng.chance(20),
                solo: rng.chance(10),
                locked: rng.chance(15),
            };
            Edit::SetTrackFlags { track, flags }
        }
        14 => Edit::Link {
            clips: (0..2).filter_map(|_| rng.pick(&all_clips)).collect(),
        },
        15 => {
            let ops = (0..rng.below(3))
                .map(|_| Operation::new(rng.below(3), "color.grade", 1, json!(rng.below(9))));
            Edit::SetOperations {
                clip,
                operations: ops.collect(),
            }
        }
        _ => Edit::Unlink { clips: vec![clip] },
    }
}

/// Every layer `at` reports matches the clip's own mapping.
fn check_queries(rng: &mut Rng, seq: &Sequence) {
    for _ in 0..4 {
        let time = rng.time(40).max(Time::ZERO);
        let moment = seq.at(time);
        for layer in moment.video.iter().chain(&moment.audio) {
            let clip = seq.clip(layer.clip).unwrap();
            assert_eq!(Some(layer.source_time), clip.source_time_at(time));
            assert_eq!(seq.track_of(layer.clip).unwrap().id(), layer.track);
        }
    }
}

/// Runs `steps` random edits and returns the labels of the edits that changed something.
fn run(seed: u64, steps: usize) -> HashSet<&'static str> {
    let mut rng = Rng(seed);
    let mut fx = Fx::new(if seed.is_multiple_of(2) {
        FrameRate::FPS_24
    } else {
        FrameRate::new(60000, 1001)
    });
    fx.p.set_undo_limit(usize::MAX);
    let mut states = vec![fx.seq().clone()];
    let (mut applied, mut refused) = (0, 0);
    let mut kinds = HashSet::new();
    for _ in 0..steps {
        let edit = random_edit(&mut rng, &fx);
        let before = fx.seq().clone();
        match fx.apply(edit.clone()) {
            Ok(_) => {
                assert_invariants(fx.seq());
                if *fx.seq() != before {
                    states.push(fx.seq().clone());
                    applied += 1;
                    kinds.insert(edit.label());
                }
            }
            Err(_) => {
                assert_eq!(*fx.seq(), before, "refused {edit:?} changed the sequence");
                refused += 1;
            }
        }
        check_queries(&mut rng, fx.seq());
    }
    assert!(
        applied > steps / 10 && refused > 0,
        "seed {seed}: {applied} applied, {refused} refused"
    );

    let saved = Project::from_json(&fx.p.to_json().unwrap()).unwrap();
    assert_eq!(saved.sequences(), fx.p.sequences());

    for state in states.iter().rev().skip(1) {
        assert!(fx.p.undo());
        assert_eq!(fx.seq(), state);
    }
    assert_eq!(
        fx.p.undo_label(),
        Some("Add track"),
        "only the fixture's steps remain"
    );
    for state in states.iter().skip(1) {
        assert!(fx.p.redo());
        assert_eq!(fx.seq(), state);
    }
    assert!(!fx.p.redo());
    kinds
}

#[test]
fn random_edits_keep_invariants_and_undo_exactly() {
    let mut kinds = HashSet::new();
    for seed in 1..=6_u64 {
        kinds.extend(run(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 400));
    }
    let mut missing: Vec<_> = EVERY_EDIT.iter().filter(|l| !kinds.contains(*l)).collect();
    missing.sort();
    assert!(
        missing.is_empty(),
        "never applied successfully: {missing:?}"
    );
}
