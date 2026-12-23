//! CPU mirrors of the shaders.
//!
//! - [`shade`] mirrors `fs_main` in `grade.wgsl`, in `f32` like the GPU. It takes code
//!   values instead of sampling textures. Tests compare it with the `fc-color` reference;
//!   GPU backends compare rendered pixels with it. [`grade`] and [`to_monitor`] are its two
//!   halves, which compositing uses separately.
//! - [`side`], [`group`], [`over`], [`half`] and [`finish`] mirror `composite.wgsl`, with
//!   [`source_uv`] and [`title_texel`] for its geometry; one opaque file through them gives
//!   [`shade`]'s values bit for bit, as far as a UNORM target keeps them (0 to 1).
//!   [`dither_noise`] matches the shaders' dither in distribution only.
//! - [`convert_luma`], [`convert_chroma`] and [`convert_420`] mirror the export conversion
//!   in `convert.wgsl` bit for bit: same integer arithmetic, same codes. [`reference_420`]
//!   is the exact conversion in `f64` that tests hold both against.

use fc_color::{Interpolation, Lut3d, YuvFormat};

use crate::composite::{FILE, NOTHING, SOLID, TITLE, unit};
use crate::convert::{CHROMA_WEIGHTS, Fixed, SUM_BITS};
use crate::params::idx;
use crate::{CompositeParams, ConvertParams, ShaderParams, Yuv420};

fn tf_decode(v: f32, k: [f32; 4], k2: [f32; 4]) -> f32 {
    let kind = k[0];
    if kind < 0.5 {
        v
    } else if kind < 1.5 {
        if v < 0.081 {
            v / 4.5
        } else {
            ((v + 0.099) / 1.099).powf(1.0 / 0.45)
        }
    } else if kind < 2.5 {
        if v <= 0.040_449_936 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    } else if kind < 3.5 {
        k[1] * (v + k[2]).max(0.0).powf(k[3])
    } else if kind < 4.5 {
        if v >= k2[2] {
            ((v - k2[1]) / k2[0]).exp2() - k[3]
        } else if v >= 0.0 {
            (v / k[2]).sqrt() + k[1]
        } else {
            k[1]
        }
    } else if v > k2[3] {
        (10f32.powf((v - k2[0]) / k[3]) - k[2]) / k[1]
    } else {
        (v - k2[2]) / k2[1]
    }
}

fn tf_encode(l: f32, k: [f32; 4], k2: [f32; 4]) -> f32 {
    let kind = k[0];
    if kind < 0.5 {
        l
    } else if kind < 1.5 {
        if l < 0.018 {
            4.5 * l
        } else {
            1.099 * l.powf(0.45) - 0.099
        }
    } else if kind < 2.5 {
        if l <= 0.003_130_8 {
            12.92 * l
        } else {
            1.055 * l.powf(1.0 / 2.4) - 0.055
        }
    } else if kind < 3.5 {
        (l.max(0.0) / k[1]).powf(1.0 / k[3]) - k[2]
    } else if kind < 4.5 {
        if l >= k2[3] {
            k2[0] * (l + k[3]).log2() + k2[1]
        } else if l >= k[1] {
            k[2] * (l - k[1]) * (l - k[1])
        } else {
            0.0
        }
    } else {
        let cut = (k2[3] - k2[2]) / k2[1];
        if l > cut {
            k[3] * (k[1] * l + k[2]).log10() + k2[0]
        } else {
            k2[1] * l + k2[2]
        }
    }
}

fn roll_off(x: f32, knee: f32, a: f32) -> f32 {
    if x <= knee {
        x
    } else {
        knee + a - a * a / (a + (x - knee))
    }
}

fn mul3(m: &[[f32; 4]], v: [f32; 3]) -> [f32; 3] {
    [0, 1, 2].map(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

/// Shades one pixel from its code values, without dither: `fs_main` in `grade.wgsl`, which is
/// [`grade`] followed by [`to_monitor`].
///
/// `lut` must be the LUT the params were built with (the shader reads its domain from the
/// params, this mirror from the LUT); it is sampled trilinearly, as the GPU's filtering does.
/// With no `lut`, the LUT step is skipped.
pub fn shade(params: &ShaderParams, codes: [f32; 3], lut: Option<&Lut3d>) -> [f32; 3] {
    to_monitor(grade(params, codes, lut), params.0[idx::OUTPUT][3] > 0.5)
}

/// Steps 2–5 of `grade.wgsl` (`grade_codes`): code values to the output signal, before the
/// monitor conversion and dither. Compositing grades each source with this, its params built
/// by [`crate::source_params`]. `lut` as for [`shade`].
pub fn grade(params: &ShaderParams, codes: [f32; 3], lut: Option<&Lut3d>) -> [f32; 3] {
    let p = &params.0;
    let lv = p[idx::LEVELS];
    let ypbpr = [
        (codes[0] - lv[0]) / lv[1],
        (codes[1] - lv[2]) / lv[3],
        (codes[2] - lv[2]) / lv[3],
    ];
    let rgb = mul3(&p[idx::YUV..idx::YUV + 3], ypbpr);
    let (k, k2) = (p[idx::IN_TF], p[idx::IN_TF + 1]);
    let lin = rgb.map(|v| tf_decode(v, k, k2));
    let mut w = mul3(&p[idx::IN..idx::IN + 3], lin);

    let look = p[idx::LOOK];
    if look[0] != 1.0 {
        w = w.map(|v| v.signum() * look[1] * (v.abs() / look[1]).powf(look[0]));
    }
    if look[2] != 1.0 {
        let y = w[0] * 0.2627 + w[1] * 0.6780 + w[2] * 0.0593;
        w = w.map(|v| y + (v - y) * look[2]);
    }

    let [knee, a, _, _] = p[idx::SHOULDER];
    let display = mul3(&p[idx::OUT..idx::OUT + 3], w).map(|v| {
        let v = v.max(0.0);
        let v = if knee > 0.0 { roll_off(v, knee, a) } else { v };
        v.min(1.0)
    });
    let out_k = [p[idx::OUTPUT][0], 0.0, 0.0, 0.0];
    let mut out = display.map(|v| tf_encode(v, out_k, [0.0; 4]));
    let mode = p[idx::OUTPUT][1];
    if mode > 0.5 {
        let lut_in = if mode > 1.5 {
            let (k, k2) = (p[idx::LOG_TF], p[idx::LOG_TF + 1]);
            mul3(&p[idx::LOG..idx::LOG + 3], w).map(|v| tf_encode(v, k, k2))
        } else {
            out
        };
        if let Some(lut) = lut {
            let s = lut
                .apply(lut_in.map(f64::from), Interpolation::Trilinear)
                .map(|v| v as f32);
            let t = look[3];
            out = [0, 1, 2].map(|i| out[i] + (s[i] - out[i]) * t);
        }
    }
    out
}

/// Step 6 of `grade.wgsl` (`to_monitor`): on an sRGB desktop monitor, the light a BT.1886
/// (gamma 2.4) display would show, re-encoded with the sRGB curve; otherwise `signal` as it is.
pub fn to_monitor(signal: [f32; 3], srgb_display: bool) -> [f32; 3] {
    if srgb_display {
        let srgb = [2.0, 0.0, 0.0, 0.0];
        signal.map(|v| tf_encode(v.clamp(0.0, 1.0).powf(2.4), srgb, [0.0; 4]))
    } else {
        signal
    }
}

/// The dither noise `grade.wgsl` adds at the pixel whose center is `(x, y)`, before scaling
/// by the amplitude: in [−1, 1), triangular around 0. GPUs compute `sin` with less precision,
/// so this matches them in distribution, not value.
pub fn dither_noise(x: f32, y: f32) -> f32 {
    let hash = |x: f32, y: f32| {
        // The shader's 43758.5453, spelled as the f32 it becomes.
        let s = (x * 12.9898 + y * 78.233).sin() * 43_758.547;
        s - s.floor()
    };
    hash(x, y) + hash(y + 0.37, x + 0.71) - 1.0
}

/// The center of `pixel`, as `@builtin(position)` gives it.
fn center(pixel: (u32, u32)) -> [f32; 2] {
    [pixel.0 as f32 + 0.5, pixel.1 as f32 + 0.5]
}

/// `in_rect` in `composite.wgsl`.
fn in_rect(r: [f32; 4], pos: [f32; 2]) -> bool {
    pos[0] >= r[0] && pos[1] >= r[1] && pos[0] < r[2] && pos[1] < r[3]
}

/// The luma and chroma uv a file side reads at `pixel` (`file_side` in `composite.wgsl`),
/// or `None` outside its fit, where the side shows its matte. `source` is the side's params.
pub fn source_uv(
    params: &CompositeParams,
    side: usize,
    source: &ShaderParams,
    pixel: (u32, u32),
) -> Option<([f32; 2], [f32; 2])> {
    let (r, pos) = (params.rect(side), center(pixel));
    if !in_rect(r, pos) {
        return None;
    }
    let q = [
        (pos[0] - r[0]) / (r[2] - r[0]),
        (pos[1] - r[1]) / (r[3] - r[1]),
    ];
    let (u0, u1) = (source.0[idx::UV0], source.0[idx::UV1]);
    let uv = [
        u0[0] * q[0] + u0[1] * q[1] + u0[2],
        u1[0] * q[0] + u1[1] * q[1] + u1[2],
    ];
    let held = |uv: [f32; 2], b: [f32; 4]| [uv[0].clamp(b[0], b[2]), uv[1].clamp(b[1], b[3])];
    Some((
        held(uv, source.0[idx::LUMA_BOX]),
        held([uv[0] + u0[3], uv[1] + u1[3]], source.0[idx::CHROMA_BOX]),
    ))
}

/// The crop texel a title side reads at `pixel` (`title_side`), or `None` outside the crop,
/// where it is transparent black.
pub fn title_texel(params: &CompositeParams, side: usize, pixel: (u32, u32)) -> Option<(u32, u32)> {
    let (r, pos) = (params.rect(side), center(pixel));
    in_rect(r, pos).then_some(((pos[0] - r[0]) as u32, (pos[1] - r[1]) as u32))
}

/// What a side reads, for [`side`].
#[derive(Clone, Copy)]
pub enum SideSample<'a> {
    /// A file: its params, its LUT (as for [`shade`]), and its code values at a luma and a
    /// chroma uv, as its planes would be sampled there.
    File {
        source: &'a ShaderParams,
        lut: Option<&'a Lut3d>,
        codes: &'a dyn Fn([f32; 2], [f32; 2]) -> [f32; 3],
    },
    /// A title: its crop's RGBA16 texel at `(x, y)`.
    Title(&'a dyn Fn(u32, u32) -> [u16; 4]),
    /// A solid color or nothing: the params hold everything.
    Params,
}

impl std::fmt::Debug for SideSample<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SideSample::File { .. } => "SideSample::File",
            SideSample::Title(_) => "SideSample::Title",
            SideSample::Params => "SideSample::Params",
        })
    }
}

/// `side_a` / `side_b` in `composite.wgsl`: side `side`'s premultiplied color at `pixel`,
/// before its factor.
///
/// A file's graded signal is limited to 0–1 (`grade_source`), which is what a UNORM target
/// keeps of [`shade`]'s value on the direct path: a creative LUT may leave that range, and
/// blending starts from the picture the clip shows on its own. NaN counts as 0 here, as
/// Direct3D saturates it.
///
/// # Panics
///
/// If a file or title side gets no [`SideSample`] of its kind.
pub fn side(
    params: &CompositeParams,
    side: usize,
    pixel: (u32, u32),
    sample: SideSample,
) -> [f32; 4] {
    match (params.kinds[side], sample) {
        (FILE, SideSample::File { source, lut, codes }) => {
            match source_uv(params, side, source, pixel) {
                Some((luma, chroma)) => {
                    let [r, g, b] = grade(source, codes(luma, chroma), lut).map(unit);
                    [r, g, b, 1.0]
                }
                None => params.color(side),
            }
        }
        (TITLE, SideSample::Title(texel)) => match title_texel(params, side, pixel) {
            Some((x, y)) => texel(x, y).map(|v| f32::from(v) / 65535.0),
            None => [0.0; 4],
        },
        (SOLID, _) => params.color(side),
        (NOTHING, _) => [0.0; 4],
        (kind, _) => panic!("side {side} of kind {kind} needs its sample"),
    }
}

/// `group_color` in `composite.wgsl`: the group's premultiplied `L` from its sides' colors
/// ([`side`]). A side or dip with factor 0 is left out, as the shader never evaluates it.
pub fn group(params: &CompositeParams, a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let [fa, fb, fd, _] = params.factors;
    let mut l = [0.0; 4];
    if fa != 0.0 {
        l = a.map(|v| fa * v);
    }
    if fb != 0.0 {
        l = [0, 1, 2, 3].map(|i| l[i] + fb * b[i]);
    }
    if fd != 0.0 {
        let dip = [params.dip[0], params.dip[1], params.dip[2], 1.0];
        l = [0, 1, 2, 3].map(|i| l[i] + fd * dip[i]);
    }
    l
}

/// The accumulation blend, premultiplied over: `L + (1 − L.a)·D`.
pub fn over(l: [f32; 4], d: [f32; 4]) -> [f32; 4] {
    [0, 1, 2, 3].map(|i| l[i] + (1.0 - l[3]) * d[i])
}

/// `v` as the `R16G16B16A16_FLOAT` accumulator stores it: the nearest IEEE binary16 value,
/// ties to even, infinite beyond its range.
pub fn half(v: f32) -> f32 {
    if !v.is_finite() || v == 0.0 {
        return v;
    }
    let a = v.abs();
    // Halfway between the largest half (65504) and the next step rounds up to infinity.
    if a >= 65520.0 {
        return f32::INFINITY.copysign(v);
    }
    // binary16 keeps 10 fraction bits down to 2^-14, then a fixed step of 2^-24.
    let exponent = (a.to_bits() >> 23) as i32 - 127;
    let step = f32::powi(2.0, exponent.max(-14) - 10);
    ((a / step).round_ties_even() * step).copysign(v)
}

/// `finished` in `composite.wgsl` without dither: the blended signal for the target.
pub fn finish(params: &CompositeParams, signal: [f32; 3]) -> [f32; 3] {
    to_monitor(signal, params.finish[0] > 0.5)
}

/// `rgb16` in `convert.wgsl` for one channel: the 16-bit code of a texel value. For a
/// 16-bit unorm texture, whose values are `code / 65535`, this is the code again.
pub fn texel_code(v: f32) -> u16 {
    (v * 65535.0 + 0.5).floor().clamp(0.0, 65535.0) as u16
}

/// The 16-bit R′G′B′ codes at `(x, y)` of `rgba` (RGBA rows of the picture's width), with
/// the coordinates clamped to the picture.
fn rgb16(params: &ConvertParams, rgba: &[u16], x: i64, y: i64) -> [u32; 3] {
    let (w, h) = params.luma_size();
    let x = x.clamp(0, i64::from(w) - 1) as usize;
    let y = y.clamp(0, i64::from(h) - 1) as usize;
    let i = (y * w as usize + x) * 4;
    [rgba[i], rgba[i + 1], rgba[i + 2]].map(u32::from)
}

/// `fixed_code` in `convert.wgsl`, with its wrapping 32-bit arithmetic: inputs `x` split at
/// bit `n` in the low line.
pub(crate) fn fixed_code(x: [u32; 3], n: u32, f: &Fixed) -> i32 {
    let (hi, lo) = (f.hi, f.lo);
    let dot = |v: [u32; 3]| {
        lo[0]
            .wrapping_mul(v[0])
            .wrapping_add(lo[1].wrapping_mul(v[1]))
            .wrapping_add(lo[2].wrapping_mul(v[2]))
    };
    let low_q = dot(x.map(|v| v >> n));
    let low_r = dot(x.map(|v| v & ((1 << n) - 1)));
    let low = low_q.wrapping_add(low_r >> n) >> (lo[3] - n);
    let t = hi[0]
        .wrapping_mul(x[0] as i32)
        .wrapping_add(hi[1].wrapping_mul(x[1] as i32))
        .wrapping_add(hi[2].wrapping_mul(x[2] as i32))
        .wrapping_add(hi[3])
        .wrapping_add(low as i32);
    t >> f.shift
}

fn check_picture(params: &ConvertParams, rgba: &[u16]) {
    let (w, h) = params.luma_size();
    assert!(
        rgba.len() >= w as usize * h as usize * 4,
        "a {w}x{h} picture needs {} values, got {}",
        w as usize * h as usize * 4,
        rgba.len()
    );
}

/// `fs_luma` at pixel `(x, y)`: the Y′ code, from `rgba`, 16-bit RGBA rows as the export
/// renderer reads them back (`width × height × 4` values).
///
/// # Panics
///
/// If `rgba` is shorter than the picture.
pub fn convert_luma(params: &ConvertParams, rgba: &[u16], x: u32, y: u32) -> u16 {
    check_picture(params, rgba);
    let code = fixed_code(
        rgb16(params, rgba, i64::from(x), i64::from(y)),
        0,
        &params.luma(),
    );
    code.clamp(params.limits[0], params.limits[1]) as u16
}

/// `fs_chroma` at chroma sample `(i, j)`: the `[Cb, Cr]` codes.
///
/// # Panics
///
/// If `rgba` is shorter than the picture.
pub fn convert_chroma(params: &ConvertParams, rgba: &[u16], i: u32, j: u32) -> [u16; 2] {
    check_picture(params, rgba);
    let (x, y) = (2 * i64::from(i), 2 * i64::from(j));
    let row = |y: i64| {
        let [a, b, c] = [x - 1, x, x + 1].map(|x| rgb16(params, rgba, x, y));
        [0, 1, 2].map(|k| a[k] + 2 * b[k] + c[k])
    };
    let rows = [row(y - 1), row(y), row(y + 1), row(y + 2)];
    let sum = [0, 1, 2].map(|k| rows[0][k] + 3 * rows[1][k] + 3 * rows[2][k] + rows[3][k]);
    let [lo, hi] = [params.limits[2], params.limits[3]];
    [params.cb(), params.cr()].map(|f| fixed_code(sum, SUM_BITS, &f).clamp(lo, hi) as u16)
}

/// Both passes over the whole picture.
///
/// # Panics
///
/// If `rgba` is shorter than the picture.
pub fn convert_420(params: &ConvertParams, rgba: &[u16]) -> Yuv420 {
    check_picture(params, rgba);
    let (w, h) = params.luma_size();
    let (cw, ch) = params.chroma_size();
    let y = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .map(|(x, y)| convert_luma(params, rgba, x, y))
        .collect();
    let cbcr = (0..ch)
        .flat_map(|j| (0..cw).map(move |i| (i, j)))
        .flat_map(|(i, j)| convert_chroma(params, rgba, i, j))
        .collect();
    Yuv420 {
        width: w,
        height: h,
        y,
        cbcr,
    }
}

/// The exact conversion of one pixel in `f64`: unrounded `[Y′, Cb, Cr]` codes of 16-bit
/// R′G′B′ codes, through `fc-color`'s equations.
pub fn reference_codes(rgb: [u16; 3], format: &YuvFormat) -> [f64; 3] {
    fc_color::yuv::rgb_to_yuv_codes(rgb.map(|v| f64::from(v) / 65535.0), format)
}

/// The exact, unrounded `[Cb, Cr]` of chroma sample `(i, j)` in `f64`: each pixel's chroma
/// through [`reference_codes`], filtered with weights `[1 2 1] / 4` across columns
/// `2i − 1 ..= 2i + 1` and `[1 3 3 1] / 8` down rows `2j − 1 ..= 2j + 2`, with coordinates
/// clamped to the `width × height` picture.
pub fn reference_chroma(
    rgba: &[u16],
    width: u32,
    height: u32,
    format: &YuvFormat,
    i: u32,
    j: u32,
) -> [f64; 2] {
    let mut sum = [0.0; 2];
    for (dy, wy) in [(-1i64, 1.0), (0, 3.0), (1, 3.0), (2, 1.0)] {
        for (dx, wx) in [(-1i64, 1.0), (0, 2.0), (1, 1.0)] {
            let x = (2 * i64::from(i) + dx).clamp(0, i64::from(width) - 1) as usize;
            let y = (2 * i64::from(j) + dy).clamp(0, i64::from(height) - 1) as usize;
            let k = (y * width as usize + x) * 4;
            let c = reference_codes([rgba[k], rgba[k + 1], rgba[k + 2]], format);
            sum[0] += wx * wy * c[1];
            sum[1] += wx * wy * c[2];
        }
    }
    sum.map(|s| s / f64::from(CHROMA_WEIGHTS))
}

/// The rounded output bounds for in-gamut RGB: luma min and max, chroma min and max.
fn output_bounds(format: &YuvFormat) -> [f64; 4] {
    let l = format.range.levels(format.depth);
    match format.range {
        fc_color::Range::Limited => [
            l.luma_zero,
            l.luma_zero + l.luma_span,
            l.chroma_zero - l.chroma_span / 2.0,
            l.chroma_zero + l.chroma_span / 2.0,
        ],
        fc_color::Range::Full => {
            let max = format.depth.max_code();
            // Round the exact lower endpoint before any f64 error at the half-code tie.
            [0.0, max, (l.chroma_zero - l.chroma_span / 2.0).round(), max]
        }
    }
}

/// The exact conversion of a `width × height` picture of 16-bit RGBA rows: [`reference_codes`]
/// and [`reference_chroma`] rounded to nearest (halves up) and clamped to the legal range.
///
/// # Panics
///
/// If `rgba` is shorter than the picture.
pub fn reference_420(rgba: &[u16], width: u32, height: u32, format: &YuvFormat) -> Yuv420 {
    assert!(rgba.len() >= width as usize * height as usize * 4);
    let [y_min, y_max, c_min, c_max] = output_bounds(format);
    let (pixels, _) = rgba.as_chunks::<4>();
    let y = pixels
        .iter()
        .take(width as usize * height as usize)
        .map(|p| {
            let c = reference_codes([p[0], p[1], p[2]], format)[0];
            (c + 0.5).floor().clamp(y_min, y_max) as u16
        })
        .collect();
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let cbcr = (0..ch)
        .flat_map(|j| (0..cw).map(move |i| (i, j)))
        .flat_map(|(i, j)| {
            reference_chroma(rgba, width, height, format, i, j)
                .map(|c| (c + 0.5).floor().clamp(c_min, c_max) as u16)
        })
        .collect();
    Yuv420 {
        width,
        height,
        y,
        cbcr,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fc_color::pipeline::{
        apply_exposure, apply_look, apply_white_balance, decode_yuv, linearize, output_transform,
        to_working,
    };
    use fc_color::transfer::{AppleLog, Bt1886, LogLinearToe};
    use fc_color::{
        BitDepth, InputProfile, Look, OutputTransform, ProfileRegistry, Range, TransferCurve,
        YuvMatrix, rgb_to_rgb_matrix,
    };

    use super::*;
    use crate::{
        ColorSetup, GradeSettings, LutInput, LutSetup, OutputEncoding, PlaneSetup, UvTransform,
        build_params, white_balance_gains,
    };

    fn profile(id: &str) -> InputProfile {
        ProfileRegistry::with_builtins()
            .get(id)
            .expect("built-in profile")
            .clone()
    }

    fn setup(profile: &InputProfile) -> ColorSetup {
        ColorSetup::from_profile(
            profile,
            Some(YuvMatrix::Bt2020Ncl),
            Some(Range::Limited),
            BitDepth::TEN,
        )
    }

    fn planes() -> PlaneSetup {
        PlaneSetup::for_layout(&fc_media::PixelLayout {
            format: "p010le".into(),
            bit_depth: 10,
            chroma: fc_media::ChromaSubsampling::Cs420,
            planar: true,
            alpha: false,
        })
        .unwrap()
    }

    /// The `fc-color` reference for the same grade, through the neutral Rec.709 view.
    fn reference(color: &ColorSetup, grade: &GradeSettings, codes: [f64; 3]) -> [f64; 3] {
        let output = OutputTransform::rec709_view(&color.transfer);
        reference_to(color, grade, codes, &output)
    }

    fn reference_to(
        color: &ColorSetup,
        grade: &GradeSettings,
        codes: [f64; 3],
        output: &OutputTransform,
    ) -> [f64; 3] {
        let m = rgb_to_rgb_matrix(&color.space, &fc_color::WORKING_SPACE).unwrap();
        let w = to_working(
            linearize(decode_yuv(codes, &color.yuv), &color.transfer),
            &m,
        );
        let w = apply_exposure(w, grade.exposure_stops);
        let w = apply_white_balance(w, white_balance_gains(grade.temperature, grade.tint));
        let w = apply_look(w, &grade.look);
        output_transform(w, output)
    }

    fn params(color: &ColorSetup, grade: &GradeSettings, output: OutputEncoding) -> ShaderParams {
        build_params(
            &planes(),
            color,
            grade,
            output,
            UvTransform::new(0, (1.0, 1.0)),
            (1920, 1080),
            None,
        )
        .unwrap()
    }

    /// Sony S-Log3 in the log-with-linear-toe family (see fc-color's transfer tests).
    fn s_log3() -> TransferCurve {
        TransferCurve::LogLinearToe(LogLinearToe {
            cut: 0.011_25,
            a: 1.0,
            b: 0.01,
            c: 261.5 / 1023.0,
            d: (420.0 - 261.5 * 0.19f64.log10()) / 1023.0,
            e: (171.210_294_692_9 - 95.0) / 0.011_25 / 1023.0,
            f: 95.0 / 1023.0,
        })
    }

    /// Every curve family the shader implements.
    fn all_curves() -> Vec<TransferCurve> {
        vec![
            TransferCurve::Linear,
            TransferCurve::Rec709,
            TransferCurve::Srgb,
            TransferCurve::Bt1886(Bt1886 {
                gamma: 2.4,
                black: 0.001,
            }),
            TransferCurve::AppleLog(AppleLog::PUBLISHED),
            s_log3(),
        ]
    }

    fn sweep(lo: f64, hi: f64, n: usize) -> impl Iterator<Item = f64> {
        (0..=n).map(move |i| lo + (hi - lo) * i as f64 / n as f64)
    }

    #[test]
    fn every_curve_kind_matches_fc_color_both_ways() {
        for curve in all_curves() {
            let (k, k2) = crate::params::curve(&curve).unwrap();
            // Below 0, across every breakpoint and above 1.
            for v in sweep(-0.2, 1.2, 7_001) {
                let want = curve.to_linear(v);
                let got = f64::from(tf_decode(v as f32, k, k2));
                let tol = 1e-4 * want.abs().max(1.0);
                assert!(
                    (got - want).abs() <= tol,
                    "{curve:?} decode {v}: {got} vs {want}"
                );
            }
            let peak = curve.to_linear(1.0).max(1.0);
            for l in sweep(-0.1, 2.0 * peak, 7_001) {
                let want = curve.from_linear(l);
                let got = f64::from(tf_encode(l as f32, k, k2));
                assert!(
                    (got - want).abs() <= 1e-4,
                    "{curve:?} encode {l}: {got} vs {want}"
                );
            }
        }
        let table = fc_color::transfer::TransferTable {
            values: vec![0.0, 1.0],
        };
        assert!(crate::params::curve(&TransferCurve::Table(table)).is_err());
    }

    #[test]
    fn every_curve_space_and_output_matches_the_reference() {
        let dci_white_p3 = fc_color::RgbSpace {
            primaries: fc_color::Primaries::P3,
            white: fc_color::Chromaticity::new(0.314, 0.351),
        };
        let spaces = [
            fc_color::RgbSpace::REC709,
            fc_color::RgbSpace::REC2020,
            dci_white_p3,
        ];
        let grade = GradeSettings {
            exposure_stops: -0.4,
            temperature: 0.3,
            tint: 0.1,
            look: Look {
                contrast: 1.2,
                pivot: 0.18,
                saturation: 0.8,
            },
            ..Default::default()
        };
        let outputs = [
            (OutputEncoding::Rec709, TransferCurve::Rec709),
            (OutputEncoding::Srgb, TransferCurve::Srgb),
            (OutputEncoding::Linear, TransferCurve::Linear),
        ];
        for transfer in all_curves() {
            for space in spaces {
                let color = ColorSetup {
                    space,
                    transfer: transfer.clone(),
                    ..setup(&profile("apple-log"))
                };
                for (encoding, curve) in &outputs {
                    let p = params(&color, &grade, *encoding);
                    let output = OutputTransform {
                        encoding: curve.clone(),
                        ..OutputTransform::rec709_view(&transfer)
                    };
                    for codes in codes_grid() {
                        assert_close(
                            shade(&p, codes.map(|c| c as f32), None),
                            reference_to(&color, &grade, codes, &output),
                            3e-4,
                            &format!("{transfer:?} {space:?} {encoding:?} {codes:?}"),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn srgb_display_viewer_matches_the_reference_after_the_lut() {
        let color = setup(&profile("apple-log"));
        let lut = Arc::new(Lut3d::from_fn(9, |[r, g, b]| [g, b * b, r]).unwrap());
        for lut in [None, Some(lut)] {
            let grade = GradeSettings {
                lut: lut.as_ref().map(|lut| LutSetup {
                    lut: lut.clone(),
                    strength: 0.6,
                    input: LutInput::Display,
                }),
                ..Default::default()
            };
            let delivery = params(&color, &grade, OutputEncoding::Rec709);
            let viewer = params(&color, &grade, OutputEncoding::Rec709OnSrgbDisplay);
            for codes in codes_grid() {
                let c = codes.map(|c| c as f32);
                let signal = shade(&delivery, c, lut.as_deref()).map(f64::from);
                assert_close(
                    shade(&viewer, c, lut.as_deref()),
                    fc_color::pipeline::rec709_to_srgb_display(signal),
                    2e-4,
                    &format!("{codes:?}"),
                );
            }
        }
    }

    #[test]
    fn shoulder_only_for_sources_with_headroom() {
        let log = params(
            &setup(&profile("apple-log")),
            &GradeSettings::default(),
            OutputEncoding::Rec709,
        );
        assert_eq!(
            log.0[idx::SHOULDER][0],
            fc_color::Shoulder::VIEW_KNEE as f32
        );
        // The top of the Apple Log signal is display white, and brighter-than-white
        // highlights stay below it instead of clipping.
        let white = shade(&log, [940.0, 512.0, 512.0], None);
        assert!(white.iter().all(|v| (v - 1.0).abs() < 1e-4), "{white:?}");
        let bright = shade(&log, [880.0, 512.0, 512.0], None);
        assert!(bright.iter().all(|v| *v > 0.95 && *v < 0.999), "{bright:?}");

        let rec709 = params(
            &setup(&profile("rec709")),
            &GradeSettings::default(),
            OutputEncoding::Rec709,
        );
        assert_eq!(rec709.0[idx::SHOULDER], [0.0; 4]);
    }

    #[test]
    fn display_lut_reads_the_neutral_view_with_per_channel_domain() {
        let color = setup(&profile("apple-log"));
        let f = |[r, g, b]: [f64; 3]| [g * g, 0.2 + 0.5 * b, 1.0 - r];
        let lattice = Lut3d::from_fn(17, f).unwrap();
        let domain = fc_color::lut::Domain {
            min: [0.0, -0.25, 0.1],
            max: [1.0, 1.25, 0.9],
        };
        let lut = Arc::new(Lut3d::new(17, lattice.table().to_vec(), domain, None).unwrap());
        for strength in [1.0, 0.25] {
            let grade = GradeSettings {
                lut: Some(LutSetup {
                    lut: lut.clone(),
                    strength,
                    input: LutInput::Display,
                }),
                ..Default::default()
            };
            let p = params(&color, &grade, OutputEncoding::Rec709);
            assert_eq!(p.0[idx::LUT_MIN], [0.0, -0.25, 0.1, 0.0]);
            assert_eq!(p.0[idx::LUT_MAX], [1.0, 1.25, 0.9, 0.0]);
            for codes in codes_grid() {
                let neutral = reference(&color, &GradeSettings::default(), codes);
                let looked = lut.apply(neutral, Interpolation::Trilinear);
                let want = fc_color::lut::mix(neutral, looked, strength);
                assert_close(
                    shade(&p, codes.map(|c| c as f32), Some(&lut)),
                    want,
                    5e-4,
                    &format!("strength {strength} {codes:?}"),
                );
            }
        }
    }

    #[test]
    fn log_lut_reads_the_source_signal_for_every_curve() {
        let lut = Arc::new(Lut3d::identity(33).unwrap());
        let grade = GradeSettings {
            lut: Some(LutSetup {
                lut: lut.clone(),
                strength: 1.0,
                input: LutInput::SourceLog,
            }),
            ..Default::default()
        };
        for transfer in all_curves() {
            let color = ColorSetup {
                transfer: transfer.clone(),
                space: fc_color::RgbSpace::P3_D65,
                ..setup(&profile("apple-log"))
            };
            let p = params(&color, &grade, OutputEncoding::Rec709);
            for codes in [
                [200.0, 512.0, 512.0],
                [492.0, 470.0, 560.0],
                [800.0, 600.0, 450.0],
            ] {
                // With a neutral grade the re-encoded signal is the decoded R'G'B' again.
                let original = decode_yuv(codes, &color.yuv).map(|v| v.clamp(0.0, 1.0));
                assert_close(
                    shade(&p, codes.map(|c| c as f32), Some(&lut)),
                    original,
                    2e-3,
                    &format!("{transfer:?} {codes:?}"),
                );
            }
        }
    }

    #[test]
    fn levels_follow_the_decoded_frame_not_the_tags() {
        // The tags said 10 bits, but the decoder delivered 8-bit planes (or the other way
        // round, such as an 8-bit original with a 10-bit proxy).
        let color = setup(&profile("rec709"));
        let eight = PlaneSetup::for_layout(&fc_media::PixelLayout {
            format: "nv12".into(),
            bit_depth: 8,
            chroma: fc_media::ChromaSubsampling::Cs420,
            planar: true,
            alpha: false,
        })
        .unwrap();
        let p = build_params(
            &eight,
            &color,
            &GradeSettings::default(),
            OutputEncoding::Rec709,
            UvTransform::new(0, (1.0, 1.0)),
            (1920, 1080),
            None,
        )
        .unwrap();
        assert_eq!(p.0[idx::LEVELS], [16.0, 219.0, 128.0, 224.0]);
        let white = shade(&p, [235.0, 128.0, 128.0], None);
        assert!(white.iter().all(|v| (v - 1.0).abs() < 1e-5), "{white:?}");
    }

    #[test]
    fn dither_amplitude_is_one_step_of_the_target() {
        let color = setup(&profile("rec709"));
        let dither = |bits| {
            build_params(
                &planes(),
                &color,
                &GradeSettings::default(),
                OutputEncoding::Rec709,
                UvTransform::new(0, (1.0, 1.0)),
                (1920, 1080),
                bits,
            )
            .unwrap()
            .0[idx::LAYOUT][3]
        };
        assert_eq!(dither(Some(8)), 1.0 / 255.0);
        assert_eq!(dither(Some(10)), 1.0 / 1023.0);
        assert_eq!(dither(Some(16)), 1.0 / 65535.0);
        for off in [None, Some(0), Some(17), Some(255)] {
            assert_eq!(dither(off), 0.0);
        }
    }

    #[test]
    fn non_finite_grade_values_count_as_neutral() {
        let color = setup(&profile("apple-log"));
        let neutral = params(&color, &GradeSettings::default(), OutputEncoding::Rec709);
        let broken = GradeSettings {
            exposure_stops: f64::NAN,
            temperature: f64::INFINITY,
            tint: f64::NEG_INFINITY,
            look: Look {
                contrast: f64::NAN,
                pivot: 0.0,
                saturation: f64::NAN,
            },
            ..Default::default()
        };
        assert_eq!(params(&color, &broken, OutputEncoding::Rec709), neutral);
    }

    fn codes_grid() -> Vec<[f64; 3]> {
        let mut v = Vec::new();
        for y in [64.0, 120.0, 300.0, 492.0, 700.0, 940.0, 1000.0] {
            for cb in [400.0, 512.0, 640.0] {
                for cr in [380.0, 512.0, 700.0] {
                    v.push([y, cb, cr]);
                }
            }
        }
        v
    }

    fn assert_close(a: [f32; 3], b: [f64; 3], tol: f64, ctx: &str) {
        for i in 0..3 {
            assert!((a[i] as f64 - b[i]).abs() <= tol, "{ctx}: {a:?} vs {b:?}");
        }
    }

    #[test]
    fn matches_reference_for_builtin_profiles() {
        let grades = [
            GradeSettings::default(),
            GradeSettings {
                exposure_stops: 0.7,
                temperature: 0.4,
                tint: -0.2,
                ..Default::default()
            },
            GradeSettings {
                exposure_stops: -0.5,
                look: Look {
                    contrast: 1.3,
                    pivot: 0.18,
                    saturation: 1.4,
                },
                ..Default::default()
            },
        ];
        for id in ["apple-log", "rec709"] {
            let color = setup(&profile(id));
            for (gi, grade) in grades.iter().enumerate() {
                let params = build_params(
                    &planes(),
                    &color,
                    grade,
                    OutputEncoding::Rec709,
                    UvTransform::new(0, (1.0, 1.0)),
                    (1920, 1080),
                    None,
                )
                .unwrap();
                for codes in codes_grid() {
                    let gpu = shade(&params, codes.map(|c| c as f32), None);
                    assert_close(
                        gpu,
                        reference(&color, grade, codes),
                        3e-4,
                        &format!("{id} grade {gi} {codes:?}"),
                    );
                }
            }
        }
    }

    #[test]
    fn log_lut_reads_re_encoded_source_signal() {
        let profile = profile("apple-log");
        let color = setup(&profile);
        // A LUT that returns its input lets us read back what the LUT saw.
        let lut = Arc::new(Lut3d::identity(33).unwrap());
        let grade = GradeSettings {
            lut: Some(LutSetup {
                lut: lut.clone(),
                strength: 1.0,
                input: LutInput::SourceLog,
            }),
            ..Default::default()
        };
        let params = build_params(
            &planes(),
            &color,
            &grade,
            OutputEncoding::Rec709,
            UvTransform::new(0, (1.0, 1.0)),
            (1920, 1080),
            None,
        )
        .unwrap();
        // Neutral grade: the LUT sees the original normalized log signal (R'G'B').
        for codes in [
            [492.0, 512.0, 512.0],
            [300.0, 480.0, 560.0],
            [800.0, 512.0, 512.0],
        ] {
            let seen = shade(&params, codes.map(|c| c as f32), Some(&lut));
            let original = decode_yuv(codes, &color.yuv);
            assert_close(
                seen,
                original.map(|v| v.clamp(0.0, 1.0)),
                2e-3,
                &format!("{codes:?}"),
            );
        }
        // Strength 0.5 mixes halfway with the neutral view.
        let half = GradeSettings {
            lut: Some(LutSetup {
                lut: lut.clone(),
                strength: 0.5,
                input: LutInput::SourceLog,
            }),
            ..Default::default()
        };
        let p_half = build_params(
            &planes(),
            &color,
            &half,
            OutputEncoding::Rec709,
            UvTransform::new(0, (1.0, 1.0)),
            (1920, 1080),
            None,
        )
        .unwrap();
        let codes = [492.0f32, 512.0, 512.0];
        let full = shade(&params, codes, Some(&lut));
        let neutral = reference(&color, &GradeSettings::default(), codes.map(f64::from));
        let mixed = shade(&p_half, codes, Some(&lut));
        for i in 0..3 {
            assert!((mixed[i] - (full[i] + neutral[i] as f32) / 2.0).abs() < 1e-3);
        }
    }

    #[test]
    fn eighteen_percent_grey_lands_mid_scale() {
        // Apple Log 18% grey (encoded 0.4883 = code ~492) shows as Rec.709 ~0.409.
        let color = setup(&profile("apple-log"));
        let params = build_params(
            &planes(),
            &color,
            &GradeSettings::default(),
            OutputEncoding::Rec709,
            UvTransform::new(0, (1.0, 1.0)),
            (1920, 1080),
            None,
        )
        .unwrap();
        let code = 64.0 + 0.488_272_458_5 * 876.0;
        let out = shade(&params, [code as f32, 512.0, 512.0], None);
        let expected = fc_color::transfer::rec709_oetf(0.18) as f32;
        for v in out {
            assert!((v - expected).abs() < 5e-4, "{out:?} vs {expected}");
        }
    }
}
