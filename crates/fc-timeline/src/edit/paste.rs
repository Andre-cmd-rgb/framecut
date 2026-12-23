//! Copying clips off a sequence and pasting them, back into it or into another one.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use fc_core::{ClipId, FrameRate, IdAllocator, MediaId, Time, TrackId};

use super::{
    Created, Cx, Edit, Placement, apply, check_inside, check_time, new_group, new_transition_id,
};
use crate::model::{Clip, LinkGroup, MediaRef, Project, Sequence, Track, TrackKind};
use crate::transition::Transition;
use crate::{EditError, math};

/// Clips copied off a sequence with all they carry: source range, speed, effects, levels and
/// fades, title or color, the links among them, and the transitions between two of them that
/// meet. It keeps their distances and which tracks they were on, and does not change when the
/// sequence does.
///
/// It names media by ID, so it belongs to the project it was copied in; for another one,
/// [`Clipping::with_media`] names that project's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clipping {
    frame_rate: FrameRate,
    duration: Time,
    tracks: Vec<ClippingTrack>,
    /// How long the files were known to be ([`Clipping::with_lengths`]).
    lengths: HashMap<MediaId, Time>,
}

/// The copied clips of one track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClippingTrack {
    id: TrackId,
    kind: TrackKind,
    number: usize,
    /// Starting from the first clip of the whole clipping.
    clips: Vec<Clip>,
    transitions: Vec<Transition>,
}

impl ClippingTrack {
    /// The track the clips were copied from.
    pub fn id(&self) -> TrackId {
        self.id
    }

    pub fn kind(&self) -> TrackKind {
        self.kind
    }

    /// Its place among the tracks of its kind, from 0: V1 and A1.
    pub fn number(&self) -> usize {
        self.number
    }

    /// The clips in order, `timeline_start` counting from the first clip of the whole clipping.
    pub fn clips(&self) -> &[Clip] {
        &self.clips
    }

    /// The transitions that come along.
    pub fn transitions(&self) -> &[Transition] {
        &self.transitions
    }

    /// The times its clips cover once pasted at `at`, clips that meet as one range.
    fn covered(&self, at: Time) -> Result<Vec<Range<Time>>, EditError> {
        let mut out: Vec<Range<Time>> = Vec::new();
        for c in &self.clips {
            let start = math::add(at, c.timeline_start)?;
            let end = math::add(start, c.duration)?;
            match out.last_mut().filter(|last| last.end == start) {
                Some(last) => last.end = end,
                None => out.push(start..end),
            }
        }
        Ok(out)
    }
}

impl Sequence {
    /// Copies `clips` for [`Edit::Paste`]. Naming one twice copies it once; an unknown one is
    /// refused, and so is naming none.
    pub fn copy_clips(&self, clips: &[ClipId]) -> Result<Clipping, EditError> {
        let wanted: HashSet<ClipId> = clips.iter().copied().collect();
        let there = self.existing_clips(clips)?;
        let first =
            (there.iter().map(|(_, c)| c.timeline_start).min()).ok_or(EditError::NoTarget)?;
        let mut duration = Time::ZERO;
        let mut tracks = Vec::new();
        let mut numbers = [0, 0];
        for track in self.tracks() {
            let kind = track.kind();
            let next = &mut numbers[usize::from(kind == TrackKind::Audio)];
            let number = *next;
            *next += 1;
            let mut copied: Vec<Clip> = Vec::new();
            for c in track.clips().iter().filter(|c| wanted.contains(&c.id)) {
                let mut c = c.clone();
                c.timeline_start = math::sub(c.timeline_start, first)?;
                duration = duration.max(c.try_end()?);
                copied.push(c);
            }
            if copied.is_empty() {
                continue;
            }
            let copies: HashSet<ClipId> = copied.iter().map(|c| c.id).collect();
            let has = |id| copies.contains(&id);
            tracks.push(ClippingTrack {
                id: track.id(),
                kind,
                number,
                transitions: (track.transitions().iter())
                    .filter(|tr| has(tr.from) && has(tr.to))
                    .cloned()
                    .collect(),
                clips: copied,
            });
        }
        Ok(Clipping {
            frame_rate: self.frame_rate(),
            duration,
            tracks,
            lengths: HashMap::new(),
        })
    }
}

impl Project {
    /// Registers `media`, a source of another project, with all that project knows of it, under
    /// an ID of this one: what [`Clipping::with_media`] needs for clips copied there. Not an
    /// undo step, as [`Project::add_media`].
    pub fn add_media_from(&mut self, media: &MediaRef) -> MediaId {
        let id = self.add_media(media.path.clone());
        if let Some(m) = self.media_mut(id) {
            *m = MediaRef {
                id,
                ..media.clone()
            };
        }
        id
    }
}

impl Clipping {
    /// The rate of the sequence the clips were copied from, on whose frames they lie.
    pub fn frame_rate(&self) -> FrameRate {
        self.frame_rate
    }

    /// Whether [`Clipping::at_frame_rate`] can give the clips another rate, as
    /// [`Sequence::frame_rate_is_free`] says of a sequence: no picture of a file is among them,
    /// and no transition.
    pub fn frame_rate_is_free(&self) -> bool {
        self.tracks.iter().all(|t| {
            t.transitions.is_empty()
                && (t.kind == TrackKind::Audio || t.clips.iter().all(Clip::is_generator))
        })
    }

    /// The same clips on the nearest frames of `rate`, to paste them into a sequence that has
    /// it, as [`Edit::SetFrameRate`] moves a sequence's: titles, colors and sound have no frames
    /// of their own, and sound stays where it is in time. `media` says how long the files are.
    /// Refused ([`EditError::SequenceNotEmpty`]) for clips whose cuts lie on the frames of the
    /// rate they have.
    pub fn at_frame_rate(
        mut self,
        rate: FrameRate,
        media: &[MediaRef],
    ) -> Result<Clipping, EditError> {
        if rate == self.frame_rate {
            return Ok(self);
        }
        if !self.frame_rate_is_free() {
            return Err(EditError::SequenceNotEmpty);
        }
        // On a timeline of their own, so that the same happens to them as to what is there.
        let mut project = Project::new();
        let own = project.try_add_sequence("", self.frame_rate)?;
        let own = &mut project.sequences[own];
        own.tracks = (self.tracks.iter_mut())
            .map(|t| {
                let mut track = Track::new(t.id, t.kind);
                track.clips = std::mem::take(&mut t.clips);
                Arc::new(track)
            })
            .collect();
        own.change_rate(rate, media)?;
        self.frame_rate = rate;
        self.duration = Time::ZERO;
        for (track, moved) in self.tracks.iter_mut().zip(own.tracks.drain(..)) {
            track.clips = Arc::unwrap_or_clone(moved).clips;
            for c in &track.clips {
                self.duration = self.duration.max(c.try_end()?);
            }
        }
        Ok(self)
    }

    /// From the start of the first clip to the end of the last.
    pub fn duration(&self) -> Time {
        self.duration
    }

    /// The tracks clips were copied from, in the sequence's order. Never empty, and neither is
    /// any of them.
    pub fn tracks(&self) -> &[ClippingTrack] {
        &self.tracks
    }

    /// Every copied clip, track by track.
    pub fn clips(&self) -> impl Iterator<Item = &Clip> {
        self.tracks.iter().flat_map(|t| &t.clips)
    }

    /// The media the clips play, each once.
    pub fn media(&self) -> Vec<MediaId> {
        let mut seen = HashSet::new();
        self.clips()
            .filter(|c| !c.is_generator() && seen.insert(c.media))
            .map(|c| c.media)
            .collect()
    }

    /// Notes how long the files are known to be where the clips were copied. A clip can reach
    /// past that: the catalog may measure a file again and find it shorter, and its clips stay
    /// as they were. Such a clip is pasted while the file is at least as long; without this
    /// note it is refused ([`EditError::OutsideMedia`]).
    pub fn with_lengths(mut self, media: &[MediaRef]) -> Clipping {
        let known = media.iter().filter_map(|m| Some((m.id, m.duration?)));
        self.lengths = known.collect();
        self
    }

    /// The same clips playing other media: `media` says what each ID is in the project they
    /// are pasted into. One it doesn't name stays as it is.
    pub fn with_media(mut self, media: &HashMap<MediaId, MediaId>) -> Clipping {
        for c in self.tracks.iter_mut().flat_map(|t| &mut t.clips) {
            if !c.is_generator()
                && let Some(id) = media.get(&c.media)
            {
                c.media = *id;
            }
        }
        for (id, length) in std::mem::take(&mut self.lengths) {
            let id = media.get(&id).copied().unwrap_or(id);
            let known = self.lengths.entry(id).or_insert(length);
            *known = length.max(*known);
        }
        self
    }

    /// [`Edit::Paste`].
    pub(super) fn paste(
        &self,
        cx: &mut Cx<'_>,
        tracks: &[Option<TrackId>],
        placement: Placement,
    ) -> Result<Created, EditError> {
        if self.tracks.is_empty() || tracks.len() != self.tracks.len() {
            return Err(EditError::NoTarget);
        }
        let media: HashMap<MediaId, &MediaRef> = cx.media.iter().map(|m| (m.id, m)).collect();
        for c in self.clips().filter(|c| !c.is_generator()) {
            let m = (media.get(&c.media)).ok_or(EditError::NoSuchMedia(c.media))?;
            let as_long = |then: &Time| m.duration.is_some_and(|now| now >= *then);
            if !self.lengths.get(&c.media).is_some_and(as_long) {
                check_inside(m, c.source_in, c.try_source_out()?)?;
            }
        }
        let mut created = Created::default();
        let mut ids = Vec::with_capacity(tracks.len());
        for (from, to) in self.tracks.iter().zip(tracks) {
            ids.push(match to {
                Some(id) => *id,
                None => {
                    let add = Edit::AddTrack {
                        kind: from.kind,
                        index: None,
                    };
                    created.extend(apply(cx, &add)?);
                    created.track.ok_or(EditError::NoTarget)?
                }
            });
        }
        let targets = cx.seq.target_tracks(&ids)?;
        for (from, &ti) in self.tracks.iter().zip(&targets) {
            if cx.seq.tracks[ti].kind != from.kind {
                return Err(EditError::WrongTrackKind {
                    track: cx.seq.tracks[ti].id,
                    expected: from.kind,
                });
            }
        }
        let at = match placement {
            Placement::Append => {
                let ends = targets.iter().map(|&ti| &cx.seq.tracks[ti]);
                ends.filter_map(|t| t.clips.last())
                    .map(Clip::try_end)
                    .try_fold(Time::ZERO, |at, end| Ok(at.max(end?)))?
            }
            Placement::Insert(at) => {
                check_time(at)?;
                cx.seq.open_gap(&targets, at, self.duration, cx.ids)?;
                at
            }
            Placement::Overwrite(at) => {
                check_time(at)?;
                self.make_room(cx, &targets, at)?;
                at
            }
        };
        self.place(cx, &targets, at, &mut created)?;
        Ok(created)
    }

    /// Clears what each clip covers at `at`. What lies in the gaps between them stays.
    fn make_room(&self, cx: &mut Cx<'_>, targets: &[usize], at: Time) -> Result<(), EditError> {
        let mut parted = Vec::new();
        for (from, &ti) in self.tracks.iter().zip(targets) {
            parted.extend(cx.seq.clear_ranges(ti, &from.covered(at)?, cx.ids)?);
        }
        cx.seq.part_groups(parted, cx.ids)
    }

    /// Puts the clips on `targets` from `at` with IDs of their own: clips, the link groups two
    /// or more of them share, and transitions.
    fn place(
        &self,
        cx: &mut Cx<'_>,
        targets: &[usize],
        at: Time,
        created: &mut Created,
    ) -> Result<(), EditError> {
        let mut groups: HashMap<LinkGroup, LinkGroup> = HashMap::new();
        for (from, &ti) in self.tracks.iter().zip(targets) {
            let mut clips: HashMap<ClipId, ClipId> = HashMap::new();
            let mut placed = Vec::with_capacity(from.clips.len());
            for c in &from.clips {
                let mut c = c.clone();
                let id = cx.ids.clip();
                clips.insert(std::mem::replace(&mut c.id, id), id);
                c.timeline_start = math::add(at, c.timeline_start)?;
                c.link = c
                    .link
                    .map(|g| *groups.entry(g).or_insert_with(|| new_group(cx.ids)));
                created.clips.push(id);
                placed.push(c);
            }
            let track = cx.seq.track_mut(ti);
            track.insert_all_sorted(placed);
            for tr in &from.transitions {
                let (Some(&a), Some(&b)) = (clips.get(&tr.from), clips.get(&tr.to)) else {
                    continue;
                };
                let mut tr = tr.clone();
                (tr.id, tr.from, tr.to) = (new_transition_id(cx.ids), a, b);
                created.transitions.push(tr.id);
                track.transitions.push(tr);
            }
        }
        Ok(())
    }
}

/// Where link groups were cut in two on several tracks at once: for each group, in timeline
/// order, the times its holes on those tracks have in common. The sound of a pasted shot often
/// starts a little before or after its picture, so the holes only overlap; whatever plays
/// through the common part still holds both sides together.
pub(super) fn shared_holes(
    mut parted: Vec<(LinkGroup, Range<Time>)>,
) -> Vec<(LinkGroup, Vec<Range<Time>>)> {
    parted.sort_by_key(|(_, r)| (r.start, r.end));
    let mut out: Vec<(LinkGroup, Vec<Range<Time>>)> = Vec::new();
    let mut places = HashMap::new();
    for (group, r) in parted {
        let i = *places.entry(group).or_insert(out.len());
        if i == out.len() {
            out.push((group, Vec::new()));
        }
        let holes = &mut out[i].1;
        match holes.last_mut().filter(|hole| r.start <= hole.end) {
            Some(hole) => *hole = r.start..hole.end.min(r.end),
            None => holes.push(r),
        }
    }
    out
}

impl Sequence {
    /// Opens a gap of `length` at `at` on `targets` and on the tracks linked to what moves,
    /// splitting a clip under it.
    pub(super) fn open_gap(
        &mut self,
        targets: &[usize],
        at: Time,
        length: Time,
        ids: &mut IdAllocator,
    ) -> Result<(), EditError> {
        let ripple = self.ripple_tracks(targets, at)?;
        let mut groups = Vec::new();
        for &ti in &ripple {
            if let Some(ci) = self.tracks[ti].spanning(at)? {
                groups.extend(self.tracks[ti].clips[ci].link);
                self.split_clip(ti, ci, at, ids)?;
            }
        }
        self.regroup(&groups, at, ids);
        for &ti in &ripple {
            self.shift_from(ti, at, length, &[])?;
        }
        Ok(())
    }
}
