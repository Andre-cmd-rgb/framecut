//! `FRAMECUT_UI_BENCH=1`: a scripted timeline workout that measures how closely the UI follows
//! the pointer. It feeds synthetic input to the window through GPUI's own dispatch (hit tests
//! and handlers run as for real input), several events before each drawn frame as a fast mouse
//! or trackpad sends them, then prints one summary line per scenario on stdout and quits.
//!
//! It opens a window and drives it for about 50 seconds: run it only through
//! `scripts/screen.sh`, on a release build, for example
//! `FRAMECUT_UI_BENCH=1 target/release/framecut.exe stress.framecut` with a project from
//! `examples/stress_project.rs`. `FRAMECUT_UI_BENCH=scrub,zoom` runs only those scenarios.
//!
//! - `scrub`: the playhead dragged back and forth along the ruler, zoomed to fit.
//! - `scroll`: zoomed in, trackpad swipes along the timeline (pixel deltas).
//! - `zoom`: Ctrl + trackpad zooming in and out around the pointer.
//! - `scrub-zoomed`: the scrub zoomed in, with most clips off screen.
//! - `drag`: zoomed in, a clip of V1 dragged back and forth.
//! - `trim`: zoomed in, a cut of V1 dragged back and forth.
//! - `selected`: the scroll with every clip selected.
//! - `media`: trackpad swipes through the media browser.
//! - `shots`: trackpad swipes along the Color page's shots.
//! - `title`: typing into the first title that can be edited.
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
    Action, App, Bounds, Context, Keystroke, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, ScrollDelta, ScrollEvent, Window,
    WindowHandle, point, px,
};

use crate::commands;
use crate::stats::{self, Record};
use crate::titles::editable_title;
use crate::ui::HEADER;
use crate::ui::shots::SHOTS_H;
use crate::ui::timeline::{RULER_H, VIDEO_ROW};
use crate::workspace::Workspace;

/// Time for the window to settle (probes, first thumbnails) before measuring.
const SETTLE: Duration = Duration::from_secs(6);
/// Drawn frames per scenario.
const FRAMES: u32 = 240;
/// Pointer events before each frame: a 240 Hz mouse on a 60 Hz display.
const EVENTS_PER_FRAME: u32 = 4;
/// Frames for one sweep of a scrub across the lanes and back.
const SWEEP: u32 = 120;
/// Seconds of film the zoomed scenarios show at most, however long the film is.
const IN_VIEW: f64 = 20.0;

pub fn requested() -> bool {
    std::env::var_os("FRAMECUT_UI_BENCH").is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Scrub,
    Scroll,
    Zoom,
    ScrubZoomed,
    Drag,
    Trim,
    Selected,
    Media,
    Shots,
    Title,
}

impl Scenario {
    const ALL: [Scenario; 10] = [
        Scenario::Scrub,
        Scenario::Scroll,
        Scenario::Zoom,
        Scenario::ScrubZoomed,
        Scenario::Drag,
        Scenario::Trim,
        Scenario::Selected,
        Scenario::Media,
        Scenario::Shots,
        Scenario::Title,
    ];

    fn name(self) -> &'static str {
        match self {
            Scenario::Scrub => "scrub",
            Scenario::Scroll => "scroll",
            Scenario::Zoom => "zoom",
            Scenario::ScrubZoomed => "scrub-zoomed",
            Scenario::Drag => "drag",
            Scenario::Trim => "trim",
            Scenario::Selected => "selected",
            Scenario::Media => "media",
            Scenario::Shots => "shots",
            Scenario::Title => "title",
        }
    }

    fn zoomed(self) -> bool {
        matches!(
            self,
            Scenario::Scroll
                | Scenario::ScrubZoomed
                | Scenario::Drag
                | Scenario::Trim
                | Scenario::Selected
        )
    }

    /// Whether the button is held from its first frame to its last.
    fn holds(self) -> bool {
        matches!(
            self,
            Scenario::Scrub | Scenario::ScrubZoomed | Scenario::Drag | Scenario::Trim
        )
    }
}

struct Bench {
    scenarios: Vec<Scenario>,
    index: usize,
    frame: u32,
    /// The timeline was zoomed for this scenario, and drawn so.
    zoomed: bool,
    started: Instant,
    /// Where the button went down, for the scenarios that hold a clip.
    grab: gpui::Point<Pixels>,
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
        zoomed: false,
        started: Instant::now(),
        grab: point(px(0.), px(0.)),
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
    if !b.zoomed {
        // Snapped to one edge after another, a clip would stand still for most frames.
        let snaps = !matches!(scenario, Scenario::Drag | Scenario::Trim);
        ws.update(cx, |ws, _| ws.tl.snapping = snaps);
        let page: Box<dyn Action> = match scenario {
            Scenario::Shots => Box::new(commands::ShowColorPage),
            _ => Box::new(commands::ShowEditPage),
        };
        window.dispatch_action(page, cx);
        window.dispatch_action(Box::new(commands::ZoomToFit), cx);
        if scenario.zoomed() {
            let film = ws.read(cx).sequence().duration();
            for _ in 0..zoom_steps(film.as_secs_f64()) {
                window.dispatch_action(Box::new(commands::ZoomIn), cx);
            }
        }
        if scenario == Scenario::Selected {
            window.dispatch_action(Box::new(commands::SelectAll), cx);
        }
        // They run after this step: what is to be held is where the next frame draws it.
        b.zoomed = true;
        window.on_next_frame(move |window, cx| step(b, window, cx));
        return;
    }
    if b.frame == 0 {
        // Not before its page is drawn: changing pages takes the caret away.
        let ready = scenario != Scenario::Title
            || ws.update(cx, |ws, cx| type_into_a_title(ws, window, cx));
        let Some(grab) = grab(scenario, ws.read(cx), lanes).filter(|_| ready) else {
            b.index += 1;
            b.zoomed = false;
            window.on_next_frame(move |window, cx| step(b, window, cx));
            return;
        };
        b.grab = grab;
        stats::collect(true);
        b.started = Instant::now();
    }
    stats::begin_input();
    for e in events(scenario, b.frame, lanes, b.grab) {
        window.dispatch_event(e, cx);
    }
    if scenario == Scenario::Title {
        // A line typed, then taken back.
        let key = if (b.frame / 20).is_multiple_of(2) {
            "a"
        } else {
            "backspace"
        };
        if let Ok(key) = Keystroke::parse(key) {
            window.dispatch_keystroke(key, cx);
        }
    }
    b.frame += 1;
    if b.frame > FRAMES {
        if scenario.holds() {
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: held_point(scenario, FRAMES, 0, lanes, b.grab),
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
        b.zoomed = false;
    }
    window.on_next_frame(move |window, cx| step(b, window, cx));
}

/// How often to zoom in, from a film of `secs` seconds that fits, by 1.5 each time.
fn zoom_steps(secs: f64) -> u32 {
    (secs / IN_VIEW).log(1.5).ceil().max(0.0) as u32
}

/// Puts the caret into the first title on the timeline, if there is one.
fn type_into_a_title(ws: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) -> bool {
    let mut clips = ws.sequence().tracks().flat_map(|t| t.clips());
    let title = clips.find(|c| editable_title(c).is_some()).map(|c| c.id);
    drop(clips);
    if let Some(title) = title {
        ws.select_clip(title, false, cx);
        ws.edit_title_text(window, cx);
    }
    title.is_some()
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

/// Where the pointer that holds the playhead or a clip is.
fn held_point(
    scenario: Scenario,
    frame: u32,
    event: u32,
    lanes: Bounds<Pixels>,
    grab: gpui::Point<Pixels>,
) -> gpui::Point<Pixels> {
    if !matches!(scenario, Scenario::Drag | Scenario::Trim) {
        return scrub_point(frame, event, lanes);
    }
    // Back and forth over 10% of the lanes, which no clip's handles run out in.
    let from = scrub_point(0, 0, lanes).x;
    point(
        grab.x + (scrub_point(frame, event, lanes).x - from) * 0.125,
        grab.y,
    )
}

/// Where to press for `scenario`: on a clip of V1 or its end, a third into the lanes. `None`
/// when there is none.
fn grab(scenario: Scenario, ws: &Workspace, lanes: Bounds<Pixels>) -> Option<gpui::Point<Pixels>> {
    if !matches!(scenario, Scenario::Drag | Scenario::Trim) {
        return Some(lanes.origin);
    }
    let video = |kind| kind == fc_timeline::TrackKind::Video;
    let tracks = &ws.tl.cache.tracks;
    let above = tracks
        .iter()
        .filter(|t| video(t.kind))
        .count()
        .checked_sub(1)?;
    let row = (VIDEO_ROW * ws.tl.row_fill).floor();
    let from = ws.tl.scale.scroll_frames;
    let x = from + f64::from(f32::from(lanes.size.width)) / 3.0 / ws.tl.scale.px_per_frame;
    let clip = tracks[above].clips.iter().find(|c| c.end_f > x)?;
    let at = match scenario {
        Scenario::Trim => clip.end_f,
        _ => (clip.start_f + clip.end_f) / 2.0,
    };
    Some(point(
        lanes.origin.x + px(((at - from) * ws.tl.scale.px_per_frame) as f32),
        lanes.origin.y + px(row * (above as f32 + 0.75)),
    ))
}

fn events(
    scenario: Scenario,
    frame: u32,
    lanes: Bounds<Pixels>,
    grab: gpui::Point<Pixels>,
) -> Vec<PlatformInput> {
    let mut out = Vec::new();
    let middle = point(
        lanes.origin.x + lanes.size.width * 0.5,
        lanes.origin.y + px(20.),
    );
    match scenario {
        Scenario::Scrub | Scenario::ScrubZoomed | Scenario::Drag | Scenario::Trim => {
            let at = |frame, event| held_point(scenario, frame, event, lanes, grab);
            if frame == 0 {
                out.push(PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: at(0, 0),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }));
            }
            for e in 1..=EVENTS_PER_FRAME {
                out.push(PlatformInput::MouseMove(MouseMoveEvent {
                    position: at(frame, e),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }));
            }
        }
        // Typed instead.
        Scenario::Title => {}
        Scenario::Shots => {
            // Swipes of 2 s each way, over the strip above the timeline's toolbar.
            let sign = if (frame / 120).is_multiple_of(2) {
                -1.0
            } else {
                1.0
            };
            let above = RULER_H + HEADER + SHOTS_H / 2.0;
            for _ in 0..EVENTS_PER_FRAME {
                out.push(PlatformInput::Scroll(ScrollEvent {
                    position: point(middle.x, lanes.origin.y - px(above)),
                    delta: ScrollDelta::Pixels(point(px(20.0 * sign), px(0.))),
                    ..ScrollEvent::default()
                }));
            }
        }
        Scenario::Media => {
            // Swipes of 2 s down and up, over the browser left of the viewer.
            let sign = if (frame / 120).is_multiple_of(2) {
                -1.0
            } else {
                1.0
            };
            for _ in 0..EVENTS_PER_FRAME {
                out.push(PlatformInput::Scroll(ScrollEvent {
                    position: point(px(100.), lanes.origin.y * 0.5),
                    delta: ScrollDelta::Pixels(point(px(0.), px(20.0 * sign))),
                    ..ScrollEvent::default()
                }));
            }
        }
        Scenario::Scroll | Scenario::Selected => {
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
    fn zoomed_scenarios_show_as_much_of_a_long_film_as_of_a_short_one() {
        for secs in [30.0, 160.0, 800.0, 4000.0, 7200.0] {
            let shown = secs / 1.5f64.powi(zoom_steps(secs) as i32);
            assert!(shown <= IN_VIEW && shown > IN_VIEW / 1.5, "{secs}: {shown}");
        }
        assert_eq!((zoom_steps(5.0), zoom_steps(0.0)), (0, 0), "all in view");
    }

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
        assert_eq!(names[..4], ["scrub", "scroll", "zoom", "scrub-zoomed"]);
        assert_eq!(names[4..8], ["drag", "trim", "selected", "media"]);
        assert_eq!(names[8..], ["shots", "title"]);

        // A held clip moves by an eighth of a scrub, and is let go where it was taken.
        let grab = point(px(450.), px(600.));
        let held = |frame| held_point(Scenario::Trim, frame, 0, lanes, grab);
        assert_eq!(held(0), grab);
        assert!(near(f32::from(held(SWEEP / 2).x), 550.0));
        assert!(near(f32::from(held(FRAMES).x), 450.0));
    }
}
