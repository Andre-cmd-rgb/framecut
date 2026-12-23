//! Compositing: frame plans and [`Composition`]s drawn with the compositing shader
//! ([`crate::COMPOSITE_HLSL`]), as fc-render's crate docs ("Compositing") describe.
//!
//! `fc_render::passes` chooses the submission. A direct frame (one file at unit weight and
//! opacity) is today's grade draw, straight into the target. Any other single group is one
//! `fs_group_finish` draw into the target. Several groups clear one pooled
//! `R16G16B16A16_FLOAT` accumulator at the target size to opaque black, draw each group into
//! it with premultiplied over (ONE, INV_SRC_ALPHA, ADD), and finish into the target with
//! `fs_finish`. One accumulator serves every submission of a renderer: they run in order on
//! the immediate context, so a frame's draws never overlap the previous frame's finish.
//!
//! Every input a draw reads is prepared before the context lock is taken (decoder views,
//! upload textures, LUT and title textures, parameters); the lock covers the uploads and the
//! bind/draw/unbind sequence, after which no view, target, blend or rasterizer state is left
//! bound.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use fc_media::VideoFrame;
use fc_playback::plan::{self, FrameLease, FramePlan, Target, TitleId, TitleView};
use fc_render::{
    Blend, ColorSetup, Draw, Entry, Finish, GradeSettings, Group, Input as RenderInput,
    OutputEncoding, Pass, PassTarget, PixelRect, Shape, Side as RenderSide, matte_for,
};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::assets::{Assets, create_texture_2d};
use crate::renderer::{
    BoundFile, Held, RenderError, RenderStats, Renderer, RgbaImage, array_srv_desc, blob_bytes,
    compile, constant_buffer_desc, write_constants,
};
use crate::{COMPOSITE_HLSL, D3d11Device, composite_entry_points as entries};

const OPAQUE_BLACK: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

/// Submissions after which an unused accumulator is released.
const ACCUMULATOR_STALE: u64 = 120;

// ----------------------------------------------------------------------------------------
// What a frame draws
// ----------------------------------------------------------------------------------------

/// A decoded file as one side of a group draws it.
#[derive(Debug, Clone, Copy)]
pub struct FileInput<'a> {
    pub frame: &'a VideoFrame,
    /// The plan's lease on the frame, held by export readback until the picture is read.
    /// Without one, the frame's buffer or surface is held instead.
    pub lease: Option<&'a FrameLease>,
    pub color: &'a ColorSetup,
    pub grade: &'a GradeSettings,
    /// Clockwise display rotation.
    pub rotation: u16,
    /// Sample aspect ratio, width:height.
    pub pixel_aspect: (u32, u32),
}

/// What one side of a group draws from.
#[derive(Debug, Clone, Copy)]
pub enum SideInput<'a> {
    /// Nothing to read: a solid color (its color is in the group), or no input.
    Nothing,
    File(FileInput<'a>),
    /// A title crop, RGBA16 premultiplied Rec.709, uploaded once per image.
    Title(TitleView<'a>),
}

/// The inputs of a frame's groups, by group (bottom first, as in [`Composition::groups`]) and
/// side (0 for A, 1 for B).
pub trait SideInputs {
    fn input(&self, group: usize, side: usize) -> SideInput<'_>;
}

impl SideInputs for Vec<[SideInput<'_>; 2]> {
    fn input(&self, group: usize, side: usize) -> SideInput<'_> {
        self.get(group)
            .map_or(SideInput::Nothing, |s| s[side.min(1)])
    }
}

impl<const N: usize> SideInputs for [[SideInput<'_>; 2]; N] {
    fn input(&self, group: usize, side: usize) -> SideInput<'_> {
        self.get(group)
            .map_or(SideInput::Nothing, |s| s[side.min(1)])
    }
}

/// One frame to composite: `fc_render` groups bottom first, what their sides draw, and the
/// target's size, finish and matte. A frame plan becomes one of these
/// ([`FramePlan::groups_into`] and the plan's pictures, looks and titles); tests and tools
/// build them directly.
#[derive(Clone, Copy)]
pub struct Composition<'a> {
    pub groups: &'a [Group],
    pub inputs: &'a dyn SideInputs,
    pub width: u32,
    pub height: u32,
    pub finish: Finish,
    /// Around fitted files, in the Rec.709 signal: black for export, [`matte_for`] of the
    /// viewer's background for preview.
    pub matte: [f32; 3],
}

impl std::fmt::Debug for Composition<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Composition")
            .field("groups", &self.groups)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("finish", &self.finish)
            .field("matte", &self.matte)
            .finish_non_exhaustive()
    }
}

impl<'a> Composition<'a> {
    /// For `target`'s size, finish and matte.
    pub fn new(
        groups: &'a [Group],
        inputs: &'a dyn SideInputs,
        target: &Target,
    ) -> Composition<'a> {
        Composition {
            groups,
            inputs,
            width: target.width,
            height: target.height,
            finish: target.finish,
            matte: target.matte,
        }
    }
}

/// A plan's title, when its bindings are for the plan's program and size (as
/// `FramePlan::groups_into` reads them).
pub(crate) fn plan_title<'p>(plan: &FramePlan<'p>, id: TitleId) -> Option<TitleView<'p>> {
    let titles = plan.titles;
    if titles.program() != plan.slot.program
        || titles.size() != (plan.target.width, plan.target.height)
    {
        return None;
    }
    titles.get(id)
}

/// A frame plan's inputs: group `g` is layer `len - 1 - g` (groups are bottom first, layers
/// top first, one group per layer).
struct PlanInputs<'p>(FramePlan<'p>);

impl SideInputs for PlanInputs<'_> {
    fn input(&self, group: usize, side: usize) -> SideInput<'_> {
        let plan = &self.0;
        let layers = &plan.slot.layers;
        let Some(layer) = layers
            .len()
            .checked_sub(group + 1)
            .and_then(|i| layers.get(i))
        else {
            return SideInput::Nothing;
        };
        let side = match (side, &layer.b) {
            (0, _) => &layer.a,
            (_, Some(b)) => b,
            (_, None) => return SideInput::Nothing,
        };
        match side.input {
            plan::Input::File { picture, look, .. } => {
                match (plan.slot.picture(picture), plan.appearance(look)) {
                    (Some(p), Some(a)) => SideInput::File(FileInput {
                        frame: p.frame.frame(),
                        lease: Some(&p.frame),
                        color: &a.color,
                        grade: &a.grade,
                        rotation: p.rotation,
                        pixel_aspect: p.pixel_aspect,
                    }),
                    _ => SideInput::Nothing,
                }
            }
            plan::Input::Title(id) => {
                plan_title(plan, id).map_or(SideInput::Nothing, SideInput::Title)
            }
            plan::Input::Solid(_) | plan::Input::Inactive => SideInput::Nothing,
        }
    }
}

/// Whether `plan` may need the compositing shaders (anything but one opaque file).
fn may_composite(plan: &FramePlan<'_>) -> bool {
    let mut files = 0;
    for layer in &plan.slot.layers {
        if !matches!(layer.mix, plan::Mix::Single) {
            return true;
        }
        for side in layer.sides() {
            match side.input {
                plan::Input::Inactive => {}
                plan::Input::File { .. } if side.opacity >= 1.0 => files += 1,
                _ => return true,
            }
        }
    }
    files > 1
}

/// Turns sides the inputs can't draw into nothing (a file without a picture or look, a title
/// whose image doesn't match its crop), so the passes are chosen for what will be drawn.
/// Returns how many contributing sides were dropped.
fn reconcile(groups: &mut [Group], inputs: &dyn SideInputs) -> u16 {
    let mut missing = 0u16;
    for (g, group) in groups.iter_mut().enumerate() {
        let factors = group.factors();
        for (s, side) in [&mut group.a, &mut group.b].into_iter().enumerate() {
            let usable = match (side.input, inputs.input(g, s)) {
                (RenderInput::Nothing | RenderInput::Solid(_), _) => true,
                (RenderInput::File { .. }, SideInput::File(_)) => true,
                (RenderInput::Title { crop }, SideInput::Title(view)) => {
                    let (w, h) = (view.image.width, view.image.height);
                    crop.width == w
                        && crop.height == h
                        && view.pixels.len() as u64 == u64::from(w) * u64::from(h) * 4
                }
                _ => false,
            };
            if !usable {
                if factors[s] != 0.0 {
                    missing = missing.saturating_add(1);
                }
                *side = RenderSide::NOTHING;
            }
        }
    }
    missing
}

// ----------------------------------------------------------------------------------------
// Shaders
// ----------------------------------------------------------------------------------------

/// The compositing entry points compiled for Shader Model 5.0.
pub(crate) struct Bytecode {
    vs: Vec<u8>,
    group: Vec<u8>,
    group_finish: Vec<u8>,
    finish: Vec<u8>,
}

/// Compiles every compositing entry point (`vs_canvas`, `fs_group`, `fs_group_finish`,
/// `fs_finish`) of [`COMPOSITE_HLSL`].
pub(crate) fn compile_all() -> Result<Bytecode, RenderError> {
    let bytes = |entry: &str, target: &str| {
        compile(COMPOSITE_HLSL, entry, target).map(|b| blob_bytes(&b).to_vec())
    };
    Ok(Bytecode {
        vs: bytes(entries::VS_CANVAS, "vs_5_0")?,
        group: bytes(entries::FS_GROUP, "ps_5_0")?,
        group_finish: bytes(entries::FS_GROUP_FINISH, "ps_5_0")?,
        finish: bytes(entries::FS_FINISH, "ps_5_0")?,
    })
}

static BYTECODE: OnceLock<Result<Bytecode, String>> = OnceLock::new();

/// The compiled entry points, compiled on first use (once per process; device-independent).
fn bytecode() -> Result<&'static Bytecode, RenderError> {
    BYTECODE
        .get_or_init(|| compile_all().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| RenderError::Unsupported(e.clone()))
}

/// Starts compiling the compositing shaders on a background thread (`framecut-shaders`), once
/// per process, so the first transition, title or layered frame doesn't wait for the shader
/// compiler. The sinks' and renderer's `prepare_plan` call it when a plan may composite; a
/// composite drawn before it finishes waits for it.
pub fn warm_compositing() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if BYTECODE.get().is_some() || STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("framecut-shaders".into())
        .spawn(|| {
            let _ = bytecode();
        });
    if spawned.is_err() {
        // The first composite compiles them instead.
        STARTED.store(false, Ordering::Release);
    }
}

// ----------------------------------------------------------------------------------------
// The pipeline
// ----------------------------------------------------------------------------------------

struct Accumulator {
    size: (u32, u32),
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
    last_use: u64,
}

/// The compositing shaders, states and dummy views on one device. Never written after they are
/// made, so any thread can make them ahead of the first composite
/// ([`Assets::pipeline`](crate::assets::Assets::pipeline)): creating shader objects is where a
/// driver compiles them for its GPU, too slow for the present thread.
pub(crate) struct Pipeline {
    vs: ID3D11VertexShader,
    group: ID3D11PixelShader,
    group_finish: ID3D11PixelShader,
    finish: ID3D11PixelShader,
    over: ID3D11BlendState,
    scissor: ID3D11RasterizerState,
    /// For plane slots a draw doesn't read (`texture_2d_array`).
    dummy_planes: ID3D11ShaderResourceView,
    /// For title and accumulator slots a draw doesn't read (`texture_2d`).
    dummy_2d: ID3D11ShaderResourceView,
}

/// What a renderer composites with: the device's [`Pipeline`], its own constant buffers and
/// its accumulator.
pub(crate) struct Compositor {
    pipeline: Arc<Pipeline>,
    /// Bindings 0, 6 and 11.
    params_a: ID3D11Buffer,
    params_b: ID3D11Buffer,
    params_comp: ID3D11Buffer,
    accumulator: Option<Accumulator>,
}

/// What one side of a group binds, prepared outside the lock.
// One per side of each group in a reused buffer: never moved per frame, so the size of the
// file variant costs nothing.
#[allow(clippy::large_enum_variant)]
pub(crate) enum BoundSide {
    File(BoundFile),
    Title(ID3D11ShaderResourceView),
}

/// Buffers reused frame after frame, so a warm submission allocates nothing.
#[derive(Default)]
pub(crate) struct Scratch {
    pub(crate) groups: Vec<Group>,
    pub(crate) plan_groups: Vec<Group>,
    passes: Vec<Pass>,
    bound: Vec<[Option<BoundSide>; 2]>,
    /// CPU frames uploaded in this submission: frame buffer address and upload set.
    pub(crate) uploaded: Vec<(usize, usize)>,
    /// File sides the last submission drew: group and side.
    drawn: Vec<(usize, usize)>,
}

impl Scratch {
    pub(crate) fn release(&mut self) {
        self.bound.clear();
        self.uploaded.clear();
        self.drawn.clear();
    }
}

/// The blend state for premultiplied over: D = L + (1 - L.a)·D for color and alpha alike.
pub(crate) fn premultiplied_over(d: &ID3D11Device) -> Result<ID3D11BlendState, RenderError> {
    let mut blend = D3D11_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: D3D11_BLEND_ONE,
        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D11_BLEND_OP_ADD,
        SrcBlendAlpha: D3D11_BLEND_ONE,
        DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    let mut over = None;
    // SAFETY: a valid descriptor.
    unsafe { d.CreateBlendState(&blend, Some(&mut over))? };
    Ok(over.expect("blend state"))
}

impl Pipeline {
    /// Waits for the shader compiler if [`warm_compositing`] hasn't finished.
    pub(crate) fn new(d: &ID3D11Device) -> Result<Pipeline, RenderError> {
        let code = bytecode()?;
        let pixel = |bytes: &[u8]| -> Result<ID3D11PixelShader, RenderError> {
            let mut ps = None;
            // SAFETY: bytecode compiled for ps_5_0.
            unsafe { d.CreatePixelShader(bytes, None, Some(&mut ps))? };
            Ok(ps.expect("pixel shader"))
        };
        let mut vs = None;
        // SAFETY: bytecode compiled for vs_5_0.
        unsafe { d.CreateVertexShader(&code.vs, None, Some(&mut vs))? };

        // The default rasterizer state with the scissor test on (and no culling).
        let raster = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            FrontCounterClockwise: false.into(),
            DepthBias: 0,
            DepthBiasClamp: 0.0,
            SlopeScaledDepthBias: 0.0,
            DepthClipEnable: true.into(),
            ScissorEnable: true.into(),
            MultisampleEnable: false.into(),
            AntialiasedLineEnable: false.into(),
        };
        let mut scissor = None;
        // SAFETY: a valid descriptor.
        unsafe { d.CreateRasterizerState(&raster, Some(&mut scissor))? };
        Ok(Pipeline {
            vs: vs.expect("vertex shader"),
            group: pixel(&code.group)?,
            group_finish: pixel(&code.group_finish)?,
            finish: pixel(&code.finish)?,
            over: premultiplied_over(d)?,
            scissor: scissor.expect("rasterizer state"),
            dummy_planes: dummy_plane_array(d)?,
            dummy_2d: create_texture_2d(d, (1, 1), DXGI_FORMAT_R16G16B16A16_UNORM, &[0; 8], 8)?,
        })
    }
}

impl Compositor {
    fn new(d: &ID3D11Device, pipeline: Arc<Pipeline>) -> Result<Compositor, RenderError> {
        let buffer = |bytes: usize| -> Result<ID3D11Buffer, RenderError> {
            let mut b = None;
            // SAFETY: a valid descriptor.
            unsafe { d.CreateBuffer(&constant_buffer_desc(bytes), None, Some(&mut b))? };
            Ok(b.expect("constant buffer"))
        };
        Ok(Compositor {
            pipeline,
            params_a: buffer(std::mem::size_of::<fc_render::ShaderParams>())?,
            params_b: buffer(std::mem::size_of::<fc_render::ShaderParams>())?,
            params_comp: buffer(std::mem::size_of::<fc_render::CompositeParams>())?,
            accumulator: None,
        })
    }

    pub(crate) fn release(&mut self) {
        self.accumulator = None;
    }

    /// Releases the accumulator when no submission used it for a while.
    pub(crate) fn age(&mut self, now: u64) {
        if self
            .accumulator
            .as_ref()
            .is_some_and(|a| a.last_use + ACCUMULATOR_STALE < now)
        {
            self.accumulator = None;
        }
    }

    pub(crate) fn accumulator_bytes(&self) -> usize {
        self.accumulator
            .as_ref()
            .map_or(0, |a| a.size.0 as usize * a.size.1 as usize * 8)
    }

    /// The accumulator at `size`, made (or remade at a new size) as needed.
    fn accumulator(
        &mut self,
        d: &ID3D11Device,
        size: (u32, u32),
        now: u64,
    ) -> Result<(ID3D11RenderTargetView, ID3D11ShaderResourceView), RenderError> {
        if let Some(a) = self.accumulator.as_mut().filter(|a| a.size == size) {
            a.last_use = now;
            return Ok((a.rtv.clone(), a.srv.clone()));
        }
        // The old size first, so two never exist at once.
        self.accumulator = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        // SAFETY: a valid descriptor; default views of the whole texture.
        let (rtv, srv) = unsafe {
            let mut tex = None;
            d.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.expect("accumulator");
            let mut rtv = None;
            d.CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
            let mut srv = None;
            d.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
            (rtv.expect("rtv"), srv.expect("srv"))
        };
        self.accumulator = Some(Accumulator {
            size,
            rtv: rtv.clone(),
            srv: srv.clone(),
            last_use: now,
        });
        Ok((rtv, srv))
    }

    /// Records one compositing draw into `target`: views, constants, state, draw. Inside the
    /// context lock; [`Compositor::unbind`] afterwards.
    ///
    /// # Safety
    ///
    /// Every view and target belongs to the context's device and the caller holds the
    /// context lock.
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw(
        &self,
        ctx: &ID3D11DeviceContext,
        d: &Draw,
        sides: Option<&[Option<BoundSide>; 2]>,
        target: &ID3D11RenderTargetView,
        accumulator: Option<&ID3D11ShaderResourceView>,
        canvas: (u32, u32),
        sampler: &ID3D11SamplerState,
        dummy_lut: &ID3D11ShaderResourceView,
    ) -> Result<(), RenderError> {
        let pipeline = &*self.pipeline;
        // Shader resource slots t1..t14 (t5, t6 and t11 are unused).
        let mut views: [Option<ID3D11ShaderResourceView>; 14] = Default::default();
        for (s, buffer) in [&self.params_a, &self.params_b].into_iter().enumerate() {
            let (planes, lut, title) = if s == 0 { (0, 3, 11) } else { (6, 9, 12) };
            for v in &mut views[planes..planes + 3] {
                *v = Some(pipeline.dummy_planes.clone());
            }
            views[lut] = Some(dummy_lut.clone());
            views[title] = Some(pipeline.dummy_2d.clone());
            match sides.and_then(|sides| sides[s].as_ref()) {
                Some(BoundSide::File(f)) => {
                    for (v, plane) in views[planes..planes + 3].iter_mut().zip(&f.views) {
                        *v = Some(plane.clone());
                    }
                    views[lut] = Some(f.lut.clone());
                    // SAFETY: the caller's contract; a buffer of exactly the params' size.
                    unsafe { write_constants(ctx, buffer, f.params.as_bytes())? };
                }
                Some(BoundSide::Title(view)) => views[title] = Some(view.clone()),
                None => {}
            }
        }
        views[13] = Some(match (d.entry, accumulator) {
            (Entry::Finish, Some(acc)) => acc.clone(),
            (Entry::Finish, None) => {
                return Err(RenderError::Unsupported(
                    "a finish without an accumulator".into(),
                ));
            }
            _ => pipeline.dummy_2d.clone(),
        });
        let pixel = match d.entry {
            Entry::Group => &pipeline.group,
            Entry::GroupFinish => &pipeline.group_finish,
            Entry::Finish => &pipeline.finish,
        };
        // SAFETY: the caller's contract. The target is set before the views: a view of the
        // accumulator bound while it is still a target would be forced to null.
        unsafe {
            write_constants(ctx, &self.params_comp, d.params.as_bytes())?;
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: canvas.0 as f32,
                Height: canvas.1 as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            match d.scissor {
                Some(r) => {
                    ctx.RSSetState(&pipeline.scissor);
                    ctx.RSSetScissorRects(Some(&[scissor_rect(r, canvas)]));
                }
                None => ctx.RSSetState(None),
            }
            match d.blend {
                Blend::Replace => ctx.OMSetBlendState(None, None, u32::MAX),
                Blend::PremultipliedOver => ctx.OMSetBlendState(&pipeline.over, None, u32::MAX),
            }
            ctx.OMSetDepthStencilState(None, 0);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&pipeline.vs, None);
            ctx.PSSetShader(pixel, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.params_a.clone())]));
            ctx.PSSetConstantBuffers(6, Some(&[Some(self.params_b.clone())]));
            ctx.PSSetConstantBuffers(11, Some(&[Some(self.params_comp.clone())]));
            ctx.PSSetShaderResources(1, Some(&views));
            ctx.PSSetSamplers(5, Some(&[Some(sampler.clone())]));
            ctx.Draw(3, 0);
        }
        Ok(())
    }

    /// Leaves the context as the other draws on this device expect it: no views or targets
    /// bound, default blend and rasterizer state.
    ///
    /// # Safety
    ///
    /// The caller holds the context lock.
    unsafe fn unbind(&self, ctx: &ID3D11DeviceContext) {
        const NONE: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: plain state calls on a live context.
        unsafe {
            ctx.PSSetShaderResources(1, Some(&[NONE; 14]));
            ctx.OMSetRenderTargets(None, None);
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.RSSetState(None);
        }
    }
}

/// `r` clipped to the canvas, as a scissor rectangle.
fn scissor_rect(r: PixelRect, canvas: (u32, u32)) -> RECT {
    let clip = |v: i64, max: u32| v.clamp(0, i64::from(max)) as i32;
    let (x, y) = (i64::from(r.x), i64::from(r.y));
    RECT {
        left: clip(x, canvas.0),
        top: clip(y, canvas.1),
        right: clip(x + i64::from(r.width), canvas.0),
        bottom: clip(y + i64::from(r.height), canvas.1),
    }
}

/// A 1x1 texture array of zero, for plane slots nothing reads.
fn dummy_plane_array(d: &ID3D11Device) -> Result<ID3D11ShaderResourceView, RenderError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let zero = [0u8; 4];
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: zero.as_ptr() as *const _,
        SysMemPitch: 4,
        SysMemSlicePitch: 4,
    };
    // SAFETY: a valid descriptor with one row of initial data.
    unsafe {
        let mut tex = None;
        d.CreateTexture2D(&desc, Some(&init), Some(&mut tex))?;
        let mut srv = None;
        d.CreateShaderResourceView(
            tex.as_ref().expect("texture"),
            Some(&array_srv_desc(desc.Format, 0)),
            Some(&mut srv),
        )?;
        Ok(srv.expect("view"))
    }
}

/// The target a sink at `size` with an 8-bit `background` describes for frame plans.
pub(crate) fn sink_target(
    device: &D3d11Device,
    size: (u32, u32),
    output: OutputEncoding,
    background: [f32; 4],
    surface: u64,
) -> Target {
    let rgb = [background[0], background[1], background[2]];
    Target {
        width: size.0,
        height: size.1,
        finish: Finish {
            output,
            dither_bits: Some(8),
        },
        // Linear and sRGB output never composite; their matte is never drawn.
        matte: matte_for(rgb, output).unwrap_or(rgb),
        device: device.id(),
        surface,
    }
}

/// Uploads `plan`'s titles and LUTs, gets the compositing pipeline ready if the plan may need
/// it (starts the shader compiler; once that is done, makes the shader objects) and hands
/// decoders' queued work to the GPU. Off the present thread.
pub(crate) fn prepare(
    device: &D3d11Device,
    assets: &Assets,
    plan: &FramePlan<'_>,
) -> Result<(), RenderError> {
    if may_composite(plan) {
        warm_compositing();
        // Never waits for the compiler: plans prepared until it is done leave the pipeline to
        // a later one, or to the first composite.
        if BYTECODE.get().is_some() {
            assets.pipeline()?;
        }
    }
    assets.prepare_plan(plan)?;
    let gpu = plan
        .slot
        .layers
        .iter()
        .flat_map(|l| l.sides())
        .any(|s| plan.picture(s).is_some_and(|p| p.frame.frame().is_gpu()));
    if gpu {
        // SAFETY: submitting recorded work on the device's immediate context.
        unsafe { device.context.Flush() };
    }
    Ok(())
}

// ----------------------------------------------------------------------------------------
// Submission
// ----------------------------------------------------------------------------------------

impl Renderer {
    /// Draws `c` into `rtv` (a target of `c`'s size, written without sRGB conversion). A gap
    /// clears it to `background`, as does a direct draw around its fit.
    pub(crate) fn draw_composition(
        &mut self,
        c: &Composition<'_>,
        rtv: &ID3D11RenderTargetView,
        background: [f32; 4],
    ) -> Result<RenderStats, RenderError> {
        let start = Instant::now();
        if c.width == 0 || c.height == 0 {
            return Err(RenderError::Unsupported(format!(
                "a {}x{} target",
                c.width, c.height
            )));
        }
        self.begin_submission();
        self.scratch.drawn.clear();
        let mut groups = std::mem::take(&mut self.scratch.groups);
        groups.clear();
        groups.extend_from_slice(c.groups);
        let missing = reconcile(&mut groups, c.inputs);
        let result = self.submit(c, &groups, rtv, background, start);
        self.scratch.groups = groups;
        match result {
            Ok(stats) => Ok(RenderStats { missing, ..stats }),
            Err(e) => Err(self.on_error(e)),
        }
    }

    fn submit(
        &mut self,
        c: &Composition<'_>,
        groups: &[Group],
        rtv: &ID3D11RenderTargetView,
        background: [f32; 4],
        start: Instant,
    ) -> Result<RenderStats, RenderError> {
        let passes = fc_render::passes(groups, c.matte, c.finish)
            .map_err(|e| RenderError::Unsupported(e.to_string()))?;
        let canvas = (c.width, c.height);
        let whole = PixelRect {
            x: 0,
            y: 0,
            width: c.width,
            height: c.height,
        };
        let shape = passes.shape();
        match shape {
            Shape::Empty => {
                // A gap: nothing is held, so no decoder's surfaces should be either.
                self.release_decoder_views();
                let dev = Arc::clone(&self.dev);
                let waiting = Instant::now();
                let _context = dev.lock_context();
                let lock_wait = waiting.elapsed();
                // SAFETY: clearing a target of this device.
                unsafe { dev.context.ClearRenderTargetView(rtv, &background) };
                return Ok(RenderStats {
                    cpu_time: start.elapsed(),
                    lock_wait,
                    rect: whole,
                    ..Default::default()
                });
            }
            Shape::Direct { group, side } => {
                let SideInput::File(file) = c.inputs.input(group, side) else {
                    return Err(RenderError::Unsupported(
                        "a direct draw without its file".into(),
                    ));
                };
                self.scratch.drawn.push((group, side));
                return self.draw_direct(
                    &file,
                    c.finish.output,
                    rtv,
                    canvas,
                    c.finish.dither_bits,
                    background,
                    start,
                );
            }
            Shape::Single { .. } | Shape::Layered => {}
        }
        let mut list = std::mem::take(&mut self.scratch.passes);
        list.clear();
        list.extend(passes);
        let mut bound = std::mem::take(&mut self.scratch.bound);
        let result = self.composite(
            c,
            groups,
            &list,
            &mut bound,
            shape == Shape::Layered,
            rtv,
            start,
        );
        // Release this frame's views now, not when the buffer is next reused.
        bound.clear();
        self.scratch.bound = bound;
        self.scratch.passes = list;
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn composite(
        &mut self,
        c: &Composition<'_>,
        groups: &[Group],
        list: &[Pass],
        bound: &mut Vec<[Option<BoundSide>; 2]>,
        layered: bool,
        rtv: &ID3D11RenderTargetView,
        start: Instant,
    ) -> Result<RenderStats, RenderError> {
        let canvas = (c.width, c.height);
        // Outside the context lock: the pipeline, the accumulator and every input a draw reads.
        if self.compositor.is_none() {
            let pipeline = self.assets.pipeline()?;
            self.compositor = Some(Compositor::new(&self.dev.device, pipeline)?);
        }
        let now = self.submission;
        let accumulator = if layered {
            Some(self.compositor.as_mut().expect("made above").accumulator(
                &self.dev.device,
                canvas,
                now,
            )?)
        } else {
            None
        };
        bound.clear();
        bound.resize_with(groups.len(), || [None, None]);
        let (mut files, mut uploaded, mut upload_bytes) = (0u32, 0u32, 0usize);
        for pass in list {
            let Pass::Draw(Draw {
                group: Some(g),
                params,
                ..
            }) = *pass
            else {
                continue;
            };
            for (s, slot) in bound[g].iter_mut().enumerate() {
                if !params.reads(s) || slot.is_some() {
                    continue;
                }
                *slot = Some(match c.inputs.input(g, s) {
                    SideInput::File(file) => {
                        let b = self.bind_file(&file, canvas, None)?;
                        files += 1;
                        uploaded += u32::from(!b.zero_copy);
                        upload_bytes += b.upload.map_or(0, |(_, n)| n);
                        self.scratch.drawn.push((g, s));
                        BoundSide::File(b)
                    }
                    SideInput::Title(view) => {
                        BoundSide::Title(self.assets.title(view.image, view.pixels)?)
                    }
                    SideInput::Nothing => {
                        return Err(RenderError::Unsupported(format!(
                            "side {s} of group {g} has nothing to draw"
                        )));
                    }
                });
            }
        }

        if files == 0 {
            // Titles and solids alone, like a gap: nothing decoded is on screen, and this may
            // be the last draw for a long time (a paused title).
            self.release_decoder_views();
        }

        // One locked sequence: uploads, then every pass, then unbind.
        let dev = Arc::clone(&self.dev);
        let waiting = Instant::now();
        let _context = dev.lock_context();
        let lock_wait = waiting.elapsed();
        for (g, sides) in bound.iter().enumerate() {
            for (s, side) in sides.iter().enumerate() {
                if let Some(BoundSide::File(BoundFile {
                    upload: Some((set, _)),
                    ..
                })) = side
                    && let SideInput::File(file) = c.inputs.input(g, s)
                {
                    self.write_upload(*set, file.frame);
                }
            }
        }
        let comp = self.compositor.as_ref().expect("made above");
        let ctx = &dev.context;
        let mut draws = 0u16;
        let mut record = || -> Result<(), RenderError> {
            for pass in list {
                match pass {
                    Pass::Clear { target, rgba } => {
                        let view = match (target, &accumulator) {
                            (PassTarget::Output, _) => rtv,
                            (PassTarget::Accumulator, Some((acc, _))) => acc,
                            (PassTarget::Accumulator, None) => {
                                return Err(RenderError::Unsupported(
                                    "a clear of a missing accumulator".into(),
                                ));
                            }
                        };
                        // SAFETY: clearing a target of this device under the lock.
                        unsafe { ctx.ClearRenderTargetView(view, rgba) };
                    }
                    Pass::Direct { .. } => {
                        return Err(RenderError::Unsupported(
                            "a direct pass in a composite".into(),
                        ));
                    }
                    Pass::Draw(d) => {
                        let target = match (d.target, &accumulator) {
                            (PassTarget::Output, _) => rtv,
                            (PassTarget::Accumulator, Some((acc, _))) => acc,
                            (PassTarget::Accumulator, None) => {
                                return Err(RenderError::Unsupported(
                                    "a draw into a missing accumulator".into(),
                                ));
                            }
                        };
                        let sides = d.group.and_then(|g| bound.get(g));
                        let acc_view = accumulator.as_ref().map(|(_, srv)| srv);
                        // SAFETY: every view and target was made on this device (decoder
                        // textures were checked) and the lock is held.
                        unsafe {
                            comp.draw(
                                ctx,
                                d,
                                sides,
                                target,
                                acc_view,
                                canvas,
                                &self.sampler,
                                &self.dummy_lut,
                            )?;
                        }
                        draws += 1;
                    }
                }
            }
            Ok(())
        };
        let recorded = record();
        // SAFETY: the lock is held.
        unsafe { comp.unbind(ctx) };
        recorded?;
        Ok(RenderStats {
            zero_copy: files > 0 && uploaded == 0,
            upload_bytes,
            cpu_time: start.elapsed(),
            lock_wait,
            rect: PixelRect {
                x: 0,
                y: 0,
                width: c.width,
                height: c.height,
            },
            layers: groups
                .iter()
                .filter(|g| g.contributes())
                .count()
                .min(usize::from(u16::MAX)) as u16,
            draws,
            intermediate: layered,
            missing: 0,
        })
    }

    /// Fails with [`RenderError::TargetChanged`] for a plan bound to another device.
    pub(crate) fn check_device(&self, target: &Target) -> Result<(), RenderError> {
        if target.device != 0 && target.device != self.dev.id() {
            return Err(RenderError::TargetChanged);
        }
        Ok(())
    }

    /// Draws `plan` into `rtv` (a target of the plan's size): [`Renderer::draw_composition`]
    /// of the plan's groups and inputs. The decoders' frames it draws stay leased until the
    /// GPU has read them; the caller submits the work next (a flush or present).
    pub(crate) fn draw_plan(
        &mut self,
        plan: &FramePlan<'_>,
        rtv: &ID3D11RenderTargetView,
        background: [f32; 4],
    ) -> Result<RenderStats, RenderError> {
        self.with_plan(plan, |r, c| r.draw_held(c, rtv, background))
    }

    /// [`Renderer::draw_composition`], keeping the decoders' frames it draws until the GPU has
    /// read them. Frames in CPU memory were copied when they were drawn.
    pub(crate) fn draw_held(
        &mut self,
        c: &Composition<'_>,
        rtv: &ID3D11RenderTargetView,
        background: [f32; 4],
    ) -> Result<RenderStats, RenderError> {
        let stats = self.draw_composition(c, rtv, background)?;
        let context = self.dev.lock_context();
        let frames = self.drawn(c).filter(|f| f.frame.is_gpu()).map(Held::of);
        self.dev.watch().hold(&context, frames);
        Ok(stats)
    }

    /// The files the last submission, of `c`, drew.
    fn drawn<'c>(&self, c: &Composition<'c>) -> impl Iterator<Item = FileInput<'c>> {
        let inputs = c.inputs;
        let drawn = self.scratch.drawn.iter();
        drawn.filter_map(move |&(g, s)| match inputs.input(g, s) {
            SideInput::File(f) => Some(f),
            _ => None,
        })
    }

    /// Runs `f` with `plan` as a composition, its groups in a reused buffer.
    fn with_plan<T>(
        &mut self,
        plan: &FramePlan<'_>,
        f: impl FnOnce(&mut Renderer, &Composition<'_>) -> Result<T, RenderError>,
    ) -> Result<T, RenderError> {
        self.check_device(&plan.target)?;
        let mut groups = std::mem::take(&mut self.scratch.plan_groups);
        plan.groups_into(&mut groups);
        let inputs = PlanInputs(*plan);
        let result = f(self, &Composition::new(&groups, &inputs, &plan.target));
        self.scratch.plan_groups = groups;
        result
    }

    /// Starts rendering `plan` for export like [`Renderer::begin_rgba16`]: drawn into a 16-bit
    /// readback target of the plan's size with black around and between pictures, copied for
    /// reading and submitted, without waiting for the GPU. The frames it draws stay leased
    /// until [`Renderer::finish_rgba16`] has read it or [`Renderer::cancel_in_flight`]
    /// abandons it. Use [`Renderer::export_target`] (Rec.709 delivery without dither) as the
    /// plan's target. A plan with a side there is nothing to draw for, which a preview shows
    /// without it, is refused ([`RenderError::Incomplete`]) and leaves nothing in flight.
    pub fn begin_plan_rgba16(&mut self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        self.with_plan(plan, |r, c| r.begin_composition_rgba16(c))
    }

    /// [`Renderer::begin_plan_rgba16`] for a composition.
    pub fn begin_composition_rgba16(&mut self, c: &Composition<'_>) -> Result<(), RenderError> {
        self.begin_with((c.width, c.height), |r, rtv| {
            let stats = r.draw_composition(c, rtv, OPAQUE_BLACK)?;
            match stats.missing {
                0 => Ok(stats),
                n => Err(RenderError::Incomplete(n)),
            }
        })?;
        let mut held = std::mem::take(&mut self.in_flight.back_mut().expect("queued above").held);
        held.extend(self.drawn(c).map(Held::of));
        self.in_flight.back_mut().expect("queued above").held = held;
        Ok(())
    }

    /// Renders `c` into a new RGBA8 image and reads it back, for tests, thumbnails and stills.
    pub fn render_composition_to_image(
        &mut self,
        c: &Composition<'_>,
    ) -> Result<RgbaImage, RenderError> {
        let (width, height) = (c.width, c.height);
        let mut pixels = vec![0; width as usize * height as usize * 4];
        self.readback_into(
            (width, height),
            DXGI_FORMAT_R8G8B8A8_UNORM,
            4,
            &mut pixels,
            |r, rtv| r.draw_composition(c, rtv, OPAQUE_BLACK),
        )?;
        Ok(RgbaImage {
            width,
            height,
            pixels,
        })
    }

    /// Renders `plan` into a new RGBA8 image and reads it back.
    pub fn render_plan_to_image(&mut self, plan: &FramePlan<'_>) -> Result<RgbaImage, RenderError> {
        self.with_plan(plan, |r, c| r.render_composition_to_image(c))
    }

    /// The target for export pictures of `width` x `height` on this renderer: Rec.709
    /// delivery without dither, black around fitted files.
    pub fn export_target(&self, width: u32, height: u32) -> Target {
        Target {
            width,
            height,
            finish: Finish::DELIVERY,
            matte: [0.0; 3],
            device: self.dev.id(),
            surface: 0,
        }
    }

    /// Uploads the titles and LUTs `plan` draws, starts compiling the compositing shaders if
    /// it may need them and hands decoders' queued work to the GPU: for the decode or render
    /// thread, ahead of [`Renderer::begin_plan_rgba16`]. Optional; whatever it didn't do is
    /// done at submission.
    pub fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        self.check_device(&plan.target)?;
        prepare(&self.dev, &self.assets, plan)
    }
}
