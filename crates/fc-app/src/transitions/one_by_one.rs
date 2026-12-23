//! [`plan_add`](super::plan_add) and [`target_cuts`](super::target_cuts) as they were when they
//! looked every clip up on its own, reading the timeline from its start each time: simple, and
//! what the ones that read it once are compared with.

use super::*;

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
