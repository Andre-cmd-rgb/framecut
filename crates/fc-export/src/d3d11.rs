//! The Direct3D 11 renderer as an export [`FrameRenderer`]: the same device, shader and
//! decoder-texture import as the viewer, rendering to 16-bit targets that are read back
//! with one frame of overlap.

use std::sync::Arc;

use fc_gpu_d3d11::{AdapterPreference, D3d11Device, Renderer};
use fc_media::{GpuDevice, VideoFrame};
use fc_render::RenderLook;

use crate::FrameRenderer;

#[derive(Debug)]
pub struct D3d11FrameRenderer {
    renderer: Renderer,
    device: Arc<D3d11Device>,
}

impl D3d11FrameRenderer {
    /// On the integrated GPU where there are two, as the power policy prefers.
    pub fn new() -> Result<D3d11FrameRenderer, String> {
        D3d11FrameRenderer::with_adapter(AdapterPreference::MinimumPower)
    }

    pub fn with_adapter(preference: AdapterPreference) -> Result<D3d11FrameRenderer, String> {
        let device = D3d11Device::new(preference).map_err(|e| format!("Direct3D 11: {e}"))?;
        let renderer = Renderer::new(device.clone()).map_err(|e| e.to_string())?;
        Ok(D3d11FrameRenderer { renderer, device })
    }

    pub fn adapter_name(&self) -> &str {
        self.device.adapter_name()
    }

    /// The underlying renderer, for previews of the same frames.
    pub fn renderer(&mut self) -> &mut Renderer {
        &mut self.renderer
    }
}

impl FrameRenderer for D3d11FrameRenderer {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        Some(self.device.clone())
    }

    fn begin(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        self.renderer
            .begin_rgba16(frame, look, width, height)
            .map_err(|e| e.to_string())
    }

    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        self.renderer.finish_rgba16(out).map_err(|e| e.to_string())
    }

    fn depth(&self) -> usize {
        Renderer::PIPELINE_DEPTH
    }

    fn describe(&self) -> String {
        format!("Direct3D 11 on {}", self.device.adapter_name())
    }
}
