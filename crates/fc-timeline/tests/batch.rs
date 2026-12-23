//! Batches: several edits as one undo step, refused as a whole.

mod common;

use common::{Fx, fuzz, secs};
use fc_core::{ClipId, FrameRate, MediaId, TrackId};
use fc_timeline::{
    Clip, Edge, Edit, EditError, Gain, Generator, NewClip, Opacity, Operation, Placement,
    TrackFlags, TrackKind, TransitionKind, TransitionSpec,
};
use serde_json::json;

fn fx() -> Fx {
    Fx::new(FrameRate::FPS_24)
}

#[test]
fn ripple_deleting_several_clips_is_one_undo_step() {
    let mut fx = fx();
    let music = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(30)),
        })
        .clips[0];
    let (a, _) = fx.append_av(0, 4);
    let (b, _) = fx.append_av(10, 4);
    let (c, c_audio) = fx.append_av(20, 4);
    let (d, _) = fx.append_av(30, 4);
    let (e, _) = fx.append_av(40, 4);
    let before = fx.p.undo_label();
    let ripple = |clip| Edit::RippleDelete {
        clip,
        with_linked: true,
    };
    // `edit` checks that one undo restores the state before the batch.
    fx.edit(Edit::Batch {
        edits: vec![ripple(b), ripple(d)],
    });
    assert_eq!(fx.ids(fx.v1), [a, c, e]);
    let spans = [(secs(0), secs(4)), (secs(4), secs(8)), (secs(8), secs(12))];
    assert_eq!(fx.spans(fx.v1), spans);
    assert_eq!(fx.spans(fx.a1), spans);
    assert_eq!(fx.clip(c_audio).source_in, secs(20));
    assert_eq!(
        fx.clip(music).timeline_start,
        secs(0),
        "music stays anchored"
    );
    assert_eq!(fx.p.undo_label(), Some("Ripple delete"));
    assert!(fx.p.undo());
    assert_eq!(fx.p.undo_label(), before);
}

#[test]
fn splitting_every_track_at_the_playhead_is_one_undo_step() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let title = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.v2],
            at: secs(1),
            clip: fx.shot(30, 2),
        })
        .clips[0];
    let music = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(30)),
        })
        .clips[0];
    let split = |clip, with_linked| Edit::Split {
        clip,
        at: secs(2),
        with_linked,
    };
    // One clip per link group: the sound is cut with its picture.
    let created = fx
        .edit(Edit::Batch {
            edits: vec![split(v, true), split(title, true), split(music, false)],
        })
        .clips;
    assert_eq!(created.len(), 4, "{created:?}");
    let (v_right, a_right) = (created[0], created[1]);
    assert_eq!(fx.seq().linked(v), [v, a]);
    assert_eq!(fx.seq().linked(v_right), [v_right, a_right]);
    for track in [fx.v1, fx.v2, fx.a1, fx.a2] {
        let spans = fx.spans(track);
        assert!(
            spans.iter().any(|&(_, end)| end == secs(2)),
            "{track}: {spans:?}"
        );
    }
    assert_eq!(fx.p.undo_label(), Some("Split"));
}

#[test]
fn a_refused_step_refuses_the_whole_batch() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let (b, _) = fx.append_av(10, 4);
    // The second step names a clip the first removed.
    fx.refuse(
        Edit::Batch {
            edits: vec![
                Edit::RippleDelete {
                    clip: b,
                    with_linked: true,
                },
                Edit::Delete {
                    clips: vec![b],
                    with_linked: true,
                },
            ],
        },
        EditError::NoSuchClip(b),
    );
    // Cutting a linked pair twice: the first split already cut the sound at 2 s.
    let split = |clip| Edit::Split {
        clip,
        at: secs(2),
        with_linked: true,
    };
    fx.refuse(
        Edit::Batch {
            edits: vec![split(v), split(a)],
        },
        EditError::NotInsideClip {
            clip: a,
            at: secs(2),
        },
    );
    // A later step that breaks an invariant (B's new start overlaps the piece the split made)
    // undoes the earlier ones too.
    let before = fx.seq().clone();
    let label = fx.p.undo_label();
    let err = fx
        .apply(Edit::Batch {
            edits: vec![
                split(v),
                Edit::Trim {
                    clip: b,
                    edge: Edge::In,
                    delta: secs(-1),
                    with_linked: false,
                },
            ],
        })
        .unwrap_err();
    assert!(
        matches!(err, EditError::Overlap { second, .. } if second == b),
        "{err}"
    );
    assert_eq!(*fx.seq(), before);
    assert_eq!(fx.p.undo_label(), label);
    fx.refuse(Edit::Batch { edits: vec![] }, EditError::NoTarget);
}

#[test]
fn each_step_is_checked_like_a_single_edit() {
    let mut fx = fx();
    let (v, _) = fx.append_av(0, 4);
    let locked = TrackFlags {
        locked: true,
        ..TrackFlags::default()
    };
    fx.edit(Edit::SetTrackFlags {
        track: fx.v1,
        flags: locked,
    });
    let delete = Edit::Delete {
        clips: vec![v],
        with_linked: false,
    };
    fx.refuse(
        Edit::Batch {
            edits: vec![delete.clone()],
        },
        EditError::TrackLocked(fx.v1),
    );
    // Unlock, edit and lock again: allowed, as the same edits applied one by one are.
    fx.edit(Edit::Batch {
        edits: vec![
            Edit::SetTrackFlags {
                track: fx.v1,
                flags: TrackFlags::default(),
            },
            delete,
            Edit::SetTrackFlags {
                track: fx.v1,
                flags: locked,
            },
        ],
    });
    assert!(fx.seq().clip(v).is_none());
    assert!(fx.seq().track(fx.v1).unwrap().flags().locked);
    assert_eq!(fx.p.undo_label(), Some("Edits"));
}

#[test]
fn batches_report_what_they_created() {
    let mut fx = fx();
    let add = |kind| Edit::AddTrack { kind, index: None };
    let created = fx.edit(Edit::Batch {
        edits: vec![
            add(TrackKind::Video),
            Edit::Append {
                tracks: vec![fx.v1, fx.a1],
                clip: fx.shot(0, 2),
            },
            add(TrackKind::Audio),
        ],
    });
    let last = fx.seq().tracks_of(TrackKind::Audio).last().unwrap().id();
    assert_eq!(created.track, Some(last));
    assert_eq!(created.clips.len(), 2);
    assert_eq!(fx.seq().linked(created.clips[0]), created.clips);
    // Nested batches are flattened in order.
    let v = created.clips[0];
    let nested = fx.edit(Edit::Batch {
        edits: vec![Edit::Batch {
            edits: vec![Edit::Split {
                clip: v,
                at: secs(1),
                with_linked: true,
            }],
        }],
    });
    assert_eq!(nested.clips.len(), 2);
    assert_eq!(fx.p.undo_label(), Some("Split"));
}

/// Steps that a batch makes in place do what they do on their own, and are refused for the
/// same reasons, alone or after another step.
#[test]
fn a_batch_does_what_its_steps_do() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let title = |text: &str| Generator::title(1, json!({ "lines": [text] }));
    let t = fx
        .edit(Edit::PlaceGenerator {
            tracks: vec![fx.v2],
            placement: Placement::Append,
            generator: title("One"),
            duration: secs(3),
        })
        .clips[0];
    let grade = |clip, ids: &[u64]| Edit::SetOperations {
        clip,
        operations: ids
            .iter()
            .map(|&id| Operation::new(id, "color.grade", 2, json!({ "exposure": 0.5 })))
            .collect(),
    };
    let opacity = |clip, value, fade| Edit::SetOpacity {
        clip,
        opacity: Opacity::new(value).with_fades(secs(fade), secs(0)),
    };
    let gain = |clip, db| Edit::SetGain {
        clip,
        gain: Gain::new(db),
    };
    let append = |tracks: &[_], clip| Edit::Append {
        tracks: tracks.to_vec(),
        clip,
    };
    let titled = |tracks: &[_], generator| Edit::PlaceGenerator {
        tracks: tracks.to_vec(),
        placement: Placement::Append,
        generator,
        duration: secs(1),
    };
    let lock = |track, locked| Edit::SetTrackFlags {
        track,
        flags: TrackFlags {
            locked,
            ..TrackFlags::default()
        },
    };
    let gone = fc_core::ClipId(999);
    let edits = [
        grade(v, &[1, 2]),
        grade(v, &[1, 1]),
        grade(gone, &[1]),
        grade(gone, &[1, 1]),
        opacity(v, 0.5, 1),
        opacity(v, 1.0, 0), // no change
        opacity(v, 0.5, 9),
        opacity(v, f64::NAN, 0),
        opacity(a, 0.5, 0),
        gain(a, -6.0),
        gain(v, -6.0),
        Edit::SetGenerator {
            clip: t,
            generator: title("Two"),
        },
        Edit::SetGenerator {
            clip: v,
            generator: title("Two"),
        },
        append(&[fx.v1, fx.a1], fx.shot(10, 2)),
        append(&[fx.v2], fx.shot(10, 2)),
        append(&[fx.v1, fx.v1], fx.shot(10, 2)),
        append(&[], fx.shot(10, 2)),
        append(&[fx.v1], fx.shot(10, 0)),
        append(
            &[fx.v1],
            NewClip::new(fc_core::MediaId(999), secs(0), secs(1)),
        ),
        append(&[fc_core::TrackId(999)], fx.shot(10, 2)),
        titled(&[fx.v1], title("Three")),
        titled(&[fx.a1], title("Three")),
        lock(fx.v1, true),
        lock(fx.v1, false),
    ];
    let mut refused = 0;
    for first in &edits {
        for second in &edits {
            let mut one = fx.p.clone();
            let alone = [first, second].map(|e| one.apply(0, e.clone()));
            let mut both = fx.p.clone();
            let edits = vec![first.clone(), second.clone()];
            let batch = both.apply(0, Edit::Batch { edits });
            match alone {
                [Ok(a), Ok(b)] => {
                    let batch = batch.unwrap_or_else(|e| panic!("{first:?}, {second:?}: {e}"));
                    assert_eq!(batch.clips, [a.clips, b.clips].concat());
                    assert_eq!(both.sequence(0), one.sequence(0), "{first:?}, {second:?}");
                    // Two that change nothing leave nothing to undo.
                    if both.sequence(0) != fx.p.sequence(0) {
                        assert!(both.undo());
                    }
                }
                [Err(e), _] | [Ok(_), Err(e)] => {
                    assert_eq!(batch.unwrap_err(), e, "{first:?}, {second:?}");
                    refused += 1;
                }
            }
            assert_eq!(both.sequence(0), fx.p.sequence(0));
        }
    }
    assert!(refused > 100, "{refused}");
}

/// Transitions put on several cuts at once are those that adding them one after the other makes,
/// with the same IDs, and a refusal is that of the first that would be refused.
#[test]
fn transitions_added_at_once_are_those_added_one_by_one() {
    let (mut made, mut refused) = (0, 0);
    for seed in fuzz::seeds(400) {
        let rng = &mut fuzz::Rng::new(seed);
        let mut p = fuzz::project(rng);
        for _ in 0..rng.below(60) {
            let edit = fuzz::edit(rng, &p, p.sequence(0).unwrap());
            let _ = p.apply(0, edit);
        }
        for _ in 0..20 {
            let seq = p.sequence(0).unwrap();
            // Mostly cuts without one, each once.
            let mut cuts: Vec<ClipId> = Vec::new();
            for track in seq.tracks() {
                let meet = |c: &&[Clip]| c[0].timeline_end() == c[1].timeline_start;
                let ids = track.clips().windows(2).filter(meet).map(|c| c[0].id);
                cuts.extend(ids.filter(|id| track.transition_from(*id).is_none()));
            }
            let mut edits = Vec::new();
            for _ in 0..1 + rng.below(6) {
                if rng.chance(5) {
                    edits.push(fuzz::edit(rng, &p, seq));
                    continue;
                }
                let clip = if rng.chance(3) {
                    rng.pick(&fuzz::all_clips(seq))
                } else {
                    let i = rng.below(cuts.len() as u64) as usize;
                    (i < cuts.len()).then(|| cuts.swap_remove(i))
                };
                let Some(clip) = clip else { continue };
                let mut transition = fuzz::transition(rng, seq);
                if rng.chance(90) {
                    transition.duration = seq.frame_rate().time_of_frame(1);
                }
                edits.push(Edit::AddTransition {
                    clip,
                    transition,
                    with_linked: rng.chance(60),
                });
            }
            if edits.is_empty() {
                continue;
            }
            let mut one = p.clone();
            let alone: Result<Vec<_>, _> =
                (edits.iter()).map(|e| one.apply(0, e.clone())).collect();
            let mut all = p.clone();
            let adds = edits
                .iter()
                .filter(|e| matches!(e, Edit::AddTransition { .. }));
            let adds = adds.count();
            let batch = all.apply(0, Edit::Batch { edits });
            match alone {
                Ok(steps) => {
                    let batch = batch.unwrap_or_else(|e| panic!("seed {seed}: {e}"));
                    let steps = steps.into_iter().flat_map(|s| s.transitions);
                    assert_eq!(batch.transitions, steps.collect::<Vec<_>>(), "seed {seed}");
                    assert_eq!(all.sequence(0), one.sequence(0), "seed {seed}");
                    made += usize::from(adds > 1);
                    if rng.chance(30) {
                        p = all;
                    }
                }
                Err(e) => {
                    assert_eq!(batch, Err(e), "seed {seed}");
                    refused += 1;
                }
            }
        }
    }
    assert!(
        made > 300 && refused > 300,
        "{made} made, {refused} refused"
    );
}

/// Undo says what was changed, also where the edit writes a level and its fades together.
#[test]
fn a_fade_is_undone_as_a_fade() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let opacity = |value, fade| Edit::SetOpacity {
        clip: v,
        opacity: Opacity::new(value).with_fades(secs(fade), secs(0)),
    };
    let gain = |db, fade| Edit::SetGain {
        clip: a,
        gain: Gain::new(db).with_fades(secs(fade), secs(0)),
    };
    fx.edit(gain(3.0, 0));
    assert_eq!(fx.p.undo_label(), Some("Change gain"));
    fx.edit(gain(3.0, 1));
    assert_eq!(fx.p.undo_label(), Some("Change fade"));
    fx.edit(opacity(0.5, 0));
    assert_eq!(fx.p.undo_label(), Some("Change opacity"));
    // Picture and sound faded together, then a level and a fade.
    fx.edit(Edit::Batch {
        edits: vec![opacity(0.5, 2), gain(3.0, 2)],
    });
    assert_eq!(fx.p.undo_label(), Some("Change fade"));
    fx.edit(Edit::Batch {
        edits: vec![opacity(1.0, 2), gain(3.0, 1)],
    });
    assert_eq!(fx.p.undo_label(), Some("Edits"));
}

/// A step is called what the user did: the tracks made for the clips that go on them, and the
/// transitions that go along with moved clips, are part of it.
#[test]
fn what_comes_with_a_placement_or_a_move_is_not_named() {
    let batch = |edits| Edit::Batch { edits }.label();
    let track = || Edit::AddTrack {
        kind: TrackKind::Video,
        index: None,
    };
    let clip = || Edit::Overwrite {
        tracks: vec![TrackId(1)],
        at: secs(0),
        clip: NewClip::new(MediaId(2), secs(0), secs(1)),
    };
    let moved = || Edit::Move {
        clip: ClipId(3),
        to: secs(1),
        track: None,
        with_linked: false,
    };
    let dissolve = || Edit::AddTransition {
        clip: ClipId(3),
        transition: TransitionSpec::new(TransitionKind::CrossDissolve, secs(1)),
        with_linked: false,
    };
    assert_eq!(batch(vec![track(), track(), clip()]), clip().label());
    assert_eq!(batch(vec![track(), track()]), track().label());
    assert_eq!(batch(vec![moved(), moved(), dissolve()]), moved().label());
    assert_eq!(batch(vec![clip(), dissolve()]), "Edits");
}
