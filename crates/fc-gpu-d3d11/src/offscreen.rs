//! A video output that renders offscreen: same decode, import and grade work as the viewer,
//! without a window. For headless benches and tests.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use fc_media::VideoFrame;
use fc_playback::PreviewQuality;
use fc_playback::plan::{FramePlan, Target as PlanTarget};
use fc_render::{OutputEncoding, RenderLook};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::D3d11Device;
use crate::assets::Assets;
use crate::composite::{prepare, sink_target};
use crate::renderer::{RenderError, Renderer};
use crate::viewer::{PresentInfo, TargetListener};

const BLACK: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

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
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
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
            device
                .device
                .CreateRenderTargetView(tex.as_ref().unwrap(), None, Some(&mut rtv))?;
            Ok(Target {
                rtv: rtv.unwrap(),
                size,
            })
        }
    }
}

struct State {
    renderer: Renderer,
    full: Target,
    /// The target at [`PreviewQuality::Reduced`], made on first use.
    reduced: Option<Target>,
    quality: PreviewQuality,
    /// Counts changes of the size frames render at ([`PlanTarget::surface`]).
    surface: u64,
}

impl State {
    /// The target frames render into now, made if needed.
    fn target(
        &mut self,
        device: &D3d11Device,
    ) -> Result<(ID3D11RenderTargetView, (u32, u32)), RenderError> {
        match self.quality {
            PreviewQuality::Full => Ok((self.full.rtv.clone(), self.full.size)),
            PreviewQuality::Reduced => {
                let size = PreviewQuality::Reduced.render_size(self.full.size);
                if self.reduced.as_ref().is_none_or(|t| t.size != size) {
                    self.reduced = Some(Target::new(device, size)?);
                }
                let t = self.reduced.as_ref().expect("made above");
                Ok((t.rtv.clone(), t.size))
            }
        }
    }
}

/// Renders every shown frame into an offscreen target and flushes it to the GPU. At reduced
/// preview quality it renders into a smaller target, as the viewer does (the viewer's display
/// scaling is done by the compositor, so it has no counterpart here).
pub struct OffscreenSink {
    device: Arc<D3d11Device>,
    assets: Arc<Assets>,
    state: Mutex<State>,
    on_target_change: Mutex<Option<TargetListener>>,
}

// SAFETY: D3D11 work is serialized by the mutex and the device's multithread protection.
unsafe impl Send for OffscreenSink {}
unsafe impl Sync for OffscreenSink {}

impl std::fmt::Debug for OffscreenSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OffscreenSink")
            .field("device", &self.device)
            .finish()
    }
}

impl OffscreenSink {
    pub fn new(
        device: Arc<D3d11Device>,
        size: (u32, u32),
    ) -> Result<Arc<OffscreenSink>, RenderError> {
        let full = Target::new(&device, size)?;
        let renderer = Renderer::new(device.clone())?;
        Ok(Arc::new(OffscreenSink {
            device,
            assets: renderer.assets.clone(),
            state: Mutex::new(State {
                renderer,
                full,
                reduced: None,
                quality: PreviewQuality::Full,
                surface: 0,
            }),
            on_target_change: Mutex::new(None),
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

    /// GPU resources the sink's renderer holds, for tests and traces.
    pub fn resources(&self) -> crate::Resources {
        self.lock().renderer.resources()
    }

    /// What frame plans for this sink are bound for: the size it renders at now, `output`
    /// with 8-bit dither, a black matte, this device and the surface generation.
    pub fn target(&self, output: OutputEncoding) -> PlanTarget {
        let s = self.lock();
        sink_target(
            &self.device,
            s.quality.render_size(s.full.size),
            output,
            BLACK,
            s.surface,
        )
    }

    /// As [`crate::Viewer::set_on_target_change`]: called when a quality step changes the
    /// target.
    pub fn set_on_target_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self
            .on_target_change
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(listener));
    }

    /// As [`crate::Viewer::prepare_plan`].
    pub fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        if plan.target.device != self.device.id() {
            return Err(RenderError::TargetChanged);
        }
        prepare(&self.device, &self.assets, plan)
    }

    /// Draws `plan` into the current target and flushes it, as [`crate::Viewer::show_plan`]
    /// presents it (black instead of the viewer's background). Fails with
    /// [`RenderError::TargetChanged`], drawing nothing, for a plan bound to another target.
    pub fn show_plan(&self, plan: &FramePlan<'_>) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let mut s = self.lock();
        let t = &plan.target;
        let size = s.quality.render_size(s.full.size);
        if (t.width, t.height) != size || t.surface != s.surface || t.device != self.device.id() {
            return Err(RenderError::TargetChanged);
        }
        let (rtv, _) = s.target(&self.device)?;
        let render = s.renderer.draw_plan(plan, &rtv, BLACK)?;
        let submitting = Instant::now();
        // SAFETY: submitting recorded work.
        unsafe { self.device.context.Flush() };
        Ok(PresentInfo {
            render,
            presented_at: Instant::now(),
            cpu_time: start.elapsed(),
            submit: submitting.elapsed(),
            present_count: None,
        })
    }

    /// Releases every GPU resource the sink's renderer holds (see [`Renderer::release_all`]).
    pub fn release_all(&self) {
        self.lock().renderer.release_all();
    }
}

impl fc_playback::VideoSink for OffscreenSink {
    fn device(&self) -> Option<Arc<dyn fc_media::GpuDevice>> {
        Some(self.device.clone())
    }

    fn show(
        &self,
        frame: VideoFrame,
        look: RenderLook,
    ) -> Result<fc_playback::SinkPresent, String> {
        let start = Instant::now();
        let mut s = self.lock();
        let (rtv, size) = s.target(&self.device).map_err(|e| e.to_string())?;
        let stats = s
            .renderer
            .draw(&frame, &look, &rtv, size, Some(8), BLACK)
            .map_err(|e| e.to_string())?;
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
            self.device
                .context
                .ClearRenderTargetView(&s.full.rtv, &BLACK);
            if let Some(t) = &s.reduced {
                self.device.context.ClearRenderTargetView(&t.rtv, &BLACK);
            }
            submitting = Instant::now();
            self.device.context.Flush();
        }
        Ok(fc_playback::SinkPresent {
            cpu_time: start.elapsed(),
            submit: submitting.elapsed(),
            ..Default::default()
        })
    }

    fn set_preview_quality(&self, quality: PreviewQuality, _redraw: bool) -> bool {
        let mut s = self.lock();
        let before = s.quality.render_size(s.full.size);
        s.quality = quality;
        let changed = s.quality.render_size(s.full.size) != before;
        if changed {
            s.surface += 1;
        }
        drop(s);
        if changed {
            let listener = self
                .on_target_change
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(listener) = listener {
                listener();
            }
        }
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
