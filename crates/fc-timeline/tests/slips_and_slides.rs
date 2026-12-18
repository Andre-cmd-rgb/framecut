//! Slips (same place, other frames) and slides (same frames, other place between the
//! neighbors), keeping the transitions on their cuts while the handles and lengths allow.

mod common;

use common::{Fx, mapped, secs, t};
use fc_core::{ClipId, FrameRate, Rational, Rounding, Time};
use fc_timeline::{
    Alignment, Edge, Edit, EditError, Generator, NewClip, TransitionKind, TransitionSpec,
};
use serde_json::json;

fn fx() -> Fx {
    Fx::new(FrameRate::FPS_24)
}

fn slip(clip: ClipId, delta: Time, with_linked: bool) -> Edit {
    Edit::Slip {
        clip,
        delta,
        with_linked,
    }
}

fn slide(clip: ClipId, delta: Time, with_linked: bool) -> Edit {
    Edit::Slide {
        clip,
        delta,
        with_linked,
    }
}

fn spans(list: &[(i64, i64)]) -> Vec<(Time, Time)> {
    list.iter().map(|&(a, b)| (secs(a), secs(b))).collect()
}

fn dip(seconds: Time) -> TransitionSpec {
    TransitionSpec::new(TransitionKind::DipToBlack, seconds)
}

/// Three clips at 3/2, 2/3 and real-time speed at `rate`, with an 11-frame dissolve on the
/// first cut and a 7-frame dip to black starting at the second.
fn fractional(rate: FrameRate) -> (Fx, [ClipId; 3]) {
    let f = |n| rate.time_of_frame(n);
    let mut fx = Fx::new(rate);
    let (v1, shot) = (fx.v1, fx.shot);
    let a = fx.append_on(v1, NewClip::new(shot, f(240), f(96)));
    let b = fx.append_on(v1, NewClip::new(shot, f(720), f(96)));
    let c = fx.append_on(v1, NewClip::new(shot, f(1000), f(96)));
    fx.set_speed(a, Rational::new(3, 2));
    fx.set_speed(b, Rational::new(2, 3));
    fx.add_transition(a, TransitionSpec::cross_dissolve(f(11)), false);
    fx.add_transition(b, dip(f(7)).with_alignment(Alignment::StartAtCut), false);
    (fx, [a, b, c])
}

/// Applies `edit` and checks that every frame each clip draws (handles included) is the frame
/// it drew `offset(clip)` earlier, that the track keeps its length and its two transitions.
fn check_frames(fx: &mut Fx, clips: [ClipId; 3], edit: Edit, offset: impl Fn(ClipId) -> Time) {
    let rate = fx.seq().frame_rate();
    let v1 = fx.v1;
    let before = clips.map(|id| fx.clip(id).clone());
    let end = fx.seq().track(v1).unwrap().end();
    let transitions = fx.seq().track(v1).unwrap().transitions().to_vec();
    let frames = 0..rate.frame_at(end, Rounding::Up) + 30;
    fx.edit(edit.clone());
    assert_eq!(fx.seq().track(v1).unwrap().end(), end);
    let ids = |list: &[fc_timeline::Transition]| list.iter().map(|tr| tr.id).collect::<Vec<_>>();
    assert_eq!(
        ids(fx.seq().track(v1).unwrap().transitions()),
        ids(&transitions)
    );
    let shown = fx.shown(frames);
    assert!(shown.len() > 200, "{}", shown.len());
    for (n, id, source) in shown {
        let i = clips.iter().position(|&x| x == id).unwrap();
        assert_eq!(
            source,
            mapped(&before[i], rate.time_of_frame(n), offset(id)),
            "{rate}: frame {n} of {id} after {edit:?}"
        );
    }
}

#[test]
fn slips_show_other_frames_in_the_same_place() {
    let mut fx = fx();
    let shot = fx.shot;
    let (va, aa) = fx.append_av(10, 4);
    let (vb, _) = fx.append_av(30, 4);
    let created = fx.edit(slip(va, secs(1), true));
    assert_eq!(created, Default::default());
    assert_eq!(fx.p.undo_label(), Some("Slip"));
    for id in [va, aa] {
        let c = fx.clip(id);
        assert_eq!((c.timeline_start, c.duration), (secs(0), secs(4)));
        assert_eq!(c.source_in, secs(11));
    }
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 4), (4, 8)]));
    assert_eq!(fx.clip(vb).source_in, secs(30));
    // The picture alone, to the first frame of the file and the last.
    fx.edit(slip(va, secs(-11), false));
    assert_eq!(fx.clip(va).source_in, secs(0));
    assert_eq!(fx.clip(aa).source_in, secs(11));
    let frame = t(1, 24);
    fx.refuse(
        slip(va, -frame, false),
        EditError::OutsideMedia {
            media: shot,
            start: -frame,
            end: secs(4) - frame,
        },
    );
    fx.edit(slip(va, secs(56), false));
    assert_eq!(fx.clip(va).source_range(), secs(56)..secs(60));
    fx.refuse(
        slip(va, frame, false),
        EditError::OutsideMedia {
            media: shot,
            start: secs(56) + frame,
            end: secs(60) + frame,
        },
    );
    // Nothing to slip adds no undo step.
    let before = fx.seq().clone();
    assert!(fx.p.undo());
    let earlier = fx.seq().clone();
    assert!(fx.p.redo());
    fx.p.apply(0, slip(va, Time::ZERO, true)).unwrap();
    assert_eq!(*fx.seq(), before);
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), earlier);
}

#[test]
fn slips_are_refused_where_a_transition_runs_out_of_handle() {
    let mut fx = fx();
    let (v1, shot) = (fx.v1, fx.shot);
    // A ends 2 s before the end of the file, B starts 1 s into it: a 2 s dissolve centered
    // on their cut needs 1 s of each. A 1 s dip joins B to C.
    let a = fx.append_on(v1, NewClip::new(shot, secs(50), secs(8)));
    let b = fx.append_on(v1, NewClip::new(shot, secs(1), secs(4)));
    let c = fx.append_on(v1, NewClip::new(shot, secs(20), secs(4)));
    let dissolve = fx.add_transition(a, TransitionSpec::cross_dissolve(secs(2)), false)[0];
    let black = fx.add_transition(b, dip(secs(1)), false)[0];

    let err = fx.refused(slip(a, t(3, 2), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::Out, needed, available }
            if transition == dissolve && clip == a && needed == secs(1) && available == t(1, 2)),
        "{err:?}"
    );
    assert!(matches!(
        fx.refused(slip(a, t(5, 2), true)),
        EditError::OutsideMedia { .. }
    ));
    fx.edit(slip(a, secs(1), true));
    // B is the incoming clip of the dissolve and the outgoing clip of the dip.
    let err = fx.refused(slip(b, t(-1, 2), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::In, needed, available }
            if transition == dissolve && clip == b && needed == secs(1) && available == t(1, 2)),
        "{err:?}"
    );
    let err = fx.refused(slip(b, secs(55), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::Out, needed, available }
            if transition == black && clip == b && needed == t(1, 2) && available == Time::ZERO),
        "{err:?}"
    );
    fx.edit(slip(b, t(109, 2), true));
    assert_eq!(fx.clip(b).source_range(), t(111, 2)..t(119, 2));
    // The dip still plays C's head from before its in point.
    let err = fx.refused(slip(c, secs(-20), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::In, .. }
            if transition == black && clip == c),
        "{err:?}"
    );
    assert!(fx.seq().transition(dissolve).is_some() && fx.seq().transition(black).is_some());
    assert_eq!(fx.spans(v1), spans(&[(0, 8), (8, 12), (12, 16)]));
}

#[test]
fn slips_keep_every_frame_in_place_at_fractional_rates_and_speeds() {
    for rate in [FrameRate::new(24000, 1001), FrameRate::new(30000, 1001)] {
        let f = |n| rate.time_of_frame(n);
        let (mut fx, clips) = fractional(rate);
        let [a, b, c] = clips;
        for (clip, delta) in [
            (b, f(5)),
            (b, -f(9)),
            (b, t(1, 3)),
            (a, -f(4)),
            (c, t(-1, 3)),
        ] {
            // The slipped clip shows at each time what it showed `delta` later.
            let offset = |id| if id == clip { -delta } else { Time::ZERO };
            check_frames(&mut fx, clips, slip(clip, delta, true), offset);
        }
    }
}

#[test]
fn slips_of_generators_have_no_limits() {
    let mut fx = fx();
    let (v1, v2) = (fx.v1, fx.v2);
    let title = fx.append_generator(v2, Generator::title(1, json!({ "text": "Hi" })), secs(3));
    fx.edit(slip(title, secs(-5), true));
    assert_eq!(fx.clip(title).source_in, secs(-5));
    fx.edit(slip(title, secs(1000), true));
    assert_eq!(fx.clip(title).source_in, secs(995));
    // A title after a file clip, dissolving from it: only the file has a handle limit.
    let shot = fx.shot(10, 4);
    let a = fx.append_on(v1, shot);
    let end = fx.append_generator(v1, Generator::solid_color([0.0; 3]), secs(3));
    fx.add_transition(a, TransitionSpec::cross_dissolve(secs(1)), false);
    fx.edit(slip(end, secs(-10), false));
    assert_eq!(fx.clip(end).source_in, secs(-10));
    fx.edit(slip(a, secs(-10), false));
    assert!(matches!(
        fx.refused(slip(a, secs(-1), false)),
        EditError::OutsideMedia { .. }
    ));
}

#[test]
fn slips_respect_locked_tracks() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    let a1 = fx.a1;
    fx.set_locked(a1, true);
    fx.refuse(slip(va, secs(1), true), EditError::TrackLocked(a1));
    fx.edit(slip(va, secs(1), false));
    assert_eq!(fx.clip(aa).source_in, secs(10));
    let ghost = ClipId(9999);
    fx.refuse(slip(ghost, secs(1), true), EditError::NoSuchClip(ghost));
}

#[test]
fn slides_move_a_clip_between_its_neighbors() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    let (vc, ac) = fx.append_av(50, 4);
    let created = fx.edit(slide(vb, secs(1), true));
    assert_eq!(created, Default::default());
    assert_eq!(fx.p.undo_label(), Some("Slide"));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 5), (5, 9), (9, 12)]));
    assert_eq!(fx.spans(fx.a1), fx.spans(fx.v1));
    for (id, source) in [(va, 10), (vb, 30), (vc, 51), (aa, 10), (ab, 30), (ac, 51)] {
        assert_eq!(fx.clip(id).source_in, secs(source), "{id}");
    }
    fx.edit(slide(vb, secs(-2), true));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 3), (3, 7), (7, 12)]));
    assert_eq!(fx.clip(ac).source_in, secs(49));
    // The picture alone.
    fx.edit(slide(vb, secs(1), false));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 4), (4, 8), (8, 12)]));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 3), (3, 7), (7, 12)]));
    // A neighbor may not vanish.
    fx.refuse(slide(vb, secs(4), false), EditError::EmptyClip);
    fx.refuse(slide(vb, secs(-4), false), EditError::EmptyClip);
    // Nothing to slide adds no undo step.
    let before = fx.seq().clone();
    assert!(fx.p.undo());
    let earlier = fx.seq().clone();
    assert!(fx.p.redo());
    fx.p.apply(0, slide(vb, Time::ZERO, true)).unwrap();
    assert_eq!(*fx.seq(), before);
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), earlier);
}

#[test]
fn linked_slide_keeps_both_halves_of_a_split_picture_in_sync() {
    let rate = FrameRate::new(24000, 1001);
    let f = |n| rate.time_of_frame(n);
    let mut fx = Fx::new(rate);
    fx.append_av(10, 4);
    let (left, sound) = fx.append_av(20, 4);
    fx.append_av(30, 4);
    let right = fx
        .edit(Edit::Split {
            clip: left,
            at: secs(4) + f(32),
            with_linked: false,
        })
        .clips[0];
    let dissolve = fx.add_transition(left, TransitionSpec::cross_dissolve(f(11)), false)[0];
    let cut = fx.seq().transition_span(dissolve).unwrap();
    let ids = [left, right, sound];
    let before = ids.map(|id| fx.clip(id).clone());
    for (id, delta) in [(sound, f(5)), (right, -f(3)), (left, f(7))] {
        let edit = slide(id, delta, true);
        let (preview, created) = fx.p.preview(0, &edit).unwrap();
        assert!(created.removed_transitions.is_empty());
        assert_eq!(fx.edit(edit), created);
        assert_eq!(*fx.seq(), preview);
        for old in &before {
            let new = fx.clip(old.id);
            assert_eq!(new.timeline_start, old.timeline_start + delta);
            assert_eq!(new.source_range(), old.source_range());
        }
        assert_eq!(
            fx.seq().transition_span(dissolve),
            Some(cut.start + delta..cut.end + delta)
        );
        assert!(fx.p.undo());
    }
}

#[test]
fn sliding_both_neighbors_moves_both_cuts_of_a_short_clip_at_once() {
    let mut fx = fx();
    let first = fx.append_on(fx.v1, fx.shot(10, 4));
    let middle = fx.append_on(fx.v1, fx.shot(20, 1));
    let last = fx.append_on(fx.v1, fx.shot(30, 4));
    fx.edit(Edit::Link {
        clips: vec![first, last],
    });
    fx.edit(slide(first, secs(2), true));
    assert_eq!(fx.spans(fx.v1), spans(&[(2, 6), (6, 7), (7, 11)]));
    assert_eq!(fx.clip(middle).source_range(), secs(22)..secs(23));
    fx.edit(slide(last, secs(-2), true));
    assert_eq!(fx.clip(middle).source_range(), secs(20)..secs(21));
}

#[test]
fn slides_stop_at_the_neighbors_media() {
    let mut fx = fx();
    let (v1, shot) = (fx.v1, fx.shot);
    let a = fx.append_on(v1, NewClip::new(shot, secs(50), secs(8)));
    let b = fx.append_on(v1, NewClip::new(shot, secs(20), secs(4)));
    fx.append_on(v1, NewClip::new(shot, secs(1), secs(4)));
    assert!(matches!(
        fx.refused(slide(b, t(5, 2), false)),
        EditError::OutsideMedia { media, .. } if media == shot
    ));
    assert!(matches!(
        fx.refused(slide(b, t(-3, 2), false)),
        EditError::OutsideMedia { .. }
    ));
    fx.edit(slide(b, secs(2), false));
    fx.edit(slide(b, secs(-3), false));
    assert_eq!(fx.clip(a).source_range(), secs(50)..secs(57));
}

#[test]
fn slides_keep_the_transitions_on_both_cuts() {
    let mut fx = fx();
    let (v1, shot) = (fx.v1, fx.shot);
    // A ends 2 s before the end of the file; C starts 1 s into it.
    let a = fx.append_on(v1, NewClip::new(shot, secs(50), secs(8)));
    let b = fx.append_on(v1, NewClip::new(shot, secs(20), secs(4)));
    let c = fx.append_on(v1, NewClip::new(shot, secs(1), secs(4)));
    let dissolve = fx.add_transition(a, TransitionSpec::cross_dissolve(secs(2)), false)[0];
    let black = fx.add_transition(b, dip(secs(1)), false)[0];
    let created = fx.edit(slide(b, secs(1), false));
    assert!(created.removed_transitions.is_empty());
    assert_eq!(fx.seq().transition_span(dissolve), Some(secs(8)..secs(10)));
    assert_eq!(fx.seq().transition_span(black), Some(t(25, 2)..t(27, 2)));
    assert_eq!(fx.clip(b).source_in, secs(20));
    // The dissolve's tail after A's out point would run past the end of the file.
    let err = fx.refused(slide(b, secs(1), false));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::Out, needed, available }
            if transition == dissolve && clip == a && needed == secs(1) && available == Time::ZERO),
        "{err:?}"
    );
    // The dip's head before C's in point would start before the file.
    let err = fx.refused(slide(b, secs(-2), false));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::In, needed, available }
            if transition == black && clip == c && needed == t(1, 2) && available == Time::ZERO),
        "{err:?}"
    );
    fx.edit(slide(b, t(-3, 2), false));
    assert_eq!(fx.seq().transition_span(dissolve), Some(t(13, 2)..t(17, 2)));
    assert_eq!(fx.seq().transition_span(black), Some(secs(11)..secs(12)));
    assert_eq!(fx.clip(c).source_in, t(1, 2));

    // Neighbors must keep their part of each transition.
    let mut fx = self::fx();
    let (v1, shot) = (fx.v1, fx.shot);
    let a = fx.append_on(v1, NewClip::new(shot, secs(10), secs(8)));
    let b = fx.append_on(v1, NewClip::new(shot, secs(30), secs(4)));
    let c = fx.append_on(v1, NewClip::new(shot, secs(40), secs(4)));
    let first = fx.add_transition(a, TransitionSpec::cross_dissolve(secs(2)), false)[0];
    let second = fx.add_transition(b, dip(secs(2)), false)[0];
    let err = fx.refused(slide(b, t(7, 2), false));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, clip } if transition == second && clip == c),
        "{err:?}"
    );
    let err = fx.refused(slide(b, t(-15, 2), false));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, clip } if transition == first && clip == a),
        "{err:?}"
    );
    fx.edit(slide(b, secs(3), false));
    fx.edit(slide(b, secs(-10), false));
    assert_eq!(fx.clip(a).duration, secs(1));
}

#[test]
fn slides_move_into_gaps_but_not_past_clips() {
    let mut fx = fx();
    let v1 = fx.v1;
    let (a, b, c) = (fx.shot(10, 4), fx.shot(30, 4), fx.shot(50, 4));
    let a = fx.append_on(v1, a);
    let b = fx.append_on(v1, b);
    let c = fx.append_on(v1, c);
    fx.edit(Edit::Move {
        clip: c,
        to: secs(10),
        track: None,
        with_linked: false,
    });
    // No clip after B: it moves into the gap, and C stays. Not past the gap, though.
    fx.edit(slide(b, secs(1), false));
    assert_eq!(fx.spans(v1), spans(&[(0, 5), (5, 9), (10, 14)]));
    fx.refuse(
        slide(b, secs(2), false),
        EditError::Overlap {
            track: v1,
            first: b,
            second: c,
        },
    );
    fx.edit(slide(b, secs(1), false));
    assert_eq!(fx.spans(v1), spans(&[(0, 6), (6, 10), (10, 14)]));
    // Now C meets B and follows it.
    fx.edit(slide(b, secs(1), false));
    assert_eq!(fx.spans(v1), spans(&[(0, 7), (7, 11), (11, 14)]));
    // Nothing after C: B's out point follows it, and the track gets shorter.
    fx.edit(slide(c, secs(-1), false));
    assert_eq!(fx.spans(v1), spans(&[(0, 7), (7, 10), (10, 13)]));
    // Not over a clip beyond a gap, even onto free time.
    let mut fx = self::fx();
    let v1 = fx.v1;
    let x = fx.shot(0, 1);
    let x = fx.append_on(v1, x);
    let (y, z) = (fx.shot(10, 1), fx.shot(20, 1));
    let y = fx
        .edit(Edit::Overwrite {
            tracks: vec![v1],
            at: secs(3),
            clip: y,
        })
        .clips[0];
    let z = fx
        .edit(Edit::Overwrite {
            tracks: vec![v1],
            at: secs(6),
            clip: z,
        })
        .clips[0];
    fx.refuse(
        slide(z, secs(-4), false),
        EditError::Overlap {
            track: v1,
            first: y,
            second: z,
        },
    );
    fx.refuse(slide(x, secs(-1), false), EditError::NegativeTime(secs(-1)));
    let _ = a;
}

#[test]
fn slides_keep_every_frame_at_fractional_rates_and_speeds() {
    for rate in [FrameRate::new(24000, 1001), FrameRate::new(30000, 1001)] {
        let f = |n| rate.time_of_frame(n);
        let (mut fx, clips) = fractional(rate);
        let b = clips[1];
        for delta in [f(7), -f(13), t(1, 3), t(-1, 3)] {
            // B shows its frames `delta` later; its neighbors keep their mapping.
            let offset = |id| if id == b { delta } else { Time::ZERO };
            check_frames(&mut fx, clips, slide(b, delta, true), offset);
        }
    }
}

#[test]
fn slides_of_generators_have_no_limits() {
    let mut fx = fx();
    let v2 = fx.v2;
    let title = |text| Generator::title(1, json!({ "text": text }));
    let one = fx.append_generator(v2, title("One"), secs(3));
    let two = fx.append_generator(v2, title("Two"), secs(2));
    let three = fx.append_generator(v2, title("Three"), secs(2));
    fx.add_transition(one, TransitionSpec::cross_dissolve(secs(2)), false);
    fx.add_transition(two, dip(secs(1)), false);
    fx.edit(slide(two, secs(-2), false));
    assert_eq!(fx.spans(v2), spans(&[(0, 1), (1, 3), (3, 7)]));
    assert_eq!(fx.clip(three).source_in, secs(-2));
    fx.edit(slide(two, secs(3), false));
    assert_eq!(fx.spans(v2), spans(&[(0, 4), (4, 6), (6, 7)]));
    assert_eq!(fx.clip(three).source_in, secs(1));
    fx.refuse(slide(two, secs(1), false), EditError::EmptyClip);
}

#[test]
fn slides_respect_locked_tracks() {
    let mut fx = fx();
    fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    fx.append_av(50, 4);
    let a1 = fx.a1;
    fx.set_locked(a1, true);
    fx.refuse(slide(vb, secs(1), true), EditError::TrackLocked(a1));
    fx.edit(slide(vb, secs(1), false));
    assert_eq!(fx.clip(ab).timeline_start, secs(4));
    let ghost = ClipId(9999);
    fx.refuse(slide(ghost, secs(1), true), EditError::NoSuchClip(ghost));
}
