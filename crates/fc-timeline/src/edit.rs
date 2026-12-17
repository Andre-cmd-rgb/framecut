//! Edits: commands that change one sequence. Each applied edit is one undo step.
//!
//! Ripple edits shift the edited tracks and, transitively, the tracks of clips linked to
//! anything that moves. Unlinked tracks (music, ambience) stay anchored. If a ripple would make
//! clips overlap, the edit is refused.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use fc_core::{ClipId, IdAllocator, MediaId, Rational, Time, TrackId};

use crate::model::{Clip, LinkGroup, MediaRef, Operation, Sequence, Track, TrackFlags, TrackKind};
use crate::validate::{check_clip_shape, check_locks, check_operations, check_sequence};
use crate::{EditError, math};

/// A source range to place on the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewClip {
    pub media: MediaId,
    /// Source time of the first frame.
    pub source_in: Time,
    /// Length on the timeline. The source range is `duration * speed` long.
    pub duration: Time,
    pub speed: Rational,
}

impl NewClip {
    /// A clip at real-time speed.
    pub fn new(media: MediaId, source_in: Time, duration: Time) -> NewClip {
        NewClip {
            media,
            source_in,
            duration,
            speed: Rational::ONE,
        }
    }

    pub fn with_speed(mut self, speed: Rational) -> NewClip {
        self.speed = speed;
        self
    }
}

/// Which end of a clip a trim moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    In,
    Out,
}

/// An undoable change to one sequence.
///
/// Edits that place a clip on several tracks create one clip per track, linked together (for
/// example picture on V1 and sound on A1). `with_linked` applies an edit to the clips linked to
/// the named one as well; linked clips always move by the same timeline offset.
///
/// New kinds of edit may be added, so a `match` outside this crate needs a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Edit {
    /// Places `clip` after the last clip of all `tracks`.
    Append {
        tracks: Vec<TrackId>,
        clip: NewClip,
    },
    /// Places `clip` at `at` and pushes later material right by its duration. A clip under `at`
    /// is split first.
    Insert {
        tracks: Vec<TrackId>,
        at: Time,
        clip: NewClip,
    },
    /// Places `clip` at `at`, replacing whatever was underneath on `tracks`.
    Overwrite {
        tracks: Vec<TrackId>,
        at: Time,
        clip: NewClip,
    },
    /// Cuts `clip` in two at `at`. With `with_linked`, linked clips under `at` are cut too and
    /// each side stays linked on its own.
    Split {
        clip: ClipId,
        at: Time,
        with_linked: bool,
    },
    /// Moves one edge of `clip` by `delta` (positive is later) without moving other clips.
    Trim {
        clip: ClipId,
        edge: Edge,
        delta: Time,
        with_linked: bool,
    },
    /// Removes clips and leaves gaps.
    Delete {
        clips: Vec<ClipId>,
        with_linked: bool,
    },
    /// Removes `clip` and closes the gap.
    RippleDelete {
        clip: ClipId,
        with_linked: bool,
    },
    /// Starts `clip` at `to`, optionally on another track of the same kind. Linked clips move
    /// by the same offset on their own tracks.
    Move {
        clip: ClipId,
        to: Time,
        track: Option<TrackId>,
        with_linked: bool,
    },
    /// Plays the same source range at `speed`. The new duration is rounded down to whole
    /// sequence frames. With `ripple`, later material moves by the change in length.
    SetSpeed {
        clip: ClipId,
        speed: Rational,
        ripple: bool,
        with_linked: bool,
    },
    /// Adds an empty track at `index` among tracks of its kind (`None` or past the end: on
    /// top / last).
    AddTrack {
        kind: TrackKind,
        index: Option<usize>,
    },
    /// Removes a track and its clips.
    RemoveTrack {
        track: TrackId,
    },
    SetTrackFlags {
        track: TrackId,
        flags: TrackFlags,
    },
    /// Puts `clips` in one new link group. Other members of their old groups stay linked to
    /// each other.
    Link {
        clips: Vec<ClipId>,
    },
    Unlink {
        clips: Vec<ClipId>,
    },
    /// Replaces a clip's operations. Operation IDs must be unique within the clip.
    SetOperations {
        clip: ClipId,
        operations: Vec<Operation>,
    },
    /// Applies `edits` in order as one undo step, for example ripple-deleting every selected
    /// clip or splitting every track at the playhead. Each edit sees the result of the ones
    /// before it and is checked as if applied alone. If any edit is refused, the whole batch
    /// is, with that edit's error, and nothing changes.
    ///
    /// Name each clip once: an edit naming a clip that an earlier one removed is refused, and
    /// so is a split at a point an earlier split already cut (with `with_linked`, name one clip
    /// per link group).
    Batch {
        edits: Vec<Edit>,
    },
}

impl Edit {
    /// Short name for undo menus.
    pub fn label(&self) -> &'static str {
        match self {
            Edit::Append { .. } => "Append",
            Edit::Insert { .. } => "Insert",
            Edit::Overwrite { .. } => "Overwrite",
            Edit::Split { .. } => "Split",
            Edit::Trim { .. } => "Trim",
            Edit::Delete { .. } => "Delete",
            Edit::RippleDelete { .. } => "Ripple delete",
            Edit::Move { .. } => "Move",
            Edit::SetSpeed { .. } => "Change speed",
            Edit::AddTrack { .. } => "Add track",
            Edit::RemoveTrack { .. } => "Remove track",
            Edit::SetTrackFlags { .. } => "Track settings",
            Edit::Link { .. } => "Link",
            Edit::Unlink { .. } => "Unlink",
            Edit::SetOperations { .. } => "Change effects",
            // A batch of one kind keeps that kind's label ("Ripple delete", "Split").
            Edit::Batch { edits } => match edits.split_first() {
                Some((first, rest)) if rest.iter().all(|e| e.label() == first.label()) => {
                    first.label()
                }
                _ => "Edits",
            },
        }
    }
}

/// IDs created by an applied edit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Created {
    /// New clips: placed clips in the order of the edit's `tracks`, or the right-hand pieces
    /// of a split (the named clip's first). A batch lists each edit's clips in turn.
    pub clips: Vec<ClipId>,
    /// The track [`Edit::AddTrack`] added; in a batch, the last one added.
    pub track: Option<TrackId>,
}

impl Created {
    fn clips(clips: Vec<ClipId>) -> Created {
        Created { clips, track: None }
    }
}

pub(crate) struct Cx<'a> {
    pub seq: &'a mut Sequence,
    pub ids: &'a mut IdAllocator,
    pub media: &'a [MediaRef],
}

/// Applies `edit` to a copy of `old`, then clears lonely links and checks locks and the
/// sequence invariants. `old` is untouched; on error the copy is dropped.
pub(crate) fn apply_checked(
    old: &Sequence,
    ids: &mut IdAllocator,
    media: &[MediaRef],
    edit: &Edit,
) -> Result<(Sequence, Created), EditError> {
    let mut work = old.clone();
    let created = apply(
        &mut Cx {
            seq: &mut work,
            ids,
            media,
        },
        edit,
    )?;
    // A batch checked every step against the state before it. Checking locks across the
    // whole batch instead would refuse unlocking a track, editing it and locking it again,
    // which the same edits applied one by one allow.
    if !matches!(edit, Edit::Batch { .. }) {
        work.normalize_links();
        check_locks(old, &work)?;
        check_sequence(&work, media)?;
    }
    Ok((work, created))
}

/// Applies `edit` to `cx.seq`. The caller validates the result and discards it on error.
fn apply(cx: &mut Cx<'_>, edit: &Edit) -> Result<Created, EditError> {
    match edit {
        Edit::Append { tracks, clip } => {
            let targets = cx.seq.target_tracks(tracks)?;
            check_new_clip(cx.media, clip)?;
            let mut at = Time::ZERO;
            for &ti in &targets {
                at = at.max(
                    cx.seq.tracks[ti]
                        .clips
                        .last()
                        .map_or(Ok(Time::ZERO), Clip::try_end)?,
                );
            }
            place(cx, &targets, at, clip)
        }
        Edit::Insert { tracks, at, clip } => {
            let at = *at;
            let targets = cx.seq.target_tracks(tracks)?;
            check_new_clip(cx.media, clip)?;
            check_time(at)?;
            let ripple = cx.seq.ripple_tracks(&targets, at)?;
            let mut groups = Vec::new();
            for &ti in &ripple {
                if let Some(ci) = cx.seq.tracks[ti].spanning(at)? {
                    groups.extend(cx.seq.tracks[ti].clips[ci].link);
                    cx.seq.split_clip(ti, ci, at, cx.ids)?;
                }
            }
            cx.seq.regroup(&groups, at, cx.ids);
            for &ti in &ripple {
                cx.seq.shift_from(ti, at, clip.duration, &[])?;
            }
            place(cx, &targets, at, clip)
        }
        Edit::Overwrite { tracks, at, clip } => {
            let targets = cx.seq.target_tracks(tracks)?;
            check_new_clip(cx.media, clip)?;
            check_time(*at)?;
            let end = math::add(*at, clip.duration)?;
            for &ti in &targets {
                cx.seq.clear_range(ti, *at, end, cx.ids)?;
            }
            place(cx, &targets, *at, clip)
        }
        Edit::Split {
            clip,
            at,
            with_linked,
        } => {
            let mut created = Vec::new();
            let mut groups = Vec::new();
            for (i, id) in cx
                .seq
                .with_partners(*clip, *with_linked)?
                .into_iter()
                .enumerate()
            {
                let (ti, ci) = cx.seq.locate(id)?;
                let c = &cx.seq.tracks[ti].clips[ci];
                let inside = c.timeline_start < *at && *at < c.try_end()?;
                // The named clip must contain `at`; linked clips are cut only where they do.
                if i == 0 || inside {
                    groups.extend(c.link);
                    created.push(cx.seq.split_clip(ti, ci, *at, cx.ids)?);
                }
            }
            if *with_linked {
                cx.seq.regroup(&groups, *at, cx.ids);
            }
            Ok(Created::clips(created))
        }
        Edit::Trim {
            clip,
            edge,
            delta,
            with_linked,
        } => {
            for id in cx.seq.with_partners(*clip, *with_linked)? {
                let (ti, ci) = cx.seq.locate(id)?;
                let mut c = cx.seq.tracks[ti].clips[ci].clone();
                let old_source = c.source_in..c.try_source_out()?;
                match edge {
                    Edge::In => {
                        c.timeline_start = math::add(c.timeline_start, *delta)?;
                        c.duration = math::sub(c.duration, *delta)?;
                        c.source_in = math::add(c.source_in, math::mul(*delta, c.speed)?)?;
                    }
                    Edge::Out => c.duration = math::add(c.duration, *delta)?,
                }
                check_clip_shape(&c)?;
                check_extension(
                    cx.media,
                    c.media,
                    old_source,
                    c.source_in..c.try_source_out()?,
                )?;
                cx.seq.track_mut(ti).clips[ci] = c;
            }
            Ok(Created::default())
        }
        Edit::Delete { clips, with_linked } => {
            if clips.is_empty() {
                return Err(EditError::NoTarget);
            }
            let mut doomed = Vec::new();
            for &id in clips {
                for member in cx.seq.with_partners(id, *with_linked)? {
                    if !doomed.contains(&member) {
                        doomed.push(member);
                    }
                }
            }
            for id in doomed {
                let (ti, ci) = cx.seq.locate(id)?;
                cx.seq.track_mut(ti).clips.remove(ci);
            }
            Ok(Created::default())
        }
        Edit::RippleDelete { clip, with_linked } => {
            let members = cx.seq.with_partners(*clip, *with_linked)?;
            let (pti, pci) = cx.seq.locate(*clip)?;
            let primary = &cx.seq.tracks[pti].clips[pci];
            let (start, end, gap) = (primary.timeline_start, primary.try_end()?, primary.duration);
            // Where removed material began on each track; later material there closes up.
            let mut starts: Vec<(usize, Time)> = Vec::new();
            for id in &members {
                let (ti, ci) = cx.seq.locate(*id)?;
                let removed = cx.seq.track_mut(ti).clips.remove(ci);
                match starts.iter_mut().find(|(t, _)| *t == ti) {
                    Some((_, s)) => *s = (*s).min(removed.timeline_start),
                    None => starts.push((ti, removed.timeline_start)),
                }
            }
            let seed: Vec<usize> = starts.iter().map(|(t, _)| *t).collect();
            for ti in cx.seq.ripple_tracks(&seed, start)? {
                let from = starts
                    .iter()
                    .find(|(t, _)| *t == ti)
                    .map_or(end, |(_, s)| *s);
                cx.seq.shift_from(ti, from, -gap, &[])?;
            }
            Ok(Created::default())
        }
        Edit::Move {
            clip,
            to,
            track,
            with_linked,
        } => {
            check_time(*to)?;
            let members = cx.seq.with_partners(*clip, *with_linked)?;
            let (pti, pci) = cx.seq.locate(*clip)?;
            let delta = math::sub(*to, cx.seq.tracks[pti].clips[pci].timeline_start)?;
            let dest = match track {
                None => pti,
                Some(id) => {
                    let ti = cx.seq.track_index(*id)?;
                    let expected = cx.seq.tracks[pti].kind;
                    if cx.seq.tracks[ti].kind != expected {
                        return Err(EditError::WrongTrackKind {
                            track: *id,
                            expected,
                        });
                    }
                    ti
                }
            };
            let mut moved = Vec::with_capacity(members.len());
            for id in &members {
                let (ti, ci) = cx.seq.locate(*id)?;
                let mut c = cx.seq.track_mut(ti).clips.remove(ci);
                c.timeline_start = math::add(c.timeline_start, delta)?;
                check_time(c.timeline_start)?;
                moved.push((if *id == *clip { dest } else { ti }, c));
            }
            for (ti, c) in moved {
                cx.seq.track_mut(ti).insert_sorted(c);
            }
            Ok(Created::default())
        }
        Edit::SetSpeed {
            clip,
            speed,
            ripple,
            with_linked,
        } => {
            if !speed.is_positive() {
                return Err(EditError::InvalidSpeed(*speed));
            }
            let members = cx.seq.with_partners(*clip, *with_linked)?;
            let (pti, pci) = cx.seq.locate(*clip)?;
            let old_end = cx.seq.tracks[pti].clips[pci].try_end()?;
            let rate = cx.seq.frame_rate.as_rational();
            let mut touched = Vec::new();
            for id in &members {
                let (ti, ci) = cx.seq.locate(*id)?;
                let mut c = cx.seq.tracks[ti].clips[ci].clone();
                let exact = math::div(math::mul(c.duration, c.speed)?, *speed)?;
                let frames = math::mul(exact, rate)?.seconds().floor();
                if frames < 1 {
                    return Err(EditError::EmptyClip);
                }
                c.duration = math::div(Time::from_secs_int(frames), rate)?;
                c.speed = *speed;
                check_clip_shape(&c)?;
                cx.seq.track_mut(ti).clips[ci] = c;
                touched.push(ti);
            }
            if *ripple {
                let new_end = cx.seq.tracks[pti].clips[pci].try_end()?;
                let delta = math::sub(new_end, old_end)?;
                for ti in cx.seq.ripple_tracks(&touched, old_end)? {
                    cx.seq.shift_from(ti, old_end, delta, &members)?;
                }
            }
            Ok(Created::default())
        }
        Edit::AddTrack { kind, index } => {
            let id = cx.ids.track();
            let same: Vec<usize> = (0..cx.seq.tracks.len())
                .filter(|&i| cx.seq.tracks[i].kind == *kind)
                .collect();
            let pos = match index.and_then(|i| same.get(i)) {
                Some(&p) => p,
                None => same.last().map_or(cx.seq.tracks.len(), |&p| p + 1),
            };
            cx.seq.tracks.insert(pos, Arc::new(Track::new(id, *kind)));
            Ok(Created {
                clips: Vec::new(),
                track: Some(id),
            })
        }
        Edit::RemoveTrack { track } => {
            let ti = cx.seq.track_index(*track)?;
            cx.seq.tracks.remove(ti);
            Ok(Created::default())
        }
        Edit::SetTrackFlags { track, flags } => {
            let ti = cx.seq.track_index(*track)?;
            if cx.seq.tracks[ti].flags() != *flags {
                let t = cx.seq.track_mut(ti);
                (t.muted, t.solo, t.locked) = (flags.muted, flags.solo, flags.locked);
            }
            Ok(Created::default())
        }
        Edit::Link { clips } => {
            let mut unique: Vec<ClipId> = Vec::new();
            for &id in clips {
                cx.seq.locate(id)?;
                if !unique.contains(&id) {
                    unique.push(id);
                }
            }
            if unique.len() < 2 {
                return Err(EditError::LinkNeedsTwo);
            }
            let group = new_group(cx.ids);
            for id in unique {
                cx.seq.clip_mut(id)?.link = Some(group);
            }
            Ok(Created::default())
        }
        Edit::Unlink { clips } => {
            if clips.is_empty() {
                return Err(EditError::NoTarget);
            }
            for &id in clips {
                let (ti, ci) = cx.seq.locate(id)?;
                if cx.seq.tracks[ti].clips[ci].link.is_some() {
                    cx.seq.track_mut(ti).clips[ci].link = None;
                }
            }
            Ok(Created::default())
        }
        Edit::SetOperations { clip, operations } => {
            check_operations(*clip, operations)?;
            let (ti, ci) = cx.seq.locate(*clip)?;
            if cx.seq.tracks[ti].clips[ci].operations != *operations {
                cx.seq.track_mut(ti).clips[ci].operations = operations.clone();
            }
            Ok(Created::default())
        }
        Edit::Batch { edits } => {
            if edits.is_empty() {
                return Err(EditError::NoTarget);
            }
            let mut created = Created::default();
            for edit in edits {
                let (next, step) = apply_checked(cx.seq, cx.ids, cx.media, edit)?;
                *cx.seq = next;
                created.clips.extend(step.clips);
                created.track = step.track.or(created.track);
            }
            Ok(created)
        }
    }
}

/// Link groups share the project's ID space so they never collide with saved ones.
fn new_group(ids: &mut IdAllocator) -> LinkGroup {
    LinkGroup(ids.clip().0)
}

fn check_time(t: Time) -> Result<(), EditError> {
    if t.is_negative() {
        Err(EditError::NegativeTime(t))
    } else {
        Ok(())
    }
}

fn find_media(media: &[MediaRef], id: MediaId) -> Result<&MediaRef, EditError> {
    media
        .iter()
        .find(|m| m.id == id)
        .ok_or(EditError::NoSuchMedia(id))
}

/// `start..end` must lie inside the media when its duration is known.
fn check_source(media: &[MediaRef], id: MediaId, start: Time, end: Time) -> Result<(), EditError> {
    let m = find_media(media, id)?;
    if start.is_negative() || m.duration.is_some_and(|d| end > d) {
        return Err(EditError::OutsideMedia {
            media: id,
            start,
            end,
        });
    }
    Ok(())
}

/// Refuses a source range that an edit extends before the start or past the known end of its
/// media. An end the edit does not extend is not checked, so a clip stays editable after the
/// catalog reports a shorter file.
fn check_extension(
    media: &[MediaRef],
    id: MediaId,
    old: Range<Time>,
    new: Range<Time>,
) -> Result<(), EditError> {
    let m = find_media(media, id)?;
    let early = new.start < old.start && new.start.is_negative();
    let late = new.end > old.end && m.duration.is_some_and(|d| new.end > d);
    if early || late {
        return Err(EditError::OutsideMedia {
            media: id,
            start: new.start,
            end: new.end,
        });
    }
    Ok(())
}

fn check_new_clip(media: &[MediaRef], clip: &NewClip) -> Result<(), EditError> {
    find_media(media, clip.media)?;
    if !clip.duration.seconds().is_positive() {
        return Err(EditError::EmptyClip);
    }
    if !clip.speed.is_positive() {
        return Err(EditError::InvalidSpeed(clip.speed));
    }
    let end = math::add(clip.source_in, math::mul(clip.duration, clip.speed)?)?;
    check_source(media, clip.media, clip.source_in, end)
}

/// One clip per target track at `at`, linked together when there is more than one.
fn place(
    cx: &mut Cx<'_>,
    targets: &[usize],
    at: Time,
    clip: &NewClip,
) -> Result<Created, EditError> {
    check_time(at)?;
    let link = (targets.len() > 1).then(|| new_group(cx.ids));
    let mut created = Vec::with_capacity(targets.len());
    for &ti in targets {
        let c = Clip::new(cx.ids.clip(), clip, at, link);
        created.push(c.id);
        cx.seq.track_mut(ti).insert_sorted(c);
    }
    Ok(Created::clips(created))
}

impl Track {
    /// Index of the clip that strictly contains `at` (starts before it and ends after it).
    fn spanning(&self, at: Time) -> Result<Option<usize>, EditError> {
        let i = self.clips.partition_point(|c| c.timeline_start < at);
        match i.checked_sub(1) {
            Some(ci) if self.clips[ci].try_end()? > at => Ok(Some(ci)),
            _ => Ok(None),
        }
    }
}

impl Sequence {
    pub(crate) fn track_index(&self, id: TrackId) -> Result<usize, EditError> {
        self.tracks
            .iter()
            .position(|t| t.id == id)
            .ok_or(EditError::NoSuchTrack(id))
    }

    /// Indices of distinct, existing tracks.
    fn target_tracks(&self, ids: &[TrackId]) -> Result<Vec<usize>, EditError> {
        if ids.is_empty() {
            return Err(EditError::NoTarget);
        }
        let mut out = Vec::with_capacity(ids.len());
        for (i, &id) in ids.iter().enumerate() {
            if ids[..i].contains(&id) {
                return Err(EditError::DuplicateTrack(id));
            }
            out.push(self.track_index(id)?);
        }
        Ok(out)
    }

    /// (track index, clip index) of clip `id`.
    fn locate(&self, id: ClipId) -> Result<(usize, usize), EditError> {
        self.tracks
            .iter()
            .enumerate()
            .find_map(|(ti, t)| t.clips.iter().position(|c| c.id == id).map(|ci| (ti, ci)))
            .ok_or(EditError::NoSuchClip(id))
    }

    /// Copy-on-write access to a track.
    fn track_mut(&mut self, ti: usize) -> &mut Track {
        Arc::make_mut(&mut self.tracks[ti])
    }

    fn clip_mut(&mut self, id: ClipId) -> Result<&mut Clip, EditError> {
        let (ti, ci) = self.locate(id)?;
        Ok(&mut self.track_mut(ti).clips[ci])
    }

    /// `id`, followed by the clips linked to it when `with_linked` is set.
    fn with_partners(&self, id: ClipId, with_linked: bool) -> Result<Vec<ClipId>, EditError> {
        let (ti, ci) = self.locate(id)?;
        let mut out = vec![id];
        if with_linked && let Some(group) = self.tracks[ti].clips[ci].link {
            let partners = self.tracks.iter().flat_map(|t| &t.clips);
            out.extend(
                partners
                    .filter(|c| c.link == Some(group) && c.id != id)
                    .map(|c| c.id),
            );
        }
        Ok(out)
    }

    /// Tracks that must shift together when material from `from` on moves: `seed`, plus,
    /// repeatedly, the tracks of clips linked to any clip that ends after `from`.
    fn ripple_tracks(&self, seed: &[usize], from: Time) -> Result<Vec<usize>, EditError> {
        let mut group_tracks: HashMap<LinkGroup, Vec<usize>> = HashMap::new();
        for (ti, t) in self.tracks.iter().enumerate() {
            for group in t.clips.iter().filter_map(|c| c.link) {
                let tracks = group_tracks.entry(group).or_default();
                if !tracks.contains(&ti) {
                    tracks.push(ti);
                }
            }
        }
        let mut set: Vec<usize> = Vec::new();
        for &ti in seed {
            if !set.contains(&ti) {
                set.push(ti);
            }
        }
        let mut i = 0;
        while i < set.len() {
            for c in &self.tracks[set[i]].clips {
                if let Some(group) = c.link
                    && c.try_end()? > from
                {
                    for &tj in &group_tracks[&group] {
                        if !set.contains(&tj) {
                            set.push(tj);
                        }
                    }
                }
            }
            i += 1;
        }
        Ok(set)
    }

    /// Moves clips on track `ti` that start at or after `from` by `delta`, except `keep`.
    fn shift_from(
        &mut self,
        ti: usize,
        from: Time,
        delta: Time,
        keep: &[ClipId],
    ) -> Result<(), EditError> {
        let moves = |c: &Clip| c.timeline_start >= from && !keep.contains(&c.id);
        if delta == Time::ZERO || !self.tracks[ti].clips.iter().any(moves) {
            return Ok(());
        }
        let track = self.track_mut(ti);
        for c in track.clips.iter_mut().filter(|c| moves(c)) {
            c.timeline_start = math::add(c.timeline_start, delta)?;
            check_time(c.timeline_start)?;
        }
        track.clips.sort_by_key(|c| c.timeline_start);
        Ok(())
    }

    /// Cuts clip `(ti, ci)` at `at`, which must be strictly inside it. The right piece gets a
    /// new ID and keeps the link group and operations.
    fn split_clip(
        &mut self,
        ti: usize,
        ci: usize,
        at: Time,
        ids: &mut IdAllocator,
    ) -> Result<ClipId, EditError> {
        let c = &self.tracks[ti].clips[ci];
        let end = c.try_end()?;
        if !(c.timeline_start < at && at < end) {
            return Err(EditError::NotInsideClip { clip: c.id, at });
        }
        let offset = math::sub(at, c.timeline_start)?;
        let mut right = c.clone();
        right.id = ids.clip();
        right.timeline_start = at;
        right.duration = math::sub(end, at)?;
        right.source_in = math::add(c.source_in, math::mul(offset, c.speed)?)?;
        let id = right.id;
        let track = self.track_mut(ti);
        track.clips[ci].duration = offset;
        track.clips.insert(ci + 1, right);
        Ok(id)
    }

    /// After a cut at `at`, moves members of `groups` that start at or after `at` into a new
    /// group, so each side of the cut stays linked on its own.
    fn regroup(&mut self, groups: &[LinkGroup], at: Time, ids: &mut IdAllocator) {
        for (i, &group) in groups.iter().enumerate() {
            if groups[..i].contains(&group) {
                continue;
            }
            let fresh = new_group(ids);
            let right = |c: &Clip| c.link == Some(group) && c.timeline_start >= at;
            for ti in 0..self.tracks.len() {
                if self.tracks[ti].clips.iter().any(right) {
                    for c in self.track_mut(ti).clips.iter_mut().filter(|c| right(c)) {
                        c.link = Some(fresh);
                    }
                }
            }
        }
    }

    /// Removes material in `a..b` from track `ti`, trimming or splitting clips that cross it.
    fn clear_range(
        &mut self,
        ti: usize,
        a: Time,
        b: Time,
        ids: &mut IdAllocator,
    ) -> Result<(), EditError> {
        let clips = &self.tracks[ti].clips;
        let mut window: Option<(usize, usize)> = None;
        for (i, c) in clips.iter().enumerate() {
            if c.timeline_start >= b {
                break;
            }
            if c.try_end()? > a {
                window = Some((window.map_or(i, |(first, _)| first), i + 1));
            }
        }
        let Some((first, last)) = window else {
            return Ok(());
        };
        let mut pieces = Vec::new();
        for c in &clips[first..last] {
            let end = c.try_end()?;
            if c.timeline_start < a {
                let mut left = c.clone();
                left.duration = math::sub(a, c.timeline_start)?;
                pieces.push(left);
            }
            if end > b {
                let mut right = c.clone();
                if c.timeline_start < a {
                    right.id = ids.clip();
                }
                right.timeline_start = b;
                right.duration = math::sub(end, b)?;
                right.source_in = math::add(
                    c.source_in,
                    math::mul(math::sub(b, c.timeline_start)?, c.speed)?,
                )?;
                pieces.push(right);
            }
        }
        self.track_mut(ti).clips.splice(first..last, pieces);
        Ok(())
    }

    /// Clears link groups that have only one member left.
    pub(crate) fn normalize_links(&mut self) {
        let mut counts: HashMap<LinkGroup, usize> = HashMap::new();
        for group in self
            .tracks
            .iter()
            .flat_map(|t| &t.clips)
            .filter_map(|c| c.link)
        {
            *counts.entry(group).or_default() += 1;
        }
        let lonely = |c: &Clip| c.link.is_some_and(|g| counts[&g] < 2);
        for ti in 0..self.tracks.len() {
            if self.tracks[ti].clips.iter().any(lonely) {
                for c in self.track_mut(ti).clips.iter_mut().filter(|c| lonely(c)) {
                    c.link = None;
                }
            }
        }
    }
}
