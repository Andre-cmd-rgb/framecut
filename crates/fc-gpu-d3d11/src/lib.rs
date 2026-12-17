//! Direct3D 11 backend: the Windows platform adapter for rendering and presentation.
//!
//! - [`D3d11Device`]: one device shared by the renderer and the hardware decoders, so
//!   decoded textures are sampled directly (no copies, no CPU readback).
//! - [`Renderer`]: draws a decoded frame through the portable grade shader
//!   (`fc-render/shaders/grade.wgsl`, translated to HLSL at build time).
//! - [`Viewer`]: a child window with its own flip-model swap chain, placed over the app's
//!   viewer area, so video presentation never waits on UI redraws.
//!
//! On other platforms only [`GRADE_HLSL`] is built (the shader translation and its
//! portability checks run everywhere); their adapters live in their own crates.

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

#[cfg(test)]
mod hlsl_samplers;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hlsl_binds_the_slots_the_renderer_sets() {
        // `Renderer::draw` sets the constant buffer at b0, the planes and LUT at t1..t4 and
        // the sampler at s5, matching the WGSL bindings.
        for decl in [
            "cbuffer p : register(b0)",
            "plane_y : register(t1)",
            "plane_u : register(t2)",
            "plane_v : register(t3)",
            "lut : register(t4)",
            "SamplerState samp : register(s5)",
        ] {
            assert!(GRADE_HLSL.contains(decl), "`{decl}` missing from the translated shader");
        }
        assert!(!GRADE_HLSL.contains("SamplerHeap") && !GRADE_HLSL.contains("SamplerIndexArray"));
    }

    /// Shader Model 5.0 compilation needs no GPU, so a translation the device would reject
    /// fails here on every Windows machine.
    #[cfg(windows)]
    #[test]
    fn hlsl_compiles_for_shader_model_5() {
        renderer::compile(entry_points::VS_MAIN, "vs_5_0").unwrap();
        renderer::compile(entry_points::FS_MAIN, "ps_5_0").unwrap();
    }
}
