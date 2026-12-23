//! Direct3D 11 backend: the Windows platform adapter for rendering and presentation.
//!
//! - [`D3d11Device`]: one device shared by the renderer and the hardware decoders, so
//!   decoded textures are sampled directly (no copies, no CPU readback).
//! - [`Renderer`]: draws a decoded frame through the portable grade shader
//!   (`fc-render/shaders/grade.wgsl`, translated to HLSL at build time), and composites
//!   frame plans (layers, transitions, titles) through `composite.wgsl` appended to it.
//! - [`Viewer`]: a child window with its own flip-model swap chain, placed over the app's
//!   viewer area, so video presentation never waits on UI redraws. It alone draws safe-area
//!   guides over the picture ([`Viewer::set_guides`]).
//!
//! # Compositing
//!
//! A frame plan (`fc_playback::plan::FramePlan`) or a [`Composition`] lists groups bottom
//! first. `fc_render::passes` picks the submission and the renderer runs it:
//!
//! - one file at unit weight and opacity: the direct draw, unchanged, straight into the
//!   target (no intermediate texture, copy or extra draw);
//! - any other single group: one `fs_group_finish` draw into the target;
//! - several groups: one pooled `R16G16B16A16_FLOAT` accumulator at the target size, cleared
//!   to opaque black, one premultiplied-over draw per group, then `fs_finish` into the target.
//!
//! Entry points for the sinks: [`Viewer::show_plan`], [`OffscreenSink::show_plan`] (and their
//! `target`, `prepare_plan` and `set_on_target_change`), and for export
//! [`Renderer::begin_plan_rgba16`] with [`Renderer::finish_rgba16`].
//!
//! # Losing the device
//!
//! A driver update, a hung GPU or an unplugged adapter ends a device for good. The device
//! says so (`fc_media::GpuDevice::lost`), whoever finds out first: a failed draw, or its own
//! notice while nothing is drawn. The sinks then replace device, renderer and swap chain and
//! call the target listener; frames, decoders and plans of the old device are the engine's to
//! make anew ([`Viewer::set_on_target_change`]).
//!
//! On other platforms only [`GRADE_HLSL`], [`COMPOSITE_HLSL`] and [`FILLS_HLSL`] are built (the shader
//! translation and its portability checks run everywhere); their adapters live in their own
//! crates.

/// The grade shader translated to HLSL by `build.rs`.
pub const GRADE_HLSL: &str = include_str!(concat!(env!("OUT_DIR"), "/grade.hlsl"));

/// Entry point names in [`GRADE_HLSL`].
pub mod entry_points {
    include!(concat!(env!("OUT_DIR"), "/grade_entry_points.rs"));
}

/// The compositing module (`grade.wgsl` followed by `composite.wgsl`) translated to HLSL by
/// `build.rs`. Registers: `b0`, `t1`–`t4` side A; `s5` the sampler; `b6`, `t7`–`t10` side B;
/// `b11` the composite parameters; `t12`, `t13` the title crops; `t14` the accumulator.
pub const COMPOSITE_HLSL: &str = include_str!(concat!(env!("OUT_DIR"), "/composite.hlsl"));

/// Entry point names in [`COMPOSITE_HLSL`].
pub mod composite_entry_points {
    include!(concat!(env!("OUT_DIR"), "/composite_entry_points.rs"));
}

/// The shader for flat rectangles over the viewer's picture (`fills.wgsl`) translated to HLSL
/// by `build.rs`. Register: `b0`, for the vertex shader.
pub const FILLS_HLSL: &str = include_str!(concat!(env!("OUT_DIR"), "/fills.hlsl"));

/// Entry point names in [`FILLS_HLSL`].
pub mod fills_entry_points {
    include!(concat!(env!("OUT_DIR"), "/fills_entry_points.rs"));
}

#[cfg(windows)]
mod assets;
#[cfg(windows)]
mod composite;
#[cfg(windows)]
mod device;
#[cfg(windows)]
mod fills;
#[cfg(windows)]
mod offscreen;
#[cfg(windows)]
mod pair;
#[cfg(all(test, windows))]
mod playback_tests;
#[cfg(windows)]
mod renderer;
#[cfg(windows)]
mod sink;
#[cfg(all(test, windows))]
mod testing;
#[cfg(windows)]
mod viewer;
#[cfg(windows)]
mod watch;

#[cfg(windows)]
pub use composite::{Composition, FileInput, SideInput, SideInputs, warm_compositing};
#[cfg(windows)]
pub use device::{AdapterPreference, D3d11Device};
#[cfg(windows)]
pub use fc_render::RenderLook;
#[cfg(windows)]
pub use offscreen::OffscreenSink;
#[cfg(windows)]
pub use renderer::{RenderError, RenderStats, Renderer, Resources, Rgba16Image, RgbaImage};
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
        let grade = [
            "cbuffer p : register(b0)",
            "plane_y : register(t1)",
            "plane_u : register(t2)",
            "plane_v : register(t3)",
            "lut : register(t4)",
            "SamplerState samp : register(s5)",
        ];
        for decl in grade {
            assert!(
                GRADE_HLSL.contains(decl),
                "`{decl}` missing from the translated shader"
            );
        }
        // The compositing passes add side B, the composite parameters, the titles and the
        // accumulator, as fc-render's crate docs list them.
        let composite = [
            "cbuffer pb : register(b6)",
            "plane_yb : register(t7)",
            "plane_ub : register(t8)",
            "plane_vb : register(t9)",
            "lut_b : register(t10)",
            "cbuffer comp : register(b11)",
            "title_a : register(t12)",
            "title_b : register(t13)",
            "accum : register(t14)",
        ];
        for decl in grade.iter().chain(&composite) {
            assert!(
                COMPOSITE_HLSL.contains(decl),
                "`{decl}` missing from the translated compositing shader"
            );
        }
        // The rectangles of one draw, for the vertex shader.
        assert!(FILLS_HLSL.contains("cbuffer fills : register(b0)"));
        assert!(!FILLS_HLSL.contains("register(t") && !FILLS_HLSL.contains("register(s"));
        for hlsl in [GRADE_HLSL, COMPOSITE_HLSL] {
            assert!(!hlsl.contains("SamplerHeap") && !hlsl.contains("SamplerIndexArray"));
            assert_eq!(hlsl.matches(": register(s").count(), 1, "one sampler");
        }
    }

    #[test]
    fn the_compositing_module_names_every_entry_point() {
        use composite_entry_points as e;
        let names = [
            e::VS_MAIN,
            e::FS_MAIN,
            e::VS_CANVAS,
            e::FS_GROUP,
            e::FS_GROUP_FINISH,
            e::FS_FINISH,
        ];
        for name in names {
            assert!(COMPOSITE_HLSL.contains(name), "{name}");
        }
        // The direct draw's entry points translate the same in both modules.
        assert_eq!(
            (e::VS_MAIN, e::FS_MAIN),
            (entry_points::VS_MAIN, entry_points::FS_MAIN)
        );
    }

    /// Shader Model 5.0 compilation needs no GPU, so a translation the device would reject
    /// fails here on every Windows machine.
    #[cfg(windows)]
    #[test]
    fn hlsl_compiles_for_shader_model_5() {
        renderer::compile(GRADE_HLSL, entry_points::VS_MAIN, "vs_5_0").unwrap();
        renderer::compile(GRADE_HLSL, entry_points::FS_MAIN, "ps_5_0").unwrap();
        fills::compile_all().unwrap();
        let started = std::time::Instant::now();
        composite::compile_all().unwrap();
        eprintln!("compositing shaders compiled in {:?}", started.elapsed());
    }
}
