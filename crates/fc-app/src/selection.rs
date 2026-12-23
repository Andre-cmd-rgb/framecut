//! What is selected on the timeline: clips, one transition, or one edit point.
//!
//! Edits that remove things leave the selection pointing at IDs that no longer exist;
//! [`TimelineSelection::retain_existing`] drops them after every change to the project.

use std::collections::HashSet;

use fc_core::ClipId;
use fc_timeline::{Clip, LinkGroup, Sequence, Track, TransitionId};

/// Which side of an edit point is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditSide {
    /// The out point of the clip before the edit (a trim of its end).
    Out,
    /// The in point of the clip after the edit (a trim of its start).
    In,
    /// Both sides of a cut: a roll.
    Both,
}

impl EditSide {
    /// `U` cycles a cut's sides: Both, Out, In, Both.
    fn next(self) -> EditSide {
        match self {
            EditSide::Both => EditSide::Out,
            EditSide::Out => EditSide::In,
            EditSide::In => EditSide::Both,
        }
    }
}

/// The timeline's selection.
///
/// An edit point names the edge it selects by the clip that owns it: `Out` is `clip`'s out
/// point, `In` is `clip`'s in point, and `Both` is the cut at `clip`'s out point (the clip
/// before the cut, as `Edit::Roll` and `Edit::AddTransition` name it). So a selected edge
/// always maps to `Edit::Trim { clip, edge }` without a lookup, and a free edge (no clip on the
/// other side) is simply `Out` or `In`. [`TimelineSelection::cut`] gives the outgoing clip of
/// any side.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum TimelineSelection {
    #[default]
    None,
    /// Never empty: an empty list is `None`.
    Clips(Vec<ClipId>),
    Transition(TransitionId),
    EditPoint {
        clip: ClipId,
        side: EditSide,
    },
}

impl TimelineSelection {
    /// `clips` as a selection: `None` when empty.
    pub fn clips_from(clips: Vec<ClipId>) -> TimelineSelection {
        if clips.is_empty() {
            TimelineSelection::None
        } else {
            TimelineSelection::Clips(clips)
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, TimelineSelection::None)
    }

    /// The selected clips, in the order they were selected; empty unless clips are selected.
    pub fn clips(&self) -> &[ClipId] {
        match self {
            TimelineSelection::Clips(c) => c,
            _ => &[],
        }
    }

    pub fn contains_clip(&self, id: ClipId) -> bool {
        self.clips().contains(&id)
    }

    pub fn first_clip(&self) -> Option<ClipId> {
        self.clips().first().copied()
    }

    pub fn transition(&self) -> Option<TransitionId> {
        match self {
            TimelineSelection::Transition(t) => Some(*t),
            _ => None,
        }
    }

    pub fn edit_point(&self) -> Option<(ClipId, EditSide)> {
        match self {
            TimelineSelection::EditPoint { clip, side } => Some((*clip, *side)),
            _ => None,
        }
    }

    /// Clears the selection. Returns whether anything was selected.
    pub fn clear(&mut self) -> bool {
        !std::mem::take(self).is_empty()
    }

    /// Adds `group` (a clip and, with linked selection, its partners) if `id` is not
    /// selected, else removes the group: Shift- or Ctrl-click. Anything other than clips is
    /// replaced.
    pub fn toggle_group(&mut self, id: ClipId, group: &[ClipId]) {
        let mut clips = self.clips().to_vec();
        if clips.contains(&id) {
            clips.retain(|c| !group.contains(c));
        } else {
            for &c in group {
                if !clips.contains(&c) {
                    clips.push(c);
                }
            }
        }
        *self = TimelineSelection::clips_from(clips);
    }

    /// The outgoing clip of the selected edit point's cut, if there is a cut there: the clip
    /// itself for `Out` and `Both`, the clip ending where it starts for `In`.
    pub fn cut(&self, seq: &Sequence) -> Option<ClipId> {
        let (clip, side) = self.edit_point()?;
        match side {
            EditSide::Out | EditSide::Both => next_clip(seq, clip).map(|_| clip),
            EditSide::In => previous_clip(seq, clip).map(|c| c.id),
        }
    }

    /// The selected edit point with its next side ([`EditSide::next`]). `None` for a free
    /// edge, which has one side.
    pub fn other_side(&self, seq: &Sequence) -> Option<TimelineSelection> {
        let (_, side) = self.edit_point()?;
        let before = self.cut(seq)?;
        let side = side.next();
        let clip = match side {
            EditSide::Out | EditSide::Both => before,
            EditSide::In => next_clip(seq, before)?.id,
        };
        Some(TimelineSelection::EditPoint { clip, side })
    }

    /// Drops what no longer exists in `seq`: deleted clips and transitions. A cut whose
    /// clips no longer meet becomes the out point of the clip before it. Returns whether the
    /// selection changed.
    pub fn retain_existing(&mut self, seq: &Sequence) -> bool {
        let next = match &*self {
            TimelineSelection::None => TimelineSelection::None,
            TimelineSelection::Clips(clips) => {
                let there = seq.clips_of(clips);
                TimelineSelection::clips_from(there.into_iter().map(|(_, c)| c.id).collect())
            }
            TimelineSelection::Transition(t) => {
                if seq.transition(*t).is_some() {
                    TimelineSelection::Transition(*t)
                } else {
                    TimelineSelection::None
                }
            }
            &TimelineSelection::EditPoint { clip, side } => match seq.clip(clip) {
                None => TimelineSelection::None,
                Some(_) if side == EditSide::Both && next_clip(seq, clip).is_none() => {
                    TimelineSelection::EditPoint {
                        clip,
                        side: EditSide::Out,
                    }
                }
                Some(_) => TimelineSelection::EditPoint { clip, side },
            },
        };
        let changed = next != *self;
        *self = next;
        changed
    }
}

fn track_and_index(seq: &Sequence, clip: ClipId) -> Option<(&Track, usize)> {
    let track = seq.track_of(clip)?;
    let i = track.clips().iter().position(|c| c.id == clip)?;
    Some((track, i))
}

/// The clip that starts exactly where `clip` ends on its track.
pub fn next_clip(seq: &Sequence, clip: ClipId) -> Option<&Clip> {
    let (track, i) = track_and_index(seq, clip)?;
    let c = &track.clips()[i];
    track
        .clips()
        .get(i + 1)
        .filter(|n| n.timeline_start == c.timeline_end())
}

/// The clip that ends exactly where `clip` starts on its track.
pub fn previous_clip(seq: &Sequence, clip: ClipId) -> Option<&Clip> {
    let (track, i) = track_and_index(seq, clip)?;
    let c = &track.clips()[i];
    i.checked_sub(1)
        .map(|p| &track.clips()[p])
        .filter(|p| p.timeline_end() == c.timeline_start)
}

/// `clips`, then the clips linked to them if `linked`, each once. One pass over the timeline
/// however many there are.
pub fn with_partners(seq: &Sequence, linked: bool, clips: &[ClipId]) -> Vec<ClipId> {
    let there = seq.clips_of(clips);
    let mut seen = HashSet::new();
    let mut out: Vec<ClipId> = (there.iter().map(|(_, c)| c.id))
        .filter(|id| seen.insert(*id))
        .collect();
    let groups: HashSet<LinkGroup> = there.iter().filter_map(|(_, c)| c.link).collect();
    if linked && !groups.is_empty() {
        let partners = (seq.tracks().flat_map(|t| t.clips()))
            .filter(|c| c.link.is_some_and(|g| groups.contains(&g)));
        out.extend(partners.map(|c| c.id).filter(|id| seen.insert(*id)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_timeline::{Edit, TrackKind, TransitionSpec};

    fn demo() -> fc_timeline::Project {
        crate::demo::demo().project
    }

    fn v1_clips(p: &fc_timeline::Project) -> Vec<ClipId> {
        let seq = p.sequence(0).unwrap();
        seq.tracks_of(TrackKind::Video)
            .next()
            .unwrap()
            .clips()
            .iter()
            .map(|c| c.id)
            .collect()
    }

    #[test]
    fn clips_survive_edits_and_deleted_ones_drop() {
        let mut p = demo();
        let v1 = v1_clips(&p);
        let mut sel = TimelineSelection::clips_from(vec![v1[0], v1[1]]);
        // A trim keeps both IDs.
        p.apply(
            0,
            Edit::Trim {
                clip: v1[1],
                edge: fc_timeline::Edge::Out,
                delta: -FrameRate::FPS_24.frame_duration(),
                with_linked: true,
            },
        )
        .unwrap();
        assert!(!sel.retain_existing(p.sequence(0).unwrap()));
        assert_eq!(sel.clips(), &[v1[0], v1[1]]);
        // Deleting one drops it; deleting the other leaves nothing selected.
        p.apply(
            0,
            Edit::Delete {
                clips: vec![v1[0]],
                with_linked: true,
            },
        )
        .unwrap();
        assert!(sel.retain_existing(p.sequence(0).unwrap()));
        assert_eq!(sel.clips(), &[v1[1]]);
        p.apply(
            0,
            Edit::Delete {
                clips: vec![v1[1]],
                with_linked: true,
            },
        )
        .unwrap();
        assert!(sel.retain_existing(p.sequence(0).unwrap()));
        assert_eq!(sel, TimelineSelection::None);
        assert!(sel.is_empty());
    }

    #[test]
    fn transitions_and_edit_points_follow_the_model() {
        let mut p = demo();
        let v1 = v1_clips(&p);
        let created = p
            .apply(
                0,
                Edit::AddTransition {
                    clip: v1[1],
                    transition: TransitionSpec::cross_dissolve(FrameRate::FPS_24.time_of_frame(12)),
                    with_linked: false,
                },
            )
            .unwrap();
        let tr = created.transitions[0];
        let mut sel = TimelineSelection::Transition(tr);
        assert!(!sel.retain_existing(p.sequence(0).unwrap()));
        assert_eq!(sel.transition(), Some(tr));
        p.apply(
            0,
            Edit::RemoveTransition {
                transition: tr,
                with_linked: false,
            },
        )
        .unwrap();
        assert!(sel.retain_existing(p.sequence(0).unwrap()));
        assert!(sel.is_empty());

        // The cut between the first two shots.
        let seq = p.sequence(0).unwrap();
        let mut cut = TimelineSelection::EditPoint {
            clip: v1[0],
            side: EditSide::Both,
        };
        assert_eq!(cut.cut(seq), Some(v1[0]));
        let incoming = TimelineSelection::EditPoint {
            clip: v1[1],
            side: EditSide::In,
        };
        assert_eq!(incoming.cut(seq), Some(v1[0]), "named by the outgoing clip");
        // U goes around the cut's sides, each named by the clip it belongs to.
        let out = cut.other_side(seq).unwrap();
        assert_eq!(out.edit_point(), Some((v1[0], EditSide::Out)));
        assert_eq!(out.other_side(seq), Some(incoming.clone()));
        assert_eq!(incoming.other_side(seq), Some(cut.clone()));
        // The first clip's in point is a free edge: no cut.
        let free = TimelineSelection::EditPoint {
            clip: v1[0],
            side: EditSide::In,
        };
        assert_eq!(free.cut(seq), None);
        assert_eq!(free.other_side(seq), None);

        // Deleting the incoming clip leaves the outgoing clip's out point, a free edge.
        p.apply(
            0,
            Edit::Delete {
                clips: vec![v1[1]],
                with_linked: true,
            },
        )
        .unwrap();
        assert!(cut.retain_existing(p.sequence(0).unwrap()));
        assert_eq!(cut.edit_point(), Some((v1[0], EditSide::Out)));
        // Deleting its clip drops it.
        p.apply(
            0,
            Edit::Delete {
                clips: vec![v1[0]],
                with_linked: true,
            },
        )
        .unwrap();
        assert!(cut.retain_existing(p.sequence(0).unwrap()));
        assert!(cut.is_empty());
    }

    #[test]
    fn toggling_and_sides() {
        let p = demo();
        let v1 = v1_clips(&p);
        let mut sel = TimelineSelection::None;
        sel.toggle_group(v1[0], &[v1[0]]);
        sel.toggle_group(v1[1], &[v1[1]]);
        assert_eq!(sel.clips(), &[v1[0], v1[1]]);
        sel.toggle_group(v1[0], &[v1[0]]);
        assert_eq!(sel.clips(), &[v1[1]]);
        sel.toggle_group(v1[1], &[v1[1]]);
        assert!(sel.is_empty());
        // A toggle replaces an edit point.
        let mut sel = TimelineSelection::EditPoint {
            clip: v1[0],
            side: EditSide::Out,
        };
        sel.toggle_group(v1[2], &[v1[2]]);
        assert_eq!(sel.clips(), &[v1[2]]);
        assert!(sel.clear());
        assert!(!sel.clear());

        assert_eq!(EditSide::Both.next(), EditSide::Out);
        assert_eq!(EditSide::Out.next(), EditSide::In);
        assert_eq!(EditSide::In.next(), EditSide::Both);
    }

    #[test]
    fn partners_are_found_once_and_after_what_was_named() {
        let p = demo();
        let seq = p.sequence(0).unwrap();
        let shots: Vec<ClipId> = (seq.tracks_of(TrackKind::Video).next().unwrap())
            .clips()
            .iter()
            .map(|c| c.id)
            .collect();
        let pair = seq.linked(shots[0]);
        assert_eq!(pair[0], shots[0]);
        let named = [shots[1], shots[0], pair[1], shots[1]];
        let all = with_partners(seq, true, &named);
        assert_eq!(all[..3], [shots[1], shots[0], pair[1]]);
        assert_eq!(all[3..], seq.linked(shots[1])[1..]);
        assert_eq!(with_partners(seq, false, &named), all[..3]);
        assert!(with_partners(seq, true, &[]).is_empty());
    }
}
