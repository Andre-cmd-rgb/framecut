//! Deterministic random editing for the model and file tests: a seeded generator, projects
//! with footage of every common rate, random edits, and shrinking a failing run to the few
//! steps that matter.
//!
//! `FRAMECUT_FUZZ=<n>` tries n times as many seeds; `FRAMECUT_FUZZ_SEED=<seed>` only that one.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use fc_core::{ClipId, FrameRate, MediaId, Rational, Rounding, Time, TrackId};
use fc_timeline::{
    Alignment, Edge, Edit, Gain, Generator, NewClip, Opacity, Operation, Placement, Project,
    Sequence, TrackFlags, TrackKind, TransitionId, TransitionKind, TransitionSpec,
};
use serde_json::{Value, json};

use super::t;

/// xorshift64*: deterministic, no dependencies.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        // Spread small seeds over all bits; the state must not be zero.
        Rng(seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 20) % n.max(1)
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    pub fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        (!items.is_empty()).then(|| items[self.below(items.len() as u64) as usize].clone())
    }

    pub fn one_of<T: Copy, const N: usize>(&mut self, items: [T; N]) -> T {
        items[self.below(N as u64) as usize]
    }
}

/// The seeds a test runs: `default` of them, or as the environment says.
pub fn seeds(default: u64) -> Vec<u64> {
    let number = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.parse::<u64>().unwrap_or_else(|_| panic!("{name}={v}")))
    };
    match number("FRAMECUT_FUZZ_SEED") {
        Some(seed) => vec![seed],
        None => (0..default * number("FRAMECUT_FUZZ").unwrap_or(1)).collect(),
    }
}

/// Runs `run` on `steps` random steps made from `seed`. Each step is a number that `run` turns
/// into an edit of whatever the project then holds, so any of them can be left out. When it
/// panics, drops every step that isn't needed for a failure and panics with the seed, the
/// steps left (as `run` logs them) and the message.
pub fn check_steps(seed: u64, steps: usize, run: impl Fn(u64, &[u64], &mut Vec<String>)) {
    thread_local!(static LAST: RefCell<String> = const { RefCell::new(String::new()) });
    let attempt = |steps: &[u64]| -> Option<(Vec<String>, String)> {
        let mut log = Vec::new();
        catch_unwind(AssertUnwindSafe(|| run(seed, steps, &mut log))).err()?;
        Some((log, LAST.with(RefCell::take)))
    };
    let mut rng = Rng::new(seed ^ 0x5EED);
    let mut steps: Vec<u64> = (0..steps).map(|_| rng.next()).collect();

    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|info| {
        LAST.with(|last| *last.borrow_mut() = info.to_string());
    }));
    let mut failure = attempt(&steps);
    if let Some((log, _)) = &failure {
        steps.truncate(log.len().max(1));
        let mut size = steps.len().div_ceil(2);
        let mut tries = 0;
        while size > 0 && tries < 3000 {
            let mut at = 0;
            let mut dropped = false;
            while at < steps.len() && tries < 3000 {
                let mut fewer = steps.clone();
                fewer.drain(at..(at + size).min(steps.len()));
                tries += 1;
                match attempt(&fewer) {
                    Some(f) => {
                        fewer.truncate(f.0.len().max(1));
                        (steps, failure, dropped) = (fewer, Some(f), true);
                    }
                    None => at += size,
                }
            }
            if !dropped || size > 1 {
                size /= 2;
            }
        }
    }
    std::panic::set_hook(hook);
    if let Some((log, message)) = failure {
        let steps: String = log.iter().map(|line| format!("  {line}\n")).collect();
        panic!(
            "seed {seed} fails after {} steps:\n{steps}{message}",
            log.len()
        );
    }
}

/// Sequence frame rates, from film to high-rate NTSC.
pub const RATES: [(i64, i64); 7] = [
    (24000, 1001),
    (24, 1),
    (25, 1),
    (30000, 1001),
    (30, 1),
    (60000, 1001),
    (60, 1),
];

/// A project with two sequences at random rates, tracks V1, V2, A1, A2 each, and media from
/// cameras, phones and recorders: lengths on their own grids, one unknown, one very short.
pub fn project(rng: &mut Rng) -> Project {
    let mut p = Project::new();
    let media = [
        ("a001.mov", Some(t(3597 * 1001, 60000))),
        ("iphone.mov", Some(t(12345, 600))),
        ("film.mov", Some(t(700 * 1001, 24000))),
        ("wind.wav", Some(t(1_234_567, 48000))),
        ("music.wav", None),
        ("short.mov", Some(t(1, 2))),
    ];
    for (path, duration) in media {
        let id = p.add_media(path);
        p.media_mut(id).unwrap().duration = duration;
    }
    for name in ["Main", "Second"] {
        let (n, d) = rng.pick(&RATES).unwrap();
        let index = p.add_sequence(name, FrameRate::new(n, d));
        for kind in [
            TrackKind::Video,
            TrackKind::Video,
            TrackKind::Audio,
            TrackKind::Audio,
        ] {
            p.apply(index, Edit::AddTrack { kind, index: None })
                .unwrap();
        }
    }
    p
}

/// A few frames at the sequence rate, or a length from another grid (a phone's 1/600, 59.94
/// fps footage, audio samples), or a time as odd as they come.
pub fn length(rng: &mut Rng, seq: &Sequence, frames: u64) -> Time {
    let n = 1 + rng.below(frames) as i64;
    match rng.below(20) {
        0..=13 => seq.frame_rate().time_of_frame(n),
        14 => t(n * 1001, 60000),
        15 => t(n * 25, 600),
        16 => t(n * 2002 + 1, 48000),
        17 => t(n, 25),
        18 => t(1, 48000),
        _ => t(n * 7919, 100_003),
    }
}

/// A signed offset; now and then zero.
pub fn delta(rng: &mut Rng, seq: &Sequence, frames: u64) -> Time {
    if rng.chance(3) {
        return Time::ZERO;
    }
    let d = length(rng, seq, frames);
    if rng.chance(50) { d } else { -d }
}

/// A place on the timeline: often on or right beside an edge that is there, usually on the
/// frame grid, sometimes before the start or beyond the longest time.
pub fn place(rng: &mut Rng, seq: &Sequence) -> Time {
    let edges = |rng: &mut Rng| {
        let clips = all_clips(seq);
        let clip = seq.clip(rng.pick(&clips)?)?;
        Some(if rng.chance(50) {
            clip.timeline_start
        } else {
            clip.timeline_end()
        })
    };
    let time = match rng.below(100) {
        0..=44 => match edges(rng) {
            Some(edge) if rng.chance(50) => edge,
            Some(edge) => edge + delta(rng, seq, 12),
            None => Time::ZERO,
        },
        45..=84 => seq.frame_rate().time_of_frame(rng.below(600) as i64),
        85..=96 => length(rng, seq, 600),
        97 => delta(rng, seq, 30),
        98 => t(1 << 26, 1),
        _ => Time::ZERO,
    };
    if rng.chance(10) {
        seq.snap(time, Rounding::Nearest)
    } else {
        time
    }
}

pub fn all_clips(seq: &Sequence) -> Vec<ClipId> {
    seq.tracks().flat_map(|t| t.clips()).map(|c| c.id).collect()
}

fn speed(rng: &mut Rng) -> Rational {
    rng.one_of([
        Rational::ONE,
        Rational::new(2, 5),
        Rational::from_int(2),
        Rational::new(1001, 1000),
        Rational::new(24000, 60060),
        Rational::new(1, 3),
        Rational::from_int(40),
        Rational::ZERO,
    ])
}

fn new_clip(rng: &mut Rng, p: &Project, seq: &Sequence) -> NewClip {
    let media: Vec<MediaId> = p.media().iter().map(|m| m.id()).collect();
    let id = match rng.chance(1) {
        true => MediaId(999),
        false => rng.pick(&media).unwrap(),
    };
    let known = p.media_ref(id).and_then(|m| m.duration);
    let mut clip = NewClip::new(id, Time::ZERO, length(rng, seq, 120));
    clip.source_in = match rng.below(10) {
        0 | 1 => Time::ZERO,
        2..=7 => length(rng, seq, 240),
        // Up to the very end of the media.
        8 => known.map_or(Time::ZERO, |d| d - clip.duration),
        _ => delta(rng, seq, 200),
    };
    if rng.chance(15) {
        clip.speed = speed(rng);
    }
    if rng.chance(1) {
        clip.duration = Time::ZERO;
    }
    clip
}

pub fn generator(rng: &mut Rng) -> Generator {
    match rng.below(8) {
        0 | 1 => Generator::solid_color([0.2, rng.below(11) as f64 / 10.0, 0.6]),
        2 => Generator::new("particles", 4, json!({ "seed": rng.below(9) })),
        3 if rng.chance(20) => Generator::new(Generator::SOLID_COLOR, 1, json!({ "rgb": [2, 0] })),
        3 if rng.chance(20) => Generator::new("", 1, Value::Null),
        _ => Generator::title(
            1,
            json!({ "lines": [{ "text": format!("№ {}", rng.below(99)) }] }),
        ),
    }
}

pub fn transition(rng: &mut Rng, seq: &Sequence) -> TransitionSpec {
    let kind = match rng.below(5) {
        0 => TransitionKind::DipToBlack,
        1 => TransitionKind::DipToWhite,
        2 => TransitionKind::Other("wipe".into()),
        _ => TransitionKind::CrossDissolve,
    };
    let alignment = rng.one_of([
        Alignment::Center,
        Alignment::Center,
        Alignment::StartAtCut,
        Alignment::EndAtCut,
    ]);
    let duration = if rng.chance(2) {
        Time::ZERO
    } else {
        length(rng, seq, 24)
    };
    TransitionSpec::new(kind, duration).with_alignment(alignment)
}

fn fade(rng: &mut Rng, seq: &Sequence) -> Time {
    match rng.below(10) {
        0..=3 => Time::ZERO,
        4 if rng.chance(20) => t(-1, 24),
        _ => length(rng, seq, 30),
    }
}

/// Operations of kinds this build reads and does not, sometimes ones an edit must refuse:
/// an ID used twice, an opacity above 1, a gain that is no number.
fn operations(rng: &mut Rng) -> Vec<Operation> {
    (0..rng.below(4))
        .map(|i| {
            let id = if rng.chance(95) { i } else { 0 };
            let (kind, version, params) = match rng.below(12) {
                0..=4 => (
                    "color.grade",
                    1 + rng.below(3) as u32,
                    json!({ "lift": rng.below(1000) as f64 / 7.0, "on": true }),
                ),
                5 => (Opacity::KIND, 1, json!({ "opacity": 0.5, "note": "kept" })),
                6 => (Opacity::KIND, 2, json!({ "curve": [1, 2] })),
                7 => (Gain::KIND, 1, json!({ "gain_db": -7.3, "fade_in": [1, 3] })),
                8 => (Gain::KIND, 1, Value::Null),
                9 if rng.chance(30) => (Opacity::KIND, 1, json!({ "opacity": 1.5 })),
                9 if rng.chance(30) => (Gain::KIND, 1, json!({ "gain_db": "loud" })),
                _ => ("effect.blur", 7, json!([1, "two", null])),
            };
            Operation::new(id, kind, version, params)
        })
        .collect()
}

/// A random edit of `seq`, one of `p`'s sequences: mostly possible, often right at the edge
/// of what is, sometimes impossible.
pub fn edit(rng: &mut Rng, p: &Project, seq: &Sequence) -> Edit {
    if rng.chance(8) {
        let n = 1 + rng.below(3);
        Edit::Batch {
            edits: (0..n).map(|_| single_edit(rng, p, seq)).collect(),
        }
    } else {
        single_edit(rng, p, seq)
    }
}

/// Clips copied off `seq`, or now and then off another sequence, with the clips linked to them
/// or without, and pasted back: usually each track's onto another of its kind or a new one.
fn paste(rng: &mut Rng, p: &Project, seq: &Sequence) -> Option<Edit> {
    let from = match rng.chance(80) {
        true => seq,
        false => rng.pick(&[&p.sequences()[0], p.sequences().last()?])?,
    };
    let there = all_clips(from);
    let mut clips = Vec::new();
    for _ in 0..1 + rng.below(4) {
        let clip = rng.pick(&there)?;
        match rng.chance(75) {
            true => clips.extend(from.linked(clip)),
            false => clips.push(clip),
        }
        // Right after it, for the transition between them.
        if rng.chance(40) {
            let track = from.track_of(clip)?;
            let next = track.clips().iter().skip_while(|c| c.id != clip).nth(1);
            clips.extend(next.map(|c| c.id));
        }
    }
    let clipping = from.copy_clips(&clips).unwrap();
    let mut free: Vec<(TrackId, TrackKind)> = seq.tracks().map(|t| (t.id(), t.kind())).collect();
    let mut tracks = Vec::new();
    for track in clipping.tracks() {
        let fits = |(_, kind): &(TrackId, TrackKind)| *kind == track.kind() || rng.chance(1);
        let mut open: Vec<TrackId> = free.iter().copied().filter(fits).map(|t| t.0).collect();
        open.retain(|id| *id != track.id() || rng.chance(70));
        let to = rng.pick(&open).filter(|_| rng.chance(90));
        if !rng.chance(3) {
            free.retain(|t| Some(t.0) != to);
        }
        tracks.push(to);
    }
    if rng.chance(1) {
        tracks.pop();
    }
    let placement = match rng.below(10) {
        0 => Placement::Append,
        1..=4 => Placement::Insert(place(rng, seq)),
        _ => Placement::Overwrite(place(rng, seq)),
    };
    Some(Edit::Paste {
        clipping: Arc::new(clipping),
        tracks,
        placement,
    })
}

fn single_edit(rng: &mut Rng, p: &Project, seq: &Sequence) -> Edit {
    if rng.chance(8)
        && let Some(edit) = paste(rng, p, seq)
    {
        return edit;
    }
    let clips = all_clips(seq);
    let tracks: Vec<TrackId> = seq.tracks().map(|t| t.id()).collect();
    let of_kind = |kind| -> Vec<TrackId> { seq.tracks_of(kind).map(|t| t.id()).collect() };
    // A clip that meets the next one, for edits of cuts.
    let cuts: Vec<ClipId> = seq
        .tracks()
        .flat_map(|t| t.clips().windows(2))
        .filter(|w| w[0].timeline_end() == w[1].timeline_start)
        .map(|w| w[0].id)
        .collect();
    let transitions: Vec<TransitionId> = seq
        .tracks()
        .flat_map(|t| t.transitions())
        .map(|tr| tr.id)
        .collect();
    let clip = match rng.chance(1) {
        true => ClipId(999_999),
        false => rng.pick(&clips).unwrap_or(ClipId(0)),
    };
    let cut = rng.pick(&cuts).filter(|_| rng.chance(90)).unwrap_or(clip);
    let track = rng.pick(&tracks).unwrap_or(TrackId(0));
    let targets = match rng.below(10) {
        0..=2 => vec![track],
        // Picture and sound, linked.
        3..=7 => [TrackKind::Video, TrackKind::Audio]
            .into_iter()
            .filter_map(|kind| rng.pick(&of_kind(kind)))
            .collect(),
        8 => {
            let mut all = tracks.clone();
            all.retain(|_| rng.chance(60));
            all
        }
        _ => vec![track, track],
    };
    let with_linked = rng.chance(75);
    let placement = match rng.below(5) {
        0 | 1 => Placement::Append,
        2 | 3 => Placement::Insert(place(rng, seq)),
        _ => Placement::Overwrite(place(rng, seq)),
    };
    match rng.below(100) {
        0..=17 => {
            let clip = new_clip(rng, p, seq);
            match placement {
                Placement::Append => Edit::Append {
                    tracks: targets,
                    clip,
                },
                Placement::Insert(at) => Edit::Insert {
                    tracks: targets,
                    at,
                    clip,
                },
                Placement::Overwrite(at) => Edit::Overwrite {
                    tracks: targets,
                    at,
                    clip,
                },
            }
        }
        18..=21 => Edit::PlaceGenerator {
            tracks: match rng.pick(&of_kind(TrackKind::Video)) {
                Some(video) if rng.chance(90) => vec![video],
                _ => targets,
            },
            placement,
            generator: generator(rng),
            duration: length(rng, seq, 90),
        },
        22 => Edit::PlaceGeneratorOnNewTrack {
            index: rng.chance(50).then(|| rng.below(4) as usize),
            placement,
            generator: generator(rng),
            duration: length(rng, seq, 90),
        },
        23..=28 => Edit::Split {
            clip,
            at: match seq.clip(clip) {
                Some(c) if rng.chance(80) => c.timeline_start + length(rng, seq, 60),
                _ => place(rng, seq),
            },
            with_linked,
        },
        29..=35 => Edit::Trim {
            clip,
            edge: rng.one_of([Edge::In, Edge::Out]),
            delta: delta(rng, seq, 40),
            with_linked,
        },
        36..=42 => Edit::RippleTrim {
            clip,
            edge: rng.one_of([Edge::In, Edge::Out]),
            delta: delta(rng, seq, 40),
            with_linked,
        },
        43..=47 => Edit::Roll {
            clip: cut,
            delta: delta(rng, seq, 30),
            with_linked,
        },
        48..=51 => Edit::Slip {
            clip,
            delta: delta(rng, seq, 60),
            with_linked,
        },
        52..=56 => Edit::Slide {
            clip: cut,
            delta: delta(rng, seq, 30),
            with_linked,
        },
        57..=59 => Edit::Delete {
            clips: (0..rng.below(3))
                .map(|_| clip)
                .chain(rng.pick(&clips))
                .collect(),
            with_linked,
        },
        60..=64 => Edit::RippleDelete { clip, with_linked },
        65..=70 => {
            let same = seq.track_of(clip).map(|t| of_kind(t.kind()));
            Edit::Move {
                clip,
                to: place(rng, seq),
                track: match rng.below(4) {
                    0 | 1 => None,
                    2 => same.and_then(|tracks| rng.pick(&tracks)),
                    _ => Some(track),
                },
                with_linked,
            }
        }
        71..=73 => Edit::SetSpeed {
            clip,
            speed: speed(rng),
            ripple: rng.chance(60),
            with_linked,
        },
        74 if rng.chance(50) => {
            let rate = match rng.pick(&RATES) {
                Some((n, d)) if rng.chance(95) => FrameRate::new(n, d),
                _ => FrameRate::new(1 << 40, 1),
            };
            match rng.below(3) {
                0 => Edit::SetFrameRate { rate },
                1 => Edit::ChooseFrameRate { rate },
                // Kept on purpose, which clips don't stand in the way of.
                _ => Edit::ChooseFrameRate {
                    rate: seq.frame_rate(),
                },
            }
        }
        74 => Edit::AddTrack {
            kind: rng.one_of([TrackKind::Video, TrackKind::Audio]),
            index: rng.chance(50).then(|| rng.below(4) as usize),
        },
        75 => Edit::RemoveTrack { track },
        76..=78 => Edit::SetTrackFlags {
            track,
            flags: TrackFlags {
                muted: rng.chance(20),
                solo: rng.chance(15),
                locked: rng.chance(20),
            },
        },
        79 => Edit::RenameTrack {
            track,
            name: rng
                .one_of([None, Some(""), Some("Music ♪")])
                .map(str::to_owned),
        },
        80..=82 => Edit::Link {
            clips: (0..2 + rng.below(2))
                .filter_map(|_| rng.pick(&clips))
                .collect(),
        },
        83 | 84 => Edit::Unlink { clips: vec![clip] },
        85 => Edit::SetOperations {
            clip,
            operations: operations(rng),
        },
        86..=91 => Edit::AddTransition {
            clip: cut,
            transition: transition(rng, seq),
            with_linked,
        },
        92 | 93 => Edit::SetTransition {
            transition: rng.pick(&transitions).unwrap_or(TransitionId(0)),
            spec: transition(rng, seq),
            with_linked,
        },
        94 => Edit::RemoveTransition {
            transition: rng.pick(&transitions).unwrap_or(TransitionId(0)),
            with_linked,
        },
        95 => Edit::SetGenerator {
            clip: rng
                .pick(
                    &seq.tracks()
                        .flat_map(|t| t.clips())
                        .filter(|c| c.is_generator())
                        .map(|c| c.id)
                        .collect::<Vec<_>>(),
                )
                .unwrap_or(clip),
            generator: generator(rng),
        },
        96 | 97 => Edit::SetOpacity {
            clip,
            opacity: Opacity::new(rng.one_of([0.0, 0.35, 1.0, 1.0, 1.5]))
                .with_fades(fade(rng, seq), fade(rng, seq)),
        },
        _ => Edit::SetGain {
            clip,
            gain: Gain::new(rng.one_of([-6.3, 0.0, 0.0, 24.0, 30.0]))
                .with_fades(fade(rng, seq), fade(rng, seq)),
        },
    }
}
