//! Edits: commands that change one sequence. Each applied edit is one undo step.
//!
//! Ripple edits shift the edited tracks and, transitively, the tracks of clips linked to
//! anything that moves. Unlinked tracks (music, ambience) stay anchored. If a ripple would make
//! clips overlap, or move a clip without its linked partner and so change how a picture and its
//! sound line up, the edit is refused.
//!
//! Transitions follow the clips they join. An edit that leaves a transition's two clips no
//! longer meeting (one was deleted, moved, trimmed away from the cut, or an insert came between
//! them) removes it and reports it in [`Created::removed_transitions`]. An edit that leaves
//! them meeting keeps it, and is refused if the transition no longer fits: a split or overwrite
//! inside its span, a trim, roll or speed change that leaves a clip too short for it or without
//! the handle it plays. A split of the outgoing clip hands the transition to the right piece.
//! To move a cut and keep its transition, roll it ([`Edit::Roll`]). Ripple trims
//! ([`Edit::RippleTrim`]), slips ([`Edit::Slip`]) and slides ([`Edit::Slide`]) keep the cuts
//! they change, so their transitions stay under the same checks. Trimming both sides, even in
//! one batch, leaves a gap between the trims (which removes the transition) or an overlap
//! (which is refused).

mod paste;

use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use fc_core::{ClipId, FrameRate, IdAllocator, MediaId, Rational, Rounding, Time, TrackId};

use crate::generator::{Generator, NO_MEDIA};
use crate::levels::{
    GAIN, Gain, Level, LevelKind, OPACITY, Opacity, drop_fades, gain_level, opacity_level,
};
use crate::model::{Clip, LinkGroup, MediaRef, Operation, Sequence, Track, TrackFlags, TrackKind};
use crate::transition::{Transition, TransitionId, TransitionSpec};
use crate::validate::{
    AROUND_GENERATOR, AROUND_OPERATION, check_clip_shape, check_content, check_frame_rate,
    check_handles, check_last_clip, check_locks, check_nesting, check_operations, check_range,
    check_sequence, check_sync,
};
use crate::{EditError, math};

pub use paste::{Clipping, ClippingTrack};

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

/// Where [`Edit::PlaceGenerator`] puts its clip, as the file placement edits do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// After the last clip of all target tracks, like [`Edit::Append`].
    Append,
    /// At a time, pushing later material right, like [`Edit::Insert`].
    Insert(Time),
    /// At a time, replacing what is underneath, like [`Edit::Overwrite`].
    Overwrite(Time),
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
    /// Places `clip` at `at`, replacing whatever was underneath on `tracks`. Where that cuts
    /// linked clips in two, each side stays linked on its own, unless a linked clip on another
    /// track still plays in between (replacing only the picture keeps both of its sides linked
    /// to the sound).
    Overwrite {
        tracks: Vec<TrackId>,
        at: Time,
        clip: NewClip,
    },
    /// Pastes the clips of a [`Clipping`], copied with [`Sequence::copy_clips`], as new clips:
    /// the first of them starts at `placement`'s time and the others keep their distance from
    /// it. They are linked among themselves as they were, and to nothing else.
    ///
    /// `tracks` says where the clips of each of [`Clipping::tracks`] go, in that order: onto a
    /// track of the same kind, each another one, or (`None`) onto a new track after the others
    /// of its kind.
    ///
    /// [`Placement::Overwrite`] replaces what is under each clip and leaves what is under the
    /// gaps between them, parting linked clips as [`Edit::Overwrite`] does;
    /// [`Placement::Insert`] first opens a gap as long as the whole clipping, as
    /// [`Edit::Insert`] does. Refused, with nothing changed, if a clip's media is not in the
    /// project or shorter than the clip.
    Paste {
        /// Shared, since edits are cloned and a clipping can hold a whole film.
        clipping: Arc<Clipping>,
        tracks: Vec<Option<TrackId>>,
        placement: Placement,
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
    /// Rolls the cut at the out point of `clip` by `delta` (positive is later): `clip`'s out
    /// point and the in point of the clip that starts where it ends move together, so no
    /// other clip moves and the timeline keeps its length. Both clips keep showing the same
    /// source time at every timeline time they cover.
    ///
    /// A transition on the cut moves with it. The roll is refused if the transition would
    /// then need source material beyond either clip's edit point that is not there
    /// ([`EditError::NotEnoughHandles`]) or no longer fit a clip
    /// ([`EditError::TransitionDoesNotFit`]), if a clip would extend past its media
    /// ([`EditError::OutsideMedia`]) or vanish ([`EditError::EmptyClip`]), and if no clip
    /// starts where `clip` ends ([`EditError::NotAdjacent`]).
    ///
    /// With `with_linked`, each cut on another track between a clip linked to `clip` and one
    /// linked to the clip after it rolls by the same `delta`, wherever it is (a split edit's
    /// sound cut too).
    Roll {
        clip: ClipId,
        delta: Time,
        with_linked: bool,
    },
    /// Moves one edge of `clip` by `delta` (positive is later) as [`Edit::Trim`] does, and
    /// moves the material after the clip by the change in its length, so no gap opens or
    /// closes after it. Trimming the out point moves later material by `delta`. Trimming the
    /// in point keeps the clip's start where it is: the clip shows other first frames and its
    /// end and the later material move by `-delta`.
    ///
    /// Each trimmed track ripples from its own clip's old end. Tracks linked to moving
    /// clips follow from the named clip's old end. Unlinked tracks stay put.
    ///
    /// With `with_linked`, the clips linked to `clip` are trimmed too, and an earlier-starting
    /// partner on a following track moves with its picture. A track cannot ripple from two
    /// linked trims or move a partner that must stay before its trimmed clip
    /// ([`EditError::RippleConflict`]). With linked selection off, the clip is trimmed on its
    /// own, but a ripple that would leave a later clip's partner behind (a J-cut's sound that
    /// starts before the trimmed cut, say) and change how they line up is refused
    /// ([`EditError::BreaksSync`]).
    ///
    /// The clips on each trimmed cut still meet, so a transition there stays and is
    /// checked as after a roll. The edit is refused if a clip would need source material that is
    /// not there ([`EditError::NotEnoughHandles`]) or get too short for its transitions
    /// ([`EditError::TransitionDoesNotFit`]). Also refused where [`Edit::Trim`] is
    /// ([`EditError::OutsideMedia`], [`EditError::EmptyClip`]), where later material would
    /// overlap a clip that stays ([`EditError::Overlap`]) and on locked tracks.
    RippleTrim {
        clip: ClipId,
        edge: Edge,
        delta: Time,
        with_linked: bool,
    },
    /// Moves the source range of `clip` by `delta` of timeline time (positive shows later
    /// material): the clip keeps its place and length and shows at each time what it showed
    /// `delta` later before. Its source in and out move by `delta * speed`. With
    /// `with_linked`, the clips linked to it slip by the same `delta`.
    ///
    /// Refused past the start or the known end of the media ([`EditError::OutsideMedia`];
    /// generators have no limit) and where a transition on either edge would then need
    /// source material that is not there ([`EditError::NotEnoughHandles`]).
    Slip {
        clip: ClipId,
        delta: Time,
        with_linked: bool,
    },
    /// Moves `clip` by `delta` (positive is later) between its neighbors, keeping its frames:
    /// the out point of the clip that ends where it starts and the in point of the clip that
    /// starts where it ends move with it, so the timeline keeps its length. A side without a
    /// clip meeting it moves into or away from the gap there. With `with_linked`, the clips
    /// linked to it slide by the same `delta` between their own neighbors. Adjacent linked
    /// clips slide together, keeping their shared cut.
    ///
    /// Transitions on its two cuts stay, checked as after two rolls. Refused where a
    /// neighbor would extend past its media ([`EditError::OutsideMedia`]), vanish
    /// ([`EditError::EmptyClip`]) or lack the handles or length for a transition, and where
    /// the clip would overlap or pass a clip beyond a gap ([`EditError::Overlap`]).
    Slide {
        clip: ClipId,
        delta: Time,
        with_linked: bool,
    },
    /// Removes clips and leaves gaps.
    Delete {
        clips: Vec<ClipId>,
        with_linked: bool,
    },
    /// Removes `clip` and closes the gap. Refused if closing it would move a clip without its
    /// linked partner ([`EditError::BreaksSync`]); include linked clips to move them together.
    /// With `with_linked`, a partner of moving material that starts inside the removed span on
    /// a track the delete didn't touch (a split edit's lead) moves with it, along with what
    /// follows it on that track.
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
    /// Plays the same source range at `speed` from the same start; the new end is rounded down
    /// to the start of a sequence frame. With `with_linked`, the clips linked to `clip` play at
    /// `speed` too, and one that starts earlier or later than `clip` (a J-cut's sound) starts
    /// earlier or later in proportion, on a sequence frame, so picture and sound stay in sync.
    /// A clip that already plays at `speed` stays as it is. With `ripple`, later material moves
    /// by the change in length, which is refused if it would move a clip without its linked
    /// partner ([`EditError::BreaksSync`]).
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
    /// Names a track ("Titles", "Music"). `None` or an empty name removes the name, so the
    /// app shows the track's default label (V1, A2). Allowed on a locked track, like its
    /// flags.
    RenameTrack {
        track: TrackId,
        name: Option<String>,
    },
    /// Puts `clips` in one new link group. Other members of their old groups stay linked to
    /// each other.
    Link {
        clips: Vec<ClipId>,
    },
    Unlink {
        clips: Vec<ClipId>,
    },
    /// Replaces a clip's operations. Operation IDs must be unique within the clip, and the
    /// opacity and gain operations this build reads must hold valid values.
    SetOperations {
        clip: ClipId,
        operations: Vec<Operation>,
    },
    /// Adds a transition at the out point of `clip`, into the clip that starts exactly where
    /// it ends on the same track. Refused if either clip lacks the source material beyond its
    /// edit point (the handle) that the transition plays, or is too short for it.
    ///
    /// With `with_linked`, the clips linked to both sides get the same transition wherever
    /// they also meet on another track (a picture dissolve crossfades its sound), unless that
    /// cut already has one. The new transitions are listed in [`Created::transitions`], the
    /// named cut's first.
    AddTransition {
        clip: ClipId,
        transition: TransitionSpec,
        with_linked: bool,
    },
    /// Changes a transition's kind, duration and alignment. With `with_linked`, also the
    /// transitions joining the clips linked to its two clips.
    SetTransition {
        transition: TransitionId,
        spec: TransitionSpec,
        with_linked: bool,
    },
    /// Removes a transition, leaving a cut. With `with_linked`, also the transitions joining
    /// the clips linked to its two clips.
    RemoveTransition {
        transition: TransitionId,
        with_linked: bool,
    },
    /// Places a generator clip (a title, a solid color) lasting `duration` on video `tracks`,
    /// as [`Edit::Append`], [`Edit::Insert`] or [`Edit::Overwrite`] place a file clip. Its
    /// clock starts at 0; it has no length limit.
    PlaceGenerator {
        tracks: Vec<TrackId>,
        placement: Placement,
        generator: Generator,
        duration: Time,
    },
    /// Adds a video track at `index` among the video tracks (`None` or past the end: on top),
    /// as [`Edit::AddTrack`] does, and places a generator clip on it, as
    /// [`Edit::PlaceGenerator`] does: one undo step, for adding a title where no track has
    /// room. [`Created::track`] is the new track and [`Created::clips`] the new clip. A
    /// [`Edit::Batch`] cannot do this, because a step cannot name a track an earlier step
    /// made.
    PlaceGeneratorOnNewTrack {
        index: Option<usize>,
        placement: Placement,
        generator: Generator,
        duration: Time,
    },
    /// Replaces what a generator clip draws (a title's text, a color).
    SetGenerator {
        clip: ClipId,
        generator: Generator,
    },
    /// Sets a video clip's opacity and fades. The fades together may not be longer than the
    /// clip. Stored as the clip's `video.opacity` operation; the default removes it.
    SetOpacity {
        clip: ClipId,
        opacity: Opacity,
    },
    /// Sets an audio clip's gain and fades. The fades together may not be longer than the
    /// clip. Stored as the clip's `audio.gain` operation; the default removes it.
    SetGain {
        clip: ClipId,
        gain: Gain,
    },
    /// Changes the frame rate of a sequence without pictures from files: a new timeline takes
    /// the rate of the first shot placed on it. In a [`Edit::Batch`] with that placement it is
    /// one undo step, labelled as the placement. Titles, colors and sound that are there
    /// already move to the nearest frames of the new rate; the in points of sound follow, so
    /// that it is heard when it was, or up to half a frame earlier where a file would otherwise
    /// have to start before its beginning. Refused once there are shots
    /// ([`EditError::SequenceNotEmpty`]), whose cuts lie on the old rate's frames, and where
    /// [`Sequence::frame_rate_is_free`] says so.
    SetFrameRate {
        rate: FrameRate,
    },
    /// [`Edit::SetFrameRate`] for a rate the user asked for. The project remembers that
    /// ([`Sequence::frame_rate_chosen`]), also when it is the rate the sequence has.
    ChooseFrameRate {
        rate: FrameRate,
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
            Edit::Paste { .. } => "Paste",
            Edit::Split { .. } => "Split",
            Edit::Trim { .. } => "Trim",
            Edit::Roll { .. } => "Roll",
            Edit::RippleTrim { .. } => "Ripple trim",
            Edit::Slip { .. } => "Slip",
            Edit::Slide { .. } => "Slide",
            Edit::Delete { .. } => "Delete",
            Edit::RippleDelete { .. } => "Ripple delete",
            Edit::Move { .. } => "Move",
            Edit::SetSpeed { .. } => "Change speed",
            Edit::AddTrack { .. } => "Add track",
            Edit::RemoveTrack { .. } => "Remove track",
            Edit::SetTrackFlags { .. } => "Track settings",
            Edit::RenameTrack { .. } => "Rename track",
            Edit::Link { .. } => "Link",
            Edit::Unlink { .. } => "Unlink",
            Edit::SetOperations { .. } => "Change effects",
            Edit::AddTransition { .. } => "Add transition",
            Edit::SetTransition { .. } => "Change transition",
            Edit::RemoveTransition { .. } => "Remove transition",
            Edit::PlaceGenerator { generator, .. }
            | Edit::PlaceGeneratorOnNewTrack { generator, .. } => match generator {
                g if g.is_title() => "Add title",
                g if g.solid_rgb().is_some() => "Add solid color",
                _ => "Add generator",
            },
            Edit::SetGenerator { generator, .. } => match generator {
                g if g.is_title() => "Change title",
                g if g.solid_rgb().is_some() => "Change solid color",
                _ => "Change generator",
            },
            Edit::SetOpacity { .. } => "Change opacity",
            Edit::SetGain { .. } => "Change gain",
            Edit::SetFrameRate { .. } | Edit::ChooseFrameRate { .. } => FRAME_RATE_LABEL,
            // A batch of one kind keeps that kind's label ("Ripple delete", "Split").
            Edit::Batch { edits } => batch_label(edits, Edit::label),
        }
    }

    /// [`Edit::label`] of this edit made to `seq`: an opacity or a gain that stays while its
    /// fades change is a change of the fades.
    pub(crate) fn label_on(&self, seq: &Sequence) -> &'static str {
        let same_value = match self {
            Edit::SetOpacity { clip, opacity } => seq
                .clip(*clip)
                .is_some_and(|c| c.opacity().value.to_bits() == opacity.value.to_bits()),
            Edit::SetGain { clip, gain } => seq
                .clip(*clip)
                .is_some_and(|c| c.gain().db.to_bits() == gain.db.to_bits()),
            Edit::Batch { edits } => return batch_label(edits, |e| e.label_on(seq)),
            _ => false,
        };
        if same_value {
            "Change fade"
        } else {
            self.label()
        }
    }
}

const FRAME_RATE_LABEL: &str = "Change frame rate";

/// The label all of `edits` share. The frame rate a first placement sets and the tracks made for
/// it are part of that placement, and the transitions between clips moved one by one, made
/// again, of the move.
fn batch_label(edits: &[Edit], label: impl Fn(&Edit) -> &'static str) -> &'static str {
    let moves = matches!(edits.first(), Some(Edit::Move { .. }));
    let places = matches!(
        edits.last(),
        Some(Edit::Append { .. } | Edit::Insert { .. } | Edit::Overwrite { .. })
    );
    let part = |e: &&Edit| match e {
        Edit::SetFrameRate { .. } => true,
        Edit::AddTrack { .. } => places,
        Edit::AddTransition { .. } => moves,
        _ => false,
    };
    let mut labels = edits.iter().filter(|e| !part(e)).map(label);
    match labels.next() {
        Some(first) if labels.all(|l| l == first) => first,
        None if !edits.is_empty() => FRAME_RATE_LABEL,
        _ => "Edits",
    }
}

/// IDs created by an applied edit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Created {
    /// New clips: placed clips in the order of the edit's `tracks` (pasted ones track by
    /// track), or the right-hand pieces of a split (the named clip's first). A batch lists each
    /// edit's clips in turn.
    pub clips: Vec<ClipId>,
    /// The track [`Edit::AddTrack`], [`Edit::PlaceGeneratorOnNewTrack`] or [`Edit::Paste`]
    /// added; the last one, if a paste or a batch added more.
    pub track: Option<TrackId>,
    /// Transitions [`Edit::AddTransition`] added, the named cut's first, then the linked ones;
    /// or those [`Edit::Paste`] brought along.
    pub transitions: Vec<TransitionId>,
    /// Transitions the edit removed: those [`Edit::RemoveTransition`] named, those on a track
    /// [`Edit::RemoveTrack`] removed, and those whose clips no longer meet after the edit.
    pub removed_transitions: Vec<TransitionId>,
}

impl Created {
    fn clips(clips: Vec<ClipId>) -> Created {
        Created {
            clips,
            ..Created::default()
        }
    }

    fn extend(&mut self, step: Created) {
        self.clips.extend(step.clips);
        self.track = step.track.or(self.track);
        self.transitions.extend(step.transitions);
        self.removed_transitions.extend(step.removed_transitions);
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
    let mut created = apply(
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
        created
            .removed_transitions
            .extend(work.reconcile_transitions());
        if links_changed(old, &work) {
            work.normalize_links();
        }
        check_locks(old, &work)?;
        let known = LazyCell::new(|| media.iter().map(|m| m.id).collect::<HashSet<_>>());
        check_sequence(Some(old), &work, |id| known.contains(id))?;
        check_handles(old, &work, media)?;
        if let Some(named) = rippled(old, edit)? {
            check_sync(old, &work, &named)?;
        }
    }
    Ok((work, created))
}

/// What [`apply_checked`] does, for a step of a batch that only sets values of one clip or puts
/// clips after all others on their tracks: made in `cx.seq` itself, and only those clips need a
/// look, so thousands of such steps don't copy and check the film thousands of times. `None`
/// for any other edit, and where a locked or missing track may refuse it. On an error `cx.seq` may have
/// changed; the batch discards it.
fn apply_in_place(cx: &mut Cx<'_>, edit: &Edit) -> Result<Option<Created>, EditError> {
    match edit {
        Edit::SetOperations { clip, .. }
        | Edit::SetGenerator { clip, .. }
        | Edit::SetOpacity { clip, .. }
        | Edit::SetGain { clip, .. } => {
            let Ok((ti, ci)) = cx.seq.locate(*clip) else {
                return Ok(None);
            };
            if cx.seq.tracks[ti].locked {
                return Ok(None);
            }
            let created = apply(cx, edit)?;
            let track = &cx.seq.tracks[ti];
            check_content(track, &track.clips[ci], |id| {
                find_media(cx.media, *id).is_ok()
            })?;
            Ok(Some(created))
        }
        Edit::Append { tracks, .. }
        | Edit::PlaceGenerator {
            tracks,
            placement: Placement::Append,
            ..
        } => {
            let Ok(targets) = cx.seq.target_tracks(tracks) else {
                return Ok(None);
            };
            if targets.iter().any(|&ti| cx.seq.tracks[ti].locked) {
                return Ok(None);
            }
            let created = apply(cx, edit)?;
            for ti in targets {
                check_last_clip(&cx.seq.tracks[ti], |id| find_media(cx.media, *id).is_ok())?;
            }
            Ok(Some(created))
        }
        _ => Ok(None),
    }
}

/// What `edits`, all [`Edit::AddTransition`], do one after the other, in one pass over the
/// sequence and checked once: a transition on every cut of a film would copy and check the
/// film for each. They only ever add, so if all are valid in the end each was. `None`, with
/// nothing changed, if one isn't: made one by one, they tell which and why.
fn add_transitions(cx: &mut Cx<'_>, edits: &[Edit]) -> Option<Created> {
    let (mut work, mut ids) = (cx.seq.clone(), cx.ids.clone());
    let mut places: HashMap<ClipId, (usize, usize)> = HashMap::new();
    // The cuts between linked clips by their groups, in track order.
    let mut linked: HashMap<(LinkGroup, LinkGroup), Vec<(usize, usize)>> = HashMap::new();
    // The clips with a transition at their out point, and at their in point.
    let (mut outs, mut ins) = (HashSet::new(), HashSet::new());
    for (ti, track) in cx.seq.tracks.iter().enumerate() {
        places.extend(
            track
                .clips
                .iter()
                .enumerate()
                .map(|(ci, c)| (c.id, (ti, ci))),
        );
        outs.extend(track.transitions.iter().map(|tr| tr.from));
        ins.extend(track.transitions.iter().map(|tr| tr.to));
        for (ci, pair) in track.clips.windows(2).enumerate() {
            if let (Some(a), Some(b)) = (pair[0].link, pair[1].link)
                && pair[0].try_end().ok()? == pair[1].timeline_start
            {
                linked.entry((a, b)).or_default().push((ti, ci));
            }
        }
    }
    let mut added = Vec::new();
    for edit in edits {
        let Edit::AddTransition {
            clip,
            transition,
            with_linked,
        } = edit
        else {
            return None;
        };
        transition.check().ok()?;
        let &(ti, ci) = places.get(clip)?;
        cx.seq.next_adjacent(ti, ci).ok()??;
        let clips = &cx.seq.tracks[ti].clips;
        let groups = clips[ci].link.zip(clips[ci + 1].link);
        let partners = groups.filter(|_| *with_linked).and_then(|g| linked.get(&g));
        let partners = partners.into_iter().flatten();
        let partners = partners.filter(|(tj, _)| *tj != ti);
        for (n, &(tj, cj)) in std::iter::once(&(ti, ci)).chain(partners).enumerate() {
            let clips = &cx.seq.tracks[tj].clips;
            let (from, to) = (clips[cj].id, clips[cj + 1].id);
            if n > 0 && outs.contains(&from) {
                continue;
            }
            if !outs.insert(from) || !ins.insert(to) {
                return None;
            }
            let id = new_transition_id(&mut ids);
            let made = Transition::new(id, from, to, transition);
            work.track_mut(tj).transitions.push(made);
            added.push(id);
        }
    }
    for ti in 0..work.tracks.len() {
        if !Arc::ptr_eq(&work.tracks[ti], &cx.seq.tracks[ti]) {
            work.track_mut(ti).sort_transitions();
        }
    }
    check_locks(cx.seq, &work).ok()?;
    let known: HashSet<MediaId> = cx.media.iter().map(|m| m.id).collect();
    check_sequence(Some(cx.seq), &work, |id| known.contains(id)).ok()?;
    check_handles(cx.seq, &work, cx.media).ok()?;
    (*cx.seq, *cx.ids) = (work, ids);
    Some(Created {
        transitions: added,
        ..Created::default()
    })
}

/// Whether a clip was added, removed, reordered or linked otherwise. A link group can only
/// have become lonely if so: every edit and loading leave none.
fn links_changed(old: &Sequence, new: &Sequence) -> bool {
    old.tracks.len() != new.tracks.len()
        || old.tracks.iter().zip(&new.tracks).any(|(a, b)| {
            !Arc::ptr_eq(a, b)
                && !(a.clips.iter().map(|c| c.link)).eq(b.clips.iter().map(|c| c.link))
        })
}

/// For an edit that ripples later material, the clips it changes on purpose (which may move
/// or retime on their own); `None` for other edits. A ripple must move every other link group
/// as one ([`check_sync`]).
fn rippled(old: &Sequence, edit: &Edit) -> Result<Option<Vec<ClipId>>, EditError> {
    Ok(match edit {
        Edit::RippleTrim {
            clip, with_linked, ..
        }
        | Edit::SetSpeed {
            clip,
            ripple: true,
            with_linked,
            ..
        } => Some(old.with_partners(*clip, *with_linked)?),
        // The deleted clips are gone; every clip left must keep its partners.
        Edit::RippleDelete { .. } => Some(Vec::new()),
        _ => None,
    })
}

/// Applies `edit` to `cx.seq`. The caller validates the result and discards it on error.
fn apply(cx: &mut Cx<'_>, edit: &Edit) -> Result<Created, EditError> {
    match edit {
        Edit::Append { tracks, clip } => {
            let placed = Placed::file(clip);
            placed.append(cx, tracks)
        }
        Edit::Insert { tracks, at, clip } => Placed::file(clip).insert(cx, tracks, *at),
        Edit::Overwrite { tracks, at, clip } => Placed::file(clip).overwrite(cx, tracks, *at),
        Edit::Paste {
            clipping,
            tracks,
            placement,
        } => clipping.paste(cx, tracks, *placement),
        Edit::PlaceGenerator {
            tracks,
            placement,
            generator,
            duration,
        } => Placed::generator(generator, *duration).place_at(cx, tracks, *placement),
        Edit::PlaceGeneratorOnNewTrack {
            index,
            placement,
            generator,
            duration,
        } => {
            let add = Edit::AddTrack {
                kind: TrackKind::Video,
                index: *index,
            };
            let mut created = apply(cx, &add)?;
            let track = created.track.ok_or(EditError::NoTarget)?;
            let placed = Placed::generator(generator, *duration);
            created.extend(placed.place_at(cx, &[track], *placement)?);
            Ok(created)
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
                let c = trimmed(&cx.seq.tracks[ti].clips[ci], *edge, *delta, false, cx.media)?;
                cx.seq.track_mut(ti).clips[ci] = c;
            }
            Ok(Created::default())
        }
        Edit::RippleTrim {
            clip,
            edge,
            delta,
            with_linked,
        } => {
            let members = cx.seq.with_partners(*clip, *with_linked)?;
            if *delta == Time::ZERO {
                return Ok(Created::default());
            }
            let cuts = members
                .iter()
                .map(|&id| cx.seq.locate(id))
                .collect::<Result<Vec<_>, _>>()?;
            let first = cx.seq.ripple_trim_starts(&cuts, *with_linked)?;
            for (ti, ci) in cuts {
                let c = trimmed(&cx.seq.tracks[ti].clips[ci], *edge, *delta, true, cx.media)?;
                cx.seq.track_mut(ti).clips[ci] = c;
            }
            let shift = match edge {
                Edge::Out => *delta,
                Edge::In => math::sub(Time::ZERO, *delta)?,
            };
            for (ti, start) in first.into_iter().enumerate() {
                if start < cx.seq.tracks[ti].clips.len() {
                    // Keep the order so validation also catches a leap over a stationary clip.
                    for c in &mut cx.seq.track_mut(ti).clips[start..] {
                        c.timeline_start = math::add(c.timeline_start, shift)?;
                    }
                }
            }
            Ok(Created::default())
        }
        Edit::Slip {
            clip,
            delta,
            with_linked,
        } => {
            let members = cx.seq.with_partners(*clip, *with_linked)?;
            if *delta == Time::ZERO {
                return Ok(Created::default());
            }
            for id in members {
                let (ti, ci) = cx.seq.locate(id)?;
                let c = slipped(&cx.seq.tracks[ti].clips[ci], *delta, cx.media)?;
                cx.seq.track_mut(ti).clips[ci] = c;
            }
            Ok(Created::default())
        }
        Edit::Slide {
            clip,
            delta,
            with_linked,
        } => {
            cx.seq.slide(*clip, *delta, *with_linked, cx.media)?;
            Ok(Created::default())
        }
        Edit::Roll {
            clip,
            delta,
            with_linked,
        } => {
            let (ti, ci) = cx.seq.locate(*clip)?;
            if cx.seq.next_adjacent(ti, ci)?.is_none() {
                return Err(EditError::NotAdjacent(*clip));
            }
            let mut cuts = vec![(ti, ci)];
            if *with_linked {
                for (_, from, _) in cx.seq.linked_cuts(ti, ci)? {
                    cuts.push(cx.seq.locate(from)?);
                }
            }
            for (tj, cj) in cuts {
                cx.seq.roll_cut(tj, cj, *delta, cx.media)?;
            }
            Ok(Created::default())
        }
        Edit::Delete { clips, with_linked } => {
            if clips.is_empty() {
                return Err(EditError::NoTarget);
            }
            let named = cx.seq.existing_clips(clips)?;
            let groups: HashSet<LinkGroup> = (named.iter().filter(|_| *with_linked))
                .filter_map(|(_, c)| c.link)
                .collect();
            let clips: HashSet<ClipId> = clips.iter().copied().collect();
            let doomed =
                |c: &Clip| clips.contains(&c.id) || c.link.is_some_and(|g| groups.contains(&g));
            for ti in 0..cx.seq.tracks.len() {
                if cx.seq.tracks[ti].clips.iter().any(doomed) {
                    cx.seq.track_mut(ti).clips.retain(|c| !doomed(c));
                }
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
            let mut from = vec![None; cx.seq.tracks.len()];
            for ti in cx.seq.ripple_tracks(&seed, start)? {
                from[ti] = Some(
                    starts
                        .iter()
                        .find(|(t, _)| *t == ti)
                        .map_or(end, |(_, s)| *s),
                );
            }
            if *with_linked {
                cx.seq.ripple_delete_partners(&mut from, &seed, end);
            }
            for (ti, from) in from.into_iter().enumerate() {
                if let Some(from) = from {
                    cx.seq.shift_from(ti, from, -gap, &[])?;
                }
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
            let named = &cx.seq.tracks[pti].clips[pci];
            let (start, old_end) = (named.timeline_start, named.try_end()?);
            let mut touched = Vec::new();
            for id in &members {
                let (ti, ci) = cx.seq.locate(*id)?;
                let c = &cx.seq.tracks[ti].clips[ci];
                if c.speed != *speed {
                    let c = retimed(c, *speed, start, cx.seq.frame_rate)?;
                    cx.seq.track_mut(ti).clips[ci] = c;
                }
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
                track: Some(id),
                ..Created::default()
            })
        }
        Edit::RemoveTrack { track } => {
            let ti = cx.seq.track_index(*track)?;
            let removed = cx.seq.tracks.remove(ti);
            Ok(Created {
                removed_transitions: removed.transitions.iter().map(|tr| tr.id).collect(),
                ..Created::default()
            })
        }
        Edit::SetTrackFlags { track, flags } => {
            let ti = cx.seq.track_index(*track)?;
            if cx.seq.tracks[ti].flags() != *flags {
                let t = cx.seq.track_mut(ti);
                (t.muted, t.solo, t.locked) = (flags.muted, flags.solo, flags.locked);
            }
            Ok(Created::default())
        }
        Edit::SetFrameRate { rate } => {
            check_frame_rate(*rate)?;
            if cx.seq.frame_rate != *rate {
                cx.seq.change_rate(*rate, cx.media)?;
                cx.seq.frame_rate_chosen = Some(false);
            }
            Ok(Created::default())
        }
        Edit::ChooseFrameRate { rate } => {
            apply(cx, &Edit::SetFrameRate { rate: *rate })?;
            cx.seq.frame_rate_chosen = Some(true);
            Ok(Created::default())
        }
        Edit::RenameTrack { track, name } => {
            let ti = cx.seq.track_index(*track)?;
            let name = name.as_deref().filter(|n| !n.is_empty());
            if cx.seq.tracks[ti].name.as_deref() != name {
                cx.seq.track_mut(ti).name = name.map(str::to_owned);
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
            for op in operations {
                check_nesting(&op.params, AROUND_OPERATION)?;
            }
            let (ti, ci) = cx.seq.locate(*clip)?;
            if cx.seq.tracks[ti].clips[ci].operations != *operations {
                cx.seq.track_mut(ti).clips[ci].operations = operations.clone().into();
            }
            Ok(Created::default())
        }
        Edit::AddTransition {
            clip,
            transition,
            with_linked,
        } => {
            transition.check()?;
            let (ti, ci) = cx.seq.locate(*clip)?;
            let to = cx
                .seq
                .next_adjacent(ti, ci)?
                .ok_or(EditError::NotAdjacent(*clip))?;
            let mut added = vec![cx.seq.add_transition(ti, *clip, to, transition, cx.ids)?];
            if *with_linked {
                for (tj, from, to) in cx.seq.linked_cuts(ti, ci)? {
                    if cx.seq.tracks[tj].transition_from(from).is_none() {
                        added.push(cx.seq.add_transition(tj, from, to, transition, cx.ids)?);
                    }
                }
            }
            Ok(Created {
                transitions: added,
                ..Created::default()
            })
        }
        Edit::SetTransition {
            transition,
            spec,
            with_linked,
        } => {
            spec.check()?;
            let kind = spec.normalized_kind();
            for (ti, id) in cx.seq.transition_group(*transition, *with_linked)? {
                let same = |tr: &Transition| {
                    tr.kind == kind
                        && tr.duration == spec.duration
                        && tr.alignment == spec.alignment
                };
                let i = cx.seq.tracks[ti].transition_index(id)?;
                if !same(&cx.seq.tracks[ti].transitions[i]) {
                    let tr = &mut cx.seq.track_mut(ti).transitions[i];
                    tr.kind = kind.clone();
                    tr.duration = spec.duration;
                    tr.alignment = spec.alignment;
                }
            }
            Ok(Created::default())
        }
        Edit::RemoveTransition {
            transition,
            with_linked,
        } => {
            let mut removed = Vec::new();
            for (ti, id) in cx.seq.transition_group(*transition, *with_linked)? {
                let i = cx.seq.tracks[ti].transition_index(id)?;
                cx.seq.track_mut(ti).transitions.remove(i);
                removed.push(id);
            }
            Ok(Created {
                removed_transitions: removed,
                ..Created::default()
            })
        }
        Edit::SetGenerator { clip, generator } => {
            let (ti, ci) = cx.seq.locate(*clip)?;
            let current = &cx.seq.tracks[ti].clips[ci].generator;
            if current.is_none() {
                return Err(EditError::NotAGenerator(*clip));
            }
            generator.check()?;
            check_nesting(&generator.params, AROUND_GENERATOR)?;
            if current.as_ref() != Some(generator) {
                cx.seq.track_mut(ti).clips[ci].generator = Some(generator.clone());
            }
            Ok(Created::default())
        }
        Edit::SetOpacity { clip, opacity } => {
            let level = opacity_level(opacity);
            cx.seq
                .set_level(*clip, TrackKind::Video, &OPACITY, &level)?;
            Ok(Created::default())
        }
        Edit::SetGain { clip, gain } => {
            let level = gain_level(gain);
            cx.seq.set_level(*clip, TrackKind::Audio, &GAIN, &level)?;
            Ok(Created::default())
        }
        Edit::Batch { edits } => {
            if edits.is_empty() {
                return Err(EditError::NoTarget);
            }
            let mut created = Created::default();
            let mut left = &edits[..];
            // How many of them can't be made at once with others.
            let mut alone = 0;
            while let Some((edit, rest)) = left.split_first() {
                if alone == 0 {
                    let adds = |e: &&Edit| matches!(e, Edit::AddTransition { .. });
                    let (run, after) = left.split_at(left.iter().take_while(adds).count());
                    if run.len() > 1
                        && let Some(step) = add_transitions(cx, run)
                    {
                        created.extend(step);
                        left = after;
                        continue;
                    }
                    alone = run.len();
                }
                alone = alone.saturating_sub(1);
                left = rest;
                let step = match apply_in_place(cx, edit)? {
                    Some(step) => step,
                    None => {
                        let (next, step) = apply_checked(cx.seq, cx.ids, cx.media, edit)?;
                        *cx.seq = next;
                        step
                    }
                };
                created.extend(step);
            }
            Ok(created)
        }
    }
}

/// Transition IDs share the project's ID space so they never collide with saved ones.
fn new_transition_id(ids: &mut IdAllocator) -> TransitionId {
    TransitionId(ids.clip().0)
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
    check_inside(find_media(media, id)?, start, end)
}

/// [`check_source`] for media at hand.
fn check_inside(media: &MediaRef, start: Time, end: Time) -> Result<(), EditError> {
    if start.is_negative() || media.duration.is_some_and(|d| end > d) {
        return Err(EditError::OutsideMedia {
            media: media.id,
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

/// `c` with one edge moved by `delta` (positive is later), checked: it keeps a length and
/// stays inside its media where it grows (generators have no limit). The in point moves the
/// clip's start with it, or, with `keep_start` (a ripple trim), its end the other way.
fn trimmed(
    c: &Clip,
    edge: Edge,
    delta: Time,
    keep_start: bool,
    media: &[MediaRef],
) -> Result<Clip, EditError> {
    let mut c = c.clone();
    let old_source = c.source_in..c.try_source_out()?;
    match edge {
        Edge::In => {
            if !keep_start {
                c.timeline_start = math::add(c.timeline_start, delta)?;
            }
            c.duration = math::sub(c.duration, delta)?;
            c.source_in = math::add(c.source_in, math::mul(delta, c.speed)?)?;
        }
        Edge::Out => c.duration = math::add(c.duration, delta)?,
    }
    check_clip_shape(&c)?;
    if !c.is_generator() {
        check_extension(media, c.media, old_source, c.source_in..c.try_source_out()?)?;
    }
    Ok(c)
}

/// `c` playing at `speed`, its edges as much closer to or farther from `origin` as that makes
/// them, on the frame grid of a sequence at `rate`: the end moves back to a frame start, and a
/// start other than `origin` on to one, showing what plays there. So clips that lined up or met
/// at `origin` before still do, to the frame, and no change of speed makes times finer than a
/// frame.
fn retimed(c: &Clip, speed: Rational, origin: Time, rate: FrameRate) -> Result<Clip, EditError> {
    let place = |t: Time| {
        let played = math::mul(math::sub(t, origin)?, c.speed)?;
        let t = math::add(origin, math::div(played, speed)?)?;
        check_range(t).map(|()| t)
    };
    let (start, end) = (place(c.timeline_start)?, place(c.try_end()?)?);
    let frame = |t: Time, rounding| rate.time_of_frame(rate.frame_at(t, rounding));
    let mut c = c.clone();
    c.speed = speed;
    if c.timeline_start != origin {
        c.timeline_start = frame(start, Rounding::Up);
        let skipped = math::mul(math::sub(c.timeline_start, start)?, speed)?;
        c.source_in = math::add(c.source_in, skipped)?;
    }
    c.duration = math::sub(frame(end, Rounding::Down), c.timeline_start)?;
    check_clip_shape(&c)?;
    Ok(c)
}

/// Advances both source edges by the same amount, keeping the duration.
fn slipped(old: &Clip, delta: Time, media: &[MediaRef]) -> Result<Clip, EditError> {
    let mut c = old.clone();
    c.source_in = math::add(c.source_in, math::mul(delta, c.speed)?)?;
    check_clip_shape(&c)?;
    if !c.is_generator() {
        let before = old.source_in..old.try_source_out()?;
        check_extension(media, c.media, before, c.source_in..c.try_source_out()?)?;
    }
    Ok(c)
}

/// A clip being placed: a source range, or a generator (whose `clip` names [`NO_MEDIA`]).
struct Placed<'a> {
    clip: NewClip,
    generator: Option<&'a Generator>,
}

impl<'a> Placed<'a> {
    fn file(clip: &NewClip) -> Placed<'static> {
        Placed {
            clip: clip.clone(),
            generator: None,
        }
    }

    /// A generator clip lasting `duration`; its clock starts at 0.
    fn generator(generator: &'a Generator, duration: Time) -> Placed<'a> {
        Placed {
            clip: NewClip::new(NO_MEDIA, Time::ZERO, duration),
            generator: Some(generator),
        }
    }

    fn place_at(
        &self,
        cx: &mut Cx<'_>,
        tracks: &[TrackId],
        placement: Placement,
    ) -> Result<Created, EditError> {
        match placement {
            Placement::Append => self.append(cx, tracks),
            Placement::Insert(at) => self.insert(cx, tracks, at),
            Placement::Overwrite(at) => self.overwrite(cx, tracks, at),
        }
    }

    /// Checks the clip and returns the target track indices: distinct, existing, and video
    /// tracks for a generator.
    fn targets(&self, cx: &Cx<'_>, tracks: &[TrackId]) -> Result<Vec<usize>, EditError> {
        let targets = cx.seq.target_tracks(tracks)?;
        let clip = &self.clip;
        match self.generator {
            Some(generator) => {
                generator.check()?;
                check_nesting(&generator.params, AROUND_GENERATOR)?;
            }
            None => {
                find_media(cx.media, clip.media)?;
            }
        }
        if !clip.duration.seconds().is_positive() {
            return Err(EditError::EmptyClip);
        }
        if !clip.speed.is_positive() {
            return Err(EditError::InvalidSpeed(clip.speed));
        }
        let end = math::add(clip.source_in, math::mul(clip.duration, clip.speed)?)?;
        if self.generator.is_none() {
            check_source(cx.media, clip.media, clip.source_in, end)?;
        } else if let Some(&ti) = targets
            .iter()
            .find(|&&ti| cx.seq.tracks[ti].kind != TrackKind::Video)
        {
            return Err(EditError::WrongTrackKind {
                track: cx.seq.tracks[ti].id,
                expected: TrackKind::Video,
            });
        }
        Ok(targets)
    }

    /// After the last clip of all `tracks`.
    fn append(&self, cx: &mut Cx<'_>, tracks: &[TrackId]) -> Result<Created, EditError> {
        let targets = self.targets(cx, tracks)?;
        let mut at = Time::ZERO;
        for &ti in &targets {
            at = at.max(
                cx.seq.tracks[ti]
                    .clips
                    .last()
                    .map_or(Ok(Time::ZERO), Clip::try_end)?,
            );
        }
        self.place(cx, &targets, at)
    }

    /// At `at`, splitting a clip under it and pushing later material right.
    fn insert(&self, cx: &mut Cx<'_>, tracks: &[TrackId], at: Time) -> Result<Created, EditError> {
        let targets = self.targets(cx, tracks)?;
        check_time(at)?;
        cx.seq.open_gap(&targets, at, self.clip.duration, cx.ids)?;
        self.place(cx, &targets, at)
    }

    /// At `at`, replacing whatever is underneath.
    fn overwrite(
        &self,
        cx: &mut Cx<'_>,
        tracks: &[TrackId],
        at: Time,
    ) -> Result<Created, EditError> {
        let targets = self.targets(cx, tracks)?;
        check_time(at)?;
        let end = math::add(at, self.clip.duration)?;
        let mut parted = Vec::new();
        for &ti in &targets {
            parted.extend(
                cx.seq
                    .clear_ranges(ti, std::slice::from_ref(&(at..end)), cx.ids)?,
            );
        }
        cx.seq.part_groups(parted, cx.ids)?;
        self.place(cx, &targets, at)
    }

    /// One clip per target track at `at`, linked together when there is more than one.
    fn place(&self, cx: &mut Cx<'_>, targets: &[usize], at: Time) -> Result<Created, EditError> {
        check_time(at)?;
        let link = (targets.len() > 1).then(|| new_group(cx.ids));
        let mut created = Vec::with_capacity(targets.len());
        for &ti in targets {
            let c = Clip::new(cx.ids.clip(), &self.clip, self.generator, at, link);
            created.push(c.id);
            cx.seq.track_mut(ti).insert_sorted(c);
        }
        Ok(Created::clips(created))
    }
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

    /// Sorts transitions by the position of their outgoing clip, which is cut order for
    /// transitions that join meeting clips.
    pub(crate) fn sort_transitions(&mut self) {
        let positions = self.clip_positions();
        self.transitions
            .sort_by_key(|tr| positions.get(&tr.from).copied().unwrap_or(usize::MAX));
    }

    /// Hands the transition at the out point of `old` to `new`, the right piece of a cut.
    fn hand_over(&mut self, old: ClipId, new: ClipId) {
        for tr in self.transitions.iter_mut().filter(|tr| tr.from == old) {
            tr.from = new;
        }
    }

    fn transition_index(&self, id: TransitionId) -> Result<usize, EditError> {
        self.transitions
            .iter()
            .position(|tr| tr.id == id)
            .ok_or(EditError::NoSuchTransition(id))
    }

    /// Clip index by ID, for tracks with transitions.
    pub(crate) fn clip_positions(&self) -> HashMap<ClipId, usize> {
        self.clips
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id, i))
            .collect()
    }

    /// Whether `tr` still joins two clips that meet: its outgoing clip followed directly by its
    /// incoming one, ending exactly where it starts.
    fn joins(&self, positions: &HashMap<ClipId, usize>, tr: &Transition) -> bool {
        let Some(&fi) = positions.get(&tr.from) else {
            return false;
        };
        let from = &self.clips[fi];
        self.clips.get(fi + 1).is_some_and(|to| {
            to.id == tr.to && from.try_end().is_ok_and(|end| end == to.timeline_start)
        })
    }
}

impl Sequence {
    pub(crate) fn track_index(&self, id: TrackId) -> Result<usize, EditError> {
        self.tracks
            .iter()
            .position(|t| t.id == id)
            .ok_or(EditError::NoSuchTrack(id))
    }

    /// The clip right after clip `(ti, ci)` if it starts exactly where that one ends.
    fn next_adjacent(&self, ti: usize, ci: usize) -> Result<Option<ClipId>, EditError> {
        let clips = &self.tracks[ti].clips;
        let end = clips[ci].try_end()?;
        Ok(clips
            .get(ci + 1)
            .filter(|next| next.timeline_start == end)
            .map(|next| next.id))
    }

    /// Moves the cut between clip `(ti, ci)` and the clip after it, which must meet, by
    /// `delta`: the left clip's out point and the right clip's in point move together. The
    /// clips must keep a length and stay inside their media where they grow. A transition on
    /// the cut stays (it joins the same clips) and is checked with the sequence.
    fn roll_cut(
        &mut self,
        ti: usize,
        ci: usize,
        delta: Time,
        media: &[MediaRef],
    ) -> Result<(), EditError> {
        if delta == Time::ZERO {
            return Ok(());
        }
        let clips = &self.tracks[ti].clips;
        let mut left = clips[ci].clone();
        let mut right = clips[ci + 1].clone();
        let old_left = left.source_in..left.try_source_out()?;
        let old_right = right.source_in..right.try_source_out()?;
        left.duration = math::add(left.duration, delta)?;
        right.timeline_start = math::add(right.timeline_start, delta)?;
        right.duration = math::sub(right.duration, delta)?;
        right.source_in = math::add(right.source_in, math::mul(delta, right.speed)?)?;
        for (c, old) in [(&left, old_left), (&right, old_right)] {
            check_clip_shape(c)?;
            // Generators have no length limit.
            if !c.is_generator() {
                check_extension(media, c.media, old, c.source_in..c.try_source_out()?)?;
            }
        }
        let track = self.track_mut(ti);
        track.clips[ci] = left;
        track.clips[ci + 1] = right;
        Ok(())
    }

    /// Compute every moving edge from the original cuts. A split without linked selection
    /// can leave several pieces of one link group on a track. None may trim another.
    fn slide(
        &mut self,
        id: ClipId,
        delta: Time,
        with_linked: bool,
        media: &[MediaRef],
    ) -> Result<(), EditError> {
        let (primary, ci) = self.locate(id)?;
        if delta == Time::ZERO {
            return Ok(());
        }
        let group = self.tracks[primary].clips[ci].link.filter(|_| with_linked);
        let moves = |c: &Clip| c.id == id || (group.is_some() && c.link == group);
        for ti in 0..self.tracks.len() {
            if ti != primary && group.is_none() {
                continue;
            }
            let original = Arc::clone(&self.tracks[ti]);
            let clips = &original.clips;
            for (i, clip) in clips.iter().enumerate() {
                let mut changed = if moves(clip) {
                    clip.clone()
                } else {
                    let left = i > 0
                        && moves(&clips[i - 1])
                        && clips[i - 1].try_end()? == clip.timeline_start;
                    let right = clips.get(i + 1).is_some_and(moves)
                        && clip.try_end()? == clips[i + 1].timeline_start;
                    match (left, right) {
                        (false, false) => continue,
                        // Both cuts of a shared neighbor follow. Its length stays fixed
                        // even if the slide is longer than the neighbor itself.
                        (true, true) => slipped(clip, delta, media)?,
                        _ => {
                            let edge = if left { Edge::In } else { Edge::Out };
                            self.track_mut(ti).clips[i] = trimmed(clip, edge, delta, false, media)?;
                            continue;
                        }
                    }
                };
                changed.timeline_start = math::add(clip.timeline_start, delta)?;
                check_clip_shape(&changed)?;
                self.track_mut(ti).clips[i] = changed;
            }
        }
        // Not sorted again: a clip moved across a gap onto or past another clip overlaps its
        // neighbor in the list, which the sequence check refuses.
        Ok(())
    }

    /// Adds a transition from `from` to `to` (adjacent on track `ti`) and returns its ID.
    fn add_transition(
        &mut self,
        ti: usize,
        from: ClipId,
        to: ClipId,
        spec: &TransitionSpec,
        ids: &mut IdAllocator,
    ) -> Result<TransitionId, EditError> {
        let track = &self.tracks[ti];
        if let Some(existing) = track.transition_from(from).or(track.transition_to(to)) {
            return Err(EditError::TransitionExists(existing.id));
        }
        let id = new_transition_id(ids);
        let track = self.track_mut(ti);
        track.transitions.push(Transition::new(id, from, to, spec));
        track.sort_transitions();
        Ok(id)
    }

    /// Cuts on other tracks between clips linked to clip `(ti, ci)` and to the clip after it:
    /// (track index, outgoing clip, incoming clip).
    fn linked_cuts(&self, ti: usize, ci: usize) -> Result<Vec<(usize, ClipId, ClipId)>, EditError> {
        let clips = &self.tracks[ti].clips;
        let (Some(a), Some(b)) = (clips[ci].link, clips[ci + 1].link) else {
            return Ok(Vec::new());
        };
        let mut cuts = Vec::new();
        for (tj, track) in self.tracks.iter().enumerate().filter(|(tj, _)| *tj != ti) {
            for pair in track.clips.windows(2) {
                if pair[0].link == Some(a)
                    && pair[1].link == Some(b)
                    && pair[0].try_end()? == pair[1].timeline_start
                {
                    cuts.push((tj, pair[0].id, pair[1].id));
                }
            }
        }
        Ok(cuts)
    }

    /// Transition `id` as (track index, ID), followed, with `with_linked`, by the transitions
    /// on other tracks joining clips linked to its outgoing and incoming clips.
    fn transition_group(
        &self,
        id: TransitionId,
        with_linked: bool,
    ) -> Result<Vec<(usize, TransitionId)>, EditError> {
        let (ti, tr) = self
            .tracks
            .iter()
            .enumerate()
            .find_map(|(ti, t)| {
                t.transitions
                    .iter()
                    .find(|tr| tr.id == id)
                    .map(|tr| (ti, tr))
            })
            .ok_or(EditError::NoSuchTransition(id))?;
        let mut out = vec![(ti, id)];
        if !with_linked {
            return Ok(out);
        }
        let link = |track: &Track, clip: ClipId| {
            track
                .clips
                .iter()
                .find(|c| c.id == clip)
                .and_then(|c| c.link)
        };
        let (Some(a), Some(b)) = (
            link(&self.tracks[ti], tr.from),
            link(&self.tracks[ti], tr.to),
        ) else {
            return Ok(out);
        };
        for (tj, track) in self.tracks.iter().enumerate().filter(|(tj, _)| *tj != ti) {
            for other in &track.transitions {
                if link(track, other.from) == Some(a) && link(track, other.to) == Some(b) {
                    out.push((tj, other.id));
                }
            }
        }
        Ok(out)
    }

    /// Writes an opacity or gain to clip `id`, which must be on a track of `kind`.
    fn set_level(
        &mut self,
        id: ClipId,
        kind: TrackKind,
        level_kind: &LevelKind,
        level: &Level,
    ) -> Result<(), EditError> {
        let (ti, ci) = self.locate(id)?;
        if self.tracks[ti].kind != kind {
            return Err(EditError::WrongTrackKind {
                track: self.tracks[ti].id,
                expected: kind,
            });
        }
        level_kind.check(id, level)?;
        let clip = &self.tracks[ti].clips[ci];
        if math::add(level.fade_in, level.fade_out)? > clip.duration {
            return Err(EditError::InvalidFade { clip: id });
        }
        let mut operations = clip.operations.clone();
        operations.edit(|list| level_kind.write(list, level));
        if operations != clip.operations {
            self.track_mut(ti).clips[ci].operations = operations;
        }
        Ok(())
    }

    /// Removes transitions whose clips no longer meet on their track and keeps the others in
    /// cut order. Touches only tracks that change. Returns the removed IDs.
    pub(crate) fn reconcile_transitions(&mut self) -> Vec<TransitionId> {
        let mut removed = Vec::new();
        for ti in 0..self.tracks.len() {
            let track = &self.tracks[ti];
            if track.transitions.is_empty() {
                continue;
            }
            let positions = track.clip_positions();
            let gone: Vec<TransitionId> = track
                .transitions
                .iter()
                .filter(|tr| !track.joins(&positions, tr))
                .map(|tr| tr.id)
                .collect();
            let key = |tr: &Transition| positions.get(&tr.from).copied();
            let sorted = track
                .transitions
                .windows(2)
                .all(|w| key(&w[0]) < key(&w[1]));
            if gone.is_empty() && sorted {
                continue;
            }
            let track = self.track_mut(ti);
            // Both are in the same order, so one pass takes them out.
            let mut next = gone.iter().peekable();
            track
                .transitions
                .retain(|tr| next.next_if_eq(&&tr.id).is_none());
            track.sort_transitions();
            removed.extend(gone);
        }
        removed
    }

    /// Puts every track's transitions in cut order (for loading).
    pub(crate) fn sort_transitions(&mut self) {
        for ti in 0..self.tracks.len() {
            if self.tracks[ti].transitions.len() > 1 {
                self.track_mut(ti).sort_transitions();
            }
        }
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

    /// [`Sequence::clips_of`], refused if one doesn't exist.
    fn existing_clips(&self, ids: &[ClipId]) -> Result<Vec<(&Track, &Clip)>, EditError> {
        let there = self.clips_of(ids);
        if there.len() < ids.len() {
            let found: HashSet<ClipId> = there.iter().map(|(_, c)| c.id).collect();
            if let Some(gone) = ids.iter().find(|id| !found.contains(id)) {
                return Err(EditError::NoSuchClip(*gone));
            }
        }
        Ok(there)
    }

    /// Copy-on-write access to a track.
    pub(crate) fn track_mut(&mut self, ti: usize) -> &mut Track {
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

    fn link_positions(&self) -> HashMap<LinkGroup, Vec<(usize, usize)>> {
        let mut groups: HashMap<_, Vec<_>> = HashMap::new();
        for (ti, t) in self.tracks.iter().enumerate() {
            for (ci, c) in t.clips.iter().enumerate() {
                if let Some(group) = c.link {
                    groups.entry(group).or_default().push((ti, ci));
                }
            }
        }
        groups
    }

    /// First moving clip on each track, before changing any cuts. Each trimmed track
    /// has its own fixed boundary. Other tracks follow from the primary cut, or earlier
    /// if needed to keep a moving clip's linked partners in sync.
    fn ripple_trim_starts(
        &self,
        cuts: &[(usize, usize)],
        with_linked: bool,
    ) -> Result<Vec<usize>, EditError> {
        let (ti, ci) = cuts[0];
        let end = self.tracks[ti].clips[ci].try_end()?;
        let mut fixed = vec![None; self.tracks.len()];
        let mut pending = Vec::new();
        for &(ti, ci) in cuts {
            if fixed[ti].replace(ci + 1).is_some() {
                return Err(EditError::RippleConflict(self.tracks[ti].id));
            }
            pending.push((ti, ci + 1));
        }
        let mut first: Vec<_> = self.tracks.iter().map(|t| t.clips.len()).collect();
        let mut groups = self.link_positions();
        // Only scan newly included clips and follow each link group once.
        while let Some((ti, start)) = pending.pop() {
            if start >= first[ti] {
                continue;
            }
            let prev = std::mem::replace(&mut first[ti], start);
            for c in &self.tracks[ti].clips[start..prev] {
                let Some(partners) = c.link.and_then(|g| groups.remove(&g)) else {
                    continue;
                };
                for (other, pos) in partners {
                    if let Some(boundary) = fixed[other] {
                        if with_linked && pos < boundary {
                            return Err(EditError::RippleConflict(self.tracks[other].id));
                        }
                        continue;
                    }
                    let clips = &self.tracks[other].clips;
                    let at = clips.partition_point(|c| c.timeline_start < end);
                    pending.push((other, if with_linked { at.min(pos) } else { at }));
                }
            }
        }
        Ok(first)
    }

    /// Tracks that must shift together when material from `from` on moves: `seed`, plus,
    /// repeatedly, the tracks of clips linked to any clip that ends after `from`.
    fn ripple_tracks(&self, seed: &[usize], from: Time) -> Result<Vec<usize>, EditError> {
        let mut groups = self.link_positions();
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
                    && let Some(partners) = groups.remove(&group)
                {
                    for (tj, _) in partners {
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

    /// For a linked ripple delete: moves each following track's ripple point (`from`, where
    /// its later material starts moving) back to the start of any clip linked to moving
    /// material, so a split edit whose sound or picture starts inside the deleted clip on a
    /// track the delete didn't touch moves as one. Tracks the delete removed clips from
    /// (`seed`) keep their own point; a partner left before it breaks sync and is refused
    /// (`check_sync`). A track joining the ripple moves from `end` or its partner's start,
    /// whichever is earlier.
    fn ripple_delete_partners(&self, from: &mut [Option<Time>], seed: &[usize], end: Time) {
        let mut groups = self.link_positions();
        let mut pending: Vec<usize> = (0..from.len()).filter(|&ti| from[ti].is_some()).collect();
        // Points only move earlier, so each pass either adds clips or ends; each link group
        // is followed once, from the first of its clips found moving.
        while let Some(ti) = pending.pop() {
            let Some(at) = from[ti] else { continue };
            for c in self.tracks[ti]
                .clips
                .iter()
                .filter(|c| c.timeline_start >= at)
            {
                let Some(partners) = c.link.and_then(|g| groups.remove(&g)) else {
                    continue;
                };
                for (tj, cj) in partners {
                    if seed.contains(&tj) {
                        continue;
                    }
                    let partner = self.tracks[tj].clips[cj].timeline_start;
                    let point = from[tj].unwrap_or(end);
                    if partner < point || from[tj].is_none() {
                        from[tj] = Some(partner.min(point));
                        pending.push(tj);
                    }
                }
            }
        }
    }

    /// Moves clips on track `ti` that start at or after `from` by `delta`, except `keep`. Keeps
    /// their order, so the sequence check refuses one that would leap over a clip that stays.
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
        Ok(())
    }

    /// Cuts clip `(ti, ci)` at `at`, which must be strictly inside it. The right piece gets a
    /// new ID, keeps the link group and operations, and takes over the transition at the out
    /// point. The new edges at the cut have no fades.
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
        drop_fades(&mut right.operations, Edge::In);
        let (old, id) = (c.id, right.id);
        let track = self.track_mut(ti);
        track.clips[ci].duration = offset;
        drop_fades(&mut track.clips[ci].operations, Edge::Out);
        track.clips.insert(ci + 1, right);
        track.hand_over(old, id);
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

    /// After clips were cut in two by the holes `parted`, each with their link group: both sides
    /// of a hole stay linked on their own, as after a split, unless a clip of the group still
    /// plays there (the sound under a replaced picture) and holds them together.
    fn part_groups(
        &mut self,
        parted: Vec<(LinkGroup, Range<Time>)>,
        ids: &mut IdAllocator,
    ) -> Result<(), EditError> {
        if parted.is_empty() {
            return Ok(());
        }
        let holes = paste::shared_holes(parted);
        let mut members: HashMap<LinkGroup, Vec<(usize, usize)>> =
            holes.iter().map(|(g, _)| (*g, Vec::new())).collect();
        for (ti, track) in self.tracks.iter().enumerate() {
            for (ci, c) in track.clips.iter().enumerate() {
                if let Some(m) = c.link.and_then(|g| members.get_mut(&g)) {
                    m.push((ti, ci));
                }
            }
        }
        for (group, holes) in holes {
            let Some(mut members) = members.remove(&group) else {
                continue;
            };
            let clip = |(ti, ci): (usize, usize)| &self.tracks[ti].clips[ci];
            members.sort_by_key(|&m| clip(m).timeline_start);
            // Where the members up to each one end.
            let mut reach = Vec::with_capacity(members.len());
            for &m in &members {
                let end = clip(m).try_end()?;
                reach.push(reach.last().map_or(end, |r: &Time| end.max(*r)));
            }
            // The last hole first, so each piece between two holes ends up linked on its own.
            let mut right = Vec::new();
            for hole in holes.iter().rev() {
                let left = members.partition_point(|&(ti, ci)| {
                    self.tracks[ti].clips[ci].timeline_start < hole.end
                });
                right.extend(members.drain(left..));
                if left > 0 && reach[left - 1] > hole.start {
                    continue;
                }
                let fresh = new_group(ids);
                for (ti, ci) in right.drain(..) {
                    self.track_mut(ti).clips[ci].link = Some(fresh);
                }
            }
        }
        Ok(())
    }

    /// Removes material in `ranges`, which are in order and don't meet, from track `ti`,
    /// trimming or splitting clips that cross them. Edges made there have no fades; a clip cut
    /// in two hands the transition at its out point to the last piece. Returns the link groups
    /// of clips cut in two, each with the range that did.
    fn clear_ranges(
        &mut self,
        ti: usize,
        ranges: &[Range<Time>],
        ids: &mut IdAllocator,
    ) -> Result<Vec<(LinkGroup, Range<Time>)>, EditError> {
        let mut parted = Vec::new();
        let (Some(from), Some(to)) = (ranges.first(), ranges.last()) else {
            return Ok(parted);
        };
        let clips = &self.tracks[ti].clips;
        let first = clips.partition_point(|c| c.try_end().is_ok_and(|end| end <= from.start));
        let last = clips.partition_point(|c| c.timeline_start < to.end);
        if first >= last {
            return Ok(parted);
        }
        let mut pieces = Vec::new();
        let mut handed = HashMap::new();
        let mut next = 0;
        for c in &clips[first..last] {
            let end = c.try_end()?;
            // The clip from the last range on.
            let mut rest = c.clone();
            let mut covered = false;
            while let Some(r) = ranges.get(next).filter(|r| r.start < end) {
                if r.end <= rest.timeline_start {
                    next += 1;
                    continue;
                }
                let inside = rest.timeline_start < r.start;
                if inside {
                    let mut left = rest.clone();
                    left.duration = math::sub(r.start, left.timeline_start)?;
                    drop_fades(&mut left.operations, Edge::Out);
                    pieces.push(left);
                }
                if end <= r.end {
                    covered = true;
                    break;
                }
                if inside {
                    rest.id = ids.clip();
                    handed.insert(c.id, rest.id);
                    parted.extend(rest.link.map(|g| (g, r.clone())));
                }
                let gone = math::mul(math::sub(r.end, rest.timeline_start)?, rest.speed)?;
                rest.source_in = math::add(rest.source_in, gone)?;
                rest.timeline_start = r.end;
                rest.duration = math::sub(end, r.end)?;
                drop_fades(&mut rest.operations, Edge::In);
            }
            if !covered {
                pieces.push(rest);
            }
        }
        let track = self.track_mut(ti);
        track.clips.splice(first..last, pieces);
        for tr in &mut track.transitions {
            if let Some(new) = handed.get(&tr.from) {
                tr.from = *new;
            }
        }
        Ok(parted)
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
