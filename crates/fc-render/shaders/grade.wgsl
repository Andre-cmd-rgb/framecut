// Framecut's viewer and export shader: Y'CbCr planes to a graded display signal.
//
// Written once in WGSL and translated per platform (HLSL for Direct3D 11 today; MSL and
// SPIR-V later). Every step mirrors a function in fc-color, and fc-render's `cpu` module
// mirrors this file line by line so tests can compare both against the reference.
//
// Order: codes -> Y'PbPr -> R'G'B' -> input curve -> working space (with exposure and white
// balance folded into the matrix) -> contrast -> saturation -> output (neutral Rec.709 with a
// highlight shoulder for sources with headroom, or a creative LUT fed with display or
// re-encoded log signal) -> monitor conversion -> dither.
//
// vs_main + fs_main draw one source straight into the target. Steps 2-5 (`grade_codes`), 6
// (`to_monitor`) and 7 (`dither`) are functions of their inputs, so composite.wgsl, appended
// to this file, runs the same code for every source it blends.

struct Params {
    fmt: vec4<f32>,        // code scale Y, code scale C, plane count, dither amplitude
    levels: vec4<f32>,     // luma zero, luma span, chroma zero, chroma span
    yuv0: vec4<f32>,       // Y'PbPr -> R'G'B' rows
    yuv1: vec4<f32>,
    yuv2: vec4<f32>,
    in_tf: vec4<f32>,      // input curve kind and parameters
    in_tf2: vec4<f32>,
    in0: vec4<f32>,        // source linear -> graded working rows
    in1: vec4<f32>,
    in2: vec4<f32>,
    look: vec4<f32>,       // contrast, pivot, saturation, LUT strength
    out0: vec4<f32>,       // working -> output primaries rows
    out1: vec4<f32>,
    out2: vec4<f32>,
    output: vec4<f32>,     // output curve kind, LUT mode, LUT size, sRGB display (1 = on)
    log0: vec4<f32>,       // working -> LUT log space rows
    log1: vec4<f32>,
    log2: vec4<f32>,
    log_tf: vec4<f32>,     // LUT log curve kind and parameters
    log_tf2: vec4<f32>,
    uv0: vec4<f32>,        // output uv -> source uv: a, b, tx, chroma offset x
    uv1: vec4<f32>,        //                         c, d, ty, chroma offset y
    lut_min: vec4<f32>,    // LUT input domain min per channel (xyz)
    lut_max: vec4<f32>,    // LUT input domain max per channel (xyz)
    shoulder: vec4<f32>,   // highlight knee (0 = hard clip), shoulder scale a
    luma_box: vec4<f32>,   // the uv that read only the picture's texels: left, top, right, bottom
    chroma_box: vec4<f32>, // likewise for chroma
};

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var plane_y: texture_2d_array<f32>;
@group(0) @binding(2) var plane_u: texture_2d_array<f32>;
@group(0) @binding(3) var plane_v: texture_2d_array<f32>;
@group(0) @binding(4) var lut: texture_3d<f32>;
@group(0) @binding(5) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    // One triangle covering the viewport; q is the output uv with a top-left origin.
    let q = vec2<f32>(f32((vi << 1u) & 2u), f32(vi & 2u));
    var o: VsOut;
    o.pos = vec4<f32>(q.x * 2.0 - 1.0, 1.0 - q.y * 2.0, 0.0, 1.0);
    o.uv = vec2<f32>(
        p.uv0.x * q.x + p.uv0.y * q.y + p.uv0.z,
        p.uv1.x * q.x + p.uv1.y * q.y + p.uv1.z,
    );
    return o;
}

// Curve kinds: 0 linear, 1 Rec.709 OETF, 2 sRGB, 3 BT.1886, 4 Apple Log, 5 log with linear toe.
// Parameter packing (k, k2) per kind:
//   3: k = (3, a, b, gamma)
//   4: k = (4, r0, c, beta), k2 = (gamma, delta, encoded break, rt)
//   5: k = (5, a, b, c),     k2 = (d, e, f, encoded break)
fn tf_decode(v: f32, k: vec4<f32>, k2: vec4<f32>) -> f32 {
    let kind = k.x;
    if (kind < 0.5) {
        return v;
    }
    if (kind < 1.5) {
        if (v < 0.081) {
            return v / 4.5;
        }
        return pow((v + 0.099) / 1.099, 1.0 / 0.45);
    }
    if (kind < 2.5) {
        if (v <= 0.040449936) {
            return v / 12.92;
        }
        return pow((v + 0.055) / 1.055, 2.4);
    }
    if (kind < 3.5) {
        return k.y * pow(max(v + k.z, 0.0), k.w);
    }
    if (kind < 4.5) {
        if (v >= k2.z) {
            return exp2((v - k2.y) / k2.x) - k.w;
        }
        if (v >= 0.0) {
            return sqrt(v / k.z) + k.y;
        }
        return k.y;
    }
    if (v > k2.w) {
        return (pow(10.0, (v - k2.x) / k.w) - k.z) / k.y;
    }
    return (v - k2.z) / k2.y;
}

fn tf_encode(l: f32, k: vec4<f32>, k2: vec4<f32>) -> f32 {
    let kind = k.x;
    if (kind < 0.5) {
        return l;
    }
    if (kind < 1.5) {
        if (l < 0.018) {
            return 4.5 * l;
        }
        return 1.099 * pow(l, 0.45) - 0.099;
    }
    if (kind < 2.5) {
        if (l <= 0.0031308) {
            return 12.92 * l;
        }
        return 1.055 * pow(l, 1.0 / 2.4) - 0.055;
    }
    if (kind < 3.5) {
        return pow(max(l, 0.0) / k.y, 1.0 / k.w) - k.z;
    }
    if (kind < 4.5) {
        if (l >= k2.w) {
            return k2.x * log2(l + k.w) + k2.y;
        }
        if (l >= k.y) {
            return k.z * (l - k.y) * (l - k.y);
        }
        return 0.0;
    }
    let cut = (k2.w - k2.z) / k2.y;
    if (l > cut) {
        return k.w * log(k.y * l + k.z) / log(10.0) + k2.x;
    }
    return k2.y * l + k2.z;
}

fn tf_decode3(v: vec3<f32>, k: vec4<f32>, k2: vec4<f32>) -> vec3<f32> {
    return vec3<f32>(tf_decode(v.x, k, k2), tf_decode(v.y, k, k2), tf_decode(v.z, k, k2));
}

fn tf_encode3(l: vec3<f32>, k: vec4<f32>, k2: vec4<f32>) -> vec3<f32> {
    return vec3<f32>(tf_encode(l.x, k, k2), tf_encode(l.y, k, k2), tf_encode(l.z, k, k2));
}

fn mul3(r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(dot(r0.xyz, v), dot(r1.xyz, v), dot(r2.xyz, v));
}

fn lut_sample(src: Params, lt: texture_3d<f32>, v: vec3<f32>) -> vec3<f32> {
    // Lattice point i sits at the center of texel i, so [0, 1] maps to [0.5/n, 1 - 0.5/n].
    let n = src.output.z;
    let t = clamp((v - src.lut_min.xyz) / (src.lut_max.xyz - src.lut_min.xyz), vec3<f32>(0.0), vec3<f32>(1.0));
    let coord = (t * (n - 1.0) + vec3<f32>(0.5)) / n;
    return textureSampleLevel(lt, samp, coord, 0.0).rgb;
}

// Highlight roll-off in display-linear light (fc_color::Shoulder): identity up to the knee,
// then knee + a - a^2 / (a + x - knee), which keeps value and slope at the knee.
fn roll_off(x: f32, knee: f32, a: f32) -> f32 {
    if (x <= knee) {
        return x;
    }
    return knee + a - a * a / (a + (x - knee));
}

fn hash(pos: vec2<f32>) -> f32 {
    return fract(sin(dot(pos, vec2<f32>(12.9898, 78.233))) * 43758.5453);
}

// Steps 2-5 for one source: code values to the output signal, before any monitor conversion
// or dither. The source's parameters and LUT are arguments, so the compositing passes
// (composite.wgsl) grade two sources with this same code.
fn grade_codes(src: Params, lt: texture_3d<f32>, codes: vec3<f32>) -> vec3<f32> {
    // 2. Y'PbPr and R'G'B'.
    let ypbpr = vec3<f32>(
        (codes.x - src.levels.x) / src.levels.y,
        (codes.y - src.levels.z) / src.levels.w,
        (codes.z - src.levels.z) / src.levels.w,
    );
    let rgb = mul3(src.yuv0, src.yuv1, src.yuv2, ypbpr);

    // 3. Input curve, then working space with exposure and white balance.
    let lin = tf_decode3(rgb, src.in_tf, src.in_tf2);
    var w = mul3(src.in0, src.in1, src.in2, lin);

    // 4. Contrast around the pivot, then saturation around Rec.2020 luma.
    if (src.look.x != 1.0) {
        w = sign(w) * src.look.y * pow(abs(w) / src.look.y, vec3<f32>(src.look.x));
    }
    if (src.look.z != 1.0) {
        let luma = dot(w, vec3<f32>(0.2627, 0.6780, 0.0593));
        w = vec3<f32>(luma) + (w - vec3<f32>(luma)) * src.look.z;
    }

    // 5. Output: Rec.709 primaries, shoulder, clip, curve.
    var display = max(mul3(src.out0, src.out1, src.out2, w), vec3<f32>(0.0));
    if (src.shoulder.x > 0.0) {
        let k = src.shoulder.x;
        let a = src.shoulder.y;
        display = vec3<f32>(roll_off(display.x, k, a), roll_off(display.y, k, a), roll_off(display.z, k, a));
    }
    display = min(display, vec3<f32>(1.0));
    var out = tf_encode3(display, vec4<f32>(src.output.x, 0.0, 0.0, 0.0), vec4<f32>(0.0));
    if (src.output.y > 0.5) {
        var lut_in = out;
        if (src.output.y > 1.5) {
            lut_in = tf_encode3(mul3(src.log0, src.log1, src.log2, w), src.log_tf, src.log_tf2);
        }
        out = mix(out, lut_sample(src, lt, lut_in), src.look.w);
    }
    return out;
}

// 6. On an sRGB desktop monitor (srgb_display 1): the light a BT.1886 (gamma 2.4) display
// would show, re-encoded with the sRGB curve. Otherwise the signal as it is.
fn to_monitor(signal: vec3<f32>, srgb_display: f32) -> vec3<f32> {
    if (srgb_display > 0.5) {
        let light = pow(clamp(signal, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(2.4));
        return tf_encode3(light, vec4<f32>(2.0, 0.0, 0.0, 0.0), vec4<f32>(0.0));
    }
    return signal;
}

// 7. Dither before quantization: up to `amplitude` (one step of the target, 0 = off) either
// way, from the pixel position.
fn dither(color: vec3<f32>, pos: vec2<f32>, amplitude: f32) -> vec3<f32> {
    let noise = hash(pos) + hash(pos.yx + vec2<f32>(0.37, 0.71)) - 1.0;
    return color + vec3<f32>(noise * amplitude);
}

// Where luma and chroma are read for a source uv: held where the filter would reach texels
// around the picture, which a decoder's larger surface leaves undefined.
fn luma_uv(src: Params, uv: vec2<f32>) -> vec2<f32> {
    return clamp(uv, src.luma_box.xy, src.luma_box.zw);
}

fn chroma_uv(src: Params, uv: vec2<f32>) -> vec2<f32> {
    let sited = uv + vec2<f32>(src.uv0.w, src.uv1.w);
    return clamp(sited, src.chroma_box.xy, src.chroma_box.zw);
}

@fragment
fn fs_main(v: VsOut) -> @location(0) vec4<f32> {
    // 1. Code values.
    let y = textureSample(plane_y, samp, luma_uv(p, v.uv), 0).r * p.fmt.x;
    let cuv = chroma_uv(p, v.uv);
    var cb: f32;
    var cr: f32;
    if (p.fmt.z < 2.5) {
        let c = textureSample(plane_u, samp, cuv, 0).rg * p.fmt.y;
        cb = c.x;
        cr = c.y;
    } else {
        cb = textureSample(plane_u, samp, cuv, 0).r * p.fmt.y;
        cr = textureSample(plane_v, samp, cuv, 0).r * p.fmt.y;
    }

    // 2-5. The graded output signal.
    let signal = grade_codes(p, lut, vec3<f32>(y, cb, cr));

    // 6-7. Monitor conversion and dither.
    return vec4<f32>(dither(to_monitor(signal, p.output.w), v.pos.xy, p.fmt.w), 1.0);
}
