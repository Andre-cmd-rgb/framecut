//! Playback traces: one record per presented frame, and a summary for comparing runs.
//!
//! Traces are written as JSON lines. The bench saves a summary next to each trace and fails
//! a change that adds dropped frames or energy compared with the last saved run.
//!
//! Recording a frame allocates nothing: names (source file, decode path, profile) are shared
//! strings the engine interns once.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// One presented timeline frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    /// Timeline frame index.
    pub index: i64,
    /// When the frame was due on the timeline, in ms.
    pub due_ms: f64,
    /// Clock time when it was handed to the sink, in ms.
    pub clock_ms: f64,
    /// `clock_ms - due_ms`.
    pub late_ms: f64,
    /// Wall time since the trace started, in ms.
    pub wall_ms: f64,
    /// Frames not shown right before this one: dropped because they were already late, or
    /// never decoded because the decoder skipped ahead after a stall (see `skipped_before`).
    pub dropped_before: u32,
    /// Frames still queued after this one was taken.
    pub queue_depth: u32,
    pub decode_ms: f64,
    pub present_ms: f64,
    pub zero_copy: bool,
    pub proxy: bool,
    /// Source file name; empty for gaps.
    pub source: Arc<str>,
    /// Decode path, e.g. `hw:d3d11va` or `sw:8`.
    pub decode_path: Arc<str>,
    pub profile: Arc<str>,
    pub error: Option<String>,
    /// The first frame after a start, seek or edit that restarted playback: not continuous
    /// with the frame before.
    #[serde(default)]
    pub starts_run: bool,
    /// Of `dropped_before`, the frames the decoder skipped without decoding: it had fallen
    /// behind the clock after a stall and moved on to the frame due next.
    #[serde(default)]
    pub skipped_before: u32,
    /// Playback was at risk when this frame was shown (see [`crate::PlaybackHealth`]).
    #[serde(default)]
    pub at_risk: bool,
    /// The viewer rendered this frame at reduced preview quality.
    #[serde(default)]
    pub reduced: bool,
    /// Of `decode_ms`, the time spent resolving the clip's media to a file (the resolver may
    /// probe files the first time it sees them).
    #[serde(default)]
    pub resolve_ms: f64,
    /// Of `present_ms`, waiting for the GPU device's lock (shared with decoders).
    #[serde(default)]
    pub lock_wait_ms: f64,
    /// Of `present_ms`, handing the work to the GPU (flush or present call).
    #[serde(default)]
    pub submit_ms: f64,
    /// The picture was on screen already (a 24 fps picture held on a 60 fps timeline, a still
    /// title), so nothing was drawn.
    #[serde(default)]
    pub reused: bool,
    /// Layers drawn over each other, and the distinct shots decoded for them.
    #[serde(default)]
    pub layers: u32,
    #[serde(default)]
    pub runs: u32,
}

/// Aggregates for one run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TraceSummary {
    pub frames: u32,
    /// Frames not shown: dropped late, or skipped by the decoder (`skipped`).
    pub dropped: u32,
    /// Times a frame wasn't decoded at its due time during continuous playback. The frames it
    /// holds up count with it, until one is shown in its own time again; the first frame after
    /// a start, seek or edit doesn't count.
    pub underflows: u32,
    /// Presented more than half a frame interval late.
    pub late_frames: u32,
    pub p50_late_ms: f64,
    pub p95_late_ms: f64,
    pub max_late_ms: f64,
    pub p95_decode_ms: f64,
    pub max_decode_ms: f64,
    pub p95_present_ms: f64,
    /// Wall-clock gaps between consecutive presents longer than 1.5 frame intervals (visible
    /// hitches), within continuous playback: a pause, seek or edit in between doesn't count.
    pub hitches: u32,
    pub frame_interval_ms: f64,
    pub duration_s: f64,
    pub zero_copy_frames: u32,
    pub errors: u32,
    pub profiles: Vec<String>,
    /// Of `dropped`, frames the decoder skipped without decoding after a stall.
    #[serde(default)]
    pub skipped: u32,
    /// Times playback became at risk.
    #[serde(default)]
    pub risk_entries: u32,
    /// Frames shown while at risk.
    #[serde(default)]
    pub at_risk_frames: u32,
    /// Frames rendered at reduced preview quality.
    #[serde(default)]
    pub reduced_frames: u32,
    /// The longest a frame's decode waited for the resolver.
    #[serde(default)]
    pub max_resolve_ms: f64,
    /// The longest present, and the longest wait for the GPU device's lock and to submit.
    #[serde(default)]
    pub max_present_ms: f64,
    #[serde(default)]
    pub max_lock_wait_ms: f64,
    #[serde(default)]
    pub max_submit_ms: f64,
    /// Frames whose picture was on screen already, so nothing was drawn.
    #[serde(default)]
    pub reused_frames: u32,
    /// The most layers in one frame, and the most shots decoded for one.
    #[serde(default)]
    pub max_layers: u32,
    #[serde(default)]
    pub max_runs: u32,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

/// Events a trace keeps: about 18 minutes at 60 fps. Older ones are dropped, so an app left
/// playing for hours doesn't grow without bound.
pub const MAX_EVENTS: usize = 1 << 16;

#[derive(Debug)]
pub(crate) struct Recorder {
    pub start: Instant,
    /// Whether anyone will read `events`; if not, none are kept.
    pub keeps_frames: bool,
    pub events: Vec<TraceEvent>,
    pub underflows: u32,
    pub risk_entries: u32,
    pub frame_interval_ms: f64,
    /// Engine run of the last recorded frame, to mark where runs start.
    pub last_run: Option<u64>,
}

impl Recorder {
    pub fn new(frame_interval_ms: f64, keeps_frames: bool) -> Recorder {
        Recorder {
            start: Instant::now(),
            keeps_frames,
            events: Vec::new(),
            underflows: 0,
            risk_entries: 0,
            frame_interval_ms,
            last_run: None,
        }
    }

    pub fn push(&mut self, event: TraceEvent) {
        if self.events.len() >= MAX_EVENTS {
            // Drop the oldest quarter at once rather than shifting on every frame.
            self.events.drain(..MAX_EVENTS / 4);
        }
        self.events.push(event);
    }

    pub fn summary(&self) -> TraceSummary {
        TraceSummary {
            risk_entries: self.risk_entries,
            ..summarize(&self.events, self.underflows, self.frame_interval_ms)
        }
    }
}

/// Summarizes events from one continuous run.
pub fn summarize(events: &[TraceEvent], underflows: u32, frame_interval_ms: f64) -> TraceSummary {
    let mut late: Vec<f64> = events.iter().map(|e| e.late_ms).collect();
    let mut decode: Vec<f64> = events.iter().map(|e| e.decode_ms).collect();
    let mut present: Vec<f64> = events.iter().map(|e| e.present_ms).collect();
    for v in [&mut late, &mut decode, &mut present] {
        v.sort_by(f64::total_cmp);
    }
    let hitches = events
        .windows(2)
        .filter(|w| !w[1].starts_run && w[1].index == w[0].index + 1 + w[1].dropped_before as i64)
        .filter(|w| w[1].wall_ms - w[0].wall_ms > frame_interval_ms * 1.5)
        .count() as u32;
    let mut profiles: Vec<String> = events.iter().map(|e| e.profile.to_string()).collect();
    profiles.dedup();
    // Entries from the events alone; the recorder also counts the ones that happened
    // between frames.
    let risk_entries = events
        .windows(2)
        .filter(|w| w[1].at_risk && !w[0].at_risk)
        .count() as u32
        + u32::from(events.first().is_some_and(|e| e.at_risk));
    TraceSummary {
        frames: events.len() as u32,
        dropped: events.iter().map(|e| e.dropped_before).sum(),
        underflows,
        late_frames: events
            .iter()
            .filter(|e| e.late_ms > frame_interval_ms / 2.0)
            .count() as u32,
        p50_late_ms: percentile(&late, 0.5),
        p95_late_ms: percentile(&late, 0.95),
        max_late_ms: late.last().copied().unwrap_or(0.0),
        p95_decode_ms: percentile(&decode, 0.95),
        max_decode_ms: decode.last().copied().unwrap_or(0.0),
        p95_present_ms: percentile(&present, 0.95),
        hitches,
        frame_interval_ms,
        duration_s: events.last().map_or(0.0, |e| e.wall_ms - events[0].wall_ms) / 1000.0,
        zero_copy_frames: events.iter().filter(|e| e.zero_copy).count() as u32,
        errors: events.iter().filter(|e| e.error.is_some()).count() as u32,
        profiles,
        skipped: events.iter().map(|e| e.skipped_before).sum(),
        risk_entries,
        at_risk_frames: events.iter().filter(|e| e.at_risk).count() as u32,
        reduced_frames: events.iter().filter(|e| e.reduced).count() as u32,
        max_resolve_ms: events.iter().map(|e| e.resolve_ms).fold(0.0, f64::max),
        max_present_ms: present.last().copied().unwrap_or(0.0),
        max_lock_wait_ms: events.iter().map(|e| e.lock_wait_ms).fold(0.0, f64::max),
        max_submit_ms: events.iter().map(|e| e.submit_ms).fold(0.0, f64::max),
        reused_frames: events.iter().filter(|e| e.reused).count() as u32,
        max_layers: events.iter().map(|e| e.layers).max().unwrap_or(0),
        max_runs: events.iter().map(|e| e.runs).max().unwrap_or(0),
    }
}

/// Writes events as JSON lines.
pub fn write_jsonl(events: &[TraceEvent], path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    for e in events {
        serde_json::to_writer(&mut f, e)?;
        f.write_all(b"\n")?;
    }
    f.flush()
}

// ----------------------------------------------------------------------------------------
// Interactions: seeks and scrubs, apart from playback
// ----------------------------------------------------------------------------------------

/// How a decoder was found for a request, for interaction traces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecoderUse {
    /// No decoder was needed (a gap, an offline clip, a picture decoded before and kept) or
    /// none was reached.
    #[default]
    None,
    /// The decoder already open on the file.
    Reused,
    /// One the opener thread prepared ahead.
    Prepared,
    /// An idle decoder switched to the file.
    Switched,
    /// A new decoder.
    Opened,
}

/// What a seek is for. The engine finishes and shows a still already being decoded for an
/// earlier move while the pointer drags, and stops work for earlier requests otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeekIntent {
    /// Show exactly this frame: a click, a step, a jump. Work for earlier requests stops.
    #[default]
    Exact,
    /// The pointer is moving: show this frame as soon as possible. A still already being
    /// decoded for an earlier move is finished and shown on the way (a preview), so a drag
    /// faster than the decoder still shows pictures. Where that would take too long, keyframes
    /// near the playhead are shown instead, and the exact frame once the drag slows down or
    /// stops for a moment. Asking again for the frame wanted or on screen does nothing.
    Dragging,
    /// The drag ended here: show exactly this frame, at once. Preview work for earlier moves
    /// stops; asking for the frame wanted or on screen decodes nothing more.
    Settle,
}

/// What became of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fate {
    /// Not finished when the trace was read: still waiting, decoding or queued.
    #[default]
    Pending,
    /// Its frame was shown.
    Shown,
    /// Replaced by a newer request (or a pause, play or edit) before decoding started.
    Replaced,
    /// Replaced while decoding or queued; the decoder finished it and the frame was thrown
    /// away unseen.
    Discarded,
    /// Decoding failed or there was nothing to show.
    Failed,
    /// Replaced while dragging; its decode was finished and shown on the way, or a picture near
    /// it was.
    Preview,
    /// Decoding stopped early: a newer request, a pause, a play or an edit made it useless.
    Cancelled,
}

/// One seek: when it was asked for, what the decoder did for it and when its frame was shown.
/// Times are milliseconds since the interaction trace started; source times are in
/// milliseconds too, for reading (exactness is decided on exact times).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Interaction {
    /// Increases by one per request.
    pub id: u64,
    /// Timeline frame asked for.
    pub index: i64,
    /// Asked for while playing.
    pub playing: bool,
    #[serde(default)]
    pub intent: SeekIntent,
    pub submit_ms: f64,
    /// When the decode thread started on it.
    #[serde(default)]
    pub start_ms: Option<f64>,
    /// When its frame was decoded (or decoding gave up).
    #[serde(default)]
    pub decoded_ms: Option<f64>,
    /// When the sink had drawn its frame (submitted to the GPU, for a GPU sink).
    #[serde(default)]
    pub shown_ms: Option<f64>,
    /// When decoding noticed it was cancelled.
    #[serde(default)]
    pub cancelled_ms: Option<f64>,
    /// Source file name; empty for a gap or before resolution.
    #[serde(default)]
    pub source: Arc<str>,
    /// Source time wanted: the clip's media time at the frame, on the file's own timeline.
    #[serde(default)]
    pub target_ms: Option<f64>,
    /// Presentation time of the frame decoded, and of the frame after it in the file: the
    /// bracket that proves the answer (`None` after the last frame).
    #[serde(default)]
    pub pts_ms: Option<f64>,
    #[serde(default)]
    pub next_pts_ms: Option<f64>,
    /// The decoded frame is the one displayed at the target: its pts at or before the target
    /// and the next frame's after it. `None` when nothing was decoded.
    #[serde(default)]
    pub exact: Option<bool>,
    /// Pictures decoded for it, including preroll the decoder never returned, and of those
    /// the hidden preroll; packets sent; decoder seeks.
    #[serde(default)]
    pub frames: u32,
    #[serde(default)]
    pub hidden: u32,
    #[serde(default)]
    pub packets: u32,
    #[serde(default)]
    pub seeks: u32,
    #[serde(default)]
    pub decoder: DecoderUse,
    #[serde(default)]
    pub decode_ms: f64,
    #[serde(default)]
    pub resolve_ms: f64,
    #[serde(default)]
    pub fate: Fate,
    #[serde(default)]
    pub error: Option<String>,
    /// The time of the picture that stood in for the exact one while the playhead was dragged
    /// too fast for it, and when the sink had drawn it. What the request took includes it.
    #[serde(default)]
    pub near_pts_ms: Option<f64>,
    #[serde(default)]
    pub near_shown_ms: Option<f64>,
}

impl Interaction {
    /// Milliseconds from the request to its frame on screen.
    pub fn latency_ms(&self) -> Option<f64> {
        self.shown_ms.map(|s| s - self.submit_ms)
    }

    /// Its fate, deciding pending ones once a newer request exists (`superseded`): decoded
    /// but never shown is discarded work; never started is replaced.
    pub fn settled_fate(&self, superseded: bool) -> Fate {
        match self.fate {
            Fate::Pending if superseded => {
                if self.near_shown_ms.is_some() {
                    Fate::Preview
                } else if self.decoded_ms.is_some() {
                    Fate::Discarded
                } else if self.start_ms.is_some() {
                    // Still decoding when a newer one came: its work is thrown away too.
                    Fate::Discarded
                } else {
                    Fate::Replaced
                }
            }
            f => f,
        }
    }
}

/// Requests kept at most: hours of scrubbing would otherwise grow the trace for ever.
pub const MAX_INTERACTIONS: usize = 1 << 13;

/// The bounded interaction trace. Ids are consecutive, so finding one is an index.
#[derive(Debug)]
pub(crate) struct InteractionLog {
    pub start: Instant,
    records: std::collections::VecDeque<Interaction>,
    next_id: u64,
}

impl Default for InteractionLog {
    fn default() -> Self {
        InteractionLog {
            start: Instant::now(),
            records: std::collections::VecDeque::new(),
            next_id: 1,
        }
    }
}

impl InteractionLog {
    pub fn ms(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.start).as_secs_f64() * 1000.0
    }

    /// Records a new request and returns its id.
    pub fn begin(&mut self, index: i64, playing: bool, intent: SeekIntent) -> u64 {
        if self.records.len() >= MAX_INTERACTIONS {
            self.records.drain(..MAX_INTERACTIONS / 4);
        }
        let id = self.next_id;
        self.next_id += 1;
        let submit_ms = self.ms(Instant::now());
        self.records.push_back(Interaction {
            id,
            index,
            playing,
            intent,
            submit_ms,
            ..Interaction::default()
        });
        id
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut Interaction> {
        let first = self.records.front()?.id;
        let i = usize::try_from(id.checked_sub(first)?).ok()?;
        self.records.get_mut(i)
    }

    pub fn get(&self, id: u64) -> Option<&Interaction> {
        let first = self.records.front()?.id;
        let i = usize::try_from(id.checked_sub(first)?).ok()?;
        self.records.get(i)
    }

    pub fn last_id(&self) -> Option<u64> {
        self.records.back().map(|r| r.id)
    }

    pub fn all(&self) -> Vec<Interaction> {
        self.records.iter().cloned().collect()
    }

    /// Starts over, keeping the ids increasing.
    pub fn reset(&mut self) {
        self.records.clear();
        self.start = Instant::now();
    }
}

/// Aggregates for a list of requests (see [`summarize_interactions`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InteractionSummary {
    pub requests: u32,
    pub shown: u32,
    /// Replaced before decoding started.
    pub replaced: u32,
    /// Decoded (or decoding) for nothing: replaced before their frame was shown.
    pub discarded: u32,
    pub failed: u32,
    pub pending: u32,
    /// Replaced while dragging and shown on the way.
    #[serde(default)]
    pub previews: u32,
    /// Stopped while decoding.
    #[serde(default)]
    pub cancelled: u32,
    /// Shown frames that weren't the one displayed at the target.
    pub inexact: u32,
    /// Request to frame on screen, over shown requests.
    pub p50_latency_ms: f64,
    pub p95_latency_ms: f64,
    pub max_latency_ms: f64,
    /// Pictures decoded (hidden preroll included) per request, and of those hidden.
    pub frames_per_request: f64,
    pub hidden_per_request: f64,
    /// Decoder opens (new decoders and switched idle ones) per request.
    pub opens: u32,
}

/// Summarizes requests in id order: every request but the last is superseded by the next.
pub fn summarize_interactions(list: &[Interaction]) -> InteractionSummary {
    let mut s = InteractionSummary {
        requests: list.len() as u32,
        ..InteractionSummary::default()
    };
    let mut latency = Vec::new();
    let (mut frames, mut hidden) = (0u64, 0u64);
    for (i, r) in list.iter().enumerate() {
        match r.settled_fate(i + 1 < list.len()) {
            Fate::Pending => s.pending += 1,
            Fate::Shown => s.shown += 1,
            Fate::Replaced => s.replaced += 1,
            Fate::Discarded => s.discarded += 1,
            Fate::Failed => s.failed += 1,
            Fate::Preview => s.previews += 1,
            Fate::Cancelled => s.cancelled += 1,
        }
        if r.shown_ms.is_some() && r.exact == Some(false) {
            s.inexact += 1;
        }
        latency.extend(r.latency_ms());
        frames += u64::from(r.frames);
        hidden += u64::from(r.hidden);
        if matches!(r.decoder, DecoderUse::Switched | DecoderUse::Opened) {
            s.opens += 1;
        }
    }
    latency.sort_by(f64::total_cmp);
    s.p50_latency_ms = percentile(&latency, 0.5);
    s.p95_latency_ms = percentile(&latency, 0.95);
    s.max_latency_ms = latency.last().copied().unwrap_or(0.0);
    if !list.is_empty() {
        s.frames_per_request = frames as f64 / list.len() as f64;
        s.hidden_per_request = hidden as f64 / list.len() as f64;
    }
    s
}

/// Writes requests as JSON lines.
pub fn write_interactions(list: &[Interaction], path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    for r in list {
        serde_json::to_writer(&mut f, r)?;
        f.write_all(b"\n")?;
    }
    f.flush()
}

/// Shared copies of the few distinct names a trace records, so recording a frame clones a
/// pointer instead of allocating a string.
#[derive(Debug, Default)]
pub(crate) struct Names {
    set: std::collections::HashSet<Arc<str>>,
}

impl Names {
    /// Distinct names kept at most. A timeline uses few files; past this the set starts over
    /// rather than growing for ever.
    const MAX: usize = 1024;

    pub fn get(&mut self, name: &str) -> Arc<str> {
        if let Some(n) = self.set.get(name) {
            return Arc::clone(n);
        }
        if self.set.len() >= Self::MAX {
            self.set.clear();
        }
        let n: Arc<str> = Arc::from(name);
        self.set.insert(Arc::clone(&n));
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(index: i64, wall_ms: f64, late_ms: f64, dropped_before: u32) -> TraceEvent {
        TraceEvent {
            index,
            due_ms: 0.0,
            clock_ms: 0.0,
            late_ms,
            wall_ms,
            dropped_before,
            queue_depth: 2,
            decode_ms: 3.0,
            present_ms: 1.0,
            zero_copy: true,
            proxy: true,
            source: "a.mov".into(),
            decode_path: "hw:d3d11va".into(),
            profile: "PluggedIn".into(),
            error: None,
            starts_run: false,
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

    #[test]
    fn counts_drops_and_hitches() {
        let i = 1000.0 / 24.0;
        let events = vec![
            ev(0, 0.0, 1.0, 0),
            ev(1, i, 1.0, 0),
            ev(3, 3.0 * i, 30.0, 1),
            ev(4, 4.0 * i, 2.0, 0),
        ];
        let s = summarize(&events, 0, i);
        assert_eq!(s.frames, 4);
        assert_eq!(s.dropped, 1);
        assert_eq!(s.late_frames, 1);
        assert_eq!(s.hitches, 1);
        assert_eq!(s.max_late_ms, 30.0);
        assert_eq!(s.duration_s, 4.0 * i / 1000.0);
        assert_eq!((s.skipped, s.risk_entries, s.reduced_frames), (0, 0, 0));
    }

    #[test]
    fn skipped_frames_count_as_dropped_and_keep_runs_continuous() {
        let i = 1000.0 / 60.0;
        // A stall: frames 2..=9 were never shown; the decoder skipped 5 of them.
        let resumed = TraceEvent {
            skipped_before: 5,
            at_risk: true,
            reduced: true,
            ..ev(10, 10.0 * i, 3.0, 8)
        };
        let events = vec![
            ev(0, 0.0, 0.5, 0),
            ev(1, i, 0.5, 0),
            resumed,
            TraceEvent {
                at_risk: true,
                ..ev(11, 11.0 * i, 0.5, 0)
            },
            ev(12, 12.0 * i, 0.5, 0),
        ];
        let s = summarize(&events, 0, i);
        assert_eq!((s.dropped, s.skipped), (8, 5));
        assert_eq!(
            s.hitches, 1,
            "the jump is continuous, and the stall a hitch"
        );
        assert_eq!(
            (s.risk_entries, s.at_risk_frames, s.reduced_frames),
            (1, 2, 1)
        );
    }

    #[test]
    fn a_pause_between_frames_is_not_a_hitch() {
        let i = 1000.0 / 60.0;
        // Paused for five seconds after frame 1, then resumed with frame 2.
        let resumed = TraceEvent {
            starts_run: true,
            ..ev(2, 5000.0, 0.5, 0)
        };
        let events = vec![
            ev(0, 0.0, 0.5, 0),
            ev(1, i, 0.5, 0),
            resumed,
            ev(3, 5000.0 + 2.0 * i, 0.5, 0),
        ];
        assert_eq!(
            summarize(&events, 0, i).hitches,
            1,
            "only the slow frame after the resume"
        );
        // Old traces without the newer fields read as continuous, healthy frames.
        let json = serde_json::to_string(&ev(0, 0.0, 0.0, 0))
            .unwrap()
            .replace(",\"starts_run\":false", "")
            .replace(",\"skipped_before\":0", "")
            .replace(",\"at_risk\":false", "")
            .replace(",\"reduced\":false", "")
            .replace(",\"resolve_ms\":0.0", "")
            .replace(",\"lock_wait_ms\":0.0", "")
            .replace(",\"submit_ms\":0.0", "");
        let old: TraceEvent = serde_json::from_str(&json).unwrap();
        assert!(!old.starts_run && !old.at_risk && !old.reduced && old.skipped_before == 0);
        let summary = serde_json::to_string(&TraceSummary::default())
            .unwrap()
            .replace(",\"skipped\":0", "")
            .replace(",\"risk_entries\":0", "")
            .replace(",\"at_risk_frames\":0", "")
            .replace(",\"reduced_frames\":0", "")
            .replace(",\"max_resolve_ms\":0.0", "")
            .replace(",\"max_present_ms\":0.0", "")
            .replace(",\"max_lock_wait_ms\":0.0", "")
            .replace(",\"max_submit_ms\":0.0", "");
        assert_eq!(
            serde_json::from_str::<TraceSummary>(&summary).unwrap(),
            TraceSummary::default()
        );
    }

    #[test]
    fn percentiles_pick_the_nearest_rank() {
        let sorted: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&sorted, 0.5), 51.0);
        assert_eq!(percentile(&sorted, 0.95), 95.0);
        assert_eq!(percentile(&sorted, 1.0), 100.0);
        assert_eq!(percentile(&[], 0.95), 0.0);
        assert_eq!(summarize(&[], 3, 16.0).underflows, 3);
    }

    #[test]
    fn the_recorder_keeps_the_most_recent_frames() {
        let mut r = Recorder::new(1000.0 / 60.0, true);
        for n in 0..(MAX_EVENTS + 10) as i64 {
            r.push(ev(n, n as f64, 0.0, 0));
        }
        assert!(r.events.len() <= MAX_EVENTS);
        assert_eq!(r.events.last().unwrap().index, (MAX_EVENTS + 9) as i64);
        assert!(r.events.windows(2).all(|w| w[1].index == w[0].index + 1));
    }

    fn request(id: u64, submit_ms: f64) -> Interaction {
        Interaction {
            id,
            index: id as i64,
            submit_ms,
            ..Interaction::default()
        }
    }

    #[test]
    fn interaction_fates_and_latency() {
        let mut log = InteractionLog::default();
        let a = log.begin(10, false, SeekIntent::Exact);
        let b = log.begin(20, false, SeekIntent::Dragging);
        assert_eq!(b, a + 1);
        log.get_mut(a).unwrap().start_ms = Some(1.0);
        assert_eq!(log.get(b).unwrap().index, 20);
        assert_eq!(log.last_id(), Some(b));
        assert!(log.get(b + 1).is_none() && log.get(0).is_none());

        let list = vec![
            // Never started: replaced.
            request(1, 0.0),
            // Decoded, then replaced: discarded.
            Interaction {
                start_ms: Some(1.0),
                decoded_ms: Some(30.0),
                frames: 12,
                hidden: 10,
                decoder: DecoderUse::Opened,
                ..request(2, 0.5)
            },
            Interaction {
                start_ms: Some(31.0),
                decoded_ms: Some(50.0),
                shown_ms: Some(52.0),
                fate: Fate::Shown,
                exact: Some(true),
                frames: 2,
                ..request(3, 20.0)
            },
            // The last one is not superseded: still pending.
            Interaction {
                start_ms: Some(60.0),
                ..request(4, 59.0)
            },
        ];
        let s = summarize_interactions(&list);
        assert_eq!(
            (s.requests, s.replaced, s.discarded, s.shown, s.pending),
            (4, 1, 1, 1, 1)
        );
        assert_eq!((s.p95_latency_ms, s.inexact, s.opens), (32.0, 0, 1));
        assert_eq!((s.frames_per_request, s.hidden_per_request), (3.5, 2.5));
    }

    #[test]
    fn the_interaction_log_is_bounded_and_ids_stay_findable() {
        let mut log = InteractionLog::default();
        let mut last = 0;
        for i in 0..(MAX_INTERACTIONS + 5) {
            last = log.begin(i as i64, false, SeekIntent::Exact);
        }
        assert!(log.all().len() <= MAX_INTERACTIONS);
        assert_eq!(log.get(last).unwrap().index, (MAX_INTERACTIONS + 4) as i64);
        assert!(log.get(1).is_none(), "the oldest were dropped");
        log.reset();
        assert!(log.get(last).is_none());
        assert_eq!(
            log.begin(0, false, SeekIntent::Settle),
            last + 1,
            "ids keep increasing"
        );
        // Old traces without the optional fields still read.
        let json = r#"{"id":3,"index":7,"playing":false,"submit_ms":1.5}"#;
        let r: Interaction = serde_json::from_str(json).unwrap();
        assert_eq!(
            (r.id, r.fate, r.decoder),
            (3, Fate::Pending, DecoderUse::None)
        );
        assert_eq!(r.intent, SeekIntent::Exact);
        // Previews and cancellations count apart.
        let list = vec![
            Interaction {
                fate: Fate::Preview,
                shown_ms: Some(9.0),
                ..request(1, 1.0)
            },
            Interaction {
                fate: Fate::Cancelled,
                start_ms: Some(2.0),
                cancelled_ms: Some(3.0),
                ..request(2, 2.0)
            },
        ];
        let s = summarize_interactions(&list);
        assert_eq!(
            (s.previews, s.cancelled, s.discarded, s.max_latency_ms),
            (1, 1, 0, 8.0)
        );
    }

    /// A move answered with a keyframe on the way was a preview once another replaced it, whatever
    /// else was begun for it. Its exact picture is no slower for it.
    #[test]
    fn moves_answered_with_a_picture_near_them_are_previews() {
        let near = Interaction {
            start_ms: Some(1.0),
            near_pts_ms: Some(500.0),
            near_shown_ms: Some(20.0),
            ..request(1, 0.0)
        };
        assert_eq!(near.settled_fate(true), Fate::Preview);
        assert_eq!(near.settled_fate(false), Fate::Pending);
        let decoded = Interaction {
            decoded_ms: Some(80.0),
            ..near.clone()
        };
        assert_eq!(decoded.settled_fate(true), Fate::Preview);
        let exact = Interaction {
            shown_ms: Some(90.0),
            fate: Fate::Shown,
            exact: Some(true),
            ..decoded
        };
        let s = summarize_interactions(&[near, exact]);
        assert_eq!((s.previews, s.shown, s.pending), (1, 1, 0));
        assert_eq!((s.inexact, s.max_latency_ms), (0, 90.0));
    }

    #[test]
    fn traces_saved_before_compositing_still_load() {
        // One event and one summary as written then.
        let event: TraceEvent = serde_json::from_str(
            r#"{"index":7,"due_ms":116.7,"clock_ms":117.0,"late_ms":0.3,"wall_ms":118.0,
                "dropped_before":0,"queue_depth":6,"decode_ms":2.5,"present_ms":0.4,
                "zero_copy":true,"proxy":true,"source":"a.mov","decode_path":"hw:d3d11va",
                "profile":"PluggedIn","error":null,"starts_run":true}"#,
        )
        .unwrap();
        assert_eq!((event.index, event.reused), (7, false));
        assert_eq!((event.layers, event.runs), (0, 0), "not known");
        let summary: TraceSummary = serde_json::from_str(
            r#"{"frames":1440,"dropped":1,"underflows":0,"late_frames":0,"p50_late_ms":0.2,
                "p95_late_ms":0.9,"max_late_ms":3.0,"p95_decode_ms":4.0,"max_decode_ms":9.0,
                "p95_present_ms":0.5,"hitches":0,"frame_interval_ms":41.7,"duration_s":60.0,
                "zero_copy_frames":1440,"errors":0,"profiles":["PluggedIn"]}"#,
        )
        .unwrap();
        assert_eq!((summary.frames, summary.reused_frames), (1440, 0));
        assert_eq!((summary.max_layers, summary.max_runs), (0, 0));
    }

    #[test]
    fn names_are_shared_not_copied() {
        let mut names = Names::default();
        let a = names.get("a.mov");
        let b = names.get("a.mov");
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(&*names.get("b.mov"), "b.mov");
        // Serialized as plain strings, as before.
        let json = serde_json::to_string(&ev(0, 0.0, 0.0, 0)).unwrap();
        assert!(json.contains("\"source\":\"a.mov\""), "{json}");
    }
}
