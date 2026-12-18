//! Ripple trims: one edge moves and the material after the clip follows, so no gap opens or
//! closes; transitions on the cuts stay while the handles and lengths allow.

mod common;

use common::{Fx, mapped, secs, t};
use fc_core::{ClipId, FrameRate, Rational, Rounding, Time};
use fc_timeline::{
    Alignment, Edge, Edit, EditError, Generator, NewClip, Project, TransitionKind, TransitionSpec,
};
use serde_json::json;

fn fx() -> Fx {
    Fx::new(FrameRate::FPS_24)
}

fn ripple(clip: ClipId, edge: Edge, delta: Time, with_linked: bool) -> Edit {
    Edit::RippleTrim {
        clip,
        edge,
        delta,
        with_linked,
    }
}

fn trim(clip: ClipId, edge: Edge, delta: Time) -> Edit {
    Edit::Trim {
        clip,
        edge,
        delta,
        with_linked: false,
    }
}

fn spans(list: &[(i64, i64)]) -> Vec<(Time, Time)> {
    list.iter().map(|&(a, b)| (secs(a), secs(b))).collect()
}

#[test]
fn ripple_trims_close_and_open_the_gap_after_the_clip() {
    let mut fx = fx();
    let music = NewClip::new(fx.music, secs(0), secs(30));
    let a2 = fx.a2;
    fx.append_on(a2, music);
    let (va, aa) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    let (vc, ac) = fx.append_av(50, 4);

    // A shorter out point: everything after moves a second earlier, picture and sound.
    let created = fx.edit(ripple(va, Edge::Out, secs(-1), true));
    assert_eq!(created, Default::default());
    assert_eq!(fx.p.undo_label(), Some("Ripple trim"));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 3), (3, 7), (7, 11)]));
    assert_eq!(fx.spans(fx.a1), fx.spans(fx.v1));
    for (id, source) in [(va, 10), (vb, 30), (vc, 50), (aa, 10), (ab, 30), (ac, 50)] {
        assert_eq!(
            fx.clip(id).source_in,
            secs(source),
            "{id} shows the same frames"
        );
    }
    assert_eq!(fx.spans(a2), spans(&[(0, 30)]), "music stays anchored");

    // A later in point: B keeps its start and shows later frames; its end and the clips
    // after it move earlier.
    fx.edit(ripple(vb, Edge::In, secs(1), true));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 3), (3, 6), (6, 10)]));
    assert_eq!(fx.spans(fx.a1), fx.spans(fx.v1));
    assert_eq!(fx.clip(vb).source_in, secs(31));
    assert_eq!(fx.clip(ab).source_in, secs(31));
    assert_eq!(fx.clip(vc).source_in, secs(50));

    // An earlier in point shows more of B's head and pushes the rest later.
    fx.edit(ripple(vb, Edge::In, secs(-2), true));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 3), (3, 8), (8, 12)]));
    assert_eq!(fx.clip(vb).source_in, secs(29));
    // A longer out point pushes later clips.
    fx.edit(ripple(va, Edge::Out, secs(2), true));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 5), (5, 10), (10, 14)]));
    // The last clip has nothing after it.
    let before = fx.seq().clone();
    fx.edit(ripple(vc, Edge::Out, secs(-3), true));
    assert_eq!(fx.seq().track(fx.v1).unwrap().end(), secs(11));
    // Nothing to trim adds no undo step: one undo goes back past the last real trim.
    fx.p.apply(0, ripple(vc, Edge::In, Time::ZERO, true))
        .unwrap();
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), before);
    assert_eq!(fx.spans(a2), spans(&[(0, 30)]));
}

/// Split edits keep their offsets: each track moves from the end of its own trimmed clip.
#[test]
fn ripple_trims_keep_split_edits_in_sync() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    // An L-cut: A's sound runs a second into B's picture.
    fx.edit(trim(ab, Edge::In, secs(1)));
    fx.edit(trim(aa, Edge::Out, secs(1)));
    fx.edit(ripple(va, Edge::Out, secs(-1), true));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 3), (3, 7)]));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 4), (4, 7)]));
    // A J-cut: B's sound starts a second before its picture.
    fx.edit(trim(aa, Edge::Out, secs(-2)));
    fx.edit(trim(ab, Edge::In, secs(-2)));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 2), (2, 7)]));
    fx.edit(ripple(va, Edge::Out, secs(-1), true));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 2), (2, 6)]));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 1), (1, 6)]));
    fx.edit(ripple(vb, Edge::In, secs(1), true));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 2), (2, 5)]));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 1), (1, 5)]));
    assert_eq!(fx.clip(vb).source_in, fx.clip(ab).source_in + secs(1));
}

#[test]
fn a_retimed_j_cut_stays_in_sync_through_linked_edits_and_reload() {
    for rate in [FrameRate::new(24000, 1001), FrameRate::new(30000, 1001)] {
        let mut fx = Fx::new(rate);
        let f = |n| rate.time_of_frame(n);
        let mut pair = |src, speed| {
            let ids = fx
                .edit(Edit::Append {
                    tracks: vec![fx.v1, fx.a1],
                    clip: NewClip::new(fx.shot, f(src), f(48)).with_speed(speed),
                })
                .clips;
            (ids[0], ids[1])
        };
        let (a, aa) = pair(120, Rational::new(3, 2));
        let speed = Rational::new(2, 3);
        let (b, ab) = pair(360, speed);
        let (c, ac) = pair(720, Rational::ONE);
        fx.edit(Edit::Roll {
            clip: aa,
            delta: -f(5),
            with_linked: false,
        });
        let transitions =
            [a, b].map(|id| fx.add_transition(id, TransitionSpec::cross_dissolve(f(7)), true));
        for edit in [
            ripple(a, Edge::Out, -f(2), true),
            Edit::Slip {
                clip: ab,
                delta: f(3),
                with_linked: true,
            },
            Edit::Slide {
                clip: b,
                delta: f(4),
                with_linked: true,
            },
            ripple(ab, Edge::In, f(2), true),
        ] {
            let (preview, created) = fx.p.preview(0, &edit).unwrap();
            assert_eq!(fx.edit(edit), created);
            assert_eq!(*fx.seq(), preview);
            assert!(created.removed_transitions.is_empty());
            assert_eq!(fx.clip(b).timeline_start - fx.clip(ab).timeline_start, f(5));
            for (picture, sound) in [(a, aa), (b, ab), (c, ac)] {
                let (v, s) = (fx.clip(picture), fx.clip(sound));
                let start = v.timeline_start.max(s.timeline_start);
                assert_eq!(v.source_time_at(start), s.source_time_at(start));
                assert_eq!(v.speed, s.speed);
            }
        }
        assert_eq!(fx.clip(b).source_in, f(360) + f(5).scale(speed));
        let loaded = Project::from_json(&fx.p.to_json().unwrap()).unwrap();
        assert_eq!(loaded.sequence(0), Some(fx.seq()));
        for ids in transitions {
            assert_eq!(ids.len(), 2);
            assert!(ids.iter().all(|&id| fx.seq().transition_span(id).is_some()));
        }
    }
}

#[test]
fn ripple_follows_links_from_each_tracks_own_cut() {
    let rate = FrameRate::new(30000, 1001);
    let mut fx = Fx::new(rate);
    let (picture, sound) = fx.append_av(10, 8);
    fx.edit(trim(sound, Edge::Out, secs(-5)));
    // Both of these linked pairs end before the primary picture cut at eight.
    // A1's first moving clip pulls A2 along, which in turn pulls V2 along.
    let pair = fx
        .edit(Edit::Append {
            tracks: vec![fx.a1, fx.a2],
            clip: fx.shot(20, 1),
        })
        .clips;
    let next = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2, fx.v2],
            clip: fx.shot(30, 1),
        })
        .clips;
    let delta = rate.time_of_frame(7);
    let edit = ripple(picture, Edge::Out, delta, true);
    fx.set_locked(fx.v2, true);
    assert_eq!(fx.p.preview(0, &edit), Err(EditError::TrackLocked(fx.v2)));
    fx.refuse(edit.clone(), EditError::TrackLocked(fx.v2));
    fx.set_locked(fx.v2, false);
    let (preview, created) = fx.p.preview(0, &edit).unwrap();
    assert_eq!(fx.edit(edit), created);
    assert_eq!(*fx.seq(), preview);
    for (ids, start) in [(pair, secs(3)), (next, secs(4))] {
        for id in ids {
            assert_eq!(fx.clip(id).timeline_start, start + delta);
        }
    }
}

#[test]
fn linked_ripple_includes_earlier_sound_on_a_following_track() {
    let mut fx = fx();
    let a = fx.append_on(fx.v1, fx.shot(10, 4));
    let (b, sound) = fx.append_av(20, 4);
    fx.edit(trim(sound, Edge::In, secs(-1)));
    fx.edit(ripple(a, Edge::In, t(1, 3), true));
    assert_eq!(fx.clip(b).timeline_start, t(11, 3));
    assert_eq!(fx.clip(sound).timeline_start, t(8, 3));
    assert_eq!(fx.clip(sound).source_time_at(t(11, 3)), Some(secs(20)));
}

#[test]
fn a_ripple_cannot_jump_over_a_stationary_clip_on_a_following_track() {
    let mut fx = fx();
    let a = fx.append_on(fx.v1, fx.shot(10, 8));
    let stays = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.a1],
            at: secs(5),
            clip: fx.shot(1, 1),
        })
        .clips[0];
    let (_, follows) = fx.append_av(20, 1);
    fx.refuse(
        ripple(a, Edge::Out, secs(-5), true),
        EditError::Overlap {
            track: fx.a1,
            first: stays,
            second: follows,
        },
    );
}

#[test]
fn a_linked_ripple_cannot_open_an_internal_cut_or_leave_a_partner_behind() {
    let mut fx = fx();
    let (picture, sound) = fx.append_av(10, 8);
    fx.edit(Edit::Split {
        clip: picture,
        at: secs(4),
        with_linked: false,
    });
    let cut = fx.add_transition(picture, TransitionSpec::cross_dissolve(secs(1)), false)[0];
    let edit = ripple(sound, Edge::Out, secs(-1), true);
    assert_eq!(
        fx.p.preview(0, &edit),
        Err(EditError::RippleConflict(fx.v1))
    );
    fx.refuse(edit, EditError::RippleConflict(fx.v1));
    assert!(fx.seq().transition(cut).is_some());

    // The later picture's partner precedes the trimmed sound, so moving it would
    // require moving the cut that the ripple must keep anchored.
    let mut fx = self::fx();
    let earlier = fx.append_on(fx.a1, fx.shot(1, 1));
    let (middle, _) = fx.append_av(10, 4);
    let later = fx.append_on(fx.v1, fx.shot(20, 1));
    fx.edit(Edit::Link {
        clips: vec![earlier, later],
    });
    fx.refuse(
        ripple(middle, Edge::Out, secs(-1), true),
        EditError::RippleConflict(fx.a1),
    );
}

/// Without its sound, a picture can't ripple past sound that stays: the later sound would
/// slide over it.
#[test]
fn ripple_trims_refuse_to_break_sync() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    let (_, ab) = fx.append_av(30, 4);
    fx.refuse(
        ripple(va, Edge::Out, secs(-1), false),
        EditError::Overlap {
            track: fx.a1,
            first: aa,
            second: ab,
        },
    );
    // Lengthening the picture alone pushes the later sound along and leaves a gap in sound.
    fx.edit(ripple(va, Edge::Out, secs(1), false));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 5), (5, 9)]));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 4), (5, 9)]));
}

#[test]
fn ripple_trims_keep_the_transitions_on_the_cuts() {
    let mut fx = fx();
    let (va, _) = fx.append_av(10, 4);
    let (vb, _) = fx.append_av(30, 4);
    fx.append_av(50, 4);
    let dissolve = fx.add_transition(va, TransitionSpec::cross_dissolve(secs(1)), true);
    let dip = fx.add_transition(
        vb,
        TransitionSpec::new(TransitionKind::DipToBlack, secs(1)),
        true,
    );
    let all = [dissolve.clone(), dip.clone()].concat();
    assert_eq!(all.len(), 4);
    let half = t(1, 2);
    let check = |fx: &Fx, first: Time, second: Time| {
        for (ids, cut) in [(&dissolve, first), (&dip, second)] {
            for &id in ids {
                assert_eq!(
                    fx.seq().transition_span(id),
                    Some(cut - half..cut + half),
                    "{id}"
                );
            }
        }
    };
    // The trimmed edge's transition stays on its cut, which moves with the edge.
    for (edit, first, second) in [
        (ripple(va, Edge::Out, secs(1), true), secs(5), secs(9)),
        (ripple(vb, Edge::In, secs(1), true), secs(5), secs(8)),
        (ripple(vb, Edge::Out, t(-1, 3), true), secs(5), t(23, 3)),
        (ripple(va, Edge::Out, t(-7, 3), true), t(8, 3), t(16, 3)),
    ] {
        let created = fx.edit(edit);
        assert!(created.removed_transitions.is_empty());
        check(&fx, first, second);
    }
    for _ in 0..4 {
        assert!(fx.p.undo());
    }
    check(&fx, secs(4), secs(8));
}

#[test]
fn ripple_trims_are_refused_where_the_handles_run_out() {
    let mut fx = fx();
    let (v1, shot) = (fx.v1, fx.shot);
    // The outgoing clip ends 2 s before the end of the 60 s file; the incoming one starts
    // 1 s into it. A 2 s dissolve centered on the cut needs 1 s of each.
    let a = fx.append_on(v1, NewClip::new(shot, secs(50), secs(8)));
    let b = fx.append_on(v1, NewClip::new(shot, secs(1), secs(4)));
    let id = fx.add_transition(a, TransitionSpec::cross_dissolve(secs(2)), false)[0];

    let err = fx.refused(ripple(a, Edge::Out, t(3, 2), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::Out, needed, available }
            if transition == id && clip == a && needed == secs(1) && available == t(1, 2)),
        "{err:?}"
    );
    assert!(matches!(
        fx.refused(ripple(a, Edge::Out, t(5, 2), true)),
        EditError::OutsideMedia { .. }
    ));
    let err = fx.refused(ripple(b, Edge::In, t(-1, 2), true));
    assert!(
        matches!(err, EditError::NotEnoughHandles { transition, clip, edge: Edge::In, needed, available }
            if transition == id && clip == b && needed == secs(1) && available == t(1, 2)),
        "{err:?}"
    );
    assert!(matches!(
        fx.refused(ripple(b, Edge::In, t(-3, 2), true)),
        EditError::OutsideMedia { .. }
    ));
    // Each clip must hold its half of the dissolve, and keep a length.
    let err = fx.refused(ripple(a, Edge::Out, t(-15, 2), false));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, clip } if transition == id && clip == a),
        "{err:?}"
    );
    let err = fx.refused(ripple(b, Edge::In, t(7, 2), false));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, clip } if transition == id && clip == b),
        "{err:?}"
    );
    fx.refuse(ripple(b, Edge::In, secs(4), false), EditError::EmptyClip);
    fx.refuse(ripple(a, Edge::Out, secs(-8), false), EditError::EmptyClip);
    // Up to the last frame of handle, the trim goes through and keeps the dissolve.
    fx.edit(ripple(a, Edge::Out, secs(1), false));
    assert_eq!(fx.seq().transition_span(id), Some(secs(8)..secs(10)));
    assert_eq!(fx.clip(b).timeline_start, secs(9));
    fx.edit(ripple(b, Edge::In, secs(3), false));
    assert_eq!(
        fx.clip(b).duration,
        secs(1),
        "just its half of the dissolve"
    );
    assert_eq!(fx.seq().transition_span(id), Some(secs(8)..secs(10)));
}

/// At 23.976 and 29.97 fps, between clips at 3/2 and 2/3 speed with a dissolve and a
/// start-at-cut dip: rippling by whole frames and by a third of a second leaves the trimmed
/// clip showing the same frames where it still plays and moves every later frame by exactly
/// the change, handles included. Undo restores the sequence exactly (checked by `Fx::edit`).
#[test]
fn ripple_trims_keep_every_frame_at_fractional_rates_and_speeds() {
    for rate in [FrameRate::new(24000, 1001), FrameRate::new(30000, 1001)] {
        let f = |n| rate.time_of_frame(n);
        let mut fx = Fx::new(rate);
        let (v1, shot) = (fx.v1, fx.shot);
        let a = fx.append_on(v1, NewClip::new(shot, f(240), f(96)));
        let b = fx.append_on(v1, NewClip::new(shot, f(720), f(96)));
        let c = fx.append_on(v1, NewClip::new(shot, f(1000), f(96)));
        fx.set_speed(a, Rational::new(3, 2));
        fx.set_speed(b, Rational::new(2, 3));
        let dissolve = fx.add_transition(a, TransitionSpec::cross_dissolve(f(11)), false)[0];
        let dip = TransitionSpec::new(TransitionKind::DipToBlack, f(7))
            .with_alignment(Alignment::StartAtCut);
        let dip = fx.add_transition(b, dip, false)[0];
        for (clip, edge, delta) in [
            (a, Edge::Out, f(7)),
            (a, Edge::Out, -f(13)),
            (a, Edge::Out, t(1, 3)),
            (b, Edge::In, f(5)),
            (b, Edge::In, -f(9)),
            (b, Edge::In, t(-1, 3)),
            (b, Edge::Out, t(1, 3)),
            (c, Edge::In, f(3)),
        ] {
            let before = [a, b, c].map(|id| fx.clip(id).clone());
            let end = fx.seq().track(v1).unwrap().end();
            let frames = 0..rate.frame_at(end, Rounding::Up) + 30;
            fx.edit(ripple(clip, edge, delta, false));
            let shift = if edge == Edge::Out { delta } else { -delta };
            assert_eq!(fx.seq().track(v1).unwrap().end(), end + shift);
            assert!(fx.seq().transition(dissolve).is_some());
            assert!(fx.seq().transition(dip).is_some());
            // How far later on the timeline each clip now shows its old frames.
            let trimmed = [a, b, c].iter().position(|&id| id == clip).unwrap();
            let offset = |i: usize| match edge {
                Edge::Out if i > trimmed => shift,
                Edge::In if i >= trimmed => shift,
                _ => Time::ZERO,
            };
            let shown = fx.shown(frames.clone());
            assert!(shown.len() > 200, "{}", shown.len());
            for (n, id, source) in shown {
                let i = [a, b, c].iter().position(|&x| x == id).unwrap();
                assert_eq!(
                    source,
                    mapped(&before[i], f(n), offset(i)),
                    "{rate}: frame {n} of {id} after {edge:?} by {delta:?}"
                );
            }
        }
    }
}

#[test]
fn ripple_trims_of_generators_have_no_limits() {
    let mut fx = fx();
    let v2 = fx.v2;
    let title = |text| Generator::title(1, json!({ "text": text }));
    let first = fx.append_generator(v2, title("One"), secs(3));
    let second = fx.append_generator(v2, title("Two"), secs(2));
    let color = fx.append_generator(v2, Generator::solid_color([0.1, 0.2, 0.3]), secs(2));
    fx.add_transition(first, TransitionSpec::cross_dissolve(secs(2)), false);
    let dip = TransitionSpec::new(TransitionKind::DipToWhite, secs(1));
    fx.add_transition(second, dip, false);
    // Before the start of their clocks and far past any length.
    fx.edit(ripple(second, Edge::In, secs(-5), false));
    assert_eq!(fx.clip(second).source_in, secs(-5));
    assert_eq!(fx.spans(v2), spans(&[(0, 3), (3, 10), (10, 12)]));
    fx.edit(ripple(first, Edge::Out, secs(100), false));
    assert_eq!(fx.clip(color).timeline_start, secs(110));
    // A file clip under them stays: V1 is not linked to anything on V2.
    let v1 = fx.v1;
    let shot = fx.shot(0, 30);
    let under = fx.append_on(v1, shot);
    fx.edit(ripple(first, Edge::Out, secs(-90), false));
    assert_eq!(fx.clip(under).timeline_start, secs(0));
    assert_eq!(fx.clip(color).timeline_start, secs(20));
}

#[test]
fn ripple_trims_respect_locked_tracks() {
    let mut fx = fx();
    let music = NewClip::new(fx.music, secs(0), secs(30));
    let a2 = fx.a2;
    fx.append_on(a2, music);
    let (va, _) = fx.append_av(10, 4);
    fx.append_av(30, 4);
    // Unlinked music on a locked track stays where it is: it does not block the trim.
    fx.set_locked(a2, true);
    fx.edit(ripple(va, Edge::Out, secs(-1), true));
    // The linked sound's track is locked: refused, with or without trimming the sound too.
    let a1 = fx.a1;
    fx.set_locked(a1, true);
    fx.refuse(
        ripple(va, Edge::Out, secs(-1), true),
        EditError::TrackLocked(a1),
    );
    fx.refuse(
        ripple(va, Edge::Out, secs(1), false),
        EditError::TrackLocked(a1),
    );
    fx.set_locked(a1, false);
    let v1 = fx.v1;
    fx.set_locked(v1, true);
    fx.refuse(
        ripple(va, Edge::In, secs(1), true),
        EditError::TrackLocked(v1),
    );
    fx.set_locked(v1, false);
    fx.edit(ripple(va, Edge::In, secs(1), true));
}

#[test]
fn ripple_trims_name_an_existing_clip() {
    let mut fx = fx();
    let ghost = ClipId(9999);
    fx.refuse(
        ripple(ghost, Edge::Out, secs(1), true),
        EditError::NoSuchClip(ghost),
    );
    fx.refuse(
        ripple(ghost, Edge::Out, Time::ZERO, true),
        EditError::NoSuchClip(ghost),
    );
}

/// With linked selection off, a ripple that would leave a split edit's sound behind its
/// picture is refused, whichever edit ripples; trimming the named clip on its own stays
/// allowed, and so does every ripple that moves each linked pair as one.
#[test]
fn unlinked_ripples_never_leave_a_split_edit_behind() {
    let mut fx = fx();
    let (va, _) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    let (vc, ac) = fx.append_av(50, 4);
    // A J-cut into C: its sound starts a second before its picture.
    fx.edit(trim(ab, Edge::Out, secs(-1)));
    fx.edit(trim(ac, Edge::In, secs(-1)));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 4), (4, 7), (7, 12)]));
    let breaks = EditError::BreaksSync {
        moved: vc,
        partner: ac,
    };
    // Trimming B's picture alone would move C's picture but not its sound, which starts
    // before B's cut.
    for edit in [
        ripple(vb, Edge::Out, secs(1), false),
        ripple(vb, Edge::Out, secs(-1), false),
        ripple(vb, Edge::In, secs(-1), false),
        // So would closing B's gap, or slowing B down, without its sound.
        Edit::RippleDelete {
            clip: vb,
            with_linked: false,
        },
        Edit::SetSpeed {
            clip: vb,
            speed: Rational::from_int(2),
            ripple: true,
            with_linked: false,
        },
    ] {
        assert_eq!(fx.p.preview(0, &edit), Err(breaks.clone()), "{edit:?}");
        fx.refuse(edit, breaks.clone());
    }
    assert!(breaks.to_string().contains("out of sync"), "{breaks}");
    // With its sound, the J-cut moves as one.
    fx.edit(ripple(vb, Edge::Out, secs(1), true));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 4), (4, 9), (9, 13)]));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 4), (4, 8), (8, 13)]));
    // A's picture alone may get longer than its sound: everything after it moves as one.
    fx.edit(ripple(va, Edge::Out, secs(1), false));
    assert_eq!(fx.spans(fx.v1), spans(&[(0, 5), (5, 10), (10, 14)]));
    assert_eq!(fx.spans(fx.a1), spans(&[(0, 4), (5, 9), (9, 14)]));
    assert_eq!(
        fx.clip(vc).timeline_start - fx.clip(ac).timeline_start,
        secs(1),
        "the J-cut keeps its lead"
    );
    // And B's picture alone may show other first frames when C's split edit moves as one.
    fx.edit(ripple(vb, Edge::In, secs(-1), true));
    fx.edit(ripple(va, Edge::In, secs(1), false));
    assert_eq!(fx.clip(va).source_in, secs(11));
    assert_eq!(
        fx.clip(vc).timeline_start - fx.clip(ac).timeline_start,
        secs(1)
    );
}
