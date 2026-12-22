//! Property-style test: random edits keep the invariants, refused edits change nothing, and
//! undo and redo walk back and forth through exactly the same states.

mod common;

use std::collections::HashSet;

use common::{Fx, assert_invariants, t};
use fc_core::{ClipId, FrameRate, Rational, Time, TrackId};
use fc_timeline::{
    Alignment, ClipSource, Edge, Edit, Gain, Generator, LayerContent, NewClip, Opacity, Operation,
    Placement, Project, Sequence, TrackFlags, TrackKind, TransitionId, TransitionKind,
    TransitionSpec,
};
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

    /// A fade: usually none, sometimes up to two seconds, rarely negative.
    fn fade(&mut self) -> Time {
        if self.chance(50) {
            Time::ZERO
        } else {
            t(self.below(49) as i64 - 1, 24)
        }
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

const EVERY_EDIT: [&str; 29] = [
    "Edits",
    "Append",
    "Insert",
    "Overwrite",
    "Split",
    "Trim",
    "Roll",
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
    "Add transition",
    "Change transition",
    "Remove transition",
    "Add generator",
    "Change generator",
    "Change opacity",
    "Change gain",
    "Ripple trim",
    "Slip",
    "Slide",
    "Rename track",
    "Add generator on a new track",
];

/// The edit's label, with one name for all generators and another for one placed on a new
/// track.
fn kind(edit: &Edit) -> &'static str {
    match edit {
        Edit::PlaceGeneratorOnNewTrack { .. } => "Add generator on a new track",
        Edit::PlaceGenerator { .. } => "Add generator",
        Edit::SetGenerator { .. } => "Change generator",
        _ => edit.label(),
    }
}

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
    let mut generator = None;
    if rng.chance(10) {
        new.media = fx.music;
    } else if rng.chance(25) {
        generator = Some(random_generator(rng));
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
    // Mostly a clip on a cut, so cuts and their transitions are exercised.
    let on_cuts: Vec<ClipId> = seq
        .tracks()
        .flat_map(|t| t.clips().windows(2))
        .filter(|w| w[0].timeline_end() == w[1].timeline_start)
        .flat_map(|w| [w[0].id, w[1].id])
        .collect();
    let near_cut = rng
        .pick(&on_cuts)
        .filter(|_| rng.chance(70))
        .unwrap_or(clip);
    match rng.below(29) {
        0..=4 => {
            let placement = match rng.below(5) {
                0 | 1 => Placement::Append,
                2 | 3 => Placement::Insert(rng.time(30)),
                _ => Placement::Overwrite(rng.time(30)),
            };
            match (generator, placement) {
                (Some(generator), placement) => Edit::PlaceGenerator {
                    tracks: targets,
                    placement,
                    generator,
                    duration: new.duration,
                },
                (None, Placement::Append) => Edit::Append {
                    tracks: targets,
                    clip: new,
                },
                (None, Placement::Insert(at)) => Edit::Insert {
                    tracks: targets,
                    at,
                    clip: new,
                },
                (None, Placement::Overwrite(at)) => Edit::Overwrite {
                    tracks: targets,
                    at,
                    clip: new,
                },
            }
        }
        5 => Edit::Split {
            clip,
            at: rng.time(30),
            with_linked,
        },
        6 => {
            let edge = match rng.below(3) {
                0 => Some(Edge::In),
                1 => Some(Edge::Out),
                _ => None,
            };
            let delta = rng.delta();
            match edge {
                Some(edge) => Edit::Trim {
                    clip,
                    edge,
                    delta,
                    with_linked,
                },
                None => Edit::Roll {
                    clip,
                    delta,
                    with_linked,
                },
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
        16 | 17 => {
            // Mostly a clip that has a neighbour starting where it ends.
            let cuts: Vec<ClipId> = seq
                .tracks()
                .flat_map(|t| t.clips().windows(2))
                .filter(|w| w[0].timeline_end() == w[1].timeline_start)
                .map(|w| w[0].id)
                .collect();
            let clip = rng.pick(&cuts).filter(|_| rng.chance(85)).unwrap_or(clip);
            Edit::AddTransition {
                clip,
                transition: random_transition(rng),
                with_linked,
            }
        }
        18 => Edit::SetTransition {
            transition: random_transition_id(rng, seq),
            spec: random_transition(rng),
            with_linked,
        },
        19 => Edit::RemoveTransition {
            transition: random_transition_id(rng, seq),
            with_linked,
        },
        20 => {
            let generators: Vec<ClipId> = seq
                .tracks()
                .flat_map(|t| t.clips())
                .filter(|c| c.is_generator())
                .map(|c| c.id)
                .collect();
            Edit::SetGenerator {
                clip: rng
                    .pick(&generators)
                    .filter(|_| rng.chance(90))
                    .unwrap_or(clip),
                generator: random_generator(rng),
            }
        }
        21 => {
            let value = [0.0, 0.5, 1.0, 1.5][rng.below(4) as usize];
            Edit::SetOpacity {
                clip,
                opacity: Opacity::new(value).with_fades(rng.fade(), rng.fade()),
            }
        }
        22 => {
            let db = [-6.0, 0.0, 3.0, 30.0][rng.below(4) as usize];
            Edit::SetGain {
                clip,
                gain: Gain::new(db).with_fades(rng.fade(), rng.fade()),
            }
        }
        24 => Edit::RippleTrim {
            clip: near_cut,
            edge: if rng.chance(50) { Edge::In } else { Edge::Out },
            delta: rng.delta(),
            with_linked,
        },
        25 => Edit::Slip {
            clip: near_cut,
            delta: rng.delta(),
            with_linked,
        },
        26 => Edit::Slide {
            clip: near_cut,
            delta: rng.delta(),
            with_linked,
        },
        27 => {
            let name = match rng.below(4) {
                0 => None,
                1 => Some(String::new()),
                2 => Some("Titles".to_owned()),
                _ => Some(format!("Track ♪ {}", rng.below(3))),
            };
            Edit::RenameTrack { track, name }
        }
        28 => {
            let placement = match rng.below(3) {
                0 => Placement::Append,
                1 => Placement::Insert(rng.time(30)),
                _ => Placement::Overwrite(rng.time(30)),
            };
            Edit::PlaceGeneratorOnNewTrack {
                index: rng.chance(50).then(|| rng.below(4) as usize),
                placement,
                generator: random_generator(rng),
                duration: new.duration,
            }
        }
        _ => Edit::Unlink { clips: vec![clip] },
    }
}

fn random_transition(rng: &mut Rng) -> TransitionSpec {
    let kind = match rng.below(4) {
        0 => TransitionKind::DipToBlack,
        1 => TransitionKind::DipToWhite,
        2 => TransitionKind::Other("wipe".into()),
        _ => TransitionKind::CrossDissolve,
    };
    let alignment = [
        Alignment::Center,
        Alignment::StartAtCut,
        Alignment::EndAtCut,
    ][rng.below(3) as usize];
    TransitionSpec::new(kind, rng.time(2)).with_alignment(alignment)
}

fn random_transition_id(rng: &mut Rng, seq: &Sequence) -> TransitionId {
    let ids: Vec<TransitionId> = seq
        .tracks()
        .flat_map(|t| t.transitions())
        .map(|tr| tr.id)
        .collect();
    rng.pick(&ids).unwrap_or(TransitionId(0))
}

fn random_generator(rng: &mut Rng) -> Generator {
    match rng.below(5) {
        0 => Generator::solid_color([0.2, 0.4, 0.6]),
        1 => Generator::new(Generator::SOLID_COLOR, 1, json!({ "rgb": [2, 0, 0] })),
        2 => Generator::new("particles", 4, json!({ "seed": rng.below(9) })),
        _ => Generator::title(1, json!({ "text": format!("Title {}", rng.below(9)) })),
    }
}

/// Every layer the queries report matches the clip's own mapping, and the compositing query
/// stops at the first opaque layer.
fn check_queries(rng: &mut Rng, seq: &Sequence) {
    // The source time `clip` shows at `time`, extended past its ends into its handles.
    let mapped = |clip: &fc_timeline::Clip, time: Time| {
        clip.source_in + (time - clip.timeline_start).scale(clip.speed)
    };
    for _ in 0..4 {
        let time = rng.time(40).max(Time::ZERO);
        let moment = seq.at(time);
        for layer in moment.video.iter().chain(&moment.audio) {
            let clip = seq.clip(layer.clip).unwrap();
            assert_eq!(Some(layer.source_time), clip.source_time_at(time));
            assert_eq!(seq.track_of(layer.clip).unwrap().id(), layer.track);
            assert!(!clip.is_generator());
        }

        let composite = seq.composite_at(time);
        let mut covered = false;
        for layer in &composite.layers {
            assert!(!covered, "a layer below an opaque one: {composite:?}");
            covered = layer.opaque;
            assert_eq!(seq.track(layer.track).unwrap().kind(), TrackKind::Video);
            for part in layer.clips() {
                let clip = seq.clip(part.clip).unwrap();
                assert_eq!(seq.track_of(part.clip).unwrap().id(), layer.track);
                assert_eq!(part.source_time, mapped(clip, time));
                assert!((0.0..=1.0).contains(&part.opacity), "{part:?}");
                match part.source {
                    ClipSource::Media(m) => assert_eq!(m, clip.media),
                    ClipSource::Generator(g) => assert_eq!(Some(g), clip.generator.as_ref()),
                }
            }
            match &layer.content {
                LayerContent::Clip(c) => assert!(seq.clip(c.clip).unwrap().contains(time)),
                LayerContent::Transition(tr) => {
                    assert!(
                        tr.progress >= Rational::ZERO && tr.progress < Rational::ONE,
                        "{tr:?}"
                    );
                    let t = seq.transition(tr.transition).unwrap();
                    assert_eq!((t.from, t.to), (tr.outgoing.clip, tr.incoming.clip));
                    assert!(seq.transition_span(t.id).unwrap().contains(&time));
                }
            }
        }
        // Every visible file-backed clip `at` reports is in the composite unless covered.
        if !covered {
            let reported: HashSet<ClipId> = composite
                .layers
                .iter()
                .flat_map(|l| l.clips().map(|c| c.clip))
                .collect();
            for layer in &moment.video {
                assert!(reported.contains(&layer.clip), "{layer:?} missing");
            }
        }

        let end = time + t(1, 10);
        for part in seq.audio_parts(time..end) {
            let clip = seq.clip(part.clip).unwrap();
            assert_eq!(seq.track_of(part.clip).unwrap().kind(), TrackKind::Audio);
            assert!(time <= part.timeline.start && part.timeline.start < part.timeline.end);
            assert!(part.timeline.end <= end);
            assert_eq!(part.source.start, mapped(clip, part.timeline.start));
            assert_eq!(part.source.end, mapped(clip, part.timeline.end));
            for at in [part.timeline.start, part.timeline.end] {
                let g = part.envelope.gain_at(at);
                assert!((0.0..=part.envelope.gain).contains(&g), "{part:?}");
            }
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
        // The preview is what applying gives, created IDs and errors included.
        let preview = fx.p.preview(0, &edit);
        let result = fx.apply(edit.clone());
        match &result {
            Ok(created) => assert_eq!(preview, Ok((fx.seq().clone(), created.clone()))),
            Err(e) => assert_eq!(preview, Err(e.clone())),
        }
        match result {
            Ok(_) => {
                assert_invariants(fx.seq());
                if *fx.seq() != before {
                    states.push(fx.seq().clone());
                    applied += 1;
                    kinds.insert(kind(&edit));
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
