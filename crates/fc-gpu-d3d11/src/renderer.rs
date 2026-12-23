//! Draws decoded frames through the grade shader. Frame plans and compositions go through the
//! compositing passes (`composite.rs`), which share this file's imports, uploads and caches.
//!
//! Every submission prepares outside the device context's lock (decoder views, upload
//! textures, LUT and title textures, shader parameters: device calls only), then takes the
//! lock for the uploads, the bind/draw/unbind sequence and copies, and leaves the context with
//! nothing bound and default state.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_media::{DeviceLoss, FrameData, GpuApi, NativeTexture, VideoFrame};
use fc_playback::plan::FrameLease;
use fc_render::{
    OutputEncoding, ParamsError, PixelRect, PlaneFormat, PlaneSetup, RenderLook, ShaderParams,
    build_params, place, source_params,
};
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{IUnknown, Interface, PCSTR};

use crate::assets::{Assets, create_lut_texture};
use crate::composite::{Compositor, FileInput, Scratch};
use crate::fills::FillPipeline;
use crate::pair::HalfTarget;
use crate::{D3d11Device, GRADE_HLSL, entry_points};

#[derive(Debug)]
pub enum RenderError {
    Unsupported(String),
    Params(ParamsError),
    Device(windows::core::Error),
    /// The device stopped working (removed, reset, hung): the renderer has released
    /// everything it held and never draws again. The sinks replace their device and renderer
    /// themselves and say so (see [`crate::Viewer::set_on_target_change`]); whoever owns a
    /// renderer makes both anew ([`D3d11Device::replacement`]).
    DeviceLost(DeviceLoss),
    /// The plan was bound for another target (size, surface generation or device) than the
    /// sink has now. Nothing was drawn and the previous picture stays; bind the frame again
    /// with the sink's current target.
    TargetChanged,
    /// An export picture for which there was nothing to draw for this many sides it shows (see
    /// [`RenderStats::missing`]). A film must not go without them.
    Incomplete(u16),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::Unsupported(s) => write!(f, "unsupported frame: {s}"),
            RenderError::Params(e) => write!(f, "{e}"),
            RenderError::Device(e) => write!(f, "Direct3D 11: {e}"),
            RenderError::DeviceLost(loss) => write!(f, "{loss}"),
            RenderError::TargetChanged => {
                write!(f, "the frame was bound for a target the sink no longer has")
            }
            RenderError::Incomplete(n) => {
                write!(
                    f,
                    "{n} of the pictures or titles the frame shows can't be drawn"
                )
            }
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
    /// Every file drawn was sampled straight from its decoder's texture.
    pub zero_copy: bool,
    /// Bytes uploaded from CPU memory for this draw.
    pub upload_bytes: usize,
    /// CPU time spent recording the draw.
    pub cpu_time: Duration,
    /// Of `cpu_time`, waiting for the device context's lock, which hardware decoders on
    /// other threads share.
    pub lock_wait: Duration,
    /// Where the picture landed in the target: the fit of a direct draw, the whole target
    /// for a composite.
    pub rect: PixelRect,
    /// Groups that contributed: 0 for a gap, 1 for a direct draw or a single group.
    pub layers: u16,
    /// Draw calls recorded (clears not counted).
    pub draws: u16,
    /// The frame went through the accumulator (several groups).
    pub intermediate: bool,
    /// Sides the plan shows that the renderer had nothing to draw for (a file without a
    /// look, a title whose image doesn't match its crop): drawn as transparent. Never in an
    /// export ([`RenderError::Incomplete`]).
    pub missing: u16,
}

/// An 8-bit RGBA image read back from the GPU.
#[derive(Debug, Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// GPU resources a renderer holds, for tests, traces and leak checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resources {
    /// Decoder texture slices with cached views (each keeps its decoder's pool alive).
    pub decoder_views: usize,
    /// Upload texture sets for CPU frames, and their bytes.
    pub upload_sets: usize,
    pub upload_bytes: usize,
    /// Resident LUT textures and their bytes.
    pub luts: usize,
    pub lut_bytes: usize,
    /// Resident title textures and their bytes.
    pub titles: usize,
    pub title_bytes: usize,
    /// The compositing accumulator, if one is allocated.
    pub accumulator_bytes: usize,
    /// The target each of two pictures side by side is drawn in, if one is allocated.
    pub pair_bytes: usize,
    /// Readback targets: in flight, spare and the one for synchronous reads.
    pub readback_slots: usize,
    /// Export pictures started and not yet finished, and the frames they hold.
    pub in_flight: usize,
    pub held_frames: usize,
    /// Totals since the renderer was made: upload sets, LUT and title textures created.
    pub upload_sets_made: u64,
    pub lut_uploads: u64,
    pub title_uploads: u64,
}

struct SrvEntry {
    /// Texture, array slice and the plane formats its views read.
    key: (usize, u32, [PlaneFormat; 2]),
    _texture: ID3D11Texture2D,
    views: [ID3D11ShaderResourceView; 2],
    size: (u32, u32),
    last_use: u64,
}

const SRV_CACHE: usize = 48;
/// Submissions after which an unused decoder view is dropped: longer than any decoder's pool
/// takes to come round, short enough (1.6 s at 60 fps, 4 s at 24) to free old pools after a
/// cut.
const SRV_STALE_DRAWS: u64 = 2 * SRV_CACHE as u64;

/// Submissions that may still be reading an upload set: a set written for submission `s` is
/// written again at `s + UPLOAD_LAG` at the earliest, so an upload never targets a texture a
/// submitted draw still reads (which makes the driver copy or wait).
const UPLOAD_LAG: u64 = 2;
/// Upload sets kept at most while frames use fewer: two concurrent software inputs times the
/// submissions that may be in flight.
const MAX_UPLOAD_SETS: usize = 2 * UPLOAD_LAG as usize;
/// Submissions after which an unused upload set is dropped.
const UPLOAD_STALE: u64 = 120;

/// Plane formats and sizes of a CPU frame's upload textures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UploadShape {
    planes: u8,
    formats: [PlaneFormat; 3],
    sizes: [(u32, u32); 3],
}

impl UploadShape {
    fn of(setup: &PlaneSetup, width: u32, height: u32) -> UploadShape {
        UploadShape {
            planes: setup.planes,
            formats: setup.formats,
            sizes: [0, 1, 2].map(|i| setup.plane_size(i, width, height)),
        }
    }

    fn bytes(&self) -> usize {
        (0..self.planes as usize)
            .map(|i| {
                self.sizes[i].0 as usize
                    * self.sizes[i].1 as usize
                    * self.formats[i].bytes_per_texel() as usize
            })
            .sum()
    }
}

struct UploadSet {
    shape: UploadShape,
    textures: Vec<ID3D11Texture2D>,
    views: [ID3D11ShaderResourceView; 3],
    /// The submission that last wrote it.
    last_use: u64,
}

impl UploadSet {
    fn new(d: &ID3D11Device, shape: UploadShape) -> Result<UploadSet, RenderError> {
        let mut textures = Vec::with_capacity(3);
        let mut views = Vec::with_capacity(3);
        for i in 0..shape.planes as usize {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: shape.sizes[i].0,
                Height: shape.sizes[i].1,
                MipLevels: 1,
                ArraySize: 1,
                Format: dxgi_format(shape.formats[i]),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            let mut srv = None;
            // SAFETY: valid descriptors.
            unsafe {
                d.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex = tex.as_ref().expect("texture");
                d.CreateShaderResourceView(
                    tex,
                    Some(&array_srv_desc(desc.Format, 0)),
                    Some(&mut srv),
                )?;
            }
            textures.push(tex.expect("texture"));
            views.push(srv.expect("view"));
        }
        // Two-plane layouts read the chroma pair for Cb and Cr.
        let third = views.get(2).unwrap_or(&views[1]).clone();
        let views = [views[0].clone(), views[1].clone(), third];
        Ok(UploadSet {
            shape,
            textures,
            views,
            last_use: 0,
        })
    }
}

/// What the passes need of one file, prepared outside the context lock.
pub(crate) struct BoundFile {
    /// Planes for bindings 1–3 (or 7–9); a two-plane frame repeats its chroma view.
    pub views: [ID3D11ShaderResourceView; 3],
    pub lut: ID3D11ShaderResourceView,
    pub params: ShaderParams,
    /// The displayed picture in the target.
    pub fit: PixelRect,
    pub zero_copy: bool,
    /// The upload set to fill inside the lock and its bytes, for a CPU frame not yet
    /// uploaded in this submission.
    pub upload: Option<(usize, usize)>,
}

/// A frame kept alive while the GPU may read it: held for its drop, never read.
#[allow(dead_code)]
pub(crate) enum Held {
    /// The plan's lease, so the frame pool counts it as in use.
    Lease(FrameLease),
    /// A frame given without a lease: its buffer or decoder surface.
    Data(FrameData),
}

impl Held {
    pub(crate) fn of(file: FileInput<'_>) -> Held {
        match file.lease {
            Some(lease) => Held::Lease(lease.clone()),
            None => Held::Data(file.frame.data.clone()),
        }
    }
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer")
            .field("device", &self.dev)
            .field("cached_views", &self.srvs.len())
            .finish()
    }
}

/// Draws frames with the grade shader and composites frame plans. Used from one thread at a
/// time; renderers on other threads may share the device (each submission holds the context
/// lock while it records).
pub struct Renderer {
    pub(crate) dev: Arc<D3d11Device>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
    pub(crate) sampler: ID3D11SamplerState,
    pub(crate) dummy_lut: ID3D11ShaderResourceView,
    /// LUT and title textures, shared with the sink for uploads ahead of time.
    pub(crate) assets: Arc<Assets>,
    srvs: Vec<SrvEntry>,
    uploads: Vec<UploadSet>,
    upload_sets_made: u64,
    /// Counts submissions (one per draw or composite).
    pub(crate) submission: u64,
    /// The compositing pipeline, made on the first composite.
    pub(crate) compositor: Option<Compositor>,
    /// What draws rectangles over a picture, made on the first one.
    pub(crate) fills: Option<FillPipeline>,
    /// Where each of two pictures side by side is drawn, while they are shown.
    pub(crate) half: Option<HalfTarget>,
    pub(crate) scratch: Scratch,
    readback_targets: Option<ReadbackTargets>,
    /// Pipelined export readback: pictures submitted and not yet read, oldest first, and
    /// targets ready for reuse.
    pub(crate) in_flight: VecDeque<ReadbackTargets>,
    spare_targets: Vec<ReadbackTargets>,
}

/// Compiles `entry` of the HLSL `source` for `target` (`vs_5_0`, `ps_5_0`).
pub(crate) fn compile(source: &str, entry: &str, target: &str) -> Result<ID3DBlob, RenderError> {
    let entry = std::ffi::CString::new(entry).unwrap();
    let target = std::ffi::CString::new(target).unwrap();
    let mut blob = None;
    let mut errors = None;
    // SAFETY: source and names are valid for the call.
    let r = unsafe {
        D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            PCSTR(c"framecut.hlsl".as_ptr() as *const u8),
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
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    b.GetBufferPointer() as *const u8,
                    b.GetBufferSize(),
                ))
                .into_owned()
            })
            .unwrap_or_default();
        return Err(RenderError::Unsupported(format!(
            "shader compile failed: {e} {msg}"
        )));
    }
    Ok(blob.expect("blob"))
}

pub(crate) fn blob_bytes(b: &ID3DBlob) -> &[u8] {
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
fn check_decoder_texture(
    desc: &D3D11_TEXTURE2D_DESC,
    slice: u32,
    setup: &PlaneSetup,
) -> Result<(), RenderError> {
    if desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 == 0 || desc.SampleDesc.Count != 1 {
        return Err(RenderError::Unsupported(format!(
            "decoder texture is not shader-readable (bind flags {:#x}, {} samples)",
            desc.BindFlags, desc.SampleDesc.Count
        )));
    }
    let formats_fit = match (setup.formats[0], setup.formats[1]) {
        (PlaneFormat::R8, PlaneFormat::Rg8) => desc.Format == DXGI_FORMAT_NV12,
        (PlaneFormat::R16, PlaneFormat::Rg16) => {
            desc.Format == DXGI_FORMAT_P010 || desc.Format == DXGI_FORMAT_P016
        }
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
    let Ok(owner) = (unsafe { texture.GetDevice() }) else {
        return false;
    };
    match (owner.cast::<IUnknown>(), device.cast::<IUnknown>()) {
        (Ok(a), Ok(b)) => a.as_raw() == b.as_raw(),
        _ => false,
    }
}

pub(crate) fn array_srv_desc(format: DXGI_FORMAT, slice: u32) -> D3D11_SHADER_RESOURCE_VIEW_DESC {
    D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
                FirstArraySlice: slice,
                ArraySize: 1,
            },
        },
    }
}

/// Checks that a CPU frame's planes hold what `setup` reads at the frame's size. Returns the
/// bytes an upload copies.
fn check_cpu_planes(frame: &VideoFrame, setup: &PlaneSetup) -> Result<usize, RenderError> {
    let FrameData::Cpu(planes) = &frame.data else {
        unreachable!("a CPU frame")
    };
    let mut bytes = 0;
    for i in 0..setup.planes as usize {
        let size = setup.plane_size(i, frame.width, frame.height);
        let row_bytes = (size.0 as usize).checked_mul(setup.formats[i].bytes_per_texel() as usize);
        let stride = planes.stride(i);
        let needed = stride.checked_mul(size.1 as usize);
        let (Some(row_bytes), Some(needed), Ok(_)) = (row_bytes, needed, u32::try_from(stride))
        else {
            return Err(RenderError::Unsupported(format!(
                "plane {i}'s size is out of range"
            )));
        };
        if planes.plane(i).len() < needed || stride < row_bytes {
            return Err(RenderError::Unsupported(format!(
                "plane {i} is smaller than expected"
            )));
        }
        bytes += needed;
    }
    Ok(bytes)
}

impl Renderer {
    pub fn new(dev: Arc<D3d11Device>) -> Result<Renderer, RenderError> {
        let vs_blob = compile(GRADE_HLSL, entry_points::VS_MAIN, "vs_5_0")?;
        let ps_blob = compile(GRADE_HLSL, entry_points::FS_MAIN, "ps_5_0")?;
        let d = &dev.device;
        // SAFETY: standard resource creation with valid descriptors.
        unsafe {
            let mut vs = None;
            d.CreateVertexShader(blob_bytes(&vs_blob), None, Some(&mut vs))?;
            let mut ps = None;
            d.CreatePixelShader(blob_bytes(&ps_blob), None, Some(&mut ps))?;

            let mut cbuffer = None;
            d.CreateBuffer(
                &constant_buffer_desc(std::mem::size_of::<ShaderParams>()),
                None,
                Some(&mut cbuffer),
            )?;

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
                assets: Arc::new(Assets::new(dev.clone())),
                dev,
                vs: vs.expect("vs"),
                ps: ps.expect("ps"),
                cbuffer: cbuffer.expect("cbuffer"),
                sampler: sampler.expect("sampler"),
                dummy_lut,
                srvs: Vec::new(),
                uploads: Vec::new(),
                upload_sets_made: 0,
                submission: 0,
                compositor: None,
                fills: None,
                half: None,
                scratch: Scratch::default(),
                readback_targets: None,
                in_flight: VecDeque::new(),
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

    /// The compositing shaders are compiled and made on this device, so the next composite
    /// waits for neither ([`Renderer::prepare_plan`] gets there ahead of time).
    pub fn compositing_ready(&self) -> bool {
        self.compositor.is_some() || self.assets.has_pipeline()
    }

    /// Lets go of what only two pictures side by side need, for a sink that shows one again.
    pub(crate) fn release_half(&mut self) {
        self.half = None;
    }

    /// Releases every GPU resource the renderer holds beyond its shaders and states: decoder
    /// views, upload textures, LUTs, titles, the accumulator and readback targets, and the
    /// export pictures in flight with the frames they hold. For a closed timeline or a lost
    /// device; everything is made again on demand.
    pub fn release_all(&mut self) {
        self.srvs.clear();
        self.uploads.clear();
        self.assets.clear();
        if let Some(c) = self.compositor.as_mut() {
            c.release();
        }
        self.half = None;
        self.scratch.release();
        self.readback_targets = None;
        self.in_flight.clear();
        self.spare_targets.clear();
    }

    /// What the renderer holds now.
    pub fn resources(&self) -> Resources {
        let assets = self.assets.counts();
        let held = self.in_flight.iter().map(|t| t.held.len()).sum();
        Resources {
            decoder_views: self.srvs.len(),
            upload_sets: self.uploads.len(),
            upload_bytes: self.uploads.iter().map(|s| s.shape.bytes()).sum(),
            luts: assets.luts,
            lut_bytes: assets.lut_bytes,
            titles: assets.titles,
            title_bytes: assets.title_bytes,
            accumulator_bytes: self
                .compositor
                .as_ref()
                .map_or(0, Compositor::accumulator_bytes),
            pair_bytes: self.half.as_ref().map_or(0, HalfTarget::bytes),
            readback_slots: self.in_flight.len()
                + self.spare_targets.len()
                + usize::from(self.readback_targets.is_some()),
            in_flight: self.in_flight.len(),
            held_frames: held,
            upload_sets_made: self.upload_sets_made,
            lut_uploads: assets.lut_uploads,
            title_uploads: assets.title_uploads,
        }
    }

    /// Classifies a failed submission: when the device is gone, releases everything and says
    /// so; otherwise passes the error on.
    pub(crate) fn on_error(&mut self, e: RenderError) -> RenderError {
        if matches!(
            e,
            RenderError::Params(_) | RenderError::TargetChanged | RenderError::DeviceLost(_)
        ) {
            return e;
        }
        match self.dev.classify(e) {
            RenderError::DeviceLost(loss) => {
                self.release_all();
                RenderError::DeviceLost(loss)
            }
            e => e,
        }
    }

    /// Starts a submission: ages the caches by one and drops what went stale.
    pub(crate) fn begin_submission(&mut self) {
        self.submission += 1;
        let now = self.submission;
        self.srvs.retain(|e| now - e.last_use <= SRV_STALE_DRAWS);
        self.uploads.retain(|s| now - s.last_use <= UPLOAD_STALE);
        self.scratch.uploaded.clear();
        self.assets.tick();
        if let Some(c) = self.compositor.as_mut() {
            c.age(now);
        }
    }

    /// Views of a decoder texture slice, cached by texture and slice, with the texture's size.
    ///
    /// An entry keeps its texture alive (so the key can't be reused by another texture), and
    /// with it the decoder's whole surface pool. Entries not drawn for [`SRV_STALE_DRAWS`]
    /// submissions are dropped, so a closed decoder's pool is freed shortly after a cut
    /// instead of staying pinned while newer pools fill the cache.
    ///
    /// Before any view is made, the handle must be a texture of this renderer's device whose
    /// format holds `setup`'s planes and which has the slice: anything else is refused with
    /// an error, never handed to the driver. Cached entries passed these checks for the same
    /// texture, slice and plane formats, and hold their texture, so a cache hit needs none.
    fn gpu_views(
        &mut self,
        native: NativeTexture,
        setup: &PlaneSetup,
    ) -> Result<([ID3D11ShaderResourceView; 2], (u32, u32)), RenderError> {
        let now = self.submission;
        let key = (
            native.handle as usize,
            native.slice,
            [setup.formats[0], setup.formats[1]],
        );
        if let Some(e) = self.srvs.iter_mut().find(|e| e.key == key) {
            e.last_use = now;
            return Ok((e.views.clone(), e.size));
        }
        // SAFETY: `GpuSurface` implementations guarantee a null handle or a live
        // `ID3D11Texture2D` for a D3D11 surface. QueryInterface checks that it is one.
        let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&native.handle) }
            .ok_or_else(|| {
                RenderError::Unsupported("the surface has no Direct3D 11 texture".into())
            })?
            .cast::<ID3D11Texture2D>()
            .map_err(|e| {
                RenderError::Unsupported(format!("the surface's handle is not a 2D texture ({e})"))
            })?;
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
            let oldest = self
                .srvs
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_use)
                .map(|(i, _)| i)
                .unwrap();
            self.srvs.swap_remove(oldest);
        }
        let views: [ID3D11ShaderResourceView; 2] = [views[0].clone(), views[1].clone()];
        let size = (desc.Width, desc.Height);
        self.srvs.push(SrvEntry {
            key,
            _texture: texture,
            views: views.clone(),
            size,
            last_use: now,
        });
        Ok((views, size))
    }

    /// An upload set for a CPU frame of `shape` in this submission, one no recent submission
    /// wrote (see [`UPLOAD_LAG`]). Beyond [`MAX_UPLOAD_SETS`], the least recently written set
    /// not used by this submission is reused (same shape) or remade.
    fn acquire_upload(&mut self, shape: UploadShape) -> Result<usize, RenderError> {
        let now = self.submission;
        let free = self
            .uploads
            .iter()
            .enumerate()
            .filter(|(_, s)| s.shape == shape && s.last_use + UPLOAD_LAG <= now)
            .min_by_key(|(_, s)| s.last_use)
            .map(|(i, _)| i);
        let i = match free {
            Some(i) => i,
            None if self.uploads.len() < MAX_UPLOAD_SETS => {
                self.uploads.push(UploadSet::new(&self.dev.device, shape)?);
                self.upload_sets_made += 1;
                self.uploads.len() - 1
            }
            None => {
                let reuse = self
                    .uploads
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.last_use < now)
                    .min_by_key(|(_, s)| (s.shape != shape, s.last_use))
                    .map(|(i, _)| i);
                match reuse {
                    Some(i) if self.uploads[i].shape == shape => i,
                    Some(i) => {
                        self.uploads[i] = UploadSet::new(&self.dev.device, shape)?;
                        self.upload_sets_made += 1;
                        i
                    }
                    // Every set is in use by this very submission (many software layers).
                    None => {
                        self.uploads.push(UploadSet::new(&self.dev.device, shape)?);
                        self.upload_sets_made += 1;
                        self.uploads.len() - 1
                    }
                }
            }
        };
        self.uploads[i].last_use = now;
        Ok(i)
    }

    /// Copies a CPU frame's planes into upload set `set`. Inside the context lock; the planes
    /// were checked by [`check_cpu_planes`] for this set's shape.
    pub(crate) fn write_upload(&self, set: usize, frame: &VideoFrame) {
        let FrameData::Cpu(planes) = &frame.data else {
            unreachable!("a CPU frame")
        };
        for (i, texture) in self.uploads[set].textures.iter().enumerate() {
            let data = planes.plane(i);
            let pitch = planes.stride(i) as u32;
            // SAFETY: `data` holds the plane's rows of `pitch` bytes, each at least a texture
            // row (checked before the lock was taken).
            unsafe {
                self.dev.context.UpdateSubresource(
                    texture,
                    0,
                    None,
                    data.as_ptr() as *const c_void,
                    pitch,
                    0,
                )
            };
        }
    }

    /// Prepares `file` for drawing into a canvas of `canvas` size, outside the context lock:
    /// its plane views (the decoder's texture, checked, or an upload set), placement, shader
    /// parameters and LUT. `direct` gives the target's output encoding and dither for the
    /// grade draw; `None` builds the compositing parameters (Rec.709, no dither).
    pub(crate) fn bind_file(
        &mut self,
        file: &FileInput<'_>,
        canvas: (u32, u32),
        direct: Option<(OutputEncoding, Option<u8>)>,
    ) -> Result<BoundFile, RenderError> {
        let frame = file.frame;
        let setup = PlaneSetup::for_layout(&frame.layout).ok_or_else(|| {
            RenderError::Unsupported(format!("pixel format {}", frame.layout.format))
        })?;
        let v = frame.visible;
        let inside = |start: u32, len: u32, total: u32| {
            u64::from(start) + u64::from(len) <= u64::from(total)
        };
        if !inside(v.x, v.width, frame.width) || !inside(v.y, v.height, frame.height) {
            return Err(RenderError::Unsupported(format!(
                "visible region {v:?} outside the {}x{} picture",
                frame.width, frame.height
            )));
        }
        let (views, tex_size, zero_copy, upload) = match &frame.data {
            FrameData::Gpu(surface) => {
                if surface.api() != GpuApi::D3D11 {
                    return Err(RenderError::Unsupported(format!(
                        "{:?} surface",
                        surface.api()
                    )));
                }
                let (views, size) = self.gpu_views(surface.native(), &setup)?;
                if frame.width > size.0 || frame.height > size.1 {
                    return Err(RenderError::Unsupported(format!(
                        "a {}x{} frame on a {}x{} decoder texture",
                        frame.width, frame.height, size.0, size.1
                    )));
                }
                let [y, c] = views;
                ([y, c.clone(), c], size, true, None)
            }
            FrameData::Cpu(planes) => {
                let bytes = check_cpu_planes(frame, &setup)?;
                // The same picture twice in one submission (a clip dissolving into itself at
                // a held frame) is uploaded once.
                let key = Arc::as_ptr(planes) as *const () as usize;
                let (set, upload) = match self.scratch.uploaded.iter().find(|(k, _)| *k == key) {
                    Some(&(_, set)) => (set, None),
                    None => {
                        let set = self.acquire_upload(UploadShape::of(
                            &setup,
                            frame.width,
                            frame.height,
                        ))?;
                        self.scratch.uploaded.push((key, set));
                        (set, Some((set, bytes)))
                    }
                };
                (
                    self.uploads[set].views.clone(),
                    (frame.width, frame.height),
                    false,
                    upload,
                )
            }
        };
        let placed = place(
            frame.visible,
            tex_size,
            file.rotation,
            file.pixel_aspect,
            canvas,
        );
        let chroma = (
            tex_size.0.div_ceil(setup.chroma_div.0),
            tex_size.1.div_ceil(setup.chroma_div.1),
        );
        let params = match direct {
            Some((output, dither)) => build_params(
                &setup, file.color, file.grade, output, placed.uv, chroma, dither,
            )?,
            None => source_params(&setup, file.color, file.grade, placed.uv, chroma)?,
        };
        let lut = match file.grade.lut.as_ref().filter(|l| l.strength > 0.0) {
            Some(l) => self.assets.lut(&l.lut)?,
            None => self.dummy_lut.clone(),
        };
        Ok(BoundFile {
            views,
            lut,
            params,
            fit: placed.fit,
            zero_copy,
            upload,
        })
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
        self.begin_submission();
        let file = FileInput {
            frame,
            lease: None,
            color: &look.color,
            grade: &look.grade,
            rotation: look.rotation,
            pixel_aspect: look.pixel_aspect,
        };
        self.draw_direct(
            &file,
            look.output,
            rtv,
            target,
            dither_bits,
            background,
            start,
        )
        .map_err(|e| self.on_error(e))
    }

    /// The direct draw (today's grade draw): `file` with its own look straight into `rtv`,
    /// viewport on its fit, cleared to `background` around it. One draw, no intermediate. In
    /// a submission already begun.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_direct(
        &mut self,
        file: &FileInput<'_>,
        output: OutputEncoding,
        rtv: &ID3D11RenderTargetView,
        target: (u32, u32),
        dither_bits: Option<u8>,
        background: [f32; 4],
        start: Instant,
    ) -> Result<RenderStats, RenderError> {
        let bound = self.bind_file(file, target, Some((output, dither_bits)))?;
        let rect = bound.fit;
        // The whole sequence (upload, state, draw, unbind) runs without another thread's
        // context calls in between, so renderers on other threads can share the device.
        let dev = Arc::clone(&self.dev);
        let waiting = Instant::now();
        let _context = dev.lock_context();
        let lock_wait = waiting.elapsed();
        if let Some((set, _)) = bound.upload {
            self.write_upload(set, file.frame);
        }
        let ctx = &self.dev.context;
        // SAFETY: all resources belong to this device; the constant buffer is mapped for
        // writing exactly its size.
        unsafe {
            write_constants(ctx, &self.cbuffer, bound.params.as_bytes())?;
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
            let [v0, v1, v2] = bound.views;
            ctx.PSSetShaderResources(1, Some(&[Some(v0), Some(v1), Some(v2), Some(bound.lut)]));
            ctx.PSSetSamplers(5, Some(&[Some(self.sampler.clone())]));
            let drawn = rect.width > 0 && rect.height > 0;
            if drawn {
                ctx.Draw(3, 0);
            }
            // Unbind so decoders can write to these textures again without hazards.
            ctx.PSSetShaderResources(1, Some(&[None, None, None, None]));
            ctx.OMSetRenderTargets(None, None);
            Ok(RenderStats {
                zero_copy: bound.zero_copy,
                upload_bytes: bound.upload.map_or(0, |(_, b)| b),
                cpu_time: start.elapsed(),
                lock_wait,
                rect,
                layers: 1,
                draws: u16::from(drawn),
                ..Default::default()
            })
        }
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
        let mut pixels = vec![0; width as usize * height as usize * 4];
        self.readback_into(
            (width, height),
            DXGI_FORMAT_R8G8B8A8_UNORM,
            4,
            &mut pixels,
            |r, rtv| {
                r.draw(
                    frame,
                    look,
                    rtv,
                    (width, height),
                    Some(8),
                    [0.0, 0.0, 0.0, 1.0],
                )
            },
        )?;
        Ok(RgbaImage {
            width,
            height,
            pixels,
        })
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
        Ok(Rgba16Image {
            width,
            height,
            pixels,
        })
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
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, out.len() * 2) };
        self.readback_into(
            (width, height),
            DXGI_FORMAT_R16G16B16A16_UNORM,
            8,
            bytes,
            |r, rtv| {
                r.draw(
                    frame,
                    look,
                    rtv,
                    (width, height),
                    None,
                    [0.0, 0.0, 0.0, 1.0],
                )
            },
        )
    }

    /// Draws with `draw` into the readback target of `size` and `format`, copies it to the
    /// staging texture and reads `size.1` rows of `size.0 * bytes_per_pixel` bytes into `out`.
    pub(crate) fn readback_into(
        &mut self,
        size: (u32, u32),
        format: DXGI_FORMAT,
        bytes_per_pixel: usize,
        out: &mut [u8],
        draw: impl FnOnce(&mut Renderer, &ID3D11RenderTargetView) -> Result<RenderStats, RenderError>,
    ) -> Result<(), RenderError> {
        let reuse = self
            .readback_targets
            .as_ref()
            .is_some_and(|t| t.size == size && t.format == format);
        if !reuse {
            // The old size first, so two never exist at once.
            self.readback_targets = None;
            let made = ReadbackTargets::new(&self.dev.device, size, format)
                .map_err(|e| self.on_error(e))?;
            self.readback_targets = Some(made);
        }
        let t = self.readback_targets.as_ref().unwrap();
        let (target, rtv, staging) = (t.target.clone(), t.rtv.clone(), t.staging.clone());
        draw(self, &rtv)?;
        let row_bytes = size.0 as usize * bytes_per_pixel;
        assert!(
            out.len() >= row_bytes * size.1 as usize,
            "readback buffer too small"
        );
        {
            let _context = self.dev.lock_context();
            // SAFETY: copying between our own textures of one size and format.
            unsafe { self.dev.context.CopyResource(&staging, &target) };
        }
        // SAFETY: the staging texture is mapped for reading `size.1` rows of `row_bytes`.
        let result = unsafe { read_staging(&self.dev.context, &staging, out, row_bytes) };
        result.map_err(|e| self.on_error(e.into()))
    }

    /// Starts rendering `frame` like [`Renderer::render_to_rgba16`] without waiting for the
    /// GPU: the picture is drawn, copied to a staging texture and submitted. Read it with
    /// [`Renderer::finish_rgba16`]; pictures come back in the order they were started. With
    /// one picture in flight the GPU renders the next frame while the CPU reads the last.
    /// At most [`Renderer::PIPELINE_DEPTH`] pictures can be in flight.
    pub fn begin_rgba16(
        &mut self,
        frame: &VideoFrame,
        look: &RenderLook,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        self.begin_with((width, height), |r, rtv| {
            r.draw(
                frame,
                look,
                rtv,
                (width, height),
                None,
                [0.0, 0.0, 0.0, 1.0],
            )
        })
    }

    /// Takes a readback slot of `size`, draws into it with `draw`, copies it to its staging
    /// texture, submits the work and queues the slot for [`Renderer::finish_rgba16`].
    pub(crate) fn begin_with(
        &mut self,
        size: (u32, u32),
        draw: impl FnOnce(&mut Renderer, &ID3D11RenderTargetView) -> Result<RenderStats, RenderError>,
    ) -> Result<(), RenderError> {
        if self.in_flight.len() >= Self::PIPELINE_DEPTH {
            return Err(RenderError::Unsupported(
                "too many pictures in flight; finish one first".into(),
            ));
        }
        let format = DXGI_FORMAT_R16G16B16A16_UNORM;
        let slot = match self
            .spare_targets
            .iter()
            .position(|t| t.size == size && t.format == format)
        {
            Some(i) => self.spare_targets.swap_remove(i),
            None => ReadbackTargets::new(&self.dev.device, size, format)
                .map_err(|e| self.on_error(e))?,
        };
        if let Err(e) = draw(self, &slot.rtv) {
            // After a device loss everything was released: the slot goes too.
            if !matches!(e, RenderError::DeviceLost(_)) {
                self.spare_targets.push(slot);
            }
            return Err(e);
        }
        {
            let _context = self.dev.lock_context();
            // SAFETY: copying between our own textures, then submitting the recorded work.
            unsafe {
                self.dev.context.CopyResource(&slot.staging, &slot.target);
                self.dev.context.Flush();
            }
        }
        self.in_flight.push_back(slot);
        Ok(())
    }

    /// Waits for the oldest picture started with [`Renderer::begin_rgba16`] (or
    /// [`Renderer::begin_plan_rgba16`]) and reads it into `out` (resized to
    /// `width * height * 4` values, RGBA rows). Frames the picture held are released.
    pub fn finish_rgba16(&mut self, out: &mut Vec<u16>) -> Result<(), RenderError> {
        let mut slot = self
            .in_flight
            .pop_front()
            .ok_or_else(|| RenderError::Unsupported("no picture in flight".into()))?;
        let (width, height) = slot.size;
        let row_bytes = width as usize * 8;
        out.resize(width as usize * height as usize * 4, 0);
        // SAFETY: as in `render_to_rgba16`; the staging texture is mapped for reading
        // `height` rows of `row_bytes`.
        let result = unsafe {
            let bytes = std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, out.len() * 2);
            read_staging(&self.dev.context, &slot.staging, bytes, row_bytes)
        };
        // The map completed (or failed): the GPU is done with the frames this picture drew.
        slot.held.clear();
        self.spare_targets.push(slot);
        self.spare_targets.truncate(Self::PIPELINE_DEPTH);
        result.map_err(|e| self.on_error(e.into()))
    }

    /// Abandons the export pictures in flight (a cancelled job): their frames are released
    /// at once and their targets kept for reuse. The GPU may still finish them; nothing reads
    /// them.
    pub fn cancel_in_flight(&mut self) {
        while let Some(mut slot) = self.in_flight.pop_front() {
            slot.held.clear();
            self.spare_targets.push(slot);
        }
        self.spare_targets.truncate(Self::PIPELINE_DEPTH);
    }

    /// Pictures started with [`Renderer::begin_rgba16`] and not yet finished.
    pub fn pictures_in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Pictures that can be in flight at once.
    pub const PIPELINE_DEPTH: usize = 2;
}

/// Maps `staging` for reading and copies its first rows of `row_bytes` into `out`, as many as
/// `out` holds.
///
/// # Safety
///
/// `staging` is a CPU-readable texture of this context with at least `out.len() / row_bytes`
/// rows of `row_bytes` bytes.
pub(crate) unsafe fn read_staging(
    ctx: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    out: &mut [u8],
    row_bytes: usize,
) -> windows::core::Result<()> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: the caller's contract; rows are read within the mapped pitch.
    unsafe {
        ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        // A device lost during the call can succeed with nothing mapped.
        if mapped.pData.is_null() {
            return Err(E_POINTER.into());
        }
        for (row, dst) in out.chunks_exact_mut(row_bytes).enumerate() {
            let src = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
            dst.copy_from_slice(std::slice::from_raw_parts(src, row_bytes));
        }
        ctx.Unmap(staging, 0);
    }
    Ok(())
}

/// A dynamic constant buffer of `bytes` (a multiple of 16).
pub(crate) fn constant_buffer_desc(bytes: usize) -> D3D11_BUFFER_DESC {
    D3D11_BUFFER_DESC {
        ByteWidth: bytes as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    }
}

/// Replaces the contents of a dynamic constant buffer of `bytes.len()` bytes.
///
/// # Safety
///
/// `buffer` is a dynamic constant buffer of this context at least `bytes.len()` long, and the
/// caller holds the context lock.
pub(crate) unsafe fn write_constants(
    ctx: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    bytes: &[u8],
) -> Result<(), RenderError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: the caller's contract; exactly `bytes.len()` bytes are written.
    unsafe {
        ctx.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
        // A device lost during the call can succeed with nothing mapped.
        if mapped.pData.is_null() {
            return Err(windows::core::Error::from(E_POINTER).into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.pData as *mut u8, bytes.len());
        ctx.Unmap(buffer, 0);
    }
    Ok(())
}

pub(crate) struct ReadbackTargets {
    pub(crate) size: (u32, u32),
    format: DXGI_FORMAT,
    target: ID3D11Texture2D,
    pub(crate) rtv: ID3D11RenderTargetView,
    staging: ID3D11Texture2D,
    /// Frames the picture drew, held until it is read or abandoned.
    pub(crate) held: Vec<Held>,
}

impl ReadbackTargets {
    /// A render target and a CPU-readable staging copy of it.
    fn new(
        d: &ID3D11Device,
        size: (u32, u32),
        format: DXGI_FORMAT,
    ) -> Result<ReadbackTargets, RenderError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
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
            Ok(ReadbackTargets {
                size,
                format,
                target,
                rtv: rtv.unwrap(),
                staging: staging.unwrap(),
                held: Vec::new(),
            })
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

/// Device and texture checks on WARP, Direct3D's CPU rasterizer: no GPU needed.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        SIZE, Surface, cpu_frame, look, nv12_frame, skipped, texture, texture_bound, warp,
    };

    /// NV12 where the device can sample it, else R8 (the device check comes first).
    fn pool(dev: &D3d11Device) -> ID3D11Texture2D {
        texture(dev, DXGI_FORMAT_NV12)
            .or_else(|| texture(dev, DXGI_FORMAT_R8_UNORM))
            .expect("an R8 texture array")
    }

    /// An 8-bit 4:2:0 frame of `size` on slice `slice` of `texture`.
    fn frame_on(texture: &ID3D11Texture2D, slice: u32, size: u32) -> VideoFrame {
        nv12_frame(
            size,
            FrameData::Gpu(Arc::new(Surface(texture.clone(), slice))),
        )
    }

    fn frame(texture: &ID3D11Texture2D) -> VideoFrame {
        frame_on(texture, 1, SIZE)
    }

    fn refused(renderer: &mut Renderer, frame: &VideoFrame, why: &str) {
        let err = renderer
            .render_to_image(frame, &look(), SIZE, SIZE)
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "expected `{why}`: {err}");
    }

    #[test]
    fn decoder_frames_are_held_for_the_gpu_and_software_frames_are_not() {
        let Some(dev) = warp() else { return };
        let Some(nv12) = texture(&dev, DXGI_FORMAT_NV12) else {
            return skipped("the whole test: WARP can't sample NV12 here");
        };
        let mut renderer = Renderer::new(Arc::clone(&dev)).unwrap();
        let target = ReadbackTargets::new(&dev.device, (SIZE, SIZE), DXGI_FORMAT_R8G8B8A8_UNORM);
        let rtv = target.unwrap().rtv;
        let look = look();
        let (hardware, software) = (frame(&nv12), cpu_frame(SIZE));
        let mut draw = |frames: [&VideoFrame; 2]| {
            let fit = PixelRect {
                x: 0,
                y: 0,
                width: SIZE,
                height: SIZE,
            };
            let side = || fc_render::Side::opaque(fc_render::Input::File { fit });
            let groups = [fc_render::Group::dissolve(side(), side(), [0.5, 0.5])];
            let inputs = vec![frames.map(|frame| {
                crate::SideInput::File(FileInput {
                    frame,
                    lease: None,
                    color: &look.color,
                    grade: &look.grade,
                    rotation: 0,
                    pixel_aspect: (1, 1),
                })
            })];
            let c = crate::Composition {
                groups: &groups,
                inputs: &inputs,
                width: SIZE,
                height: SIZE,
                finish: fc_render::Finish::DELIVERY,
                matte: [0.0; 3],
            };
            let before = dev.watch().submissions();
            renderer.draw_held(&c, &rtv, [0.0; 4]).unwrap();
            dev.watch().submissions() - before
        };
        assert_eq!(draw([&software, &software]), 0, "copied when drawn");
        if dev.watch().has_fence() {
            assert_eq!(draw([&hardware, &software]), 1);
            assert_eq!(draw([&hardware, &hardware]), 1);
        } else {
            skipped("holding frames: no fences here");
        }
        // SAFETY: submitting recorded work.
        unsafe { dev.context.Flush() };
        crate::testing::wait_until("the GPU never finished", || dev.frames_held() == 0);
    }

    #[test]
    fn textures_know_their_device() {
        let (Some(a), Some(b)) = (warp(), warp()) else {
            return;
        };
        let texture = pool(&b);
        assert!(owned_by(&texture, &b.device));
        assert!(
            !owned_by(&texture, &a.device),
            "two devices on one adapter are still two devices"
        );
    }

    #[test]
    fn another_devices_texture_is_refused_not_drawn() {
        let (Some(renderer_device), Some(decoder_device)) = (warp(), warp()) else {
            return;
        };
        let mut renderer = Renderer::new(renderer_device).unwrap();
        let foreign = frame(&pool(&decoder_device));
        for _ in 0..2 {
            refused(&mut renderer, &foreign, "another Direct3D 11 device");
        }
        assert_eq!(
            renderer.cached_decoder_views(),
            0,
            "nothing of the foreign texture is kept"
        );
        assert!(
            renderer
                .begin_rgba16(&foreign, &look(), SIZE, SIZE)
                .is_err()
        );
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
            return skipped("the NV12 cases: WARP can't sample NV12 here");
        };
        refused(&mut renderer, &frame_on(&nv12, 2, SIZE), "slice 2");
        // A decoder pool made without shader access (as FFmpeg makes them on its own
        // devices): refused by the check, not left to view creation.
        match texture_bound(&dev, DXGI_FORMAT_NV12, 0) {
            Some(unbound) => refused(&mut renderer, &frame(&unbound), "not shader-readable"),
            None => skipped("the unbound case: WARP can't make that NV12 texture"),
        }
        refused(
            &mut renderer,
            &frame_on(&nv12, 1, SIZE * 2),
            "128x128 frame on a 64x64",
        );
        let mut outside = frame(&nv12);
        outside.visible.x = 8;
        refused(&mut renderer, &outside, "visible region");
        // The same texture, slice and size as the decoder made them draws.
        renderer
            .render_to_image(&frame(&nv12), &look(), SIZE, SIZE)
            .unwrap();
        assert_eq!(renderer.cached_decoder_views(), 1);
    }
}
