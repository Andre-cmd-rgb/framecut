//! The sequence as the timeline's lanes draw it: worked out once per change to the project,
//! so a zoom, a scroll or a drag never formats a name or walks clips that are off screen.

use std::collections::{HashMap, HashSet};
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

impl LaneTransition {
    /// It `by` later, on the frames of `rate`: between clips being moved.
    pub(super) fn moved(&self, by: Time, rate: FrameRate) -> LaneTransition {
        let (start, end) = (self.start + by, self.end + by);
        LaneTransition {
            start,
            end,
            cut: self.cut + by,
            turn: self.turn + by,
            start_f: frames_f64(start, rate),
            end_f: frames_f64(end, rate),
            ..self.clone()
        }
    }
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
#[derive(Debug, Default, Clone)]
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
    /// What it was built from. An edit copies only the tracks it changes, so the tracks and
    /// clips that are still the same keep their lanes.
    base: Option<Sequence>,
    names: HashMap<MediaId, String>,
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

/// A track as it was, with its lane: clips that didn't change are taken from it.
#[derive(Clone, Copy)]
struct Before<'a> {
    track: &'a Track,
    lane: &'a LaneTrack,
    /// Where each clip was ([`LaneCache::index`]), and which of its tracks this is.
    index: &'a HashMap<ClipId, (usize, usize)>,
    at: usize,
}

impl Before<'_> {
    /// Where `id` was on the track. `next` is a guess: right after the clip before it.
    fn place(&self, id: ClipId, next: usize) -> Option<usize> {
        if self.lane.clips.get(next).is_some_and(|c| c.id == id) {
            return Some(next);
        }
        let &(t, i) = self.index.get(&id)?;
        (t == self.at).then_some(i)
    }
}

/// The clips of `track` with a transition at their in point, and at their out point.
fn joined(track: &Track) -> [HashSet<ClipId>; 2] {
    let all = track.transitions();
    [
        all.iter().map(|tr| tr.to).collect(),
        all.iter().map(|tr| tr.from).collect(),
    ]
}

/// `track` of `seq` as its lane draws it, naming clips with `names`. What `before` had of it
/// is kept.
fn lane_track(
    seq: &Sequence,
    track: &Track,
    before: Option<Before>,
    names: impl Fn(&Clip) -> NameForms,
) -> LaneTrack {
    let rate = seq.frame_rate();
    let ends = joined(track);
    let joined_at =
        |ends: &[HashSet<ClipId>; 2], id| (ends[0].contains(&id), ends[1].contains(&id));
    let old_ends = before.map(|b| joined(b.track)).unwrap_or_default();
    let mut next = 0;
    let clips = track
        .clips()
        .iter()
        .map(|c| {
            let joined = joined_at(&ends, c.id);
            let start_f = frames_f64(c.timeline_start, rate);
            let end_f = frames_f64(c.timeline_end(), rate);
            if let Some(b) = before
                && let Some(i) = b.place(c.id, next)
            {
                next = i + 1;
                if c.eq_ignoring_start(&b.track.clips()[i]) && joined_at(&old_ends, c.id) == joined
                {
                    return LaneClip {
                        start: c.timeline_start,
                        start_f,
                        end_f,
                        ..b.lane.clips[i].clone()
                    };
                }
            }
            let (names, name_chars) = names(c);
            LaneClip {
                id: c.id,
                start: c.timeline_start,
                duration: c.duration,
                start_f,
                end_f,
                media: c.media,
                source_in: c.source_in,
                generator: c.is_generator(),
                extras: ClipExtras::of(c, track.kind(), joined),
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
                turn: tr.turn_at(cut, rate),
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

/// What a clip is called: a title or a color by what it shows, others by their file in `names`.
fn clip_names(clip: &Clip, names: &HashMap<MediaId, String>) -> NameForms {
    if let Some(generator) = &clip.generator {
        return whole_name(&crate::titles::generator_name(generator));
    }
    match names.get(&clip.media) {
        Some(name) => name_forms(name),
        None => name_forms(&clip.media.to_string()),
    }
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
    /// The cache for `seq`; `names` has the name of each file its clips show.
    #[cfg(test)]
    pub(crate) fn build(seq: &Sequence, names: HashMap<MediaId, String>) -> LaneCache {
        let mut cache = LaneCache::default();
        cache.update(seq, names);
        cache
    }

    /// Brings the cache to `seq`, which is mostly what it was built from: only what changed is
    /// worked out. A file that got another name has every lane rebuilt; it is rare. One that
    /// had none has not: `names` has every file of the project, so no clip showed it yet.
    pub(crate) fn update(&mut self, seq: &Sequence, names: HashMap<MediaId, String>) {
        let renamed = self
            .names
            .iter()
            .any(|(id, was)| names.get(id).is_some_and(|name| name != was));
        let before = self
            .base
            .take()
            .filter(|b| !renamed && b.frame_rate() == seq.frame_rate());
        let tracks: Vec<Rc<LaneTrack>> =
            self.lanes(before.as_ref(), seq, |c| clip_names(c, &names));
        let same = before.is_some()
            && tracks.len() == self.tracks.len()
            && tracks
                .iter()
                .zip(&self.tracks)
                .all(|(a, b)| Rc::ptr_eq(a, b));
        self.names = names;
        self.base = Some(seq.clone());
        if same {
            return;
        }
        self.tracks = tracks;
        self.duration = seq.duration();
        self.clips = self.tracks.iter().map(|t| t.clips.len()).sum();
        self.shots = seq
            .tracks_of(TrackKind::Video)
            .next()
            .map_or(0, |t| t.clips().len());
        self.index.clear();
        self.edges.clear();
        self.edges.extend([Time::ZERO, self.duration]);
        for (t, lane) in self.tracks.iter().enumerate() {
            for (i, c) in lane.clips.iter().enumerate() {
                self.index.insert(c.id, (t, i));
                self.edges.extend([c.start, c.start + c.duration]);
            }
        }
        self.edges.sort();
        self.edges.dedup();
    }

    /// The lanes of `seq`, taking those of `base` (what this was built from) that are the same.
    fn lanes(
        &self,
        base: Option<&Sequence>,
        seq: &Sequence,
        names: impl Fn(&Clip) -> NameForms,
    ) -> Vec<Rc<LaneTrack>> {
        top_to_bottom(seq)
            .map(|track| {
                let before = base.and_then(|base| {
                    // (Another project can have the same IDs for tracks of the other kind.)
                    let same = |l: &Rc<LaneTrack>| l.id == track.id() && l.kind == track.kind();
                    let at = self.tracks.iter().position(same)?;
                    Some(Before {
                        track: base.track(track.id())?,
                        lane: &self.tracks[at],
                        index: &self.index,
                        at,
                    })
                });
                if let Some(b) = before
                    && std::ptr::eq(b.track, track)
                    && *b.lane.label == *crate::names::track_label(seq, track.id())
                {
                    return Rc::clone(&self.tracks[b.at]);
                }
                Rc::new(lane_track(seq, track, before, &names))
            })
            .collect()
    }

    /// The tracks as an edit of `base` (the sequence this was built from) would leave them in
    /// `edited`. An edit copies only the tracks it changes, so the others are taken as they
    /// are. A clip it adds, or cuts off another, has its name already.
    pub(super) fn preview(&self, base: &Sequence, edited: &Sequence) -> Vec<Rc<LaneTrack>> {
        self.lanes(Some(base), edited, |c| {
            self.clip(c.id).map_or_else(
                || clip_names(c, &self.names),
                |known| (known.names.clone(), known.name_chars),
            )
        })
    }

    /// What clips show in `live`, a change of values being made to `base` (the sequence this
    /// was built from), for those it is not the same for.
    pub(super) fn live_extras(
        &self,
        base: &Sequence,
        live: &Sequence,
    ) -> HashMap<ClipId, ClipExtras> {
        let lanes = self.preview(base, live);
        let changed = lanes
            .iter()
            .filter(|lane| self.tracks.iter().all(|t| !Rc::ptr_eq(t, lane)));
        changed
            .flat_map(|lane| &lane.clips)
            .filter(|c| self.clip(c.id).is_none_or(|was| was.extras != c.extras))
            .map(|c| (c.id, c.extras.clone()))
            .collect()
    }

    pub(crate) fn clip(&self, id: ClipId) -> Option<&LaneClip> {
        self.place(id).map(|(_, clip)| clip)
    }

    /// Clip `id` and the track it is on.
    pub(super) fn place(&self, id: ClipId) -> Option<(&LaneTrack, &LaneClip)> {
        let &(t, i) = self.index.get(&id)?;
        let track = self.tracks.get(t)?;
        Some((track, track.clips.get(i)?))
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
        let cache = LaneCache::build(seq, crate::names::media_names(&d.media, &d.project));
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
        let cache = LaneCache::build(seq, crate::names::media_names(&d.media, &d.project));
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

    /// A title held over a clip is shown with its name, and so is what it cuts off the clip.
    #[test]
    fn a_preview_names_the_clips_it_adds() {
        let d = crate::demo::demo();
        let seq = d.project.sequence(0).unwrap();
        let cache = LaneCache::build(seq, crate::names::media_names(&d.media, &d.project));
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let (under, second) = (&v1.clips()[0], Time::from_secs_int(1));
        let edit = crate::titles::placement(
            seq,
            crate::titles::Onto::Track(v1.id()),
            under.timeline_start + second,
            crate::titles::solid_generator(fc_titles::Color::rgb(0x1a, 0x1a, 0x1a)),
            second,
        );
        let (edited, _) = d.project.preview(0, &edit).unwrap();
        let shown = cache.preview(seq, &edited);
        let lane = shown.iter().find(|t| t.id == v1.id()).unwrap();
        let names: Vec<&str> = lane.clips[..3].iter().map(|c| &*c.names[0]).collect();
        let name = &*cache.clip(under.id).unwrap().names[0];
        assert_eq!(names, [name, "Color #1A1A1A", name]);
    }

    /// Taking an edit into the cache keeps the lanes of the tracks it didn't touch and, on the
    /// one it did, everything about the clips that stayed. The result is what building it all
    /// again gives.
    #[test]
    fn an_edit_works_out_only_what_it_changed() {
        let d = crate::demo::demo();
        let mut p = d.project;
        let names = || crate::names::media_names(&d.media, &crate::demo::demo().project);
        let mut cache = LaneCache::build(p.sequence(0).unwrap(), names());
        let v1 = |p: &fc_timeline::Project| {
            let seq = p.sequence(0).unwrap();
            let track = seq.tracks_of(TrackKind::Video).next().unwrap();
            track.clips().iter().map(|c| c.id).collect::<Vec<_>>()
        };
        let clips = v1(&p);
        let second = Time::from_secs_int(1);
        let with_linked = true;
        let edits = [
            fc_timeline::Edit::RippleTrim {
                clip: clips[1],
                edge: fc_timeline::Edge::Out,
                delta: -second,
                with_linked,
            },
            fc_timeline::Edit::SetOpacity {
                clip: clips[2],
                opacity: fc_timeline::Opacity::new(0.5),
            },
            fc_timeline::Edit::Split {
                clip: clips[3],
                at: p
                    .sequence(0)
                    .unwrap()
                    .clip(clips[3])
                    .unwrap()
                    .timeline_start
                    + second,
                with_linked,
            },
            fc_timeline::Edit::Delete {
                clips: vec![clips[0], clips[1]],
                with_linked,
            },
            fc_timeline::Edit::AddTrack {
                kind: TrackKind::Video,
                index: Some(0),
            },
        ];
        let same = |a: &LaneCache, b: &LaneCache| {
            assert_eq!(format!("{:?}", a.tracks), format!("{:?}", b.tracks));
            assert_eq!((&a.index, &a.edges), (&b.index, &b.edges));
            assert_eq!(
                (a.clips, a.shots, a.duration),
                (b.clips, b.shots, b.duration)
            );
        };
        for edit in edits {
            // Clips made again lose this mark: only the ones cut, trimmed, changed or next to
            // a transition that went.
            let mut marked = cache.clone();
            for lane in &mut marked.tracks {
                for c in &mut Rc::make_mut(lane).clips {
                    c.name_chars[2] = usize::MAX;
                }
            }
            let before = cache.tracks.clone();
            let base = p.sequence(0).unwrap().clone();
            p.apply(0, edit).unwrap();
            let seq = p.sequence(0).unwrap();
            marked.update(seq, names());
            let clips = marked.tracks.iter().flat_map(|t| &t.clips);
            let made = clips.filter(|c| c.name_chars[2] != usize::MAX).count();
            assert!(made <= 4, "{made} of {} clips made again", marked.clips);
            cache.update(seq, names());
            same(&cache, &LaneCache::build(seq, names()));
            for lane in &cache.tracks {
                let touched = !std::ptr::eq(
                    seq.track(lane.id).unwrap(),
                    base.track(lane.id).unwrap_or(seq.tracks().next().unwrap()),
                );
                let old = before
                    .iter()
                    .find(|t| t.id == lane.id && t.label == lane.label);
                if let Some(old) = old.filter(|_| base.track(lane.id).is_some()) {
                    assert_eq!(Rc::ptr_eq(old, lane), !touched, "{}", lane.label);
                }
            }
        }
        // A picture arriving, or anything else that isn't a name: nothing is made again.
        let before = cache.tracks.clone();
        cache.update(p.sequence(0).unwrap(), names());
        assert!(
            before
                .iter()
                .zip(&cache.tracks)
                .all(|(a, b)| Rc::ptr_eq(a, b))
        );
        // Another name reaches every lane.
        let mut other = names();
        for name in other.values_mut() {
            name.push_str("_X");
        }
        cache.update(p.sequence(0).unwrap(), other.clone());
        same(&cache, &LaneCache::build(p.sequence(0).unwrap(), other));
    }

    /// Another project can have the same IDs: a track of the other kind keeps nothing.
    #[test]
    fn equal_ids_of_another_project_are_not_the_same_clips() {
        let project = |kinds: [TrackKind; 2]| {
            let mut p = fc_timeline::Project::new();
            let media = p.add_media("a.mov");
            p.add_sequence("S", FrameRate::FPS_24);
            let tracks = kinds.map(|kind| {
                let made = p.apply(0, fc_timeline::Edit::AddTrack { kind, index: None });
                made.unwrap().track.unwrap()
            });
            let second = Time::from_secs_int(1);
            let edit = fc_timeline::Edit::Append {
                tracks: tracks.to_vec(),
                clip: fc_timeline::NewClip::new(media, Time::ZERO, second),
            };
            p.apply(0, edit).unwrap();
            p
        };
        let [a, b] = [
            project([TrackKind::Video, TrackKind::Audio]),
            project([TrackKind::Audio, TrackKind::Video]),
        ];
        let names = || crate::names::media_names(&[], &a);
        let seq = b.sequence(0).unwrap();
        let mut cache = LaneCache::build(a.sequence(0).unwrap(), names());
        cache.update(seq, names());
        let again = LaneCache::build(seq, names());
        assert_eq!(format!("{:?}", cache.tracks), format!("{:?}", again.tracks));
    }

    /// Another frame rate moves titles and sound on every track: all lanes and what the
    /// playhead snaps to follow, and go back with an undo.
    #[test]
    fn another_frame_rate_reaches_every_lane() {
        let old = FrameRate::FPS_24;
        let mut p = fc_timeline::Project::new();
        let song = p.add_media("song.wav");
        p.add_sequence("S", old);
        let at = |frame| old.time_of_frame(frame);
        for kind in [TrackKind::Video, TrackKind::Video, TrackKind::Audio] {
            let made = p.apply(0, fc_timeline::Edit::AddTrack { kind, index: None });
            let tracks = vec![made.unwrap().track.unwrap()];
            let edit = match kind {
                TrackKind::Video => fc_timeline::Edit::PlaceGenerator {
                    tracks,
                    placement: fc_timeline::Placement::Overwrite(at(7)),
                    generator: fc_timeline::Generator::solid_color([0.0; 3]),
                    duration: at(25),
                },
                TrackKind::Audio => fc_timeline::Edit::Overwrite {
                    tracks,
                    at: at(7),
                    clip: fc_timeline::NewClip::new(song, Time::ZERO, at(25)),
                },
            };
            p.apply(0, edit).unwrap();
        }
        let names = || HashMap::from([(song, "song".to_string())]);
        let check = |cache: &LaneCache, p: &fc_timeline::Project| {
            let again = LaneCache::build(p.sequence(0).unwrap(), names());
            assert_eq!(format!("{:?}", cache.tracks), format!("{:?}", again.tracks));
            assert_eq!((&cache.index, &cache.edges), (&again.index, &again.edges));
            assert_eq!(cache.duration, again.duration);
        };
        let mut cache = LaneCache::build(p.sequence(0).unwrap(), names());
        let before = cache.edges.clone();
        for rate in [FrameRate::new(24_000, 1001), FrameRate::new(10, 1)] {
            let edit = fc_timeline::Edit::ChooseFrameRate { rate };
            let (edited, _) = p.preview(0, &edit).unwrap();
            let shown = cache.preview(p.sequence(0).unwrap(), &edited);
            let made = LaneCache::build(&edited, names()).tracks;
            assert_eq!(format!("{shown:?}"), format!("{made:?}"));
            p.apply(0, edit).unwrap();
            cache.update(p.sequence(0).unwrap(), names());
            check(&cache, &p);
            assert_ne!(cache.edges, before);
            assert!(p.undo());
            cache.update(p.sequence(0).unwrap(), names());
            check(&cache, &p);
            assert_eq!(cache.edges, before);
        }
    }

    /// A value being dragged is worked out for the clips it changes only.
    #[test]
    fn a_live_value_shows_on_its_clip() {
        let d = crate::demo::demo();
        let seq = d.project.sequence(0).unwrap();
        let cache = LaneCache::build(seq, HashMap::new());
        let clip = seq.tracks_of(TrackKind::Video).next().unwrap().clips()[2].id;
        let edit = fc_timeline::Edit::SetOpacity {
            clip,
            opacity: fc_timeline::Opacity::new(0.3),
        };
        let (live, _) = d.project.preview(0, &edit).unwrap();
        let extras = cache.live_extras(seq, &live);
        assert_eq!(extras.keys().collect::<Vec<_>>(), [&clip]);
        assert_eq!(extras[&clip].badge.as_deref(), Some("30%"));
        assert!(cache.live_extras(seq, seq).is_empty());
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
        let cache = LaneCache::build(seq, HashMap::new());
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
