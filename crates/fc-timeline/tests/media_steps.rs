//! Undoable changes to media references, and the rate of a timeline without shots.

mod common;

use common::{Fx, secs};
use fc_core::{FrameRate, MediaId, Rounding, Time};
use fc_timeline::{
    Clip, Edit, EditError, Generator, MediaRef, NewClip, Placement, Project, TrackFlags, TrackKind,
};

fn at(p: &Project, id: MediaId, path: &str) -> MediaRef {
    let mut m = p.media_ref(id).unwrap().clone();
    m.path = path.into();
    m
}

#[test]
fn relinking_several_sources_is_one_undo_step() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    fx.append_av(0, 4);
    let (shot, music) = (fx.shot, fx.music);
    let before: Vec<MediaRef> = fx.p.media().to_vec();
    let revision = fx.p.revision();
    let moved = vec![
        at(&fx.p, shot, "new/A001.mov"),
        at(&fx.p, music, "new/music.wav"),
    ];
    assert_eq!(fx.p.update_media("Relink media", moved.clone()), Ok(true));
    assert_eq!(fx.p.media(), moved);
    assert_eq!(fx.p.revision(), revision + 1);
    assert_eq!(fx.p.undo_label(), Some("Relink media"));
    assert!(fx.p.undo());
    assert_eq!(fx.p.media(), before);
    // The clip added before the relink is the next step back.
    assert_eq!(fx.p.undo_label(), Some("Append"));
    assert_eq!(fx.p.redo_label(), Some("Relink media"));
    assert!(fx.p.redo());
    assert_eq!(fx.p.media(), moved);
}

#[test]
fn media_steps_and_edits_undo_in_order() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let shot = fx.shot;
    let empty = fx.seq().clone();
    fx.append_av(0, 4);
    let one = fx.seq().clone();
    let moved = at(&fx.p, shot, "new/A001.mov");
    fx.p.update_media("Relink media", vec![moved]).unwrap();
    fx.append_av(10, 4);
    // Media added meanwhile is not part of any step.
    let late = fx.p.add_media("late.mov");
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), one);
    assert_eq!(
        fx.p.media_ref(shot).unwrap().path.to_str(),
        Some("new/A001.mov")
    );
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), one);
    assert_eq!(
        fx.p.media_ref(shot).unwrap().path.to_str(),
        Some("shots/A001.mov")
    );
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), empty);
    assert!(fx.p.media_ref(late).is_some());
}

#[test]
fn a_refused_or_empty_media_change_leaves_no_step() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (shot, music) = (fx.shot, fx.music);
    let step = fx.p.undo_label();
    let revision = fx.p.revision();
    let same = vec![fx.p.media_ref(shot).unwrap().clone()];
    assert_eq!(fx.p.update_media("Relink media", same), Ok(false));
    // Named twice, even if one of them is the reference as it is.
    let now = fx.p.media_ref(shot).unwrap().clone();
    for first in [at(&fx.p, shot, "a.mov"), now] {
        let twice = vec![first, at(&fx.p, shot, "b.mov")];
        assert_eq!(
            fx.p.update_media("Relink media", twice),
            Err(EditError::DuplicateId(shot.to_string()))
        );
    }
    // A reference from another project whose ID this one doesn't have.
    let mut other = Project::new();
    other.add_media("x.mov");
    let far = (0..20).map(|_| other.add_media("y.mov")).last().unwrap();
    let foreign = vec![
        at(&fx.p, music, "c.wav"),
        other.media_ref(far).unwrap().clone(),
    ];
    assert_eq!(
        fx.p.update_media("Relink media", foreign),
        Err(EditError::NoSuchMedia(far))
    );
    assert_eq!(
        fx.p.media_ref(music).unwrap().path.to_str(),
        Some("audio/music.wav")
    );
    assert_eq!(fx.p.undo_label(), step);
    assert_eq!(fx.p.revision(), revision);
}

#[test]
fn an_empty_timeline_takes_the_first_clips_rate_in_one_step() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, a1, shot) = (fx.v1, fx.a1, fx.shot);
    let first = Edit::Batch {
        edits: vec![
            Edit::SetFrameRate {
                rate: FrameRate::FPS_60,
            },
            Edit::Append {
                tracks: vec![v1, a1],
                clip: NewClip::new(shot, secs(0), secs(2)),
            },
        ],
    };
    // `edit` checks that one undo restores the empty 24 fps sequence.
    fx.edit(first);
    assert_eq!(fx.seq().frame_rate(), FrameRate::FPS_60);
    assert_eq!(fx.p.undo_label(), Some("Append"));
}

#[test]
fn the_rate_is_fixed_once_there_are_clips() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let set = |rate| Edit::SetFrameRate { rate };
    fx.edit(set(FrameRate::FPS_30));
    assert_eq!(fx.p.undo_label(), Some("Change frame rate"));
    fx.append_av(0, 4);
    assert_eq!(
        fx.apply(set(FrameRate::FPS_24)),
        Err(EditError::SequenceNotEmpty)
    );
    // Setting the rate it has changes nothing, with clips too.
    let step = fx.p.undo_label();
    fx.apply(set(FrameRate::FPS_30)).unwrap();
    assert_eq!(fx.p.undo_label(), step);
    let absurd = FrameRate::new(i64::from(i32::MAX) + 2, 1);
    assert_eq!(
        Fx::new(FrameRate::FPS_24).apply(set(absurd)),
        Err(EditError::InvalidFrameRate(absurd))
    );
}

#[test]
fn titles_and_sound_leave_the_rate_free() {
    let ntsc = FrameRate::new(24_000, 1001);
    let (old, new) = (FrameRate::FPS_24, FrameRate::FPS_60);
    let mut fx = Fx::new(old);
    let v1 = fx.v1;
    // Two that meet, one frame each, and one apart; music as long as its file.
    for (at, frames) in [(0, 1), (1, 1), (37, 95)] {
        fx.edit(Edit::PlaceGenerator {
            tracks: vec![v1],
            placement: Placement::Overwrite(old.time_of_frame(at)),
            generator: Generator::solid_color([0.0; 3]),
            duration: old.time_of_frame(frames),
        });
    }
    let song = fx.p.add_media("song.wav");
    let length = secs(4);
    fx.p.media_mut(song).unwrap().duration = Some(length);
    fx.edit(Edit::Append {
        tracks: vec![fx.a1],
        clip: NewClip::new(song, secs(0), length),
    });
    let before = fx.seq().clone();
    assert!(before.frame_rate_is_free());

    for rate in [new, ntsc, FrameRate::new(10, 1)] {
        fx.edit(Edit::SetFrameRate { rate });
        let seq = fx.seq();
        assert_eq!(seq.frame_rate(), rate);
        let frames = |c: &Clip| {
            let frame = |t: Time| {
                let n = rate.frame_at(t, Rounding::Down);
                assert_eq!(rate.time_of_frame(n), t, "on a frame of {rate:?}");
                n
            };
            (frame(c.timeline_start), frame(c.timeline_end()))
        };
        let v: Vec<_> = seq.track(v1).unwrap().clips().iter().map(frames).collect();
        let near = |n: i64| rate.frame_at(old.time_of_frame(n), Rounding::Nearest);
        // At 10 fps two frames of 24 are less than one: each still has one.
        let second = near(1).max(1);
        let third = near(2).max(second + 1);
        assert_eq!(v, [(0, second), (second, third), (near(37), near(132))]);
        let music = &seq.track(fx.a1).unwrap().clips()[0];
        frames(music);
        assert!(music.source_out() <= length, "nothing past the file's end");
        assert!(music.duration > length - rate.frame_duration());
        assert!(fx.p.undo());
        assert_eq!(*fx.seq(), before, "one step back");
    }

    // In one step with the first shot, which fixes it.
    let (shot, tracks) = (fx.shot, vec![v1]);
    let clip = NewClip::new(shot, secs(0), secs(1));
    fx.edit(Edit::Batch {
        edits: vec![
            Edit::SetFrameRate { rate: new },
            Edit::Append { tracks, clip },
        ],
    });
    assert_eq!(fx.p.undo_label(), Some("Append"));
    assert!(!fx.seq().frame_rate_is_free());
    let back = Edit::SetFrameRate { rate: old };
    assert_eq!(fx.apply(back.clone()), Err(EditError::SequenceNotEmpty));
    assert!(fx.p.undo());
    // A locked title stays where it is, and so does the rate.
    let locked = TrackFlags {
        locked: true,
        ..TrackFlags::default()
    };
    fx.edit(Edit::SetTrackFlags {
        track: v1,
        flags: locked,
    });
    let on = Edit::SetFrameRate { rate: new };
    assert_eq!(fx.apply(on), Err(EditError::SequenceNotEmpty));
}

/// A song in three pieces on one track and all of it on another: whatever the rate, it is heard
/// without a skip at the cuts, and as one.
#[test]
fn a_song_in_pieces_plays_on_through_another_rate() {
    let old = FrameRate::FPS_24;
    // At `old`: where the song starts on the timeline, how far into its file, how long it is.
    for (at, into, frames) in [(0, 0, 200), (37, 0, 200), (41, 7, 193), (38, 0, 199)] {
        let mut fx = Fx::new(old);
        let song = fx.p.add_media("song.wav");
        fx.p.media_mut(song).unwrap().duration = Some(old.time_of_frame(into + frames));
        let frame = |n: i64| old.time_of_frame(n);
        let a2 = fx.edit(Edit::AddTrack {
            kind: TrackKind::Audio,
            index: None,
        });
        let a2 = a2.track.unwrap();
        for (track, cuts) in [(fx.a1, vec![0, 61, 62, frames]), (a2, vec![0, frames])] {
            for piece in cuts.windows(2) {
                let (from, to) = (piece[0], piece[1]);
                fx.edit(Edit::Overwrite {
                    tracks: vec![track],
                    at: frame(at + from),
                    clip: NewClip::new(song, frame(into + from), frame(to - from)),
                });
            }
        }
        for rate in [
            FrameRate::new(24_000, 1001),
            FrameRate::FPS_25,
            FrameRate::new(30_000, 1001),
            FrameRate::FPS_60,
        ] {
            fx.edit(Edit::SetFrameRate { rate });
            let begins = |c: &Clip| c.timeline_start - c.source_in;
            let seq = fx.seq();
            let (cut, whole) = (seq.track(fx.a1).unwrap(), seq.track(a2).unwrap());
            let whole = &whole.clips()[0];
            let what = format!("{at} {into} {rate:?}");
            for pair in cut.clips().windows(2) {
                assert_eq!(pair[0].timeline_end(), pair[1].timeline_start, "{what}");
                assert_eq!(pair[0].source_out(), pair[1].source_in, "a skip: {what}");
            }
            assert_eq!(begins(&cut.clips()[0]), begins(whole), "{what}");
            let last = cut.clips().last().unwrap();
            assert!(last.source_out() <= frame(into + frames), "{what}");
            // It is heard when it was, and none of its start is missing.
            let shift = begins(whole) - (frame(at) - frame(into));
            assert!(shift <= Time::ZERO, "{what}");
            assert!(-shift - shift <= rate.frame_duration(), "{what}: {shift}");
            assert!(
                into > 0 || whole.source_in < rate.frame_duration(),
                "{what}"
            );
            assert!(fx.p.undo());
        }
    }
}

#[test]
fn the_project_remembers_that_the_rate_was_chosen() {
    let old = FrameRate::FPS_24;
    let mut fx = Fx::new(old);
    let saved = |fx: &Fx| {
        let json = fx.p.to_json().unwrap();
        let seq = Project::from_json(&json).unwrap().sequence(0).cloned();
        assert_eq!(seq.as_ref(), Some(fx.seq()));
        seq.unwrap().frame_rate_chosen()
    };
    assert_eq!(saved(&fx), Some(false));
    // The rate it has already: a step of its own all the same.
    fx.edit(Edit::ChooseFrameRate { rate: old });
    assert_eq!(fx.p.undo_label(), Some("Change frame rate"));
    assert_eq!((fx.seq().frame_rate(), saved(&fx)), (old, Some(true)));
    fx.apply(Edit::SetFrameRate { rate: old }).unwrap();
    assert_eq!(saved(&fx), Some(true), "nothing changed");
    fx.edit(Edit::SetFrameRate {
        rate: FrameRate::FPS_30,
    });
    assert_eq!(saved(&fx), Some(false));
    assert!(fx.p.undo());
    assert_eq!(saved(&fx), Some(true));
    assert!(fx.p.undo());
    assert_eq!(saved(&fx), Some(false));
    // Files from before 1.4 don't say.
    let mut json: serde_json::Value = serde_json::from_str(&fx.p.to_json().unwrap()).unwrap();
    let seq = json["sequences"][0].as_object_mut().unwrap();
    assert!(seq.remove("frame_rate_chosen").is_some());
    let loaded = Project::from_json(&json.to_string()).unwrap();
    assert_eq!(loaded.sequence(0).unwrap().frame_rate_chosen(), None);
    // As with any rate, not once there are shots.
    fx.append_av(0, 4);
    let edit = Edit::ChooseFrameRate {
        rate: FrameRate::FPS_30,
    };
    assert_eq!(fx.apply(edit), Err(EditError::SequenceNotEmpty));
}

#[test]
fn removed_sources_come_back_in_their_places() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    fx.append_av(0, 4);
    let used = fx.shot;
    let (a, b) = (fx.p.add_media("a.mov"), fx.p.add_media("b.mov"));
    let last = fx.p.add_media("c.mov");
    let all = fx.p.media().to_vec();
    // One the timeline shows stays, and so does everything named with it.
    let refused = fx.p.remove_media("Remove from project", &[a, used]);
    assert_eq!(refused, Err(EditError::MediaInUse(used)));
    assert_eq!(fx.p.media(), all);
    assert_eq!(fx.p.remove_media("Remove from project", &[]), Ok(false));
    assert_eq!(fx.p.undo_label(), Some("Append"));
    assert!(fx.p.undo_sources().is_empty(), "an edit on the timeline");

    let done = fx.p.remove_media("Remove from project", &[b, a]);
    assert_eq!(done, Ok(true));
    assert!(fx.p.media_ref(a).is_none() && fx.p.media_ref(last).is_some());
    let again = fx.p.remove_media("Remove from project", &[a]);
    assert_eq!(again, Err(EditError::NoSuchMedia(a)));
    // A clip can't be placed from it meanwhile.
    let (v1, clip) = (fx.v1, NewClip::new(a, secs(0), secs(1)));
    let tracks = vec![v1];
    assert_eq!(
        fx.p.apply(0, Edit::Append { tracks, clip }),
        Err(EditError::NoSuchMedia(a))
    );
    assert_eq!(fx.p.undo_sources(), [a, b]);
    assert!(fx.p.undo());
    assert_eq!(fx.p.media(), all);
    assert_eq!(fx.p.redo_sources(), [a, b]);
    // What the catalog measures meanwhile is kept, and imports go behind.
    fx.p.media_mut(a).unwrap().duration = Some(secs(9));
    let new = fx.p.add_media("d.mov");
    assert!(fx.p.redo());
    assert!(fx.p.media_ref(b).is_none() && fx.p.media_ref(new).is_some());
    assert!(fx.p.undo());
    let ids: Vec<MediaId> = fx.p.media().iter().map(MediaRef::id).collect();
    let mut expected: Vec<MediaId> = all.iter().map(MediaRef::id).collect();
    expected.push(new);
    assert_eq!(ids, expected);
    assert_eq!(fx.p.media_ref(a).unwrap().duration, Some(secs(9)));
}
