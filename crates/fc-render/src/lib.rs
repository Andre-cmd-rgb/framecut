//! Portable rendering description.
//!
//! Framecut's grade runs in one shader, [`GRADE_WGSL`], written once and translated per
//! platform by the GPU backend (Direct3D 11 today). This crate builds everything the backend
//! needs without touching a GPU API: which textures a frame needs ([`PlaneSetup`]), the
//! shader parameters ([`ShaderParams`]), where the picture goes in the viewer
//! ([`fit_rect`], [`place`]), and a CPU mirror of the shader ([`cpu`]) that tests compare
//! against the `fc-color` reference.
//!
//! Layers, transitions and titles add [`COMPOSITE_WGSL`] and the [`composite`] description:
//! see [Compositing](#compositing).
//!
//! Export to encoders that take Y′CbCr adds a second shader, [`CONVERT_WGSL`]: the finished
//! R′G′B′ picture to 4:2:0 codes (P010 or NV12) on the GPU, so only those planes are read
//! back. [`ConvertParams`] holds its parameters and documents the arithmetic; [`cpu`]
//! mirrors it bit for bit and holds the exact reference.
//!
//! The viewer alone draws lines over the finished picture ([`ViewerGuides`]), with
//! [`FILLS_WGSL`].
//!
//! # Compositing
//!
//! A frame is a stack of [`Group`]s: one clip, or both sides of a running transition. Each
//! file is graded on its own into the display-encoded Rec.709 signal, groups blend in that
//! signal bottom to top over opaque black (premultiplied; see `composite.wgsl` for the
//! equations), and the result is finished once: converted for an sRGB monitor and dithered
//! for the viewer, unchanged for delivery. Titles and solid colors are never graded.
//!
//! Every input is within 0–1 when it is blended. A creative LUT can push a file's signal
//! outside; the compositing passes limit it first, to what the direct draw's UNORM target
//! keeps of it, so a clip blends as the picture it shows on its own and the accumulator
//! stays within 0–1.
//!
//! What a backend implements (wave 3a, `fc-gpu-d3d11`):
//!
//! 1. **Translate** [`COMPOSITE_WGSL`] as its own module like [`GRADE_WGSL`] (HLSL Shader
//!    Model 5.0 with the sampler rewrite, plus the MSL and SPIR-V checks). A build script
//!    reads `shaders/grade.wgsl` and `shaders/composite.wgsl` and joins them with a newline,
//!    in that order. The module also contains `vs_main` and `fs_main`, so one translation
//!    serves both paths. Entry points: `vs_canvas` with `fs_group`, `fs_group_finish` and
//!    `fs_finish` ([`Entry`]).
//! 2. **Bind** (group 0; HLSL registers in brackets). Every slot the shader declares gets a
//!    view: unread inputs ([`CompositeParams::reads`]) get dummy ones.
//!
//!    | Binding | Contents | |
//!    |---|---|---|
//!    | 0 (`b0`) | side A's [`ShaderParams`], from [`source_params`] | 400 bytes |
//!    | 1–3 (`t1`–`t3`) | side A's planes, `texture_2d_array`, as [`PlaneSetup`] says | |
//!    | 4 (`t4`) | side A's 3D LUT (RGBA32F) | |
//!    | 5 (`s5`) | the shared linear clamp sampler | |
//!    | 6 (`b6`) | side B's [`ShaderParams`] | 400 bytes |
//!    | 7–9 (`t7`–`t9`) | side B's planes | |
//!    | 10 (`t10`) | side B's 3D LUT | |
//!    | 11 (`b11`) | [`CompositeParams`] ([`CompositeParams::as_bytes`]) | 128 bytes |
//!    | 12, 13 (`t12`, `t13`) | side A's, side B's title crop, RGBA16 UNORM `texture_2d`, read with `textureLoad` | |
//!    | 14 (`t14`) | the accumulator, `texture_2d`, read with `textureLoad` (only `fs_finish`) | |
//!
//! 3. **Submit** what [`passes`] yields, in order, for the groups listed bottom to top:
//!    - [`Pass::Direct`]: one file at unit weight and opacity. Today's `Renderer::draw` with
//!      the file's own look straight into the target: no intermediate, copy or extra draw.
//!    - [`Pass::Clear`]: of the target for an empty frame (export: opaque black; preview
//!      may show its gap instead), or of the accumulator to opaque black.
//!    - [`Pass::Draw`]: `vs_canvas` (three vertices, no vertex buffer), the viewport covering
//!      the whole target, the [`Draw::scissor`] if any, the [`Blend`] state, and the group's
//!      inputs bound as above. The accumulator is one pooled `R16G16B16A16_FLOAT` texture at
//!      the target size per in-flight frame; unbind it as a target before `fs_finish`
//!      samples it, and unbind every view and restore the default blend state afterwards.
//! 4. **Targets** are written through UNORM views without sRGB conversion: RGBA8 for the
//!    viewer ([`Finish`] with [`OutputEncoding::Rec709OnSrgbDisplay`] and 8-bit dither),
//!    RGBA16 for export and offscreen ([`Finish::DELIVERY`]). Files use [`place`] for their
//!    fit and uv, on the direct path too (a picture placed differently there would move
//!    when a transition or title starts), and [`matte_for`] turns the viewer's clear color
//!    into their matte; export and offscreen use black.
//! 5. **P010 export** feeds [`CONVERT_WGSL`] (bindings `b0`: 160-byte [`ConvertParams`],
//!    `t1`: the picture) with the finished RGBA16 target, or for [`Shape::Layered`] the
//!    accumulator itself, since [`Finish::is_identity`] holds for delivery.
//!
//! [`cpu`] mirrors every step for the backend's pixel tests.

pub mod composite;
mod convert;
pub mod cpu;
mod geometry;
mod guides;
mod params;
mod planes;

pub use composite::{
    Blend, CompositeError, CompositeParams, Draw, Entry, Finish, Group, Input, Mix, Pass,
    PassTarget, Passes, Shape, Side, matte_for, passes, shape, source_params,
};
pub use convert::{ConvertError, ConvertParams, MAX_CONVERT_SIZE, Yuv420};
pub use geometry::{
    PixelRect, Placement, UvTransform, VIEWER_BACKGROUND, exact_shape, fit_rect, place,
    side_by_side,
};
pub use guides::{FILLS_PER_DRAW, Fill, FillParams, GuideRect, GuideStyle, ViewerGuides};
pub use params::{
    ColorSetup, GradeSettings, LutInput, LutSetup, OutputEncoding, PARAM_VEC4S, ParamsError,
    RenderLook, ShaderParams, build_params, white_balance_gains,
};
pub use planes::{PlaneFormat, PlaneSetup};

/// The grade shader. Entry points: `vs_main` and `fs_main`.
///
/// Bindings (group 0): 0 uniform `Params`, 1–3 plane textures (`texture_2d_array<f32>`),
/// 4 the creative LUT (`texture_3d<f32>`), 5 a linear clamp sampler.
pub const GRADE_WGSL: &str = include_str!("../shaders/grade.wgsl");

/// The compositing shader: [`GRADE_WGSL`] followed by `shaders/composite.wgsl`, one module.
///
/// Entry points: `vs_main` and `fs_main` as in [`GRADE_WGSL`], then `vs_canvas` with
/// `fs_group`, `fs_group_finish` and `fs_finish`. Bindings 0–5 as in [`GRADE_WGSL`] (side A
/// and the sampler), 6–10 side B, 11 [`CompositeParams`], 12–13 titles, 14 the accumulator;
/// see [Compositing](#compositing).
pub const COMPOSITE_WGSL: &str = concat!(
    include_str!("../shaders/grade.wgsl"),
    "\n",
    include_str!("../shaders/composite.wgsl")
);

/// The export conversion shader: a separate module with its own bindings, translated like
/// [`GRADE_WGSL`].
///
/// Entry points: `vs_convert` (a full-viewport triangle from three vertices, no vertex
/// buffer) with `fs_luma` into an `R16Unorm` target of [`ConvertParams::luma_size`], then
/// with `fs_chroma` into an `Rg16Unorm` target of [`ConvertParams::chroma_size`] (`R8Unorm`
/// and `Rg8Unorm` for 8-bit codes). The viewport covers the target; no blending.
///
/// Bindings (group 0): 0 uniform `ConvertParams` ([`ConvertParams::as_bytes`], 160 bytes),
/// 1 the finished picture (`texture_2d<f32>`, read with `textureLoad`; no sampler). HLSL
/// registers: `b0` and `t1`.
pub const CONVERT_WGSL: &str = include_str!("../shaders/convert.wgsl");

/// The shader for flat rectangles over the presented picture ([`ViewerGuides::fills`]): a
/// separate module with its own binding, translated like [`GRADE_WGSL`].
///
/// Entry points: `vs_fill` (a triangle list, six vertices per rectangle, no vertex buffer) and
/// `fs_fill`. The viewport covers the target; the blend is premultiplied
/// over. Binding (group 0): 0 uniform `Fills` ([`FillParams::as_bytes`], for the vertex
/// shader). HLSL register: `b0`.
pub const FILLS_WGSL: &str = include_str!("../shaders/fills.wgsl");
