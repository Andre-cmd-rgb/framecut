//! `FRAMECUT_UI_BENCH=1`: a scripted timeline workout that measures how closely the UI follows
//! the pointer. It feeds synthetic input to the window through GPUI's own dispatch (hit tests
//! and handlers run as for real input), several events before each drawn frame as a fast mouse
//! or trackpad sends them, then prints one summary line per scenario on stdout and quits.
//!
//! It opens a window and drives it for about 20 seconds: run it only through
//! `scripts/screen.sh`, on a release build, for example
//! `FRAMECUT_UI_BENCH=1 target/release/framecut.exe stress.framecut` with a project from
//! `examples/stress_project.rs`. `FRAMECUT_UI_BENCH=scrub,zoom` runs only those scenarios.
//!
//! - `scrub`: the playhead dragged back and forth along the ruler, zoomed to fit.
//! - `scroll`: zoomed in, trackpad swipes along the timeline (pixel deltas).
//! - `zoom`: Ctrl + trackpad zooming in and out around the pointer.
//! - `scrub-zoomed`: the scrub zoomed in, with most clips off screen.
//!
//! ```text
//! framecut-ui-bench: scenario=scrub frames=241 input_ms_p50=1.90 input_ms_p95=2.60 ...
//! ```
//!
//! `input_ms` runs from the first event of a frame to the end of that frame's paint (CPU
//! work: handlers, render, layout, prepaint, paint); `period_ms` is the time between drawn
//! frames; `seeks_per_s` counts seeks sent to the engine.

use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    PlatformInput, ScrollDelta, ScrollEvent, Window, WindowHandle, point, px,
};

use crate::commands;
use crate::stats::{self, Record};
use crate::ui::timeline::RULER_H;
use crate::workspace::Workspace;

/// Time for the window to settle (probes, first thumbnails) before measuring.
const SETTLE: Duration = Duration::from_secs(6);
/// Drawn frames per scenario.
const FRAMES: u32 = 240;
/// Pointer events before each frame: a 240 Hz mouse on a 60 Hz display.
const EVENTS_PER_FRAME: u32 = 4;
/// Frames for one sweep of a scrub across the lanes and back.
const SWEEP: u32 = 120;
/// Zoom steps (×1.5 each) for the zoomed scenarios.
const ZOOM_STEPS: u32 = 5;

pub fn requested() -> bool {
    std::env::var_os("FRAMECUT_UI_BENCH").is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Scrub,
    Scroll,
    Zoom,
    ScrubZoomed,
}

impl Scenario {
    const ALL: [Scenario; 4] = [
        Scenario::Scrub,
        Scenario::Scroll,
        Scenario::Zoom,
        Scenario::ScrubZoomed,
    ];

    fn name(self) -> &'static str {
        match self {
            Scenario::Scrub => "scrub",
            Scenario::Scroll => "scroll",
            Scenario::Zoom => "zoom",
            Scenario::ScrubZoomed => "scrub-zoomed",
        }
    }

    fn zoomed(self) -> bool {
        matches!(self, Scenario::Scroll | Scenario::ScrubZoomed)
    }

    fn scrubs(self) -> bool {
        matches!(self, Scenario::Scrub | Scenario::ScrubZoomed)
    }
}

struct Bench {
    scenarios: Vec<Scenario>,
    index: usize,
    frame: u32,
    started: Instant,
}

/// Starts the bench on `window` if `FRAMECUT_UI_BENCH` asks for it.
pub fn start(window: WindowHandle<Workspace>, cx: &mut App) {
    let Some(wanted) = std::env::var_os("FRAMECUT_UI_BENCH") else {
        return;
    };
    let wanted = wanted.to_string_lossy().to_string();
    let scenarios: Vec<Scenario> = Scenario::ALL
        .into_iter()
        .filter(|s| {
            matches!(wanted.as_str(), "" | "1" | "all")
                || wanted.split(',').any(|w| w.trim() == s.name())
        })
        .collect();
    let bench = Bench {
        scenarios,
        index: 0,
        frame: 0,
        started: Instant::now(),
    };
    cx.spawn(async move |cx| {
        cx.background_executor().timer(SETTLE).await;
        // Steps run on frames, where nothing is being updated: inside this update the
        // workspace is, and a step reads it.
        let _ = window.update(cx, |_, window, _| {
            window.on_next_frame(move |window, cx| step(bench, window, cx));
        });
    })
    .detach();
}

/// One frame of the bench: the input this frame answers, then the next frame's turn.
fn step(mut b: Bench, window: &mut Window, cx: &mut App) {
    let Some(Some(ws)) = window.root::<Workspace>() else {
        return;
    };
    let Some(&scenario) = b.scenarios.get(b.index) else {
        cx.quit();
        return;
    };
    let lanes = ws.read(cx).tl.lanes.get();
    if lanes.size.width <= px(0.) {
        window.on_next_frame(move |window, cx| step(b, window, cx));
        return;
    }
    if b.frame == 0 {
        window.dispatch_action(Box::new(commands::ZoomToFit), cx);
        if scenario.zoomed() {
            for _ in 0..ZOOM_STEPS {
                window.dispatch_action(Box::new(commands::ZoomIn), cx);
            }
        }
        stats::collect(true);
        b.started = Instant::now();
    }
    stats::begin_input();
    for e in events(scenario, b.frame, lanes) {
        window.dispatch_event(e, cx);
    }
    b.frame += 1;
    if b.frame > FRAMES {
        if scenario.scrubs() {
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: scrub_point(b.frame, EVENTS_PER_FRAME, lanes),
                modifiers: Modifiers::default(),
                click_count: 1,
            };
            window.dispatch_event(PlatformInput::MouseUp(up), cx);
        }
        let records = stats::take_records();
        stats::collect(false);
        // Not println!, which panics when stdout is a pipe nobody reads any more.
        use std::io::Write as _;
        let line = summary(scenario, &records, b.started.elapsed());
        let _ = writeln!(std::io::stdout(), "{line}");
        b.index += 1;
        b.frame = 0;
    }
    window.on_next_frame(move |window, cx| step(b, window, cx));
}

/// Where the scrub is after `frame` frames and `event` events of the next: a triangle wave
/// over the middle 80% of the lanes.
fn scrub_point(frame: u32, event: u32, lanes: Bounds<Pixels>) -> gpui::Point<Pixels> {
    let t = (frame as f32 + event as f32 / EVENTS_PER_FRAME as f32) / SWEEP as f32;
    let tri = 1.0 - (2.0 * t.fract() - 1.0).abs();
    let x = lanes.origin.x + lanes.size.width * (0.1 + 0.8 * tri);
    point(x, ruler_y(lanes))
}

/// The middle of the ruler, just above the lanes.
fn ruler_y(lanes: Bounds<Pixels>) -> Pixels {
    lanes.origin.y - px(RULER_H / 2.0 + 1.0)
}

fn events(scenario: Scenario, frame: u32, lanes: Bounds<Pixels>) -> Vec<PlatformInput> {
    let mut out = Vec::new();
    let middle = point(
        lanes.origin.x + lanes.size.width * 0.5,
        lanes.origin.y + px(20.),
    );
    match scenario {
        Scenario::Scrub | Scenario::ScrubZoomed => {
            if frame == 0 {
                out.push(PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: scrub_point(0, 0, lanes),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }));
            }
            for e in 1..=EVENTS_PER_FRAME {
                out.push(PlatformInput::MouseMove(MouseMoveEvent {
                    position: scrub_point(frame, e, lanes),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }));
            }
        }
        Scenario::Scroll => {
            // Swipes of 2 s each way, 10 px per event (600 px a second).
            let sign = if (frame / 120).is_multiple_of(2) {
                1.0
            } else {
                -1.0
            };
            for _ in 0..EVENTS_PER_FRAME {
                out.push(PlatformInput::Scroll(ScrollEvent {
                    position: middle,
                    delta: ScrollDelta::Pixels(point(px(-10.0 * sign), px(0.))),
                    ..ScrollEvent::default()
                }));
            }
        }
        Scenario::Zoom => {
            // Half a second in, half a second out.
            let sign = if (frame / 30).is_multiple_of(2) {
                1.0
            } else {
                -1.0
            };
            for _ in 0..EVENTS_PER_FRAME {
                out.push(PlatformInput::Scroll(ScrollEvent {
                    position: middle,
                    delta: ScrollDelta::Pixels(point(px(0.), px(8.0 * sign))),
                    modifiers: Modifiers {
                        control: true,
                        ..Modifiers::default()
                    },
                    ..ScrollEvent::default()
                }));
            }
        }
    }
    out
}

/// Percentiles of `values` (sorted in place): 50th, 95th and the maximum.
fn percentiles(values: &mut [f64]) -> (f64, f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    values.sort_by(f64::total_cmp);
    let at = |p: f64| values[((values.len() - 1) as f64 * p).round() as usize];
    (at(0.5), at(0.95), values[values.len() - 1])
}

fn summary(scenario: Scenario, records: &[Record], elapsed: Duration) -> String {
    let mut input: Vec<f64> = records
        .iter()
        .filter(|r| r.input_ms > 0.0)
        .map(|r| r.input_ms)
        .collect();
    let mut frame: Vec<f64> = records.iter().map(|r| r.frame_ms).collect();
    let mut timeline: Vec<f64> = records.iter().map(|r| r.timeline_ms).collect();
    let mut period: Vec<f64> = records
        .windows(2)
        .map(|w| (w[1].end - w[0].end).as_secs_f64() * 1000.0)
        .collect();
    let rebuilt = records.iter().filter(|r| r.lanes_built > 0).count();
    let elements: u32 = records.iter().map(|r| r.elements).sum();
    let seeks: u32 = records.iter().map(|r| r.seeks).sum();
    let secs = elapsed.as_secs_f64().max(1e-6);
    let (i50, i95, imax) = percentiles(&mut input);
    let (f50, f95, fmax) = percentiles(&mut frame);
    let (t50, t95, tmax) = percentiles(&mut timeline);
    let (p50, p95, pmax) = percentiles(&mut period);
    let over = period.iter().filter(|p| **p > 25.0).count();
    format!(
        "framecut-ui-bench: scenario={} frames={} fps={:.1} input_ms_p50={i50:.2} \
         input_ms_p95={i95:.2} input_ms_max={imax:.2} frame_ms_p50={f50:.2} frame_ms_p95={f95:.2} \
         frame_ms_max={fmax:.2} timeline_ms_p50={t50:.2} timeline_ms_p95={t95:.2} \
         timeline_ms_max={tmax:.2} period_ms_p50={p50:.2} period_ms_p95={p95:.2} \
         period_ms_max={pmax:.2} long_frames={over} lanes_rebuilt={rebuilt} \
         elements_per_rebuild={:.0} seeks_per_s={:.1}",
        scenario.name(),
        records.len(),
        records.len() as f64 / secs,
        if rebuilt > 0 {
            f64::from(elements) / rebuilt as f64
        } else {
            0.0
        },
        f64::from(seeks) / secs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    #[test]
    fn scrubs_sweep_the_middle_of_the_lanes_and_percentiles_pick_ranks() {
        let lanes = Bounds::new(point(px(100.), px(500.)), size(px(1000.), px(200.)));
        let x = |frame, event| f32::from(scrub_point(frame, event, lanes).x);
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        assert!(near(x(0, 0), 200.0), "starts at 10% of the lanes");
        assert!(near(x(SWEEP / 2, 0), 1000.0), "turns at 90%");
        assert!(near(x(SWEEP, 0), 200.0), "and comes back");
        assert!(x(0, 1) > x(0, 0), "events within a frame move on");
        assert_eq!(scrub_point(0, 0, lanes).y, ruler_y(lanes));
        assert!(ruler_y(lanes) < lanes.origin.y);

        let mut v = vec![5.0, 1.0, 3.0, 2.0, 4.0];
        assert_eq!(percentiles(&mut v), (3.0, 5.0, 5.0));
        assert_eq!(percentiles(&mut []), (0.0, 0.0, 0.0));
        let names: Vec<_> = Scenario::ALL.iter().map(|s| s.name()).collect();
        assert_eq!(names, ["scrub", "scroll", "zoom", "scrub-zoomed"]);
    }
}
