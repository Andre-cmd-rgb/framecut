//! What the engine presents into: the platform viewer, an offscreen target, a test's recorder.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use fc_media::GpuDevice;
use fc_render::OutputEncoding;

use crate::health::PreviewQuality;
use crate::plan::{FramePlan, Target};

/// What the platform viewer implements.
///
/// The engine binds every frame for the sink's current [`Target`] and hands it over as a
/// [`FramePlan`]. It keeps the frame on screen itself and draws it again when a grade, a title
/// or the target changes, so a sink holds no frame. It calls the sink from its own threads,
/// without engine locks held.
pub trait VideoSink: Send + Sync {
    /// The GPU device decoders should use so frames need no copy. After
    /// [`SinkError::DeviceLost`], the replacement once there is one.
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    /// What frames are drawn into now, encoded as `output`. Cheap, and never waits for a draw.
    fn target(&self, output: OutputEncoding) -> Target;
    /// Called on the decode thread for each decoded frame, well before it is shown: upload its
    /// titles and LUTs and hand the decoder's queued work to the GPU here, so `show_plan` (on
    /// the present thread, against a deadline) has less to do. An error is not final:
    /// `show_plan` decides. The default does nothing.
    fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), SinkError> {
        let _ = plan;
        Ok(())
    }
    /// Draws `plan` and presents it as soon as possible (next vertical blank). A plan that
    /// draws nothing ([`FramePlan::is_gap`]) shows the background. Fails with
    /// [`SinkError::TargetChanged`], keeping the picture on screen, when the plan was bound for
    /// another target than the sink has now; the engine then binds it again.
    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError>;
    /// The timeline closed: shows the background and lets go of everything the sink holds for
    /// it (decoder surfaces, titles, LUTs). Also called, once, when someone wants video while
    /// the device is lost: a sink that replaces its device when it draws, or gave up trying,
    /// tries then.
    fn show_gap(&self) -> Result<SinkPresent, SinkError>;
    /// What each half of two pictures side by side is drawn into ([`VideoSink::show_pair`]),
    /// encoded as `output`: smaller than [`VideoSink::target`] and of the same shape, so that
    /// titles sit on the picture where they do alone. As cheap as `target`. `None`, the
    /// default, in a sink that shows one picture at a time.
    fn pair_target(&self, output: OutputEncoding) -> Option<Target> {
        let _ = output;
        None
    }
    /// Draws two plans bound for [`VideoSink::pair_target`] side by side, left and right, and
    /// presents them as one picture. `None` leaves its half empty: that picture isn't there
    /// yet. Fails like [`VideoSink::show_plan`].
    fn show_pair(&self, halves: [Option<&FramePlan<'_>>; 2]) -> Result<SinkPresent, SinkError> {
        let _ = halves;
        Err(SinkError::Failed("it shows one picture at a time".into()))
    }
    /// Renders the frames that follow at `quality` (see [`PreviewQuality`]). The engine asks
    /// for [`PreviewQuality::Reduced`] while frames stay at risk and for full quality again
    /// once playback is healthy or paused. With `redraw` (paused), the engine shows the frame
    /// on screen again right after; otherwise the next frame uses it.
    ///
    /// Returns whether the sink renders at reduced quality at all. The default does not and
    /// ignores the request.
    fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
        let _ = (quality, redraw);
        false
    }
    /// Calls `listener` whenever the picture must be drawn again: the target changed (size,
    /// quality), the surface is shown again, or a lost device was replaced. The listener
    /// returns at once and may call [`VideoSink::target`] and [`VideoSink::device`], so call it
    /// without holding locks those need. Replaces any listener set before. The default is for
    /// sinks whose target never changes.
    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        let _ = listener;
    }
}

/// What one `show_plan` cost, for traces.
#[derive(Debug, Clone, Copy, Default)]
pub struct SinkPresent {
    pub cpu_time: Duration,
    pub zero_copy: bool,
    /// Of `cpu_time`, waiting for the GPU device's lock, which decoders on other threads
    /// share.
    pub lock_wait: Duration,
    /// Of `cpu_time`, handing the work to the GPU (a flush or present call).
    pub submit: Duration,
}

/// Why a frame was not drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    /// The plan was bound for a target the sink no longer has. Nothing was drawn.
    TargetChanged,
    /// The graphics device stopped working, with every frame and decoder made on it. The
    /// engine lets go of them and draws nothing more until the sink has another device (it
    /// calls its listener then) or [`crate::Engine::set_sink`] gives the engine another sink.
    DeviceLost(String),
    /// This frame could not be drawn.
    Failed(String),
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SinkError::TargetChanged => f.write_str("the viewer changed while drawing"),
            SinkError::DeviceLost(e) | SinkError::Failed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for SinkError {}
