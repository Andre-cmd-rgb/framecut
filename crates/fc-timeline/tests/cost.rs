//! What edits and their undo steps cost on a long film, counted (allocations and bytes), not
//! timed: the numbers are the same on a busy machine. Each limit is a few times what the code
//! needs today and far below what copying every clip of a track would take.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use fc_core::{ClipId, FrameRate, Time, TrackId};
use fc_timeline::{
    Edge, Edit, Gain, Generator, NewClip, Operation, Placement, Project, TrackFlags, TrackKind,
    TransitionKind, TransitionSpec,
};
use serde_json::json;

/// Counts per thread, so tests running side by side don't see each other's.
struct Counting;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    /// Bytes allocated, freed or not.
    static BYTES: Cell<u64> = const { Cell::new(0) };
    /// Bytes allocated and not freed yet.
    static LIVE: Cell<i64> = const { Cell::new(0) };
}

fn note(allocs: u64, bytes: i64) {
    let _ = ALLOCS.try_with(|c| c.set(c.get() + allocs));
    let _ = BYTES.try_with(|c| c.set(c.get() + bytes.max(0) as u64));
    let _ = LIVE.try_with(|c| c.set(c.get() + bytes));
}

// SAFETY: forwards every call to the system allocator unchanged; counting touches only
// const-initialized thread locals without destructors, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(1, layout.size() as i64);
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(1, new_size as i64 - layout.size() as i64);
        // SAFETY: the caller's contract is passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note(0, -(layout.size() as i64));
        // SAFETY: the caller's contract is passed on.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations `f` made on this thread, the bytes it left allocated, and its result.
fn counted<T>(f: impl FnOnce() -> T) -> (u64, i64, T) {
    let (allocs, live) = (ALLOCS.with(Cell::get), LIVE.with(Cell::get));
    let out = f();
    (
        ALLOCS.with(Cell::get) - allocs,
        LIVE.with(Cell::get) - live,
        out,
    )
}

struct Film {
    p: Project,
    v1: TrackId,
    pictures: Vec<ClipId>,
}

const RATE: FrameRate = FrameRate::FPS_24;

fn f(n: i64) -> Time {
    RATE.time_of_frame(n)
}

/// A graded film of about `clips` clips: 40 % pictures on V1 with their sound on A1 (each with
/// a level), 10 % cutaways on V2 and 10 % titles on V3.
fn film(clips: usize) -> Film {
    let mut p = Project::new();
    let media: Vec<_> = (0..clips.div_ceil(10))
        .map(|i| {
            let id = p.add_media(format!("cards/A001/A001_{i:06}.mov"));
            p.media_mut(id).unwrap().duration = Some(f(2400));
            id
        })
        .collect();
    let seq = p.add_sequence("Film", RATE);
    let mut track = |kind| {
        p.apply(seq, Edit::AddTrack { kind, index: None })
            .unwrap()
            .track
            .unwrap()
    };
    let (v1, v2, v3) = (
        track(TrackKind::Video),
        track(TrackKind::Video),
        track(TrackKind::Video),
    );
    let a1 = track(TrackKind::Audio);
    let shots = clips * 2 / 5;
    let shot =
        |i: usize, len: i64| NewClip::new(media[i % media.len()], f(24 + i as i64 % 48), f(len));
    let mut edits: Vec<Edit> = (0..shots)
        .map(|i| Edit::Append {
            tracks: vec![v1, a1],
            clip: shot(i, 48),
        })
        .collect();
    for i in 0..clips / 10 {
        let at = f(i as i64 * 96 * 2);
        edits.push(Edit::Overwrite {
            tracks: vec![v2],
            at,
            clip: shot(i, 40),
        });
        edits.push(Edit::PlaceGenerator {
            tracks: vec![v3],
            placement: Placement::Overwrite(at),
            generator: Generator::title(1, json!({ "lines": [format!("Title {i}"), "Role"] })),
            duration: f(72),
        });
    }
    let made = p.apply(seq, Edit::Batch { edits }).unwrap().clips;
    let pictures: Vec<ClipId> = made[..shots * 2].iter().step_by(2).copied().collect();
    let sounds = made[..shots * 2].iter().skip(1).step_by(2);
    let mut edits: Vec<Edit> = pictures
        .iter()
        .map(|&clip| Edit::SetOperations {
            clip,
            operations: vec![Operation::new(
                1,
                "color.grade",
                2,
                json!({
                    "exposure": 0.25, "contrast": 1.1, "pivot": 0.435, "saturation": 1.05,
                    "temperature": 0.1, "tint": 0.0, "lift": [0.0, 0.01, 0.02],
                    "gamma": [1.0, 1.0, 1.0], "gain": [1.0, 0.98, 0.97], "lut": "look.cube",
                }),
            )],
        })
        .collect();
    edits.extend(sounds.map(|&clip| Edit::SetGain {
        clip,
        gain: Gain::new(-3.0),
    }));
    p.apply(seq, Edit::Batch { edits }).unwrap();
    p.set_undo_limit(0);
    p.set_undo_limit(fc_timeline::DEFAULT_UNDO_LIMIT);
    Film { p, v1, pictures }
}

/// One edit of each common kind on a clip in the middle.
fn edits(film: &Film, clip: ClipId) -> Vec<(&'static str, Edit)> {
    let start = film
        .p
        .sequence(0)
        .unwrap()
        .clip(clip)
        .unwrap()
        .timeline_start;
    let one = f(1);
    let with_linked = true;
    vec![
        (
            "trim",
            Edit::Trim {
                clip,
                edge: Edge::Out,
                delta: -one,
                with_linked,
            },
        ),
        (
            "ripple trim",
            Edit::RippleTrim {
                clip,
                edge: Edge::Out,
                delta: -one,
                with_linked,
            },
        ),
        (
            "roll",
            Edit::Roll {
                clip,
                delta: one,
                with_linked,
            },
        ),
        (
            "slip",
            Edit::Slip {
                clip,
                delta: one,
                with_linked,
            },
        ),
        (
            "split",
            Edit::Split {
                clip,
                at: start + f(20),
                with_linked,
            },
        ),
        (
            "gain",
            Edit::SetOpacity {
                clip,
                opacity: fc_timeline::Opacity::new(0.5),
            },
        ),
        ("ripple delete", Edit::RippleDelete { clip, with_linked }),
        (
            "track flags",
            Edit::SetTrackFlags {
                track: film.v1,
                flags: TrackFlags {
                    muted: true,
                    ..TrackFlags::default()
                },
            },
        ),
    ]
}

/// Trims and the like copy the tracks they change, never what is on them: the pictures, the
/// grades and the titles stay shared. The count must not grow with the film.
#[test]
fn an_edit_makes_few_allocations_however_long_the_film() {
    for clips in [200, 1000] {
        let film = film(clips);
        let mid = film.pictures[film.pictures.len() / 2];
        for (name, edit) in edits(&film, mid) {
            let mut p = film.p.clone();
            // A ripple moves titles, whose text is copied with them.
            let titles = if name.starts_with("ripple") {
                clips as u64
            } else {
                0
            };
            let limit = 100 + titles;
            let (preview, ..) = counted(|| p.preview(0, &edit).unwrap());
            assert!(preview < limit, "previewing {name} of {clips}: {preview}");
            let (apply, ..) = counted(|| p.apply(0, edit).unwrap());
            assert!(apply < limit, "{name} of {clips}: {apply}");
        }
    }
}

/// An undo step holds what the edit changed, not the tracks it changed.
#[test]
fn an_undo_step_stays_small() {
    let mut film = film(1000);
    let before = film.p.sequence(0).unwrap().clone();
    let picks: Vec<ClipId> = film.pictures.iter().copied().step_by(9).collect();
    let mut kept = Vec::new();
    for clip in picks {
        for (name, edit) in edits(&film, clip) {
            // The first cut's neighbors may have no frames left to roll into.
            if name == "roll" {
                continue;
            }
            let (_, bytes, made) = counted(|| film.p.apply(0, edit));
            made.unwrap_or_else(|e| panic!("{name}: {e}"));
            kept.push(bytes);
        }
    }
    // The first of them gave the project tracks of its own, apart from `before`.
    let steps = &kept[8..];
    let mean = steps.iter().sum::<i64>() / steps.len() as i64;
    // A clip is about 200 bytes, and the film has 1,000 of them on four tracks.
    assert!(mean < 8 << 10, "{mean} bytes a step");
    while film.p.undo() {}
    assert_eq!(film.p.sequence(0).unwrap(), &before);
}

/// Deleting, nudging or slipping every shot of a film, or dragging them to another track,
/// copies its tracks a few times, not once for each shot.
#[test]
fn an_edit_of_every_shot_copies_the_tracks_once() {
    let with_linked = true;
    let copied = |clips: usize, edit: &dyn Fn(ClipId, Time, TrackId) -> Edit| {
        let mut film = film(clips);
        let above = Edit::AddTrack {
            kind: TrackKind::Video,
            index: None,
        };
        let above = film.p.apply(0, above).unwrap().track.unwrap();
        let shots = film.p.sequence(0).unwrap().clips_of(&film.pictures);
        let edits = shots
            .iter()
            .rev()
            .map(|(_, c)| edit(c.id, c.timeline_start, above));
        let edits: Vec<Edit> = edits.collect();
        let shots = edits.len() as u64;
        let before = BYTES.with(Cell::get);
        film.p.apply(0, Edit::Batch { edits }).unwrap();
        (BYTES.with(Cell::get) - before) / shots
    };
    let edits: [&dyn Fn(ClipId, Time, TrackId) -> Edit; 4] = [
        &|clip, _, _| Edit::RippleDelete { clip, with_linked },
        &|clip, start, _| Edit::Move {
            clip,
            to: start + f(1),
            track: None,
            with_linked,
        },
        &|clip, start, above| Edit::Move {
            clip,
            to: start + f(1),
            track: Some(above),
            with_linked,
        },
        &|clip, _, _| Edit::Slip {
            clip,
            delta: f(1),
            with_linked,
        },
    ];
    for edit in edits {
        let (short, long) = (copied(200, edit), copied(2000, edit));
        assert!(long < 2 * short, "{short}, then {long} bytes a shot");
    }
}

/// Hundreds of values set at once (a grade pasted on every shot) and hundreds of clips
/// appended at once are made in one copy of the tracks, not in one copy per step.
#[test]
fn a_batch_copies_the_tracks_once() {
    let step_bytes = |clips: usize| {
        let mut film = film(clips);
        let media = film.p.media()[0].id();
        let v1 = film.v1;
        let values = film.pictures.iter().map(|&clip| Edit::SetOpacity {
            clip,
            opacity: fc_timeline::Opacity::new(0.5),
        });
        let appends = film.pictures.iter().map(|_| Edit::Append {
            tracks: vec![v1],
            clip: NewClip::new(media, f(24), f(24)),
        });
        let edits: Vec<Edit> = values.chain(appends).collect();
        bytes_a_step(&mut film, edits)
    };
    let (short, long) = (step_bytes(200), step_bytes(2000));
    assert!(long < 2 * short, "{short}, then {long} bytes a step");
}

fn bytes_a_step(film: &mut Film, edits: Vec<Edit>) -> u64 {
    let steps = edits.len() as u64;
    let before = BYTES.with(Cell::get);
    film.p.apply(0, Edit::Batch { edits }).unwrap();
    (BYTES.with(Cell::get) - before) / steps
}

/// So are transitions put on every cut of the film.
#[test]
fn transitions_on_every_cut_copy_the_tracks_once() {
    let step_bytes = |clips: usize| {
        let mut film = film(clips);
        let (_, cuts) = film.pictures.split_last().unwrap();
        let add = |&clip| Edit::AddTransition {
            clip,
            transition: TransitionSpec::new(TransitionKind::CrossDissolve, f(4)),
            with_linked: true,
        };
        let edits = cuts.iter().map(add).collect();
        bytes_a_step(&mut film, edits)
    };
    let (short, long) = (step_bytes(200), step_bytes(2000));
    assert!(long < 2 * short, "{short}, then {long} bytes a step");
}
