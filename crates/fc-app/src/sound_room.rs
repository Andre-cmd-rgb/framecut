//! The audio track that takes the sound of clips placed on a video track.
//!
//! The person sees and chooses where the picture goes. Its sound must not cut into other sound,
//! like the music under it: it goes on the audio track of the picture's number where all it
//! would go over belongs to shots on the picture's track, else on the first track with room for
//! it. Without one, it needs a new track.
//!
//! Not only the sound of the shots that are replaced: where that of the shot before runs on under
//! the cut, it ends at the new clip. On another track the new sound would play over that of the
//! shot it replaces. The commands (F9, F10) and a drop do the same.
//!
//! A muted track is used beside its picture, but passed over like a locked one when the sound has
//! to go elsewhere: nobody would hear it, and it would be a surprise once the track is unmuted.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use fc_core::{Time, TrackId};
use fc_timeline::{Clip, LinkGroup, NewClip, Sequence, Track, TrackKind};

use crate::append::{Place, Streams, open_tracks, target_tracks};

/// What placing clips does to the audio tracks.
enum Placed {
    /// It goes over what is there.
    Over {
        /// Where the clips with sound go, and whether their picture goes with it.
        sound: Vec<(Range<Time>, bool)>,
        /// The links of the clips the pictures go over: any sound may cut into theirs.
        replaced: HashSet<LinkGroup>,
        /// The links of all clips on the track of the pictures: the sound of a picture may.
        shots: HashSet<LinkGroup>,
    },
    /// It moves later clips.
    Between(Inserted),
}

/// Clips that are inserted one after another.
struct Inserted {
    at: Time,
    /// The track of the pictures, if it is there already.
    picture: Option<TrackId>,
    /// What each has, and how long it is.
    parts: Vec<(Streams, Time)>,
    /// The links of the clips on the track of the pictures, whose sound that of a picture may
    /// split.
    shots: HashSet<LinkGroup>,
    /// The tracks that inserting on a track at a time splits and moves, once looked up.
    moved: HashMap<(TrackId, Time), Vec<TrackId>>,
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
    let heard = |t: &Track| !t.flags().muted;
    let own = if parts.iter().any(|(s, _)| s.video && s.audio) {
        let mut video = seq.tracks_of(TrackKind::Video);
        let number = video.position(|t| Some(t.id()) == picture);
        let number = number.unwrap_or_else(|| seq.tracks_of(TrackKind::Video).count());
        audio.iter().find(|(i, _)| *i == number)
    } else {
        // Music and voice, where the commands put them.
        let tracks = target_tracks(seq, Streams::SOUND).unwrap_or_default();
        audio
            .iter()
            .find(|(_, t)| heard(t) && tracks.contains(&t.id()))
    };
    let mut placed = Placed::new(seq, picture, parts, place);
    let own = own.filter(|(_, t)| placed.spares_others(seq, t));
    let mut others = audio.iter().filter(|(_, t)| heard(t));
    let track = own.or_else(|| others.find(|(_, t)| placed.has_room(seq, t)));
    track.map(|(_, t)| t.id())
}

impl Placed {
    fn new(
        seq: &Sequence,
        picture: Option<TrackId>,
        parts: &[(Streams, NewClip)],
        place: Place,
    ) -> Placed {
        let track = picture.and_then(|id| seq.track(id));
        let links = |clips: &[Clip]| clips.iter().filter_map(|c| c.link).collect();
        let shots: HashSet<_> = track.map(|t| links(t.clips())).unwrap_or_default();
        let (mut sound, mut replaced) = (Vec::new(), HashSet::new());
        match place {
            // There is nothing after the last clip.
            Place::Append => {}
            Place::Overwrite(mut at) => {
                for (streams, clip) in parts {
                    let range = at..at + clip.duration;
                    at = range.end;
                    if let Some(track) = track.filter(|_| streams.video) {
                        replaced.extend(clips_in(track, &range).iter().filter_map(|c| c.link));
                    }
                    if streams.audio {
                        sound.push((range, streams.video));
                    }
                }
            }
            Place::Insert(at) => {
                return Placed::Between(Inserted {
                    at,
                    picture,
                    parts: parts.iter().map(|(s, c)| (*s, c.duration)).collect(),
                    shots,
                    moved: HashMap::new(),
                });
            }
        }
        Placed::Over {
            sound,
            replaced,
            shots,
        }
    }

    /// Whether sound on `track` leaves everything whole but the sound of the shots on the track of
    /// the pictures, and moves nothing that is locked.
    fn spares_others(&mut self, seq: &Sequence, track: &Track) -> bool {
        match self {
            Placed::Over {
                sound,
                replaced,
                shots,
            } => sound.iter().all(|(range, with_picture)| {
                let theirs = if *with_picture { &*shots } else { &*replaced };
                clips_in(track, range).iter().all(|c| linked_to(c, theirs))
            }),
            Placed::Between(clips) => clips.splits_nothing_else(seq, track, true),
        }
    }

    /// Whether nothing on `track` is in the way, or has to move for the sound alone.
    fn has_room(&mut self, seq: &Sequence, track: &Track) -> bool {
        match self {
            Placed::Over { sound, .. } => sound.iter().all(|(r, _)| clips_in(track, r).is_empty()),
            Placed::Between(clips) => clips.splits_nothing_else(seq, track, false),
        }
    }
}

impl Inserted {
    /// Whether the sound on `track` splits nothing that its own picture doesn't, but the sound of
    /// `shots`, and moves nothing that is locked. `move_later`: it may move later clips where the
    /// picture doesn't.
    fn splits_nothing_else(&mut self, seq: &Sequence, track: &Track, move_later: bool) -> bool {
        let known = &mut self.moved;
        let mut moved = |track: TrackId, at: Time| {
            // A track that isn't there is refused by the edit.
            let look = || seq.moved_by_insert(&[track], at).unwrap_or_default();
            known.entry((track, at)).or_insert_with(look).clone()
        };
        let ends = |t: &Track| t.clips().last().map(Clip::timeline_end);
        // Where the next clip goes on this track and on the one of the pictures, as they are
        // now: where the clip before it made room, that is still the same place.
        let (mut here, mut there) = (self.at, self.at);
        // Whether one has made room here.
        let mut open = false;
        for &(streams, length) in &self.parts {
            let picture = self.picture.filter(|_| streams.video);
            let opened = picture.map_or_else(Vec::new, |id| moved(id, there));
            let mut makes_room = opened.contains(&track.id());
            let mut picture_moves = streams.video;
            if streams.audio && !makes_room {
                if ends(track).is_some_and(|end| end > here) {
                    if !open && !move_later {
                        return false;
                    }
                    // They move, and with them the tracks of those they are linked to.
                    let with = moved(track.id(), here);
                    let whole = |id: &TrackId| {
                        seq.track(*id).is_some_and(|t| {
                            let mut split = clips_in(t, &(here..here)).iter();
                            let whole = split.all(|c| streams.video && linked_to(c, &self.shots));
                            whole && !t.flags().locked || ends(t).is_none_or(|end| end <= here)
                        })
                    };
                    let mut others = with.iter().filter(|id| !opened.contains(id));
                    if !open && !others.all(whole) {
                        return false;
                    }
                    picture_moves |= self.picture.is_some_and(|id| with.contains(&id));
                }
                makes_room = true;
            }
            open = makes_room;
            if !makes_room {
                here += length;
            }
            if !picture_moves {
                there += length;
            }
        }
        true
    }
}

fn linked_to(clip: &Clip, links: &HashSet<LinkGroup>) -> bool {
    clip.link.is_some_and(|g| links.contains(&g))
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
    use fc_core::{ClipId, FrameRate, MediaId, Rounding};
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
        for track in audio {
            let flags = TrackFlags {
                locked: dice.roll(10) == 0,
                muted: dice.roll(6) == 0,
                ..TrackFlags::default()
            };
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

    /// Clips put over a video track, or a new one, at random: only the sound of the shots on that
    /// track is ever cut, and by sound without a picture only that of the shots that are
    /// replaced. Inserted, they split nothing else on a track that their pictures don't open.
    /// Their own sound goes beside them if it can, all on one track, and on a muted one only
    /// there. The commands do the same.
    #[test]
    fn other_sound_stays_as_it_is() {
        // Beside the picture, on another track, on a new one.
        let mut counts = [[0; 3]; 2];
        let mut same = 0;
        for seed in 0..1500 {
            let mut dice = Dice(seed * 7919 + 1);
            let (p, media) = film(&mut dice);
            let before = p.sequence(0).unwrap();
            let parts: Vec<(Streams, NewClip)> = (0..1 + dice.roll(3))
                .map(|_| {
                    let kinds = [BOTH, BOTH, Streams::PICTURE, Streams::SOUND];
                    let streams = kinds[dice.roll(4) as usize];
                    let from = Time::from_secs_int(10);
                    let clip = NewClip::new(media, from, frames(4 + dice.roll(5) * 4));
                    (streams, clip)
                })
                .collect();
            let video: Vec<TrackId> = before.tracks_of(TrackKind::Video).map(Track::id).collect();
            let (onto, picture) = match dice.roll(4) {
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
            // They put music alone over the music track, as asked.
            if picture == Some(video[0]) && !parts.iter().any(|(s, _)| *s == Streams::SOUND) {
                let command = placement_onto(&p, 0, Vec::new(), &parts, Onto::Free, place).unwrap();
                assert_eq!(command.edits, planned.edits, "{seed}: {place:?}");
                assert_eq!(command.sound, planned.sound);
                same += 1;
            }
            let made = p.preview(0, &one_step(planned.edits).unwrap());

            // What the pictures go over or open, clip by clip.
            let shots = picture.and_then(|id| before.track(id)).map(Track::clips);
            let shots: Vec<_> = shots.unwrap_or_default().iter().map(|c| c.link).collect();
            let mut replaced = Vec::new();
            let (mut with_picture, mut sound_alone) = (Vec::new(), Vec::new());
            let mut start = at;
            for (streams, clip) in &parts {
                let end = start + clip.duration;
                match *streams {
                    BOTH => with_picture.push(start),
                    Streams::SOUND => sound_alone.push(start..end),
                    _ => {}
                }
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
            // What inserting the pictures alone splits, each where it goes with the others.
            let mut start = at;
            let mut alone = Vec::new();
            for (streams, clip) in &parts {
                let (tracks, at, clip) = (Vec::from_iter(picture), start, clip.clone());
                start += clip.duration;
                if insert && picture.is_some() && streams.video {
                    alone.push(Edit::Insert { tracks, at, clip });
                }
            }
            let alone = one_step(alone).map(|edit| all(&p.preview(0, &edit).unwrap().0));
            let alone = alone.unwrap_or_else(|| all(before));
            // Whether something the pictures leave alone is cut or gone in `seq`.
            let cut = |seq: &Sequence| {
                let now = all(seq);
                all(before).into_iter().any(|was| {
                    let find = |clips: &[(ClipId, TrackId, [Time; 3])]| {
                        let same = clips.iter().find(|c| (c.0, c.1) == (was.0, was.1));
                        same.map(|c| c.2)
                    };
                    let old = before.clip(was.0).unwrap();
                    let of_shots = old.link.is_some() && shots.contains(&old.link);
                    if insert {
                        // Later clips move.
                        let part = |clips: &[_]| find(clips).map(|c| (c[1], c[2]));
                        let by_theirs = find(&now)
                            .is_some_and(|c| of_shots && with_picture.contains(&(c[0] + c[1])));
                        let now = part(&now);
                        now != part(&[was]) && now != part(&alone) && !by_theirs
                    } else {
                        let replaced = old.link.is_some_and(|g| replaced.contains(&g));
                        let mut alone = sound_alone.iter();
                        let under = |r: &Range<Time>| {
                            old.timeline_start < r.end && old.timeline_end() > r.start
                        };
                        let theirs = replaced || of_shots && !alone.any(under);
                        Some(was.1) != picture && !theirs && find(&now) != Some(was.2)
                    }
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
            let muted = |t: &Track| t.flags().muted;
            if !parts.iter().any(|(s, _)| s.video && s.audio) {
                assert!(!before.track(sound).is_some_and(muted), "{seed}");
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
            } else if let Some(track) = before.track(sound) {
                assert!(!muted(track), "{seed}: nobody would hear it");
                1
            } else {
                // Nowhere is there room.
                let mut open = open_tracks(before, TrackKind::Audio);
                open.retain(|(_, t)| !muted(t));
                for (_, track) in open {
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
        assert!(same > 100, "{same} compared with the commands");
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

    /// Where the pieces of the clips on the track are, by the frame each starts and ends on.
    fn pieces(seq: &Sequence, track: TrackId) -> Vec<(i64, i64)> {
        let frame = |t| seq.frame_rate().frame_at(t, Rounding::Nearest);
        let clips = seq.track(track).unwrap().clips().iter();
        clips
            .map(|c| (frame(c.timeline_start), frame(c.timeline_end())))
            .collect()
    }

    /// A picture opens the tracks of what is linked to later clips. That says nothing about the
    /// place of a sound before or after it: a song there isn't split by music that is inserted
    /// before the first shot, or by the sound of the next one.
    #[test]
    fn sound_between_pictures_splits_no_song() {
        let before = vec![(Streams::SOUND, 10), (BOTH, 5)];
        let between = vec![(Streams::PICTURE, 5), (Streams::SOUND, 10), (BOTH, 5)];
        for (parts, commands, song) in [(before, false, 10), (between, true, 22)] {
            let mut p = crate::demo::empty();
            let media = p.add_media("a.mov");
            let seq = p.sequence(0).unwrap();
            let [v1, a1] = [TrackKind::Video, TrackKind::Audio]
                .map(|kind| seq.tracks_of(kind).next().unwrap().id());
            let clip = |len| NewClip::new(media, Time::ZERO, frames(len));
            let mut put = |tracks, at, len| {
                let (at, clip) = (frames(at), clip(len));
                let made = p.apply(0, Edit::Overwrite { tracks, at, clip });
                made.unwrap().clips[0]
            };
            // A shot with its sound under the start of it only, and the song on the same track.
            put(vec![v1, a1], 0, 20);
            put(vec![a1], 10, 10);
            let song = put(vec![a1], song, 40);

            let onto = if commands {
                Onto::Free
            } else {
                Onto::Track(v1)
            };
            let parts: Vec<_> = parts.iter().map(|(s, len)| (*s, clip(*len))).collect();
            let place = Place::Insert(frames(15));
            let planned = placement_onto(&p, 0, Vec::new(), &parts, onto, place).unwrap();
            let (after, _) = p.preview(0, &one_step(planned.edits).unwrap()).unwrap();
            let left = after.clip(song).unwrap().duration;
            assert_eq!(left, frames(40), "{:?}", pieces(&after, a1));
        }
    }

    /// The clip a picture splits on its own track is not in the way of its sound.
    #[test]
    fn inserted_sound_goes_beside_a_picture_that_splits_another() {
        let mut p = crate::demo::empty();
        let media = p.add_media("a.mov");
        let seq = p.sequence(0).unwrap();
        let [v1, a1] = [TrackKind::Video, TrackKind::Audio]
            .map(|kind| seq.tracks_of(kind).next().unwrap().id());
        let clip = |len| NewClip::new(media, Time::ZERO, frames(len));
        let mut put = |track, at, len| {
            let (tracks, at, clip) = (vec![track], frames(at), clip(len));
            let made = p.apply(0, Edit::Overwrite { tracks, at, clip });
            made.unwrap().clips[0]
        };
        // The sound of the first shot is heard later, under the second.
        let first = put(v1, 0, 12);
        put(v1, 12, 24);
        let late = put(a1, 30, 24);
        let clips = vec![first, late];
        p.apply(0, Edit::Link { clips }).unwrap();
        let parts = [(BOTH, clip(6))];
        let place = Place::Insert(frames(20));
        let planned = placement_onto(&p, 0, Vec::new(), &parts, Onto::Free, place).unwrap();
        assert_eq!(planned.sound, None);
        let (after, _) = p.preview(0, &one_step(planned.edits).unwrap()).unwrap();
        assert_eq!(pieces(&after, v1), [(0, 12), (12, 20), (20, 26), (26, 42)]);
        assert_eq!(pieces(&after, a1), [(20, 26), (36, 60)]);
    }

    /// A locked track where nothing would move is not in the way either.
    #[test]
    fn a_locked_track_with_earlier_clips_stops_no_sound() {
        let mut p = crate::demo::empty();
        let media = p.add_media("a.mov");
        let seq = p.sequence(0).unwrap();
        let of = |kind| Vec::from_iter(seq.tracks_of(kind).map(Track::id));
        let (video, audio) = (of(TrackKind::Video), of(TrackKind::Audio));
        let clip = |len| NewClip::new(media, Time::ZERO, frames(len));
        // A shot with a cutaway linked to it, and its sound runs on after both.
        let mut clips = Vec::new();
        for (track, len) in [(video[0], 24), (video[1], 12), (audio[0], 30)] {
            let (tracks, at, clip) = (vec![track], Time::ZERO, clip(len));
            let made = p.apply(0, Edit::Overwrite { tracks, at, clip });
            clips.extend(made.unwrap().clips);
        }
        p.apply(0, Edit::Link { clips }).unwrap();
        let flags = TrackFlags {
            locked: true,
            ..TrackFlags::default()
        };
        let track = video[1];
        p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
        let place = Place::Insert(frames(24));
        let parts = [(BOTH, clip(6))];
        let planned = placement_onto(&p, 0, Vec::new(), &parts, Onto::Free, place).unwrap();
        assert_eq!(planned.sound, None);
        let (after, _) = p.preview(0, &one_step(planned.edits).unwrap()).unwrap();
        assert_eq!(pieces(&after, audio[0]), [(0, 24), (24, 30), (30, 36)]);
    }

    /// Over shots whose sound runs on under the next one, or starts before them, a drop does what
    /// F9 and F10 do: the sound goes beside the picture, and under a new shot plays nothing but
    /// its own sound and the music, which stays whole.
    #[test]
    fn a_drop_and_the_commands_do_the_same_at_split_edits() {
        let mut split = 0;
        for seed in 0..400 {
            let mut dice = Dice(seed * 6007 + 5);
            let mut p = crate::demo::empty();
            let media = p.add_media("a.mov");
            let seq = p.sequence(0).unwrap();
            let [v1, a1] = [TrackKind::Video, TrackKind::Audio]
                .map(|kind| seq.tracks_of(kind).next().unwrap().id());
            let a2 = seq.tracks_of(TrackKind::Audio).nth(1).unwrap().id();
            let clip = |len| NewClip::new(media, Time::from_secs_int(20), frames(len));
            let (mut cuts, mut sounds) = (Vec::new(), Vec::new());
            for _ in 0..2 + dice.roll(4) {
                let (tracks, clip) = (vec![v1, a1], clip(24 + dice.roll(40)));
                let made = p.apply(0, Edit::Append { tracks, clip }).unwrap();
                let shot = p.sequence(0).unwrap().clip(made.clips[0]).unwrap();
                cuts.extend([shot.timeline_start, shot.timeline_end()]);
                sounds.push(made.clips[1]);
            }
            for (i, clip) in sounds.iter().copied().enumerate() {
                let (delta, with_linked) = (frames(dice.roll(17) - 8), false);
                let edit = if i + 1 < sounds.len() {
                    Edit::Roll {
                        clip,
                        delta,
                        with_linked,
                    }
                } else {
                    Edit::Trim {
                        clip,
                        edge: fc_timeline::Edge::Out,
                        delta,
                        with_linked,
                    }
                };
                p.apply(0, edit).unwrap();
            }
            let song = Edit::Append {
                tracks: vec![a2],
                clip: clip(400),
            };
            let song = p.apply(0, song).unwrap().clips[0];
            let at = match dice.roll(3) {
                0 => frames(dice.roll(200)),
                _ => cuts[dice.roll(cuts.len() as i64) as usize],
            };
            let seq = p.sequence(0).unwrap();
            split += usize::from(!clips_in(seq.track(a1).unwrap(), &(at..at)).is_empty());
            let parts = [(BOTH, clip(4 + dice.roll(80)))];
            let length = parts[0].1.duration;
            for place in [Place::Insert(at), Place::Overwrite(at)] {
                let beside = placement(seq, &parts, None, place).unwrap();
                for onto in [Onto::Free, Onto::Track(v1)] {
                    let planned = placement_onto(&p, 0, Vec::new(), &parts, onto, place).unwrap();
                    assert_eq!(
                        planned.edits, beside,
                        "{seed} {onto:?}: {:?}",
                        planned.sound
                    );
                    assert_eq!(planned.sound, None);
                }
                let (after, made) = p.preview(0, &one_step(beside).unwrap()).unwrap();
                let audio = after.tracks_of(TrackKind::Audio);
                let mut heard = audio.flat_map(|t| clips_in(t, &(at..at + length)));
                assert!(
                    heard.all(|c| c.id == song || made.clips.contains(&c.id)),
                    "{seed}"
                );
                assert_eq!(after.clip(song), seq.clip(song), "{seed}: {place:?}");
            }
        }
        assert!(split > 100, "{split} where sound plays");
    }
}
