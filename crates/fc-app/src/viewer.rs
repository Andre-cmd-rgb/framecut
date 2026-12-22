//! The viewer's video surface.
//!
//! Video is not drawn by GPUI. A platform presentation adapter owns a native child surface with
//! its own GPU swap chain and places it over the viewer area, so UI redraws and video
//! presentation never wait on each other (see "Viewer presentation" in ARCHITECTURE.md). The
//! app tells it where the viewer is and whether it is visible, hands its sink to the playback
//! engine and asks it to regrade the frame on screen while a grade is dragged. Underneath, GPUI
//! draws a dark area with the timecode and quality, which shows when the surface is hidden or
//! no adapter is registered.

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use fc_playback::VideoSink;
use fc_power::PowerProfile;
use fc_render::RenderLook;
use gpui::{Bounds, Pixels, Window};
use raw_window_handle::RawWindowHandle;

/// A rectangle in physical pixels relative to the window's client area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PhysicalRect {
    /// Converts GPUI layout bounds (logical pixels) using the window scale factor. Edges are
    /// rounded separately so neighbouring panels never overlap or leave a gap.
    pub fn from_logical(bounds: Bounds<Pixels>, scale: f32) -> PhysicalRect {
        let left = (f32::from(bounds.origin.x) * scale).round();
        let top = (f32::from(bounds.origin.y) * scale).round();
        let right = (f32::from(bounds.origin.x + bounds.size.width) * scale).round();
        let bottom = (f32::from(bounds.origin.y + bounds.size.height) * scale).round();
        PhysicalRect {
            x: left as i32,
            y: top as i32,
            width: (right - left).max(0.0) as u32,
            height: (bottom - top).max(0.0) as u32,
        }
    }
}

/// A native video surface placed over the viewer.
pub trait VideoSurface {
    /// Moves and resizes the surface. Physical pixels relative to the window client area.
    fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32);
    fn set_visible(&self, visible: bool);
    /// Where the playback engine presents frames. `None` when the surface cannot show video
    /// (the stub); the app then keeps its placeholder transport.
    fn sink(&self) -> Option<Arc<dyn VideoSink>> {
        None
    }
    /// Redraws the frame on screen with a new look, for grading while paused. Cheap to call on
    /// every mouse move: adapters coalesce requests to the display rate, off the UI thread.
    fn regrade(&self, _look: RenderLook) {}
    /// The GPU the surface renders on, for the status bar.
    fn adapter_name(&self) -> Option<String> {
        None
    }
    /// Why there is no [`VideoSurface::sink`], for telling the user.
    fn problem(&self) -> Option<NoVideo> {
        None
    }
}

/// Creates the surface for a window, on the GPU the power profile prefers. Chosen once at
/// startup (see `platform.rs`).
pub type VideoSurfaceFactory = fn(RawWindowHandle, &PowerProfile) -> Box<dyn VideoSurface>;

/// Why a window has no surface that shows video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoVideo {
    /// Framecut has no presentation adapter for this system.
    Unsupported,
    /// It couldn't be made: no usable graphics device, for example. The reason, for the user
    /// and the log.
    Failed(String),
}

/// Draws nothing: GPUI's placeholder stays visible.
#[derive(Debug)]
pub struct StubSurface(pub NoVideo);

impl VideoSurface for StubSurface {
    fn set_bounds(&self, _x: i32, _y: i32, _width: u32, _height: u32) {}
    fn set_visible(&self, _visible: bool) {}
    fn problem(&self) -> Option<NoVideo> {
        Some(self.0.clone())
    }
}

#[cfg_attr(
    windows,
    allow(dead_code, reason = "the factory for platforms without an adapter")
)]
pub fn stub_surface(_window: RawWindowHandle, _power: &PowerProfile) -> Box<dyn VideoSurface> {
    Box::new(StubSurface(NoVideo::Unsupported))
}

/// Keeps the surface in step with the viewer element, calling it only when something changed.
#[derive(Clone)]
pub struct SurfaceLink {
    surface: Rc<dyn VideoSurface>,
    bounds: Rc<Cell<Option<PhysicalRect>>>,
    visible: Rc<Cell<Option<bool>>>,
    /// False while the window is minimized or covered: nothing is regraded.
    on_screen: Rc<Cell<bool>>,
}

impl fmt::Debug for SurfaceLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SurfaceLink")
            .field("bounds", &self.bounds.get())
            .field("visible", &self.visible.get())
            .finish()
    }
}

impl SurfaceLink {
    pub fn new(surface: Box<dyn VideoSurface>) -> SurfaceLink {
        SurfaceLink {
            surface: Rc::from(surface),
            bounds: Rc::new(Cell::new(None)),
            visible: Rc::new(Cell::new(None)),
            on_screen: Rc::new(Cell::new(true)),
        }
    }

    /// The window was minimized or covered (`false`), or can be seen again.
    pub fn set_on_screen(&self, on_screen: bool) {
        self.on_screen.set(on_screen);
    }

    /// Called from the viewer element's prepaint with its layout bounds.
    pub fn update_bounds(&self, bounds: Bounds<Pixels>, window: &Window) {
        let rect = PhysicalRect::from_logical(bounds, window.scale_factor());
        if self.bounds.get() != Some(rect) {
            self.bounds.set(Some(rect));
            self.surface
                .set_bounds(rect.x, rect.y, rect.width, rect.height);
        }
    }

    pub fn set_visible(&self, visible: bool) {
        if self.visible.get() != Some(visible) {
            self.visible.set(Some(visible));
            self.surface.set_visible(visible);
        }
    }

    pub fn sink(&self) -> Option<Arc<dyn VideoSink>> {
        self.surface.sink()
    }

    pub fn regrade(&self, look: RenderLook) {
        if self.on_screen.get() {
            self.surface.regrade(look);
        }
    }

    pub fn adapter_name(&self) -> Option<String> {
        self.surface.adapter_name()
    }

    pub fn problem(&self) -> Option<NoVideo> {
        self.surface.problem()
    }
}

/// Runs the latest of a stream of requests on one worker thread, dropping the ones it could
/// not get to. While a regrade presents (which can wait for the display), newer looks replace
/// the queued one, so the viewer follows a slider at the display rate and the UI never blocks.
/// The worker sleeps on a condition variable when idle; nothing polls.
pub struct Latest<T: Send + 'static> {
    shared: Arc<(Mutex<LatestSlot<T>>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

struct LatestSlot<T> {
    pending: Option<T>,
    shutdown: bool,
}

impl<T: Send + 'static> fmt::Debug for Latest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Latest")
    }
}

impl<T: Send + 'static> Latest<T> {
    pub fn new(name: &str, mut run: impl FnMut(T) + Send + 'static) -> Latest<T> {
        let shared = Arc::new((
            Mutex::new(LatestSlot {
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let (slot, cv) = &*worker_shared;
                loop {
                    let next = {
                        let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if s.shutdown {
                                return;
                            }
                            if let Some(v) = s.pending.take() {
                                break v;
                            }
                            s = cv.wait(s).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    run(next);
                }
            })
            .map_err(|e| log::error!("cannot start {name}: {e}"))
            .ok();
        Latest { shared, worker }
    }

    /// Queues `value`, replacing a request that has not started yet.
    pub fn submit(&self, value: T) {
        let (slot, cv) = &*self.shared;
        slot.lock().unwrap_or_else(|e| e.into_inner()).pending = Some(value);
        cv.notify_one();
    }
}

impl<T: Send + 'static> Drop for Latest<T> {
    fn drop(&mut self) {
        let (slot, cv) = &*self.shared;
        slot.lock().unwrap_or_else(|e| e.into_inner()).shutdown = true;
        cv.notify_one();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn logical_to_physical() {
        let b = Bounds {
            origin: point(px(260.5), px(80.0)),
            size: size(px(800.25), px(450.0)),
        };
        assert_eq!(
            PhysicalRect::from_logical(b, 1.5),
            PhysicalRect {
                x: 391,
                y: 120,
                width: 1200,
                height: 675
            }
        );
        assert_eq!(
            PhysicalRect::from_logical(b, 1.0),
            PhysicalRect {
                x: 261,
                y: 80,
                width: 800,
                height: 450
            }
        );
    }

    #[test]
    fn link_calls_surface_only_on_change() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        struct Counting;
        impl VideoSurface for Counting {
            fn set_bounds(&self, _: i32, _: i32, _: u32, _: u32) {}
            fn set_visible(&self, _: bool) {
                CALLS.fetch_add(1, Ordering::SeqCst);
            }
        }
        let link = SurfaceLink::new(Box::new(Counting));
        link.set_visible(true);
        link.set_visible(true);
        link.set_visible(false);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
        assert!(link.sink().is_none());
    }

    #[test]
    fn latest_skips_requests_it_could_not_get_to() {
        // The worker blocks on the first request until released; meanwhile three more arrive
        // and only the last one runs.
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        let latest = Latest::new("test-latest", move |v: u32| {
            if v == 1 {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }
            done_tx.send(v).unwrap();
        });
        latest.submit(1);
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        latest.submit(2);
        latest.submit(3);
        latest.submit(4);
        release_tx.send(()).unwrap();
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 4);
        drop(latest);
        assert!(done_rx.try_recv().is_err());
    }
}
