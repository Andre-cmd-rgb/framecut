//! Portable rendering description.
//!
//! Framecut's grade runs in one shader, [`GRADE_WGSL`], written once and translated per
//! platform by the GPU backend (Direct3D 11 today). This crate builds everything the backend
//! needs without touching a GPU API: which textures a frame needs ([`PlaneSetup`]), the
//! shader parameters ([`ShaderParams`]), where the picture goes in the viewer
//! ([`fit_rect`]), and a CPU mirror of the shader ([`cpu`]) that tests compare against the
//! `fc-color` reference.

pub mod cpu;
mod geometry;
mod params;
mod planes;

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
