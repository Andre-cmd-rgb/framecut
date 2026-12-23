//! Two pictures side by side in the viewer's back buffer: both sides of a cut while it is
//! trimmed ([`crate::Viewer::show_pair`]).
//!
//! Each picture is drawn like the viewer's one picture, into a texture of its own size, and
//! copied to its place: every draw covers its whole target, and dithers by its position in it.
//! One texture serves both, one after the other on the immediate context.

use std::sync::Arc;
use std::time::Instant;

use fc_playback::plan::FramePlan;
use fc_render::PixelRect;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::renderer::{RenderError, RenderStats, Renderer};

/// What one of the two pictures is drawn into.
pub(crate) struct HalfTarget {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    size: (u32, u32),
}

impl HalfTarget {
    /// In the viewer's back buffer's format: copies don't convert.
    fn new(d: &ID3D11Device, size: (u32, u32)) -> windows::core::Result<HalfTarget> {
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
        let (mut texture, mut rtv) = (None, None);
        // SAFETY: a valid descriptor, and a view of the texture just made.
        unsafe {
            d.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or_else(windows::core::Error::empty)?;
            d.CreateRenderTargetView(&texture, None, Some(&mut rtv))?;
            Ok(HalfTarget {
                texture,
                rtv: rtv.ok_or_else(windows::core::Error::empty)?,
                size,
            })
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.size.0 as usize * self.size.1 as usize * 4
    }
}

impl Renderer {
    /// Fills `target` with `background` and draws the plans at their `places` in it, both of
    /// the size the plans are bound for. A missing plan leaves its place empty. The caller
    /// presents next.
    pub(crate) fn draw_pair(
        &mut self,
        plans: [Option<&FramePlan<'_>>; 2],
        target: &ID3D11RenderTargetView,
        places: [PixelRect; 2],
        background: [f32; 4],
    ) -> Result<RenderStats, RenderError> {
        let result = self.record_pair(plans, target, places, background);
        if result.is_err() {
            // Nothing is presented, but the frames of the half that was drawn are let go only
            // once the GPU has read them.
            let _context = self.dev.lock_context();
            // SAFETY: submitting recorded work on the device's immediate context.
            unsafe { self.dev.context.Flush() };
        }
        result
    }

    fn record_pair(
        &mut self,
        plans: [Option<&FramePlan<'_>>; 2],
        target: &ID3D11RenderTargetView,
        places: [PixelRect; 2],
        background: [f32; 4],
    ) -> Result<RenderStats, RenderError> {
        let start = Instant::now();
        let dev = Arc::clone(&self.dev);
        let size = (places[0].width, places[0].height);
        // Taken out while the renderer draws into it; a failed draw leaves none behind.
        let half = match self.half.take() {
            Some(half) if half.size == size => half,
            _ => HalfTarget::new(&dev.device, size).map_err(|e| self.on_error(e.into()))?,
        };
        // SAFETY: a live view has its resource.
        let whole = unsafe { target.GetResource() }.map_err(|e| self.on_error(e.into()))?;
        {
            let _context = dev.lock_context();
            // SAFETY: clearing a target of this device.
            unsafe { dev.context.ClearRenderTargetView(target, &background) };
        }
        let mut total = RenderStats {
            zero_copy: true,
            ..RenderStats::default()
        };
        for (plan, place) in plans.into_iter().zip(places) {
            let Some(plan) = plan else { continue };
            debug_assert_eq!((plan.target.width, plan.target.height), half.size);
            let stats = self.draw_plan(plan, &half.rtv, background)?;
            total.zero_copy &= stats.zero_copy;
            total.upload_bytes += stats.upload_bytes;
            total.lock_wait += stats.lock_wait;
            total.layers += stats.layers;
            total.draws += stats.draws;
            total.intermediate |= stats.intermediate;
            total.missing += stats.missing;
            let _context = dev.lock_context();
            // SAFETY: two textures of this device in one format, neither bound (draws leave
            // nothing bound), and the place is inside the target.
            unsafe {
                dev.context.CopySubresourceRegion(
                    &whole,
                    0,
                    place.x as u32,
                    place.y as u32,
                    0,
                    &half.texture,
                    0,
                    None,
                );
            }
        }
        self.half = Some(half);
        total.zero_copy &= total.layers > 0;
        total.cpu_time = start.elapsed();
        Ok(total)
    }
}
