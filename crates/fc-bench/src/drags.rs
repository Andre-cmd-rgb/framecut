//! The `scrub` script's long drags: the playhead dragged over seconds of timeline as a person
//! does, fast to get somewhere and slower to find the picture, judged by what was on screen.
//!
//! The short gestures of [`crate::scrub`] tell how soon the exact picture comes after a
//! release. These tell whether the viewer follows the hand meanwhile: how soon a new picture
//! comes, how many come per second, and how far the picture on screen is from the playhead.
//! Everything is computed from what the sink was given and when requests were sent, not from
//! the engine's own trace, so the numbers mean the same whatever the engine does inside.

use fc_core::{FrameRate, Time};
use fc_playback::trace::Interaction;
use serde::{Deserialize, Serialize};

use crate::scrub::{Latency, Rng};

/// Pointer moves per second.
pub const HZ: u32 = 60;
/// Speeds of steady drags, in multiples of real time. A 1000 pixel wide timeline showing a
/// minute moves 60 ms per pixel: 100 pixels a second is six times real time.
pub const SPEEDS: [f64; 8] = [0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0];
/// Moves per steady drag.
const TICKS: usize = 72;

/// How a drag moves.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// At one speed (multiples of real time; negative runs backward).
    Steady(f64),
    /// Fast, held still for a third of a second, and on.
    StopAndGo,
    /// Turning around every quarter of a second at eight times real time.
    Reversals,
    /// Fast at first, then slower and slower until the picture wanted is found.
    Homing,
    /// A press somewhere else on the timeline, and dragging from there at once, at four times
    /// real time. The others start from the picture under the playhead.
    Press,
}

impl Shape {
    /// Whether the playhead only ever moves one way.
    fn one_way(self) -> bool {
        self != Shape::Reversals
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Drag {
    pub shape: Shape,
    /// Where the playhead is when it begins.
    pub start: i64,
    /// The timeline frame at each tick; `None` while the pointer stays on the frame before.
    pub ticks: Vec<Option<i64>>,
}

/// The drags of a run over `frames` frames at `rate`, the same for the same seed.
pub fn plan(frames: i64, rate: FrameRate, seed: u64) -> Vec<Drag> {
    let mut rng = Rng::new(seed ^ 0xD5A6);
    let last = (frames - 1).max(0);
    let per_tick = rate.as_f64() / f64::from(HZ);
    let mut drags = Vec::new();
    let mut add = |shape: Shape, speeds: &[f64], forward: bool| {
        // Offsets from the start, then a start that keeps the whole drag on the timeline.
        let mut at = 0.0;
        let offsets: Vec<f64> = speeds
            .iter()
            .map(|s| {
                at += s * per_tick;
                at
            })
            .collect();
        let reach = offsets.iter().fold(0.0f64, |m, o| m.max(o.abs())).ceil() as i64;
        let free = (last - reach).max(0);
        let start = if forward {
            rng.range(0, free)
        } else {
            last - rng.range(0, free)
        };
        let mut before = Some(start);
        let ticks = offsets
            .iter()
            .map(|o| {
                let f = ((start as f64 + o).floor() as i64).clamp(0, last);
                let moved = before != Some(f);
                before = Some(f);
                moved.then_some(f)
            })
            .collect();
        drags.push(Drag {
            shape,
            start,
            ticks,
        });
    };
    for speed in SPEEDS {
        for signed in [speed, -speed] {
            add(Shape::Steady(signed), &[signed; TICKS], signed > 0.0);
        }
    }
    for dir in [1.0, -1.0] {
        let stop_and_go: Vec<f64> = (0..70)
            .map(|k| {
                if (25..45).contains(&k) {
                    0.0
                } else {
                    16.0 * dir
                }
            })
            .collect();
        add(Shape::StopAndGo, &stop_and_go, dir > 0.0);
        let reversals: Vec<f64> = (0..75)
            .map(|k| if (k / 15) % 2 == 0 { 8.0 } else { -8.0 } * dir)
            .collect();
        add(Shape::Reversals, &reversals, dir > 0.0);
        // Half the speed every ten ticks: 32x down to 0.5x.
        let homing: Vec<f64> = (0..70).map(|k| 32.0 * 0.5f64.powi(k / 10) * dir).collect();
        add(Shape::Homing, &homing, dir > 0.0);
        add(Shape::Press, &[4.0 * dir; TICKS], dir > 0.0);
    }
    for i in (1..drags.len()).rev() {
        let j = rng.range(0, i as i64) as usize;
        drags.swap(i, j);
    }
    drags
}

/// A picture as the sink got it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shown {
    pub at_ms: f64,
    /// Which picture: the shot it was drawn for, and where on the timeline it belongs (the
    /// time asked for, moved by how far the picture's own time is from it). `None` for a gap.
    pub picture: Option<Place>,
    /// It is the picture the drag should end with. Shots of the same file may share it, so it
    /// may have been drawn for another one.
    pub exact: bool,
}

/// A place on the timeline: a shot and a time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    pub shot: usize,
    pub time: Time,
}

/// A drag as run.
#[derive(Debug, Clone, PartialEq)]
pub struct DragRun {
    pub shape: Shape,
    /// When each move was sent and where to.
    pub moves: Vec<(f64, Place)>,
    pub release_ms: f64,
    /// What was on screen when it began, and all pictures from then until the run went on.
    pub before: Option<Place>,
    /// That was the picture the drag should end with already.
    pub before_exact: bool,
    pub shown: Vec<Shown>,
    /// Where the exact picture of the last move belongs, from the file's own picture times.
    pub exact: Place,
    /// Decoder work (pictures out of the decoder) and process CPU, release and exact picture
    /// included.
    pub decoded: u64,
    pub cpu_s: Option<f64>,
    pub wall_s: f64,
}

/// What a set of drags showed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DragStats {
    pub drags: u32,
    pub requests: u32,
    /// From the first move to the first new picture, for drags that showed one.
    pub first_new: Latency,
    /// Different pictures shown per second between the first move and the release.
    pub new_per_second: f64,
    /// The longest time without a new picture between the first move and the release.
    pub longest_wait: Latency,
    /// Seconds of timeline between the picture on screen and the playhead, averaged over the
    /// time dragged while both were in the same shot.
    pub behind_s: f64,
    /// The same over all the time dragged with a picture, whatever its shot: a picture that
    /// stays while the playhead crosses shot after shot is further and further from it.
    #[serde(default)]
    pub away_s: f64,
    /// The same at the moments a new picture came.
    pub distance_s: f64,
    /// Share of the time dragged with a picture of another shot than the playhead's.
    pub other_shot: f64,
    /// Pictures shown that lay further back than the one before while the playhead moved on.
    pub steps_back: u32,
    /// From the release until the exact picture was there to stay; zero when it was already.
    pub release_to_exact: Latency,
    /// Drags that didn't end with the exact picture.
    pub wrong: u32,
    pub decoded_per_request: f64,
    pub cpu_cores: f64,
}

fn seconds(t: Time) -> f64 {
    t.as_secs_f64()
}

/// What one drag showed, added up over several by [`stats`].
#[derive(Debug, Default)]
struct One {
    first_new: Option<f64>,
    new: u32,
    longest_wait: f64,
    /// Milliseconds dragged with a picture of the playhead's shot on screen, and those times
    /// the distance; milliseconds with another shot's.
    same_ms: f64,
    behind: f64,
    other_ms: f64,
    /// Milliseconds dragged with any picture on screen, and those times the distance.
    any_ms: f64,
    away: f64,
    distances: Vec<f64>,
    steps_back: u32,
    to_exact: Option<f64>,
}

fn judge(run: &DragRun) -> One {
    let mut one = One::default();
    let Some(&(first, start)) = run.moves.first() else {
        return one;
    };
    // The drag as a series of moments: a move or a picture, each valid until the next.
    let mut on_screen = run.before;
    let mut playhead = start;
    let mut moves = run.moves.iter().peekable();
    let mut shown = run
        .shown
        .iter()
        .filter(|s| s.at_ms < run.release_ms)
        .peekable();
    let mut now = first;
    let mut last_new = first;
    let forward = run
        .moves
        .last()
        .is_none_or(|(_, end)| end.time >= start.time);
    loop {
        let next_move = moves.peek().map(|m| m.0);
        let next_shown = shown.peek().map(|s| s.at_ms.max(first));
        let at = next_move
            .unwrap_or(run.release_ms)
            .min(next_shown.unwrap_or(run.release_ms))
            .clamp(now, run.release_ms.max(now));
        let away = on_screen.map(|p| seconds(p.time - playhead.time).abs());
        if let Some(away) = away {
            one.any_ms += at - now;
            one.away += (at - now) * away;
        }
        match (on_screen, away) {
            (Some(p), Some(away)) if p.shot == playhead.shot => {
                one.same_ms += at - now;
                one.behind += (at - now) * away;
            }
            _ => one.other_ms += at - now,
        }
        now = at;
        if next_move.is_some_and(|m| next_shown.is_none_or(|s| m <= s)) {
            playhead = moves.next().map_or(playhead, |m| m.1);
        } else if let Some(s) = shown.next() {
            if s.picture == on_screen {
                continue;
            }
            one.new += 1;
            one.first_new.get_or_insert(now - first);
            one.longest_wait = one.longest_wait.max(now - last_new);
            last_new = now;
            if let Some(p) = s.picture {
                if p.shot == playhead.shot {
                    one.distances.push(seconds(p.time - playhead.time).abs());
                }
                let back = on_screen.is_some_and(|was| {
                    was.shot == p.shot && (p.time < was.time) == forward && p.time != was.time
                });
                // The first picture may lie on the other side of what the drag began over.
                if back && one.new > 1 && run.shape.one_way() {
                    one.steps_back += 1;
                }
            }
            on_screen = s.picture;
        } else {
            break;
        }
    }
    one.longest_wait = one.longest_wait.max(run.release_ms - last_new);
    // The exact picture: the last one shown, there since the first of the unbroken run of it.
    let mut since = run.before_exact.then_some(first);
    for s in &run.shown {
        if s.exact {
            since = since.or(Some(s.at_ms));
        } else {
            since = None;
        }
    }
    one.to_exact = since.map(|at| (at - run.release_ms).max(0.0));
    one
}

/// A drag as run, for a closer look: moves and pictures as (ms, shot, timeline seconds), what
/// they amount to and what the engine recorded.
pub fn trace_line(run: &DragRun, requests: &[Interaction]) -> serde_json::Value {
    let place = |ms: f64, p: Option<Place>| match p {
        Some(p) => serde_json::json!([ms, p.shot, seconds(p.time)]),
        None => serde_json::json!([ms]),
    };
    let moves = run.moves.iter().map(|(ms, p)| place(*ms, Some(*p)));
    let shown = run.shown.iter().map(|s| place(s.at_ms, s.picture));
    serde_json::json!({
        "shape": run.shape,
        "stats": stats(&[run]),
        "release_ms": run.release_ms,
        "before": place(0.0, run.before),
        "exact": place(run.release_ms, Some(run.exact)),
        "moves": moves.collect::<Vec<_>>(),
        "shown": shown.collect::<Vec<_>>(),
        "requests": requests,
    })
}

pub fn stats(runs: &[&DragRun]) -> DragStats {
    let mut s = DragStats {
        drags: runs.len() as u32,
        ..DragStats::default()
    };
    let (mut firsts, mut waits, mut exacts, mut distances) = (vec![], vec![], vec![], vec![]);
    let (mut new, mut dragged_ms, mut same_ms, mut behind, mut other_ms) =
        (0u32, 0.0, 0.0, 0.0, 0.0);
    let (mut any_ms, mut away) = (0.0, 0.0);
    let (mut decoded, mut cpu, mut cpu_wall) = (0u64, 0.0, 0.0);
    for run in runs {
        let one = judge(run);
        s.requests += run.moves.len() as u32;
        dragged_ms += run.moves.first().map_or(0.0, |m| run.release_ms - m.0);
        firsts.extend(one.first_new);
        waits.push(one.longest_wait);
        new += one.new;
        same_ms += one.same_ms;
        behind += one.behind;
        any_ms += one.any_ms;
        away += one.away;
        other_ms += one.other_ms;
        distances.extend(one.distances);
        s.steps_back += one.steps_back;
        match one.to_exact {
            Some(ms) => exacts.push(ms),
            None => s.wrong += 1,
        }
        decoded += run.decoded;
        if let Some(c) = run.cpu_s {
            cpu += c;
            cpu_wall += run.wall_s;
        }
    }
    let ratio = |a: f64, b: f64| if b > 0.0 { a / b } else { 0.0 };
    s.first_new = Latency::of(firsts);
    s.longest_wait = Latency::of(waits);
    s.new_per_second = ratio(f64::from(new) * 1000.0, dragged_ms);
    s.behind_s = ratio(behind, same_ms);
    s.away_s = ratio(away, any_ms);
    s.distance_s = ratio(distances.iter().sum(), distances.len() as f64);
    s.other_shot = ratio(other_ms, dragged_ms);
    s.release_to_exact = Latency::of(exacts);
    s.decoded_per_request = ratio(decoded as f64, f64::from(s.requests));
    s.cpu_cores = ratio(cpu, cpu_wall);
    s
}

/// All drags together, and by how they moved.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DragReport {
    pub all: DragStats,
    /// Steady drags of half to twice real time, four to eight times, and faster.
    pub slow: DragStats,
    pub medium: DragStats,
    pub fast: DragStats,
    pub stop_and_go: DragStats,
    pub reversals: DragStats,
    pub homing: DragStats,
    pub press: DragStats,
    pub failures: Vec<String>,
}

pub fn report(runs: &[DragRun]) -> DragReport {
    let of = |wanted: &dyn Fn(Shape) -> bool| {
        stats(&runs.iter().filter(|r| wanted(r.shape)).collect::<Vec<_>>())
    };
    let steady = |lo: f64, hi: f64| {
        of(&move |s| matches!(s, Shape::Steady(x) if x.abs() >= lo && x.abs() <= hi))
    };
    let failures = runs
        .iter()
        .filter(|r| judge(r).to_exact.is_none())
        .map(|r| {
            format!(
                "drag {:?} released at {:.3} s didn't end with the exact picture: {:?} wanted, {:?} shown last",
                r.shape,
                r.moves.last().map_or(0.0, |m| seconds(m.1.time)),
                r.exact,
                r.shown.last().map_or(r.before, |s| s.picture)
            )
        })
        .collect();
    DragReport {
        all: of(&|_| true),
        slow: steady(0.0, 2.0),
        medium: steady(4.0, 8.0),
        fast: steady(16.0, f64::MAX),
        stop_and_go: of(&|s| s == Shape::StopAndGo),
        reversals: of(&|s| s == Shape::Reversals),
        homing: of(&|s| s == Shape::Homing),
        press: of(&|s| s == Shape::Press),
        failures,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms_time(ms: i64) -> Time {
        Time::from_seconds(fc_core::Rational::new(ms, 1000))
    }

    fn at(ms: i64) -> Place {
        Place {
            shot: 0,
            time: ms_time(ms),
        }
    }

    fn shown(at_ms: f64, ms: i64) -> Shown {
        Shown {
            at_ms,
            picture: Some(at(ms)),
            exact: ms == 2990,
        }
    }

    /// Moves to 1000, 2000 and 3000 ms of timeline at 0, 100 and 200 ms, released at 300 ms.
    fn run(shown: Vec<Shown>) -> DragRun {
        DragRun {
            shape: Shape::Steady(10.0),
            moves: vec![(0.0, at(1000)), (100.0, at(2000)), (200.0, at(3000))],
            release_ms: 300.0,
            before: Some(at(500)),
            before_exact: false,
            shown,
            exact: at(2990),
            decoded: 30,
            cpu_s: Some(1.0),
            wall_s: 0.5,
        }
    }

    #[test]
    fn plans_are_seeded_and_stay_on_the_timeline() {
        let rate = FrameRate::FPS_30;
        let a = plan(2700, rate, 1);
        assert_eq!(a, plan(2700, rate, 1));
        assert_ne!(a, plan(2700, rate, 2));
        assert_eq!(a.len(), SPEEDS.len() * 2 + 8);
        for d in &a {
            let targets: Vec<i64> = d.ticks.iter().flatten().copied().collect();
            assert!(targets.iter().all(|t| (0..2700).contains(t)), "{d:?}");
            assert!(!targets.is_empty() && (0..2700).contains(&d.start));
            // A pointer that stays on a frame sends nothing.
            assert!(targets.windows(2).all(|w| w[0] != w[1]), "{d:?}");
            if d.shape.one_way() {
                let up = targets.windows(2).all(|w| w[1] > w[0]);
                let down = targets.windows(2).all(|w| w[1] < w[0]);
                assert!(up || down, "{d:?}");
            }
        }
        // The pause of a stop-and-go is long enough to count as one.
        let stop = a.iter().find(|d| d.shape == Shape::StopAndGo).unwrap();
        let still = stop.ticks.iter().filter(|t| t.is_none()).count();
        assert!(still >= 19, "{stop:?}");
        // Short timelines still work.
        for d in plan(10, rate, 1) {
            assert!(d.ticks.iter().flatten().all(|t| (0..10).contains(t)));
        }
    }

    #[test]
    fn a_frozen_viewer_is_behind_and_slow_to_the_exact_picture() {
        let r = run(vec![shown(700.0, 2990)]);
        let s = stats(&[&r]);
        assert_eq!((s.new_per_second, s.first_new.n), (0.0, 0));
        assert_eq!(s.longest_wait.max_ms, 300.0);
        // 0.5, 1.5 and 2.5 seconds behind for a third of the time each.
        assert!((s.behind_s - 1.5).abs() < 1e-9, "{s:?}");
        assert_eq!((s.release_to_exact.max_ms, s.wrong), (400.0, 0));
        assert_eq!((s.decoded_per_request, s.cpu_cores), (10.0, 2.0));
    }

    #[test]
    fn pictures_shown_while_dragging_count_once_and_by_distance() {
        let r = run(vec![
            shown(50.0, 1200),
            shown(60.0, 1200),
            shown(150.0, 1900),
            shown(250.0, 1800),
            shown(320.0, 2990),
        ]);
        let s = stats(&[&r]);
        assert!((s.new_per_second - 10.0).abs() < 1e-9, "{s:?}");
        assert_eq!(s.first_new.p50_ms, 50.0);
        assert_eq!(s.longest_wait.max_ms, 100.0);
        // 0.2 s before the playhead, then 0.1 and 1.2.
        assert!((s.distance_s - 1.5 / 3.0).abs() < 1e-9, "{s:?}");
        let behind = (0.5 + 0.2 + 0.8 + 0.1 + 1.1 + 1.2) / 6.0;
        assert!((s.behind_s - behind).abs() < 1e-9, "{s:?}");
        assert_eq!(s.away_s, s.behind_s);
        // 1900 to 1800 while moving forward.
        assert_eq!(s.steps_back, 1);
        assert_eq!(s.release_to_exact.max_ms, 20.0);
        assert!(report(&[r]).failures.is_empty());
    }

    #[test]
    fn a_drag_must_end_with_the_exact_picture() {
        // The exact picture came, then another.
        let r = run(vec![shown(320.0, 2990), shown(340.0, 2000)]);
        assert_eq!(stats(&[&r]).wrong, 1);
        let rep = report(&[r]);
        assert_eq!((rep.all.wrong, rep.failures.len()), (1, 1));
        assert!(rep.failures[0].contains("exact"), "{:?}", rep.failures);
        // Already there when released.
        let mut r = run(vec![shown(250.0, 2990)]);
        assert_eq!(stats(&[&r]).release_to_exact.max_ms, 0.0);
        r.shown.clear();
        assert_eq!(stats(&[&r]).wrong, 1);
        r.before_exact = true;
        assert_eq!(stats(&[&r]).wrong, 0);
    }

    #[test]
    fn another_shots_picture_is_not_near() {
        let other = Place {
            shot: 1,
            time: ms_time(1000),
        };
        let r = run(vec![Shown {
            at_ms: 150.0,
            picture: Some(other),
            exact: false,
        }]);
        let s = stats(&[&r]);
        assert!((s.other_shot - 0.5).abs() < 1e-9, "{s:?}");
        assert_eq!(s.distance_s, 0.0);
        let away = 0.5 * 100.0 + 1.5 * 50.0 + 1.0 * 50.0 + 2.0 * 100.0;
        assert!((s.away_s - away / 300.0).abs() < 1e-9, "{s:?}");
    }
}
