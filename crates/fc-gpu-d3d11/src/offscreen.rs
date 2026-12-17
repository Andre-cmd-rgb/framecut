//! A video output that renders offscreen: same decode, import and grade work as the viewer,
//! without a window. For headless benches and tests.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use fc_media::VideoFrame;
use fc_playback::PreviewQuality;
use fc_render::RenderLook;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::D3d11Device;
use crate::renderer::{RenderError, Renderer};

struct Target {
    rtv: ID3D11RenderTargetView,
    size: (u32, u32),
}

impl Target {
    fn new(device: &D3d11Device, size: (u32, u32)) -> Result<Target, RenderError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        // SAFETY: valid descriptor; one RTV on the new texture.
        unsafe {
            let mut tex = None;
            device.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let mut rtv = None;
            device.device.CreateRenderTargetView(tex.as_ref().unwrap(), None, Some(&mut rtv))?;
            Ok(Target { rtv: rtv.unwrap(), size })
        }
    }
}

struct State {
    renderer: Renderer,
    full: Target,
    /// The target at [`PreviewQuality::Reduced`], made on first use.
    reduced: Option<Target>,
    quality: PreviewQuality,
}

/// Renders every shown frame into an offscreen target and flushes it to the GPU. At reduced
/// preview quality it renders into a smaller target, as the viewer does (the viewer's display
/// scaling is done by the compositor, so it has no counterpart here).
pub struct OffscreenSink {
    device: Arc<D3d11Device>,
    state: Mutex<State>,
}

// SAFETY: D3D11 work is serialized by the mutex and the device's multithread protection.
unsafe impl Send for OffscreenSink {}
unsafe impl Sync for OffscreenSink {}

impl std::fmt::Debug for OffscreenSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OffscreenSink").field("device", &self.device).finish()
    }
}

impl OffscreenSink {
    pub fn new(device: Arc<D3d11Device>, size: (u32, u32)) -> Result<Arc<OffscreenSink>, RenderError> {
        let full = Target::new(&device, size)?;
        let renderer = Renderer::new(device.clone())?;
        Ok(Arc::new(OffscreenSink {
            device,
            state: Mutex::new(State { renderer, full, reduced: None, quality: PreviewQuality::Full }),
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The size frames are rendered at now.
    pub fn render_size(&self) -> (u32, u32) {
        let s = self.lock();
        s.quality.render_size(s.full.size)
    }

    /// Decoder texture slices the renderer holds views of (each keeps its decoder's surface
    /// pool alive), for tests.
    pub fn cached_decoder_views(&self) -> usize {
        self.lock().renderer.cached_decoder_views()
    }
}

impl fc_playback::VideoSink for OffscreenSink {
    fn device(&self) -> Option<Arc<dyn fc_media::GpuDevice>> {
        Some(self.device.clone())
    }

    fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<fc_playback::SinkPresent, String> {
        let start = Instant::now();
        let mut s = self.lock();
        let (rtv, size) = match s.quality {
            PreviewQuality::Full => (s.full.rtv.clone(), s.full.size),
            PreviewQuality::Reduced => {
                let size = PreviewQuality::Reduced.render_size(s.full.size);
                if s.reduced.as_ref().is_none_or(|t| t.size != size) {
                    s.reduced = Some(Target::new(&self.device, size).map_err(|e| e.to_string())?);
                }
                let t = s.reduced.as_ref().expect("made above");
                (t.rtv.clone(), t.size)
            }
        };
        let stats = s.renderer.draw(&frame, &look, &rtv, size, Some(8), [0.0, 0.0, 0.0, 1.0]).map_err(|e| e.to_string())?;
        let submitting = Instant::now();
        // SAFETY: submitting recorded work.
        unsafe { self.device.context.Flush() };
        Ok(fc_playback::SinkPresent {
            cpu_time: start.elapsed(),
            zero_copy: stats.zero_copy,
            lock_wait: stats.lock_wait,
            submit: submitting.elapsed(),
        })
    }

    /// Clears the targets and drops the views that keep decoder surfaces alive.
    fn show_gap(&self) -> Result<fc_playback::SinkPresent, String> {
        let start = Instant::now();
        let mut s = self.lock();
        s.renderer.release_decoder_views();
        let submitting;
        // SAFETY: clearing our own targets, then submitting the work (which also lets D3D11
        // destroy the released views).
        unsafe {
            self.device.context.ClearRenderTargetView(&s.full.rtv, &[0.0, 0.0, 0.0, 1.0]);
            if let Some(t) = &s.reduced {
                self.device.context.ClearRenderTargetView(&t.rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            submitting = Instant::now();
            self.device.context.Flush();
        }
        Ok(fc_playback::SinkPresent { cpu_time: start.elapsed(), submit: submitting.elapsed(), ..Default::default() })
    }

    fn set_preview_quality(&self, quality: PreviewQuality, _redraw: bool) -> bool {
        self.lock().quality = quality;
        true
    }

    /// Hands the decoder's queued work to the GPU from the decode thread. Decoders share the
    /// immediate context, so otherwise the present thread's flush (or `Present`) submits it,
    /// against its deadline. Software frames left nothing queued.
    fn prepare(&self, frame: &VideoFrame) {
        if frame.is_gpu() {
            // SAFETY: submitting recorded work on the device's immediate context.
            unsafe { self.device.context.Flush() };
        }
    }
}
