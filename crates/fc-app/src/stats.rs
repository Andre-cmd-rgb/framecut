//! `FRAMECUT_UI_STATS=1`: per-frame numbers for tuning the UI, one line per drawn frame on
//! stderr. Off, each hook costs one relaxed load. `FRAMECUT_UI_BENCH` (see `ui_bench.rs`)
//! collects the same numbers and sums them up instead.
//!
//! ```text
//! framecut-stats: t=1797516000123 frame_ms=1.84 input_ms=2.10 timeline_ms=0.62 lanes_built=0 elements=0 moves=1 seeks=1
//! ```
//!
//! - `frame_ms`: from the start of the workspace's render to the end of its paint (CPU only).
//! - `input_ms`: from the input the frame answers (scripted by the bench) to the end of its
//!   paint: handlers, render, layout, prepaint and paint. 0 without the bench.
//! - `timeline_ms`: building, layout, prepaint and paint of the timeline, including its lanes
//!   when they were rebuilt.
//! - `lanes_built`: 1 when the clip lanes were rebuilt this frame, 0 when reused.
//! - `elements`: clips, headers and lanes built this frame.
//! - `moves`, `seeks`: pointer moves handled and seeks sent since the last frame.

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    Pixels, Window, prelude::*,
};

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("FRAMECUT_UI_STATS").is_some() || crate::ui_bench::requested()
    })
}

fn printing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("FRAMECUT_UI_STATS").is_some())
}

#[derive(Default)]
struct Frame {
    start: Option<Instant>,
    input: Option<Instant>,
    timeline: Duration,
    lanes_built: u32,
    elements: u32,
    moves: u32,
    seeks: u32,
}

/// One drawn frame, as the bench collects it.
#[derive(Debug, Clone, Copy)]
pub struct Record {
    pub end: Instant,
    pub frame_ms: f64,
    pub input_ms: f64,
    pub timeline_ms: f64,
    pub lanes_built: u32,
    pub elements: u32,
    pub seeks: u32,
}

thread_local! {
    static FRAME: Cell<Option<Frame>> = const { Cell::new(None) };
    static RECORDS: RefCell<Option<Vec<Record>>> = const { RefCell::new(None) };
}

fn with(f: impl FnOnce(&mut Frame)) {
    if !enabled() {
        return;
    }
    FRAME.with(|cell| {
        let mut frame = cell.take().unwrap_or_default();
        f(&mut frame);
        cell.set(Some(frame));
    });
}

/// The workspace starts rendering a frame.
pub fn begin_frame() {
    with(|f| f.start = Some(Instant::now()));
}

/// The bench starts feeding the input the next frame answers.
pub fn begin_input() {
    with(|f| f.input = Some(Instant::now()));
}

pub fn add_timeline(d: Duration) {
    with(|f| f.timeline += d);
}

pub fn lanes_built(elements: u32) {
    with(|f| {
        f.lanes_built += 1;
        f.elements += elements;
    });
}

pub fn pointer_move() {
    with(|f| f.moves += 1);
}

pub fn seek() {
    with(|f| f.seeks += 1);
}

/// Starts (`true`) or stops collecting frames for [`take_records`].
pub fn collect(on: bool) {
    RECORDS.with(|r| *r.borrow_mut() = on.then(Vec::new));
}

/// The frames collected since [`collect`] turned it on.
pub fn take_records() -> Vec<Record> {
    RECORDS.with(|r| {
        r.borrow_mut()
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    })
}

/// The frame's paint reached its end: logs it and starts counting the next one.
pub fn end_frame() {
    if !enabled() {
        return;
    }
    let frame = FRAME.with(|cell| cell.take()).unwrap_or_default();
    let Some(start) = frame.start else {
        return;
    };
    let end = Instant::now();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let record = Record {
        end,
        frame_ms: ms(end - start),
        input_ms: frame.input.map_or(0.0, |i| ms(end - i)),
        timeline_ms: ms(frame.timeline),
        lanes_built: frame.lanes_built,
        elements: frame.elements,
        seeks: frame.seeks,
    };
    RECORDS.with(|r| {
        if let Some(v) = r.borrow_mut().as_mut() {
            v.push(record);
        }
    });
    if printing() {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        // Not eprintln!, which panics when stderr is a pipe nobody reads any more.
        let _ = writeln!(
            std::io::stderr(),
            "framecut-stats: t={t} frame_ms={:.2} input_ms={:.2} timeline_ms={:.2} \
             lanes_built={} elements={} moves={} seeks={}",
            record.frame_ms,
            record.input_ms,
            record.timeline_ms,
            record.lanes_built,
            record.elements,
            frame.moves,
            record.seeks,
        );
    }
}

/// Wraps `child` so the time GPUI spends laying it out, prepainting and painting it counts
/// as timeline time.
pub fn timed(child: impl IntoElement) -> Timed {
    Timed {
        child: child.into_any_element(),
    }
}

pub struct Timed {
    child: AnyElement,
}

impl Element for Timed {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let start = enabled().then(Instant::now);
        let id = self.child.request_layout(window, cx);
        if let Some(s) = start {
            add_timeline(s.elapsed());
        }
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let start = enabled().then(Instant::now);
        self.child.prepaint(window, cx);
        if let Some(s) = start {
            add_timeline(s.elapsed());
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let start = enabled().then(Instant::now);
        self.child.paint(window, cx);
        if let Some(s) = start {
            add_timeline(s.elapsed());
        }
    }
}
