//! The audio track that takes the sound of clips placed on a video track.
//!
//! The person sees and chooses where the picture goes. Its sound must not cut into other sound,
//! like the music under it: it goes on the audio track of the picture's number where all it
//! would go over belongs to the pictures that are replaced, else on the first track with room
//! for it. Without one, it needs a new track.

use std::collections::HashSet;
use std::ops::Range;

use fc_core::{Time, TrackId};
use fc_timeline::{Clip, LinkGroup, NewClip, Sequence, Track, TrackKind};

use crate::append::{Place, Streams, open_tracks, target_tracks};

/// What placing clips does to the audio tracks.
enum Placed {
    /// It goes over what is there.
    Over {
        /// Where the clips with sound go.
        sound: Vec<Range<Time>>,
        /// The links of the clips the pictures go over.
        replaced: HashSet<LinkGroup>,
    },
    /// It moves later clips.
    Between {
        /// Where a track that only the sound goes on would be split, before anything moved.
        at: Vec<Time>,
        /// The tracks that are split and moved for the pictures anyway.
        moved: Vec<TrackId>,
    },
}

/// The track for all the sound of `parts`, placed one after another at `place` with their
/// pictures on the video track `picture` (`None`: a new one); `None` when it needs a new track.
pub(crate) fn sound_track(
    seq: &Sequence,
    picture: Option<TrackId>,
    parts: &[(Streams, NewClip)],
    place: Place,
) -> Option<TrackId> {
    let audio = open_tracks(seq, TrackKind::Audio);
    let own = if parts.iter().any(|(s, _)| s.video && s.audio) {
        let mut video = seq.tracks_of(TrackKind::Video);
        let number = video.position(|t| Some(t.id()) == picture);
        let number = number.unwrap_or_else(|| seq.tracks_of(TrackKind::Video).count());
        audio.iter().find(|(i, _)| *i == number)
    } else {
        // Music and voice, where the commands put them.
        let tracks = target_tracks(seq, Streams::SOUND).unwrap_or_default();
        audio.iter().find(|(_, t)| tracks.contains(&t.id()))
    };
    let placed = Placed::new(seq, picture, parts, place);
    let own = own.filter(|(_, t)| placed.spares_others(seq, t));
    let track = own.or_else(|| audio.iter().find(|(_, t)| placed.has_room(t)));
    track.map(|(_, t)| t.id())
}

impl Placed {
    fn new(
        seq: &Sequence,
        picture: Option<TrackId>,
        parts: &[(Streams, NewClip)],
        place: Place,
    ) -> Placed {
        let shown = parts.iter().any(|(s, _)| s.video);
        let picture = picture.filter(|_| shown);
        let mut sound = Vec::new();
        match place {
            // There is nothing after the last clip.
            Place::Append => Placed::Over {
                sound,
                replaced: HashSet::new(),
            },
            Place::Overwrite(mut at) => {
                let track = picture.and_then(|id| seq.track(id));
                let mut replaced = HashSet::new();
                for (streams, clip) in parts {
                    let range = at..at + clip.duration;
                    at = range.end;
                    if let Some(track) = track.filter(|_| streams.video) {
                        replaced.extend(clips_in(track, &range).iter().filter_map(|c| c.link));
                    }
                    if streams.audio {
                        sound.push(range);
                    }
                }
                Placed::Over { sound, replaced }
            }
            Place::Insert(mut at) => {
                let from = at;
                let mut splits = Vec::new();
                for (streams, clip) in parts {
                    if streams.audio {
                        // The clips after it make room, so the next one is still here.
                        splits.push(at);
                    } else {
                        at += clip.duration;
                    }
                }
                splits.dedup();
                // A track that isn't there is refused by the edit.
                let moved = picture.and_then(|id| seq.moved_by_insert(&[id], from).ok());
                Placed::Between {
                    at: splits,
                    moved: moved.unwrap_or_default(),
                }
            }
        }
    }

    /// Whether sound on `track` leaves everything whole but the sound of the pictures that are
    /// replaced, and moves nothing that is locked.
    fn spares_others(&self, seq: &Sequence, track: &Track) -> bool {
        match self {
            Placed::Over { sound, replaced } => {
                let belongs = |c: &Clip| c.link.is_some_and(|g| replaced.contains(&g));
                sound.iter().all(|r| clips_in(track, r).iter().all(belongs))
            }
            Placed::Between { at, moved } => {
                // Later clips on it move, and with them the tracks of those they are linked to.
                let opens = |at: &Time| {
                    let whole = |id: &TrackId| {
                        let track = seq.track(*id).filter(|t| !t.flags().locked);
                        track.is_some_and(|t| clips_in(t, &(*at..*at)).is_empty())
                    };
                    let with = seq.moved_by_insert(&[track.id()], *at);
                    with.is_ok_and(|tracks| tracks.iter().all(whole))
                };
                moved.contains(&track.id()) || at.iter().all(opens)
            }
        }
    }

    /// Whether nothing on `track` is in the way, or has to move for the sound alone.
    fn has_room(&self, track: &Track) -> bool {
        match self {
            Placed::Over { sound, .. } => sound.iter().all(|r| clips_in(track, r).is_empty()),
            Placed::Between { at, moved } => {
                let end = track.clips().last().map(Clip::timeline_end);
                let after = |at: &Time| end.is_some_and(|end| end > *at);
                moved.contains(&track.id()) || !at.first().is_some_and(after)
            }
        }
    }
}

/// The clips of `track` that play in `range`; for one without length, the one it would split.
fn clips_in<'a>(track: &'a Track, range: &Range<Time>) -> &'a [Clip] {
    let clips = track.clips();
    let first = clips.partition_point(|c| c.timeline_end() <= range.start);
    let last = clips.partition_point(|c| c.timeline_start < range.end);
    &clips[first..last.max(first)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::append::{Lane, Onto, placement, placement_onto};
    use crate::testing::Dice;
    use crate::workspace::one_step;
    use fc_core::{ClipId, FrameRate, MediaId};
    use fc_timeline::{Edit, Project, TrackFlags};

    fn frames(n: i64) -> Time {
        FrameRate::FPS_24.time_of_frame(n)
    }

    const BOTH: Streams = Streams {
        video: true,
        audio: true,
    };

    /// Shots with and without sound, music, and sounds that start before or after their
    /// picture, on three tracks of each kind.
    fn film(dice: &mut Dice) -> (Project, MediaId) {
        let mut p = Project::new();
        let media = p.add_media("a.mov");
        p.add_sequence("Main", FrameRate::FPS_24);
        let [video, audio] = [TrackKind::Video, TrackKind::Audio].map(|kind| {
            let add = |_| {
                let edit = Edit::AddTrack { kind, index: None };
                p.apply(0, edit).unwrap().track.unwrap()
            };
            (0..3).map(add).collect::<Vec<TrackId>>()
        });
        for _ in 0..dice.roll(16) {
            let v = video[dice.roll(3) as usize];
            let a = audio[dice.roll(3) as usize];
            let tracks = [vec![v, a], vec![v, a], vec![v], vec![a]][dice.roll(4) as usize].clone();
            let len = [6, 12, 24, 90][dice.roll(4) as usize];
            let (at, from) = (frames(dice.roll(30) * 4), Time::from_secs_int(60));
            let clip = NewClip::new(media, from, frames(len));
            let made = p.apply(0, Edit::Overwrite { tracks, at, clip }).unwrap();
            if made.clips.len() == 2 && dice.roll(3) == 0 {
                // Refused where another is in the way.
                let _ = p.apply(
                    0,
                    Edit::Move {
                        clip: made.clips[1],
                        to: at + frames([-4, 4][dice.roll(2) as usize]),
                        track: None,
                        with_linked: false,
                    },
                );
            }
        }
        if dice.roll(4) == 0 {
            let flags = TrackFlags {
                locked: true,
                ..TrackFlags::default()
            };
            let track = audio[dice.roll(3) as usize];
            p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
        }
        (p, media)
    }

    /// The clips with their track, start, length and place in the source.
    fn all(seq: &Sequence) -> Vec<(ClipId, TrackId, [Time; 3])> {
        let clips = seq
            .tracks()
            .flat_map(|t| t.clips().iter().map(|c| (t.id(), c)));
        clips
            .map(|(t, c)| (c.id, t, [c.timeline_start, c.duration, c.source_in]))
            .collect()
    }

    /// Clips put over a video track, or a new one, at random: sound that isn't linked to what
    /// their pictures go over is never changed. Inserted, they split nothing on a track that
    /// their pictures don't open. Their own sound goes beside them if it can, all on one track.
    #[test]
    fn other_sound_stays_as_it_is() {
        // Beside the picture, on another track, on a new one.
        let mut counts = [[0; 3]; 2];
        for seed in 0..1500 {
            let mut dice = Dice(seed * 7919 + 1);
            let (p, media) = film(&mut dice);
            let before = p.sequence(0).unwrap();
            let commands = dice.roll(4) == 0;
            let parts: Vec<(Streams, NewClip)> = (0..1 + dice.roll(3))
                .map(|_| {
                    // The commands put music over the music track, as asked.
                    let kinds = if commands { 3 } else { 4 };
                    let streams =
                        [BOTH, BOTH, Streams::PICTURE, Streams::SOUND][dice.roll(kinds) as usize];
                    let from = Time::from_secs_int(10);
                    let clip = NewClip::new(media, from, frames(4 + dice.roll(5) * 4));
                    (streams, clip)
                })
                .collect();
            let video: Vec<TrackId> = before.tracks_of(TrackKind::Video).map(Track::id).collect();
            let (onto, picture) = match dice.roll(4) {
                _ if commands => (Onto::Free, Some(video[0])),
                3 => (Onto::NewTrack(TrackKind::Video), None),
                i => (Onto::Track(video[i as usize]), Some(video[i as usize])),
            };
            let at = frames(dice.roll(130));
            let insert = dice.roll(2) == 0;
            let place = if insert {
                Place::Insert(at)
            } else {
                Place::Overwrite(at)
            };
            let planned = match placement_onto(&p, 0, Vec::new(), &parts, onto, place) {
                Ok(planned) => planned,
                Err((_, why)) => panic!("{seed}: {why}"),
            };
            let made = p.preview(0, &one_step(planned.edits).unwrap());

            // What the pictures go over or open, clip by clip.
            let mut replaced = Vec::new();
            let mut start = at;
            for (streams, clip) in &parts {
                let end = start + clip.duration;
                let under = picture.and_then(|id| before.track(id)).into_iter();
                let under = under.flat_map(Track::clips).filter(|c| {
                    streams.video && c.timeline_start < end && c.timeline_end() > start
                });
                replaced.extend(under.filter_map(|c| c.link));
                start = end;
            }
            let shown = picture.filter(|_| parts.iter().any(|(s, _)| s.video));
            let opened = |tracks: &[TrackId]| before.moved_by_insert(tracks, at).unwrap();
            let by_picture = shown.map_or_else(Vec::new, |id| opened(&[id]));
            let locked = |id: &TrackId| before.track(*id).unwrap().flags().locked;
            let (after, created) = match made {
                Ok(made) => made,
                // The clips after the picture can't move without what is linked to them.
                Err(_) if insert && by_picture.iter().any(locked) => continue,
                Err(e) => panic!("{seed}: {e}"),
            };
            // Whether something the pictures leave alone is cut or gone in `seq`.
            let cut = |seq: &Sequence| {
                let now = all(seq);
                all(before).into_iter().any(|was| {
                    let spared = if insert {
                        !by_picture.contains(&was.1)
                    } else {
                        let link = before.clip(was.0).unwrap().link;
                        Some(was.1) != picture && !link.is_some_and(|g| replaced.contains(&g))
                    };
                    let same = |c: &(ClipId, TrackId, [Time; 3])| {
                        // Later clips move for an insert.
                        (c.0, c.1) == (was.0, was.1)
                            && c.2[1..] == was.2[1..]
                            && (insert || c.2[0] == was.2[0])
                    };
                    spared && !now.iter().any(same)
                })
            };
            assert!(!cut(&after), "{seed}: {place:?} {onto:?}");

            // Every sound is there, on one track.
            let mut on: Vec<TrackId> = (created.clips.iter())
                .map(|c| after.track_of(*c).unwrap())
                .filter(|t| t.kind() == TrackKind::Audio)
                .map(Track::id)
                .collect();
            let heard = parts.iter().filter(|(s, _)| s.audio).count();
            assert_eq!(on.len(), heard, "{seed}");
            on.dedup();
            assert!(on.len() < 2, "{seed}: {on:?}");
            let Some(&sound) = on.first() else {
                assert_eq!(planned.sound, None);
                continue;
            };
            if insert && before.track(sound).is_some() {
                let moved = opened(&[&[sound][..], shown.as_slice()].concat());
                let now = all(&after);
                for was in all(before).iter().filter(|s| !moved.contains(&s.1)) {
                    assert!(now.contains(was), "{seed}: {was:?} moved");
                }
            }
            if !parts.iter().any(|(s, _)| s.video && s.audio) {
                continue;
            }
            let number = match picture {
                Some(id) => video.iter().position(|v| *v == id).unwrap(),
                None => video.len(),
            };
            let beside = before.tracks_of(TrackKind::Audio).nth(number);
            let beside = beside.map(Track::id).filter(|id| {
                !before.track(*id).unwrap().flags().locked && {
                    let lane = Lane {
                        track: picture.unwrap(),
                        sound: Some(*id),
                        music: Some(*id),
                    };
                    let edits = placement(before, &parts, Some(lane), place).unwrap();
                    let alone = p.preview(0, &one_step(edits).unwrap());
                    alone.is_ok_and(|(seq, _)| !cut(&seq))
                }
            });
            let which = if let Some(beside) = beside {
                assert_eq!(sound, beside, "{seed}: nothing is in the way there");
                assert_eq!(planned.sound, None);
                0
            } else if before.track(sound).is_some() {
                1
            } else {
                // Nowhere is there room.
                for (_, track) in open_tracks(before, TrackKind::Audio) {
                    let last = start.max(at);
                    let any =
                        |c: &Clip| c.timeline_end() > at && (insert || c.timeline_start < last);
                    assert!(track.clips().iter().any(any), "{seed}: {:?}", track.id());
                }
                2
            };
            counts[usize::from(insert)][which] += 1;
        }
        assert!(
            counts.iter().flatten().all(|n| *n > 30),
            "all of it was tried: {counts:?}"
        );
    }

    /// A song under the place where a clip is inserted isn't split, and one on a track of its
    /// own doesn't move.
    #[test]
    fn an_insert_leaves_the_song_alone() {
        let mut p = crate::demo::empty();
        let media = p.add_media("a.mov");
        let track = |p: &Project, kind, i| {
            let mut tracks = p.sequence(0).unwrap().tracks_of(kind);
            tracks.nth(i).map(Track::id).unwrap()
        };
        let (v1, v2) = (
            track(&p, TrackKind::Video, 0),
            track(&p, TrackKind::Video, 1),
        );
        let (a1, a2) = (
            track(&p, TrackKind::Audio, 0),
            track(&p, TrackKind::Audio, 1),
        );
        let clip = |len| NewClip::new(media, Time::ZERO, frames(len));
        for (tracks, len) in [(vec![v1, a1], 48), (vec![a2], 96)] {
            let (at, clip) = (Time::ZERO, clip(len));
            p.apply(0, Edit::Overwrite { tracks, at, clip }).unwrap();
        }
        let song = p.sequence(0).unwrap().track(a2).unwrap().clips()[0].clone();
        for (onto, pieces) in [(Onto::Free, 3), (Onto::Track(v2), 1)] {
            let place = Place::Insert(frames(24));
            let planned = placement_onto(&p, 0, Vec::new(), &[(BOTH, clip(12))], onto, place);
            let edit = one_step(planned.unwrap().edits).unwrap();
            let (seq, _) = p.preview(0, &edit).unwrap();
            assert_eq!(seq.track(a2).unwrap().clips(), std::slice::from_ref(&song));
            // On V1 and A1 it splits the shot; over V2 it moves nothing.
            let shots = [v1, a1].map(|t| seq.track(t).unwrap().clips().len());
            assert_eq!(shots, [pieces; 2]);
        }
    }
}
