//! Copying clips and pasting them: what comes along, where it goes, and what it leaves alone.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fx, assert_invariants, secs, t};
use fc_core::{ClipId, FrameRate, MediaId, Rational, Time, TrackId};
use fc_timeline::{
    Clip, Clipping, Edge, Edit, EditError, Gain, Generator, NewClip, Opacity, Operation, Placement,
    Project, TrackKind, TransitionSpec,
};
use serde_json::json;

fn paste(clipping: &Clipping, tracks: &[TrackId], placement: Placement) -> Edit {
    Edit::Paste {
        clipping: Arc::new(clipping.clone()),
        tracks: tracks.iter().copied().map(Some).collect(),
        placement,
    }
}

/// `clip` with what a paste gives it anew taken off, to compare the rest.
fn carried(clip: &Clip) -> Clip {
    let mut clip = clip.clone();
    (clip.id, clip.link, clip.timeline_start) = (ClipId(1), None, Time::ZERO);
    clip
}

fn joined(fx: &Fx) -> usize {
    fx.seq().tracks().map(|t| t.transitions().len()).sum()
}

/// Everything on a clip that isn't its place: speed, effects, levels, fades.
fn dress(fx: &mut Fx, picture: ClipId, sound: ClipId) {
    fx.set_speed(picture, Rational::new(1, 2));
    fx.edit(Edit::SetOperations {
        clip: picture,
        operations: vec![
            Operation::new(
                7,
                "color.grade",
                1,
                json!({"exposure": 0.5, "newer": [1, 2]}),
            ),
            Operation::new(9, "from.a.newer.build", 3, json!({"x": true})),
        ],
    });
    fx.edit(Edit::SetOpacity {
        clip: picture,
        opacity: Opacity::new(0.75).with_fades(secs(1), t(1, 2)),
    });
    fx.edit(Edit::SetGain {
        clip: sound,
        gain: Gain::new(-6.0).with_fades(secs(0), secs(1)),
    });
}

#[test]
fn a_pasted_clip_carries_everything_and_has_ids_of_its_own() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, v2, a1) = (fx.v1, fx.v2, fx.a1);
    let (picture, sound) = fx.append_av(10, 4);
    dress(&mut fx, picture, sound);
    let title = fx.append_generator(
        v2,
        Generator::title(1, json!({"text": "Lagoon", "later": 1})),
        secs(3),
    );
    let copied = fx.seq().copy_clips(&[sound, title, picture]).unwrap();
    assert_eq!(copied.frame_rate(), FrameRate::FPS_24);
    assert_eq!(copied.duration(), secs(8), "the slowed picture");
    assert_eq!(copied.media(), [fx.shot]);
    let from: Vec<_> = copied
        .tracks()
        .iter()
        .map(|t| (t.id(), t.number()))
        .collect();
    assert_eq!(from, [(v1, 0), (v2, 1), (a1, 0)]);

    let made = fx.edit(paste(
        &copied,
        &[v1, v2, a1],
        Placement::Overwrite(secs(20)),
    ));
    assert_eq!(fx.p.undo_label(), Some("Paste"));
    let old = [picture, title, sound];
    assert_eq!(made.clips.len(), 3);
    for (new, old) in made.clips.iter().zip(old) {
        assert!(!old.eq(new));
        assert_eq!(carried(fx.clip(*new)), carried(fx.clip(old)));
        assert_eq!(fx.clip(*new).timeline_start, secs(20));
    }
    let link = |id| fx.clip(id).link;
    assert!(link(made.clips[0]).is_some());
    assert_eq!(link(made.clips[0]), link(made.clips[2]));
    assert_ne!(
        link(made.clips[0]),
        link(picture),
        "not to what it was copied from"
    );
    assert_eq!(link(made.clips[1]), None);
}

#[test]
fn a_clip_pasted_without_its_partner_is_not_linked() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (picture, sound) = fx.append_av(0, 4);
    let copied = fx.seq().copy_clips(&[picture]).unwrap();
    let made = fx.edit(paste(&copied, &[fx.v1], Placement::Append));
    assert_eq!(fx.clip(made.clips[0]).link, None);
    assert_eq!(fx.clip(picture).link, fx.clip(sound).link);
    assert!(fx.clip(picture).link.is_some());
}

#[test]
fn transitions_between_copied_neighbors_come_along_and_others_do_not() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (a, a_sound) = fx.append_av(5, 4);
    let (b, b_sound) = fx.append_av(20, 4);
    let (c, _) = fx.append_av(40, 4);
    let spec = TransitionSpec::cross_dissolve(secs(1));
    fx.add_transition(a, spec.clone(), true);
    fx.add_transition(b, spec.clone(), true);
    let copied = fx.seq().copy_clips(&[a, b, a_sound, b_sound]).unwrap();
    let old = joined(&fx);
    let made = fx.edit(paste(
        &copied,
        &[fx.v1, fx.a1],
        Placement::Overwrite(secs(20)),
    ));
    // Picture and sound of a to b, not b to c.
    assert_eq!(made.transitions.len(), 2);
    assert!(made.removed_transitions.is_empty());
    assert_eq!(joined(&fx), old + 2);
    for (id, pair) in made.transitions.iter().zip(made.clips.chunks(2)) {
        let tr = fx.seq().transition(*id).unwrap();
        assert_eq!((tr.from, tr.to), (pair[0], pair[1]));
        assert_eq!(tr.spec(), spec);
    }

    // Copied without the clip between them, a and c don't meet, and nothing joins them.
    let copied = fx.seq().copy_clips(&[a, c]).unwrap();
    assert!(copied.tracks()[0].transitions().is_empty());
    let made = fx.edit(paste(&copied, &[fx.v2], Placement::Overwrite(secs(0))));
    assert!(made.transitions.is_empty());
    assert_eq!(fx.spans(fx.v2), [(secs(0), secs(4)), (secs(8), secs(12))]);
}

#[test]
fn what_lies_under_the_gaps_of_a_paste_stays() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, v2) = (fx.v1, fx.v2);
    let long = fx.append_on(v1, fx.shot(0, 30));
    let first = fx.append_on(v2, fx.shot(0, 2));
    let between = fx.append_on(v2, fx.shot(10, 3));
    let last = fx.append_on(v2, fx.shot(20, 2));
    let copied = fx.seq().copy_clips(&[last, first, first]).unwrap();
    assert_eq!(copied.clips().count(), 2, "named twice, copied once");
    fx.edit(Edit::Delete {
        clips: vec![between],
        with_linked: false,
    });
    let made = fx.edit(paste(&copied, &[v1], Placement::Overwrite(secs(10))));
    assert_eq!(
        fx.spans(v1),
        [
            (secs(0), secs(10)),
            (secs(10), secs(12)),
            (secs(12), secs(15)),
            (secs(15), secs(17)),
            (secs(17), secs(30)),
        ]
    );
    let ids = fx.ids(v1);
    assert_eq!(
        (ids[0], ids[1], ids[3]),
        (long, made.clips[0], made.clips[1])
    );
    // Each piece of what was there still shows its own part.
    for i in [2, 4] {
        let piece = fx.clip(ids[i]);
        assert_eq!(piece.source_in, piece.timeline_start);
    }
}

/// Two pastes' holes in one linked pair: each piece of the picture stays linked to the sound it
/// was recorded with, and to no other.
#[test]
fn linked_clips_cut_in_several_places_stay_linked_piece_by_piece() {
    for lead in [-1, 0, 1] {
        let mut fx = Fx::new(FrameRate::FPS_24);
        let (v1, a1) = (fx.v1, fx.a1);
        fx.append_av(0, 40);
        // Two short pairs with a gap between them, the sound of each starting `lead` seconds
        // after its picture.
        let mut short = Vec::new();
        for at in [50, 60] {
            for (track, at) in [(v1, at), (a1, at + lead)] {
                let made = fx.edit(Edit::Overwrite {
                    tracks: vec![track],
                    at: secs(at),
                    clip: fx.shot(at - 45, 4),
                });
                short.extend(made.clips);
            }
        }
        fx.edit(Edit::Link {
            clips: short[..2].to_vec(),
        });
        fx.edit(Edit::Link {
            clips: short[2..].to_vec(),
        });
        let copied = fx.seq().copy_clips(&short).unwrap();
        fx.edit(paste(&copied, &[v1, a1], Placement::Overwrite(secs(10))));
        let under: Vec<Vec<Clip>> = [v1, a1]
            .map(|track| {
                let clips = fx.seq().track(track).unwrap().clips().iter();
                clips
                    .filter(|c| c.timeline_end() <= secs(40) && c.source_in == c.timeline_start)
                    .cloned()
                    .collect()
            })
            .into();
        assert_eq!(under[0].len(), 3, "{lead}: {under:?}");
        assert_eq!(under[1].len(), 3, "{lead}: {under:?}");
        for (i, picture) in under[0].iter().enumerate() {
            for (j, sound) in under[1].iter().enumerate() {
                assert!(picture.link.is_some());
                assert_eq!(picture.link == sound.link, i == j, "{lead}: {i} and {j}");
            }
        }
    }
}

#[test]
fn an_inserted_paste_opens_one_gap_on_linked_tracks_too() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, a1) = (fx.v1, fx.a1);
    fx.append_av(0, 10);
    let on_v2 = fx.append_on(fx.v2, fx.shot(30, 2));
    let copied = fx.seq().copy_clips(&[on_v2]).unwrap();
    let made = fx.edit(paste(&copied, &[v1], Placement::Insert(secs(4))));
    assert_eq!(
        fx.spans(v1),
        [(secs(0), secs(4)), (secs(4), secs(6)), (secs(6), secs(12))]
    );
    assert_eq!(fx.spans(a1), [(secs(0), secs(4)), (secs(6), secs(12))]);
    assert_eq!(fx.clip(made.clips[0]).timeline_start, secs(4));
    let (v, a) = (fx.ids(v1), fx.ids(a1));
    assert_eq!(fx.clip(v[2]).link, fx.clip(a[1]).link);
    assert_ne!(fx.clip(v[0]).link, fx.clip(v[2]).link);
}

#[test]
fn a_paste_adds_the_tracks_that_are_missing_in_the_same_step() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (picture, sound) = fx.append_av(0, 4);
    let copied = fx.seq().copy_clips(&[picture, sound]).unwrap();
    let tracks = fx.seq().tracks().count();
    let made = fx.edit(Edit::Paste {
        clipping: Arc::new(copied),
        tracks: vec![None, None],
        placement: Placement::Overwrite(secs(0)),
    });
    assert_eq!(fx.seq().tracks().count(), tracks + 2);
    let on = |id| fx.seq().track_of(id).unwrap();
    assert_eq!(on(made.clips[0]).kind(), TrackKind::Video);
    assert_eq!(on(made.clips[1]).kind(), TrackKind::Audio);
    assert_eq!(made.track, Some(on(made.clips[1]).id()));
    for id in &made.clips {
        assert!(![fx.v1, fx.v2, fx.a1, fx.a2].contains(&on(*id).id()));
    }
    assert!(fx.p.undo());
    assert_eq!(fx.seq().tracks().count(), tracks, "one step");
}

#[test]
fn a_paste_that_cannot_be_right_is_refused_whole() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, v2, a1) = (fx.v1, fx.v2, fx.a1);
    let (picture, sound) = fx.append_av(0, 4);
    let copied = fx.seq().copy_clips(&[picture, sound]).unwrap();
    let at = Placement::Overwrite(secs(2));
    fx.refuse(paste(&copied, &[v1], at), EditError::NoTarget);
    fx.refuse(
        paste(&copied, &[a1, v1], at),
        EditError::WrongTrackKind {
            track: a1,
            expected: TrackKind::Video,
        },
    );
    fx.refuse(
        paste(&copied, &[v1, a1], Placement::Insert(secs(-1))),
        EditError::NegativeTime(secs(-1)),
    );
    // Two copied tracks onto one.
    let title = fx.append_generator(v2, Generator::title(1, json!({})), secs(2));
    let two = fx.seq().copy_clips(&[picture, title]).unwrap();
    fx.refuse(paste(&two, &[v1, v1], at), EditError::DuplicateTrack(v1));
    // Copying nothing, or a clip that is gone.
    assert_eq!(fx.seq().copy_clips(&[]), Err(EditError::NoTarget));
    let gone = ClipId(9_999);
    assert_eq!(
        fx.seq().copy_clips(&[picture, gone]),
        Err(EditError::NoSuchClip(gone))
    );
    fx.set_locked(a1, true);
    fx.refuse(paste(&copied, &[v1, a1], at), EditError::TrackLocked(a1));
    // A locked track can be copied from.
    assert_eq!(fx.seq().copy_clips(&[picture, sound]), Ok(copied));
}

#[test]
fn a_copy_outlives_the_clips_it_was_made_from() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (picture, sound) = fx.append_av(3, 4);
    let copied = fx.seq().copy_clips(&[picture, sound]).unwrap();
    let was = carried(fx.clip(picture));
    fx.edit(Edit::Trim {
        clip: picture,
        edge: Edge::Out,
        delta: secs(-1),
        with_linked: true,
    });
    fx.edit(Edit::Delete {
        clips: vec![picture],
        with_linked: true,
    });
    let tracks = [fx.v1, fx.a1];
    let made = fx.edit(paste(&copied, &tracks, Placement::Overwrite(secs(1))));
    assert_eq!(carried(fx.clip(made.clips[0])), was);
    assert_eq!(fx.spans(fx.v1), [(secs(1), secs(5))]);
}

#[test]
fn clips_pasted_into_another_project_play_its_media() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (picture, sound) = fx.append_av(50, 8);
    let title = fx.append_generator(fx.v2, Generator::title(1, json!({})), secs(2));
    let copied = fx.seq().copy_clips(&[picture, title, sound]).unwrap();

    let mut other = Project::new();
    let seq = other.add_sequence("Main", FrameRate::FPS_24);
    let mine = |other: &mut Project, id| {
        let map: HashMap<MediaId, MediaId> = [(fx.shot, id)].into();
        let edit = Edit::Paste {
            clipping: Arc::new(copied.clone().with_media(&map)),
            tracks: vec![None, None, None],
            placement: Placement::Append,
        };
        other.apply(seq, edit)
    };
    // Media the project doesn't have, or that is shorter than the clip, is never pasted.
    let nowhere = MediaId(77);
    assert_eq!(
        mine(&mut other, nowhere),
        Err(EditError::NoSuchMedia(nowhere))
    );
    let short = other.add_media("a/A001.mov");
    other.media_mut(short).unwrap().duration = Some(secs(55));
    assert_eq!(
        mine(&mut other, short),
        Err(EditError::OutsideMedia {
            media: short,
            start: secs(50),
            end: secs(58),
        })
    );
    assert_eq!(other.undo_label(), None, "nothing was changed");
    let whole = other.add_media("b/A001.mov");
    other.media_mut(whole).unwrap().duration = Some(secs(60));
    let made = mine(&mut other, whole).unwrap();
    let after = other.sequence(seq).unwrap();
    assert_invariants(after);
    let media = |i: usize| after.clip(made.clips[i]).unwrap().media;
    assert_eq!((media(0), media(2)), (whole, whole));
    assert!(after.clip(made.clips[1]).unwrap().is_generator());
}

/// The catalog may measure a file again and find it shorter. Its clips stay as they are, and can
/// be cut and pasted, moved to another project and duplicated like any other.
#[test]
fn a_clip_longer_than_its_file_is_known_to_be_can_be_pasted_back() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (picture, sound) = fx.append_av(50, 8);
    let known = |fx: &mut Fx, end| {
        fx.p.media_mut(fx.shot).unwrap().duration = Some(end);
        fx.p.media_ref(fx.shot).unwrap().clone()
    };
    let media = known(&mut fx, t(115, 2));
    let copied = fx.seq().copy_clips(&[picture, sound]).unwrap();
    let copied = copied.with_lengths(std::slice::from_ref(&media));
    fx.edit(Edit::Delete {
        clips: vec![picture],
        with_linked: true,
    });
    let tracks = [fx.v1, fx.a1];
    let back = paste(&copied, &tracks, Placement::Overwrite(secs(0)));
    fx.edit(back.clone());
    assert_eq!(fx.spans(fx.v1), [(secs(0), secs(8))]);

    let mut other = Project::new();
    let seq = other.add_sequence("Main", FrameRate::FPS_24);
    let there = other.add_media_from(&media);
    let map: HashMap<MediaId, MediaId> = [(fx.shot, there)].into();
    let edit = Edit::Paste {
        clipping: Arc::new(copied.clone().with_media(&map)),
        tracks: vec![None, None],
        placement: Placement::Append,
    };
    other.apply(seq, edit).unwrap();

    // Not when the file got shorter since: it may be another one.
    known(&mut fx, secs(57));
    let refused = EditError::OutsideMedia {
        media: fx.shot,
        start: secs(50),
        end: secs(58),
    };
    assert_eq!(fx.apply(back), Err(refused));
}

#[test]
fn a_source_of_another_project_comes_with_all_that_is_known_of_it() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    {
        let m = fx.p.media_mut(fx.shot).unwrap();
        m.proxy = Some("shots/A001_proxy.mov".into());
        m.metadata = json!({"framecut.catalog": {"overrides": {"profile": "x"}}});
    }
    // With a field of a newer build.
    let mut saved: serde_json::Value = serde_json::from_str(&fx.p.to_json().unwrap()).unwrap();
    saved["media"][0]["later"] = json!(3);
    let from = Project::from_json(&saved.to_string()).unwrap();
    let mut to = Project::new();
    to.add_media("other.mov");
    let id = to.add_media_from(&from.media()[0]);
    assert_ne!(id, from.media()[0].id());
    let mut there = serde_json::to_value(to.media_ref(id).unwrap()).unwrap();
    there["id"] = saved["media"][0]["id"].clone();
    assert_eq!(there, saved["media"][0]);
    assert_eq!(to.undo_label(), None);
}

/// A song cut in pieces plays on without a skip, pasted into a timeline of another rate.
#[test]
fn a_song_in_pieces_plays_on_at_another_rate() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let f = |n| FrameRate::FPS_24.time_of_frame(n);
    let mut song = Vec::new();
    let mut at = f(100);
    for frames in [7, 13, 5, 11] {
        song.push(fx.append_on(fx.a1, NewClip::new(fx.shot, at, f(frames))));
        at += f(frames);
    }
    let copied = fx.seq().copy_clips(&song).unwrap();
    for rate in [
        FrameRate::FPS_25,
        FrameRate::FPS_30,
        FrameRate::new(24000, 1001),
    ] {
        let moved = copied.clone().at_frame_rate(rate, fx.p.media()).unwrap();
        let clips = moved.tracks()[0].clips();
        assert_eq!(clips.len(), song.len());
        for c in clips {
            assert_eq!(c.source_in - c.timeline_start, f(100), "{rate:?}: {c:?}");
        }
        for pair in clips.windows(2) {
            assert_eq!(pair[0].timeline_end(), pair[1].timeline_start);
        }
    }
}

#[test]
fn titles_and_sound_are_put_on_the_frames_of_another_rate() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let rate = FrameRate::FPS_30;
    let f = |n| FrameRate::FPS_24.time_of_frame(n);
    let first = fx.append_generator(fx.v2, Generator::title(1, json!({})), f(37));
    let second = fx.append_generator(fx.v2, Generator::title(1, json!({})), f(11));
    // All there is of the file, and not a whole number of the other rate's frames.
    let len = f(1433);
    fx.p.media_mut(fx.shot).unwrap().duration = Some(len);
    let sound = fx.append_on(fx.a1, NewClip::new(fx.shot, Time::ZERO, len));
    let copied = fx.seq().copy_clips(&[first, second, sound]).unwrap();
    assert!(copied.frame_rate_is_free());
    let moved = copied.clone().at_frame_rate(rate, fx.p.media()).unwrap();
    assert_eq!(moved.frame_rate(), rate);
    let titles = moved.tracks()[0].clips();
    assert_eq!(titles[0].duration, rate.time_of_frame(46));
    assert_eq!(
        titles[1].timeline_start,
        titles[0].timeline_end(),
        "still meet"
    );
    let sound = &moved.tracks()[1].clips()[0];
    assert!(sound.duration <= len && sound.duration > len - rate.frame_duration());
    assert_eq!(moved.duration(), sound.duration);
    assert_eq!(
        copied.clone().at_frame_rate(FrameRate::FPS_24, &[]),
        Ok(copied)
    );

    // Pictures and transitions lie on the frames they were made for.
    let (picture, _) = fx.append_av(0, 2);
    let copied = fx.seq().copy_clips(&[picture]).unwrap();
    assert!(!copied.frame_rate_is_free());
    let refused = copied.at_frame_rate(rate, fx.p.media());
    assert_eq!(refused, Err(EditError::SequenceNotEmpty));
    fx.add_transition(first, TransitionSpec::cross_dissolve(f(6)), false);
    let copied = fx.seq().copy_clips(&[first, second]).unwrap();
    assert!(!copied.frame_rate_is_free());
}

/// The time `edit` takes on a film of `shots` shots with their sound, given every other shot.
fn time_with(shots: i64, edit: impl Fn(&Fx, Vec<ClipId>) -> Edit) -> Duration {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let edits = (0..shots).map(|_| Edit::Append {
        tracks: vec![fx.v1, fx.a1],
        clip: fx.shot(0, 2),
    });
    let edits = edits.collect();
    let made = fx.edit(Edit::Batch { edits }).clips;
    let picks = made.chunks(4).flat_map(|two| two[..2].to_vec()).collect();
    let edit = edit(&fx, picks);
    let start = Instant::now();
    fx.edit(edit);
    start.elapsed()
}

/// Eight times as many clips take about eight times as long to paste, over others and between
/// them, and to delete: not 64 times, which on a long film would hold up the app.
#[test]
fn many_clips_are_pasted_and_deleted_in_time_by_their_number() {
    type Make = fn(&Fx, Vec<ClipId>) -> Edit;
    let edits: [(&str, Make); 3] = [
        ("overwrite", |fx, picks| {
            let copied = fx.seq().copy_clips(&picks).unwrap();
            paste(&copied, &[fx.v1, fx.a1], Placement::Overwrite(secs(1)))
        }),
        ("insert", |fx, picks| {
            let copied = fx.seq().copy_clips(&picks).unwrap();
            paste(&copied, &[fx.v1, fx.a1], Placement::Insert(secs(1)))
        }),
        ("delete", |_, clips| Edit::Delete {
            clips,
            with_linked: true,
        }),
    ];
    for (name, edit) in edits {
        // On a busy machine one measurement says little; the shortest of a few do.
        let (mut short, mut long) = (Duration::MAX, Duration::MAX);
        let enough = (0..8).any(|_| {
            short = short.min(time_with(400, edit));
            long = long.min(time_with(3200, edit));
            long < short * 24
        });
        assert!(enough, "{name}: {short:?}, then {long:?}");
    }
}
