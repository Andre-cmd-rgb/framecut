//! Flat rectangles over a picture that was just drawn ([`crate::FILLS_HLSL`]): the viewer's
//! safe-area guides. Only [`crate::Viewer`] draws them, into its back buffer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use fc_render::{FILLS_PER_DRAW, Fill, FillParams, ViewerGuides};
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;

use crate::composite::premultiplied_over;
use crate::renderer::{
    RenderError, Renderer, blob_bytes, compile, constant_buffer_desc, write_constants,
};
use crate::{FILLS_HLSL, fills_entry_points as entries};

pub(crate) struct Bytecode {
    vs: Vec<u8>,
    ps: Vec<u8>,
}

/// Compiles both entry points of [`FILLS_HLSL`] for Shader Model 5.0.
pub(crate) fn compile_all() -> Result<Bytecode, RenderError> {
    let bytes = |entry: &str, target: &str| {
        compile(FILLS_HLSL, entry, target).map(|b| blob_bytes(&b).to_vec())
    };
    Ok(Bytecode {
        vs: bytes(entries::VS_FILL, "vs_5_0")?,
        ps: bytes(entries::FS_FILL, "ps_5_0")?,
    })
}

/// The compiled entry points, compiled on first use (a few lines of shader, once per process).
fn bytecode() -> Result<&'static Bytecode, RenderError> {
    static BYTECODE: OnceLock<Result<Bytecode, String>> = OnceLock::new();
    BYTECODE
        .get_or_init(|| compile_all().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| RenderError::Unsupported(e.clone()))
}

/// The shaders, blend state and constant buffer on one device.
pub(crate) struct FillPipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    over: ID3D11BlendState,
    params: ID3D11Buffer,
}

impl FillPipeline {
    fn new(d: &ID3D11Device) -> Result<FillPipeline, RenderError> {
        let code = bytecode()?;
        let over = premultiplied_over(d)?;
        // SAFETY: bytecode compiled for these stages and a valid buffer descriptor.
        unsafe {
            let mut vs = None;
            d.CreateVertexShader(&code.vs, None, Some(&mut vs))?;
            let mut ps = None;
            d.CreatePixelShader(&code.ps, None, Some(&mut ps))?;
            let mut params = None;
            d.CreateBuffer(
                &constant_buffer_desc(std::mem::size_of::<FillParams>()),
                None,
                Some(&mut params),
            )?;
            Ok(FillPipeline {
                vs: vs.expect("vertex shader"),
                ps: ps.expect("pixel shader"),
                over,
                params: params.expect("constant buffer"),
            })
        }
    }

    /// Records the draws of `fills` into `target`, of `size`. [`unbind`] afterwards, also when
    /// this fails.
    ///
    /// # Safety
    ///
    /// The target belongs to the context's device and the caller holds the context lock.
    unsafe fn draw(
        &self,
        ctx: &ID3D11DeviceContext,
        fills: &[Fill],
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
    ) -> Result<(), RenderError> {
        // SAFETY: the caller's contract; the buffer has exactly the params' size.
        unsafe {
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: size.0 as f32,
                Height: size.1 as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.RSSetState(None);
            ctx.OMSetBlendState(&self.over, None, u32::MAX);
            ctx.OMSetDepthStencilState(None, 0);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            for part in fills.chunks(FILLS_PER_DRAW) {
                let (params, vertices) = FillParams::new(part, size);
                write_constants(ctx, &self.params, params.as_bytes())?;
                ctx.Draw(vertices, 0);
            }
        }
        Ok(())
    }
}

/// Leaves the context as the other draws on this device expect it: no target bound, default
/// blend state, and no constants of ours.
///
/// # Safety
///
/// The caller holds the context lock.
unsafe fn unbind(ctx: &ID3D11DeviceContext) {
    // SAFETY: plain state calls on a live context.
    unsafe {
        ctx.VSSetConstantBuffers(0, Some(&[None]));
        ctx.OMSetRenderTargets(None, None);
        ctx.OMSetBlendState(None, None, u32::MAX);
    }
}

impl Renderer {
    /// Draws `guides` over the picture `target` (of `size`, shown at the size of `window`)
    /// holds. Fails only when the device is lost: a picture without its guides is better than
    /// none, so anything else is logged, once.
    pub(crate) fn draw_guides(
        &mut self,
        guides: &ViewerGuides,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        window: (u32, u32),
    ) -> Result<(), RenderError> {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        match self.draw_fills(&guides.fills(size, window), target, size) {
            Ok(()) => Ok(()),
            Err(e @ RenderError::DeviceLost(_)) => Err(e),
            Err(e) => {
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    log::warn!("cannot draw the viewer's guides: {e}");
                }
                Ok(())
            }
        }
    }

    /// Draws `fills`, in order, over what `target` (of `size`) holds. Not a submission of its
    /// own: it belongs to the picture under it.
    fn draw_fills(
        &mut self,
        fills: &[Fill],
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
    ) -> Result<(), RenderError> {
        if fills.is_empty() {
            return Ok(());
        }
        let dev = Arc::clone(&self.dev);
        if self.fills.is_none() {
            let made = FillPipeline::new(&dev.device).map_err(|e| self.on_error(e))?;
            self.fills = Some(made);
        }
        let pipeline = self.fills.as_ref().expect("made above");
        let context = dev.lock_context();
        // SAFETY: the target is on this device and the lock is held.
        let result = unsafe {
            let result = pipeline.draw(&dev.context, fills, target, size);
            unbind(&dev.context);
            result
        };
        drop(context);
        result.map_err(|e| self.on_error(e))
    }
}
