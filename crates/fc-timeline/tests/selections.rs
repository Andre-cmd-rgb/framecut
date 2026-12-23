//! Edits of many selected clips at once: a batch is made in one pass and must do exactly what
//! its edits do one after the other, each checked on its own.

mod common;

use std::collections::HashSet;
use std::time::Instant;

use common::fuzz::{self, Rng};
use common::{Fx, assert_linear, t};
use fc_core::{ClipId, FrameRate, Time, TrackId};
use fc_timeline::{
    Edge, Edit, EditError, Generator, NewClip, Placement, Project, Sequence, Track, TrackFlags,
    TrackKind, TransitionId, TransitionSpec,
};

/// A film of up to `shots` shots of picture and sound with what films have: split edits,
/// dissolves, gaps, cutaways, titles, music and clips linked in odd ways.
fn film(rng: &mut Rng, shots: u64) -> Project {
    let mut p = Project::new();
    let shot = p.add_media("a001.mov");
    let whole = t(3597 * 1001, 60000);
    p.media_mut(shot).unwrap().duration = Some(whole);
    let music = p.add_media("music.wav");
    let (n, d) = rng.pick(&fuzz::RATES).unwrap();
    let rate = FrameRate::new(n, d);
    p.add_sequence("Film", rate);
    let f = |n: u64| rate.time_of_frame(n as i64);
    let mut track = |kind| {
        let add = Edit::AddTrack { kind, index: None };
        p.apply(0, add).unwrap().track.unwrap()
    };
    let v: Vec<TrackId> = (0..3).map(|_| track(TrackKind::Video)).collect();
    let a: Vec<TrackId> = (0..2).map(|_| track(TrackKind::Audio)).collect();
    for _ in 0..1 + rng.below(shots) {
        let length = match rng.chance(90) {
            true => f(4 + rng.below(40)),
            false => fuzz::length(rng, p.sequence(0).unwrap(), 60),
        };
        let tracks = match rng.below(20) {
            0 => vec![v[0]],
            1 => vec![a[0]],
            2 => vec![v[0], a[0], a[1]],
            _ => vec![v[0], a[0]],
        };
        // Often with few frames left before or after for a transition.
        let source_in = match rng.below(3) {
            0 => f(rng.below(6)),
            1 => whole - length - f(rng.below(6)),
            _ => f(10 + rng.below(50)),
        };
        let clip = NewClip::new(shot, source_in, length);
        // Refused now and then, where the lengths don't fit; the film goes on without them.
        let _ = p.apply(0, Edit::Append { tracks, clip });
    }
    for _ in 0..rng.below(2 * shots) {
        let seq = p.sequence(0).unwrap();
        let Some(clip) = rng.pick(&fuzz::all_clips(seq)) else {
            continue;
        };
        let c = seq.clip(clip).unwrap();
        let (start, end) = (c.timeline_start, c.timeline_end());
        let linked = rng.chance(50);
        let edit = match rng.below(12) {
            // The sound before or after its picture.
            0..=2 => Edit::Roll {
                clip,
                delta: fuzz::delta(rng, seq, 6),
                with_linked: false,
            },
            3 => Edit::Trim {
                clip,
                edge: rng.one_of([Edge::In, Edge::Out]),
                delta: fuzz::delta(rng, seq, 8),
                with_linked: linked,
            },
            4 => Edit::Delete {
                clips: vec![clip],
                with_linked: linked,
            },
            5 => Edit::Overwrite {
                tracks: rng
                    .pick(&[vec![v[1]], vec![v[1], a[1]], vec![v[2]]])
                    .unwrap(),
                at: start,
                clip: NewClip::new(shot, f(rng.below(30)), f(1 + rng.below(30))),
            },
            6 => Edit::Overwrite {
                tracks: vec![a[1]],
                at: start,
                clip: NewClip::new(music, Time::ZERO, f(20 + rng.below(200))),
            },
            7 => Edit::PlaceGenerator {
                tracks: vec![v[2]],
                placement: Placement::Overwrite(end),
                generator: Generator::solid_color([0.0, 0.0, 0.0]),
                duration: f(1 + rng.below(30)),
            },
            8 if rng.chance(40) => {
                let clips = fuzz::all_clips(seq);
                let some = (0..1 + rng.below(3)).filter_map(|_| rng.pick(&clips));
                Edit::Link {
                    clips: some.chain([clip]).collect(),
                }
            }
            9 if rng.chance(40) => Edit::Split {
                clip,
                at: start + f(1 + rng.below(4)),
                with_linked: linked,
            },
            _ => Edit::AddTransition {
                clip,
                transition: match rng.chance(60) {
                    true => TransitionSpec::cross_dissolve(f(2 * (1 + rng.below(4)))),
                    false => fuzz::transition(rng, seq),
                },
                with_linked: rng.chance(80),
            },
        };
        let _ = p.apply(0, edit);
    }
    if rng.chance(15) {
        let locked = TrackFlags {
            locked: true,
            ..TrackFlags::default()
        };
        let track = rng.pick(&[&v[..], &a[..]].concat()).unwrap();
        let lock = Edit::SetTrackFlags {
            track,
            flags: locked,
        };
        p.apply(0, lock).unwrap();
    }
    p
}

/// Clips of `seq` to select, in an order they may have been clicked in, mostly one of each
/// link group as the app names them.
fn select(rng: &mut Rng, seq: &Sequence, with_linked: bool) -> Vec<ClipId> {
    let share = rng.one_of([5, 20, 60, 100]);
    let tracks: Vec<TrackId> = seq.tracks().map(|t| t.id()).collect();
    let track = rng.pick(&tracks).filter(|_| rng.chance(40));
    let clips = seq.tracks().filter(|t| track.is_none_or(|id| t.id() == id));
    let mut clips: Vec<_> = clips.flat_map(|t| t.clips()).collect();
    clips.retain(|_| rng.chance(share));
    match rng.below(6) {
        0 => {}
        1 => clips.reverse(),
        2 | 3 => clips.sort_by_key(|c| c.timeline_start),
        4 => clips.sort_by_key(|c| std::cmp::Reverse(c.timeline_start)),
        _ => {
            for i in 1..clips.len() {
                clips.swap(i, rng.below(i as u64 + 1) as usize);
            }
        }
    }
    let mut groups = HashSet::new();
    let again = rng.chance(5);
    let once =
        |c: &&fc_timeline::Clip| !with_linked || again || c.link.is_none_or(|g| groups.insert(g));
    clips.into_iter().filter(once).map(|c| c.id).collect()
}

const KINDS: [&str; 5] = [
    "ripple delete",
    "nudge",
    "slip",
    "remove transitions",
    "drag",
];

/// Selected clips dragged by the same time, and those of one kind by the same number of tracks:
/// past other clips, onto them, and into gaps. Mostly in the order in which none is in the way
/// of another.
fn drag(rng: &mut Rng, seq: &Sequence) -> Vec<Edit> {
    let with_linked = rng.chance(20);
    let clips = select(rng, seq, with_linked);
    let far = rng.one_of([2, 40, 400]);
    let by = match rng.below(4) {
        0 => Time::ZERO,
        _ => fuzz::delta(rng, seq, far),
    };
    let kind = rng.one_of([TrackKind::Video, TrackKind::Audio]);
    let across = rng.one_of([-1, 1, 1, 2]);
    let lands = |clip: ClipId| {
        let track = seq.track_of(clip)?;
        let same: Vec<TrackId> = seq.tracks_of(kind).map(|t| t.id()).collect();
        let at = same.iter().position(|t| *t == track.id())? as i64;
        same.get(usize::try_from(at + across).ok()?).copied()
    };
    let order = |c: &ClipId| {
        let track = seq.track_of(*c).unwrap().id();
        let at = seq.tracks().position(|t| t.id() == track).unwrap() as i64;
        let start = seq.clip(*c).unwrap().timeline_start - Time::ZERO;
        let ahead = if by.is_negative() { start } else { -start };
        (-across.signum() * at, ahead)
    };
    let mut clips: Vec<ClipId> = clips;
    if rng.chance(85) {
        clips.sort_by_key(order);
    }
    let edit = |clip: ClipId| Edit::Move {
        clip,
        to: seq.clip(clip).unwrap().timeline_start + by,
        track: lands(clip),
        with_linked,
    };
    clips.into_iter().map(edit).collect()
}

/// What the app does to a selection.
fn edits(rng: &mut Rng, seq: &Sequence, kind: &str) -> Vec<Edit> {
    if kind == "drag" {
        return drag(rng, seq);
    }
    let with_linked = rng.chance(85);
    let by = fuzz::delta(rng, seq, 3);
    let one = seq.frame_rate().frame_duration();
    let by = match rng.below(4) {
        0 => by,
        1 => -one,
        _ => one,
    };
    let mut clips = select(rng, seq, with_linked);
    if kind == "nudge" && rng.chance(85) {
        // The ones in front first, so that clips that touch don't run into each other.
        clips.sort_by_key(|c| seq.clip(*c).unwrap().timeline_start);
        if !by.is_negative() {
            clips.reverse();
        }
    }
    let mut edits: Vec<Edit> = clips
        .iter()
        .filter_map(|&clip| {
            Some(match kind {
                "ripple delete" => Edit::RippleDelete { clip, with_linked },
                "nudge" => Edit::Move {
                    clip,
                    to: seq.clip(clip)?.timeline_start + by,
                    track: (rng.chance(5)).then(|| seq.track_of(clip).unwrap().id()),
                    with_linked,
                },
                "slip" => Edit::Slip {
                    clip,
                    delta: by,
                    with_linked,
                },
                _ => Edit::RemoveTransition {
                    transition: seq.track_of(clip)?.transition_from(clip)?.id,
                    with_linked,
                },
            })
        })
        .collect();
    // Something else in between, or an edit twice.
    if !edits.is_empty() && rng.chance(10) {
        let at = rng.below(edits.len() as u64) as usize;
        let other = match rng.chance(50) {
            true => edits[0].clone(),
            false => Edit::Slip {
                clip: rng.pick(&fuzz::all_clips(seq)).unwrap(),
                delta: one,
                with_linked,
            },
        };
        edits.insert(at, other);
    }
    edits
}

/// `edits` one after the other, each copied and checked as an edit alone: what a batch of them
/// was before runs were made in one pass. Also how many were made before one was refused.
fn one_by_one(p: &mut Project, edits: &[Edit]) -> (Result<Vec<TransitionId>, EditError>, usize) {
    let mut removed = Vec::new();
    for (i, edit) in edits.iter().enumerate() {
        match p.apply(0, edit.clone()) {
            Ok(step) => removed.extend(step.removed_transitions),
            Err(e) => return (Err(e), i),
        }
    }
    (Ok(removed), edits.len())
}

fn check(seed: u64, mut p: Project, rng: &mut Rng, counts: &mut [[usize; 3]; 5]) {
    for _ in 0..12 {
        let kind = rng.below(5) as usize;
        let before = p.sequence(0).unwrap().clone();
        let edits = edits(rng, &before, KINDS[kind]);
        if edits.is_empty() {
            continue;
        }
        let mut one = p.clone();
        let (alone, made) = one_by_one(&mut one, &edits);
        let mut all = p.clone();
        let steps = all.undo_label();
        let batch = all.apply(0, Edit::Batch { edits });
        match alone {
            Ok(removed) => {
                let batch = batch.unwrap_or_else(|e| panic!("seed {seed}: {e}"));
                assert_eq!(batch.removed_transitions, removed, "seed {seed}");
                let after = all.sequence(0).unwrap().clone();
                assert_eq!(Some(&after), one.sequence(0), "seed {seed}");
                assert_eq!(all.media(), one.media());
                if after != before {
                    assert!(all.undo());
                    assert_eq!(all.sequence(0), Some(&before), "seed {seed}");
                    assert!(all.redo());
                    assert_eq!(all.sequence(0), Some(&after), "seed {seed}");
                }
                counts[kind][0] += usize::from(made > 1);
                counts[kind][1] += removed.len();
                if rng.chance(50) {
                    p = all;
                }
            }
            Err(e) => {
                assert_eq!(batch, Err(e), "seed {seed}");
                assert_eq!(all.sequence(0), Some(&before), "seed {seed}");
                assert_eq!(all.undo_label(), steps);
                counts[kind][2] += usize::from(made > 1);
            }
        }
    }
}

#[test]
fn a_selection_is_edited_as_its_clips_one_by_one() {
    // Batches made, transitions they removed, and batches refused after some of their edits.
    let mut counts = [[0; 3]; 5];
    for seed in fuzz::seeds(750) {
        let rng = &mut Rng::new(seed);
        let p = film(rng, 30);
        check(seed, p, rng, &mut counts);
    }
    for seed in fuzz::seeds(375) {
        let rng = &mut Rng::new(seed ^ 0xF11);
        let mut p = fuzz::project(rng);
        for _ in 0..rng.below(80) {
            let edit = fuzz::edit(rng, &p, p.sequence(0).unwrap());
            let _ = p.apply(0, edit);
        }
        check(seed, p, rng, &mut counts);
    }
    for (kind, [made, removed, refused]) in KINDS.iter().zip(counts) {
        println!("{kind}: {made} made, {removed} transitions removed, {refused} refused");
        assert!(made > 150, "{made} {kind}");
        assert!(removed > 100 || *kind == "slip", "{removed} by {kind}");
        assert!(refused > 10, "{refused} {kind} refused");
    }
}

/// A film of `shots` shots, half of them without sound but for the start of the next one's,
/// and a dissolve on every tenth cut.
fn long_film(shots: usize) -> (Fx, Vec<ClipId>) {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let edits = (0..shots).map(|i| Edit::Append {
        tracks: match i % 2 {
            0 => vec![fx.v1],
            _ => vec![fx.v1, fx.a1],
        },
        clip: fx.shot(1 + i as i64 % 40, 2),
    });
    let edits = edits.collect();
    fx.apply(Edit::Batch { edits }).unwrap();
    let ids = |track: Option<&Track>| -> Vec<ClipId> {
        track.unwrap().clips().iter().map(|c| c.id).collect()
    };
    let pictures = ids(fx.seq().track(fx.v1));
    for clip in ids(fx.seq().track(fx.a1)) {
        fx.apply(Edit::Trim {
            clip,
            edge: Edge::In,
            delta: t(-1, 4),
            with_linked: false,
        })
        .unwrap();
    }
    for &clip in pictures[..shots - 1].iter().step_by(shots / 10) {
        fx.apply(Edit::AddTransition {
            clip,
            transition: TransitionSpec::cross_dissolve(t(1, 4)),
            with_linked: true,
        })
        .unwrap();
    }
    (fx, pictures)
}

/// Every shot of a film, the last one first: the time grows with their number, not with its
/// square, also when the last edit is refused.
#[test]
fn a_selection_takes_time_in_proportion_to_its_clips() {
    let with_linked = true;
    let kinds: [&dyn Fn(ClipId, Time, TrackId) -> Edit; 4] = [
        &|clip, _, _| Edit::RippleDelete { clip, with_linked },
        &|clip, start, _| Edit::Move {
            clip,
            to: start + t(1, 24),
            track: None,
            with_linked,
        },
        &|clip, start, above| Edit::Move {
            clip,
            to: start + t(1, 24),
            track: Some(above),
            with_linked,
        },
        &|clip, _, _| Edit::Slip {
            clip,
            delta: t(1, 24),
            with_linked,
        },
    ];
    for make in kinds {
        for refused in [false, true] {
            let work = |shots: usize| {
                let (mut fx, pictures) = long_film(shots);
                let picked = fx.seq().clips_of(&pictures);
                let picked = picked
                    .iter()
                    .rev()
                    .map(|(_, c)| make(c.id, c.timeline_start, fx.v2));
                let mut edits: Vec<Edit> = picked.collect();
                if refused {
                    edits.push(Edit::RippleDelete {
                        clip: ClipId(u64::MAX),
                        with_linked,
                    });
                }
                let began = Instant::now();
                let made = fx.apply(Edit::Batch { edits });
                let took = began.elapsed();
                assert_eq!(made.is_err(), refused, "{made:?}");
                took
            };
            assert_linear(250, work);
        }
    }
}
