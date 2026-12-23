// Flat rectangles over the presented picture: the viewer's safe-area guides. Drawn after a
// frame's own passes into the same target, blended premultiplied over it, never in an export.
//
//   vs_fill + fs_fill   a triangle list with six vertices per rectangle, no vertex buffer;
//                       the viewport covers the target.
//
// Written once in WGSL and translated per platform, like grade.wgsl, but a separate module
// with its own binding. fc-render's `FillParams` holds the rectangles.

struct Fill {
    rect: vec4<f32>,     // left, top, right, bottom in clip space
    color: vec4<f32>,    // premultiplied, in the target's encoding
};

struct Fills {
    fill: array<Fill, 64>,
};

@group(0) @binding(0) var<uniform> fills: Fills;

struct FillOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
};

@vertex
fn vs_fill(@builtin(vertex_index) vi: u32) -> FillOut {
    let f = fills.fill[vi / 6u];
    // Two triangles, both clockwise: left top, right top, left bottom; left bottom, right top,
    // right bottom.
    let corner = vi % 6u;
    let right = corner == 1u || corner == 4u || corner == 5u;
    let bottom = corner == 2u || corner == 3u || corner == 5u;
    let x = select(f.rect.x, f.rect.z, right);
    let y = select(f.rect.y, f.rect.w, bottom);
    var out: FillOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.color = f.color;
    return out;
}

@fragment
fn fs_fill(in: FillOut) -> @location(0) vec4<f32> {
    return in.color;
}
