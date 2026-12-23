//! The viewer's video surface.
//!
//! Video is not drawn by GPUI. A platform presentation adapter owns a native child surface with
//! its own GPU swap chain and places it over the viewer area, so UI redraws and video
//! presentation never wait on each other (see "Viewer presentation" in ARCHITECTURE.md). The
//! app tells it where the viewer is and whether it is visible and hands its sink to the playback
//! engine, which draws every picture, also a paused one again when a grade is dragged. Underneath,
//! GPUI draws a dark area with the timecode and quality, which shows when the surface is hidden
//! or no adapter is registered.

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use fc_playback::VideoSink;
use fc_power::PowerProfile;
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
        }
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

    pub fn adapter_name(&self) -> Option<String> {
        self.surface.adapter_name()
    }

    pub fn problem(&self) -> Option<NoVideo> {
        self.surface.problem()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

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
}
