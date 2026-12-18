// Framecut's export conversion: the finished picture (full-range Rec.709 R'G'B', no dither, in
// a 16-bit texture) to Y'CbCr 4:2:0 for encoders that take P010 (or NV12). This pass alone
// applies the matrix, the code range, chroma filtering and siting, and quantization.
//
// Written once in WGSL and translated per platform, like grade.wgsl, but a separate module
// with its own bindings. fc-render's `cpu::convert_luma` and `cpu::convert_chroma` mirror it
// bit for bit.
//
//   vs_convert + fs_luma    target R16Unorm (R8Unorm for 8 bits), picture size: Y'.
//   vs_convert + fs_chroma  target Rg16Unorm (Rg8Unorm), ceil(width / 2) x ceil(height / 2):
//                           Cb, Cr.
//
// Chroma sample (i, j) sits on luma column 2i (left-sited, as H.264 and HEVC assume) and
// halfway between luma rows 2j and 2j + 1. It filters the pixels around it with [1 2 1] / 4
// across and [1 3 3 1] / 8 down: the triangle filter of swscale's bilinear 2:1 downscale,
// which the CPU export path uses. Pixels outside the picture repeat its edge.
//
// The arithmetic is integer only, so every GPU computes the same codes as the CPU mirror.
// Texels become 16-bit codes x, and each output is floor((sum_k a_k x_k + bias) / 2^S),
// clamped to the legal range. Each coefficient is split into two limbs, a_k = hi_k 2^m + lo_k,
// so every partial sum fits in 32 bits (`ConvertParams` in fc-render derives and checks the
// bounds). A code is written as code * 2^(16 - bits) / 65535, which a 16-bit unorm target
// stores as exactly code << (16 - bits): P010 keeps 10 bits in the high bits.

struct ConvertParams {
    size: vec4<u32>,     // picture width, height; chroma width, height
    y_hi: vec4<i32>,     // Y': high limbs for R', G', B'; bias in high-limb units
    y_lo: vec4<u32>,     //     low limbs for R', G', B'; low-limb bits m
    cb_hi: vec4<i32>,    // Cb from the filtered sums (the filter weights add up to 32)
    cb_lo: vec4<u32>,
    cr_hi: vec4<i32>,    // Cr, likewise
    cr_lo: vec4<u32>,
    shift: vec4<u32>,    // S - m for Y', Cb, Cr
    limits: vec4<i32>,   // reachable codes: luma min, max; chroma min, max
    store: vec4<f32>,    // target value per code
};

@group(0) @binding(0) var<uniform> cv: ConvertParams;
@group(0) @binding(1) var graded: texture_2d<f32>;

@vertex
fn vs_convert(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    // One triangle covering the viewport, which covers the target.
    let q = vec2<f32>(f32((vi << 1u) & 2u), f32(vi & 2u));
    return vec4<f32>(q.x * 2.0 - 1.0, 1.0 - q.y * 2.0, 0.0, 1.0);
}

// The 16-bit codes of the picture's pixel at (x, y); coordinates are clamped to the picture.
fn rgb16(x: i32, y: i32) -> vec3<u32> {
    let texel = vec2<i32>(clamp(x, 0, i32(cv.size.x) - 1), clamp(y, 0, i32(cv.size.y) - 1));
    let v = textureLoad(graded, texel, 0).rgb;
    return vec3<u32>(clamp(floor(v * 65535.0 + 0.5), vec3<f32>(0.0), vec3<f32>(65535.0)));
}

// Chroma inputs are filtered sums up to 32 * 65535: 5 more bits than a texel.
const SUM_BITS: u32 = 5u;

// floor((sum_k (hi_k 2^m + lo_k) x_k + bias_hi 2^m) / 2^(shift + m)), computed as
// floor((sum_k hi_k x_k + bias_hi + floor(sum_k lo_k x_k / 2^m)) / 2^shift). The low sum
// splits each input into x_k = q_k 2^n + r_k (n = 0 for texels, SUM_BITS for chroma sums)
// so it fits 32 bits too: floor((sum lo_k q_k + floor(sum lo_k r_k / 2^n)) / 2^(m - n)).
fn fixed_code(x: vec3<u32>, n: u32, hi: vec4<i32>, lo: vec4<u32>, shift: u32) -> i32 {
    let q = x >> vec3<u32>(n);
    let r = x & vec3<u32>((1u << n) - 1u);
    let low_q = lo.x * q.x + lo.y * q.y + lo.z * q.z;
    let low_r = lo.x * r.x + lo.y * r.y + lo.z * r.z;
    let low = (low_q + (low_r >> n)) >> (lo.w - n);
    let t = hi.x * i32(x.x) + hi.y * i32(x.y) + hi.z * i32(x.z) + hi.w + i32(low);
    return t >> shift;
}

fn store_code(code: i32, lo: i32, hi: i32) -> f32 {
    return f32(clamp(code, lo, hi)) * cv.store.x;
}

@fragment
fn fs_luma(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let y = fixed_code(rgb16(i32(pos.x), i32(pos.y)), 0u, cv.y_hi, cv.y_lo, cv.shift.x);
    return vec4<f32>(store_code(y, cv.limits.x, cv.limits.y), 0.0, 0.0, 1.0);
}

// Pixels x - 1, x and x + 1 of row y, weighted 1, 2, 1.
fn chroma_row(x: i32, y: i32) -> vec3<u32> {
    return rgb16(x - 1, y) + 2u * rgb16(x, y) + rgb16(x + 1, y);
}

@fragment
fn fs_chroma(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let x = 2 * i32(pos.x);
    let y = 2 * i32(pos.y);
    let sum = chroma_row(x, y - 1) + 3u * chroma_row(x, y) + 3u * chroma_row(x, y + 1)
        + chroma_row(x, y + 2);
    let cb = fixed_code(sum, SUM_BITS, cv.cb_hi, cv.cb_lo, cv.shift.y);
    let cr = fixed_code(sum, SUM_BITS, cv.cr_hi, cv.cr_lo, cv.shift.z);
    let lo = cv.limits.z;
    let hi = cv.limits.w;
    return vec4<f32>(store_code(cb, lo, hi), store_code(cr, lo, hi), 0.0, 1.0);
}
