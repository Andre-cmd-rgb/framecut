use std::sync::Arc;

use fc_media::{GpuDevice, VideoFrame};
use fc_render::RenderLook;

/// Renders decoded frames for export, through the same grade as the viewer.
///
/// Implemented by each GPU backend (Direct3D 11 in [`crate::d3d11`]). Rendering is split in
/// two so the GPU can work on the next frame while the CPU reads the last one back:
/// [`FrameRenderer::begin`] submits a frame, [`FrameRenderer::finish`] returns the oldest
/// submitted picture. Up to [`FrameRenderer::depth`] pictures may be in flight.
///
/// Not required to be `Send`: [`crate::ExportHandle::spawn`] creates the renderer on the
/// export thread.
pub trait FrameRenderer {
    /// The device decoders should decode onto, so hardware-decoded frames are sampled
    /// without copies. `None` decodes to CPU memory.
    fn device(&self) -> Option<Arc<dyn GpuDevice>>;

    /// Starts rendering `frame` with `look` at export quality, fitted into `width` x
    /// `height` with black around it. The frame may be dropped as soon as this returns.
    fn begin(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
    ) -> Result<(), String>;

    /// Waits for the oldest picture started with [`FrameRenderer::begin`] and writes it to
    /// `out` as 16-bit RGBA rows (`width * height * 4` values): the display signal of
    /// `look.output` (the Rec.709 transfer for delivery) with full-range code values. `out`
    /// may be reused between calls.
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String>;

    /// Pictures that may be started before the oldest is finished. 1 means no overlap.
    fn depth(&self) -> usize {
        1
    }

    /// Renders one picture: [`FrameRenderer::begin`] then [`FrameRenderer::finish`]. Only
    /// valid with nothing in flight.
    fn render(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
        out: &mut Vec<u16>,
    ) -> Result<(), String> {
        self.begin(frame, look, width, height)?;
        self.finish(out)
    }

    /// The GPU or renderer, for reports.
    fn describe(&self) -> String;
}
