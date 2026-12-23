//! The `scrub` script: seeks and drags over the cuts timeline as an editor scrubbing would,
//! measured from each request to the exact picture on screen.
//!
//! A run makes the same requests every time (a seeded generator):
//! - a **cold** pass touching every file once (first resolution and decoder opens);
//! - **isolated** warm exact seeks, each waited for, at random frames;
//! - **gestures** at 30 and 60 requests a second: random jumps around a point, forward and
//!   reverse sweeps across cuts at half to eight times real-time speed, and short reversals
//!   back and forth across a cut. Each ends with a release one input interval after the
//!   last move; the run then waits for the exact final picture;
//! - **long drags** over seconds of timeline, judged by what was on screen meanwhile
//!   ([`crate::drags`]).
//!
//! The engine's interaction trace tells what each request cost and when its picture was on
//! screen (sink submission, headless); [`assess`] turns it into latencies, preview rates and
//! failures (a missing or wrong final picture).

use fc_core::FrameRate;
use fc_playback::trace::{
    DecoderUse, Fate, Interaction, InteractionSummary, summarize_interactions,
};
use serde::{Deserialize, Serialize};

/// splitmix64: a small seeded generator, so every run asks for the same frames.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `lo..=hi`; `lo` when the range is empty.
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi - lo + 1) as u64) as i64
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What a gesture does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Random positions within three seconds of a point.
    Jumps,
    /// Forward across a cut at half to eight times real-time speed.
    Forward,
    /// Backward across a cut, the same speeds.
    Reverse,
    /// Back and forth across a cut every six moves, at one or two times real time.
    Reversals,
}

pub const KINDS: [Kind; 4] = [Kind::Jumps, Kind::Forward, Kind::Reverse, Kind::Reversals];

/// Input rates gestures are made at (pointer moves per second).
pub const RATES_HZ: [u32; 2] = [30, 60];
/// Isolated exact seeks per run.
pub const ISOLATED: usize = 120;
/// Gestures of each kind at each rate: 15 x 4 kinds x 2 rates = 120 release points.
pub const PER_KIND_AND_RATE: usize = 15;
/// Moves per gesture.
pub const TICKS: usize = 24;
/// Speeds of sweeps, in multiples of real time.
const SPEEDS: [f64; 5] = [0.5, 1.0, 2.0, 4.0, 8.0];

#[derive(Debug, Clone, PartialEq)]
pub struct Gesture {
    pub kind: Kind,
    pub hz: u32,
    /// Timeline frame asked for at each move.
    pub targets: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub cold: Vec<i64>,
    pub isolated: Vec<i64>,
    pub gestures: Vec<Gesture>,
}

/// The requests of a run over a timeline of `frames` frames at `rate` whose shots start at
/// `starts` (frame indices, the first at 0): a cold pass over the first `files` shots (one per
/// file), then isolated seeks and shuffled gestures.
pub fn plan(frames: i64, starts: &[i64], files: usize, rate: FrameRate, seed: u64) -> Plan {
    let mut rng = Rng::new(seed);
    let last = (frames - 1).max(0);
    let fps = rate.as_f64();
    let clamp = |f: f64| (f.floor() as i64).clamp(0, last);
    let cold = starts
        .iter()
        .take(files)
        .map(|&s| (s + 5).min(last))
        .collect();
    let isolated = (0..ISOLATED).map(|_| rng.range(0, last)).collect();
    let cuts: Vec<i64> = starts
        .iter()
        .skip(1)
        .copied()
        .filter(|&c| c < last)
        .collect();
    let mut gestures = Vec::new();
    for kind in KINDS {
        for hz in RATES_HZ {
            for n in 0..PER_KIND_AND_RATE {
                let cut = if cuts.is_empty() {
                    last / 2
                } else {
                    cuts[rng.range(0, cuts.len() as i64 - 1) as usize]
                };
                let speed = SPEEDS[n % SPEEDS.len()];
                let step = speed * fps / f64::from(hz);
                // The cut is crossed somewhere in the middle of the sweep.
                let lead = step * TICKS as f64 * (0.2 + 0.6 * rng.unit());
                let targets = match kind {
                    Kind::Jumps => {
                        let span = (3.0 * fps) as i64;
                        let center = rng.range(span, last - span);
                        (0..TICKS)
                            .map(|_| (center + rng.range(-span, span)).clamp(0, last))
                            .collect()
                    }
                    Kind::Forward => {
                        let start = cut as f64 - lead;
                        (0..TICKS).map(|k| clamp(start + step * k as f64)).collect()
                    }
                    Kind::Reverse => {
                        let start = cut as f64 + lead;
                        (0..TICKS).map(|k| clamp(start - step * k as f64)).collect()
                    }
                    Kind::Reversals => {
                        let speed = if n.is_multiple_of(2) { 1.0 } else { 2.0 };
                        let step = speed * fps / f64::from(hz);
                        let mut p = cut as f64 - 3.0 * step;
                        let mut dir = 1.0;
                        (0..TICKS)
                            .map(|k| {
                                if k > 0 && k.is_multiple_of(6) {
                                    dir = -dir;
                                }
                                p += dir * step;
                                clamp(p)
                            })
                            .collect()
                    }
                };
                gestures.push(Gesture { kind, hz, targets });
            }
        }
    }
    // Interleave kinds and rates, so neither drifts with the machine's temperature.
    for i in (1..gestures.len()).rev() {
        let j = rng.range(0, i as i64) as usize;
        gestures.swap(i, j);
    }
    Plan {
        cold,
        isolated,
        gestures,
    }
}

/// One exact seek the run waited for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekRun {
    pub id: u64,
}

/// One gesture as run: its requests are ids `first_id..=last_id` (the last one may be the
/// release itself).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GestureRun {
    pub kind: Kind,
    pub hz: u32,
    pub first_id: u64,
    pub last_move_id: u64,
    pub last_id: u64,
    pub final_index: i64,
    /// One input interval after the last move, on the interaction trace's clock.
    pub release_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Latency {
    pub n: u32,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

impl Latency {
    pub fn of(mut v: Vec<f64>) -> Latency {
        if v.is_empty() {
            return Latency::default();
        }
        v.sort_by(f64::total_cmp);
        let at = |p: f64| v[(((v.len() - 1) as f64 * p).round() as usize).min(v.len() - 1)];
        Latency {
            n: v.len() as u32,
            p50_ms: at(0.5),
            p95_ms: at(0.95),
            max_ms: v[v.len() - 1],
            mean_ms: v.iter().sum::<f64>() / v.len() as f64,
        }
    }
}

/// Isolated seeks: request to exact picture, and the decoder work per seek.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SeekStats {
    pub seeks: u32,
    pub latency: Latency,
    /// Never shown, or shown wrong.
    pub missing: u32,
    pub inexact: u32,
    pub frames_per_seek: f64,
    pub hidden_per_seek: f64,
    pub packets_per_seek: f64,
    pub decoder_seeks_per_seek: f64,
    /// Seeks that needed a new or switched decoder.
    pub decoder_opens: u32,
}

/// Gestures: release to exact picture, and what was shown while dragging.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseStats {
    pub gestures: u32,
    /// From the release (one input interval after the last move) until the exact final
    /// picture is on screen to stay; 0 when it already was.
    pub release_to_exact: Latency,
    /// From the last move's request until then.
    pub last_move_to_exact: Latency,
    /// Pictures shown per second while dragging, over all gestures.
    pub preview_fps: f64,
    /// The longest wait for a new picture while dragging, per gesture (from the first move
    /// to the release).
    pub preview_gap: Latency,
    /// Gestures whose final picture never came, or came wrong (another frame shown last, or
    /// not the frame displayed at the target).
    pub missing: u32,
    pub wrong: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Assessment {
    pub cold: SeekStats,
    pub isolated: SeekStats,
    pub release: ReleaseStats,
    pub release_30hz: ReleaseStats,
    pub release_60hz: ReleaseStats,
    pub release_by_kind: Vec<(Kind, ReleaseStats)>,
    /// Every request made by gestures (moves and releases).
    pub gesture_requests: InteractionSummary,
    pub isolated_requests: InteractionSummary,
    /// What fails the run.
    pub failures: Vec<String>,
}

/// Finds request `id` in `records` (consecutive ids, oldest first).
fn find(records: &[Interaction], id: u64) -> Option<&Interaction> {
    let first = records.first()?.id;
    records.get(usize::try_from(id.checked_sub(first)?).ok()?)
}

fn range(records: &[Interaction], first: u64, last: u64) -> &[Interaction] {
    let Some(start) = records.first().map(|r| r.id) else {
        return &[];
    };
    let lo = (first.saturating_sub(start) as usize).min(records.len());
    let hi = ((last + 1).saturating_sub(start) as usize).clamp(lo, records.len());
    &records[lo..hi]
}

fn seek_stats(
    records: &[Interaction],
    runs: &[SeekRun],
    what: &str,
    out: &mut Vec<String>,
) -> SeekStats {
    let mut s = SeekStats {
        seeks: runs.len() as u32,
        ..SeekStats::default()
    };
    let mut latency = Vec::new();
    let (mut frames, mut hidden, mut packets, mut seeks) = (0u64, 0u64, 0u64, 0u64);
    for run in runs {
        let Some(r) = find(records, run.id).filter(|r| r.shown_ms.is_some()) else {
            s.missing += 1;
            out.push(format!(
                "{what} request {} never reached the screen",
                run.id
            ));
            continue;
        };
        latency.extend(r.latency_ms());
        if r.exact != Some(true) {
            s.inexact += 1;
            out.push(format!(
                "{what} request {} (frame {}) showed pts {:?} ms for target {:?} ms (next {:?})",
                r.id, r.index, r.pts_ms, r.target_ms, r.next_pts_ms
            ));
        }
        frames += u64::from(r.frames);
        hidden += u64::from(r.hidden);
        packets += u64::from(r.packets);
        seeks += u64::from(r.seeks);
        if matches!(r.decoder, DecoderUse::Opened | DecoderUse::Switched) {
            s.decoder_opens += 1;
        }
    }
    s.latency = Latency::of(latency);
    if !runs.is_empty() {
        let n = runs.len() as f64;
        s.frames_per_seek = frames as f64 / n;
        s.hidden_per_seek = hidden as f64 / n;
        s.packets_per_seek = packets as f64 / n;
        s.decoder_seeks_per_seek = seeks as f64 / n;
    }
    s
}

/// One gesture's outcome.
#[derive(Debug, Clone, Default, PartialEq)]
struct Release {
    to_exact: Option<f64>,
    from_move: Option<f64>,
    previews: u32,
    drag_ms: f64,
    max_gap_ms: f64,
    missing: bool,
    wrong: Option<String>,
}

fn release(records: &[Interaction], g: &GestureRun) -> Release {
    let list = range(records, g.first_id, g.last_id);
    let first_submit = list.first().map_or(g.release_ms, |r| r.submit_ms);
    let mut shown: Vec<&Interaction> = list.iter().filter(|r| r.shown_ms.is_some()).collect();
    shown.sort_by(|a, b| {
        a.shown_ms
            .unwrap_or(0.0)
            .total_cmp(&b.shown_ms.unwrap_or(0.0))
    });
    let mut out = Release {
        drag_ms: (g.release_ms - first_submit).max(0.0),
        ..Release::default()
    };
    // While dragging: what was shown before the release, and the longest wait.
    let mut last = first_submit;
    for r in shown
        .iter()
        .filter(|r| r.shown_ms.unwrap_or(0.0) < g.release_ms)
    {
        let at = r.shown_ms.unwrap_or(0.0);
        out.previews += 1;
        out.max_gap_ms = out.max_gap_ms.max(at - last);
        last = at;
    }
    out.max_gap_ms = out.max_gap_ms.max(g.release_ms - last);
    // The final picture: the trailing run of shows of the final frame.
    let tail: Vec<&&Interaction> = shown
        .iter()
        .rev()
        .take_while(|r| r.index == g.final_index && r.fate != Fate::Failed)
        .collect();
    let Some(settled) = tail.last() else {
        match shown.last() {
            Some(r) if r.index != g.final_index => {
                out.wrong = Some(format!(
                    "gesture ending at frame {} (requests {}..={}) last showed frame {}",
                    g.final_index, g.first_id, g.last_id, r.index
                ));
            }
            _ => out.missing = true,
        }
        return out;
    };
    if tail.iter().any(|r| r.exact != Some(true)) {
        out.wrong = Some(format!(
            "gesture ending at frame {} (requests {}..={}): final picture not exact",
            g.final_index, g.first_id, g.last_id
        ));
    }
    let at = settled.shown_ms.unwrap_or(0.0);
    out.to_exact = Some((at - g.release_ms).max(0.0));
    out.from_move = find(records, g.last_move_id).map(|m| (at - m.submit_ms).max(0.0));
    out
}

fn release_stats(
    records: &[Interaction],
    gestures: &[&GestureRun],
    out: &mut Vec<String>,
) -> ReleaseStats {
    let mut s = ReleaseStats {
        gestures: gestures.len() as u32,
        ..ReleaseStats::default()
    };
    let (mut to_exact, mut from_move, mut gaps) = (Vec::new(), Vec::new(), Vec::new());
    let (mut previews, mut drag_ms) = (0u64, 0.0);
    for g in gestures {
        let r = release(records, g);
        if r.missing {
            s.missing += 1;
            out.push(format!(
                "gesture ending at frame {} (requests {}..={}): final picture never shown",
                g.final_index, g.first_id, g.last_id
            ));
        }
        if let Some(w) = r.wrong {
            s.wrong += 1;
            out.push(w);
        }
        to_exact.extend(r.to_exact);
        from_move.extend(r.from_move);
        gaps.push(r.max_gap_ms);
        previews += u64::from(r.previews);
        drag_ms += r.drag_ms;
    }
    s.release_to_exact = Latency::of(to_exact);
    s.last_move_to_exact = Latency::of(from_move);
    s.preview_gap = Latency::of(gaps);
    if drag_ms > 0.0 {
        s.preview_fps = previews as f64 * 1000.0 / drag_ms;
    }
    s
}

/// Judges a run from its interaction trace (`records`, consecutive ids, oldest first).
pub fn assess(
    records: &[Interaction],
    cold: &[SeekRun],
    isolated: &[SeekRun],
    gestures: &[GestureRun],
) -> Assessment {
    let mut failures = Vec::new();
    let mut ignored = Vec::new();
    let cold_stats = seek_stats(records, cold, "cold", &mut ignored);
    let isolated_stats = seek_stats(records, isolated, "isolated", &mut failures);
    let all: Vec<&GestureRun> = gestures.iter().collect();
    let release = release_stats(records, &all, &mut failures);
    let rate = |hz| -> Vec<&GestureRun> { gestures.iter().filter(|g| g.hz == hz).collect() };
    let mut quiet = Vec::new();
    let release_30hz = release_stats(records, &rate(30), &mut quiet);
    let release_60hz = release_stats(records, &rate(60), &mut quiet);
    let release_by_kind = KINDS
        .iter()
        .map(|&k| {
            let of: Vec<&GestureRun> = gestures.iter().filter(|g| g.kind == k).collect();
            (k, release_stats(records, &of, &mut quiet))
        })
        .collect();
    let requests_of = |ranges: &mut dyn Iterator<Item = (u64, u64)>| -> InteractionSummary {
        let mut list: Vec<Interaction> = Vec::new();
        let mut parts = Vec::new();
        for (a, b) in ranges {
            let part = range(records, a, b);
            parts.push(summarize_interactions(part));
            list.extend(part.iter().cloned());
        }
        // Fates are decided within each gesture (its last request is not superseded by the
        // next gesture's first), then added up; latencies over every request.
        let mut s = summarize_interactions(&list);
        s.replaced = parts.iter().map(|p| p.replaced).sum();
        s.discarded = parts.iter().map(|p| p.discarded).sum();
        s.shown = parts.iter().map(|p| p.shown).sum();
        s.pending = parts.iter().map(|p| p.pending).sum();
        s.failed = parts.iter().map(|p| p.failed).sum();
        s.previews = parts.iter().map(|p| p.previews).sum();
        s.cancelled = parts.iter().map(|p| p.cancelled).sum();
        s
    };
    let gesture_requests = requests_of(&mut gestures.iter().map(|g| (g.first_id, g.last_id)));
    let isolated_requests = requests_of(&mut isolated.iter().map(|s| (s.id, s.id)));
    Assessment {
        cold: cold_stats,
        isolated: isolated_stats,
        release,
        release_30hz,
        release_60hz,
        release_by_kind,
        gesture_requests,
        isolated_requests,
        failures,
    }
}

/// What a scrub run measured. Saved as `traces/<label>.scrub.json`, with its interaction
/// trace as `traces/<label>.interactions.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrubReport {
    pub label: String,
    pub script: String,
    pub fps: f64,
    pub adapter: String,
    pub profile: String,
    pub power_source: String,
    pub seed: u64,
    /// How gestures were sent: `seek` (every move an exact seek, as the app did before scrub
    /// intents) or `scrub`.
    pub mode: String,
    /// Process CPU in cores (1.0 = one core busy) during isolated seeks and gestures.
    pub cpu_cores_isolated: Option<f64>,
    pub cpu_cores_gestures: Option<f64>,
    pub wall_seconds: f64,
    pub assessment: Assessment,
    /// The long drags (see [`crate::drags`]).
    pub drags: crate::drags::DragReport,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn starts() -> Vec<i64> {
        (0..30).map(|i| i * 72).collect()
    }

    #[test]
    fn plans_are_seeded_and_cover_every_kind_and_rate() {
        let rate = FrameRate::FPS_24;
        let a = plan(2160, &starts(), 9, rate, 1);
        assert_eq!(a, plan(2160, &starts(), 9, rate, 1));
        assert_ne!(a, plan(2160, &starts(), 9, rate, 2));
        assert_eq!(a.cold.len(), 9);
        assert_eq!(a.isolated.len(), ISOLATED);
        assert_eq!(
            a.gestures.len(),
            KINDS.len() * RATES_HZ.len() * PER_KIND_AND_RATE
        );
        assert!(a.gestures.len() >= 100 && a.isolated.len() >= 100);
        for k in KINDS {
            for hz in RATES_HZ {
                let n = a
                    .gestures
                    .iter()
                    .filter(|g| g.kind == k && g.hz == hz)
                    .count();
                assert_eq!(n, PER_KIND_AND_RATE);
            }
        }
        for g in &a.gestures {
            assert_eq!(g.targets.len(), TICKS);
            assert!(g.targets.iter().all(|&t| (0..2160).contains(&t)));
            let rising = g.targets.windows(2).filter(|w| w[1] > w[0]).count();
            let falling = g.targets.windows(2).filter(|w| w[1] < w[0]).count();
            match g.kind {
                Kind::Forward => assert_eq!(falling, 0, "{g:?}"),
                Kind::Reverse => assert_eq!(rising, 0, "{g:?}"),
                Kind::Reversals => assert!(rising > 0 && falling > 0, "{g:?}"),
                Kind::Jumps => {}
            }
        }
        // Every sweep and reversal crosses a cut.
        let crossing = a
            .gestures
            .iter()
            .filter(|g| g.kind != Kind::Jumps)
            .filter(|g| {
                let (lo, hi) = (
                    g.targets.iter().min().unwrap(),
                    g.targets.iter().max().unwrap(),
                );
                starts().iter().any(|c| lo < c && c <= hi)
            })
            .count();
        assert_eq!(crossing, 90);
    }

    fn shown(id: u64, index: i64, submit_ms: f64, shown_ms: f64) -> Interaction {
        Interaction {
            id,
            index,
            submit_ms,
            start_ms: Some(submit_ms),
            decoded_ms: Some(shown_ms),
            shown_ms: Some(shown_ms),
            fate: Fate::Shown,
            exact: Some(true),
            frames: 3,
            ..Interaction::default()
        }
    }

    fn waiting(id: u64, index: i64, submit_ms: f64) -> Interaction {
        Interaction {
            id,
            index,
            submit_ms,
            ..Interaction::default()
        }
    }

    #[test]
    fn releases_measure_until_the_final_picture_stays() {
        // Moves to 10, 20, 30 every 33 ms; 10 shown while dragging, 20 never, 30 after the
        // release at 99 ms.
        let records = vec![
            shown(1, 10, 0.0, 20.0),
            waiting(2, 20, 33.0),
            shown(3, 30, 66.0, 130.0),
        ];
        let g = GestureRun {
            kind: Kind::Forward,
            hz: 30,
            first_id: 1,
            last_move_id: 3,
            last_id: 3,
            final_index: 30,
            release_ms: 99.0,
        };
        let a = assess(&records, &[], &[], &[g]);
        assert!(a.failures.is_empty(), "{:?}", a.failures);
        let r = &a.release;
        assert_eq!(
            (r.release_to_exact.p50_ms, r.last_move_to_exact.p50_ms),
            (31.0, 64.0)
        );
        // One preview over 99 ms; the longest wait was from 20 ms to the release.
        assert_eq!(r.preview_gap.max_ms, 79.0);
        assert!((r.preview_fps - 1000.0 / 99.0).abs() < 1e-9);
        assert_eq!(a.release_30hz.gestures, 1);
        assert_eq!(a.release_60hz.gestures, 0);
        assert_eq!(
            (a.gesture_requests.shown, a.gesture_requests.replaced),
            (2, 1)
        );

        // Shown before the release: zero from the release.
        let early = vec![shown(1, 10, 0.0, 20.0), shown(2, 30, 33.0, 60.0)];
        let g2 = GestureRun {
            last_move_id: 2,
            last_id: 2,
            ..g
        };
        let a = assess(&early, &[], &[], &[g2]);
        assert_eq!(a.release.release_to_exact.max_ms, 0.0);
        assert_eq!(a.release.last_move_to_exact.max_ms, 27.0);

        // Another frame shown after the final one: wrong. Nothing shown: missing.
        let stale = vec![shown(1, 30, 0.0, 20.0), shown(2, 10, 33.0, 60.0)];
        let g3 = GestureRun {
            last_move_id: 1,
            last_id: 2,
            ..g
        };
        let a = assess(&stale, &[], &[], &[g3]);
        assert_eq!((a.release.wrong, a.failures.len()), (1, 1));
        let none = vec![waiting(1, 30, 0.0)];
        let g4 = GestureRun {
            last_move_id: 1,
            last_id: 1,
            ..g
        };
        let a = assess(&none, &[], &[], &[g4]);
        assert_eq!(a.release.missing, 1);
    }

    #[test]
    fn isolated_seeks_report_latency_work_and_failures() {
        let mut slow = shown(2, 50, 100.0, 180.0);
        slow.hidden = 20;
        slow.frames = 22;
        slow.decoder = DecoderUse::Opened;
        let mut wrong = shown(3, 60, 200.0, 210.0);
        wrong.exact = Some(false);
        let records = vec![shown(1, 40, 0.0, 10.0), slow, wrong, waiting(4, 70, 300.0)];
        let runs: Vec<SeekRun> = (1..=4).map(|id| SeekRun { id }).collect();
        let a = assess(&records, &[], &runs, &[]);
        let s = &a.isolated;
        assert_eq!(
            (s.seeks, s.missing, s.inexact, s.decoder_opens),
            (4, 1, 1, 1)
        );
        assert_eq!((s.latency.n, s.latency.max_ms), (3, 80.0));
        assert_eq!(s.hidden_per_seek, 5.0);
        assert_eq!(a.failures.len(), 2, "{:?}", a.failures);
        // Cold seeks are reported, never failures.
        let a = assess(&records, &runs, &[], &[]);
        assert_eq!(a.cold.missing, 1);
        assert!(a.failures.is_empty());
    }
}
