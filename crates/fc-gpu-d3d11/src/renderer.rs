//! Draws decoded frames through the grade shader.

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_color::Lut3d;
use fc_media::{FrameData, GpuApi, NativeTexture, VideoFrame};
use fc_render::{
    GradeSettings, ParamsError, PixelRect, PlaneFormat, PlaneSetup, RenderLook, ShaderParams, UvTransform,
    build_params, fit_rect,
};
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE3D;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{IUnknown, Interface, PCSTR};

use crate::{D3d11Device, GRADE_HLSL, entry_points};

#[derive(Debug)]
pub enum RenderError {
    Unsupported(String),
    Params(ParamsError),
    Device(windows::core::Error),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::Unsupported(s) => write!(f, "unsupported frame: {s}"),
            RenderError::Params(e) => write!(f, "{e}"),
            RenderError::Device(e) => write!(f, "Direct3D 11: {e}"),
        }
    }
}

impl std::error::Error for RenderError {}

impl From<windows::core::Error> for RenderError {
    fn from(e: windows::core::Error) -> Self {
        RenderError::Device(e)
    }
}

impl From<ParamsError> for RenderError {
    fn from(e: ParamsError) -> Self {
        RenderError::Params(e)
    }
}

/// Per-draw measurements for traces.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderStats {
    /// The frame was sampled straight from the decoder's texture.
    pub zero_copy: bool,
    /// Bytes uploaded from CPU memory for this draw.
    pub upload_bytes: usize,
    /// CPU time spent recording the draw.
    pub cpu_time: Duration,
    /// Of `cpu_time`, waiting for the device context's lock, which hardware decoders on
    /// other threads share.
    pub lock_wait: Duration,
    /// Where the picture landed in the target.
    pub rect: PixelRect,
}

/// An 8-bit RGBA image read back from the GPU.
#[derive(Debug, Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

struct SrvEntry {
    /// Texture, array slice and the plane formats its views read.
    key: (usize, u32, [PlaneFormat; 2]),
    _texture: ID3D11Texture2D,
    views: [ID3D11ShaderResourceView; 2],
    size: (u32, u32),
    last_use: u64,
}

struct UploadPlane {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    size: (u32, u32),
    format: PlaneFormat,
}

const SRV_CACHE: usize = 48;
/// Draws after which an unused decoder view is dropped: longer than any decoder's pool takes
/// to come round, short enough (1.6 s at 60 fps, 4 s at 24) to free old pools after a cut.
const SRV_STALE_DRAWS: u64 = 2 * SRV_CACHE as u64;

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer").field("device", &self.dev).field("cached_views", &self.srvs.len()).finish()
    }
}

/// Draws frames with the grade shader. Used from one thread at a time; renderers on other
/// threads may share the device (each draw holds the context lock).
pub struct Renderer {
    dev: Arc<D3d11Device>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    dummy_lut: ID3D11ShaderResourceView,
    lut: Option<(Arc<Lut3d>, ID3D11ShaderResourceView)>,
    srvs: Vec<SrvEntry>,
    uploads: Vec<UploadPlane>,
    tick: u64,
    readback_targets: Option<ReadbackTargets>,
    /// Pipelined export readback: pictures submitted and not yet read, oldest first, and
    /// targets ready for reuse.
    in_flight: std::collections::VecDeque<ReadbackTargets>,
    spare_targets: Vec<ReadbackTargets>,
}

pub(crate) fn compile(entry: &str, target: &str) -> Result<ID3DBlob, RenderError> {
    let entry = std::ffi::CString::new(entry).unwrap();
    let target = std::ffi::CString::new(target).unwrap();
    let mut blob = None;
    let mut errors = None;
    // SAFETY: source and names are valid for the call.
    let r = unsafe {
        D3DCompile(
            GRADE_HLSL.as_ptr() as *const c_void,
            GRADE_HLSL.len(),
            PCSTR(c"grade.hlsl".as_ptr() as *const u8),
            None,
            None,
            PCSTR(entry.as_ptr() as *const u8),
            PCSTR(target.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            Some(&mut errors),
        )
    };
    if let Err(e) = r {
        let msg = errors
            .map(|b: ID3DBlob| unsafe {
                String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()))
                    .into_owned()
            })
            .unwrap_or_default();
        return Err(RenderError::Unsupported(format!("shader compile failed: {e} {msg}")));
    }
    Ok(blob.expect("blob"))
}

fn blob_bytes(b: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns this memory for its lifetime.
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

fn dxgi_format(f: PlaneFormat) -> DXGI_FORMAT {
    match f {
        PlaneFormat::R8 => DXGI_FORMAT_R8_UNORM,
        PlaneFormat::Rg8 => DXGI_FORMAT_R8G8_UNORM,
        PlaneFormat::R16 => DXGI_FORMAT_R16_UNORM,
        PlaneFormat::Rg16 => DXGI_FORMAT_R16G16_UNORM,
    }
}

/// Whether a decoder texture can hold the planes `setup` reads, at array slice `slice`: a
/// two-plane 4:2:0 texture (NV12 for 8-bit planes, P010 or P016 for 16-bit ones, the formats
/// D3D11 decoders write) with that slice, single-sampled and made shader-readable (FFmpeg's
/// decoders on the renderer's device ask for that; on their own devices they don't).
fn check_decoder_texture(desc: &D3D11_TEXTURE2D_DESC, slice: u32, setup: &PlaneSetup) -> Result<(), RenderError> {
    if desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 == 0 || desc.SampleDesc.Count != 1 {
        return Err(RenderError::Unsupported(format!(
            "decoder texture is not shader-readable (bind flags {:#x}, {} samples)",
            desc.BindFlags, desc.SampleDesc.Count
        )));
    }
    let formats_fit = match (setup.formats[0], setup.formats[1]) {
        (PlaneFormat::R8, PlaneFormat::Rg8) => desc.Format == DXGI_FORMAT_NV12,
        (PlaneFormat::R16, PlaneFormat::Rg16) => desc.Format == DXGI_FORMAT_P010 || desc.Format == DXGI_FORMAT_P016,
        _ => false,
    };
    if setup.planes != 2 || setup.chroma_div != (2, 2) || !formats_fit {
        return Err(RenderError::Unsupported(format!(
            "decoder texture format {:?} doesn't hold the frame's {}-plane layout",
            desc.Format, setup.planes
        )));
    }
    if slice >= desc.ArraySize {
        return Err(RenderError::Unsupported(format!(
            "decoder texture has {} array slices, the frame names slice {slice}",
            desc.ArraySize
        )));
    }
    Ok(())
}

/// Whether `texture` was created by `device`. Compares COM identities, so a texture made
/// through another interface of the same device still counts as its own.
pub(crate) fn owned_by(texture: &ID3D11Texture2D, device: &ID3D11Device) -> bool {
    // SAFETY: GetDevice on a live texture returns its device with a new reference.
    let Ok(owner) = (unsafe { texture.GetDevice() }) else { return false };
    match (owner.cast::<IUnknown>(), device.cast::<IUnknown>()) {
        (Ok(a), Ok(b)) => a.as_raw() == b.as_raw(),
        _ => false,
    }
}

fn array_srv_desc(format: DXGI_FORMAT, slice: u32) -> D3D11_SHADER_RESOURCE_VIEW_DESC {
    D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DArray: D3D11_TEX2D_ARRAY_SRV { MostDetailedMip: 0, MipLevels: 1, FirstArraySlice: slice, ArraySize: 1 },
        },
    }
}

impl Renderer {
    pub fn new(dev: Arc<D3d11Device>) -> Result<Renderer, RenderError> {
        let vs_blob = compile(entry_points::VS_MAIN, "vs_5_0")?;
        let ps_blob = compile(entry_points::FS_MAIN, "ps_5_0")?;
        let d = &dev.device;
        // SAFETY: standard resource creation with valid descriptors.
        unsafe {
            let mut vs = None;
            d.CreateVertexShader(blob_bytes(&vs_blob), None, Some(&mut vs))?;
            let mut ps = None;
            d.CreatePixelShader(blob_bytes(&ps_blob), None, Some(&mut ps))?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<ShaderParams>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cbuffer = None;
            d.CreateBuffer(&cb_desc, None, Some(&mut cbuffer))?;

            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let mut sampler = None;
            d.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;

            let dummy_lut = create_lut_texture(d, 2, &[[0.0f32; 4]; 8])?;
            Ok(Renderer {
                dev,
                vs: vs.expect("vs"),
                ps: ps.expect("ps"),
                cbuffer: cbuffer.expect("cbuffer"),
                sampler: sampler.expect("sampler"),
                dummy_lut,
                lut: None,
                srvs: Vec::new(),
                uploads: Vec::new(),
                tick: 0,
                readback_targets: None,
                in_flight: std::collections::VecDeque::new(),
                spare_targets: Vec::new(),
            })
        }
    }

    pub fn device(&self) -> &Arc<D3d11Device> {
        &self.dev
    }

    /// Drops the cached views of decoder textures. Each keeps its decoder's whole surface pool
    /// alive, so a sink that no longer holds a frame (a gap, a closed timeline) lets them go
    /// at once instead of after [`SRV_STALE_DRAWS`] more draws, which may never come.
    pub fn release_decoder_views(&mut self) {
        self.srvs.clear();
    }

    /// Decoder texture slices with cached views, for tests.
    pub fn cached_decoder_views(&self) -> usize {
        self.srvs.len()
    }

    /// Views of a decoder texture slice, cached by texture and slice.
    ///
    /// An entry keeps its texture alive (so the key can't be reused by another texture), and
    /// with it the decoder's whole surface pool. Entries not drawn for [`SRV_STALE_DRAWS`]
    /// draws are dropped, so a closed decoder's pool is freed shortly after a cut instead of
    /// staying pinned while newer pools fill the cache.
    ///
    /// Before any view is made, the handle must be a texture of this renderer's device whose
    /// format holds `setup`'s planes and which has the slice: anything else is refused with
    /// an error, never handed to the driver. Cached entries passed these checks for the same
    /// texture, slice and plane formats, and hold their texture, so a cache hit needs none.
    fn gpu_views(&mut self, native: NativeTexture, setup: &PlaneSetup) -> Result<usize, RenderError> {
        self.tick += 1;
        let tick = self.tick;
        self.srvs.retain(|e| tick - e.last_use <= SRV_STALE_DRAWS);
        let key = (native.handle as usize, native.slice, [setup.formats[0], setup.formats[1]]);
        if let Some(i) = self.srvs.iter().position(|e| e.key == key) {
            self.srvs[i].last_use = self.tick;
            return Ok(i);
        }
        // SAFETY: `GpuSurface` implementations guarantee a null handle or a live
        // `ID3D11Texture2D` for a D3D11 surface. QueryInterface checks that it is one.
        let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&native.handle) }
            .ok_or_else(|| RenderError::Unsupported("the surface has no Direct3D 11 texture".into()))?
            .cast::<ID3D11Texture2D>()
            .map_err(|e| RenderError::Unsupported(format!("the surface's handle is not a 2D texture ({e})")))?;
        // Views of another device's texture are undefined in the driver (the runtime checks
        // only with the debug layer) and can corrupt memory: refuse them.
        if !owned_by(&texture, &self.dev.device) {
            return Err(RenderError::Unsupported(
                "decoder texture belongs to another Direct3D 11 device; decoders must use the renderer's device \
                 or deliver CPU frames"
                    .into(),
            ));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain query of a live texture.
        unsafe { texture.GetDesc(&mut desc) };
        check_decoder_texture(&desc, native.slice, setup)?;
        let slice = native.slice;
        let mut views = Vec::with_capacity(2);
        for format in [setup.formats[0], setup.formats[1]] {
            let mut srv = None;
            let d = array_srv_desc(dxgi_format(format), slice);
            unsafe { self.dev.device.CreateShaderResourceView(&texture, Some(&d), Some(&mut srv)) }.map_err(|e| {
                RenderError::Unsupported(format!(
                    "decoder texture is not shader-readable on this device ({e}); the decoder must use the renderer's device"
                ))
            })?;
            views.push(srv.expect("srv"));
        }
        if self.srvs.len() >= SRV_CACHE {
            let oldest = self.srvs.iter().enumerate().min_by_key(|(_, e)| e.last_use).map(|(i, _)| i).unwrap();
            self.srvs.swap_remove(oldest);
        }
        let views: [ID3D11ShaderResourceView; 2] = [views[0].clone(), views[1].clone()];
        self.srvs.push(SrvEntry { key, _texture: texture, views, size: (desc.Width, desc.Height), last_use: self.tick });
        Ok(self.srvs.len() - 1)
    }

    /// Uploads CPU planes into reusable textures. Returns bytes uploaded.
    fn upload(&mut self, frame: &VideoFrame, setup: &PlaneSetup) -> Result<usize, RenderError> {
        let FrameData::Cpu(planes) = &frame.data else { unreachable!() };
        let mut bytes = 0;
        for i in 0..setup.planes as usize {
            let size = setup.plane_size(i, frame.width, frame.height);
            let format = setup.formats[i];
            let reuse = self.uploads.get(i).is_some_and(|p| p.size == size && p.format == format);
            if !reuse {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: dxgi_format(format),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                let mut srv = None;
                // SAFETY: valid descriptors.
                unsafe {
                    self.dev.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                    let tex = tex.as_ref().expect("texture");
                    self.dev.device.CreateShaderResourceView(tex, Some(&array_srv_desc(desc.Format, 0)), Some(&mut srv))?;
                }
                let plane = UploadPlane { texture: tex.unwrap(), view: srv.unwrap(), size, format };
                if i < self.uploads.len() {
                    self.uploads[i] = plane;
                } else {
                    self.uploads.push(plane);
                }
            }
            let data = planes.plane(i);
            let stride = planes.stride(i);
            let row_bytes = (size.0 as usize).checked_mul(format.bytes_per_texel() as usize);
            let needed = stride.checked_mul(size.1 as usize);
            let (Some(row_bytes), Some(needed), Ok(pitch)) = (row_bytes, needed, u32::try_from(stride)) else {
                return Err(RenderError::Unsupported(format!("plane {i}'s size is out of range")));
            };
            if data.len() < needed || stride < row_bytes {
                return Err(RenderError::Unsupported(format!("plane {i} is smaller than expected")));
            }
            // SAFETY: `data` holds `size.1` rows of `pitch` bytes, each at least a texture row.
            unsafe {
                self.dev.context.UpdateSubresource(&self.uploads[i].texture, 0, None, data.as_ptr() as *const c_void, pitch, 0);
            }
            bytes += needed;
        }
        Ok(bytes)
    }

    fn lut_view(&mut self, grade: &GradeSettings) -> Result<ID3D11ShaderResourceView, RenderError> {
        let Some(setup) = grade.lut.as_ref().filter(|l| l.strength > 0.0) else {
            return Ok(self.dummy_lut.clone());
        };
        // Holding the `Arc` keeps its address from being reused by a different LUT.
        if let Some((cached, v)) = &self.lut
            && Arc::ptr_eq(cached, &setup.lut)
        {
            return Ok(v.clone());
        }
        let lut = &setup.lut;
        let n = lut.size();
        let mut data = Vec::with_capacity(n * n * n);
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    let v = lut.at(r, g, b);
                    data.push([v[0] as f32, v[1] as f32, v[2] as f32, 1.0]);
                }
            }
        }
        let view = create_lut_texture(&self.dev.device, n as u32, &data)?;
        self.lut = Some((Arc::clone(&setup.lut), view.clone()));
        Ok(view)
    }

    /// Records a draw of `frame` into `rtv`, fitted into a `target` of the given size and
    /// cleared to `background` around it.
    pub(crate) fn draw(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        rtv: &ID3D11RenderTargetView,
        target: (u32, u32),
        dither_bits: Option<u8>,
        background: [f32; 4],
    ) -> Result<RenderStats, RenderError> {
        let start = Instant::now();
        let setup = PlaneSetup::for_layout(&frame.layout)
            .ok_or_else(|| RenderError::Unsupported(format!("pixel format {}", frame.layout.format)))?;
        let v = frame.visible;
        let inside = |start: u32, len: u32, total: u32| u64::from(start) + u64::from(len) <= u64::from(total);
        if !inside(v.x, v.width, frame.width) || !inside(v.y, v.height, frame.height) {
            return Err(RenderError::Unsupported(format!(
                "visible region {v:?} outside the {}x{} picture",
                frame.width, frame.height
            )));
        }
        // The whole sequence (upload, state, draw, unbind) runs without another thread's
        // context calls in between, so renderers on other threads can share the device.
        let dev = Arc::clone(&self.dev);
        let waiting = Instant::now();
        let _context = dev.lock_context();
        let lock_wait = waiting.elapsed();

        let (views, tex_size, zero_copy, upload_bytes) = match &frame.data {
            FrameData::Gpu(surface) => {
                if surface.api() != GpuApi::D3D11 {
                    return Err(RenderError::Unsupported(format!("{:?} surface", surface.api())));
                }
                let i = self.gpu_views(surface.native(), &setup)?;
                let e = &self.srvs[i];
                if frame.width > e.size.0 || frame.height > e.size.1 {
                    return Err(RenderError::Unsupported(format!(
                        "a {}x{} frame on a {}x{} decoder texture",
                        frame.width, frame.height, e.size.0, e.size.1
                    )));
                }
                ((e.views[0].clone(), e.views[1].clone(), e.views[1].clone()), e.size, true, 0)
            }
            FrameData::Cpu(_) => {
                let bytes = self.upload(frame, &setup)?;
                let v0 = self.uploads[0].view.clone();
                let v1 = self.uploads[1].view.clone();
                let v2 = if setup.planes == 3 { self.uploads[2].view.clone() } else { v1.clone() };
                ((v0, v1, v2), (frame.width, frame.height), false, bytes)
            }
        };

        let visible = (frame.visible.width.max(1), frame.visible.height.max(1));
        // Displayed shape: pixel aspect first (anamorphic proxies), then rotation.
        let (pn, pd) = (look.pixel_aspect.0.max(1) as u64, look.pixel_aspect.1.max(1) as u64);
        let square = (((visible.0 as u64 * pn + pd / 2) / pd).max(1) as u32, visible.1);
        let displayed = if look.rotation % 180 == 90 { (square.1, square.0) } else { square };
        let rect = fit_rect(displayed, target);
        let uv = UvTransform::new(
            look.rotation,
            (visible.0 as f32 / tex_size.0 as f32, visible.1 as f32 / tex_size.1 as f32),
        );
        let chroma = (tex_size.0.div_ceil(setup.chroma_div.0), tex_size.1.div_ceil(setup.chroma_div.1));
        let params = build_params(&setup, &look.color, &look.grade, look.output, uv, chroma, dither_bits)?;
        let lut = self.lut_view(&look.grade)?;

        let ctx = &self.dev.context;
        // SAFETY: all resources belong to this device; the constant buffer is mapped for
        // writing exactly its size.
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&self.cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            std::ptr::copy_nonoverlapping(params.as_bytes().as_ptr(), mapped.pData as *mut u8, params.as_bytes().len());
            ctx.Unmap(&self.cbuffer, 0);

            ctx.ClearRenderTargetView(rtv, &background);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: rect.x as f32,
                TopLeftY: rect.y as f32,
                Width: rect.width as f32,
                Height: rect.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            // Default rasterizer, blend and depth state: nothing else on this device may
            // leave its own behind.
            ctx.RSSetState(None);
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.OMSetDepthStencilState(None, 0);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            ctx.PSSetShaderResources(1, Some(&[Some(views.0), Some(views.1), Some(views.2), Some(lut)]));
            ctx.PSSetSamplers(5, Some(&[Some(self.sampler.clone())]));
            if rect.width > 0 && rect.height > 0 {
                ctx.Draw(3, 0);
            }
            // Unbind so decoders can write to these textures again without hazards.
            ctx.PSSetShaderResources(1, Some(&[None, None, None, None]));
            ctx.OMSetRenderTargets(None, None);
        }
        Ok(RenderStats { zero_copy, upload_bytes, cpu_time: start.elapsed(), lock_wait, rect })
    }

    /// Renders `frame` into a new `width` x `height` RGBA8 image (letterboxed) and reads it
    /// back. For tests, thumbnails and stills; playback uses [`crate::Viewer`].
    pub fn render_to_image(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
    ) -> Result<RgbaImage, RenderError> {
        let bytes = self.readback(frame, look, width, height, DXGI_FORMAT_R8G8B8A8_UNORM, 4, Some(8))?;
        Ok(RgbaImage { width, height, pixels: bytes })
    }

    /// Renders `frame` at export quality into a `width` x `height` RGBA image with 16 bits
    /// per channel (no dither) and reads it back. Targets are reused between calls of the
    /// same size, so exporting a sequence allocates once.
    pub fn render_to_image16(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
    ) -> Result<Rgba16Image, RenderError> {
        let mut pixels = Vec::new();
        self.render_to_rgba16(frame, look, width, height, &mut pixels)?;
        Ok(Rgba16Image { width, height, pixels })
    }

    /// [`Renderer::render_to_image16`] into `out` (resized to `width * height * 4` values,
    /// RGBA rows). Reusing `out` between frames, export reads back without allocating or
    /// converting: rows are copied straight from the mapped texture.
    pub fn render_to_rgba16(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
        out: &mut Vec<u16>,
    ) -> Result<(), RenderError> {
        out.resize(width as usize * height as usize * 4, 0);
        // SAFETY: any bytes are a valid u16; the texture holds little-endian values, the
        // byte order of every machine Direct3D 11 runs on.
        let bytes = unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, out.len() * 2) };
        self.readback_into(frame, look, width, height, DXGI_FORMAT_R16G16B16A16_UNORM, 8, None, bytes)
    }

    #[allow(clippy::too_many_arguments)]
    fn readback(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bytes_per_pixel: usize,
        dither_bits: Option<u8>,
    ) -> Result<Vec<u8>, RenderError> {
        let mut pixels = vec![0; width as usize * height as usize * bytes_per_pixel];
        self.readback_into(frame, look, width, height, format, bytes_per_pixel, dither_bits, &mut pixels)?;
        Ok(pixels)
    }

    /// Draws into the readback target, copies it to the staging texture and reads `height`
    /// rows of `width * bytes_per_pixel` bytes into `out`.
    #[allow(clippy::too_many_arguments)]
    fn readback_into(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bytes_per_pixel: usize,
        dither_bits: Option<u8>,
        out: &mut [u8],
    ) -> Result<(), RenderError> {
        let reuse = self.readback_targets.as_ref().is_some_and(|t| t.size == (width, height) && t.format == format);
        if !reuse {
            self.readback_targets = Some(ReadbackTargets::new(&self.dev.device, (width, height), format)?);
        }
        let t = self.readback_targets.as_ref().unwrap();
        let (target, rtv, staging) = (t.target.clone(), t.rtv.clone(), t.staging.clone());
        self.draw(frame, look, &rtv, (width, height), dither_bits, [0.0, 0.0, 0.0, 1.0])?;
        let row_bytes = width as usize * bytes_per_pixel;
        assert!(out.len() >= row_bytes * height as usize, "readback buffer too small");
        // SAFETY: the staging texture is mapped for reading `height` rows of `row_bytes`.
        unsafe {
            let ctx = &self.dev.context;
            ctx.CopyResource(&staging, &target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            for (row, dst) in out.chunks_exact_mut(row_bytes).take(height as usize).enumerate() {
                let src = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
                dst.copy_from_slice(std::slice::from_raw_parts(src, row_bytes));
            }
            ctx.Unmap(&staging, 0);
            Ok(())
        }
    }

    /// Starts rendering `frame` like [`Renderer::render_to_rgba16`] without waiting for the
    /// GPU: the picture is drawn, copied to a staging texture and submitted. Read it with
    /// [`Renderer::finish_rgba16`]; pictures come back in the order they were started. With
    /// one picture in flight the GPU renders the next frame while the CPU reads the last.
    /// At most [`Renderer::PIPELINE_DEPTH`] pictures can be in flight.
    pub fn begin_rgba16(&mut self, frame: &VideoFrame, look: &RenderLook, width: u32, height: u32) -> Result<(), RenderError> {
        if self.in_flight.len() >= Self::PIPELINE_DEPTH {
            return Err(RenderError::Unsupported("too many pictures in flight; finish one first".into()));
        }
        let format = DXGI_FORMAT_R16G16B16A16_UNORM;
        let slot = match self.spare_targets.iter().position(|t| t.size == (width, height) && t.format == format) {
            Some(i) => self.spare_targets.swap_remove(i),
            None => ReadbackTargets::new(&self.dev.device, (width, height), format)?,
        };
        if let Err(e) = self.draw(frame, look, &slot.rtv, (width, height), None, [0.0, 0.0, 0.0, 1.0]) {
            self.spare_targets.push(slot);
            return Err(e);
        }
        // SAFETY: copying between our own textures, then submitting the recorded work.
        unsafe {
            self.dev.context.CopyResource(&slot.staging, &slot.target);
            self.dev.context.Flush();
        }
        self.in_flight.push_back(slot);
        Ok(())
    }

    /// Waits for the oldest picture started with [`Renderer::begin_rgba16`] and reads it into
    /// `out` (resized to `width * height * 4` values, RGBA rows).
    pub fn finish_rgba16(&mut self, out: &mut Vec<u16>) -> Result<(), RenderError> {
        let slot = self.in_flight.pop_front().ok_or_else(|| RenderError::Unsupported("no picture in flight".into()))?;
        let (width, height) = slot.size;
        let row_bytes = width as usize * 8;
        out.resize(width as usize * height as usize * 4, 0);
        // SAFETY: as in `render_to_rgba16`; the staging texture is mapped for reading
        // `height` rows of `row_bytes`.
        let result = unsafe {
            let bytes = std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, out.len() * 2);
            let ctx = &self.dev.context;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&slot.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map(|()| {
                for (row, dst) in bytes.chunks_exact_mut(row_bytes).enumerate() {
                    let src = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
                    dst.copy_from_slice(std::slice::from_raw_parts(src, row_bytes));
                }
                ctx.Unmap(&slot.staging, 0);
            })
        };
        self.spare_targets.push(slot);
        self.spare_targets.truncate(Self::PIPELINE_DEPTH);
        Ok(result?)
    }

    /// Pictures started with [`Renderer::begin_rgba16`] and not yet finished.
    pub fn pictures_in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Pictures that can be in flight at once.
    pub const PIPELINE_DEPTH: usize = 2;
}

struct ReadbackTargets {
    size: (u32, u32),
    format: DXGI_FORMAT,
    target: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    staging: ID3D11Texture2D,
}

impl ReadbackTargets {
    /// A render target and a CPU-readable staging copy of it.
    fn new(d: &ID3D11Device, size: (u32, u32), format: DXGI_FORMAT) -> Result<ReadbackTargets, RenderError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        // SAFETY: valid descriptors.
        unsafe {
            let mut target = None;
            d.CreateTexture2D(&desc, None, Some(&mut target))?;
            let target = target.unwrap();
            let mut rtv = None;
            d.CreateRenderTargetView(&target, None, Some(&mut rtv))?;
            let mut staging = None;
            d.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            Ok(ReadbackTargets { size, format, target, rtv: rtv.unwrap(), staging: staging.unwrap() })
        }
    }
}

/// A 16-bit-per-channel RGBA image read back from the GPU, for export.
#[derive(Debug, Clone)]
pub struct Rgba16Image {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` values, RGBA, row by row.
    pub pixels: Vec<u16>,
}

fn create_lut_texture(d: &ID3D11Device, n: u32, data: &[[f32; 4]]) -> Result<ID3D11ShaderResourceView, RenderError> {
    let desc = D3D11_TEXTURE3D_DESC {
        Width: n,
        Height: n,
        Depth: n,
        MipLevels: 1,
        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr() as *const c_void,
        SysMemPitch: n * 16,
        SysMemSlicePitch: n * n * 16,
    };
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE3D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture3D: D3D11_TEX3D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
    };
    // SAFETY: `data` holds n³ RGBA f32 texels.
    unsafe {
        let mut tex = None;
        d.CreateTexture3D(&desc, Some(&init), Some(&mut tex))?;
        let mut srv = None;
        d.CreateShaderResourceView(tex.as_ref().unwrap(), Some(&srv_desc), Some(&mut srv))?;
        Ok(srv.unwrap())
    }
}

/// Device and texture checks on WARP, Direct3D's CPU rasterizer: no GPU needed.
#[cfg(test)]
mod tests {
    use std::any::Any;

    use fc_color::{BitDepth, ProfileRegistry, Range, YuvMatrix};
    use fc_core::Time;
    use fc_media::{ChromaSubsampling, ColorTags, GpuSurface, PixelLayout, Rect};
    use fc_render::{ColorSetup, OutputEncoding};

    use super::*;

    const SIZE: u32 = 64;

    fn warp() -> Option<Arc<D3d11Device>> {
        match D3d11Device::warp() {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("skipping: no WARP device ({e})");
                None
            }
        }
    }

    /// A slice of a texture array, like a decoder's surface.
    #[derive(Debug)]
    struct Surface(ID3D11Texture2D, u32);

    // SAFETY: Direct3D 11 resources are free-threaded.
    unsafe impl Send for Surface {}
    unsafe impl Sync for Surface {}

    // SAFETY: `native` is the texture this surface holds a reference to.
    unsafe impl GpuSurface for Surface {
        fn api(&self) -> GpuApi {
            GpuApi::D3D11
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn native(&self) -> NativeTexture {
            NativeTexture { handle: self.0.as_raw(), slice: self.1 }
        }
    }

    /// A two-slice texture array like a decoder's pool, when the device has `format`.
    fn texture(dev: &D3d11Device, format: DXGI_FORMAT) -> Option<ID3D11Texture2D> {
        texture_bound(dev, format, D3D11_BIND_SHADER_RESOURCE.0 as u32)
    }

    /// [`texture`] with other bind flags.
    fn texture_bound(dev: &D3d11Device, format: DXGI_FORMAT, bind: u32) -> Option<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: SIZE,
            Height: SIZE,
            MipLevels: 1,
            ArraySize: 2,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: valid descriptor, no initial data.
        unsafe { dev.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.ok().and(tex)
    }

    /// NV12 where the device can sample it, else R8 (the device check comes first).
    fn pool(dev: &D3d11Device) -> ID3D11Texture2D {
        texture(dev, DXGI_FORMAT_NV12).or_else(|| texture(dev, DXGI_FORMAT_R8_UNORM)).expect("an R8 texture array")
    }

    /// An 8-bit 4:2:0 frame of `size` on slice `slice` of `texture`.
    fn frame_on(texture: &ID3D11Texture2D, slice: u32, size: u32) -> VideoFrame {
        VideoFrame {
            stream: 0,
            pts: Time::ZERO,
            duration: None,
            width: size,
            height: size,
            visible: Rect { x: 0, y: 0, width: size, height: size },
            layout: PixelLayout {
                format: "nv12".into(),
                bit_depth: 8,
                chroma: ChromaSubsampling::Cs420,
                planar: true,
                alpha: false,
            },
            color: ColorTags::UNKNOWN,
            data: FrameData::Gpu(Arc::new(Surface(texture.clone(), slice))),
        }
    }

    fn frame(texture: &ID3D11Texture2D) -> VideoFrame {
        frame_on(texture, 1, SIZE)
    }

    fn look() -> RenderLook {
        let profile = ProfileRegistry::with_builtins().get("apple-log").unwrap().clone();
        RenderLook {
            color: ColorSetup::from_profile(&profile, Some(YuvMatrix::Bt709), Some(Range::Limited), BitDepth::EIGHT),
            grade: GradeSettings::default(),
            rotation: 0,
            pixel_aspect: (1, 1),
            output: OutputEncoding::Rec709,
        }
    }

    fn refused(renderer: &mut Renderer, frame: &VideoFrame, why: &str) {
        let err = renderer.render_to_image(frame, &look(), SIZE, SIZE).unwrap_err().to_string();
        assert!(err.contains(why), "expected `{why}`: {err}");
    }

    #[test]
    fn textures_know_their_device() {
        let (Some(a), Some(b)) = (warp(), warp()) else { return };
        let texture = pool(&b);
        assert!(owned_by(&texture, &b.device));
        assert!(!owned_by(&texture, &a.device), "two devices on one adapter are still two devices");
    }

    #[test]
    fn another_devices_texture_is_refused_not_drawn() {
        let (Some(renderer_device), Some(decoder_device)) = (warp(), warp()) else { return };
        let mut renderer = Renderer::new(renderer_device).unwrap();
        let foreign = frame(&pool(&decoder_device));
        for _ in 0..2 {
            refused(&mut renderer, &foreign, "another Direct3D 11 device");
        }
        assert_eq!(renderer.cached_decoder_views(), 0, "nothing of the foreign texture is kept");
        assert!(renderer.begin_rgba16(&foreign, &look(), SIZE, SIZE).is_err());
        assert_eq!(renderer.pictures_in_flight(), 0);
    }

    #[test]
    fn textures_that_dont_hold_the_frame_are_refused() {
        let Some(dev) = warp() else { return };
        let mut renderer = Renderer::new(dev.clone()).unwrap();
        // An R8 array passed off as NV12: views of it would read the wrong bytes.
        let r8 = texture(&dev, DXGI_FORMAT_R8_UNORM).expect("an R8 texture array");
        refused(&mut renderer, &frame(&r8), "doesn't hold");
        assert_eq!(renderer.cached_decoder_views(), 0);
        let Some(nv12) = texture(&dev, DXGI_FORMAT_NV12) else {
            return eprintln!("skipping the NV12 cases: WARP can't sample NV12 here");
        };
        refused(&mut renderer, &frame_on(&nv12, 2, SIZE), "slice 2");
        // A decoder pool made without shader access (as FFmpeg makes them on its own
        // devices): refused by the check, not left to view creation.
        match texture_bound(&dev, DXGI_FORMAT_NV12, 0) {
            Some(unbound) => refused(&mut renderer, &frame(&unbound), "not shader-readable"),
            None => eprintln!("skipping the unbound case: WARP can't make that NV12 texture"),
        }
        refused(&mut renderer, &frame_on(&nv12, 1, SIZE * 2), "128x128 frame on a 64x64");
        let mut outside = frame(&nv12);
        outside.visible.x = 8;
        refused(&mut renderer, &outside, "visible region");
        // The same texture, slice and size as the decoder made them draws.
        renderer.render_to_image(&frame(&nv12), &look(), SIZE, SIZE).unwrap();
        assert_eq!(renderer.cached_decoder_views(), 1);
    }
}
