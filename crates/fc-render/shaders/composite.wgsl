// Framecut's compositing passes. Not a module on its own: fc-render's COMPOSITE_WGSL is
// grade.wgsl followed by this file. It reuses grade.wgsl's Params and steps (`grade_codes`,
// `to_monitor`, `dither`), its bindings 0-4 for side A's source and the shared sampler at 5.
//
// A frame is a stack of groups drawn bottom to top over opaque black. A group is one clip, or
// both clips of a running transition; each of its two sides is a graded file, a title, a
// solid color or nothing. With A and B premultiplied and multiplied by their side's opacity
// in all four channels (files and solids have alpha one, titles come premultiplied):
//
//   single     L = A
//   dissolve   L = wa*A + wb*B
//   dip        L = wa*A + wb*B + clamp(1 - wa - wb, 0, 1)*(dip, 1)
//   over       D = L + (1 - L.a)*D
//
// fc-render folds weights and opacities into the factors fa, fb and fd (`CompositeParams`).
// Everything happens in the display-encoded Rec.709 signal, 0 to 1: each file is graded on
// its own first, with Params built for Rec.709 output and no dither, and limited to that
// range; titles and solids are never graded. The finish converts for the monitor and
// dithers, once per pixel, after blending.
//
//   vs_canvas + fs_group_finish  one group straight into the target: L over black, finished.
//   vs_canvas + fs_group         one group into the accumulator (RGBA16 float, cleared to
//                                opaque black), blended ONE, INV_SRC_ALPHA, ADD for color
//                                and alpha.
//   vs_canvas + fs_finish        the accumulator into the target, finished.
//
// The viewport covers the canvas, which is the whole target; rectangles are in its pixels.

struct Composite {
    kinds: vec4<u32>,    // side A, side B: 0 nothing, 1 file, 2 title, 3 solid; 0, 0
    factors: vec4<f32>,  // fa, fb, fd, 0
    dip: vec4<f32>,      // dip color, 1
    rect_a: vec4<f32>,   // side A on the canvas (file fit or title crop): left, top, right, bottom
    rect_b: vec4<f32>,   // side B, likewise
    color_a: vec4<f32>,  // side A's solid color, or the matte around its file; alpha 1
    color_b: vec4<f32>,  // side B, likewise
    finish: vec4<f32>,   // sRGB monitor (1 = on), dither amplitude, 0, 0
};

@group(0) @binding(6) var<uniform> pb: Params;
@group(0) @binding(7) var plane_yb: texture_2d_array<f32>;
@group(0) @binding(8) var plane_ub: texture_2d_array<f32>;
@group(0) @binding(9) var plane_vb: texture_2d_array<f32>;
@group(0) @binding(10) var lut_b: texture_3d<f32>;
@group(0) @binding(11) var<uniform> comp: Composite;
@group(0) @binding(12) var title_a: texture_2d<f32>;
@group(0) @binding(13) var title_b: texture_2d<f32>;
@group(0) @binding(14) var accum: texture_2d<f32>;

@vertex
fn vs_canvas(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    // One triangle covering the viewport, which covers the canvas.
    let q = vec2<f32>(f32((vi << 1u) & 2u), f32(vi & 2u));
    return vec4<f32>(q.x * 2.0 - 1.0, 1.0 - q.y * 2.0, 0.0, 1.0);
}

// Whether the pixel center `pos` lies in `r` (left, top, right, bottom; edges are whole pixels).
fn in_rect(r: vec4<f32>, pos: vec2<f32>) -> bool {
    return all(pos >= r.xy) && all(pos < r.zw);
}

// Step 1 at level 0 (this sampling sits in branches), then grade.wgsl's steps 2-5: the
// output signal of one source at uv, limited to 0-1. A creative LUT can leave that range.
// Alone, fs_main writes such a value to a UNORM target, which keeps 0-1 of it; blending
// starts from that same picture. Unlimited, a highlight above 1 would stay white through
// most of a dissolve and a value below 0 would darken the other side.
fn grade_source(
    src: Params,
    py: texture_2d_array<f32>,
    pu: texture_2d_array<f32>,
    pv: texture_2d_array<f32>,
    lt: texture_3d<f32>,
    uv: vec2<f32>,
) -> vec3<f32> {
    let y = textureSampleLevel(py, samp, uv, 0, 0.0).r * src.fmt.x;
    let cuv = uv + vec2<f32>(src.uv0.w, src.uv1.w);
    var cb: f32;
    var cr: f32;
    if (src.fmt.z < 2.5) {
        let c = textureSampleLevel(pu, samp, cuv, 0, 0.0).rg * src.fmt.y;
        cb = c.x;
        cr = c.y;
    } else {
        cb = textureSampleLevel(pu, samp, cuv, 0, 0.0).r * src.fmt.y;
        cr = textureSampleLevel(pv, samp, cuv, 0, 0.0).r * src.fmt.y;
    }
    return clamp(grade_codes(src, lt, vec3<f32>(y, cb, cr)), vec3<f32>(0.0), vec3<f32>(1.0));
}

// A file fitted into `r`, with the matte around it. q is the uv over the fitted picture
// (vs_main's q); the source's uv0 and uv1 map it to its texture.
fn file_side(
    src: Params,
    py: texture_2d_array<f32>,
    pu: texture_2d_array<f32>,
    pv: texture_2d_array<f32>,
    lt: texture_3d<f32>,
    r: vec4<f32>,
    matte: vec4<f32>,
    pos: vec2<f32>,
) -> vec4<f32> {
    if (!in_rect(r, pos)) {
        return matte;
    }
    let q = (pos - r.xy) / (r.zw - r.xy);
    let uv = vec2<f32>(
        src.uv0.x * q.x + src.uv0.y * q.y + src.uv0.z,
        src.uv1.x * q.x + src.uv1.y * q.y + src.uv1.z,
    );
    return vec4<f32>(grade_source(src, py, pu, pv, lt, uv), 1.0);
}

// A premultiplied title crop drawn 1:1 at `r`; transparent black outside it.
fn title_side(t: texture_2d<f32>, r: vec4<f32>, pos: vec2<f32>) -> vec4<f32> {
    if (!in_rect(r, pos)) {
        return vec4<f32>(0.0);
    }
    return textureLoad(t, vec2<i32>(pos - r.xy), 0);
}

fn side_a(pos: vec2<f32>) -> vec4<f32> {
    let kind = comp.kinds.x;
    if (kind == 1u) {
        return file_side(p, plane_y, plane_u, plane_v, lut, comp.rect_a, comp.color_a, pos);
    }
    if (kind == 2u) {
        return title_side(title_a, comp.rect_a, pos);
    }
    if (kind == 3u) {
        return comp.color_a;
    }
    return vec4<f32>(0.0);
}

fn side_b(pos: vec2<f32>) -> vec4<f32> {
    let kind = comp.kinds.y;
    if (kind == 1u) {
        return file_side(pb, plane_yb, plane_ub, plane_vb, lut_b, comp.rect_b, comp.color_b, pos);
    }
    if (kind == 2u) {
        return title_side(title_b, comp.rect_b, pos);
    }
    if (kind == 3u) {
        return comp.color_b;
    }
    return vec4<f32>(0.0);
}

// L for the group at `pos`. A side or dip with factor 0 is never evaluated.
fn group_color(pos: vec2<f32>) -> vec4<f32> {
    var l = vec4<f32>(0.0);
    if (comp.factors.x != 0.0) {
        l = comp.factors.x * side_a(pos);
    }
    if (comp.factors.y != 0.0) {
        l = l + comp.factors.y * side_b(pos);
    }
    if (comp.factors.z != 0.0) {
        l = l + comp.factors.z * vec4<f32>(comp.dip.xyz, 1.0);
    }
    return l;
}

// grade.wgsl's steps 6 and 7 on the blended signal.
fn finished(signal: vec3<f32>, pos: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(dither(to_monitor(signal, comp.finish.x), pos, comp.finish.y), 1.0);
}

@fragment
fn fs_group(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return group_color(pos.xy);
}

@fragment
fn fs_group_finish(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    // Over opaque black, L + (1 - L.a)*(0, 0, 0, 1) keeps L's color.
    return finished(group_color(pos.xy).rgb, pos.xy);
}

@fragment
fn fs_finish(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return finished(textureLoad(accum, vec2<i32>(pos.xy), 0).rgb, pos.xy);
}
