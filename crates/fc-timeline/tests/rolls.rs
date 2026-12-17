//! Roll edits: moving a cut between two clips, keeping its transition while the handles allow.

mod common;

use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate, Rational, Rounding, Time, TrackId};
use fc_timeline::{
    Edge, Edit, EditError, Generator, NewClip, Placement, TrackFlags, TransitionId, TransitionSpec,
};
use serde_json::json;

fn fx() -> Fx {
    Fx::new(FrameRate::FPS_24)
}

fn roll(clip: ClipId, delta: Time, with_linked: bool) -> Edit {
    Edit::Roll {
        clip,
        delta,
        with_linked,
    }
}

/// Appends `clip` on `track` alone.
fn append_clip(fx: &mut Fx, track: TrackId, clip: NewClip) -> ClipId {
    fx.edit(Edit::Append {
        tracks: vec![track],
        clip,
    })
    .clips[0]
}

fn add_transition(fx: &mut Fx, clip: ClipId, seconds: Time, with_linked: bool) -> TransitionId {
    fx.edit(Edit::AddTransition {
        clip,
        transition: TransitionSpec::cross_dissolve(seconds),
        with_linked,
    })
    .transitions[0]
}

/// The source time clip `id` shows at `time`, extended past its ends.
fn mapped(fx: &Fx, id: ClipId, time: Time) -> Time {
    let c = fx.clip(id);
    c.source_in + (time - c.timeline_start).scale(c.speed)
}

#[test]
fn rolls_move_the_cut_and_keep_the_length() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    let end = fx.seq().track(fx.v1).unwrap().end();
    let created = fx.edit(roll(va, secs(1), true));
    assert_eq!(created, Default::default());
    assert_eq!(fx.p.undo_label(), Some("Roll"));
    for (a, b) in [(va, vb), (aa, ab)] {
        assert_eq!(fx.clip(a).timeline_end(), secs(5));
        assert_eq!(fx.clip(b).timeline_start, secs(5));
        assert_eq!(fx.clip(b).duration, secs(3));
        assert_eq!(fx.clip(b).source_in, secs(31));
        // Each clip shows what it showed before at every time it covers.
        for n in 0..=8 {
            let time = t(n, 2);
            assert_eq!(mapped(&fx, a, time), secs(10) + time);
            assert_eq!(mapped(&fx, b, time), secs(26) + time);
        }
    }
    assert_eq!(fx.seq().track(fx.v1).unwrap().end(), end);
    assert_eq!(fx.seq().track(fx.a1).unwrap().end(), end);

    // Without `with_linked` only the named cut rolls: the sound cut stays a split edit.
    fx.edit(roll(va, t(-3, 2), false));
    assert_eq!(fx.clip(va).timeline_end(), t(7, 2));
    assert_eq!(fx.clip(aa).timeline_end(), secs(5));
    // A rolled sound cut follows the picture by the same offset, wherever it is.
    fx.edit(roll(va, t(1, 2), true));
    assert_eq!(fx.clip(va).timeline_end(), secs(4));
    assert_eq!(fx.clip(aa).timeline_end(), t(11, 2));
    // Nothing to roll: no undo step.
    let label = fx.p.undo_label();
    fx.p.apply(0, roll(va, Time::ZERO, true)).unwrap();
    assert_eq!(fx.p.undo_label(), label);
}

#[test]
fn rolls_keep_the_transition_on_the_cut() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    fx.append_av(30, 4);
    let picture = add_transition(&mut fx, va, secs(1), true);
    let sound = fx.seq().track(fx.a1).unwrap().transitions()[0].id;
    for (delta, cut) in [(secs(1), secs(5)), (secs(-2), secs(3)), (t(1, 3), t(10, 3))] {
        let created = fx.edit(roll(va, delta, true));
        assert!(created.removed_transitions.is_empty());
        assert_eq!(
            fx.seq().transition_span(picture),
            Some(cut - t(1, 2)..cut + t(1, 2))
        );
        assert_eq!(
            fx.seq().transition_span(sound),
            fx.seq().transition_span(picture)
        );
        assert_eq!(fx.clip(aa).timeline_end(), cut);
    }
    // Undo walks the cut back with its transition.
    for _ in 0..3 {
        assert!(fx.p.undo());
    }
    assert_eq!(fx.seq().transition_span(picture), Some(t(7, 2)..t(9, 2)));
}

#[test]
fn rolls_are_refused_where_the_handles_run_out() {
    let mut fx = fx();
    let v1 = fx.v1;
    // The outgoing clip ends 2 s before the end of the 60 s file; the incoming one starts
    // 1 s into it. A 2 s dissolve centered on the cut needs 1 s of each.
    let shot = fx.shot;
    let a = append_clip(&mut fx, v1, NewClip::new(shot, secs(50), secs(8)));
    let b = append_clip(&mut fx, v1, NewClip::new(shot, secs(1), secs(4)));
    let id = add_transition(&mut fx, a, secs(2), false);

    // Later: the outgoing clip still fits its file, but not the dissolve's tail after it.
    let err = fx.refused(roll(a, t(3, 2), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::Out, needed, available }
            if transition == id && clip == a && needed == secs(1) && available == t(1, 2)),
        "{err:?}"
    );
    // Further, the clip itself runs past the end of its file.
    assert!(matches!(
        fx.refused(roll(a, t(5, 2), true)),
        EditError::OutsideMedia { .. }
    ));
    // Earlier: the incoming clip still starts inside its file, but the dissolve's head
    // before it does not.
    let err = fx.refused(roll(a, t(-1, 2), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::In, needed, available }
            if transition == id && clip == b && needed == secs(1) && available == t(1, 2)),
        "{err:?}"
    );
    assert!(matches!(
        fx.refused(roll(a, t(-3, 2), true)),
        EditError::OutsideMedia { .. }
    ));
    // Up to the last frame of handle, the roll goes through and keeps the dissolve.
    fx.edit(roll(a, secs(1), false));
    assert_eq!(fx.seq().transition_span(id), Some(secs(8)..secs(10)));
    fx.edit(roll(a, secs(-1), false));
    assert_eq!(fx.seq().transition_span(id), Some(secs(7)..secs(9)));
}

#[test]
fn rolls_are_refused_where_a_clip_gets_too_short() {
    let mut fx = fx();
    let v1 = fx.v1;
    let (first, second) = (fx.shot(10, 4), fx.shot(30, 4));
    let a = append_clip(&mut fx, v1, first);
    let b = append_clip(&mut fx, v1, second);
    let id = add_transition(&mut fx, a, secs(2), false);
    // Each clip must hold its half of the dissolve.
    let err = fx.refused(roll(a, t(7, 2), false));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, clip } if transition == id && clip == b),
        "{err:?}"
    );
    let err = fx.refused(roll(a, t(-7, 2), false));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, clip } if transition == id && clip == a),
        "{err:?}"
    );
    fx.edit(roll(a, secs(3), false));
    // A clip may not vanish, and a cut needs a clip on each side.
    fx.edit(Edit::RemoveTransition {
        transition: id,
        with_linked: false,
    });
    fx.refuse(roll(a, secs(1), false), EditError::EmptyClip);
    fx.refuse(roll(a, secs(-7), false), EditError::EmptyClip);
    fx.refuse(roll(b, secs(1), false), EditError::NotAdjacent(b));
}

#[test]
fn linked_rolls_are_refused_as_a_whole() {
    let mut fx = fx();
    let (va, _) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    add_transition(&mut fx, va, secs(1), true);
    // The sound's crossfade is longer than the picture's dissolve and needs more handle.
    let sound = fx.seq().track(fx.a1).unwrap().transitions()[0].id;
    fx.edit(Edit::SetTransition {
        transition: sound,
        spec: TransitionSpec::cross_dissolve(secs(7)),
        with_linked: false,
    });
    let err = fx.refused(roll(va, secs(1), true));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, clip } if transition == sound && clip == ab),
        "{err:?}"
    );
    assert_eq!(
        fx.clip(vb).timeline_start,
        secs(4),
        "the picture did not roll"
    );
    fx.edit(roll(va, secs(1), false));
}

#[test]
fn rolls_respect_locks_and_reach_generators() {
    let mut fx = fx();
    let v1 = fx.v1;
    let clip = fx.shot(10, 4);
    let a = append_clip(&mut fx, v1, clip);
    let title = fx
        .edit(Edit::PlaceGenerator {
            tracks: vec![v1],
            placement: Placement::Append,
            generator: Generator::title(1, json!({ "text": "End" })),
            duration: secs(3),
        })
        .clips[0];
    // A generator has no handle limit: its in point may move before its clock's start.
    fx.edit(roll(a, secs(-2), false));
    assert_eq!(fx.clip(title).source_in, secs(-2));
    fx.edit(Edit::SetTrackFlags {
        track: v1,
        flags: TrackFlags {
            locked: true,
            ..TrackFlags::default()
        },
    });
    fx.refuse(roll(a, secs(1), false), EditError::TrackLocked(v1));
}

/// The source time every drawn clip shows at each frame start in `frames`, transitions
/// included: (frame, clip, source time).
fn shown(fx: &Fx, frames: std::ops::Range<i64>) -> Vec<(i64, ClipId, Time)> {
    let mut out = Vec::new();
    for n in frames {
        for layer in fx.seq().composite_at_frame(n).layers {
            for c in layer.clips() {
                out.push((n, c.clip, c.source_time));
            }
        }
    }
    out
}

/// At 23.976 fps, between a clip at 3/2 speed and one at 2/3, with a dissolve on the cut:
/// rolling by whole frames and by a third of a second leaves every clip showing exactly the
/// source time it showed before at every frame it covers, handles included, and undo
/// restores the sequence exactly (checked by `Fx::edit`).
#[test]
fn rolls_keep_every_frame_at_fractional_rates_and_speeds() {
    let rate = FrameRate::new(24000, 1001);
    let f = |n| rate.time_of_frame(n);
    let mut fx = Fx::new(rate);
    let (v1, shot) = (fx.v1, fx.shot);
    let a = append_clip(&mut fx, v1, NewClip::new(shot, f(240), f(96)));
    let b = append_clip(&mut fx, v1, NewClip::new(shot, f(720), f(96)));
    for (clip, speed) in [(a, Rational::new(3, 2)), (b, Rational::new(2, 3))] {
        fx.edit(Edit::SetSpeed {
            clip,
            speed,
            ripple: true,
            with_linked: false,
        });
    }
    assert_eq!(fx.clip(a).timeline_end(), fx.clip(b).timeline_start);
    let dissolve = add_transition(&mut fx, a, f(11), false);
    let end = fx.seq().track(v1).unwrap().end();
    let frames = 0..rate.frame_at(end, Rounding::Up) + 1;
    for delta in [f(7), -f(13), t(1, 3), t(-1, 3)] {
        let before = [a, b].map(|id| fx.clip(id).clone());
        let old_span = fx.seq().transition_span(dissolve).unwrap();
        let old = shown(&fx, frames.clone());
        fx.edit(roll(a, delta, false));
        assert_eq!(fx.clip(a).timeline_end(), before[0].timeline_end() + delta);
        assert_eq!(fx.clip(b).timeline_start, before[1].timeline_start + delta);
        assert_eq!(fx.seq().track(v1).unwrap().end(), end);
        assert!(fx.seq().transition(dissolve).is_some());
        let new = shown(&fx, frames.clone());
        for &(n, clip, source) in &new {
            let was = &before[usize::from(clip == b)];
            assert_eq!(
                source,
                was.source_in + (f(n) - was.timeline_start).scale(was.speed),
                "frame {n} of {clip} after rolling by {delta:?}"
            );
        }
        // Frames before and after both positions of the dissolve are untouched.
        let span = fx.seq().transition_span(dissolve).unwrap();
        let (lo, hi) = (span.start.min(old_span.start), span.end.max(old_span.end));
        let away = |s: &&(i64, ClipId, Time)| f(s.0) < lo || f(s.0) >= hi;
        let kept: Vec<_> = old.iter().filter(away).collect();
        let now: Vec<_> = new.iter().filter(away).collect();
        assert_eq!(kept, now);
        assert!(now.len() > 100, "{}", now.len());
    }
}

#[test]
fn linked_rolls_skip_gaps_and_stop_at_locked_tracks() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    // The sound of the second shot starts a second late: no sound cut to roll.
    fx.edit(Edit::Trim {
        clip: ab,
        edge: Edge::In,
        delta: secs(1),
        with_linked: false,
    });
    fx.edit(roll(va, secs(-1), true));
    assert_eq!(fx.clip(vb).timeline_start, secs(3));
    assert_eq!(fx.clip(aa).timeline_end(), secs(4));
    assert_eq!(fx.clip(ab).timeline_start, secs(5));
    // Sound that meets again rolls with the picture, unless its track is locked.
    fx.edit(Edit::Trim {
        clip: ab,
        edge: Edge::In,
        delta: secs(-1),
        with_linked: false,
    });
    fx.edit(Edit::SetTrackFlags {
        track: fx.a1,
        flags: TrackFlags {
            locked: true,
            ..TrackFlags::default()
        },
    });
    fx.refuse(roll(va, secs(1), true), EditError::TrackLocked(fx.a1));
    fx.edit(roll(va, secs(1), false));
    assert_eq!(fx.clip(aa).timeline_end(), secs(4));
}

/// Trimming both sides of a cut in one batch is not a roll: the clips stop meeting between
/// the two trims, so the transition goes (or they overlap, and the batch is refused).
#[test]
fn trims_in_a_batch_still_remove_the_transition() {
    let mut fx = fx();
    let v1 = fx.v1;
    let (first, second) = (fx.shot(10, 4), fx.shot(30, 4));
    let a = append_clip(&mut fx, v1, first);
    let b = append_clip(&mut fx, v1, second);
    let id = add_transition(&mut fx, a, secs(1), false);
    let trim = |clip, edge| Edit::Trim {
        clip,
        edge,
        delta: secs(1),
        with_linked: false,
    };
    let created = fx.edit(Edit::Batch {
        edits: vec![trim(b, Edge::In), trim(a, Edge::Out)],
    });
    assert_eq!(created.removed_transitions, [id]);
    assert_eq!(fx.clip(a).timeline_end(), fx.clip(b).timeline_start);
    assert!(matches!(
        fx.refused(Edit::Batch {
            edits: vec![trim(a, Edge::Out), trim(b, Edge::In)],
        }),
        EditError::Overlap { .. }
    ));
}
