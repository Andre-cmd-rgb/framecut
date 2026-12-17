//! Playback traces: one record per presented frame, and a summary for comparing runs.
//!
//! Traces are written as JSON lines. The bench saves a summary next to each trace and fails
//! a change that adds dropped frames or energy compared with the last saved run.

use std::io::Write;
use std::path::Path;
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
    /// Frames dropped right before this one because they were already late.
    pub dropped_before: u32,
    /// Frames still queued after this one was taken.
    pub queue_depth: u32,
    pub decode_ms: f64,
    pub present_ms: f64,
    pub zero_copy: bool,
    pub proxy: bool,
    /// Source file name; empty for gaps.
    pub source: String,
    /// Decode path, e.g. `hw:d3d11va` or `sw:8`.
    pub decode_path: String,
    pub profile: String,
    pub error: Option<String>,
    /// The first frame after a start, seek or edit: not continuous with the frame before.
    #[serde(default)]
    pub starts_run: bool,
}

/// Aggregates for one run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TraceSummary {
    pub frames: u32,
    pub dropped: u32,
    /// Frames still not decoded at their due time during continuous playback (each counted
    /// once; the first frame after a start, seek or edit is not).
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
    pub events: Vec<TraceEvent>,
    pub underflows: u32,
    pub frame_interval_ms: f64,
    /// Engine epoch of the last recorded frame, to mark where runs start.
    pub last_epoch: Option<u64>,
}

impl Recorder {
    pub fn new(frame_interval_ms: f64) -> Recorder {
        Recorder {
            start: Instant::now(),
            events: Vec::new(),
            underflows: 0,
            frame_interval_ms,
            last_epoch: None,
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
        summarize(&self.events, self.underflows, self.frame_interval_ms)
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
    let mut profiles: Vec<String> = events.iter().map(|e| e.profile.clone()).collect();
    profiles.dedup();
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
        // Old traces without the field read as continuous.
        let json = serde_json::to_string(&ev(0, 0.0, 0.0, 0))
            .unwrap()
            .replace(",\"starts_run\":false", "");
        assert!(
            !serde_json::from_str::<TraceEvent>(&json)
                .unwrap()
                .starts_run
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
        let mut r = Recorder::new(1000.0 / 60.0);
        for n in 0..(MAX_EVENTS + 10) as i64 {
            r.push(ev(n, n as f64, 0.0, 0));
        }
        assert!(r.events.len() <= MAX_EVENTS);
        assert_eq!(r.events.last().unwrap().index, (MAX_EVENTS + 9) as i64);
        assert!(r.events.windows(2).all(|w| w[1].index == w[0].index + 1));
    }
}
