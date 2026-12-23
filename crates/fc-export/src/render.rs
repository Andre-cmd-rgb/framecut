use std::sync::Arc;

use fc_media::GpuDevice;
use fc_playback::plan::{FramePlan, Target};
use fc_render::Finish;

/// Draws frame plans for export, through the same compositing and grade as the viewer.
///
/// Implemented by each GPU backend (Direct3D 11 in [`crate::d3d11`]) and by
/// [`crate::CpuFrameRenderer`]. Rendering is split in two so the GPU can work on the next
/// picture while the CPU reads the last one back: [`FrameRenderer::begin_plan`] submits a
/// picture, [`FrameRenderer::finish`] returns the oldest submitted one. Up to
/// [`FrameRenderer::depth`] pictures may be in flight.
///
/// Not required to be `Send`: [`crate::ExportHandle::spawn`] creates the renderer on the
/// export thread.
pub trait FrameRenderer {
    /// The device decoders should decode onto, so hardware-decoded frames are sampled
    /// without copies. `None` decodes to CPU memory.
    fn device(&self) -> Option<Arc<dyn GpuDevice>>;

    /// What plans for `width` x `height` export pictures are bound to: Rec.709 delivery
    /// without dither, black around fitted files, and this renderer's device if it has one.
    fn target(&self, width: u32, height: u32) -> Target {
        Target {
            width,
            height,
            finish: Finish::DELIVERY,
            matte: [0.0; 3],
            device: 0,
            surface: 0,
        }
    }

    /// Starts drawing `plan`, bound to [`FrameRenderer::target`]. What it draws may be
    /// dropped as soon as this returns: a renderer that needs the decoded pictures longer
    /// keeps their leases until [`FrameRenderer::finish`] has read the result.
    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String>;

    /// Waits for the oldest picture started with [`FrameRenderer::begin_plan`] and writes it
    /// to `out` as 16-bit RGBA rows (`width * height * 4` values): the display-encoded
    /// Rec.709 signal with full-range code values. `out` may be reused between calls.
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String>;

    /// Pictures that may be started before the oldest is finished. 1 means no overlap.
    fn depth(&self) -> usize {
        1
    }

    /// The export has `threads` CPU threads from the next picture on. For renderers that draw
    /// on the CPU; the pictures stay the same.
    fn set_threads(&mut self, _threads: u16) {}

    /// The GPU or renderer, for reports.
    fn describe(&self) -> String;
}
