//! What transition commands do, worked out from the project alone: which cut a command means,
//! what fits there when the clips have few spare frames, and the words for it.
//!
//! A transition plays the outgoing clip past its out point and the incoming clip from before
//! its in point. Clips used whole have no such spare frames, so the commands shorten the
//! transition, or move it to one side of the cut, and say what they did and why.

use std::collections::HashMap;

use fc_core::{ClipId, FrameRate, Rounding, Time, TrackId};
use fc_timeline::{
    Alignment, Clip, Created, Edge, Edit, Project, Sequence, TransitionId, TransitionKind,
    TransitionSpec,
};

use crate::edit_errors::ErrorNames;
use crate::selection::{TimelineSelection, next_clip};
use crate::timecode::{copy_frames, nominal_fps};

/// How a transition is added without being told: one second, centered on the cut.
pub fn default_spec(kind: TransitionKind, rate: FrameRate) -> TransitionSpec {
    TransitionSpec::new(kind, rate.time_of_frame(nominal_fps(rate)))
}

/// `Cross-dissolve`, `Dip to black`...
pub fn kind_name(kind: &TransitionKind) -> &'static str {
    match kind {
        TransitionKind::CrossDissolve => "Cross-dissolve",
        TransitionKind::DipToBlack => "Dip to black",
        TransitionKind::DipToWhite => "Dip to white",
        _ => "Transition",
    }
}

/// The playhead's cut counts as near within this many seconds.
const NEAR_SECS: i64 = 1;

/// The cuts a transition command means, by the clip before each: the selected transition's or
/// edit point's cut, else every cut between adjacent selected clips, else the cut nearest the
/// playhead on the focus track within a second. With linked selection, a cut whose linked cut
/// is named already (its sound's) is left out, as the edit follows links itself.
pub fn target_cuts(
    seq: &Sequence,
    selection: &TimelineSelection,
    focus: Option<TrackId>,
    playhead: Time,
    linked: bool,
) -> Vec<ClipId> {
    if let Some(tr) = selection.transition().and_then(|id| seq.transition(id)) {
        return vec![tr.from];
    }
    if selection.edit_point().is_some() {
        return selection.cut(seq).into_iter().collect();
    }
    let mut cuts: Vec<ClipId> = Vec::new();
    let mut covered: Vec<ClipId> = Vec::new();
    for track in seq.tracks() {
        for pair in track.clips().windows(2) {
            if selection.contains_clip(pair[0].id)
                && selection.contains_clip(pair[1].id)
                && pair[0].timeline_end() == pair[1].timeline_start
                && !covered.contains(&pair[0].id)
            {
                cuts.push(pair[0].id);
                if linked {
                    let cut = (pair[0].id, pair[1].id);
                    covered.extend(cut_group(seq, cut, true).iter().map(|c| c.0));
                }
            }
        }
    }
    if !cuts.is_empty() {
        return cuts;
    }
    nearest_cut(seq, focus, playhead)
        .filter(|(_, away)| *away <= Time::from_secs_int(NEAR_SECS))
        .map(|(clip, _)| clip)
        .into_iter()
        .collect()
}

/// The cuts adding a transition means: those of [`target_cuts`], but the cut the playhead
/// stands on goes before the selected transition's own. A transition is selected when it is
/// added, and the next cut is one key away.
pub fn cuts_to_join(
    seq: &Sequence,
    selection: &TimelineSelection,
    focus: Option<TrackId>,
    playhead: Time,
    linked: bool,
) -> Vec<ClipId> {
    let selected = selection.transition().and_then(|id| seq.transition(id));
    if let Some(own) = selected.and_then(|tr| seq.clip(tr.from))
        && let Some((cut, away)) = nearest_cut(seq, focus, playhead)
        && away < seq.frame_rate().time_of_frame(1)
        && seq.clip(cut).map(Clip::timeline_end) != Some(own.timeline_end())
    {
        return vec![cut];
    }
    target_cuts(seq, selection, focus, playhead, linked)
}

/// The cut nearest `at` on track `track` (the clip before it), and how far away it is. Of two
/// as near, the earlier.
pub fn nearest_cut(seq: &Sequence, track: Option<TrackId>, at: Time) -> Option<(ClipId, Time)> {
    let track = seq.track(track?)?;
    track
        .clips()
        .windows(2)
        .filter(|pair| pair[0].timeline_end() == pair[1].timeline_start)
        .map(|pair| {
            let cut = pair[1].timeline_start;
            let away = if cut > at { cut - at } else { at - cut };
            (pair[0].id, away)
        })
        .min_by_key(|(_, away)| *away)
}

/// `cut` (its outgoing and its incoming clip) and, with `linked`, the cuts on other tracks
/// between clips linked to the two: where the model adds the same transition.
fn cut_group(seq: &Sequence, cut: (ClipId, ClipId), linked: bool) -> Vec<(ClipId, ClipId)> {
    let mut group = vec![cut];
    let link = |id| seq.clip(id).and_then(|c| c.link);
    if let (true, Some(a), Some(b)) = (linked, link(cut.0), link(cut.1)) {
        for track in seq.tracks() {
            group.extend(
                track
                    .clips()
                    .windows(2)
                    .filter(|p| {
                        p[0].link == Some(a)
                            && p[1].link == Some(b)
                            && p[0].id != cut.0
                            && p[0].timeline_end() == p[1].timeline_start
                    })
                    .map(|p| (p[0].id, p[1].id)),
            );
        }
    }
    group
}

/// Timeline time `clip` could still play before its in point (`Edge::In`) or after its out
/// point; `None` when nothing limits it (a generator, media of unknown length).
pub fn spare_frames(project: &Project, clip: &Clip, edge: Edge) -> Option<Time> {
    if clip.is_generator() {
        return None;
    }
    let source = match edge {
        Edge::In => clip.source_in,
        Edge::Out => project.media_ref(clip.media)?.duration? - clip.source_out(),
    };
    Some(Time::from_seconds(
        source.max(Time::ZERO).seconds() / clip.speed,
    ))
}

/// Why a transition can't reach further on one side of a cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Short {
    /// The clip has no more source frames beyond this edge.
    Frames(Edge),
    /// The clip itself is too short, or its other transition takes the rest of it.
    Length,
}

/// How far a transition may reach on one side of a cut, and the clip that ends it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Room {
    /// `None`: as far as you like.
    time: Option<Time>,
    clip: ClipId,
    short: Short,
}

impl Room {
    fn tighter(self, other: Room) -> Room {
        match (self.time, other.time) {
            (Some(a), Some(b)) if b < a => other,
            (None, Some(_)) => other,
            _ => self,
        }
    }

    fn holds(&self, part: Time) -> bool {
        self.time.is_none_or(|t| part <= t)
    }

    /// Whole frames of room, at most `cap`.
    fn frames(&self, rate: FrameRate, cap: i64) -> i64 {
        self.time
            .map_or(cap, |t| rate.frame_at(t, Rounding::Down).clamp(0, cap))
    }
}

/// Time each clip gives to transitions a batch has chosen so far, at its start and its end.
type Taken = HashMap<ClipId, (Time, Time)>;

/// The room before and after the cuts of `group`: a transition on all of them reaches no
/// further than the tightest allows.
fn rooms(
    project: &Project,
    seq: &Sequence,
    group: &[(ClipId, ClipId)],
    taken: &Taken,
) -> [Room; 2] {
    let mut out: Option<[Room; 2]> = None;
    for &(from, to) in group {
        let (Some(track), Some(a), Some(b)) = (seq.track_of(from), seq.clip(from), seq.clip(to))
        else {
            continue;
        };
        // What the clips' other transitions already cover.
        let head = track
            .transition_to(from)
            .map_or(Time::ZERO, |tr| tr.around_cut().1)
            .max(taken.get(&from).map_or(Time::ZERO, |t| t.0));
        let tail = track
            .transition_from(to)
            .map_or(Time::ZERO, |tr| tr.around_cut().0)
            .max(taken.get(&to).map_or(Time::ZERO, |t| t.1));
        let length = |clip: &Clip, used: Time| Room {
            time: Some((clip.duration - used).max(Time::ZERO)),
            clip: clip.id,
            short: Short::Length,
        };
        let spare = |clip: &Clip, edge| Room {
            time: spare_frames(project, clip, edge),
            clip: clip.id,
            short: Short::Frames(edge),
        };
        let here = [
            spare(b, Edge::In).tighter(length(a, head)),
            spare(a, Edge::Out).tighter(length(b, tail)),
        ];
        out = Some(match out {
            None => here,
            Some(r) => [r[0].tighter(here[0]), r[1].tighter(here[1])],
        });
    }
    out.unwrap_or_else(|| {
        let none = Room {
            time: Some(Time::ZERO),
            clip: ClipId(0),
            short: Short::Length,
        };
        [none, none]
    })
}

/// What became of the wanted transition.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fitted {
    spec: TransitionSpec,
    /// Shorter than asked, because of this side.
    shortened: Option<Room>,
    /// Not centered as asked, because this side has no room at all.
    one_side: Option<Room>,
}

/// The longest transition like `want` that `rooms` allow, no longer than `want`. `free` lets a
/// centered one move to the side of the cut that has room when the other has none. `Err` is
/// the side that stops even a frame.
fn fit(
    want: &TransitionSpec,
    [before, after]: [Room; 2],
    rate: FrameRate,
    free: bool,
) -> Result<Fitted, Room> {
    let frames = rate.frame_at(want.duration, Rounding::Up).max(1);
    let whole = |spec: TransitionSpec| Fitted {
        spec,
        shortened: None,
        one_side: None,
    };
    let lasting = |n: i64| TransitionSpec {
        duration: rate.time_of_frame(n),
        ..want.clone()
    };
    // The side that gives less room, and as many frames as fit with it.
    let (n, tight) = match want.alignment {
        Alignment::Center => {
            let half = Time::from_seconds(want.duration.seconds() / fc_core::Rational::from_int(2));
            if before.holds(half) && after.holds(want.duration - half) {
                return Ok(whole(want.clone()));
            }
            let tight = before.tighter(after);
            (2 * tight.frames(rate, frames / 2), tight)
        }
        Alignment::StartAtCut if after.holds(want.duration) => return Ok(whole(want.clone())),
        Alignment::EndAtCut if before.holds(want.duration) => return Ok(whole(want.clone())),
        Alignment::StartAtCut => (after.frames(rate, frames), after),
        Alignment::EndAtCut => (before.frames(rate, frames), before),
    };
    if n > 0 {
        return Ok(Fitted {
            shortened: Some(tight),
            ..whole(lasting(n))
        });
    }
    if !free || want.alignment != Alignment::Center {
        return Err(tight);
    }
    // Only one side has frames: put the whole transition there.
    let (alignment, room, none) = if after.frames(rate, 1) > 0 {
        (Alignment::StartAtCut, after, before)
    } else {
        (Alignment::EndAtCut, before, after)
    };
    let one = fit(
        &want.clone().with_alignment(alignment),
        [before, after],
        rate,
        false,
    )
    .map_err(|_| room)?;
    Ok(Fitted {
        one_side: Some(none),
        ..one
    })
}

/// Why `room` ends where it does, naming its clip.
fn room_reason(room: &Room, names: &ErrorNames, rate: FrameRate) -> String {
    let clip = names.clip_or(room.clip, "The clip");
    let left = room.frames(rate, i64::MAX);
    match (room.short, left) {
        (Short::Frames(edge), 0) => format!("{clip} has no spare frames {}", side_of(edge)),
        (Short::Frames(edge), n) => format!(
            "{clip} has only {} of spare frames {}",
            copy_frames(n, rate),
            side_of(edge)
        ),
        (Short::Length, _) => format!("{clip} is too short for more"),
    }
}

/// `before its in point`, `after its out point`.
pub fn side_of(edge: Edge) -> &'static str {
    match edge {
        Edge::In => "before its in point",
        Edge::Out => "after its out point",
    }
}

impl Fitted {
    /// What the status bar says about a transition that is not as asked.
    fn notice(&self, names: &ErrorNames, rate: FrameRate) -> Option<String> {
        let name = kind_name(&self.spec.kind);
        let to = || copy_frames(rate.frame_at(self.spec.duration, Rounding::Nearest), rate);
        let side = match self.spec.alignment {
            Alignment::EndAtCut => "ends at the cut",
            _ => "starts at the cut",
        };
        match (&self.one_side, &self.shortened) {
            (None, None) => None,
            (None, Some(room)) => Some(format!(
                "{name} shortened to {}: {}.",
                to(),
                room_reason(room, names, rate)
            )),
            (Some(none), None) => Some(format!(
                "{name} {side}: {}.",
                room_reason(none, names, rate)
            )),
            (Some(none), Some(room)) => Some(format!(
                "{name} {side}, shortened to {}: {}, and {}.",
                to(),
                room_reason(none, names, rate),
                room_reason(room, names, rate)
            )),
        }
    }
}

/// What a transition command does: one edit, and what to say about it once applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub edit: Edit,
    pub notice: Option<String>,
    /// The cuts it puts something on, by the clip before each.
    pub cuts: Vec<ClipId>,
    /// The cuts that have no room for one.
    pub left_out: Vec<ClipId>,
}

/// Why a transition command does nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// There is no cut to put it on.
    NoCut,
    /// The cut has such a transition already.
    Exists(TransitionId),
    /// The clips have no spare frames there: the reason, and the cuts to mark.
    NoFrames { text: String, cuts: Vec<ClipId> },
}

impl Refusal {
    /// The words for it.
    pub fn text(&self) -> &str {
        match self {
            Refusal::NoCut => "Select a cut or put the playhead near one to add a transition.",
            Refusal::Exists(_) => "That cut already has a transition.",
            Refusal::NoFrames { text, .. } => text,
        }
    }
}

/// What adding a `kind` transition to `cuts` does: as long as [`default_spec`] where it fits,
/// else as the clips' spare frames allow. A single cut that has another kind of transition
/// gets this kind instead.
pub fn plan_add(
    names: &ErrorNames,
    cuts: &[ClipId],
    kind: &TransitionKind,
    with_linked: bool,
) -> Result<Plan, Refusal> {
    let Some(seq) = names.project.sequence(names.seq) else {
        return Err(Refusal::NoCut);
    };
    let rate = seq.frame_rate();
    if let &[clip] = cuts
        && let Some(tr) = seq.track_of(clip).and_then(|t| t.transition_from(clip))
    {
        if tr.kind == *kind {
            return Err(Refusal::Exists(tr.id));
        }
        return Ok(Plan {
            edit: Edit::SetTransition {
                transition: tr.id,
                spec: TransitionSpec {
                    kind: kind.clone(),
                    ..tr.spec()
                },
                with_linked,
            },
            notice: None,
            cuts: vec![clip],
            left_out: Vec::new(),
        });
    }
    let want = default_spec(kind.clone(), rate);
    let mut taken = Taken::new();
    let (mut edits, mut added, mut notices) = (Vec::new(), Vec::new(), Vec::new());
    let mut short = Vec::new();
    let mut existing = None;
    for &from in cuts {
        let Some(to) = next_clip(seq, from).map(|c| c.id) else {
            continue;
        };
        if let Some(tr) = seq.track_of(from).and_then(|t| t.transition_from(from)) {
            existing = Some(tr.id);
            continue;
        }
        let group = cut_group(seq, (from, to), with_linked);
        let locked = group
            .iter()
            .any(|(a, _)| seq.track_of(*a).is_some_and(|t| t.flags().locked));
        let fitted = match fit(&want, rooms(names.project, seq, &group, &taken), rate, true) {
            Ok(f) => f,
            // The model refuses it by name, whatever would fit.
            Err(_) if locked => Fitted {
                spec: want.clone(),
                shortened: None,
                one_side: None,
            },
            Err(_) => {
                short.push(from);
                continue;
            }
        };
        let (before, after) = parts(&fitted.spec);
        for (a, b) in group {
            taken.entry(a).or_default().1 = before;
            taken.entry(b).or_default().0 = after;
        }
        notices.extend(fitted.notice(names, rate));
        added.push(from);
        edits.push(Edit::AddTransition {
            clip: from,
            transition: fitted.spec,
            with_linked,
        });
    }
    let changed = notices.len();
    let notice = match (cuts.len(), short.len()) {
        (0 | 1, _) => notices.pop(),
        (_, 0) if changed == 0 => None,
        (_, left) => Some(several_notice(added.len(), changed, left)),
    };
    let edit = match edits.len() {
        0 if !short.is_empty() => {
            return Err(Refusal::NoFrames {
                text: refused_text(names, seq, &short),
                cuts: short,
            });
        }
        0 => return Err(existing.map_or(Refusal::NoCut, Refusal::Exists)),
        1 => edits.remove(0),
        _ => Edit::Batch { edits },
    };
    Ok(Plan {
        edit,
        notice,
        cuts: added,
        left_out: short,
    })
}

/// Timeline time a transition covers before and after its cut.
pub fn parts(spec: &TransitionSpec) -> (Time, Time) {
    match spec.alignment {
        Alignment::Center => {
            let half = Time::from_seconds(spec.duration.seconds() / fc_core::Rational::from_int(2));
            (half, spec.duration - half)
        }
        Alignment::StartAtCut => (Time::ZERO, spec.duration),
        Alignment::EndAtCut => (spec.duration, Time::ZERO),
    }
}

fn refused_text(names: &ErrorNames, seq: &Sequence, cuts: &[ClipId]) -> String {
    let whole = |id: ClipId, edge| {
        seq.clip(id).is_some_and(|c| {
            spare_frames(names.project, c, edge)
                .is_some_and(|t| seq.frame_rate().frame_at(t, Rounding::Down) == 0)
        })
    };
    match cuts {
        &[from]
            if !(whole(from, Edge::Out)
                && next_clip(seq, from).is_some_and(|to| whole(to.id, Edge::In))) =>
        {
            // The clips have frames; their other transitions leave no room for them.
            "Can't add a transition here: the clips are too short for another one.".to_string()
        }
        [_] => "Can't add a transition here: both clips are used to their first and last frame. \
                Trim either one to leave spare frames."
            .to_string(),
        _ => "Can't add transitions here: the clips are used to their first and last frame. Trim \
              them to leave spare frames."
            .to_string(),
    }
}

/// What adding transitions to several cuts at once came to.
fn several_notice(added: usize, changed: usize, left_out: usize) -> String {
    let transitions = |n: usize| match n {
        1 => "1 transition".to_string(),
        n => format!("{n} transitions"),
    };
    let mut text = format!("Added {}", transitions(added));
    if changed > 0 {
        text.push_str(&format!(
            ", {changed} of them shorter or beside the cut where spare frames run out"
        ));
    }
    match left_out {
        0 => text.push('.'),
        1 => text.push_str("; 1 cut has no spare frames."),
        n => text.push_str(&format!("; {n} cuts have no spare frames.")),
    }
    text
}

/// What changing transition `id` to `want` does: as asked, or as long as its clips' spare
/// frames allow, which the notice says.
pub fn plan_change(
    names: &ErrorNames,
    id: TransitionId,
    want: TransitionSpec,
    with_linked: bool,
) -> Result<Plan, Refusal> {
    let Some((seq, tr)) = names
        .project
        .sequence(names.seq)
        .and_then(|s| Some((s, s.transition(id)?)))
    else {
        return Err(Refusal::NoCut);
    };
    let rate = seq.frame_rate();
    // Only linked cuts that have a transition of their own change along.
    let group: Vec<_> = cut_group(seq, (tr.from, tr.to), with_linked)
        .into_iter()
        .filter(|(a, _)| {
            seq.track_of(*a)
                .is_some_and(|t| t.transition_from(*a).is_some())
        })
        .collect();
    // A transition that keeps its reach stays, whatever the media says now.
    let shorter = parts(&want).0 <= tr.around_cut().0 && parts(&want).1 <= tr.around_cut().1;
    let (spec, notice) = if shorter {
        (want, None)
    } else {
        match fit(
            &want,
            rooms(names.project, seq, &group, &Taken::new()),
            rate,
            false,
        ) {
            Ok(fitted) => {
                let notice = fitted.notice(names, rate);
                (fitted.spec, notice)
            }
            Err(room) => {
                let place = match want.alignment {
                    Alignment::Center => "center it on the cut",
                    Alignment::StartAtCut => "start it at the cut",
                    Alignment::EndAtCut => "end it at the cut",
                };
                return Err(Refusal::NoFrames {
                    text: format!("Can't {place}: {}.", room_reason(&room, names, rate)),
                    cuts: vec![tr.from],
                });
            }
        }
    };
    Ok(Plan {
        edit: Edit::SetTransition {
            transition: id,
            spec,
            with_linked,
        },
        notice,
        cuts: vec![tr.from],
        left_out: Vec::new(),
    })
}

/// Whether `edit` names the transitions it removes, or their whole track: nothing to explain.
fn removes_by_name(edit: &Edit) -> bool {
    match edit {
        Edit::RemoveTransition { .. } | Edit::RemoveTrack { .. } => true,
        Edit::Batch { edits } => edits.iter().all(removes_by_name),
        _ => false,
    }
}

/// What the status bar says when `edit` took transitions with it that it didn't name.
pub fn removed_notice(edit: &Edit, created: &Created) -> Option<String> {
    if removes_by_name(edit) {
        return None;
    }
    let removed = removed_text(created)?;
    Some(format!("{}: {removed}.", edit.label()))
}

/// The transitions an edit took along, for a message about the edit; `None` if there are none.
pub fn removed_text(created: &Created) -> Option<String> {
    let n = match created.removed_transitions.len() {
        0 => return None,
        1 => "1 transition".to_string(),
        n => format!("{n} transitions"),
    };
    Some(format!("removed {n} whose clips no longer meet"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::EditSide;
    use fc_core::Rational;
    use fc_timeline::{EditError, NewClip, TrackFlags, TrackKind};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn frames(n: i64) -> Time {
        RATE.time_of_frame(n)
    }

    /// Clips one after another on V1 with linked sound on A1: (media length, source in, length)
    /// in frames, named A, B, C...
    fn project(clips: &[(i64, i64, i64)]) -> Project {
        let mut p = Project::new();
        let seq = p.add_sequence("S", RATE);
        let mut tracks = Vec::new();
        for kind in [TrackKind::Video, TrackKind::Audio] {
            let made = p.apply(seq, Edit::AddTrack { kind, index: None }).unwrap();
            tracks.extend(made.track);
        }
        for (i, &(length, source_in, len)) in clips.iter().enumerate() {
            let name = char::from(b'A' + i as u8);
            let media = p.add_media(format!("{name}.mov"));
            p.media_mut(media).unwrap().duration = Some(frames(length));
            p.apply(
                seq,
                Edit::Append {
                    tracks: tracks.clone(),
                    clip: NewClip::new(media, frames(source_in), frames(len)),
                },
            )
            .unwrap();
        }
        p
    }

    fn names(p: &Project) -> ErrorNames<'_> {
        ErrorNames {
            project: p,
            seq: 0,
            media: &[],
            linked_keys: "Ctrl+Shift+L",
        }
    }

    fn clips(p: &Project, kind: TrackKind) -> Vec<ClipId> {
        let seq = p.sequence(0).unwrap();
        let track = seq.tracks_of(kind).next().unwrap();
        track.clips().iter().map(|c| c.id).collect()
    }

    fn dissolve(p: &Project) -> Result<Plan, Refusal> {
        let cut = clips(p, TrackKind::Video)[0];
        plan_add(&names(p), &[cut], &TransitionKind::CrossDissolve, true)
    }

    /// Applies the plan; returns the new transition's frames and alignment, and the notice.
    fn added(p: &mut Project) -> (i64, Alignment, Option<String>) {
        let plan = dissolve(p).unwrap();
        let made = p.apply(0, plan.edit).expect("a planned edit applies");
        let seq = p.sequence(0).unwrap();
        assert_eq!(made.transitions.len(), 2, "the linked sound crossfades too");
        let specs: Vec<_> = made
            .transitions
            .iter()
            .map(|id| seq.transition(*id).unwrap().spec())
            .collect();
        assert_eq!(specs[0], specs[1]);
        let n = RATE.frame_at(specs[0].duration, Rounding::Nearest);
        assert_eq!(specs[0].duration, frames(n), "whole frames");
        (n, specs[0].alignment, plan.notice)
    }

    /// What Ctrl+T does as the clips have fewer and fewer spare frames, and what it says.
    #[test]
    fn short_clips_get_what_fits_and_say_so() {
        // Plenty on both sides: a second across the cut, nothing to say.
        let mut p = project(&[(200, 0, 100), (200, 50, 100)]);
        assert_eq!(added(&mut p), (24, Alignment::Center, None));

        // Five frames before B: ten in all.
        let mut p = project(&[(200, 0, 100), (200, 5, 100)]);
        let (n, side, says) = added(&mut p);
        assert_eq!((n, side), (10, Alignment::Center));
        assert_eq!(
            says.as_deref(),
            Some(
                "Cross-dissolve shortened to 0:10: B has only 0:05 of spare frames before its \
                 in point."
            )
        );
        let mut p = project(&[(103, 0, 100), (200, 5, 100)]);
        let (n, side, says) = added(&mut p);
        assert_eq!((n, side), (6, Alignment::Center));
        assert_eq!(
            says.as_deref(),
            Some(
                "Cross-dissolve shortened to 0:06: A has only 0:03 of spare frames after its \
                 out point."
            )
        );

        // B starts on its first frame: A plays on over it.
        let mut p = project(&[(200, 0, 100), (200, 0, 100)]);
        let (n, side, says) = added(&mut p);
        assert_eq!((n, side), (24, Alignment::StartAtCut));
        assert_eq!(
            says.as_deref(),
            Some("Cross-dissolve starts at the cut: B has no spare frames before its in point.")
        );
        // A ends on its last frame: B starts early.
        let mut p = project(&[(100, 0, 100), (200, 50, 100)]);
        let (n, side, says) = added(&mut p);
        assert_eq!((n, side), (24, Alignment::EndAtCut));
        assert_eq!(
            says.as_deref(),
            Some("Cross-dissolve ends at the cut: A has no spare frames after its out point.")
        );
        // One side, and not enough there either.
        let mut p = project(&[(100, 0, 100), (200, 8, 100)]);
        let (n, side, says) = added(&mut p);
        assert_eq!((n, side), (8, Alignment::EndAtCut));
        assert_eq!(
            says.as_deref(),
            Some(
                "Cross-dissolve ends at the cut, shortened to 0:08: A has no spare frames after \
                 its out point, and B has only 0:08 of spare frames before its in point."
            )
        );

        // Nothing on either side: refused, and the cut is marked.
        let p = project(&[(100, 0, 100), (100, 0, 100)]);
        let cut = clips(&p, TrackKind::Video)[0];
        let refused = dissolve(&p).unwrap_err();
        assert_eq!(
            refused,
            Refusal::NoFrames {
                text: "Can't add a transition here: both clips are used to their first and last \
                       frame. Trim either one to leave spare frames."
                    .into(),
                cuts: vec![cut],
            }
        );
    }

    /// The room worked out here is the model's own rule: at every length and position, a
    /// transition this says fits is accepted and one it says doesn't is refused.
    #[test]
    fn what_fits_is_what_the_model_accepts() {
        for speed in [Rational::ONE, Rational::new(3, 2), Rational::new(2, 3)] {
            for (spare_out, spare_in) in [(0, 0), (1, 0), (0, 7), (3, 9), (12, 11), (40, 40)] {
                // A short middle clip that already gives its end to another transition.
                let mut p = project(&[
                    (100 + spare_out, 0, 100),
                    (200, spare_in, 20),
                    (200, 50, 100),
                ]);
                let v = clips(&p, TrackKind::Video);
                p.apply(
                    0,
                    Edit::SetSpeed {
                        clip: v[1],
                        speed,
                        ripple: true,
                        with_linked: true,
                    },
                )
                .unwrap();
                p.apply(
                    0,
                    Edit::AddTransition {
                        clip: v[1],
                        transition: TransitionSpec::cross_dissolve(frames(10)),
                        with_linked: true,
                    },
                )
                .unwrap();
                let seq = p.sequence(0).unwrap();
                let group = cut_group(seq, (v[0], v[1]), true);
                assert_eq!(group.len(), 2);
                let [before, after] = rooms(&p, seq, &group, &Taken::new());
                for n in 1..60 {
                    for alignment in [
                        Alignment::Center,
                        Alignment::StartAtCut,
                        Alignment::EndAtCut,
                    ] {
                        let spec =
                            TransitionSpec::cross_dissolve(frames(n)).with_alignment(alignment);
                        let (b, a) = parts(&spec);
                        let model = p.preview(
                            0,
                            &Edit::AddTransition {
                                clip: v[0],
                                transition: spec,
                                with_linked: true,
                            },
                        );
                        assert_eq!(
                            before.holds(b) && after.holds(a),
                            model.is_ok(),
                            "{n} frames {alignment:?}, spare {spare_out}/{spare_in} at {speed}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn commands_find_their_cut() {
        let p = project(&[(300, 50, 100), (300, 50, 100), (300, 50, 100)]);
        let seq = p.sequence(0).unwrap();
        let (v, a) = (clips(&p, TrackKind::Video), clips(&p, TrackKind::Audio));
        let v1 = seq.tracks_of(TrackKind::Video).next().map(|t| t.id());
        let a1 = seq.tracks_of(TrackKind::Audio).next().map(|t| t.id());
        let at = |selection: &TimelineSelection, frame: i64| {
            target_cuts(seq, selection, v1, frames(frame), true)
        };
        // The selected edit point, whatever side of it.
        for (clip, side) in [
            (v[1], EditSide::Both),
            (v[1], EditSide::Out),
            (v[2], EditSide::In),
        ] {
            let point = TimelineSelection::EditPoint { clip, side };
            assert_eq!(at(&point, 0), [v[1]], "{side:?}");
        }
        // The end of the last clip is no cut, and the playhead doesn't stand in for it.
        let end = TimelineSelection::EditPoint {
            clip: v[2],
            side: EditSide::Out,
        };
        assert!(at(&end, 100).is_empty());
        // Every cut between selected clips; their sound follows by its link.
        let all: Vec<ClipId> = v.iter().chain(&a).copied().collect();
        let all = TimelineSelection::Clips(all);
        assert_eq!(at(&all, 0), [v[0], v[1]]);
        assert_eq!(
            target_cuts(seq, &all, v1, Time::ZERO, false),
            [v[0], v[1], a[0], a[1]],
            "without links each track for itself"
        );
        // One clip has no cut between: the one near the playhead.
        let one = TimelineSelection::Clips(vec![v[0]]);
        assert_eq!(at(&one, 90), [v[0]]);
        assert_eq!(at(&TimelineSelection::None, 124), [v[0]], "a second away");
        assert!(at(&TimelineSelection::None, 125).is_empty());
        assert_eq!(at(&TimelineSelection::None, 177), [v[1]]);
        assert_eq!(
            target_cuts(seq, &TimelineSelection::None, a1, frames(100), true),
            [a[0]],
            "on the focus track"
        );
        assert!(target_cuts(seq, &TimelineSelection::None, None, frames(100), true).is_empty());
    }

    /// Several cuts at once are one edit. Each gets what fits it, the clip between two takes
    /// both, and the notice sums them up.
    #[test]
    fn several_cuts_are_one_edit() {
        let p = project(&[(300, 50, 100), (300, 50, 30), (300, 50, 100)]);
        let v = clips(&p, TrackKind::Video);
        let kind = TransitionKind::CrossDissolve;
        let plan = plan_add(&names(&p), &v[..2], &kind, true).unwrap();
        assert!(matches!(&plan.edit, Edit::Batch { edits } if edits.len() == 2));
        assert_eq!(plan.edit.label(), "Add transition");
        assert_eq!(plan.notice, None);
        assert_eq!(p.preview(0, &plan.edit).unwrap().1.transitions.len(), 4);

        // Twenty frames between the cuts hold only one whole half second and a part.
        let p = project(&[(300, 50, 100), (300, 50, 20), (300, 50, 100), (100, 0, 100)]);
        let v = clips(&p, TrackKind::Video);
        let plan = plan_add(&names(&p), &v[..3], &kind, true).unwrap();
        assert!(p.preview(0, &plan.edit).is_ok());
        assert_eq!(
            plan.notice.as_deref(),
            Some(
                "Added 3 transitions, 2 of them shorter or beside the cut where spare frames \
                 run out."
            )
        );
        let p = project(&[(300, 50, 100), (100, 0, 100), (100, 0, 100)]);
        let v = clips(&p, TrackKind::Video);
        let plan = plan_add(&names(&p), &v[..2], &kind, true).unwrap();
        assert_eq!((&plan.cuts[..], &plan.left_out[..]), (&v[..1], &v[1..2]));
        assert_eq!(
            plan.notice.as_deref(),
            Some(
                "Added 1 transition, 1 of them shorter or beside the cut where spare frames run \
                 out; 1 cut has no spare frames."
            )
        );
    }

    /// A locked sound track stops the transition of the picture it is linked to, and the
    /// message says why, also when nothing would fit anyway.
    #[test]
    fn a_locked_linked_track_says_so() {
        for media in [200, 100] {
            let mut p = project(&[(media, 0, 100), (media, 0, 100)]);
            let a1 = p.sequence(0).unwrap().tracks_of(TrackKind::Audio).next();
            let track = a1.unwrap().id();
            let flags = TrackFlags {
                locked: true,
                ..TrackFlags::default()
            };
            p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
            let plan = dissolve(&p).unwrap();
            let e = p.preview(0, &plan.edit).unwrap_err();
            assert_eq!(e, EditError::TrackLocked(track));
            assert_eq!(
                crate::edit_errors::edit_error_text(&plan.edit, &e, &names(&p)),
                "A1 is locked, so the linked sound can't follow. Unlock A1, or turn off linked \
                 selection (Ctrl+Shift+L)."
            );
        }
    }

    /// On a cut that has a transition, the same kind selects it and another kind replaces it,
    /// keeping its length and place.
    #[test]
    fn a_cut_has_one_transition() {
        let mut p = project(&[(200, 0, 100), (200, 5, 100)]);
        added(&mut p);
        let cut = clips(&p, TrackKind::Video)[0];
        let seq = p.sequence(0).unwrap();
        let id = seq.track_of(cut).unwrap().transition_from(cut).unwrap().id;
        assert_eq!(dissolve(&p), Err(Refusal::Exists(id)));
        let dip = plan_add(&names(&p), &[cut], &TransitionKind::DipToBlack, true).unwrap();
        p.apply(0, dip.edit).unwrap();
        let seq = p.sequence(0).unwrap();
        for track in seq.tracks() {
            assert_eq!(
                track.transitions()[0].spec(),
                TransitionSpec::new(TransitionKind::DipToBlack, frames(10))
            );
        }
        assert_eq!(
            target_cuts(
                seq,
                &TimelineSelection::Transition(id),
                None,
                Time::ZERO,
                true
            ),
            [cut]
        );
    }

    /// Adding one transition after the other: the first stays selected, and the playhead goes
    /// to the next cut.
    #[test]
    fn the_next_transition_goes_to_the_cut_under_the_playhead() {
        let mut p = project(&[(300, 50, 100), (300, 50, 100), (300, 50, 100)]);
        added(&mut p);
        let (v, a) = (clips(&p, TrackKind::Video), clips(&p, TrackKind::Audio));
        let seq = p.sequence(0).unwrap();
        let v1 = seq.track_of(v[0]).map(|t| t.id());
        let a1 = seq.track_of(a[0]).map(|t| t.id());
        let id = seq
            .track_of(v[0])
            .unwrap()
            .transition_from(v[0])
            .unwrap()
            .id;
        let selected = TimelineSelection::Transition(id);
        let at = |track, frame| cuts_to_join(seq, &selected, track, frames(frame), true);
        assert_eq!(at(v1, 200), [v[1]]);
        // Its own cut, also seen from the sound's track, and anywhere that is no cut.
        assert_eq!(at(v1, 100), [v[0]]);
        assert_eq!(at(a1, 100), [v[0]]);
        assert_eq!(at(v1, 190), [v[0]]);
        // Without one selected, as for the other commands.
        assert_eq!(
            cuts_to_join(seq, &TimelineSelection::None, v1, frames(190), true),
            [v[1]]
        );
    }

    /// Another position or length keeps the length where it fits, else says how long it got.
    #[test]
    fn changing_a_transition_shortens_it_when_it_must() {
        let mut p = project(&[(200, 0, 100), (200, 14, 100)]);
        added(&mut p);
        let cut = clips(&p, TrackKind::Video)[0];
        let seq = p.sequence(0).unwrap();
        let tr = seq.track_of(cut).unwrap().transition_from(cut).unwrap();
        let (id, spec) = (tr.id, tr.spec());
        let change = |want: TransitionSpec| plan_change(&names(&p), id, want, true);
        let as_changed = |plan: &Plan| match &plan.edit {
            Edit::SetTransition { spec, .. } => (
                RATE.frame_at(spec.duration, Rounding::Nearest),
                spec.alignment,
            ),
            other => panic!("{other:?}"),
        };
        let starts = change(spec.clone().with_alignment(Alignment::StartAtCut)).unwrap();
        assert_eq!(as_changed(&starts), (24, Alignment::StartAtCut));
        assert_eq!(starts.notice, None);
        let ends = change(spec.clone().with_alignment(Alignment::EndAtCut)).unwrap();
        assert_eq!(as_changed(&ends), (14, Alignment::EndAtCut));
        assert_eq!(
            ends.notice.as_deref(),
            Some(
                "Cross-dissolve shortened to 0:14: B has only 0:14 of spare frames before its \
                 in point."
            )
        );
        assert!(p.preview(0, &ends.edit).is_ok());
        let long = TransitionSpec {
            duration: frames(60),
            ..spec.clone()
        };
        assert_eq!(
            as_changed(&change(long).unwrap()),
            (28, Alignment::Center),
            "typed too long"
        );

        // No frames at all on the side it would need: refused, with the reason.
        let mut p = project(&[(200, 0, 100), (200, 0, 100)]);
        added(&mut p);
        let cut = clips(&p, TrackKind::Video)[0];
        let seq = p.sequence(0).unwrap();
        let tr = seq.track_of(cut).unwrap().transition_from(cut).unwrap();
        let want = tr.spec().with_alignment(Alignment::EndAtCut);
        assert_eq!(
            plan_change(&names(&p), tr.id, want, true),
            Err(Refusal::NoFrames {
                text: "Can't end it at the cut: B has no spare frames before its in point.".into(),
                cuts: vec![cut],
            })
        );
    }

    #[test]
    fn removed_transitions_are_explained_unless_the_edit_named_them() {
        let removed = |n: u64| Created {
            removed_transitions: (0..n).map(TransitionId).collect(),
            ..Created::default()
        };
        let clip = fc_core::ClipId(7);
        let delete = Edit::RippleDelete {
            clip,
            with_linked: true,
        };
        assert_eq!(removed_notice(&delete, &removed(0)), None);
        assert_eq!(
            removed_notice(&delete, &removed(1)).as_deref(),
            Some("Ripple delete: removed 1 transition whose clips no longer meet.")
        );
        let both = Edit::Batch {
            edits: vec![delete.clone(), delete],
        };
        assert_eq!(
            removed_notice(&both, &removed(3)).as_deref(),
            Some("Ripple delete: removed 3 transitions whose clips no longer meet.")
        );
        let named = Edit::RemoveTransition {
            transition: TransitionId(1),
            with_linked: true,
        };
        assert_eq!(removed_notice(&named, &removed(2)), None);
        let track = Edit::RemoveTrack {
            track: fc_core::TrackId(1),
        };
        assert_eq!(removed_notice(&track, &removed(2)), None);
        let tracks = Edit::Batch { edits: vec![track] };
        assert_eq!(removed_notice(&tracks, &removed(2)), None);
    }
}
