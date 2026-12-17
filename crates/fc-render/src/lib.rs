//! Portable rendering description.
//!
//! Framecut's grade runs in one shader, [`GRADE_WGSL`], written once and translated per
//! platform by the GPU backend (Direct3D 11 today). This crate builds everything the backend
//! needs without touching a GPU API: which textures a frame needs ([`PlaneSetup`]), the
//! shader parameters ([`ShaderParams`]), where the picture goes in the viewer
//! ([`fit_rect`]), and a CPU mirror of the shader ([`cpu`]) that tests compare against the
//! `fc-color` reference.
//!
//! Export to encoders that take Y′CbCr adds a second shader, [`CONVERT_WGSL`]: the finished
//! R′G′B′ picture to 4:2:0 codes (P010 or NV12) on the GPU, so only those planes are read
//! back. [`ConvertParams`] holds its parameters and documents the arithmetic; [`cpu`]
//! mirrors it bit for bit and holds the exact reference.

mod convert;
pub mod cpu;
mod geometry;
mod params;
mod planes;

pub use convert::{ConvertError, ConvertParams, MAX_CONVERT_SIZE, Yuv420};
pub use geometry::{PixelRect, UvTransform, fit_rect};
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
