//! Every edit, its undo and redo, and the errors it returns.

mod common;

use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate, Rational, Time, TrackId};
use fc_timeline::{
    Clip, Edge, Edit, EditError, Generator, NewClip, Opacity, Operation, Placement, Project,
    TrackFlags, TrackKind,
};
use serde_json::json;

fn fx() -> Fx {
    Fx::new(FrameRate::FPS_24)
}

#[test]
fn append_places_clips_end_to_end() {
    let mut fx = fx();
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 4),
        })
        .clips[0];
    let b = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(10, 2),
        })
        .clips[0];
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(4)), (secs(4), secs(6))]);
    assert_eq!(fx.ids(fx.v1), [a, b]);
    assert_eq!(fx.clip(b).source_in, secs(10));
    assert_eq!(fx.clip(b).link, None);
    assert_eq!(fx.p.undo_label(), Some("Append"));
}

#[test]
fn append_on_two_tracks_links_and_aligns() {
    let mut fx = fx();
    fx.edit(Edit::Append {
        tracks: vec![fx.a1],
        clip: NewClip::new(fx.music, secs(0), secs(5)),
    });
    let (v, a) = fx.append_av(0, 2);
    // Both start after the longer track so picture and sound stay in sync.
    assert_eq!(fx.clip(v).timeline_start, secs(5));
    assert_eq!(fx.clip(a).timeline_start, secs(5));
    assert!(fx.clip(v).link.is_some());
    assert_eq!(fx.clip(v).link, fx.clip(a).link);
    assert_eq!(fx.seq().linked(v), [v, a]);
}

#[test]
fn insert_splits_and_ripples() {
    let mut fx = fx();
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 4),
        })
        .clips[0];
    let b = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(20, 4),
        })
        .clips[0];
    let x = fx
        .edit(Edit::Insert {
            tracks: vec![fx.v1],
            at: secs(2),
            clip: fx.shot(40, 2),
        })
        .clips[0];
    assert_eq!(
        fx.spans(fx.v1),
        [
            (secs(0), secs(2)),
            (secs(2), secs(4)),
            (secs(4), secs(6)),
            (secs(6), secs(10))
        ]
    );
    let ids = fx.ids(fx.v1);
    assert_eq!((ids[0], ids[1], ids[3]), (a, x, b));
    let right = fx.clip(ids[2]);
    assert_ne!(right.id, a);
    assert_eq!(right.source_in, secs(2));
    assert_eq!(fx.clip(b).source_in, secs(20));
}

#[test]
fn clips_are_found_together_as_one_by_one() {
    let mut fx = fx();
    for i in 0..5 {
        fx.append_av(i, 2);
    }
    let seq = fx.seq();
    let all: Vec<ClipId> = seq.tracks().flat_map(|t| t.clips()).map(|c| c.id).collect();
    let gone = ClipId(9999);
    let backwards: Vec<ClipId> = all.iter().rev().copied().collect();
    for ids in [
        &[][..],
        &[gone],
        &all[3..4],
        &all,
        &backwards,
        &[all[7], gone, all[0], all[7]],
    ] {
        let one_by_one = ids
            .iter()
            .filter_map(|id| Some((seq.track_of(*id)?.id(), seq.clip(*id)?.id)));
        let together = seq.clips_of(ids);
        let together = together.iter().map(|(t, c)| (t.id(), c.id));
        assert!(together.eq(one_by_one), "{ids:?}");
    }
}

#[test]
fn insert_moves_linked_sound_but_not_unlinked_music() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let music = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(30)),
        })
        .clips[0];
    // Insert on V1 only: A1 follows because its clip is linked to one that moves.
    fx.edit(Edit::Insert {
        tracks: vec![fx.v1],
        at: secs(0),
        clip: fx.shot(30, 3),
    });
    assert_eq!(fx.clip(v).timeline_start, secs(3));
    assert_eq!(fx.clip(a).timeline_start, secs(3));
    assert_eq!(fx.clip(music).timeline_start, secs(0));
}

#[test]
fn insert_through_linked_pair_keeps_each_side_linked() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    fx.edit(Edit::Insert {
        tracks: vec![fx.v1, fx.a1],
        at: secs(1),
        clip: fx.shot(30, 2),
    });
    let vs = fx.ids(fx.v1);
    let as_ = fx.ids(fx.a1);
    assert_eq!(
        fx.spans(fx.v1),
        [(secs(0), secs(1)), (secs(1), secs(3)), (secs(3), secs(6))]
    );
    assert_eq!(fx.spans(fx.a1), fx.spans(fx.v1));
    assert_eq!((vs[0], as_[0]), (v, a));
    let link = |id| fx.clip(id).link.unwrap();
    assert_eq!(link(vs[0]), link(as_[0]));
    assert_eq!(link(vs[1]), link(as_[1]));
    assert_eq!(link(vs[2]), link(as_[2]));
    assert_ne!(link(vs[0]), link(vs[1]));
    assert_ne!(link(vs[0]), link(vs[2]));
}

#[test]
fn overwrite_replaces_the_middle_of_a_clip() {
    let mut fx = fx();
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(10, 10),
        })
        .clips[0];
    let x = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.v1],
            at: secs(3),
            clip: fx.shot(50, 2),
        })
        .clips[0];
    assert_eq!(
        fx.spans(fx.v1),
        [(secs(0), secs(3)), (secs(3), secs(5)), (secs(5), secs(10))]
    );
    let ids = fx.ids(fx.v1);
    assert_eq!((ids[0], ids[1]), (a, x));
    assert_eq!(fx.clip(ids[2]).source_in, secs(15));
    assert_eq!(fx.seq().duration(), secs(10));
}

#[test]
fn overwrite_trims_both_neighbours_and_removes_covered_clips() {
    let mut fx = fx();
    for _ in 0..3 {
        fx.edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 4),
        });
    }
    let before = fx.ids(fx.v1);
    fx.edit(Edit::Overwrite {
        tracks: vec![fx.v1],
        at: secs(2),
        clip: fx.shot(30, 8),
    });
    assert_eq!(
        fx.spans(fx.v1),
        [
            (secs(0), secs(2)),
            (secs(2), secs(10)),
            (secs(10), secs(12))
        ]
    );
    let after = fx.ids(fx.v1);
    assert_eq!(after[0], before[0]);
    assert_eq!(after[2], before[2]);
    assert!(fx.seq().clip(before[1]).is_none());
    assert_eq!(fx.clip(before[2]).source_in, secs(2));
}

/// Replacing the middle of a linked pair leaves two pairs, so deleting one side keeps the other.
/// Replacing only its picture keeps both sides linked to the sound that plays through.
#[test]
fn overwrite_through_a_linked_pair_keeps_each_side_linked() {
    let mut fx = fx();
    fx.append_av(10, 10);
    let over = |tracks: Vec<TrackId>, clip| Edit::Overwrite {
        tracks,
        at: secs(3),
        clip,
    };
    let mut cutaway = fx.p.clone();
    fx.edit(over(vec![fx.v1, fx.a1], fx.shot(50, 2)));
    let (vs, as_) = (fx.ids(fx.v1), fx.ids(fx.a1));
    for (&v, &a) in vs.iter().zip(&as_) {
        assert_eq!(fx.seq().linked(v), [v, a]);
    }
    fx.edit(Edit::Delete {
        clips: vec![vs[0]],
        with_linked: true,
    });
    assert_eq!(
        (fx.ids(fx.v1), fx.ids(fx.a1)),
        (vs[1..].into(), as_[1..].into())
    );

    cutaway.apply(0, over(vec![fx.v1], fx.shot(50, 2))).unwrap();
    fx.p = cutaway;
    let (vs, a) = (fx.ids(fx.v1), fx.ids(fx.a1)[0]);
    assert_eq!(fx.seq().linked(vs[0]), [vs[0], vs[2], a]);
}

#[test]
fn overwrite_past_the_end_leaves_a_gap() {
    let mut fx = fx();
    fx.edit(Edit::Overwrite {
        tracks: vec![fx.v1, fx.a1],
        at: secs(5),
        clip: fx.shot(0, 1),
    });
    assert_eq!(fx.spans(fx.v1), [(secs(5), secs(6))]);
    assert_eq!(fx.spans(fx.a1), [(secs(5), secs(6))]);
}

#[test]
fn split_cuts_linked_clips_and_relinks_each_side() {
    let mut fx = fx();
    let (v, a) = fx.append_av(10, 4);
    let created = fx
        .edit(Edit::Split {
            clip: v,
            at: secs(1),
            with_linked: true,
        })
        .clips;
    assert_eq!(created.len(), 2);
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(1)), (secs(1), secs(4))]);
    assert_eq!(fx.spans(fx.a1), fx.spans(fx.v1));
    assert_eq!(fx.clip(created[0]).source_in, secs(11));
    assert_eq!(fx.seq().linked(v), [v, a]);
    assert_eq!(fx.seq().linked(created[0]), created);
}

#[test]
fn split_without_linked_keeps_one_group() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let right = fx
        .edit(Edit::Split {
            clip: v,
            at: secs(3),
            with_linked: false,
        })
        .clips[0];
    assert_eq!(fx.spans(fx.a1), [(secs(0), secs(4))]);
    assert_eq!(fx.seq().linked(a), [v, right, a]);
}

#[test]
fn split_outside_clip_is_refused() {
    let mut fx = fx();
    let (v, _) = fx.append_av(0, 4);
    for at in [secs(0), secs(4), secs(9)] {
        fx.refuse(
            Edit::Split {
                clip: v,
                at,
                with_linked: true,
            },
            EditError::NotInsideClip { clip: v, at },
        );
    }
}

#[test]
fn split_slow_motion_maps_source_by_speed() {
    let mut fx = fx();
    let slow = fx.shot(0, 5).with_speed(Rational::new(2, 5));
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: slow,
        })
        .clips[0];
    let b = fx
        .edit(Edit::Split {
            clip: a,
            at: secs(1),
            with_linked: true,
        })
        .clips[0];
    assert_eq!(fx.clip(b).source_in, t(2, 5));
    assert_eq!(fx.clip(b).source_out(), secs(2));
}

#[test]
fn trim_moves_linked_edges_together() {
    let mut fx = fx();
    let (v, a) = fx.append_av(10, 4);
    fx.edit(Edit::Trim {
        clip: v,
        edge: Edge::In,
        delta: secs(1),
        with_linked: true,
    });
    for id in [v, a] {
        assert_eq!(
            (
                fx.clip(id).timeline_start,
                fx.clip(id).duration,
                fx.clip(id).source_in
            ),
            (secs(1), secs(3), secs(11))
        );
    }
    fx.edit(Edit::Trim {
        clip: a,
        edge: Edge::Out,
        delta: secs(2),
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.v1), [(secs(1), secs(6))]);
    assert_eq!(fx.spans(fx.a1), [(secs(1), secs(6))]);
    // Extend the head back past the original in point.
    fx.edit(Edit::Trim {
        clip: v,
        edge: Edge::In,
        delta: secs(-1),
        with_linked: true,
    });
    assert_eq!(fx.clip(v).source_in, secs(10));
}

#[test]
fn trim_without_linked_makes_a_split_edit() {
    let mut fx = fx();
    let (v, a) = fx.append_av(10, 4);
    fx.edit(Edit::Trim {
        clip: a,
        edge: Edge::Out,
        delta: secs(-1),
        with_linked: false,
    });
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(4))]);
    assert_eq!(fx.spans(fx.a1), [(secs(0), secs(3))]);
    assert_eq!(fx.seq().linked(v), [v, a]);
}

#[test]
fn trim_respects_media_and_neighbours() {
    let mut fx = fx();
    let (v, _) = fx.append_av(10, 4);
    let next = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 1),
        })
        .clips[0];
    let late = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.v2],
            at: secs(20),
            clip: fx.shot(1, 2),
        })
        .clips[0];
    let trim = |clip, edge, delta| Edit::Trim {
        clip,
        edge,
        delta,
        with_linked: true,
    };
    fx.refuse(
        trim(v, Edge::In, secs(-11)),
        EditError::NegativeTime(secs(-11)),
    );
    fx.refuse(
        trim(late, Edge::In, secs(-2)),
        EditError::OutsideMedia {
            media: fx.shot,
            start: secs(-1),
            end: secs(3),
        },
    );
    fx.refuse(
        trim(v, Edge::Out, secs(1)),
        EditError::Overlap {
            track: fx.v1,
            first: v,
            second: next,
        },
    );
    fx.refuse(
        trim(next, Edge::Out, secs(60)),
        EditError::OutsideMedia {
            media: fx.shot,
            start: secs(0),
            end: secs(61),
        },
    );
    fx.refuse(trim(v, Edge::In, secs(4)), EditError::EmptyClip);
    fx.refuse(trim(v, Edge::Out, secs(-5)), EditError::EmptyClip);
    // Unknown media length: only the start of the source limits the trim.
    let music = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(1)),
        })
        .clips[0];
    fx.edit(trim(music, Edge::Out, secs(3600)));
}

#[test]
fn trim_checks_only_the_end_it_extends() {
    // The catalog later reports the shot shorter than the clip already uses (55 s of 60).
    let mut fx = fx();
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(50, 8),
        })
        .clips[0];
    fx.p.media_mut(fx.shot).unwrap().duration = Some(secs(55));
    let trim = |edge, delta| Edit::Trim {
        clip: a,
        edge,
        delta: secs(delta),
        with_linked: true,
    };
    // Shortening either end, or extending the start, leaves the out point alone.
    fx.edit(trim(Edge::Out, -1));
    fx.edit(trim(Edge::In, 1));
    fx.edit(trim(Edge::In, -1));
    assert_eq!(fx.clip(a).source_range(), secs(50)..secs(57));
    // Extending the out point past the known end is still refused.
    fx.refuse(
        trim(Edge::Out, 1),
        EditError::OutsideMedia {
            media: fx.shot,
            start: secs(50),
            end: secs(58),
        },
    );
}

#[test]
fn trim_at_speed_scales_the_source_change() {
    let mut fx = fx();
    let slow = fx.shot(0, 5).with_speed(Rational::new(2, 5));
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: slow,
        })
        .clips[0];
    fx.edit(Edit::Trim {
        clip: a,
        edge: Edge::In,
        delta: secs(1),
        with_linked: true,
    });
    assert_eq!(fx.clip(a).source_in, t(2, 5));
    assert_eq!(fx.clip(a).source_out(), secs(2));
}

#[test]
fn delete_leaves_a_gap() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let (v2, _) = fx.append_av(10, 4);
    fx.edit(Edit::Delete {
        clips: vec![v],
        with_linked: true,
    });
    assert!(fx.seq().clip(v).is_none() && fx.seq().clip(a).is_none());
    assert_eq!(fx.clip(v2).timeline_start, secs(4));
    fx.refuse(
        Edit::Delete {
            clips: vec![],
            with_linked: true,
        },
        EditError::NoTarget,
    );
}

#[test]
fn ripple_delete_closes_the_gap_and_keeps_music_anchored() {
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
    fx.edit(Edit::RippleDelete {
        clip: b,
        with_linked: true,
    });
    assert_eq!(fx.ids(fx.v1), [a, c]);
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(4)), (secs(4), secs(8))]);
    assert_eq!(fx.spans(fx.a1), fx.spans(fx.v1));
    assert_eq!(fx.clip(c_audio).source_in, secs(20));
    assert_eq!(fx.spans(fx.a2), [(secs(0), secs(30))]);
    assert_eq!(fx.clip(music).timeline_start, secs(0));
}

#[test]
fn ripple_delete_refuses_to_break_sync() {
    let mut fx = fx();
    fx.append_av(0, 4);
    let (b, b_audio) = fx.append_av(10, 4);
    let (c, c_audio) = fx.append_av(20, 4);
    // Removing only the picture of B would slide C's sound over B's sound.
    fx.refuse(
        Edit::RippleDelete {
            clip: b,
            with_linked: false,
        },
        EditError::Overlap {
            track: fx.a1,
            first: b_audio,
            second: c_audio,
        },
    );
    let _ = c;
}

/// Sound that follows its picture back never jumps over other sound that stays.
#[test]
fn ripples_never_leap_over_a_clip_that_stays() {
    let mut fx = fx();
    let a = fx.append_on(fx.v1, fx.shot(0, 4));
    let sting = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.a1],
            at: secs(3),
            clip: NewClip::new(fx.music, secs(0), t(1, 2)),
        })
        .clips[0];
    let (_, b_audio) = fx.append_av(10, 1);
    // B fits before the sting, but would then play ahead of it.
    let leaps = EditError::Overlap {
        track: fx.a1,
        first: sting,
        second: b_audio,
    };
    fx.refuse(
        Edit::RippleDelete {
            clip: a,
            with_linked: true,
        },
        leaps.clone(),
    );
    fx.refuse(
        Edit::SetSpeed {
            clip: a,
            speed: Rational::from_int(4),
            ripple: true,
            with_linked: true,
        },
        leaps,
    );
}

#[test]
fn ripple_delete_with_offset_sound() {
    // Sound starts 1 s before its picture (a J-cut).
    let mut fx = fx();
    let (a, a_audio) = fx.append_av(0, 4);
    fx.edit(Edit::Trim {
        clip: a_audio,
        edge: Edge::Out,
        delta: secs(-1),
        with_linked: false,
    });
    let (b, b_audio) = fx.append_av(10, 4);
    fx.edit(Edit::Trim {
        clip: b_audio,
        edge: Edge::In,
        delta: secs(-1),
        with_linked: false,
    });
    let (c, c_audio) = fx.append_av(20, 4);
    fx.edit(Edit::RippleDelete {
        clip: b,
        with_linked: true,
    });
    assert!(fx.seq().clip(b_audio).is_none());
    assert_eq!(fx.clip(c).timeline_start, secs(4));
    assert_eq!(fx.clip(c_audio).timeline_start, secs(4));
    assert_eq!(fx.seq().linked(a), [a, a_audio]);
}

/// A J-cut whose sound is on a track the delete doesn't touch: the next clip's sound starts
/// inside the deleted clip, and a linked ripple delete moves it with its picture.
#[test]
fn linked_ripple_delete_moves_a_j_cut_on_another_track() {
    let build = |music_secs| {
        let mut fx = fx();
        fx.append_av(0, 2);
        let (a, _) = fx.append_av(10, 4);
        let music = fx.append_on(fx.a2, NewClip::new(fx.music, secs(0), secs(music_secs)));
        let ids = fx
            .edit(Edit::Append {
                tracks: vec![fx.v1, fx.a2],
                clip: fx.shot(30, 4),
            })
            .clips;
        let (b, sound) = (ids[0], ids[1]);
        // B's sound starts a second before its picture, inside A.
        fx.edit(Edit::Trim {
            clip: sound,
            edge: Edge::In,
            delta: secs(-1),
            with_linked: false,
        });
        let later = fx.append_on(fx.a2, NewClip::new(fx.music, secs(5), secs(2)));
        (fx, a, b, sound, music, later)
    };
    let (mut fx, a, b, sound, _, later) = build(1);
    assert_eq!(fx.clip(sound).timeline_start, secs(5));
    // Without its sound, A's picture can't ripple away: B's sound would stay and the
    // material after it would slide over it.
    fx.refuse(
        Edit::RippleDelete {
            clip: a,
            with_linked: false,
        },
        EditError::Overlap {
            track: fx.a2,
            first: sound,
            second: later,
        },
    );
    let edit = Edit::RippleDelete {
        clip: a,
        with_linked: true,
    };
    let (preview, created) = fx.p.preview(0, &edit).unwrap();
    assert_eq!(fx.edit(edit), created);
    assert_eq!(*fx.seq(), preview);
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(2)), (secs(2), secs(6))]);
    assert_eq!(fx.spans(fx.a1), [(secs(0), secs(2))]);
    assert_eq!(
        fx.spans(fx.a2),
        [(secs(0), secs(1)), (secs(1), secs(6)), (secs(6), secs(8))]
    );
    assert_eq!(fx.clip(later).timeline_start, secs(6));
    assert_eq!(
        fx.clip(b).timeline_start - fx.clip(sound).timeline_start,
        secs(1),
        "the J-cut keeps its lead"
    );
    assert_eq!(fx.clip(sound).source_in, secs(29));

    // Music that stays where the lead would move to: closing the gap would really break
    // sync (or overlap the music), so the delete is refused.
    let (mut fx, a, _, sound, music, _) = build(3);
    let edit = Edit::RippleDelete {
        clip: a,
        with_linked: true,
    };
    let err = EditError::Overlap {
        track: fx.a2,
        first: music,
        second: sound,
    };
    assert_eq!(fx.p.preview(0, &edit), Err(err.clone()));
    fx.refuse(edit, err);
}

#[test]
fn move_shifts_linked_clips_and_changes_track() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    fx.edit(Edit::Move {
        clip: v,
        to: secs(10),
        track: None,
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.v1), [(secs(10), secs(14))]);
    assert_eq!(fx.spans(fx.a1), [(secs(10), secs(14))]);
    fx.edit(Edit::Move {
        clip: v,
        to: secs(12),
        track: Some(fx.v2),
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.v2), [(secs(12), secs(16))]);
    assert!(fx.spans(fx.v1).is_empty());
    assert_eq!(fx.clip(a).timeline_start, secs(12));
    fx.edit(Edit::Move {
        clip: a,
        to: secs(0),
        track: None,
        with_linked: false,
    });
    assert_eq!(fx.clip(v).timeline_start, secs(12));
    assert_eq!(fx.clip(a).timeline_start, secs(0));
}

#[test]
fn move_errors() {
    let mut fx = fx();
    let (v, _) = fx.append_av(0, 4);
    let (w, _) = fx.append_av(10, 4);
    let mv = |clip, to, track| Edit::Move {
        clip,
        to,
        track,
        with_linked: true,
    };
    fx.refuse(
        mv(v, secs(0), Some(fx.a2)),
        EditError::WrongTrackKind {
            track: fx.a2,
            expected: TrackKind::Video,
        },
    );
    fx.refuse(mv(v, secs(-1), None), EditError::NegativeTime(secs(-1)));
    let err = fx.apply(mv(v, secs(2), None)).unwrap_err();
    assert!(matches!(err, EditError::Overlap { .. }), "{err:?}");
    let ghost = fc_core::ClipId(9999);
    fx.refuse(mv(ghost, secs(0), None), EditError::NoSuchClip(ghost));
    let _ = w;
}

#[test]
fn set_speed_ripples_later_clips() {
    let mut fx = fx();
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 2),
        })
        .clips[0];
    let b = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(10, 2),
        })
        .clips[0];
    let slow = Rational::new(2, 5);
    fx.refuse(
        Edit::SetSpeed {
            clip: a,
            speed: slow,
            ripple: false,
            with_linked: true,
        },
        EditError::Overlap {
            track: fx.v1,
            first: a,
            second: b,
        },
    );
    fx.edit(Edit::SetSpeed {
        clip: a,
        speed: slow,
        ripple: true,
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(5)), (secs(5), secs(7))]);
    assert_eq!(fx.clip(a).source_range(), secs(0)..secs(2));
    // Speeding up without ripple leaves a gap; with ripple it closes.
    fx.edit(Edit::SetSpeed {
        clip: a,
        speed: Rational::from_int(2),
        ripple: false,
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(1)), (secs(5), secs(7))]);
    fx.edit(Edit::SetSpeed {
        clip: a,
        speed: Rational::ONE,
        ripple: true,
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(2)), (secs(6), secs(8))]);
}

#[test]
fn set_speed_rounds_duration_to_whole_frames() {
    let mut fx = fx();
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 1),
        })
        .clips[0];
    fx.edit(Edit::SetSpeed {
        clip: a,
        speed: Rational::from_int(7),
        ripple: false,
        with_linked: true,
    });
    // 1/7 s is 3.43 frames at 24 fps: three frames remain, showing 7/8 s of source.
    assert_eq!(fx.clip(a).duration, t(3, 24));
    assert_eq!(fx.clip(a).source_out(), t(7, 8));
    fx.refuse(
        Edit::SetSpeed {
            clip: a,
            speed: Rational::from_int(100),
            ripple: false,
            with_linked: true,
        },
        EditError::EmptyClip,
    );
    fx.refuse(
        Edit::SetSpeed {
            clip: a,
            speed: Rational::ZERO,
            ripple: false,
            with_linked: true,
        },
        EditError::InvalidSpeed(Rational::ZERO),
    );
}

#[test]
fn set_speed_changes_linked_sound() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 2);
    fx.edit(Edit::SetSpeed {
        clip: v,
        speed: Rational::new(1, 2),
        ripple: true,
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.a1), [(secs(0), secs(4))]);
    assert_eq!(fx.clip(a).speed, Rational::new(1, 2));
}

/// The sound of a J-cut leads its picture by the same source time at any speed.
#[test]
fn set_speed_keeps_a_split_edit_in_sync() {
    let mut fx = fx();
    let (v, a) = fx.append_av(10, 4);
    fx.edit(Edit::Move {
        clip: v,
        to: secs(6),
        track: None,
        with_linked: true,
    });
    fx.edit(Edit::Trim {
        clip: a,
        edge: Edge::In,
        delta: secs(-1),
        with_linked: false,
    });
    fx.edit(Edit::SetSpeed {
        clip: v,
        speed: Rational::new(1, 2),
        ripple: false,
        with_linked: true,
    });
    assert_eq!(fx.spans(fx.v1), [(secs(6), secs(14))]);
    assert_eq!(fx.spans(fx.a1), [(secs(4), secs(14))]);
    // The same moment of the source plays on both.
    let (v, a) = (fx.clip(v), fx.clip(a));
    assert_eq!(a.source_time_at(secs(6)), v.source_time_at(secs(6)));
}

/// The same moment of their source plays at the same time on both.
fn in_sync(fx: &Fx, a: ClipId, b: ClipId) -> bool {
    let shown = |c: &Clip| c.source_in - c.timeline_start.scale(c.speed);
    shown(fx.clip(a)) == shown(fx.clip(b))
}

/// Linked clips that met or ended together before a change of speed still do after it, to the
/// frame, whichever of them is named: no overlap refuses the edit, no gap flashes black.
#[test]
fn set_speed_keeps_the_edges_of_a_split_edit_together() {
    let fast = |clip| Edit::SetSpeed {
        clip,
        speed: Rational::from_int(7),
        ripple: true,
        with_linked: true,
    };
    let build = || {
        let mut fx = fx();
        fx.edit(Edit::Insert {
            tracks: vec![fx.v1],
            at: secs(4),
            clip: fx.shot(0, 4),
        });
        let picture = fx.ids(fx.v1)[0];
        fx.edit(Edit::Insert {
            tracks: vec![fx.a1],
            at: secs(3),
            clip: fx.shot(9, 5),
        });
        let sound = fx.ids(fx.a1)[0];
        fx.edit(Edit::Slip {
            clip: picture,
            delta: secs(10),
            with_linked: false,
        });
        fx.edit(Edit::Link {
            clips: vec![picture, sound],
        });
        fx.append_av(30, 2);
        (fx, picture, sound)
    };
    // The picture lasts 4/7 s, 13.7 frames, and its sound starts 1/7 s, 3.4 frames, earlier.
    let (mut fx, picture, sound) = build();
    fx.edit(fast(picture));
    let end = secs(4) + t(13, 24);
    let next = (end, end + secs(2));
    assert_eq!(fx.spans(fx.v1), [(secs(4), end), next]);
    assert_eq!(fx.spans(fx.a1), [(secs(4) - t(3, 24), end), next]);
    assert!(in_sync(&fx, picture, sound));

    // Counted from the sound, both end after 5/7 s, 17.1 frames.
    let (mut fx, picture, sound) = build();
    fx.edit(fast(sound));
    let end = secs(3) + t(17, 24);
    let next = (end, end + secs(2));
    assert_eq!(fx.spans(fx.v1), [(secs(3) + t(4, 24), end), next]);
    assert_eq!(fx.spans(fx.a1), [(secs(3), end), next]);
    assert!(in_sync(&fx, picture, sound));
}

/// Changing speeds back and forth, naming either clip, never makes times too fine to edit.
#[test]
fn speeds_can_change_any_number_of_times() {
    let mut fx = fx();
    let (picture, sound) = fx.append_av(10, 40);
    // Off the frame grid, as a clip moved by samples is.
    fx.edit(Edit::Move {
        clip: picture,
        to: secs(20) + t(1, 48000),
        track: None,
        with_linked: true,
    });
    fx.edit(Edit::Trim {
        clip: sound,
        edge: Edge::In,
        delta: t(-1601, 48000),
        with_linked: false,
    });
    // Nothing in common, so exact positions would get finer with every change.
    let percent = [
        101, 97, 103, 89, 107, 83, 109, 79, 113, 73, 127, 71, 131, 67, 137, 61,
    ];
    for n in 0..160 {
        fx.edit(Edit::SetSpeed {
            clip: [picture, sound][n % 2],
            speed: Rational::new(percent[n % percent.len()], 100),
            ripple: false,
            with_linked: true,
        });
    }
    assert!(in_sync(&fx, picture, sound));
}

/// A clip that already plays at the speed asked for stays as it is, even off the frame grid.
#[test]
fn setting_the_same_speed_changes_nothing() {
    let mut fx = fx();
    let off_grid = NewClip::new(fx.shot, secs(10), t(100_100, 48000));
    let ids = fx
        .edit(Edit::Insert {
            tracks: vec![fx.v1, fx.a1],
            at: t(1, 48000),
            clip: off_grid,
        })
        .clips;
    let (before, revision, label) = (fx.seq().clone(), fx.p.revision(), fx.p.undo_label());
    let same = |clip, with_linked| Edit::SetSpeed {
        clip,
        speed: Rational::ONE,
        ripple: true,
        with_linked,
    };
    fx.apply(same(ids[0], true)).unwrap();
    assert_eq!(*fx.seq(), before);
    assert_eq!((fx.p.revision(), fx.p.undo_label()), (revision, label));

    // Of two linked clips, only the one at another speed changes.
    fx.edit(Edit::SetSpeed {
        clip: ids[1],
        speed: Rational::new(1, 2),
        ripple: false,
        with_linked: false,
    });
    let picture = fx.clip(ids[0]).clone();
    fx.edit(same(ids[1], true));
    assert_eq!(*fx.clip(ids[0]), picture);
    assert_eq!(fx.clip(ids[1]).speed, Rational::ONE);
}

#[test]
fn add_and_remove_tracks() {
    let mut fx = fx();
    let below = fx
        .edit(Edit::AddTrack {
            kind: TrackKind::Video,
            index: Some(0),
        })
        .track
        .unwrap();
    let top = fx
        .edit(Edit::AddTrack {
            kind: TrackKind::Video,
            index: Some(99),
        })
        .track
        .unwrap();
    let a3 = fx
        .edit(Edit::AddTrack {
            kind: TrackKind::Audio,
            index: None,
        })
        .track
        .unwrap();
    let videos: Vec<_> = fx
        .seq()
        .tracks_of(TrackKind::Video)
        .map(|t| t.id())
        .collect();
    assert_eq!(videos, [below, fx.v1, fx.v2, top]);
    let audios: Vec<_> = fx
        .seq()
        .tracks_of(TrackKind::Audio)
        .map(|t| t.id())
        .collect();
    assert_eq!(audios, [fx.a1, fx.a2, a3]);

    let (v, a) = fx.append_av(0, 4);
    fx.edit(Edit::RemoveTrack { track: fx.a1 });
    assert!(fx.seq().track(fx.a1).is_none());
    assert!(fx.seq().clip(a).is_none());
    assert_eq!(
        fx.clip(v).link,
        None,
        "a link group with one member is cleared"
    );
    fx.refuse(
        Edit::RemoveTrack { track: fx.a1 },
        EditError::NoSuchTrack(fx.a1),
    );
}

#[test]
fn link_and_unlink() {
    let mut fx = fx();
    let v = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 4),
        })
        .clips[0];
    let m = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(4)),
        })
        .clips[0];
    fx.refuse(Edit::Link { clips: vec![v, v] }, EditError::LinkNeedsTwo);
    fx.edit(Edit::Link { clips: vec![v, m] });
    assert_eq!(fx.seq().linked(m), [v, m]);
    fx.edit(Edit::Move {
        clip: v,
        to: secs(2),
        track: None,
        with_linked: true,
    });
    assert_eq!(fx.clip(m).timeline_start, secs(2));
    fx.edit(Edit::Unlink { clips: vec![v] });
    assert_eq!(fx.clip(m).link, None);
    assert_eq!(fx.seq().linked(m), [m]);
}

#[test]
fn locked_tracks_refuse_changes() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let locked = TrackFlags {
        locked: true,
        ..TrackFlags::default()
    };
    fx.edit(Edit::SetTrackFlags {
        track: fx.a1,
        flags: locked,
    });
    assert!(fx.seq().track(fx.a1).unwrap().flags().locked);
    fx.refuse(
        Edit::Append {
            tracks: vec![fx.v1, fx.a1],
            clip: fx.shot(0, 1),
        },
        EditError::TrackLocked(fx.a1),
    );
    // Rippling V1 would move the locked sound linked to it.
    fx.refuse(
        Edit::Insert {
            tracks: vec![fx.v1],
            at: secs(0),
            clip: fx.shot(0, 1),
        },
        EditError::TrackLocked(fx.a1),
    );
    fx.refuse(
        Edit::Move {
            clip: v,
            to: secs(5),
            track: None,
            with_linked: true,
        },
        EditError::TrackLocked(fx.a1),
    );
    fx.refuse(
        Edit::RemoveTrack { track: fx.a1 },
        EditError::TrackLocked(fx.a1),
    );
    // Picture alone can still move or go; its locked sound just loses the link.
    fx.edit(Edit::Move {
        clip: v,
        to: secs(5),
        track: None,
        with_linked: false,
    });
    fx.edit(Edit::Delete {
        clips: vec![v],
        with_linked: false,
    });
    assert_eq!(fx.clip(a).link, None);
    assert_eq!(fx.spans(fx.a1), [(secs(0), secs(4))]);
    // Unlocked, the track can go.
    fx.edit(Edit::SetTrackFlags {
        track: fx.a1,
        flags: TrackFlags::default(),
    });
    fx.edit(Edit::RemoveTrack { track: fx.a1 });
}

#[test]
fn operations_are_set_and_copied_by_split() {
    let mut fx = fx();
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 4),
        })
        .clips[0];
    let grade = Operation::new(1, "color.grade", 3, json!({ "exposure": 0.5 }));
    let future = Operation::new(
        2,
        "fx.unknown_from_the_future",
        9,
        json!({ "nested": [1, { "x": true }] }),
    );
    fx.edit(Edit::SetOperations {
        clip: a,
        operations: vec![grade.clone(), future.clone()],
    });
    let b = fx
        .edit(Edit::Split {
            clip: a,
            at: secs(1),
            with_linked: true,
        })
        .clips[0];
    assert_eq!(fx.clip(b).operations, [grade.clone(), future]);
    fx.refuse(
        Edit::SetOperations {
            clip: a,
            operations: vec![grade.clone(), grade],
        },
        EditError::DuplicateOperation { clip: a, id: 1 },
    );
}

#[test]
fn bad_targets_are_refused() {
    let mut fx = fx();
    let clip = fx.shot(0, 1);
    let ghost = fc_core::TrackId(4242);
    let missing = fc_core::MediaId(777);
    fx.refuse(
        Edit::Append {
            tracks: vec![],
            clip: clip.clone(),
        },
        EditError::NoTarget,
    );
    fx.refuse(
        Edit::Append {
            tracks: vec![fx.v1, fx.v1],
            clip: clip.clone(),
        },
        EditError::DuplicateTrack(fx.v1),
    );
    fx.refuse(
        Edit::Append {
            tracks: vec![ghost],
            clip: clip.clone(),
        },
        EditError::NoSuchTrack(ghost),
    );
    fx.refuse(
        Edit::Append {
            tracks: vec![fx.v1],
            clip: NewClip::new(missing, Time::ZERO, secs(1)),
        },
        EditError::NoSuchMedia(missing),
    );
    fx.refuse(
        Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 0),
        },
        EditError::EmptyClip,
    );
    fx.refuse(
        Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 1).with_speed(Rational::new(-1, 2)),
        },
        EditError::InvalidSpeed(Rational::new(-1, 2)),
    );
    fx.refuse(
        Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(59, 2),
        },
        EditError::OutsideMedia {
            media: fx.shot,
            start: secs(59),
            end: secs(61),
        },
    );
    fx.refuse(
        Edit::Insert {
            tracks: vec![fx.v1],
            at: secs(-2),
            clip,
        },
        EditError::NegativeTime(secs(-2)),
    );
    assert_eq!(
        fx.p.apply(3, Edit::RemoveTrack { track: fx.v1 }),
        Err(EditError::NoSuchSequence(3))
    );
}

#[test]
fn undo_history_behaviour() {
    let mut fx = fx();
    // A no-op edit adds no step.
    let label = fx.p.undo_label();
    fx.apply(Edit::SetTrackFlags {
        track: fx.v1,
        flags: TrackFlags::default(),
    })
    .unwrap();
    assert_eq!(fx.p.undo_label(), label);

    // A new edit clears redo.
    fx.append_av(0, 1);
    assert!(fx.p.undo());
    assert_eq!(fx.p.redo_label(), Some("Append"));
    fx.apply(Edit::Append {
        tracks: vec![fx.v2],
        clip: fx.shot(0, 1),
    })
    .unwrap();
    assert_eq!(fx.p.redo_label(), None);
    assert!(!fx.p.redo());

    // The limit drops the oldest steps.
    fx.p.set_undo_limit(2);
    for _ in 0..3 {
        fx.apply(Edit::Append {
            tracks: vec![fx.v2],
            clip: fx.shot(0, 1),
        })
        .unwrap();
    }
    assert!(fx.p.undo() && fx.p.undo());
    assert!(!fx.p.undo());
    assert_eq!(fx.spans(fx.v2).len(), 2);

    // Redo can be cleared alone: the project stays as it is.
    let revision = fx.p.revision();
    assert_eq!(fx.p.redo_label(), Some("Append"));
    fx.p.clear_redo();
    assert!(!fx.p.redo());
    assert_eq!(fx.p.revision(), revision);
    assert_eq!(fx.spans(fx.v2).len(), 2);
}

#[test]
fn a_step_can_be_called_what_the_user_did() {
    let mut fx = fx();
    let (clip, _) = fx.append_av(0, 2);
    let label = fx.p.undo_label();
    let cut = |clip| Edit::Delete {
        clips: vec![clip],
        with_linked: true,
    };
    // Refused, or changing nothing, it adds no step under any name.
    let refused = fx.p.apply_as("Cut", 0, cut(ClipId(999)));
    assert_eq!(refused, Err(EditError::NoSuchClip(ClipId(999))));
    let flags = TrackFlags::default();
    let same = Edit::SetTrackFlags {
        track: fx.v1,
        flags,
    };
    fx.p.apply_as("Cut", 0, same).unwrap();
    assert_eq!(fx.p.undo_label(), label);

    fx.p.apply_as("Cut", 0, cut(clip)).unwrap();
    assert_eq!(fx.p.undo_label(), Some("Cut"));
    assert!(fx.p.undo());
    assert_eq!(fx.p.redo_label(), Some("Cut"));
    assert!(fx.p.redo());
    assert_eq!(fx.p.undo_label(), Some("Cut"));
    assert!(fx.spans(fx.v1).is_empty());
}

#[test]
fn undo_and_redo_never_reuse_ids() {
    let mut fx = fx();
    let a = fx
        .apply(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 1),
        })
        .unwrap()
        .clips[0];
    fx.p.undo();
    let b = fx
        .apply(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 1),
        })
        .unwrap()
        .clips[0];
    assert!(b > a);
}

/// An edit that would leave a project impossible to save is refused when it is made: what a
/// file holds at most can be set, saved and opened, and nothing beyond it.
#[test]
fn operations_beyond_what_a_file_holds_are_refused() {
    let mut fx = fx();
    let (clip, _) = fx.append_av(0, 4);
    let title = fx
        .edit(Edit::PlaceGenerator {
            tracks: vec![fx.v2],
            placement: Placement::Append,
            generator: Generator::title(1, json!({})),
            duration: secs(4),
        })
        .clips[0];
    let nested = |levels: usize| (0..levels).fold(json!(1), |inner, _| json!([inner]));
    let set = |operations| Edit::SetOperations { clip, operations };
    let op = |id, params| Operation::new(id, "effect.blur", 1, params);
    let many = |n| set((0..n).map(|id| op(id, json!(1))).collect());
    let generator = |levels| Edit::SetGenerator {
        clip: title,
        generator: Generator::title(1, nested(levels)),
    };
    let place = |levels| Edit::PlaceGenerator {
        tracks: vec![fx.v2],
        placement: Placement::Append,
        generator: Generator::title(1, nested(levels)),
        duration: secs(1),
    };
    let nesting = EditError::TooComplex {
        what: "levels of nesting",
        limit: 64,
    };
    let count = EditError::TooComplex {
        what: "operations on a clip",
        limit: 1000,
    };
    for (most, beyond, error) in [
        (many(1000), many(1001), count.clone()),
        (
            set(vec![op(1, nested(55))]),
            set(vec![op(1, nested(56))]),
            nesting.clone(),
        ),
        (generator(56), generator(57), nesting.clone()),
        (place(56), place(57), nesting),
    ] {
        let mut fx = Fx {
            p: fx.p.clone(),
            ..fx
        };
        fx.edit(most);
        let json = fx.p.to_json().unwrap();
        assert_eq!(
            *Project::from_json(&json).unwrap().sequences(),
            *fx.p.sequences()
        );
        fx.refuse(beyond, error);
    }
    // A level is one more operation.
    fx.edit(many(1000));
    let faded = Opacity::new(0.5);
    fx.refuse(
        Edit::SetOpacity {
            clip,
            opacity: faded,
        },
        count,
    );
}
