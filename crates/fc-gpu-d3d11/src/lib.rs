//! Direct3D 11 backend: the Windows platform adapter for rendering and presentation.
//!
//! - [`D3d11Device`]: one device shared by the renderer and the hardware decoders, so
//!   decoded textures are sampled directly (no copies, no CPU readback).
//! - [`Renderer`]: draws a decoded frame through the portable grade shader
//!   (`fc-render/shaders/grade.wgsl`, translated to HLSL at build time).
//! - [`Viewer`]: a child window with its own flip-model swap chain, placed over the app's
//!   viewer area, so video presentation never waits on UI redraws.
//!
//! On other platforms this crate is empty; their adapters live in their own crates.

/// The grade shader translated to HLSL by `build.rs`.
pub const GRADE_HLSL: &str = include_str!(concat!(env!("OUT_DIR"), "/grade.hlsl"));

/// Entry point names in [`GRADE_HLSL`].
pub mod entry_points {
    include!(concat!(env!("OUT_DIR"), "/grade_entry_points.rs"));
}

#[cfg(windows)]
mod device;
#[cfg(windows)]
mod offscreen;
#[cfg(windows)]
mod renderer;
#[cfg(windows)]
mod viewer;

#[cfg(windows)]
pub use device::{AdapterPreference, D3d11Device};
#[cfg(windows)]
pub use fc_render::RenderLook;
#[cfg(windows)]
pub use renderer::{RenderError, RenderStats, Renderer, Rgba16Image, RgbaImage};
#[cfg(windows)]
pub use offscreen::OffscreenSink;
#[cfg(windows)]
pub use viewer::{PresentInfo, Viewer};
