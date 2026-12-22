//! What a run showed, checked against the timeline.
//!
//! [`coverage`] counts the frames that need compositing (transitions, titles, translucent or
//! stacked layers).
//!
//! [`check_frames`] pairs each traced present with the source timestamp of the topmost file on
//! screen for that timeline frame (the engine reports each present's frame right after the
//! sink call, so pairing is exact, never a best fit that could absorb a lag) and compares it
//! with what the timeline asks for at that frame ([`top_file`]): the right file, and the last
//! source frame at or before the wanted time (allowing for timestamps the file had to round). Where the next source frame starts comes from
//! the run itself (the same file's frames it showed) or, when the run never showed it, from
//! the frame's duration. A present is stale when that next frame was already due, frozen
//! when two were. Nothing is decoded again.

use std::collections::HashMap;
use std::sync::Arc;

use fc_core::{MediaId, Rational, Time};
use fc_playback::{RoundedTimes, TraceEvent};
use fc_timeline::{ClipSource, LayerContent, Sequence, TrackKind, TransitionKind};
use serde::{Deserialize, Serialize};

/// Frames of a run by what compositing needs to draw them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    /// Presented frames counted.
    pub frames: u32,
    /// Frames that are more than one full-opacity file (or a gap).
    pub needs_compositing: u32,
    /// Frames with more than one layer (titles or files over files).
    pub layered: u32,
    pub max_layers: u32,
    /// Frames inside a transition, and of those dissolves, dips and joins of two parts of
    /// one file.
    pub transitions: u32,
    pub dissolves: u32,
    pub dips: u32,
    pub same_file_joins: u32,
    /// Frames with a title.
    pub titles: u32,
    /// Frames with a layer below full opacity (fades included).
    pub partial_opacity: u32,
}

/// Counts `indices` (timeline frames that were presented) of `seq` by what they need.
pub fn coverage(seq: &Sequence, indices: impl IntoIterator<Item = i64>) -> Coverage {
    let mut c = Coverage::default();
    for index in indices {
        let comp = seq.composite_at_frame(index);
        c.frames += 1;
        let layers = comp.layers.len() as u32;
        c.max_layers = c.max_layers.max(layers);
        if layers > 1 {
            c.layered += 1;
        }
        let direct = match comp.layers.as_slice() {
            [] => true,
            [l] => match &l.content {
                LayerContent::Clip(cl) => {
                    matches!(cl.source, ClipSource::Media(_)) && cl.opacity >= 1.0
                }
                LayerContent::Transition(_) => false,
            },
            _ => false,
        };
        if !direct {
            c.needs_compositing += 1;
        }
        let mut title = false;
        let mut partial = false;
        let mut transition = None;
        for l in &comp.layers {
            if let LayerContent::Transition(t) = &l.content {
                transition = Some(t);
            }
            for cl in l.clips() {
                title |= matches!(cl.source, ClipSource::Generator(g) if g.is_title());
                partial |= cl.opacity < 1.0;
            }
        }
        if let Some(t) = transition {
            c.transitions += 1;
            match t.kind {
                TransitionKind::DipToBlack | TransitionKind::DipToWhite => c.dips += 1,
                _ => c.dissolves += 1,
            }
            if let (ClipSource::Media(a), ClipSource::Media(b)) =
                (t.outgoing.source, t.incoming.source)
                && a == b
            {
                c.same_file_joins += 1;
            }
        }
        c.titles += u32::from(title);
        c.partial_opacity += u32::from(partial);
    }
    c
}

/// How a run's presents compare with the timeline.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameChecks {
    /// Presents compared with the timeline.
    pub checked: u32,
    /// Presents that could not be paired with what the sink received, or whose media did
    /// not resolve. At most [`MAX_UNCHECKED`] is expected: a present at either end of the
    /// measured stretch that only one side saw.
    pub unchecked: u32,
    /// Showed another file than the timeline's topmost one, or a picture in a gap, or a
    /// gap over a clip.
    pub wrong_source: u32,
    /// Showed a source frame when the next one (shown elsewhere in the run) was already due.
    pub stale: u32,
    /// Showed a source frame when two or more newer ones were due: the picture froze.
    pub frozen: u32,
    /// Showed a source frame later than the wanted time while an earlier one existed.
    pub ahead: u32,
    /// Presents repeating the picture before them (a 24 fps source on a 60 fps timeline
    /// repeats every source frame two or three times). Not a failure: nothing needs drawing
    /// for them.
    pub repeated: u32,
    /// The largest |video - audio clock| offset at hand-off, when the audio device timed the
    /// run. `None` when headless or silent: no audio clock to compare with.
    pub max_av_offset_ms: Option<f64>,
    /// Segments (V1 clips) with a failing present, first ones first (at most 20).
    pub failing_segments: Vec<SegmentCheck>,
    /// How many segments failed in all.
    pub failing_segment_count: u32,
    pub segments: u32,
}

impl FrameChecks {
    /// Presents that failed a check.
    pub fn failures(&self) -> u32 {
        self.wrong_source + self.stale + self.frozen + self.ahead
    }

    /// A/V offset over one frame interval, where measured.
    pub fn av_out_of_sync(&self, interval_ms: f64) -> bool {
        self.max_av_offset_ms.is_some_and(|ms| ms > interval_ms)
    }

    /// The failures as readable lines, empty when every check passed.
    pub fn problems(&self, interval_ms: f64) -> Vec<String> {
        let mut out = Vec::new();
        for (name, n) in [
            ("wrong source", self.wrong_source),
            ("stale frames", self.stale),
            ("frozen frames", self.frozen),
            ("frames ahead of time", self.ahead),
        ] {
            if n > 0 {
                out.push(format!("{name}: {n}"));
            }
        }
        if self.unchecked > MAX_UNCHECKED {
            out.push(format!(
                "presents not checked: {} (more than the {MAX_UNCHECKED} a run's ends explain)",
                self.unchecked
            ));
        }
        if self.av_out_of_sync(interval_ms) {
            out.push(format!(
                "A/V offset {:.1} ms is over one frame ({interval_ms:.1} ms)",
                self.max_av_offset_ms.unwrap_or_default()
            ));
        }
        for s in &self.failing_segments {
            out.push(format!(
                "  segment {} at {:.2} s ({}): {} presents, {} wrong source, {} stale, {} frozen, {} ahead",
                s.segment, s.start_s, s.source, s.presents, s.wrong_source, s.stale, s.frozen, s.ahead
            ));
        }
        out
    }
}

/// One V1 clip's presents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SegmentCheck {
    pub segment: u32,
    pub start_s: f64,
    pub source: String,
    pub presents: u32,
    pub wrong_source: u32,
    pub stale: u32,
    pub frozen: u32,
    pub ahead: u32,
}

/// The source frame a sink call showed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picture {
    /// Presentation timestamp, including the stream's start.
    pub pts: Time,
    /// How long the frame lasts, when the decoder knows.
    pub duration: Option<Time>,
}

/// How many source frames newer than `p` were due at `wanted` (`p.pts <= wanted`). The run's
/// own frames of that file (`frames`, sorted) say where the next frame starts when it was
/// shown and follows within a frame and a half. Otherwise (a repeat replaced it) the frame's
/// own duration does, but only for files the run showed densely (`gap`, the median spacing
/// of their shown frames, within a frame and a half): a 60 fps file on a 24 fps timeline
/// skips frames by design, and a variable-rate file may report nominal durations.
fn newer_due(frames: &[Time], p: Picture, wanted: Time, gap: Option<Time>) -> usize {
    let after = frames.partition_point(|f| *f <= p.pts);
    let by_seen = frames.partition_point(|f| *f <= wanted) - after;
    let Some(d) = p.duration.filter(|d| d.seconds().is_positive()) else {
        return by_seen;
    };
    let near = d + d.scale(fc_core::Rational::new(1, 2));
    let follows = frames.get(after).is_some_and(|next| *next - p.pts < near);
    if follows || !gap.is_some_and(|g| g < near) {
        return by_seen;
    }
    // The next frame starts one duration later; count whole durations up to `wanted`.
    let mut n = 0;
    let mut next = p.pts + d;
    while next <= wanted && n < 3 {
        n += 1;
        next += d;
    }
    by_seen.max(n)
}

/// The median spacing of sorted frame times, `None` for fewer than two.
fn median_gap(frames: &[Time]) -> Option<Time> {
    let mut gaps: Vec<Time> = frames.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort();
    gaps.get(gaps.len() / 2).copied()
}

/// What a present should show: `None` when its media did not resolve; inside, `None` for a
/// gap, else the file name and the wanted media time.
type Wanted = Option<Option<(Arc<str>, Time)>>;

/// What a source resolves to for preview: the file name traces show, the media time of source
/// time zero, and whether its timestamps are rounded.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub name: String,
    pub start: Time,
    pub rounded: Option<RoundedTimes>,
}

/// What the sink got for one present while the run was measured: the present's timeline
/// frame index and the picture (`None` for a gap).
pub type Shown = (i64, Option<Picture>);

/// Presents at the ends of a run that only one side may have seen: one shown before the
/// trace was reset, one traced after the sink stopped recording.
pub const MAX_UNCHECKED: u32 = 2;

/// How far ahead in `shown` a present's own entry may lie: entries only the sink saw (before
/// the trace was reset) are skipped.
const PAIR_WINDOW: usize = 8;

/// Pairs each event with the next entry of `shown` for the same timeline index, in order,
/// so an index presented twice (after a restart) pairs in turn. `None` where the sink saw no
/// such present.
fn pair(events: &[TraceEvent], shown: &[Shown]) -> Vec<Option<Option<Picture>>> {
    let mut next = 0;
    events
        .iter()
        .map(|e| {
            let end = shown.len().min(next + PAIR_WINDOW);
            let k = shown[next..end]
                .iter()
                .position(|(index, _)| *index == e.index)?;
            let picture = shown[next + k].1;
            next += k + 1;
            Some(picture)
        })
        .collect()
}

/// The media, source time and speed of the topmost file seen at timeline frame `index`: what traces
/// name and [`Picture`]s come from. In a transition the outgoing clip comes first, for as long
/// as it has any weight.
pub fn top_file(seq: &Sequence, index: i64) -> Option<(MediaId, Time, Rational)> {
    for layer in &seq.composite_at_frame(index).layers {
        let sides = match &layer.content {
            LayerContent::Clip(c) => [Some((c, 1.0)), None],
            LayerContent::Transition(t) => {
                let (a, b) = t.weights();
                [Some((&t.outgoing, a)), Some((&t.incoming, b))]
            }
        };
        let seen = || sides.iter().flatten().filter(|(_, weight)| *weight > 0.0);
        for (c, _) in seen().filter(|(c, _)| c.opacity > 0.0) {
            if let ClipSource::Media(media) = c.source {
                return Some((media, c.source_time, c.speed));
            }
        }
        // Colors that hide what is below, a dip's too.
        if seen().all(|(c, _)| {
            c.opacity >= 1.0
                && matches!(c.source, ClipSource::Generator(g) if g.solid_rgb().is_some())
        }) {
            return None;
        }
    }
    None
}

/// Checks `events` (one per present, from the trace) against `seq`. `shown` holds, per sink
/// call while the run was measured, the present's timeline index and the timestamp of the
/// frame it got (`None` for a gap); each event pairs with the entry for its own index, never
/// with a neighbour's, so a picture shown for the wrong frame fails. `resolve` gives each
/// media's preview source.
pub fn check_frames(
    seq: &Sequence,
    events: &[TraceEvent],
    shown: &[Shown],
    resolve: &dyn Fn(MediaId) -> Option<Resolved>,
    audio_clock: bool,
) -> FrameChecks {
    let mut resolved: HashMap<MediaId, Option<Resolved>> = HashMap::new();
    // Expected file and wanted media time per event; `None` inside for a gap, outer `None`
    // when the media didn't resolve.
    let expected: Vec<Wanted> = events
        .iter()
        .map(|e| {
            let Some((media, source_time, speed)) = top_file(seq, e.index) else {
                return Some(None);
            };
            let r = resolved
                .entry(media)
                .or_insert_with(|| resolve(media))
                .clone()?;
            let at = r.start + source_time;
            let wanted = r.rounded.map_or(at, |times| times.time_for(at, speed));
            Some(Some((Arc::from(r.name), wanted)))
        })
        .collect();

    let paired = pair(events, shown);

    // Source frames each file showed in the run.
    let mut seen: HashMap<Arc<str>, Vec<Time>> = HashMap::new();
    for (i, e) in events.iter().enumerate() {
        if let Some(Some(p)) = paired[i]
            && !e.source.is_empty()
        {
            seen.entry(e.source.clone()).or_default().push(p.pts);
        }
    }
    for v in seen.values_mut() {
        v.sort();
        v.dedup();
    }
    let gaps: HashMap<Arc<str>, Option<Time>> = seen
        .iter()
        .map(|(k, v)| (k.clone(), median_gap(v)))
        .collect();

    // Segments: the clips of V1, by start.
    let starts: Vec<Time> = seq
        .tracks_of(TrackKind::Video)
        .next()
        .map(|t| t.clips().iter().map(|c| c.timeline_start).collect())
        .unwrap_or_default();
    let rate = seq.frame_rate();
    let mut segments: Vec<SegmentCheck> = starts
        .iter()
        .enumerate()
        .map(|(n, start)| SegmentCheck {
            segment: n as u32,
            start_s: start.as_secs_f64(),
            ..Default::default()
        })
        .collect();

    let mut out = FrameChecks {
        segments: segments.len() as u32,
        ..Default::default()
    };
    let mut previous: Option<(Arc<str>, Time)> = None;
    for (i, e) in events.iter().enumerate() {
        let (Some(want), Some(got)) = (&expected[i], paired[i]) else {
            out.unchecked += 1;
            previous = None;
            continue;
        };
        out.checked += 1;
        let t = rate.time_of_frame(e.index);
        let seg = starts
            .partition_point(|s| *s <= t)
            .checked_sub(1)
            .and_then(|k| segments.get_mut(k));
        let mut verdict = Verdict::default();
        match (want, got) {
            (None, None) => {}
            (Some((name, wanted)), Some(p)) if *name == e.source => {
                let frames = seen.get(&e.source).map_or(&[][..], Vec::as_slice);
                if p.pts > *wanted {
                    // Fine only when nothing earlier exists (before a file's first frame).
                    verdict.ahead = frames.first().is_some_and(|f| f <= wanted);
                } else {
                    let newer =
                        newer_due(frames, p, *wanted, gaps.get(&e.source).copied().flatten());
                    verdict.stale = newer == 1;
                    verdict.frozen = newer >= 2;
                }
                if !e.starts_run && previous.as_ref() == Some(&(e.source.clone(), p.pts)) {
                    out.repeated += 1;
                }
                previous = Some((e.source.clone(), p.pts));
            }
            _ => verdict.wrong_source = true,
        }
        if got.is_none() {
            previous = None;
        }
        out.wrong_source += u32::from(verdict.wrong_source);
        out.stale += u32::from(verdict.stale);
        out.frozen += u32::from(verdict.frozen);
        out.ahead += u32::from(verdict.ahead);
        if let Some(s) = seg {
            s.presents += 1;
            if s.source.is_empty() {
                s.source = e.source.to_string();
            }
            s.wrong_source += u32::from(verdict.wrong_source);
            s.stale += u32::from(verdict.stale);
            s.frozen += u32::from(verdict.frozen);
            s.ahead += u32::from(verdict.ahead);
        }
    }
    let failing: Vec<SegmentCheck> = segments
        .into_iter()
        .filter(|s| s.wrong_source + s.stale + s.frozen + s.ahead > 0)
        .collect();
    out.failing_segment_count = failing.len() as u32;
    out.failing_segments = failing.into_iter().take(20).collect();
    if audio_clock {
        out.max_av_offset_ms = events
            .iter()
            .filter(|e| !e.starts_run)
            .map(|e| e.late_ms.abs())
            .max_by(f64::total_cmp);
    }
    out
}

#[derive(Default)]
struct Verdict {
    wrong_source: bool,
    stale: bool,
    frozen: bool,
    ahead: bool,
}

/// A present of timeline frame `index` from `source` (`""` for a gap), for tests.
#[cfg(test)]
pub(crate) fn test_event(index: i64, source: &str) -> TraceEvent {
    TraceEvent {
        index,
        due_ms: 0.0,
        clock_ms: 0.0,
        late_ms: 0.0,
        wall_ms: 0.0,
        dropped_before: 0,
        queue_depth: 0,
        decode_ms: 0.0,
        present_ms: 0.0,
        zero_copy: false,
        proxy: false,
        source: Arc::from(source),
        decode_path: Arc::from(""),
        profile: Arc::from(""),
        error: None,
        starts_run: index == 0,
        skipped_before: 0,
        at_risk: false,
        reduced: false,
        resolve_ms: 0.0,
        lock_wait_ms: 0.0,
        submit_ms: 0.0,
        reused: false,
        layers: 1,
        runs: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script;
    use fc_core::{FrameRate, Rounding, TimeBase};
    use fc_media::{
        ChromaSubsampling, ColorTags, PixelLayout, StreamDescription, StreamKind, VideoStreamInfo,
    };
    use std::path::Path;

    fn event(index: i64, source: &str) -> TraceEvent {
        test_event(index, source)
    }

    /// A run of `script` played perfectly: each present shows the last source frame (on the
    /// source's own grid, from a nonzero stream start) at or before the wanted time.
    fn perfect(
        name: &str,
        rate: FrameRate,
        seconds: f64,
    ) -> (Sequence, Vec<TraceEvent>, Vec<Shown>) {
        let s = script::build_unchecked(name, rate, seconds, Path::new("media"), false).unwrap();
        let seq = s.project.sequence(s.sequence).unwrap().clone();
        let n = rate.frame_at(seq.duration(), fc_core::Rounding::Down);
        let mut events = Vec::new();
        let mut shown = Vec::new();
        for i in 0..n {
            let Some((media, source_time, _)) = top_file(&seq, i) else {
                events.push(event(i, ""));
                shown.push((i, None));
                continue;
            };
            let (name, src_rate) = source(&s, media);
            // Last source frame at or before the wanted time, on the source's own grid.
            let k = src_rate.frame_at(source_time, fc_core::Rounding::Down);
            events.push(event(i, &name));
            shown.push((
                i,
                Some(Picture {
                    pts: START + src_rate.time_of_frame(k),
                    duration: Some(src_rate.frame_duration()),
                }),
            ));
        }
        (seq, events, shown)
    }

    const START: Time = Time::from_seconds(Rational::from_int(10));

    fn source(s: &script::Script, media: MediaId) -> (String, FrameRate) {
        let i = s.media.iter().position(|(m, _)| *m == media).unwrap();
        let c = &script::CLIPS[i];
        (
            c.file.rsplit('/').next().unwrap().to_string(),
            FrameRate::new(c.average_rate.0, c.average_rate.1),
        )
    }

    fn resolver(name: &str, rate: FrameRate) -> impl Fn(MediaId) -> Option<Resolved> {
        let s = script::build_unchecked(name, rate, 30.0, Path::new("media"), false).unwrap();
        move |m| {
            Some(Resolved {
                name: source(&s, m).0,
                start: START,
                rounded: None,
            })
        }
    }

    #[test]
    fn a_perfect_run_passes_and_counts_held_frames() {
        for (name, rate) in [
            ("cuts", FrameRate::FPS_24),
            ("mixed-rate", FrameRate::FPS_60),
            ("dissolves", FrameRate::FPS_24),
        ] {
            let (seq, events, shown) = perfect(name, rate, 30.0);
            let c = check_frames(&seq, &events, &shown, &resolver(name, rate), false);
            assert_eq!(c.failures(), 0, "{name}: {c:?}");
            assert_eq!(c.checked as usize, events.len());
            assert_eq!(c.unchecked, 0);
            assert!(c.problems(1000.0 / 24.0).is_empty());
            if name == "mixed-rate" {
                // 24 fps on 60: three of every five presents repeat.
                assert!(c.repeated as usize > events.len() / 2, "{}", c.repeated);
            }
        }
    }

    #[test]
    fn pictures_with_rounded_timestamps_are_not_ahead() {
        let rate = FrameRate::FPS_24;
        let (seq, events, mut shown) = perfect("cuts", rate, 30.0);
        let ms = TimeBase::new(1, 1000);
        let film: Vec<&str> = (script::CLIPS.iter())
            .filter(|c| c.average_rate == (24, 1))
            .map(|c| c.file.rsplit('/').next().unwrap())
            .collect();
        for (e, (_, picture)) in events.iter().zip(&mut shown) {
            if let Some(p) = picture
                && film.contains(&&*e.source)
            {
                p.pts = Time::from_ticks(p.pts.to_ticks(ms, Rounding::Nearest), ms);
            }
        }
        let stream = StreamDescription {
            index: 0,
            time_base: ms,
            start: Some(START),
            duration: None,
            frame_count: None,
            codec: "test".into(),
            profile: None,
            codec_tag: None,
            kind: StreamKind::Video(VideoStreamInfo {
                width: 1,
                height: 1,
                rotation: 0,
                nominal_rate: Some(rate),
                average_rate: Some(rate),
                pixel: PixelLayout {
                    format: "test".into(),
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Cs420,
                    planar: true,
                    alpha: false,
                },
                color: ColorTags::UNKNOWN,
                sample_aspect_ratio: None,
            }),
            tags: Default::default(),
        };
        let plain = resolver("cuts", rate);
        let failures = |rounded: Option<RoundedTimes>| {
            let resolve = |m| {
                let r = plain(m)?;
                let rounded = rounded.filter(|_| film.contains(&&*r.name));
                Some(Resolved { rounded, ..r })
            };
            check_frames(&seq, &events, &shown, &resolve, false).failures()
        };
        assert_eq!(failures(RoundedTimes::of(&stream)), 0);
        assert!(failures(None) > 0, "the timestamps make a difference");
    }

    #[test]
    fn the_file_expected_in_a_transition_is_the_outgoing_one_while_it_shows() {
        let rate = FrameRate::FPS_24;
        let s = script::build_unchecked("dissolves", rate, 24.0, Path::new("m"), false).unwrap();
        let seq = s.project.sequence(s.sequence).unwrap();
        let at = |index: i64| {
            let (media, time, _) = top_file(seq, index)?;
            Some((
                source(&s, media).0,
                rate.frame_at(time, fc_core::Rounding::Down),
            ))
        };
        let c076 = "A001_06150834_C076.mov".to_string();
        // Three-second shots of C076 from 1 s and from 13 s, dissolving over frames 66..78.
        assert_eq!(at(0), Some((c076.clone(), 24)));
        assert_eq!(at(77), Some((c076.clone(), 24 + 77)));
        assert_eq!(at(78), Some((c076, 13 * 24 + 6)));
        // The dip to black between the third shot and the fourth, all black at its cut.
        assert!(at(215).is_some() && at(217).is_some());
        assert_eq!(at(216), None);
    }

    #[test]
    fn stale_frozen_and_wrong_pictures_fail_in_their_segment() {
        let rate = FrameRate::FPS_24;
        let (seq, events, mut shown) = perfect("cuts", rate, 30.0);
        // Frame 80 repeats frame 79 (one newer frame due): stale.
        shown[80].1 = shown[79].1;
        // Frames 100..=103 hold frame 99: 100 is one behind (stale), 101..=103 two or more
        // (frozen). Frame 80 and 100..=103 were never shown, so frame durations tell.
        for i in 100..=103 {
            shown[i].1 = shown[99].1;
        }
        // Frame 200 shows frame 201's picture: ahead.
        shown[200].1 = shown[201].1;
        let mut events = events;
        // Frame 300 claims another file.
        events[300].source = Arc::from("other.mov");
        let c = check_frames(&seq, &events, &shown, &resolver("cuts", rate), false);
        assert_eq!(
            (c.stale, c.frozen, c.ahead, c.wrong_source),
            (2, 3, 1, 1),
            "{c:?}"
        );
        // Frames 80 and 100..103 are in segment 1 (3 s shots), 200 in 2, 300 in 4.
        let segs: Vec<u32> = c.failing_segments.iter().map(|s| s.segment).collect();
        assert_eq!(segs, vec![1, 2, 4]);
        assert_eq!(c.failing_segment_count, 3);
        assert!(!c.problems(41.7).is_empty());
    }

    #[test]
    fn pairs_presents_the_trace_missed_at_either_end() {
        for (name, rate) in [
            ("cuts", FrameRate::FPS_24),
            ("single:C076", FrameRate::FPS_24),
            ("mixed-rate", FrameRate::FPS_60),
        ] {
            let (seq, events, shown) = perfect(name, rate, 20.0);
            let r = resolver(name, rate);
            // The sink saw two presents before the trace was reset and one after the run.
            let mut more = shown.clone();
            let last = shown.last().unwrap();
            more.push((last.0 + 1, last.1));
            let c = check_frames(&seq, &events[2..], &more, &r, false);
            assert_eq!(c.failures(), 0, "{name}: {c:?}");
            assert_eq!(c.unchecked, 0, "{name}");
            assert_eq!(c.checked as usize, events.len() - 2);
            // And the trace saw a present the sink log missed at the start.
            let c = check_frames(&seq, &events, &shown[1..], &r, false);
            assert_eq!(c.failures(), 0, "{name}: {c:?}");
            assert_eq!(c.unchecked, 1, "{name}");
            assert!(c.problems(1000.0 / 24.0).is_empty());
            // Many presents the sink never saw are a failed check, not a pass.
            let c = check_frames(&seq, &events, &shown[10..], &r, false);
            assert_eq!(c.unchecked, 10, "{name}");
            assert!(
                c.problems(1000.0 / 24.0)
                    .iter()
                    .any(|p| p.contains("not checked"))
            );
        }
    }

    /// Pairing is by timeline index, so a picture one frame late on every present fails
    /// instead of being paired with the next present, where it would look right.
    #[test]
    fn a_constant_lag_fails_every_present_it_delays() {
        for (name, rate) in [
            ("cuts", FrameRate::FPS_24),
            ("single:C076", FrameRate::FPS_24),
            ("mixed-rate", FrameRate::FPS_60),
        ] {
            let (seq, events, shown) = perfect(name, rate, 10.0);
            // Each present shows the picture meant for the one before it.
            let lagged: Vec<Shown> = (0..shown.len())
                .map(|i| (shown[i].0, shown[i.saturating_sub(1)].1))
                .collect();
            let c = check_frames(&seq, &events, &lagged, &resolver(name, rate), false);
            assert_eq!(c.unchecked, 0, "{name}");
            // Every present whose picture changed is a frame behind. At 60 fps a 24 fps
            // source's held frames repeat, so only the presents after a change are late.
            let changed = (1..shown.len())
                .filter(|&i| shown[i].1 != shown[i - 1].1)
                .count();
            assert!(
                c.failures() as usize >= changed * 9 / 10,
                "{name}: {} failures of {changed} delayed presents: {c:?}",
                c.failures()
            );
        }
    }

    /// A restart presents some frames again; they pair in order.
    #[test]
    fn frames_presented_again_after_a_restart_pair_in_order() {
        let rate = FrameRate::FPS_24;
        let (seq, events, shown) = perfect("cuts", rate, 10.0);
        let mut again: Vec<TraceEvent> = events[..50].to_vec();
        again.extend(events[40..].iter().cloned());
        again[50].starts_run = true;
        let mut shown_again = shown[..50].to_vec();
        shown_again.extend_from_slice(&shown[40..]);
        let c = check_frames(&seq, &again, &shown_again, &resolver("cuts", rate), false);
        assert_eq!(c.failures(), 0, "{c:?}");
        assert_eq!((c.checked as usize, c.unchecked), (again.len(), 0));
    }

    #[test]
    fn av_offset_is_measured_only_with_an_audio_clock() {
        let rate = FrameRate::FPS_24;
        let (seq, mut events, shown) = perfect("cuts", rate, 10.0);
        events[50].late_ms = -50.0;
        let r = resolver("cuts", rate);
        let quiet = check_frames(&seq, &events, &shown, &r, false);
        assert_eq!(quiet.max_av_offset_ms, None);
        assert!(!quiet.av_out_of_sync(41.7));
        let timed = check_frames(&seq, &events, &shown, &r, true);
        assert_eq!(timed.max_av_offset_ms, Some(50.0));
        assert!(timed.av_out_of_sync(41.7));
    }

    #[test]
    fn coverage_counts_what_compositing_draws() {
        let s =
            script::build_unchecked("dissolves", FrameRate::FPS_24, 24.0, Path::new("m"), false)
                .unwrap();
        let seq = s.project.sequence(s.sequence).unwrap();
        let c = coverage(seq, 0..24 * 24);
        assert_eq!(c.frames, 576);
        // Two cycles: per cycle two 12-frame dissolves and a 12-frame dip, the first dissolve
        // a same-file join; the last cycle's dip is the sequence's last join, which exists.
        assert_eq!(c.transitions, 2 * 36);
        assert_eq!(c.dissolves, 48);
        assert_eq!(c.dips, 24);
        assert_eq!(c.same_file_joins, 24);
        // Two 2 s lower thirds across the dips.
        assert_eq!(c.titles, 2 * 48);
        assert_eq!(c.max_layers, 2);
        assert!(c.needs_compositing >= c.transitions);
        let plain = script::build_unchecked("cuts", FrameRate::FPS_24, 24.0, Path::new("m"), false)
            .unwrap();
        let c = coverage(plain.project.sequence(plain.sequence).unwrap(), 0..24 * 24);
        assert_eq!(c.needs_compositing, 0);
        let o = script::build_unchecked("opacity", FrameRate::FPS_24, 24.0, Path::new("m"), false)
            .unwrap();
        let c = coverage(o.project.sequence(o.sequence).unwrap(), 0..24 * 24);
        assert!(c.partial_opacity > 0 && c.layered == c.partial_opacity);
    }
}
