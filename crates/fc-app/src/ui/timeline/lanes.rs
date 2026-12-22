//! The sequence as the timeline's lanes draw it: worked out once per change to the project,
//! so a zoom, a scroll or a drag never formats a name or walks clips that are off screen.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use fc_core::{ClipId, FrameRate, MediaId, Time, TrackId};
use fc_timeline::{
    Alignment, Clip, Sequence, Track, TrackFlags, TrackKind, Transition, TransitionId,
};
use gpui::SharedString;

use super::chips::ChipKind;
use crate::ui::clip_decor::ClipExtras;

/// Average glyph width of the clip label font, for choosing a label that fits.
const LABEL_CHAR_W: f64 = 6.2;

/// One clip as the lanes draw it, worked out once per change to the project.
#[derive(Debug, Clone)]
pub(crate) struct LaneClip {
    pub id: ClipId,
    pub start: Time,
    pub duration: Time,
    /// Start and end in (fractional) frames, for finding the visible clips.
    pub start_f: f64,
    pub end_f: f64,
    pub media: MediaId,
    pub source_in: Time,
    pub generator: bool,
    /// What it shows besides its name and head picture.
    pub extras: ClipExtras,
    /// The name, then shorter forms for narrow clips (`A001…C075`, `C075`), with their
    /// lengths in characters.
    pub names: [SharedString; 3],
    pub name_chars: [usize; 3],
}

/// One transition as the lanes draw it: a chip over its span (see `chips.rs`).
#[derive(Debug, Clone)]
pub(crate) struct LaneTransition {
    pub id: TransitionId,
    pub kind: ChipKind,
    pub alignment: Alignment,
    pub start: Time,
    pub end: Time,
    pub cut: Time,
    /// Where a dip shows only its color; the cut for the others.
    pub turn: Time,
    /// Start and end in (fractional) frames, for finding the visible transitions.
    pub start_f: f64,
    pub end_f: f64,
    /// `1:00`.
    pub length: SharedString,
}

#[derive(Debug, Clone)]
pub(crate) struct LaneTrack {
    pub id: TrackId,
    pub kind: TrackKind,
    pub flags: TrackFlags,
    /// `V1`, `A2`: what keys and messages call the track.
    pub label: SharedString,
    /// The name the user gave it, if any.
    pub name: Option<SharedString>,
    /// Sorted by start, never overlapping.
    pub clips: Vec<LaneClip>,
    pub transitions: Vec<LaneTransition>,
}

/// The sequence as the lanes draw it, rebuilt only when the project or the media names
/// change (never for a zoom, a scroll or a playhead move).
#[derive(Debug, Default)]
pub struct LaneCache {
    pub(super) key: Option<(u64, u64, usize, u64)>,
    /// Top to bottom: the highest video track first, then A1, A2...
    pub(crate) tracks: Vec<Rc<LaneTrack>>,
    /// Where each clip is: track and index.
    pub(super) index: HashMap<ClipId, (usize, usize)>,
    pub clips: usize,
    /// Clips on V1, for the header's summary.
    pub shots: usize,
    pub duration: Time,
    /// Every clip edge, zero and the end, sorted: what the playhead snaps to.
    pub edges: Vec<Time>,
}

/// A clip's label forms and their lengths (see [`LaneClip::names`]).
type NameForms = ([SharedString; 3], [usize; 3]);

/// `name` and the shorter forms [`crate::ui::fit_name`] would pick for narrow clips.
fn name_forms(name: &str) -> NameForms {
    let full: SharedString = name.to_string().into();
    let mut forms = [full.clone(), full.clone(), full];
    if let (Some((first, _)), Some((_, last))) = (name.split_once('_'), name.rsplit_once('_'))
        && !last.is_empty()
    {
        forms[1] = format!("{first}\u{2026}{last}").into();
        forms[2] = last.to_string().into();
    }
    let chars = [
        forms[0].chars().count(),
        forms[1].chars().count(),
        forms[2].chars().count(),
    ];
    (forms, chars)
}

/// `name` in every form: what a title says is cut with an ellipsis, not shortened like a
/// camera's file name.
fn whole_name(name: &str) -> NameForms {
    let full: SharedString = name.to_string().into();
    let chars = full.chars().count();
    ([full.clone(), full.clone(), full], [chars; 3])
}

impl LaneClip {
    /// The label that fits `width` pixels: the name, else a shorter form, else the name for
    /// the label to cut with an ellipsis. `None` when there is no room for text.
    pub fn label(&self, width: f64) -> Option<SharedString> {
        let room = width - 10.0;
        if room < 2.0 * LABEL_CHAR_W {
            return None;
        }
        let fits = self
            .names
            .iter()
            .zip(self.name_chars)
            .find(|(_, n)| *n as f64 * LABEL_CHAR_W <= room)
            .map(|(name, _)| name.clone());
        Some(fits.unwrap_or_else(|| self.names[0].clone()))
    }
}

/// The items of `sorted` (by start, not overlapping; `span` gives start and end) that reach
/// into `from..to`.
fn reaching<T>(sorted: &[T], span: impl Fn(&T) -> (f64, f64), from: f64, to: f64) -> Range<usize> {
    let first = sorted.partition_point(|x| span(x).1 < from);
    let end = sorted.partition_point(|x| span(x).0 <= to);
    first..end.max(first)
}

/// The clips of `clips` (sorted, not overlapping) that reach into frames `from..to`.
pub(crate) fn visible(clips: &[LaneClip], from: f64, to: f64) -> Range<usize> {
    reaching(clips, |c| (c.start_f, c.end_f), from, to)
}

/// The transitions of one track that reach into frames `from..to`.
fn visible_transitions(all: &[LaneTransition], from: f64, to: f64) -> &[LaneTransition] {
    &all[reaching(all, |t| (t.start_f, t.end_f), from, to)]
}

/// The transitions to draw on `track` in frames `from..to`, and whether the edit under way
/// removes them. An edge being dragged shows the track as it would leave it, without those it
/// removes: they come from `before`, the track as it is.
pub(super) fn drawn_transitions<'a>(
    track: &'a LaneTrack,
    before: Option<&'a LaneTrack>,
    removing: &'a [TransitionId],
    from: f64,
    to: f64,
) -> impl Iterator<Item = (&'a LaneTransition, bool)> {
    let here = visible_transitions(&track.transitions, from, to);
    let gone = before
        .map_or(&[][..], |t| visible_transitions(&t.transitions, from, to))
        .iter()
        .filter(|t| removing.contains(&t.id) && track.transitions.iter().all(|h| h.id != t.id));
    here.iter()
        .map(|t| (t, removing.contains(&t.id)))
        .chain(gone.map(|t| (t, true)))
}

/// `track` of `seq` as its lane draws it, naming clips with `names`.
fn lane_track(seq: &Sequence, track: &Track, names: impl Fn(&Clip) -> NameForms) -> LaneTrack {
    let rate = seq.frame_rate();
    let clips = track
        .clips()
        .iter()
        .map(|c| {
            let (names, name_chars) = names(c);
            LaneClip {
                id: c.id,
                start: c.timeline_start,
                duration: c.duration,
                start_f: frames_f64(c.timeline_start, rate),
                end_f: frames_f64(c.timeline_end(), rate),
                media: c.media,
                source_in: c.source_in,
                generator: c.is_generator(),
                extras: ClipExtras::of(c, track),
                names,
                name_chars,
            }
        })
        .collect();
    // In clip order, so in time order.
    let by_clip: HashMap<ClipId, &Transition> =
        track.transitions().iter().map(|tr| (tr.from, tr)).collect();
    let mut transitions = Vec::with_capacity(by_clip.len());
    if !by_clip.is_empty() {
        transitions.extend(track.clips().iter().filter_map(|c| {
            let tr = by_clip.get(&c.id)?;
            let cut = c.timeline_end();
            let span = tr.span(cut);
            Some(LaneTransition {
                id: tr.id,
                kind: ChipKind::of(&tr.kind),
                alignment: tr.alignment,
                start_f: frames_f64(span.start, rate),
                end_f: frames_f64(span.end, rate),
                start: span.start,
                end: span.end,
                cut,
                turn: tr.turn_at(cut, rate).unwrap_or(cut),
                length: crate::timecode::copy_time(tr.duration, rate).into(),
            })
        }));
    }
    LaneTrack {
        id: track.id(),
        kind: track.kind(),
        flags: track.flags(),
        label: crate::names::track_label(seq, track.id()).into(),
        name: track
            .name()
            .filter(|n| !n.is_empty())
            .map(|n| SharedString::from(n.to_string())),
        clips,
        transitions,
    }
}

/// `time` in (fractional) frames. Display only.
fn frames_f64(time: Time, rate: FrameRate) -> f64 {
    (time.seconds() * rate.as_rational()).to_f64()
}

/// The tracks of `seq` top to bottom: the highest video track first, then A1, A2...
pub(super) fn top_to_bottom(seq: &Sequence) -> impl Iterator<Item = &Track> {
    let video: Vec<_> = seq.tracks_of(TrackKind::Video).collect();
    video
        .into_iter()
        .rev()
        .chain(seq.tracks_of(TrackKind::Audio))
}

impl LaneCache {
    /// Builds the cache for `seq`, naming clips with `name`.
    pub(crate) fn build(seq: &Sequence, name: impl Fn(&Clip) -> String) -> LaneCache {
        let mut cache = LaneCache {
            duration: seq.duration(),
            ..LaneCache::default()
        };
        let mut edges = vec![Time::ZERO, seq.duration()];
        for track in top_to_bottom(seq) {
            let lane = lane_track(seq, track, |c| {
                if c.is_generator() {
                    whole_name(&name(c))
                } else {
                    name_forms(&name(c))
                }
            });
            let t = cache.tracks.len();
            for (i, c) in lane.clips.iter().enumerate() {
                cache.index.insert(c.id, (t, i));
                edges.extend([c.start, c.start + c.duration]);
            }
            cache.clips += lane.clips.len();
            cache.tracks.push(Rc::new(lane));
        }
        cache.shots = seq
            .tracks_of(TrackKind::Video)
            .next()
            .map_or(0, |t| t.clips().len());
        edges.sort();
        edges.dedup();
        cache.edges = edges;
        cache
    }

    /// The tracks as an edit of `base` (the sequence this was built from) would leave them in
    /// `edited`. An edit copies only the tracks it changes, so the others are taken as they
    /// are, and names come from here.
    pub(super) fn preview(&self, base: &Sequence, edited: &Sequence) -> Vec<Rc<LaneTrack>> {
        top_to_bottom(edited)
            .enumerate()
            .map(|(i, track)| {
                if let Some(lane) = self.tracks.get(i).filter(|l| l.id == track.id())
                    && base
                        .track(track.id())
                        .is_some_and(|t| std::ptr::eq(t, track))
                {
                    return Rc::clone(lane);
                }
                Rc::new(lane_track(edited, track, |c| {
                    self.clip(c.id).map_or_else(
                        || name_forms(""),
                        |known| (known.names.clone(), known.name_chars),
                    )
                }))
            })
            .collect()
    }

    pub(crate) fn clip(&self, id: ClipId) -> Option<&LaneClip> {
        let &(t, i) = self.index.get(&id)?;
        self.tracks.get(t)?.clips.get(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lane cache holds each track's clips in order with their labels, so a redraw finds
    /// the visible ones by binary search.
    #[test]
    fn lane_cache_finds_visible_clips_and_labels_fit() {
        let d = crate::demo::demo();
        let seq = d.project.sequence(0).unwrap();
        let cache = LaneCache::build(seq, |c| crate::names::clip_name(c, &d.media, &d.project));
        // V2 on top, then V1, A1, A2.
        let labels: Vec<&str> = cache.tracks.iter().map(|t| t.label.as_ref()).collect();
        assert_eq!(labels, ["V2", "V1", "A1", "A2"]);
        assert_eq!(cache.shots, 5);
        assert_eq!(
            cache.clips,
            seq.tracks().map(|t| t.clips().len()).sum::<usize>()
        );
        let v1 = &cache.tracks[1].clips;
        assert!(v1.windows(2).all(|w| w[0].end_f <= w[1].start_f));
        // The whole timeline: every clip. One frame inside the third clip: only it.
        assert_eq!(visible(v1, 0.0, 1e9), 0..v1.len());
        let mid = (v1[2].start_f + v1[2].end_f) / 2.0;
        assert_eq!(visible(v1, mid, mid), 2..3);
        // A cut is inside both clips that meet there.
        assert_eq!(visible(v1, v1[1].end_f, v1[1].end_f), 1..3);
        // Before the start and past the end: nothing.
        assert!(visible(v1, -100.0, -1.0).is_empty());
        assert!(visible(v1, 1e9, 2e9).is_empty());
        assert_eq!(cache.clip(v1[3].id).map(|c| c.start), Some(v1[3].start));
        assert!(cache.edges.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(cache.edges.first(), Some(&Time::ZERO));

        // Labels: the name, then shorter forms, as fit_name would choose.
        let (names, chars) = name_forms("A001_06150832_C075");
        let c = LaneClip {
            names,
            name_chars: chars,
            ..v1[0].clone()
        };
        for width in [10.0, 40.0, 80.0, 200.0, 400.0] {
            assert_eq!(
                c.label(width).map(|s| s.to_string()),
                crate::ui::fit_name("A001_06150832_C075", width - 10.0, LABEL_CHAR_W),
                "{width}"
            );
        }
    }

    /// A preview of an edit rebuilds only the tracks it changes and keeps every clip's name.
    #[test]
    fn a_preview_rebuilds_only_changed_tracks() {
        let d = crate::demo::demo();
        let seq = d.project.sequence(0).unwrap();
        let cache = LaneCache::build(seq, |c| crate::names::clip_name(c, &d.media, &d.project));
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let clip = v1.clips()[1].id;
        let one = seq.frame_rate().frame_duration();
        let edit = fc_timeline::Edit::Trim {
            clip,
            edge: fc_timeline::Edge::Out,
            delta: -one,
            with_linked: false,
        };
        let (edited, _) = d.project.preview(0, &edit).unwrap();
        let shown = cache.preview(seq, &edited);
        assert_eq!(shown.len(), cache.tracks.len());
        for (new, old) in shown.iter().zip(&cache.tracks) {
            assert_eq!(new.id, old.id);
            assert_eq!(Rc::ptr_eq(new, old), old.id != v1.id(), "{}", old.label);
        }
        let new = shown.iter().find(|t| t.id == v1.id()).unwrap();
        let old = cache.tracks.iter().find(|t| t.id == v1.id()).unwrap();
        assert_eq!(new.clips[1].duration, old.clips[1].duration - one);
        for (a, b) in new.clips.iter().zip(&old.clips) {
            assert_eq!((a.id, &a.names), (b.id, &b.names));
        }
    }

    /// Dragging an edge off its cut keeps the chip of the transition it would remove in
    /// sight, marked; nothing is drawn twice, and nothing out of view is drawn.
    #[test]
    fn a_transition_an_edit_would_remove_stays_in_sight() {
        let mut p = crate::demo::demo().project;
        let clip = p
            .sequence(0)
            .unwrap()
            .tracks_of(TrackKind::Video)
            .next()
            .unwrap()
            .clips()[0]
            .id;
        let created = p
            .apply(
                0,
                fc_timeline::Edit::AddTransition {
                    clip,
                    transition: fc_timeline::TransitionSpec::new(
                        fc_timeline::TransitionKind::CrossDissolve,
                        Time::from_secs_int(1),
                    ),
                    with_linked: false,
                },
            )
            .unwrap();
        let id = created.transitions[0];
        let seq = p.sequence(0).unwrap();
        let cache = LaneCache::build(seq, |_| String::new());
        let edit = fc_timeline::Edit::Trim {
            clip,
            edge: fc_timeline::Edge::Out,
            delta: -Time::from_secs_int(1),
            with_linked: false,
        };
        let (edited, created) = p.preview(0, &edit).unwrap();
        let removing = created.removed_transitions;
        assert_eq!(removing, [id]);
        let after = cache.preview(seq, &edited);
        let i = cache
            .tracks
            .iter()
            .position(|t| !t.transitions.is_empty())
            .unwrap();
        let (track, before) = (&after[i], &cache.tracks[i]);
        assert!(track.transitions.is_empty());
        let drawn = |track, before, removing, from, to| -> Vec<(TransitionId, bool)> {
            drawn_transitions(track, before, removing, from, to)
                .map(|(t, removed)| (t.id, removed))
                .collect()
        };
        let all = (0.0, 1e9);
        assert_eq!(
            drawn(track, Some(before), &removing, all.0, all.1),
            [(id, true)]
        );
        // Nothing dragged: the track is both.
        assert_eq!(
            drawn(before, Some(before), &[], all.0, all.1),
            [(id, false)]
        );
        assert_eq!(
            drawn(before, Some(before), &removing, all.0, all.1),
            [(id, true)]
        );
        // Out of view.
        assert!(drawn(track, Some(before), &removing, 1e8, 1e9).is_empty());
    }
}
