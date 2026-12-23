//! Undoable changes to media references, and the rate of a timeline without clips.

mod common;

use common::{Fx, secs};
use fc_core::{FrameRate, MediaId};
use fc_timeline::{Edit, EditError, MediaRef, NewClip, Project};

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
