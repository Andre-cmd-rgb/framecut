//! Translates the portable WGSL grade shader to HLSL (Shader Model 5.0) with naga.
//!
//! It also translates to MSL and SPIR-V and throws the results away, so a shader change that
//! would break a future macOS or Linux backend fails the build on every platform.

use std::path::PathBuf;

/// naga writes samplers as lookups into a D3D12 sampler heap. Direct3D 11 has no heaps, so
/// each `static const SamplerState x = nagaSamplerHeap[nagaGroup0SamplerIndexArray[N]];`
/// becomes `SamplerState x : register(sN);` and the heap declarations go away.
fn d3d11_samplers(hlsl: &str) -> String {
    const PREFIX: &str = "static const SamplerState ";
    const HEAP: &str = " = nagaSamplerHeap[nagaGroup0SamplerIndexArray[";
    let mut out = String::new();
    for line in hlsl.lines() {
        if let Some(rest) = line.strip_prefix(PREFIX)
            && let Some((name, tail)) = rest.split_once(HEAP)
        {
            let index = tail.trim_end_matches("]];");
            out.push_str(&format!("SamplerState {name} : register(s{index});\n"));
            continue;
        }
        if line.contains("nagaSamplerHeap") || line.contains("nagaComparisonSamplerHeap") || line.contains("SamplerIndexArray") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    assert!(!out.contains("nagaSampler"), "unhandled naga sampler heap use in HLSL");
    out
}

fn main() {
    let shader = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fc-render/shaders/grade.wgsl");
    println!("cargo:rerun-if-changed={}", shader.display());
    let source = std::fs::read_to_string(&shader).expect("read grade.wgsl");

    let module = match naga::front::wgsl::parse_str(&source) {
        Ok(m) => m,
        Err(e) => panic!("grade.wgsl: {}", e.emit_to_string(&source)),
    };
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
        .validate(&module)
        .unwrap_or_else(|e| panic!("grade.wgsl validation: {e:?}"));

    // HLSL for Direct3D 11.
    let options = naga::back::hlsl::Options {
        shader_model: naga::back::hlsl::ShaderModel::V5_0,
        ..Default::default()
    };
    let mut hlsl = String::new();
    let pipeline_options = Default::default();
    let mut writer = naga::back::hlsl::Writer::new(&mut hlsl, &options, &pipeline_options);
    let reflection = writer.write(&module, &info, None).unwrap_or_else(|e| panic!("HLSL translation: {e:?}"));
    let mut names = Vec::new();
    for (i, ep) in module.entry_points.iter().enumerate() {
        let name = reflection.entry_point_names[i].as_ref().expect("entry point name").clone();
        names.push(format!("pub const {}: &str = \"{}\";", ep.name.to_uppercase(), name));
    }
    let hlsl = d3d11_samplers(&hlsl);
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out.join("grade.hlsl"), &hlsl).unwrap();
    std::fs::write(out.join("grade_entry_points.rs"), names.join("\n")).unwrap();

    // Portability checks: MSL (Metal) and SPIR-V (Vulkan) must translate too.
    let mut msl = String::new();
    let pipeline = naga::back::msl::PipelineOptions::default();
    let msl_options = naga::back::msl::Options { fake_missing_bindings: true, ..Default::default() };
    naga::back::msl::Writer::new(&mut msl)
        .write(&module, &info, &msl_options, &pipeline)
        .unwrap_or_else(|e| panic!("MSL translation: {e:?}"));
    let spv_options = naga::back::spv::Options::default();
    naga::back::spv::write_vec(&module, &info, &spv_options, None).unwrap_or_else(|e| panic!("SPIR-V translation: {e:?}"));
}
