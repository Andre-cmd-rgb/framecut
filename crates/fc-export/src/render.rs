use std::sync::Arc;

use fc_media::{GpuDevice, VideoFrame};
use fc_render::RenderLook;

/// Renders decoded frames for export, through the same grade as the viewer.
///
/// Implemented by each GPU backend (Direct3D 11 in [`crate::d3d11`]). Not required to be
/// `Send`: [`crate::ExportHandle::spawn`] creates the renderer on the export thread.
pub trait FrameRenderer {
    /// The device decoders should decode onto, so hardware-decoded frames are sampled
    /// without copies. `None` decodes to CPU memory.
    fn device(&self) -> Option<Arc<dyn GpuDevice>>;

    /// Renders `frame` with `look` at export quality, fitted into `width` x `height` with
    /// black around it, into `out` as 16-bit RGBA rows (`width * height * 4` values). The
    /// values are the display signal of `look.output` (the Rec.709 transfer for delivery)
    /// with full-range code values. `out` may be reused between calls.
    fn render(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
        out: &mut Vec<u16>,
    ) -> Result<(), String>;

    /// The GPU or renderer, for reports.
    fn describe(&self) -> String;
}
