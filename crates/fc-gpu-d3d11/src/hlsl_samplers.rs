//! Rewrites naga's D3D12 sampler heap into Direct3D 11 sampler registers. Used by `build.rs`
//! (included with `#[path]`) and tested here.
//!
//! naga declares a heap and an index buffer per bind group, then reads each sampler from it:
//!
//! ```hlsl
//! SamplerState nagaSamplerHeap[2048]: register(s0, space0);
//! SamplerComparisonState nagaComparisonSamplerHeap[2048]: register(s0, space1);
//! StructuredBuffer<uint> nagaGroup0SamplerIndexArray : register(t0, space255);
//! static const SamplerState samp = nagaSamplerHeap[nagaGroup0SamplerIndexArray[5]];
//! ```
//!
//! Direct3D 11 has no heaps, so each sampler becomes `SamplerState samp : register(s5);` and
//! the declarations go away. Any other mention of the heap (a sampler binding array, or a
//! naga release that writes these lines differently) is an error, so a naga update fails the
//! build instead of producing a shader that only fails when the app starts.

/// Sampler types and the heap naga reads each from.
const HEAPS: [(&str, &str); 2] = [
    ("SamplerState", "nagaSamplerHeap"),
    ("SamplerComparisonState", "nagaComparisonSamplerHeap"),
];

pub fn d3d11_samplers(hlsl: &str) -> Result<String, String> {
    let mut out = String::with_capacity(hlsl.len());
    let mut rewritten = 0;
    for (n, line) in hlsl.lines().enumerate() {
        if let Some(sampler) = static_sampler(line.trim()) {
            out.push_str(&sampler);
            rewritten += 1;
        } else if is_heap_declaration(line.trim()) {
            continue;
        } else if mentions_heap(line) {
            return Err(format!(
                "line {}: unhandled use of naga's sampler heap: {line}",
                n + 1
            ));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if rewritten == 0 && hlsl.contains("SamplerIndexArray") {
        return Err("naga declared a sampler heap but no sampler was rewritten".into());
    }
    Ok(out)
}

/// `static const T name = heap[array[N]];` as `T name : register(sN);`.
fn static_sampler(line: &str) -> Option<String> {
    let rest = line.strip_prefix("static const ")?;
    let (ty, rest) = rest.split_once(' ')?;
    let heap = HEAPS.iter().find(|(t, _)| *t == ty)?.1;
    let (name, expr) = rest.split_once(" = ")?;
    let (array, index) = expr
        .strip_prefix(heap)?
        .strip_prefix('[')?
        .split_once('[')?;
    let index: u32 = index.strip_suffix("]];")?.parse().ok()?;
    let valid_name =
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (valid_name && array.starts_with("naga") && array.contains("SamplerIndexArray"))
        .then(|| format!("{ty} {name} : register(s{index});"))
}

fn is_heap_declaration(line: &str) -> bool {
    let heap = HEAPS
        .iter()
        .any(|(ty, heap)| line.starts_with(&format!("{ty} {heap}[")));
    let index_array =
        line.starts_with("StructuredBuffer<uint> naga") && line.contains("SamplerIndexArray");
    (heap || index_array) && line.contains(": register(") && line.ends_with(");")
}

fn mentions_heap(line: &str) -> bool {
    HEAPS.iter().any(|(_, heap)| line.contains(heap)) || line.contains("SamplerIndexArray")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape naga 31 writes.
    const NAGA: &str = "\
struct Params { float4 a; };
SamplerState nagaSamplerHeap[2048]: register(s0, space0);
SamplerComparisonState nagaComparisonSamplerHeap[2048]: register(s0, space1);
StructuredBuffer<uint> nagaGroup0SamplerIndexArray : register(t0, space255);
static const SamplerState samp = nagaSamplerHeap[nagaGroup0SamplerIndexArray[5]];
static const SamplerComparisonState shadow = nagaComparisonSamplerHeap[nagaGroup0SamplerIndexArray[6]];
Texture2D<float4> t : register(t1);
float4 main() : SV_Target { return t.Sample(samp, float2(0.5, 0.5)); }
";

    #[test]
    fn rewrites_samplers_to_registers() {
        let out = d3d11_samplers(NAGA).unwrap();
        assert!(out.contains("SamplerState samp : register(s5);\n"), "{out}");
        assert!(
            out.contains("SamplerComparisonState shadow : register(s6);\n"),
            "{out}"
        );
        assert!(out.contains("Texture2D<float4> t : register(t1);"));
        assert!(!out.contains("naga"), "{out}");
    }

    #[test]
    fn leaves_heap_free_hlsl_alone() {
        let plain = "SamplerState s : register(s2);\nfloat4 main() : SV_Target { return 0; }\n";
        assert_eq!(d3d11_samplers(plain).unwrap(), plain);
    }

    #[test]
    fn fails_on_shapes_it_does_not_know() {
        // A sampler binding array indexes the heap inside a function.
        let array = format!(
            "{NAGA}float4 f(uint i) {{ return t.Sample(nagaSamplerHeap[nagaGroup0SamplerIndexArray[samps + i]], 0); }}\n"
        );
        assert!(d3d11_samplers(&array).is_err());
        // A changed spelling of the sampler line.
        let changed = NAGA.replace("[5]];", "[5u]];");
        assert!(d3d11_samplers(&changed).is_err());
        let changed = NAGA.replace(
            "static const SamplerState samp =",
            "static const SamplerState samp=",
        );
        assert!(d3d11_samplers(&changed).is_err());
    }
}
