//! Transitions: adding, changing and removing them, handle limits, linked sound, and what every
//! other edit does to them.

mod common;

use std::time::Instant;

use common::{Fx, assert_linear, secs, t};
use fc_core::{ClipId, FrameRate, Rational, TrackId};
use fc_timeline::{
    Alignment, Edge, Edit, EditError, Generator, NewClip, Placement, Project, TrackFlags,
    TrackKind, TransitionId, TransitionKind, TransitionSpec,
};
use serde_json::json;

fn fx() -> Fx {
    Fx::new(FrameRate::FPS_24)
}

fn dissolve(seconds: i64) -> TransitionSpec {
    TransitionSpec::cross_dissolve(secs(seconds))
}

/// Appends `clip` on `track` alone.
fn append_clip(fx: &mut Fx, track: TrackId, clip: NewClip) -> ClipId {
    fx.edit(Edit::Append {
        tracks: vec![track],
        clip,
    })
    .clips[0]
}

/// Appends `dur` seconds of the shot from source second `src` on `track` alone.
fn append(fx: &mut Fx, track: TrackId, src: i64, dur: i64) -> ClipId {
    let clip = fx.shot(src, dur);
    append_clip(fx, track, clip)
}

/// Two 4 s shots on V1 meeting at 4 s, with plenty of handles: (outgoing, incoming).
fn pair(fx: &mut Fx) -> (ClipId, ClipId) {
    let v1 = fx.v1;
    (append(fx, v1, 10, 4), append(fx, v1, 30, 4))
}

fn add(fx: &mut Fx, clip: ClipId, spec: TransitionSpec) -> TransitionId {
    fx.edit(Edit::AddTransition {
        clip,
        transition: spec,
        with_linked: true,
    })
    .transitions[0]
}

fn transitions(fx: &Fx, track: TrackId) -> Vec<TransitionId> {
    let track = fx.seq().track(track).unwrap();
    track.transitions().iter().map(|tr| tr.id).collect()
}

fn add_edit(clip: ClipId, spec: TransitionSpec, with_linked: bool) -> Edit {
    Edit::AddTransition {
        clip,
        transition: spec,
        with_linked,
    }
}

/// Expects `edit` to be refused for lack of handles at `edge` of `clip`, needing `needed`
/// with `available` there.
fn refuse_handles(
    fx: &mut Fx,
    edit: Edit,
    clip: ClipId,
    edge: Edge,
    needed: fc_core::Time,
    available: fc_core::Time,
) {
    let err = fx.refused(edit);
    assert!(
        matches!(
            err,
            EditError::NotEnoughHandles { clip: c, edge: e, needed: n, available: a, .. }
                if c == clip && e == edge && n == needed && a == available
        ),
        "{err:?}"
    );
}

fn refuse_fit(fx: &mut Fx, edit: Edit, clip: ClipId) {
    let err = fx.refused(edit);
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { clip: c, .. } if c == clip),
        "{err:?}"
    );
}

#[test]
fn add_change_and_remove_are_undo_steps() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    let created = fx.edit(add_edit(a, dissolve(1), true));
    assert_eq!(created.transitions.len(), 1, "no linked sound here");
    assert!(created.clips.is_empty() && created.removed_transitions.is_empty());
    let id = created.transitions[0];
    assert_eq!(fx.p.undo_label(), Some("Add transition"));
    let tr = fx.seq().transition(id).unwrap();
    assert_eq!((tr.from, tr.to), (a, b));
    assert_eq!(tr.kind, TransitionKind::CrossDissolve);
    assert_eq!(tr.alignment, Alignment::Center);
    assert_eq!(tr.around_cut(), (t(1, 2), t(1, 2)));
    assert_eq!(tr.span(secs(4)), t(7, 2)..t(9, 2));
    assert_eq!(fx.seq().transition_span(id), Some(t(7, 2)..t(9, 2)));
    let track = fx.seq().track(fx.v1).unwrap();
    assert_eq!(track.transition_from(a).unwrap().id, id);
    assert_eq!(track.transition_to(b).unwrap().id, id);
    assert!(track.transition_from(b).is_none());

    let dip = TransitionSpec::new(TransitionKind::DipToBlack, secs(2))
        .with_alignment(Alignment::StartAtCut);
    fx.edit(Edit::SetTransition {
        transition: id,
        spec: dip.clone(),
        with_linked: true,
    });
    assert_eq!(fx.p.undo_label(), Some("Change transition"));
    assert_eq!(fx.seq().transition(id).unwrap().spec(), dip);
    assert_eq!(fx.seq().transition_span(id), Some(secs(4)..secs(6)));
    let white = TransitionSpec::new(TransitionKind::DipToWhite, secs(1))
        .with_alignment(Alignment::EndAtCut);
    fx.edit(Edit::SetTransition {
        transition: id,
        spec: white.clone(),
        with_linked: false,
    });
    assert_eq!(fx.seq().transition_span(id), Some(secs(3)..secs(4)));
    // Setting the same values changes nothing and adds no undo step.
    let label = fx.p.undo_label();
    fx.apply(Edit::SetTransition {
        transition: id,
        spec: white,
        with_linked: false,
    })
    .unwrap();
    assert_eq!(fx.p.undo_label(), label);
    assert!(fx.p.undo());
    assert!(fx.p.redo());

    let removed = fx.edit(Edit::RemoveTransition {
        transition: id,
        with_linked: true,
    });
    assert_eq!(removed.removed_transitions, [id]);
    assert_eq!(fx.p.undo_label(), Some("Remove transition"));
    assert!(fx.seq().transition(id).is_none());
    assert!(transitions(&fx, fx.v1).is_empty());
}

#[test]
fn transitions_need_two_meeting_clips() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    fx.refuse(add_edit(b, dissolve(1), false), EditError::NotAdjacent(b));
    let c = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.v1],
            at: secs(10),
            clip: fx.shot(40, 2),
        })
        .clips[0];
    // A gap between b and c.
    fx.refuse(add_edit(b, dissolve(1), false), EditError::NotAdjacent(b));
    fx.refuse(add_edit(a, dissolve(0), false), EditError::EmptyTransition);
    let negative = TransitionSpec::cross_dissolve(secs(-1));
    fx.refuse(add_edit(a, negative, false), EditError::EmptyTransition);
    let id = add(&mut fx, a, dissolve(1));
    fx.refuse(
        add_edit(a, dissolve(2), false),
        EditError::TransitionExists(id),
    );
    let ghost = TransitionId(9999);
    fx.refuse(
        Edit::SetTransition {
            transition: ghost,
            spec: dissolve(1),
            with_linked: false,
        },
        EditError::NoSuchTransition(ghost),
    );
    fx.refuse(
        Edit::RemoveTransition {
            transition: ghost,
            with_linked: false,
        },
        EditError::NoSuchTransition(ghost),
    );
    fx.refuse(
        Edit::SetTransition {
            transition: id,
            spec: dissolve(0),
            with_linked: false,
        },
        EditError::EmptyTransition,
    );
    let ghost_clip = ClipId(4242);
    fx.refuse(
        add_edit(ghost_clip, dissolve(1), false),
        EditError::NoSuchClip(ghost_clip),
    );
    assert_eq!(fx.ids(fx.v1), [a, b, c]);
}

#[test]
fn transitions_are_limited_to_handles_before_the_in_point() {
    // The incoming shot starts at the first frame of its file.
    let mut fx = fx();
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    let b = append(&mut fx, v1, 0, 4);
    let edit = add_edit(a, dissolve(1), false);
    refuse_handles(&mut fx, edit, b, Edge::In, t(1, 2), secs(0));
    // Starting at the cut needs nothing before b's in point.
    let start = dissolve(1).with_alignment(Alignment::StartAtCut);
    let id = add(&mut fx, a, start);
    let edit = Edit::SetTransition {
        transition: id,
        spec: dissolve(1).with_alignment(Alignment::EndAtCut),
        with_linked: false,
    };
    refuse_handles(&mut fx, edit, b, Edge::In, secs(1), secs(0));
}

#[test]
fn transitions_are_limited_to_handles_after_the_out_point() {
    // The outgoing shot ends at the last frame of its 60 s file.
    let mut fx = fx();
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 56, 4);
    append(&mut fx, v1, 30, 4);
    let edit = add_edit(a, dissolve(1), false);
    refuse_handles(&mut fx, edit, a, Edge::Out, t(1, 2), secs(0));
    add(&mut fx, a, dissolve(1).with_alignment(Alignment::EndAtCut));

    // One second of handle: a centered two-second dissolve fits exactly; starting at the cut
    // it does not.
    let mut fx = self::fx();
    let a = append(&mut fx, v1, 55, 4);
    append(&mut fx, v1, 30, 4);
    let id = add(&mut fx, a, dissolve(2));
    let edit = Edit::SetTransition {
        transition: id,
        spec: dissolve(2).with_alignment(Alignment::StartAtCut),
        with_linked: false,
    };
    refuse_handles(&mut fx, edit, a, Edge::Out, secs(2), secs(1));
}

#[test]
fn handles_are_measured_at_clip_speed() {
    // At double speed, two source seconds after the out point last one timeline second.
    let mut fx = fx();
    let v1 = fx.v1;
    let fast = fx.shot(50, 4).with_speed(Rational::from_int(2));
    let a = append_clip(&mut fx, v1, fast);
    assert_eq!(fx.clip(a).source_range(), secs(50)..secs(58));
    append(&mut fx, v1, 30, 4);
    let start = |s| dissolve(s).with_alignment(Alignment::StartAtCut);
    refuse_handles(
        &mut fx,
        add_edit(a, start(2), false),
        a,
        Edge::Out,
        secs(2),
        secs(1),
    );
    add(&mut fx, a, start(1));
}

#[test]
fn media_of_unknown_length_and_generators_have_no_tail_limit() {
    let mut fx = fx();
    let a1 = fx.a1;
    let music = fx.music;
    let a = append_clip(&mut fx, a1, NewClip::new(music, secs(0), secs(4)));
    append_clip(&mut fx, a1, NewClip::new(music, secs(100), secs(4)));
    add(
        &mut fx,
        a,
        dissolve(4).with_alignment(Alignment::StartAtCut),
    );

    // Generators have handles on both sides: the incoming title's clock simply starts earlier.
    let v2 = fx.v2;
    let title = |text: &str| Edit::PlaceGenerator {
        tracks: vec![v2],
        placement: Placement::Append,
        generator: Generator::title(1, json!({ "text": text })),
        duration: secs(3),
    };
    let first = fx.edit(title("One")).clips[0];
    let second = fx.edit(title("Two")).clips[0];
    assert_eq!(fx.clip(second).source_in, secs(0));
    add(&mut fx, first, dissolve(2));
    let m = fx.seq().composite_at(t(5, 2));
    let fc_timeline::LayerContent::Transition(tr) = &m.layers[0].content else {
        panic!("{m:?}");
    };
    assert_eq!(tr.incoming.clip, second);
    assert_eq!(tr.incoming.source_time, t(-1, 2));
    assert_eq!(tr.outgoing.source_time, t(5, 2));
}

#[test]
fn transitions_must_fit_their_clips() {
    let mut fx = fx();
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    let m = append(&mut fx, v1, 20, 1);
    append(&mut fx, v1, 30, 4);
    let first = add(&mut fx, a, dissolve(1));
    // Half a second of each transition on the one-second clip: it just fits.
    add(&mut fx, m, dissolve(1));
    let longer = Edit::SetTransition {
        transition: first,
        spec: TransitionSpec::cross_dissolve(t(3, 2)),
        with_linked: false,
    };
    refuse_fit(&mut fx, longer, m);
    let mut fx = self::fx();
    let a = append(&mut fx, v1, 10, 4);
    let m = append(&mut fx, v1, 20, 1);
    let edit = add_edit(a, dissolve(2).with_alignment(Alignment::StartAtCut), false);
    refuse_fit(&mut fx, edit, m);
}

#[test]
fn linked_sound_gets_a_matching_crossfade() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    let (vb, ab) = fx.append_av(30, 4);
    let created = fx.edit(add_edit(va, dissolve(1), true));
    let [video, audio] = created.transitions[..] else {
        panic!("{created:?}");
    };
    let sound = fx.seq().transition(audio).unwrap();
    assert_eq!((sound.from, sound.to), (aa, ab));
    assert_eq!(sound.spec(), dissolve(1));
    assert_eq!(transitions(&fx, fx.a1), [audio]);
    assert_eq!(
        fx.seq()
            .track(fx.v1)
            .unwrap()
            .transition_from(va)
            .unwrap()
            .to,
        vb
    );

    let dip = TransitionSpec::new(TransitionKind::DipToBlack, secs(2));
    fx.edit(Edit::SetTransition {
        transition: video,
        spec: dip.clone(),
        with_linked: true,
    });
    assert_eq!(fx.seq().transition(audio).unwrap().spec(), dip);
    // Without the link, only the named one changes.
    fx.edit(Edit::SetTransition {
        transition: audio,
        spec: dissolve(1),
        with_linked: false,
    });
    assert_eq!(fx.seq().transition(video).unwrap().spec(), dip);
    let removed = fx.edit(Edit::RemoveTransition {
        transition: audio,
        with_linked: true,
    });
    assert_eq!(removed.removed_transitions, [audio, video]);

    // Sound first works the same way; without the link only the named cut gets one.
    let created = fx.edit(add_edit(aa, dissolve(1), true));
    assert_eq!(created.transitions.len(), 2);
    assert!(fx.p.undo());
    let created = fx.edit(add_edit(va, dissolve(1), false));
    assert_eq!(created.transitions.len(), 1);
    assert!(transitions(&fx, fx.a1).is_empty());
    assert!(fx.p.undo());

    // A linked cut that already has a transition keeps it.
    let own = fx.edit(add_edit(aa, dissolve(2), false)).transitions[0];
    let created = fx.edit(add_edit(va, dissolve(1), true));
    assert_eq!(created.transitions.len(), 1);
    assert_eq!(fx.seq().transition(own).unwrap().spec(), dissolve(2));
}

#[test]
fn linked_sound_without_handles_refuses_the_linked_edit() {
    let mut fx = fx();
    let (v1, a1) = (fx.v1, fx.a1);
    let va = append(&mut fx, v1, 10, 4);
    let aa = append(&mut fx, a1, 10, 4);
    let vb = append(&mut fx, v1, 30, 4);
    // The sound of the second shot starts at the first frame of its file.
    let ab = append(&mut fx, a1, 0, 4);
    fx.edit(Edit::Link {
        clips: vec![va, aa],
    });
    fx.edit(Edit::Link {
        clips: vec![vb, ab],
    });
    refuse_handles(
        &mut fx,
        add_edit(va, dissolve(1), true),
        ab,
        Edge::In,
        t(1, 2),
        secs(0),
    );
    fx.edit(add_edit(va, dissolve(1), false));
}

#[test]
fn trims_away_from_the_cut_remove_the_transition() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    let id = add(&mut fx, a, dissolve(1));
    for (clip, edge, delta) in [(a, Edge::Out, -1), (b, Edge::In, 1)] {
        let created = fx.edit(Edit::Trim {
            clip,
            edge,
            delta: secs(delta),
            with_linked: true,
        });
        assert_eq!(created.removed_transitions, [id]);
        assert!(transitions(&fx, fx.v1).is_empty());
        assert!(fx.p.undo());
        assert_eq!(transitions(&fx, fx.v1), [id]);
    }
    // Extending into the other clip overlaps it, as without a transition.
    fx.refuse(
        Edit::Trim {
            clip: a,
            edge: Edge::Out,
            delta: secs(1),
            with_linked: true,
        },
        EditError::Overlap {
            track: fx.v1,
            first: a,
            second: b,
        },
    );
}

#[test]
fn trims_of_the_far_edge_keep_the_transition_while_it_fits() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    let id = add(&mut fx, a, dissolve(1));
    let trim = |clip, edge, delta| Edit::Trim {
        clip,
        edge,
        delta,
        with_linked: true,
    };
    // a keeps half a second for the transition.
    let created = fx.edit(trim(a, Edge::In, t(7, 2)));
    assert!(created.removed_transitions.is_empty());
    assert_eq!(fx.spans(fx.v1)[0], (t(7, 2), secs(4)));
    refuse_fit(&mut fx, trim(a, Edge::In, t(1, 24)), a);
    fx.edit(trim(b, Edge::Out, t(-7, 2)));
    refuse_fit(&mut fx, trim(b, Edge::Out, t(-1, 24)), b);
    // Lengthening the far edge again is fine.
    fx.edit(trim(a, Edge::In, secs(-3)));
    assert_eq!(transitions(&fx, fx.v1), [id]);
}

#[test]
fn splits_hand_the_transition_to_the_right_piece() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    let id = add(&mut fx, a, dissolve(1));
    let split = |clip, at| Edit::Split {
        clip,
        at,
        with_linked: true,
    };
    let right = fx.edit(split(a, secs(1))).clips[0];
    let tr = fx.seq().transition(id).unwrap();
    assert_eq!((tr.from, tr.to), (right, b));
    assert_eq!(fx.seq().transition_span(id), Some(t(7, 2)..t(9, 2)));
    // A cut inside the transition leaves a piece too short for it.
    let err = fx.refused(split(right, t(15, 4)));
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, .. } if transition == id),
        "{err:?}"
    );
    refuse_fit(&mut fx, split(b, t(17, 4)), b);
    // Outside its span, splitting the incoming clip changes nothing for it.
    fx.edit(split(b, secs(6)));
    assert_eq!(fx.seq().transition(id).unwrap().to, b);
    assert_eq!(transitions(&fx, fx.v1), [id]);
}

#[test]
fn deletes_remove_transitions_on_both_sides() {
    let mut fx = fx();
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    let b = append(&mut fx, v1, 20, 4);
    let c = append(&mut fx, v1, 30, 4);
    let first = add(&mut fx, a, dissolve(1));
    let second = add(&mut fx, b, dissolve(1));
    let created = fx.edit(Edit::RippleDelete {
        clip: b,
        with_linked: true,
    });
    assert_eq!(created.removed_transitions, [first, second]);
    // The neighbours now meet, with a plain cut.
    assert_eq!(fx.spans(v1), [(secs(0), secs(4)), (secs(4), secs(8))]);
    assert!(transitions(&fx, v1).is_empty());
    assert!(fx.p.undo());
    let created = fx.edit(Edit::Delete {
        clips: vec![c],
        with_linked: true,
    });
    assert_eq!(created.removed_transitions, [second]);
    assert_eq!(transitions(&fx, v1), [first]);
    assert!(fx.p.undo());
    // Rippling material after both transitions keeps them.
    let d = append(&mut fx, v1, 40, 2);
    fx.edit(Edit::Insert {
        tracks: vec![v1],
        at: secs(1),
        clip: fx.shot(50, 1),
    });
    fx.edit(Edit::RippleDelete {
        clip: d,
        with_linked: true,
    });
    assert_eq!(transitions(&fx, v1), [first, second]);
}

#[test]
fn moves_remove_transitions_unless_both_clips_move() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    let id = add(&mut fx, a, dissolve(1));
    let created = fx.edit(Edit::Move {
        clip: b,
        to: secs(10),
        track: None,
        with_linked: true,
    });
    assert_eq!(created.removed_transitions, [id]);
    assert!(fx.p.undo());
    let created = fx.edit(Edit::Move {
        clip: b,
        to: secs(4),
        track: Some(fx.v2),
        with_linked: true,
    });
    assert_eq!(created.removed_transitions, [id]);
    assert!(fx.seq().transition(id).is_none());
    assert!(fx.p.undo());
    // Linked together, both clips move as one and keep meeting.
    fx.edit(Edit::Link { clips: vec![a, b] });
    let created = fx.edit(Edit::Move {
        clip: a,
        to: secs(10),
        track: None,
        with_linked: true,
    });
    assert!(created.removed_transitions.is_empty());
    assert_eq!(fx.seq().transition_span(id), Some(t(27, 2)..t(29, 2)));
}

#[test]
fn inserts_and_overwrites_follow_the_clips() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    let id = add(&mut fx, a, dissolve(1));
    let v1 = fx.v1;
    let insert = |fx: &Fx, at| Edit::Insert {
        tracks: vec![v1],
        at,
        clip: fx.shot(50, 1),
    };
    // At the cut: the inserted clip comes between them.
    let created = fx.edit(insert(&fx, secs(4)));
    assert_eq!(created.removed_transitions, [id]);
    assert!(fx.p.undo());
    // Inside the transition: the piece left before the cut is too short.
    let edit = insert(&fx, t(15, 4));
    let err = fx.refused(edit);
    assert!(
        matches!(err, EditError::TransitionDoesNotFit { transition, .. } if transition == id),
        "{err:?}"
    );
    // Earlier in a: the right piece of the split takes the transition and moves with b.
    let new = fx.edit(insert(&fx, secs(1))).clips[0];
    let ids = fx.ids(v1);
    assert_eq!(ids[0], a);
    assert_eq!(ids[1], new);
    assert_eq!(fx.seq().transition(id).unwrap().from, ids[2]);
    assert_eq!(fx.seq().transition_span(id), Some(t(9, 2)..t(11, 2)));
    assert!(fx.p.undo());

    // Overwriting across the cut separates the clips.
    let created = fx.edit(Edit::Overwrite {
        tracks: vec![v1],
        at: secs(3),
        clip: fx.shot(50, 2),
    });
    assert_eq!(created.removed_transitions, [id]);
    assert!(fx.p.undo());
    // Overwriting the middle of a hands the transition to its right piece.
    let new = fx
        .edit(Edit::Overwrite {
            tracks: vec![v1],
            at: secs(1),
            clip: fx.shot(50, 1),
        })
        .clips[0];
    let ids = fx.ids(v1);
    assert_eq!(ids[..2], [a, new]);
    assert_eq!(fx.seq().transition(id).unwrap().from, ids[2]);
    assert_eq!(fx.seq().transition(id).unwrap().to, b);
}

#[test]
fn speed_changes_keep_transitions_that_still_have_handles() {
    let mut fx = fx();
    let (a, b) = pair(&mut fx);
    let id = add(&mut fx, a, dissolve(1));
    let speed = |speed, ripple| Edit::SetSpeed {
        clip: a,
        speed,
        ripple,
        with_linked: true,
    };
    // Without ripple, a shorter clip leaves a gap.
    let created = fx.edit(speed(Rational::from_int(2), false));
    assert_eq!(created.removed_transitions, [id]);
    assert!(fx.p.undo());
    // With ripple, b follows and the transition stays, now reaching two source seconds
    // past a's out point.
    let created = fx.edit(speed(Rational::from_int(2), true));
    assert!(created.removed_transitions.is_empty());
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(2)), (secs(2), secs(6))]);
    assert_eq!(fx.seq().transition(id).unwrap().to, b);
    fx.edit(speed(Rational::new(1, 2), true));
    assert_eq!(transitions(&fx, fx.v1), [id]);

    // Two seconds of handle: at triple speed the transition would need three.
    let mut fx = self::fx();
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 54, 4);
    append(&mut fx, v1, 30, 4);
    add(&mut fx, a, dissolve(2));
    let edit = Edit::SetSpeed {
        clip: a,
        speed: Rational::from_int(3),
        ripple: true,
        with_linked: true,
    };
    refuse_handles(&mut fx, edit, a, Edge::Out, secs(1), t(2, 3));
}

#[test]
fn locked_tracks_keep_their_transitions() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    fx.append_av(30, 4);
    let lock = |locked| TrackFlags {
        locked,
        ..TrackFlags::default()
    };
    fx.edit(Edit::SetTrackFlags {
        track: fx.a1,
        flags: lock(true),
    });
    fx.refuse(
        add_edit(va, dissolve(1), true),
        EditError::TrackLocked(fx.a1),
    );
    fx.refuse(
        add_edit(aa, dissolve(1), false),
        EditError::TrackLocked(fx.a1),
    );
    let video = fx.edit(add_edit(va, dissolve(1), false)).transitions[0];
    fx.edit(Edit::SetTrackFlags {
        track: fx.a1,
        flags: lock(false),
    });
    add(&mut fx, aa, dissolve(1));
    fx.edit(Edit::SetTrackFlags {
        track: fx.a1,
        flags: lock(true),
    });
    let remove = |with_linked| Edit::RemoveTransition {
        transition: video,
        with_linked,
    };
    fx.refuse(remove(true), EditError::TrackLocked(fx.a1));
    fx.edit(remove(false));
}

#[test]
fn removing_a_track_removes_its_transitions() {
    let mut fx = fx();
    let (a, _) = pair(&mut fx);
    let id = add(&mut fx, a, dissolve(1));
    let created = fx.edit(Edit::RemoveTrack { track: fx.v1 });
    assert_eq!(created.removed_transitions, [id]);
    assert!(fx.seq().transition(id).is_none());
}

#[test]
fn transitions_batch_as_one_undo_step() {
    let mut fx = fx();
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    let b = append(&mut fx, v1, 20, 4);
    append(&mut fx, v1, 30, 4);
    let label = fx.p.undo_label();
    let created = fx.edit(Edit::Batch {
        edits: vec![
            add_edit(a, dissolve(1), true),
            add_edit(b, dissolve(1), true),
        ],
    });
    assert_eq!(created.transitions.len(), 2);
    assert_eq!(fx.p.undo_label(), Some("Add transition"));
    assert_eq!(transitions(&fx, v1), created.transitions);
    // A refused step refuses the batch.
    fx.refuse(
        Edit::Batch {
            edits: vec![
                Edit::RemoveTransition {
                    transition: created.transitions[0],
                    with_linked: true,
                },
                add_edit(b, dissolve(2), true),
            ],
        },
        EditError::TransitionExists(created.transitions[1]),
    );
    assert!(fx.p.undo());
    assert_eq!(fx.p.undo_label(), label);
}

#[test]
fn transitions_go_on_audio_tracks_too() {
    let mut fx = fx();
    let a1 = fx.a1;
    let a = append(&mut fx, a1, 10, 4);
    let dip = TransitionSpec::new(TransitionKind::DipToBlack, secs(1));
    fx.refuse(add_edit(a, dip.clone(), true), EditError::NotAdjacent(a));
    append(&mut fx, a1, 30, 4);
    let id = add(&mut fx, a, dip);
    assert_eq!(transitions(&fx, a1), [id]);
    assert_eq!(fx.seq().track(a1).unwrap().kind(), TrackKind::Audio);
}

#[test]
fn linked_splits_respect_the_sound_crossfade() {
    let mut fx = fx();
    let (va, aa) = fx.append_av(10, 4);
    fx.append_av(30, 4);
    let short = TransitionSpec::cross_dissolve(t(1, 2));
    let video = fx.edit(add_edit(va, short, false)).transitions[0];
    let sound = fx.edit(add_edit(aa, dissolve(2), false)).transitions[0];
    // 3.5 s is outside the picture's dissolve (3.75..4.25 s) but inside the sound's
    // crossfade (3..5 s), so cutting the sound there is refused.
    let split = |with_linked| Edit::Split {
        clip: va,
        at: t(7, 2),
        with_linked,
    };
    let err = fx.refused(split(true));
    let EditError::TransitionDoesNotFit { transition, clip } = err else {
        panic!("{err:?}");
    };
    assert_eq!(transition, sound);
    assert_eq!(err.to_string(), format!("{sound} does not fit in {clip}"));
    let right = fx.edit(split(false)).clips[0];
    assert_eq!(fx.seq().transition(video).unwrap().from, right);
    assert_eq!(fx.seq().transition(sound).unwrap().from, aa);
}

/// Edits of a track with thousands of transitions check all of them in one pass.
#[test]
fn edits_of_many_transitions_take_time_in_proportion() {
    assert_linear(5000, |n| {
        let clips: Vec<_> = (0..n)
            .map(|i| {
                json!({
                    "id": 10 + 2 * i, "media": 1, "timeline_start": [2 * i, 1],
                    "duration": [2, 1], "source_in": [10, 1], "speed": [1, 1],
                })
            })
            .collect();
        let transitions: Vec<_> = (1..n)
            .map(|i| {
                json!({
                    "id": 11 + 2 * i, "from": 8 + 2 * i, "to": 10 + 2 * i,
                    "kind": "cross_dissolve", "duration": [1, 1],
                })
            })
            .collect();
        let file = json!({
            "format_version": { "major": 1, "minor": 3 },
            "ids": { "next": 10 + 2 * n },
            "media": [{ "id": 1, "path": "a.mov", "duration": [60, 1] }],
            "sequences": [{
                "name": "Main", "frame_rate": [24, 1], "audio_sample_rate": 48000,
                "tracks": [{
                    "id": 2, "kind": "video", "clips": clips, "transitions": transitions,
                }],
            }],
        });
        let mut p = Project::from_json(&file.to_string()).unwrap();
        assert!(p.dropped_transitions().is_empty());
        let flags = TrackFlags {
            muted: true,
            ..TrackFlags::default()
        };
        let edit = Edit::SetTrackFlags {
            track: TrackId(2),
            flags,
        };
        let start = Instant::now();
        p.apply(0, edit).unwrap();
        start.elapsed()
    });
}
