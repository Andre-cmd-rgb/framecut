//! Batches: several edits as one undo step, refused as a whole.

mod common;

use common::{Fx, secs};
use fc_core::FrameRate;
use fc_timeline::{Edge, Edit, EditError, Gain, NewClip, Opacity, TrackFlags, TrackKind};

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
