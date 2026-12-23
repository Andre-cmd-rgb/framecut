//! A video output that renders offscreen: same decode, import and grade work as the viewer,
//! without a window. For headless benches and tests.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use fc_playback::plan::{FramePlan, Target as PlanTarget};
use fc_playback::{PreviewQuality, SinkError, SinkPresent};
use fc_render::OutputEncoding;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::D3d11Device;
use crate::composite::sink_target;
use crate::renderer::{RenderError, RenderStats, Renderer};
use crate::sink::{Gpu, TargetListener};
use crate::viewer::PresentInfo;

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
    /// Counts changes of the size frames render at and of the device
    /// ([`PlanTarget::surface`]).
    surface: u64,
    /// Replacements of a lost device to fail, for tests.
    #[cfg(test)]
    fail_replacements: u32,
}

impl State {
    /// The target frames render into now, made if needed.
    fn target(&mut self) -> Result<(ID3D11RenderTargetView, (u32, u32)), RenderError> {
        match self.quality {
            PreviewQuality::Full => Ok((self.full.rtv.clone(), self.full.size)),
            PreviewQuality::Reduced => {
                let size = PreviewQuality::Reduced.render_size(self.full.size);
                if self.reduced.as_ref().is_none_or(|t| t.size != size) {
                    self.reduced = Some(Target::new(self.renderer.device(), size)?);
                }
                let t = self.reduced.as_ref().expect("made above");
                Ok((t.rtv.clone(), t.size))
            }
        }
    }

    /// Draws into the current target with `draw` and submits it.
    fn draw(
        &mut self,
        draw: impl FnOnce(
            &mut Renderer,
            &ID3D11RenderTargetView,
            (u32, u32),
        ) -> Result<RenderStats, RenderError>,
    ) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let (rtv, size) = self.target().map_err(|e| self.renderer.on_error(e))?;
        let render = draw(&mut self.renderer, &rtv, size)?;
        let submitting = Instant::now();
        // SAFETY: submitting recorded work.
        unsafe { self.renderer.device().context.Flush() };
        // Neither the draws nor the flush say when the device is gone.
        if let Some(loss) = self.renderer.device().lost() {
            return Err(RenderError::DeviceLost(loss));
        }
        Ok(PresentInfo {
            render,
            presented_at: Instant::now(),
            cpu_time: start.elapsed(),
            submit: submitting.elapsed(),
            present_count: None,
        })
    }

    /// Moves to a new device, once the one it has is lost.
    fn replace_device(&mut self) -> Result<(), RenderError> {
        #[cfg(test)]
        if let Some(left) = self.fail_replacements.checked_sub(1) {
            self.fail_replacements = left;
            return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL).into());
        }
        let device = self.renderer.device().replacement()?;
        let full = Target::new(&device, self.full.size)?;
        self.renderer = Renderer::new(device)?;
        self.full = full;
        self.reduced = None;
        self.surface += 1;
        Ok(())
    }
}

/// Renders every shown frame into an offscreen target and flushes it to the GPU. At reduced
/// preview quality it renders into a smaller target, as the viewer does (the viewer's display
/// scaling is done by the compositor, so it has no counterpart here).
///
/// A lost device is replaced by the show that finds it: that show fails with
/// [`RenderError::DeviceLost`], and the listener is called as [`crate::Viewer`] does. Unlike the
/// viewer it has no thread that keeps trying: when that fails too, only the next show tries
/// again. The playback engine shows nothing without a device; it asks for one when it plays or
/// seeks and in `Engine::try_device`.
pub struct OffscreenSink {
    state: Mutex<State>,
    /// The device generation, for the decode thread while `state` is held for a draw. Taken
    /// after `state`, for a few instructions.
    gpu: Mutex<Gpu>,
    on_target_change: TargetListener,
}

// SAFETY: D3D11 work is serialized by the mutex and the device's multithread protection.
unsafe impl Send for OffscreenSink {}
unsafe impl Sync for OffscreenSink {}

impl std::fmt::Debug for OffscreenSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OffscreenSink")
            .field("device", &self.gpu().device)
            .finish()
    }
}

impl OffscreenSink {
    pub fn new(
        device: Arc<D3d11Device>,
        size: (u32, u32),
    ) -> Result<Arc<OffscreenSink>, RenderError> {
        let full = Target::new(&device, size)?;
        let renderer = Renderer::new(device)?;
        Ok(Arc::new(OffscreenSink {
            gpu: Mutex::new(Gpu::of(&renderer)),
            state: Mutex::new(State {
                renderer,
                full,
                reduced: None,
                quality: PreviewQuality::Full,
                surface: 0,
                #[cfg(test)]
                fail_replacements: 0,
            }),
            on_target_change: TargetListener::default(),
        }))
    }

    fn gpu(&self) -> Gpu {
        self.gpu.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Draws with `draw` into the current target and submits it. When the device turns out to
    /// be lost, replaces it before the error is returned.
    fn draw(
        &self,
        mut s: std::sync::MutexGuard<'_, State>,
        draw: impl FnOnce(
            &mut Renderer,
            &ID3D11RenderTargetView,
            (u32, u32),
        ) -> Result<RenderStats, RenderError>,
    ) -> Result<PresentInfo, RenderError> {
        let result = s.draw(draw);
        if !matches!(result, Err(RenderError::DeviceLost(_))) {
            return result;
        }
        match s.replace_device() {
            Ok(()) => {
                *self.gpu.lock().unwrap_or_else(|e| e.into_inner()) = Gpu::of(&s.renderer);
                drop(s);
                self.on_target_change.notify();
            }
            Err(e) => log::warn!("cannot replace the lost graphics device: {e}"),
        }
        result
    }

    /// Fails the next `n` replacements of a lost device.
    #[cfg(test)]
    pub(crate) fn fail_replacements(&self, n: u32) {
        self.lock().fail_replacements = n;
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
            s.renderer.device(),
            s.quality.render_size(s.full.size),
            output,
            BLACK,
            s.surface,
        )
    }

    /// As [`crate::Viewer::set_on_target_change`]: called when a quality step changes the
    /// target, or a lost device was replaced.
    pub fn set_on_target_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        self.on_target_change.set(listener);
    }

    /// As [`crate::Viewer::prepare_plan`].
    pub fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        self.gpu().prepare_plan(plan)
    }

    /// Draws `plan` into the current target and flushes it, as [`crate::Viewer::show_plan`]
    /// presents it (black instead of the viewer's background). Fails with
    /// [`RenderError::TargetChanged`], drawing nothing, for a plan bound to another target.
    pub fn show_plan(&self, plan: &FramePlan<'_>) -> Result<PresentInfo, RenderError> {
        let s = self.lock();
        let t = &plan.target;
        let size = s.quality.render_size(s.full.size);
        let device = s.renderer.device().id();
        if (t.width, t.height) != size || t.surface != s.surface || t.device != device {
            return Err(RenderError::TargetChanged);
        }
        self.draw(s, |renderer, rtv, _| renderer.draw_plan(plan, rtv, BLACK))
    }
}

impl fc_playback::VideoSink for OffscreenSink {
    fn device(&self) -> Option<Arc<dyn fc_media::GpuDevice>> {
        Some(self.gpu().device)
    }

    fn target(&self, output: OutputEncoding) -> PlanTarget {
        OffscreenSink::target(self, output)
    }

    fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), SinkError> {
        OffscreenSink::prepare_plan(self, plan).map_err(Into::into)
    }

    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        Ok(OffscreenSink::show_plan(self, plan)?.into())
    }

    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.set_on_target_change(move || listener());
    }

    /// Clears the target and releases everything the renderer holds
    /// ([`Renderer::release_all`]).
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        self.draw(self.lock(), |renderer, rtv, _| {
            // The flush that follows also has D3D11 destroy what was released.
            renderer.release_all();
            // SAFETY: clearing our own target.
            unsafe {
                let context = &renderer.device().context;
                context.ClearRenderTargetView(rtv, &BLACK);
            }
            Ok(RenderStats::default())
        })
        .map(Into::into)
        .map_err(Into::into)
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
            self.on_target_change.notify();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use fc_playback::VideoSink;
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_RESET;

    use super::*;
    use crate::testing::{skipped, solid, wait_until, warp};

    /// Shows a solid color, bound for the target `sink` has now.
    fn show(sink: &OffscreenSink) -> Result<PresentInfo, RenderError> {
        solid(sink.target(OutputEncoding::Rec709), |plan| {
            sink.show_plan(plan)
        })
    }

    #[test]
    fn a_lost_device_is_replaced_by_the_show_that_finds_it() {
        let Some(dev) = warp() else { return };
        let sink = OffscreenSink::new(Arc::clone(&dev), (64, 48)).unwrap();
        let (tx, changes) = mpsc::channel();
        sink.set_on_target_change(move || tx.send(()).unwrap());
        show(&sink).unwrap();
        sink.set_preview_quality(PreviewQuality::Reduced, false);
        show(&sink).unwrap();
        assert_eq!(changes.try_iter().count(), 1, "the quality step");

        let before = sink.target(OutputEncoding::Rec709);
        dev.watch().pretend_lost(DXGI_ERROR_DEVICE_RESET);
        let e = show(&sink).unwrap_err();
        assert!(e.to_string().contains("was reset"), "{e}");
        assert_eq!(changes.try_iter().count(), 1, "bind again");
        let after = sink.target(OutputEncoding::Rec709);
        assert_ne!(after.device, before.device);
        assert_ne!(after.surface, before.surface);
        assert_eq!((after.width, after.height), (before.width, before.height));
        assert_eq!(VideoSink::device(&*sink).unwrap().lost(), None);
        assert!(show(&sink).is_ok());
        assert!(sink.show_gap().is_ok());
    }

    /// A closed timeline's LUTs and titles go with it, not only its frames.
    #[test]
    fn a_closed_timeline_leaves_nothing_on_the_device() {
        let Some(dev) = warp() else { return };
        let sink = OffscreenSink::new(dev, (64, 48)).unwrap();
        let lut = Arc::new(fc_color::Lut3d::from_fn(2, |rgb| rgb).unwrap());
        sink.lock().renderer.assets.lut(&lut).unwrap();
        assert_eq!(sink.resources().luts, 1);
        sink.show_gap().unwrap();
        assert_eq!(sink.resources().luts, 0);
    }

    /// The same with a device Direct3D itself removes.
    #[test]
    fn a_removed_device_is_noticed_and_replaced() {
        let (dev, below) = match D3d11Device::removable() {
            Ok(made) => made,
            Err(e) => return skipped(format_args!("a real removal: no D3D11On12 ({e})")),
        };
        let sink = OffscreenSink::new(Arc::clone(&dev), (64, 48)).unwrap();
        show(&sink).unwrap();
        assert_eq!(dev.lost(), None);
        let (tx, told) = mpsc::channel();
        dev.watch().on_loss(move |loss| tx.send(loss).unwrap());

        // SAFETY: removing a device is what this call is for.
        unsafe { below.RemoveDevice() };
        match told.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(loss) => eprintln!("noticed while idle: {loss}"),
            Err(_) => skipped("the notice while idle: D3D11On12 didn't give one"),
        }
        // Direct3D 11 may learn of it only from work it submits, some draws later.
        let mut failed = None;
        wait_until("a show that finds the device removed", || {
            failed = show(&sink).err();
            failed.is_some()
        });
        let e = failed.unwrap();
        let loss = dev.lost().expect("the reason of the removal");
        assert_eq!(e.to_string(), loss.to_string());
        assert_ne!(sink.target(OutputEncoding::Rec709).device, dev.id());
        show(&sink).unwrap();
    }
}
