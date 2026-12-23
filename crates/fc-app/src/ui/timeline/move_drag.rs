//! Selected clips dragged as one: every clip moves by the same time, and those of the grabbed
//! clip's kind by the same number of tracks. Sound linked to a picture follows it in time only,
//! as with a single clip.
//!
//! The drop is one batch of moves. Each clip is moved alone, in an order in which none lands
//! on one that still has to move, so the batch is refused only when a clip that stays is in the
//! way.

use std::collections::{HashMap, HashSet};

use fc_core::{ClipId, Time, TrackId};
use fc_timeline::{Clip, Edit, Sequence, Track, Transition};

/// What moves with a grabbed clip because it is selected with it.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// The clips that change tracks with it: selected ones of its kind, itself included.
    across: HashSet<ClipId>,
    /// Their tracks, without repeats.
    tracks: Vec<TrackId>,
    /// Where the first clip that moves starts and the last one ends.
    pub start: Time,
    pub end: Time,
    /// Why the clips can't go as many tracks up or down as the pointer is.
    pub blocked: Option<Blocked>,
}

/// Why clips can't change tracks together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// There is no such track for one of them.
    NoTrack,
    Locked(TrackId),
}

impl Block {
    /// `moving` are the clips `selected` with `grabbed`, and their partners with linked
    /// selection. `None` when only `group`, the grabbed clip and its own partners, is selected.
    pub fn new(
        seq: &Sequence,
        grabbed: ClipId,
        group: &[ClipId],
        selected: &[ClipId],
        moving: &[ClipId],
    ) -> Option<Block> {
        if !selected.contains(&grabbed) || selected.iter().all(|c| group.contains(c)) {
            return None;
        }
        let kind = seq.track_of(grabbed)?.kind();
        let mut across = HashSet::new();
        let mut tracks = Vec::new();
        for (track, clip) in seq.clips_of(selected) {
            if track.kind() == kind {
                across.insert(clip.id);
                if !tracks.contains(&track.id()) {
                    tracks.push(track.id());
                }
            }
        }
        let all = seq.clips_of(moving);
        Some(Block {
            across,
            tracks,
            start: all.iter().map(|(_, c)| c.timeline_start).min()?,
            end: all.iter().map(|(_, c)| c.timeline_end()).max()?,
            blocked: None,
        })
    }

    /// Whether every clip that would change tracks can go as far as from track `from` to `to`.
    pub fn fits(&self, seq: &Sequence, from: TrackId, to: TrackId) -> Result<(), Blocked> {
        let landing = landing(seq, from, to);
        for track in &self.tracks {
            let to = landing.get(track).ok_or(Blocked::NoTrack)?;
            if seq.track(*to).is_some_and(|t| t.flags().locked) {
                return Err(Blocked::Locked(*to));
            }
        }
        Ok(())
    }

    /// Whether `clip` changes tracks with the grabbed one.
    pub fn crosses(&self, clip: ClipId) -> bool {
        self.across.contains(&clip)
    }

    /// The transitions between clips that go on together, on the same track, each with the
    /// track it is on.
    pub fn kept<'a>(
        &self,
        seq: &'a Sequence,
        moving: &[ClipId],
        changes_track: bool,
    ) -> Vec<(TrackId, &'a Transition)> {
        let moving: HashSet<ClipId> = moving.iter().copied().collect();
        let together = |(_, tr): &(TrackId, &Transition)| {
            moving.contains(&tr.from)
                && moving.contains(&tr.to)
                && (!changes_track || self.crosses(tr.from) == self.crosses(tr.to))
        };
        seq.tracks()
            .flat_map(|t| t.transitions().iter().map(|tr| (t.id(), tr)))
            .filter(together)
            .collect()
    }

    /// The edit that moves `moving` by `delta`, and the ones that change tracks by as many as
    /// from track `from` to `to`; `None` when that changes nothing.
    pub fn edit(
        &self,
        seq: &Sequence,
        moving: &[ClipId],
        delta: Time,
        from: TrackId,
        to: TrackId,
    ) -> Option<Edit> {
        if delta == Time::ZERO && from == to {
            return None;
        }
        let order: HashMap<TrackId, usize> = seq.tracks().map(Track::id).zip(0..).collect();
        let landing = landing(seq, from, to);
        let up = order.get(&to) > order.get(&from);
        let mut clips: Vec<(usize, &Track, &Clip)> = seq
            .clips_of(moving)
            .into_iter()
            .filter_map(|(track, clip)| Some((*order.get(&track.id())?, track, clip)))
            .collect();
        // The tracks the others go to are left first, and on each the clips ahead go first.
        clips.sort_by(|(a, _, x), (b, _, y)| {
            let tracks = if up { b.cmp(a) } else { a.cmp(b) };
            let times = x.timeline_start.cmp(&y.timeline_start);
            let later = delta > Time::ZERO;
            tracks.then(if later { times.reverse() } else { times })
        });
        let moves = clips.iter().filter_map(|(_, track, clip)| {
            let to = self.crosses(clip.id).then(|| landing.get(&track.id()));
            let to = to.flatten().copied().filter(|to| *to != track.id());
            (delta != Time::ZERO || to.is_some()).then(|| Edit::Move {
                clip: clip.id,
                to: clip.timeline_start + delta,
                track: to,
                with_linked: false,
            })
        });
        let mut edits: Vec<Edit> = moves.collect();
        // Moved one by one, clips part for a moment, which takes the transitions between them.
        let kept = self.kept(seq, moving, from != to).into_iter();
        let parted = kept.filter(|(_, tr)| delta != Time::ZERO || self.crosses(tr.from));
        edits.extend(parted.map(|(_, tr)| Edit::AddTransition {
            clip: tr.from,
            transition: tr.spec(),
            with_linked: false,
        }));
        (!edits.is_empty()).then_some(Edit::Batch { edits })
    }
}

/// Where clips on each track of the kind of `from` and `to` go when one goes from `from` to
/// `to`, without the tracks that have none there.
pub(super) fn landing(seq: &Sequence, from: TrackId, to: TrackId) -> HashMap<TrackId, TrackId> {
    let Some(kind) = seq.track(from).map(|t| t.kind()) else {
        return HashMap::new();
    };
    let tracks: Vec<TrackId> = seq.tracks_of(kind).map(Track::id).collect();
    let place = |id| tracks.iter().position(|t| *t == id);
    let (Some(a), Some(b)) = (place(from), place(to)) else {
        return HashMap::new();
    };
    let lands =
        |(i, track): (usize, &TrackId)| Some((*track, *tracks.get((i + b).checked_sub(a)?)?));
    tracks.iter().enumerate().filter_map(lands).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{FrameRate, MediaId};
    use fc_timeline::{NewClip, Project, TrackFlags, TrackKind, TransitionKind, TransitionSpec};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn frames(n: i64) -> Time {
        RATE.time_of_frame(n)
    }

    struct Film {
        project: Project,
        media: MediaId,
        video: Vec<TrackId>,
        audio: Vec<TrackId>,
    }

    impl Film {
        fn new() -> Film {
            let mut project = Project::new();
            let media = project.add_media("a/A001.mov");
            let seq = project.add_sequence("S", RATE);
            let mut add = |kind| {
                let edit = Edit::AddTrack { kind, index: None };
                project.apply(seq, edit).unwrap().track.unwrap()
            };
            let video = (0..3).map(|_| add(TrackKind::Video)).collect();
            let audio = (0..2).map(|_| add(TrackKind::Audio)).collect();
            Film {
                project,
                media,
                video,
                audio,
            }
        }

        fn seq(&self) -> &Sequence {
            self.project.sequence(0).unwrap()
        }

        /// A clip on `tracks`, linked when there are several, with material before and after it.
        fn clip(&mut self, tracks: &[TrackId], start: i64, len: i64) -> ClipId {
            let from = Time::from_secs_int(100);
            let edit = Edit::Overwrite {
                tracks: tracks.to_vec(),
                at: frames(start),
                clip: NewClip::new(self.media, from, frames(len)),
            };
            self.project.apply(0, edit).unwrap().clips[0]
        }

        fn dissolve(&mut self, clip: ClipId, linked: bool) {
            let edit = Edit::AddTransition {
                clip,
                transition: TransitionSpec::new(TransitionKind::CrossDissolve, frames(4)),
                with_linked: linked,
            };
            self.project.apply(0, edit).unwrap();
        }

        fn free(&self, track: TrackId, start: i64, len: i64) -> bool {
            let clips = self.seq().track(track).unwrap().clips();
            clips.iter().all(|c| {
                c.timeline_end() <= frames(start) || c.timeline_start >= frames(start + len)
            })
        }

        /// The drag of `grabbed` with `selected` by `delta` frames to `to`.
        fn drag(&self, grabbed: ClipId, selected: &[ClipId], linked: bool) -> (Block, Vec<ClipId>) {
            let group = if linked {
                self.seq().linked(grabbed)
            } else {
                vec![grabbed]
            };
            let moving = crate::selection::with_partners(self.seq(), linked, selected);
            let block = Block::new(self.seq(), grabbed, &group, selected, &moving);
            (block.expect("several are selected"), moving)
        }
    }

    /// Where every clip is.
    fn layout(seq: &Sequence) -> Vec<(ClipId, TrackId, Time, Time)> {
        let clips = seq
            .tracks()
            .flat_map(|t| t.clips().iter().map(move |c| (t, c)));
        let mut all: Vec<_> = clips
            .map(|(t, c)| (c.id, t.id(), c.timeline_start, c.timeline_end()))
            .collect();
        all.sort_unstable_by_key(|c| c.0);
        all
    }

    /// The transitions, by the clips they join.
    fn joins(seq: &Sequence) -> Vec<(ClipId, ClipId, TransitionSpec)> {
        let all = seq.tracks().flat_map(Track::transitions);
        let mut all: Vec<_> = all.map(|tr| (tr.from, tr.to, tr.spec())).collect();
        all.sort_unstable_by_key(|t| t.0);
        all
    }

    /// `moves` made one at a time, whichever can be made next; `None` when some never can.
    fn one_by_one(film: &Film, moves: &[Edit]) -> Option<Project> {
        let mut project = Project::from_json(&film.project.to_json().unwrap()).unwrap();
        let mut left: Vec<&Edit> = moves.iter().collect();
        while !left.is_empty() {
            let before = left.len();
            left.retain(|e| project.apply(0, (*e).clone()).is_err());
            if left.len() == before {
                return None;
            }
        }
        Some(project)
    }

    /// Repeatable numbers below `n`.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, n: i64) -> i64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            ((self.0 >> 33) as i64) % n
        }
    }

    /// Random films and selections: the batch does what single moves do when each waits until
    /// its place is free, and is refused exactly when they get stuck.
    #[test]
    fn a_selection_moves_as_its_clips_do_one_by_one() {
        let (mut done, mut refused, mut across, mut kept) = (0, 0, 0, 0);
        for seed in 0..400 {
            let mut dice = Dice(seed * 7919 + 1);
            let mut film = Film::new();
            let (video, audio) = (film.video.clone(), film.audio.clone());
            let mut clips = Vec::new();
            for _ in 0..14 {
                let (start, len) = (dice.roll(20) * 6, 6 + dice.roll(3) * 6);
                let v = video[dice.roll(3) as usize];
                let a = audio[dice.roll(2) as usize];
                let tracks = [vec![v], vec![a], vec![v, a]][dice.roll(3) as usize].clone();
                if tracks.iter().all(|t| film.free(*t, start, len)) {
                    let first = film.clip(&tracks, start, len);
                    clips.extend(film.seq().linked(first));
                }
            }
            for clip in clips.clone() {
                let edit = Edit::AddTransition {
                    clip,
                    transition: TransitionSpec::new(TransitionKind::CrossDissolve, frames(2)),
                    with_linked: false,
                };
                // Only where it meets another.
                let _ = film.project.apply(0, edit);
            }
            let linked = dice.roll(2) == 0;
            let selected: Vec<ClipId> = clips
                .iter()
                .copied()
                .filter(|_| dice.roll(2) == 0)
                .collect();
            let selected = crate::selection::with_partners(film.seq(), linked, &selected);
            let Some(&grabbed) = selected.first() else {
                continue;
            };
            let group = if linked {
                film.seq().linked(grabbed)
            } else {
                vec![grabbed]
            };
            if selected.iter().all(|c| group.contains(c)) {
                continue;
            }
            let (block, moving) = film.drag(grabbed, &selected, linked);
            let from = film.seq().track_of(grabbed).unwrap();
            let same: Vec<TrackId> = film.seq().tracks_of(from.kind()).map(Track::id).collect();
            let from = from.id();
            let to = same[dice.roll(same.len() as i64) as usize];
            if block.fits(film.seq(), from, to).is_err() {
                continue;
            }
            let earliest = RATE.frame_at(block.start, fc_core::Rounding::Nearest);
            let delta = (dice.roll(13) - 6) * 3;
            let delta = frames(delta.max(-earliest));
            let Some(Edit::Batch { edits }) = block.edit(film.seq(), &moving, delta, from, to)
            else {
                assert!(delta == Time::ZERO, "{seed}: nothing moves");
                continue;
            };
            let single: Vec<Edit> = (edits.iter())
                .filter(|e| matches!(e, Edit::Move { .. }))
                .cloned()
                .collect();
            // Every clip goes by the same time; those of the kind selected change tracks.
            let landing = landing(film.seq(), from, to);
            let mut wanted = layout(film.seq());
            for (id, track, start, end) in &mut wanted {
                if moving.contains(id) {
                    (*start, *end) = (*start + delta, *end + delta);
                    if let Some(to) = landing.get(track).filter(|_| selected.contains(id)) {
                        *track = *to;
                    }
                }
            }
            // Those whose clips stay where they are aren't touched.
            let touched = |a: &ClipId| {
                let on = film.seq().track_of(*a).unwrap().id();
                delta != Time::ZERO || (from != to && same.contains(&on))
            };
            let together: Vec<_> = joins(film.seq())
                .into_iter()
                .filter(|(a, b, _)| moving.contains(a) && moving.contains(b))
                .collect();
            let made_again = together.iter().filter(|(a, ..)| touched(a)).count();
            let alone = one_by_one(&film, &single);
            let batch = film.project.preview(0, &Edit::Batch { edits });
            match (alone, batch) {
                (Some(alone), Ok((seq, created))) => {
                    assert_eq!(layout(&seq), layout(alone.sequence(0).unwrap()), "{seed}");
                    assert_eq!(layout(&seq), wanted, "{seed}");
                    let now = joins(&seq);
                    for tr in &together {
                        assert!(now.contains(tr), "{seed}: {tr:?} is lost");
                    }
                    assert_eq!(created.transitions.len(), made_again, "{seed}");
                    done += 1;
                    across += usize::from(from != to);
                    kept += together.len();
                }
                (None, Err(_)) => refused += 1,
                (alone, batch) => panic!("{seed}: alone {}, {batch:?}", alone.is_some()),
            }
        }
        // The films were worth trying.
        assert!(done > 60 && refused > 60, "{done} moved, {refused} refused");
        assert!(
            across > 15 && kept > 15,
            "{across} across tracks, {kept} transitions"
        );
    }

    #[test]
    fn clips_that_touch_move_either_way_and_up() {
        let mut film = Film::new();
        let (v1, v2, a1) = (film.video[0], film.video[1], film.audio[0]);
        let a = film.clip(&[v1, a1], 24, 24);
        let b = film.clip(&[v1, a1], 48, 24);
        let c = film.clip(&[v2], 24, 24);
        film.dissolve(a, true);
        let selected = crate::selection::with_partners(film.seq(), true, &[a, b, c]);
        let (block, moving) = film.drag(b, &selected, true);
        assert_eq!((block.start, block.end), (frames(24), frames(72)));
        for (by, to) in [(12, v1), (-12, v1), (0, v2), (7, v2), (-24, v2)] {
            let edit = block.edit(film.seq(), &moving, frames(by), v1, to).unwrap();
            assert_eq!(edit.label(), "Move");
            let (seq, created) = film.project.preview(0, &edit).unwrap();
            let up = usize::from(to == v2);
            for (id, start, track) in [(a, 24, 0), (b, 48, 0), (c, 24, 1)] {
                let clip = seq.clip(id).unwrap();
                assert_eq!(clip.timeline_start, frames(start + by), "{by}");
                assert_eq!(seq.track_of(id).unwrap().id(), film.video[track + up]);
                // The sound follows in time, on its own track.
                for sound in seq.linked(id).into_iter().filter(|s| *s != id) {
                    assert_eq!(seq.clip(sound).unwrap().timeline_start, clip.timeline_start);
                    assert_eq!(seq.track_of(sound).unwrap().id(), a1);
                }
            }
            // The dissolve and its crossfade go along, and nobody is told they went.
            assert_eq!(joins(&seq), joins(film.seq()));
            assert_eq!(crate::transitions::removed_notice(&edit, &created), None);
        }
        assert_eq!(block.edit(film.seq(), &moving, Time::ZERO, v1, v1), None);
    }

    #[test]
    fn a_transition_to_a_clip_that_stays_is_removed_and_counted() {
        let mut film = Film::new();
        let v1 = film.video[0];
        let [a, b, c] = [0, 24, 48].map(|at| film.clip(&[v1], at, 24));
        film.dissolve(a, false);
        film.dissolve(b, false);
        let (block, moving) = film.drag(c, &[b, c], false);
        let edit = block.edit(film.seq(), &moving, frames(24), v1, v1).unwrap();
        let (seq, created) = film.project.preview(0, &edit).unwrap();
        assert_eq!(joins(&seq), joins(film.seq())[1..]);
        assert_eq!(
            crate::transitions::removed_notice(&edit, &created).as_deref(),
            Some("Move: removed 1 transition whose clips no longer meet.")
        );
    }

    #[test]
    fn clips_change_tracks_only_all_together() {
        let mut film = Film::new();
        let [v1, v2, v3] = film.video[..] else {
            panic!("three tracks")
        };
        let a = film.clip(&[v1], 0, 24);
        let b = film.clip(&[v2], 0, 24);
        let sound = film.clip(&[film.audio[0]], 0, 24);
        let (block, _) = film.drag(a, &[a, b, sound], false);
        assert_eq!(block.fits(film.seq(), v1, v2), Ok(()));
        // The one on V2 has nowhere to go.
        assert_eq!(block.fits(film.seq(), v1, v3), Err(Blocked::NoTrack));
        let edit = Edit::SetTrackFlags {
            track: v3,
            flags: TrackFlags {
                locked: true,
                ..TrackFlags::default()
            },
        };
        film.project.apply(0, edit).unwrap();
        assert_eq!(block.fits(film.seq(), v1, v2), Err(Blocked::Locked(v3)));
        // The sound was selected too, and stays on its track.
        assert!(block.crosses(b) && !block.crosses(sound));
    }

    #[test]
    fn one_clip_and_its_partners_are_no_block() {
        let mut film = Film::new();
        let (v1, a1) = (film.video[0], film.audio[0]);
        let a = film.clip(&[v1, a1], 0, 24);
        let b = film.clip(&[v1, a1], 24, 24);
        let seq = film.seq();
        let group = seq.linked(a);
        assert_eq!(Block::new(seq, a, &group, &group, &group), None);
        // One that isn't selected moves on its own.
        assert_eq!(Block::new(seq, a, &group, &[b], &[b]), None);
        assert!(Block::new(seq, a, &group, &[a, b], &[a, b]).is_some());
    }
}
