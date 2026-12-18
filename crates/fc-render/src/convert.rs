//! Parameters of the export conversion ([`crate::CONVERT_WGSL`]): the finished picture
//! (full-range Rec.709 R′G′B′ in a 16-bit texture, no dither) to Y′CbCr 4:2:0 code values
//! for encoders that take P010 (or NV12).
//!
//! # What the passes compute
//!
//! Every texel is first read as its 16-bit code `x` (`round(v · 65535)`), exactly the value
//! the CPU export path hands to swscale. A float source (the compositing accumulator) is
//! quantized to the same grid; values outside `[0, 1]` clamp. Then, with the matrix and
//! range of a [`YuvFormat`] (BT.709 limited range for delivery):
//!
//! - **Luma** (`fs_luma`, one per pixel, not filtered):
//!   `Y = round(zero + span · (Kr·R + Kg·G + Kb·B) / 65535)`, 64 + 876·Y′ at 10 bits.
//! - **Chroma** (`fs_chroma`, one per 2×2 pixels): the filtered sums
//!   `X = Σ w_ij · x_ij` with `w = [1 2 1]ᵀ ⊗ [1 3 3 1]`, which add up to 32, then
//!   `Cb = round(512 + 896 · Pb(X / 32) / 65535)` at 10 bits, Cr likewise. Chroma sample
//!   `(i, j)` sits on luma column `2i` (left-sited, MPEG-2 style, as H.264 and HEVC assume)
//!   and halfway between luma rows `2j` and `2j + 1`. Pixels beyond the picture repeat its
//!   edge, so odd sizes work: the chroma planes are `ceil(width / 2) × ceil(height / 2)`.
//! - **Rounding:** to nearest, halves up, then clamped to the legal range (10-bit limited:
//!   Y′ 64–940, Cb/Cr 64–960). At full range the lowest chroma from in-gamut RGB is
//!   exactly ½, so the first reachable chroma code is 1. No dither: the input is already
//!   quantized to 16 bits, and its rounding error (1/65535) is 1/64 of a 10-bit step, so
//!   there is no banding for dither to hide. No gain correction either: the scale is exact
//!   (see below), where swscale needed the CPU path's 65280/65535 pre-scale.
//!
//! # Why this filter
//!
//! The CPU path (`fc-ffmpeg`'s writer) converts with `SWS_BILINEAR | SWS_FULL_CHR_H_INP |
//! SWS_ACCURATE_RND` and destination chroma positions 0 (horizontal) and 128 (vertical, in
//! 1/256 luma sample). It computes chroma for every pixel, then downscales 2:1 with
//! swscale's bilinear filter, a triangle of half-width two source pixels centered on the
//! chroma position: weights `1 − |d| / 2` at distances `d`. On even columns that is
//! `[1 2 1] / 4`; halfway between rows it is `[1 3 3 1] / 8`. swscale moves taps beyond the
//! edge onto the edge pixel, which is what repeating the edge does. So for even sizes this
//! is the same filter at the same positions.
//!
//! What differs is precision. swscale rounds to 15- and 16-bit intermediates at several
//! steps; this conversion is exact (below). Measured against the CPU path (gain pass plus
//! swscale with the writer's settings) on noise, gradients, colour bars and 1080p iPhone
//! frames with and without contrast: never more than one code apart; luma equal for 99.6 %
//! of samples, Cb for 98.8–99.5 %, Cr for 96.5–98.7 %, bars equal everywhere. Every
//! difference is swscale's rounding (swscale's Cr runs about 0.03 code low on average).
//! Matching it bit for bit would mean copying those intermediates, so this matches the
//! exact conversion instead.
//!
//! For an odd dimension swscale scales `n` luma samples onto `ceil(n / 2)` chroma samples.
//! Its spacing is slightly less than two pixels and drifts by up to a pixel across the
//! picture. Here the spacing stays exactly two. To compare odd sizes against swscale,
//! repeat the last column or row to an even size before converting. Without that padding
//! the one-code comparison does not hold, especially at saturated edges.
//!
//! # Fixed-point arithmetic
//!
//! The shader works in 32-bit integers only, so every GPU produces the codes that
//! [`crate::cpu::convert_luma`] and [`crate::cpu::convert_chroma`] compute: float
//! arithmetic would differ between GPUs (fused multiply-adds, reassociation) and flip
//! roundings that land near a half.
//!
//! Each output is `floor((Σ a_k·x_k + bias) / 2^S)` with `a_k = round(α_k·2^S)`, `α_k` the
//! exact coefficient per input unit and `bias = (offset + ½)·2^S`. The coefficients are
//! rounded so that they keep their exact sum, which keeps greys exact and neutral. A 32-bit
//! product would leave only about 15 bits for a coefficient, so each is split into two
//! limbs, `a_k = hi_k·2^m + lo_k` with `0 ≤ lo_k < 2^m`, and the shader computes
//!
//! ```text
//! floor((Σ hi_k·x_k + bias / 2^m + floor(Σ lo_k·x_k / 2^m)) / 2^(S − m))
//! ```
//!
//! which equals the single sum exactly (nested floors of powers of two). Chroma inputs are
//! filtered sums up to `32 · 65535`, so the low line also splits them, `x_k = q_k·32 + r_k`,
//! and forms `floor((Σ lo_k·q_k + floor(Σ lo_k·r_k / 32)) / 2^(m − 5))`, again exact.
//! [`ConvertParams::new`] picks the largest `S`, and `m`, for which every product and
//! partial sum of both lines fits its 32-bit type for all inputs. For BT.709 at 10 bits
//! that is `S = 35` for luma and `S = 37` for chroma, and the fixed-point value is within
//! 2·10⁻⁶ of a code of the exact one before rounding (every format and depth: under 0.002).
//! So a code differs from the exact f64 result only where that lies within this distance of
//! a half: in 2 million noise pixels, one luma sample.
//!
//! # Storing
//!
//! A code is written as `code · 2^(16 − bits) / 65535` to a 16-bit unorm target
//! (`code / 255` to an 8-bit one). The target's float-to-unorm conversion multiplies by
//! 65535 and rounds; the product is within 0.01 of `code << (16 − bits)`, so every
//! conforming GPU stores exactly the P010 word ([`ConvertParams::word`]).

use fc_color::{Range, YuvFormat};

/// Largest picture width or height: texel coordinates stay far inside `i32`.
pub const MAX_CONVERT_SIZE: u32 = 1 << 16;

/// The conversion shader's uniform block, laid out exactly like `ConvertParams` in
/// `convert.wgsl` (ten 16-byte rows).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConvertParams {
    /// Picture width and height; chroma width and height.
    pub(crate) size: [u32; 4],
    /// Y′: high limbs for R′, G′, B′; the bias in high-limb units.
    pub(crate) y_hi: [i32; 4],
    /// Y′: low limbs for R′, G′, B′; the low-limb bits `m`.
    pub(crate) y_lo: [u32; 4],
    pub(crate) cb_hi: [i32; 4],
    pub(crate) cb_lo: [u32; 4],
    pub(crate) cr_hi: [i32; 4],
    pub(crate) cr_lo: [u32; 4],
    /// `S − m` for Y′, Cb and Cr.
    pub(crate) shift: [u32; 4],
    /// Reachable output codes: luma min, max; chroma min, max.
    pub(crate) limits: [i32; 4],
    /// Target value per code; the target's largest unorm value (not read by the shader).
    pub(crate) store: [f32; 4],
}

/// Field names and WGSL types of `ConvertParams`, in order, for the layout test.
#[cfg(test)]
const FIELDS: [(&str, &str); 10] = [
    ("size", "vec4<u32>"),
    ("y_hi", "vec4<i32>"),
    ("y_lo", "vec4<u32>"),
    ("cb_hi", "vec4<i32>"),
    ("cb_lo", "vec4<u32>"),
    ("cr_hi", "vec4<i32>"),
    ("cr_lo", "vec4<u32>"),
    ("shift", "vec4<u32>"),
    ("limits", "vec4<i32>"),
    ("store", "vec4<f32>"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvertError {
    /// Width or height is zero.
    EmptyPicture,
    /// Width or height is above [`MAX_CONVERT_SIZE`].
    TooLarge { width: u32, height: u32 },
    /// The format's code levels have no exact 32-bit fixed-point form.
    Unrepresentable,
}

impl std::fmt::Display for ConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConvertError::EmptyPicture => f.write_str("the picture is empty"),
            ConvertError::TooLarge { width, height } => {
                write!(f, "{width}x{height} is too large to convert")
            }
            ConvertError::Unrepresentable => {
                f.write_str("the Y'CbCr format has no exact fixed-point form")
            }
        }
    }
}

impl std::error::Error for ConvertError {}

/// Sum of the chroma filter weights, `[1 2 1] ⊗ [1 3 3 1]`: `2^SUM_BITS`.
pub(crate) const CHROMA_WEIGHTS: u32 = 1 << SUM_BITS;

/// `SUM_BITS` in `convert.wgsl`: the bits chroma's filtered sums have beyond a texel's 16.
pub(crate) const SUM_BITS: u32 = 5;

/// One output channel in two-limb fixed point (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fixed {
    /// High limbs, then the bias in high-limb units.
    pub hi: [i32; 4],
    /// Low limbs, then the low-limb bits `m`.
    pub lo: [u32; 4],
    /// `S − m`.
    pub shift: u32,
}

/// The most precise two-limb form of `floor(Σ alpha_k·x_k + offset + ½)` for inputs
/// `0 ≤ x_k ≤ x_max`, whose low line splits inputs at bit `n`, in which every partial sum
/// the shader forms fits its 32-bit type.
fn fixed_point(alpha: [f64; 3], offset: i64, x_max: u32, n: u32) -> Option<Fixed> {
    let x_max = i128::from(x_max);
    let in_i32 = |v: i128| (i128::from(i32::MIN)..=i128::from(i32::MAX)).contains(&v);
    let in_u32 = |v: i128| (0..=i128::from(u32::MAX)).contains(&v);
    for s in (1..=62u32).rev() {
        let scale = f64::from(s).exp2();
        let mut a = alpha.map(|v| (v * scale).round() as i128);
        // Rounded so that the coefficients keep their exact sum: greys stay exact (luma)
        // and neutral (chroma).
        let sum = (alpha.iter().sum::<f64>() * scale).round() as i128;
        let largest = (0..3)
            .max_by(|&i, &j| alpha[i].abs().total_cmp(&alpha[j].abs()))
            .unwrap_or(0);
        a[largest] += sum - a.iter().sum::<i128>();
        let bias = (2 * i128::from(offset) + 1) << (s - 1);
        'm: for m in n..s.min(32) {
            if s - m > 31 {
                continue;
            }
            let hi = a.map(|v| v >> m);
            let lo = a.map(|v| v & ((1 << m) - 1));
            let bias_hi = bias >> m;
            // The low line, unsigned: Σ lo_k q_k + floor(Σ lo_k r_k / 2^n) is
            // floor(Σ lo_k x_k / 2^n), and Σ lo_k r_k has r_k < 2^n.
            let lo_sum: i128 = lo.iter().sum();
            let full = lo_sum * x_max;
            if !in_u32(full >> n) || !in_u32(lo_sum * x_max.min((1 << n) - 1)) {
                continue;
            }
            let low_max = full >> m;
            // The high line, term by term: every product and every prefix sum.
            let (mut min, mut max) = (0i128, 0i128);
            for h in hi {
                let p = h * x_max;
                if !in_i32(p) {
                    continue 'm;
                }
                min += p.min(0);
                max += p.max(0);
                if !in_i32(min) || !in_i32(max) {
                    continue 'm;
                }
            }
            let (min, max) = (min + bias_hi, max + bias_hi + low_max);
            if !in_i32(bias_hi) || !in_i32(low_max) || !in_i32(min) || !in_i32(max) {
                continue;
            }
            return Some(Fixed {
                hi: [hi[0] as i32, hi[1] as i32, hi[2] as i32, bias_hi as i32],
                lo: [lo[0] as u32, lo[1] as u32, lo[2] as u32, m],
                shift: s - m,
            });
        }
    }
    None
}

impl ConvertParams {
    /// Parameters for converting a `width` × `height` picture to `format`: the matrix, the
    /// range and the code depth. 10 bits makes P010 (16-bit targets, codes in the high
    /// bits), 8 bits NV12 (8-bit targets); 11 to 16 bits use 16-bit targets like P010.
    pub fn new(width: u32, height: u32, format: YuvFormat) -> Result<ConvertParams, ConvertError> {
        if width == 0 || height == 0 {
            return Err(ConvertError::EmptyPicture);
        }
        if width > MAX_CONVERT_SIZE || height > MAX_CONVERT_SIZE {
            return Err(ConvertError::TooLarge { width, height });
        }
        let l = format.range.levels(format.depth);
        let integer = |v: f64| (v.fract() == 0.0).then_some(v as i64);
        let (Some(luma_zero), Some(chroma_zero)) = (integer(l.luma_zero), integer(l.chroma_zero))
        else {
            return Err(ConvertError::Unrepresentable);
        };
        let m = format.matrix.rgb_to_ypbpr_matrix().0;
        let luma = m[0].map(|k| k * l.luma_span / 65535.0);
        let weights = f64::from(CHROMA_WEIGHTS);
        let chroma = |row: [f64; 3]| row.map(|k| k * l.chroma_span / (65535.0 * weights));
        let sum_max = CHROMA_WEIGHTS * 65535;
        let none = || ConvertError::Unrepresentable;
        let y = fixed_point(luma, luma_zero, 65535, 0).ok_or_else(none)?;
        let cb = fixed_point(chroma(m[1]), chroma_zero, sum_max, SUM_BITS).ok_or_else(none)?;
        let cr = fixed_point(chroma(m[2]), chroma_zero, sum_max, SUM_BITS).ok_or_else(none)?;

        let max_code = format.depth.max_code() as i32;
        let limits = match format.range {
            Range::Limited => {
                let half = (l.chroma_span / 2.0) as i32;
                let zero = chroma_zero as i32;
                [
                    luma_zero as i32,
                    (l.luma_zero + l.luma_span) as i32,
                    zero - half,
                    zero + half,
                ]
            }
            // Pb/Pr >= -1/2, even after filtering. The minimum chroma code before
            // rounding is 2^(bits - 1) - (2^bits - 1)/2 = 1/2. Keep that tie rounding
            // up even if the fixed-point coefficients put yellow or cyan just below it.
            Range::Full => [0, max_code, 1, max_code],
        };
        let bits = u32::from(format.depth.bits());
        let target_bits = if bits <= 8 { 8 } else { 16 };
        let target_max = f64::from((1u32 << target_bits) - 1);
        let per_code = f64::from(1u32 << (target_bits - bits)) / target_max;
        Ok(ConvertParams {
            size: [width, height, width.div_ceil(2), height.div_ceil(2)],
            y_hi: y.hi,
            y_lo: y.lo,
            cb_hi: cb.hi,
            cb_lo: cb.lo,
            cr_hi: cr.hi,
            cr_lo: cr.lo,
            shift: [y.shift, cb.shift, cr.shift, 0],
            limits,
            store: [per_code as f32, target_max as f32, 0.0, 0.0],
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `repr(C)` rows of four 4-byte scalars: no padding, every byte initialized.
        unsafe {
            std::slice::from_raw_parts(
                (self as *const Self).cast::<u8>(),
                std::mem::size_of::<Self>(),
            )
        }
    }

    /// Size of the luma target (`fs_luma`): the picture.
    pub fn luma_size(&self) -> (u32, u32) {
        (self.size[0], self.size[1])
    }

    /// Size of the chroma target (`fs_chroma`): `ceil(width / 2) × ceil(height / 2)`.
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.size[2], self.size[3])
    }

    /// Bits per texel channel of both targets: 16 (`R16Unorm`, `Rg16Unorm`) or 8.
    pub fn target_bits(&self) -> u32 {
        if self.store[1] > 255.0 { 16 } else { 8 }
    }

    /// The word a unorm target stores for `code`, mirroring the shader's float output and
    /// the target's conversion (scale and round to nearest): `code << (16 − bits)` for
    /// P010.
    pub fn word(&self, code: u16) -> u16 {
        let v = f32::from(code) * self.store[0];
        (v.clamp(0.0, 1.0) * self.store[1]).round_ties_even() as u16
    }

    pub(crate) fn luma(&self) -> Fixed {
        Fixed {
            hi: self.y_hi,
            lo: self.y_lo,
            shift: self.shift[0],
        }
    }

    pub(crate) fn cb(&self) -> Fixed {
        Fixed {
            hi: self.cb_hi,
            lo: self.cb_lo,
            shift: self.shift[1],
        }
    }

    pub(crate) fn cr(&self) -> Fixed {
        Fixed {
            hi: self.cr_hi,
            lo: self.cr_lo,
            shift: self.shift[2],
        }
    }
}

/// A 4:2:0 picture's code values, as the conversion passes produce them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuv420 {
    pub width: u32,
    pub height: u32,
    /// `width × height` luma codes, rows top to bottom.
    pub y: Vec<u16>,
    /// `ceil(width / 2) × ceil(height / 2)` chroma samples as interleaved (Cb, Cr) codes,
    /// like P010 and NV12.
    pub cbcr: Vec<u16>,
}

impl Yuv420 {
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }

    pub fn luma_at(&self, x: u32, y: u32) -> u16 {
        self.y[(y * self.width + x) as usize]
    }

    /// `[Cb, Cr]` of chroma sample `(i, j)`.
    pub fn chroma_at(&self, i: u32, j: u32) -> [u16; 2] {
        let k = 2 * (j * self.chroma_size().0 + i) as usize;
        [self.cbcr[k], self.cbcr[k + 1]]
    }
}

#[cfg(test)]
mod tests {
    use fc_color::{BitDepth, Range, YuvFormat, YuvMatrix};

    use super::*;
    use crate::cpu::{
        convert_420, convert_chroma, convert_luma, fixed_code, reference_420, reference_chroma,
        reference_codes, texel_code,
    };

    const REC709: YuvFormat = YuvFormat {
        matrix: YuvMatrix::Bt709,
        range: Range::Limited,
        depth: BitDepth::TEN,
    };

    fn params(w: u32, h: u32) -> ConvertParams {
        ConvertParams::new(w, h, REC709).unwrap()
    }

    /// Display R′G′B′ in [0, 1] as the 16-bit codes the renderer writes.
    fn code16(v: f64) -> u16 {
        (v * 65535.0).round() as u16
    }

    /// A `w × h` 16-bit RGBA picture of display R′G′B′.
    fn picture(w: u32, h: u32, f: impl Fn(u32, u32) -> [f64; 3]) -> Vec<u16> {
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                let c = f(x, y).map(code16);
                out.extend_from_slice(&[c[0], c[1], c[2], 65535]);
            }
        }
        out
    }

    /// Deterministic noise.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u16 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 48) as u16
        }

        fn unit(&mut self) -> f64 {
            f64::from(self.next()) / 65535.0
        }
    }

    fn noise(w: u32, h: u32, seed: u64) -> Vec<u16> {
        let mut rng = Rng(seed);
        (0..w as usize * h as usize)
            .flat_map(|_| [rng.next(), rng.next(), rng.next(), 65535])
            .collect()
    }

    /// BT.709 limited-range 10-bit codes for display R′G′B′, as fc-ffmpeg's writer tests
    /// state them (`ycbcr10` there; private to that crate, so repeated here).
    fn ycbcr10(rgb: [f64; 3]) -> [f64; 3] {
        let y = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
        [
            64.0 + 876.0 * y,
            512.0 + 896.0 * (rgb[2] - y) / 1.8556,
            512.0 + 896.0 * (rgb[0] - y) / 1.5748,
        ]
    }

    fn round(v: f64) -> u16 {
        (v + 0.5).floor() as u16
    }

    /// Codes that differ between the mirror and the exact reference, per plane.
    #[derive(Debug, Default)]
    struct Mismatches {
        luma: usize,
        chroma: usize,
        /// Largest distance from a rounding tie of an exact value whose code differs.
        worst_tie_distance: f64,
    }

    /// Converts `rgba` with the mirror and compares every code with the exact reference:
    /// the mirror may differ by one code, and only where the exact value lies within the
    /// channel's fixed-point error bound ([`error_bounds`]) of a half.
    fn compare(rgba: &[u16], w: u32, h: u32, format: YuvFormat) -> Mismatches {
        let p = ConvertParams::new(w, h, format).unwrap();
        let got = convert_420(&p, rgba);
        let want = reference_420(rgba, w, h, &format);
        assert_eq!((got.width, got.height), (w, h));
        assert_eq!(got.y.len(), want.y.len());
        assert_eq!(got.cbcr.len(), want.cbcr.len());
        // Plus a little for the reference's own f64 rounding.
        let bounds = error_bounds(format).map(|(_, e)| e + 1e-9);
        let mut m = Mismatches::default();
        let mut check = |got: u16, want: u16, exact: f64, bound: f64, what: &str| {
            if got == want {
                return false;
            }
            let tie = (exact - exact.floor() - 0.5).abs();
            assert!(
                got.abs_diff(want) == 1 && tie <= bound,
                "{format:?} {what}: mirror {got}, reference {want} (exact {exact}, bound {bound})"
            );
            m.worst_tie_distance = m.worst_tie_distance.max(tie);
            true
        };
        for y in 0..h {
            for x in 0..w {
                let k = (y * w + x) as usize;
                let px = &rgba[4 * k..4 * k + 3];
                let exact = reference_codes([px[0], px[1], px[2]], &format)[0];
                if check(
                    got.y[k],
                    want.y[k],
                    exact,
                    bounds[0],
                    &format!("Y at {x},{y}"),
                ) {
                    m.luma += 1;
                }
            }
        }
        let (cw, ch) = got.chroma_size();
        for j in 0..ch {
            for i in 0..cw {
                let exact = reference_chroma(rgba, w, h, &format, i, j);
                let (g, r) = (got.chroma_at(i, j), want.chroma_at(i, j));
                for c in 0..2 {
                    let what = format!("C{c} at {i},{j}");
                    if check(g[c], r[c], exact[c], bounds[1 + c], &what) {
                        m.chroma += 1;
                    }
                }
            }
        }
        m
    }

    #[test]
    fn layout_matches_shader_struct() {
        let wgsl = crate::CONVERT_WGSL;
        let start = wgsl.find("struct ConvertParams {").unwrap();
        let end = start + wgsl[start..].find("};").unwrap();
        let fields: Vec<(&str, &str)> = wgsl[start..end]
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (name, ty) = line.split_once(':')?;
                Some((name.trim(), ty.split(',').next()?.trim()))
            })
            .collect();
        assert_eq!(fields, FIELDS);
        assert_eq!(std::mem::size_of::<ConvertParams>(), FIELDS.len() * 16);
        let offsets = [
            std::mem::offset_of!(ConvertParams, size),
            std::mem::offset_of!(ConvertParams, y_hi),
            std::mem::offset_of!(ConvertParams, y_lo),
            std::mem::offset_of!(ConvertParams, cb_hi),
            std::mem::offset_of!(ConvertParams, cb_lo),
            std::mem::offset_of!(ConvertParams, cr_hi),
            std::mem::offset_of!(ConvertParams, cr_lo),
            std::mem::offset_of!(ConvertParams, shift),
            std::mem::offset_of!(ConvertParams, limits),
            std::mem::offset_of!(ConvertParams, store),
        ];
        assert_eq!(offsets, std::array::from_fn(|i| i * 16));
        let module = naga::front::wgsl::parse_str(wgsl).unwrap();
        let uniform = module
            .global_variables
            .iter()
            .find(|(_, var)| var.space == naga::AddressSpace::Uniform)
            .unwrap()
            .1;
        let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
            panic!("expected a uniform struct");
        };
        assert_eq!(*span as usize, std::mem::size_of::<ConvertParams>());
        assert_eq!(members.len(), offsets.len());
        for (member, offset) in members.iter().zip(offsets) {
            assert_eq!(member.offset as usize, offset);
        }
        let p = params(1920, 1080);
        assert_eq!(p.as_bytes().len(), 160);
        assert_eq!(&p.as_bytes()[..8], [128, 7, 0, 0, 56, 4, 0, 0]);
    }

    #[test]
    fn bindings_and_constants_match() {
        // A separate module: the uniform at 0 and the picture at 1, nothing else, so the
        // grade and compositing bindings never collide with it.
        let wgsl = crate::CONVERT_WGSL;
        assert_eq!(wgsl.matches("@binding(").count(), 2);
        assert!(wgsl.contains("@group(0) @binding(0) var<uniform> cv: ConvertParams;"));
        assert!(wgsl.contains("@group(0) @binding(1) var graded: texture_2d<f32>;"));
        assert!(!wgsl.contains("sampler"));
        // The split of the chroma sums, which the parameters are built for.
        assert!(wgsl.contains(&format!("const SUM_BITS: u32 = {SUM_BITS}u;")));
    }

    #[test]
    fn shaders_translate_for_every_backend() {
        // What fc-gpu-d3d11's build script does with each shader: HLSL for Direct3D 11
        // (Shader Model 5.0), plus MSL and SPIR-V so ports stay possible.
        for (name, source, entry_points) in [
            ("grade.wgsl", crate::GRADE_WGSL, &["vs_main", "fs_main"][..]),
            (
                "convert.wgsl",
                crate::CONVERT_WGSL,
                &["vs_convert", "fs_luma", "fs_chroma"][..],
            ),
            (
                "grade.wgsl + composite.wgsl",
                crate::COMPOSITE_WGSL,
                &[
                    "vs_main",
                    "fs_main",
                    "vs_canvas",
                    "fs_group",
                    "fs_group_finish",
                    "fs_finish",
                ][..],
            ),
        ] {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(source)));
            let info = naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name} validation: {e:?}"));
            let names: Vec<&str> = module
                .entry_points
                .iter()
                .map(|e| e.name.as_str())
                .collect();
            assert_eq!(names, entry_points, "{name}");

            let options = naga::back::hlsl::Options {
                shader_model: naga::back::hlsl::ShaderModel::V5_0,
                ..Default::default()
            };
            let mut hlsl = String::new();
            let pipeline_options = Default::default();
            let reflection = naga::back::hlsl::Writer::new(&mut hlsl, &options, &pipeline_options)
                .write(&module, &info, None)
                .unwrap_or_else(|e| panic!("{name} HLSL: {e:?}"));
            for (i, ep) in entry_points.iter().enumerate() {
                assert_eq!(
                    reflection.entry_point_names[i].as_deref(),
                    Ok(*ep),
                    "{name}"
                );
            }
            if name == "convert.wgsl" {
                assert!(hlsl.contains("cbuffer cv : register(b0)"), "{hlsl}");
                assert!(
                    hlsl.contains("Texture2D<float4> graded : register(t1)"),
                    "{hlsl}"
                );
            }
            if source == crate::COMPOSITE_WGSL {
                // The registers fc-render's crate docs promise the Direct3D 11 backend.
                for declaration in [
                    "cbuffer p : register(b0)",
                    "Texture2DArray<float4> plane_y : register(t1)",
                    "Texture3D<float4> lut : register(t4)",
                    "cbuffer pb : register(b6)",
                    "Texture2DArray<float4> plane_yb : register(t7)",
                    "Texture2DArray<float4> plane_vb : register(t9)",
                    "Texture3D<float4> lut_b : register(t10)",
                    "cbuffer comp : register(b11)",
                    "Texture2D<float4> title_a : register(t12)",
                    "Texture2D<float4> title_b : register(t13)",
                    "Texture2D<float4> accum : register(t14)",
                    "nagaGroup0SamplerIndexArray[5]",
                ] {
                    assert!(hlsl.contains(declaration), "{declaration}");
                }
                assert_eq!(hlsl.matches("nagaSamplerHeap[nagaGroup0").count(), 1);
            }

            // Missing bindings otherwise produce invalid Metal attributes, or skip
            // individual entry points while the module translation still succeeds.
            use naga::back::msl;
            let mut bindings = msl::EntryPointResources::default();
            for (_, var) in module.global_variables.iter() {
                let Some(binding) = var.binding else { continue };
                assert_eq!(binding.group, 0);
                let slot = u8::try_from(binding.binding).unwrap();
                let mut target = msl::BindTarget::default();
                match module.types[var.ty].inner {
                    naga::TypeInner::Image { .. } => target.texture = Some(slot),
                    naga::TypeInner::Sampler { .. } => {
                        target.sampler = Some(msl::BindSamplerTarget::Resource(slot))
                    }
                    _ => target.buffer = Some(slot),
                }
                bindings.resources.insert(binding, target);
            }
            let msl_options = msl::Options {
                fake_missing_bindings: false,
                per_entry_point_map: names
                    .iter()
                    .map(|&ep| (ep.to_owned(), bindings.clone()))
                    .collect(),
                ..Default::default()
            };
            let (_, reflection) =
                msl::write_string(&module, &info, &msl_options, &Default::default())
                    .unwrap_or_else(|e| panic!("{name} MSL: {e:?}"));
            assert_eq!(reflection.entry_point_names.len(), names.len());
            for (ep, result) in names.iter().zip(reflection.entry_point_names) {
                result.unwrap_or_else(|e| panic!("{name} MSL {ep}: {e:?}"));
            }
            naga::back::spv::write_vec(&module, &info, &Default::default(), None)
                .unwrap_or_else(|e| panic!("{name} SPIR-V: {e:?}"));
        }
    }

    fn all_formats() -> Vec<YuvFormat> {
        let mut v = Vec::new();
        for matrix in [YuvMatrix::Bt601, YuvMatrix::Bt709, YuvMatrix::Bt2020Ncl] {
            for range in [Range::Limited, Range::Full] {
                for bits in 8..=16 {
                    v.push(YuvFormat {
                        matrix,
                        range,
                        depth: BitDepth::new(bits).unwrap(),
                    });
                }
            }
        }
        v
    }

    /// The exact coefficients per input unit and the offset of each channel, as
    /// [`ConvertParams::new`] derives them.
    fn exact_channels(format: YuvFormat) -> [([f64; 3], f64, u32); 3] {
        let l = format.range.levels(format.depth);
        let m = format.matrix.rgb_to_ypbpr_matrix().0;
        let c = |row: [f64; 3]| row.map(|k| k * l.chroma_span / (65535.0 * 32.0));
        [
            (m[0].map(|k| k * l.luma_span / 65535.0), l.luma_zero, 65535),
            (c(m[1]), l.chroma_zero, 32 * 65535),
            (c(m[2]), l.chroma_zero, 32 * 65535),
        ]
    }

    /// The integer coefficients `a_k`, bias and `S` of a channel.
    fn unsplit(f: &Fixed) -> ([i128; 3], i128, u32) {
        let m = f.lo[3];
        let a = [0, 1, 2].map(|k| (i128::from(f.hi[k]) << m) + i128::from(f.lo[k]));
        (a, i128::from(f.hi[3]) << m, f.shift + m)
    }

    #[test]
    fn fixed_point_is_exact_and_never_overflows() {
        let mut rng = Rng(7);
        for format in all_formats() {
            let p = ConvertParams::new(16, 16, format).unwrap();
            let channels = [(p.luma(), 0), (p.cb(), SUM_BITS), (p.cr(), SUM_BITS)];
            for ((f, n), (alpha, offset, x_max)) in channels.iter().zip(exact_channels(format)) {
                let (a, bias, s) = unsplit(f);
                // The integers are the exact coefficients and offset, rounded.
                let scale = f64::from(s).exp2();
                for k in 0..3 {
                    assert!((a[k] as f64 - alpha[k] * scale).abs() <= 2.5, "{format:?}");
                }
                assert_eq!(bias as f64, (offset + 0.5) * scale);
                // The shader's wrapping 32-bit lines equal the exact sum, at the corners of
                // the input cube (and just inside them, where the split remainders are
                // largest) and inside it.
                let edges = [0, 1, x_max - 1, x_max];
                let corners = (0..64).map(|c| [0, 1, 2].map(|k| edges[(c >> (2 * k)) & 3]));
                let inside: Vec<[u32; 3]> = (0..2000)
                    .map(|_| [0; 3].map(|_| (rng.unit() * f64::from(x_max)) as u32))
                    .collect();
                for x in corners.chain(inside) {
                    let sum: i128 = (0..3).map(|k| a[k] * i128::from(x[k])).sum();
                    let exact = (sum + bias) >> s;
                    assert_eq!(i128::from(fixed_code(x, *n, f)), exact, "{format:?} {x:?}");
                }
            }
        }
    }

    /// `(S, worst-case error)` of Y′, Cb and Cr: the largest distance between the
    /// fixed-point and the exact value before rounding, in codes of the format's depth,
    /// `Σ_k |a_k − α_k·2^S| · x_max / 2^S`.
    fn error_bounds(format: YuvFormat) -> [(u32, f64); 3] {
        let p = ConvertParams::new(16, 16, format).unwrap();
        let channels = exact_channels(format);
        std::array::from_fn(|c| {
            let f = [p.luma(), p.cb(), p.cr()][c];
            let (alpha, _, x_max) = channels[c];
            let (a, _, s) = unsplit(&f);
            let scale = f64::from(s).exp2();
            let e: f64 = (0..3).map(|k| (a[k] as f64 - alpha[k] * scale).abs()).sum();
            (s, e * f64::from(x_max) / scale)
        })
    }

    #[test]
    fn fixed_point_precision() {
        let rec709 = error_bounds(REC709);
        eprintln!("BT.709 10-bit limited: (S, worst error in codes) = {rec709:?}");
        assert!(rec709.iter().all(|(_, e)| *e < 1e-5), "{rec709:?}");
        // Every format stays far inside the half code that rounding allows. Larger codes
        // leave fewer fraction bits in 32-bit sums, so 16 bits is the coarsest.
        let mut worst = [0.0f64; 17];
        for format in all_formats() {
            let bits = usize::from(format.depth.bits());
            for (_, e) in error_bounds(format) {
                worst[bits] = worst[bits].max(e);
            }
        }
        for (bits, e) in worst.iter().enumerate().skip(8) {
            eprintln!("{bits} bits: worst error {e:.2e} code");
            assert!(
                *e < if bits <= 12 { 1e-3 } else { 5e-3 },
                "{bits} bits: {e}"
            );
        }
    }

    #[test]
    fn texels_read_back_as_their_codes() {
        // A 16-bit unorm texel reads as code / 65535 (to within an ulp); `rgb16` turns it
        // back into the code with a wide margin either way.
        for c in 0..=65535u16 {
            let v = f32::from(c) / 65535.0;
            for v in [v.next_down(), v, v.next_up()] {
                assert_eq!(texel_code(v), c);
                let margin = (f64::from(v * 65535.0) - f64::from(c)).abs();
                assert!(margin < 0.01, "{c}: {margin}");
            }
        }
        assert_eq!(texel_code(-0.25), 0);
        assert_eq!(texel_code(1.5), 65535);
    }

    #[test]
    fn stored_words_are_exact() {
        // The target's unorm conversion turns each code into exactly code << (16 - bits):
        // the float the shader writes is within 0.01 of it, so any rounding mode agrees.
        for format in all_formats() {
            let p = ConvertParams::new(4, 4, format).unwrap();
            let bits = u32::from(format.depth.bits());
            let target = p.target_bits();
            assert_eq!(target, if bits <= 8 { 8 } else { 16 });
            for code in 0..=(1u32 << bits) - 1 {
                let want = code << (target - bits);
                let v = (code as f32) * p.store[0];
                let unorm = f64::from(v) * f64::from(p.store[1]);
                assert!((unorm - f64::from(want)).abs() < 0.01, "{format:?} {code}");
                assert_eq!(u32::from(p.word(code as u16)), want, "{format:?} {code}");
            }
        }
    }

    #[test]
    fn solid_colors_give_the_bt709_codes() {
        let bars = [
            [1.0, 1.0, 1.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 1.0],
            [0.0, 1.0, 0.0],
            [1.0, 0.0, 1.0],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0],
        ];
        let mut colors: Vec<[f64; 3]> = Vec::new();
        for level in [1.0, 0.75] {
            colors.extend(bars.iter().map(|c| c.map(|v| v * level)));
        }
        colors.extend([
            [0.5, 0.5, 0.5],
            [0.8, 0.7, 0.1],
            [0.25, 0.5, 0.75],
            [0.1, 0.9, 0.4],
            [0.02, 0.01, 0.98],
        ]);
        // An odd size, so edge samples repeat the edge.
        let (w, h) = (9, 7);
        let p = params(w, h);
        for rgb in colors {
            let input = rgb.map(code16);
            let want = ycbcr10(input.map(|v| f64::from(v) / 65535.0)).map(round);
            let got = convert_420(&p, &picture(w, h, |_, _| rgb));
            assert!(
                got.y.iter().all(|&y| y == want[0]),
                "{rgb:?}: {got:?} vs {want:?}"
            );
            assert!(
                got.cbcr.chunks(2).all(|c| c == &want[1..]),
                "{rgb:?}: {got:?} vs {want:?}"
            );
            // The same codes as from the unquantized color.
            assert_eq!(want, ycbcr10(rgb).map(round), "{rgb:?}");
        }
        // Published BT.709 10-bit values.
        for (rgb, want) in [
            ([0.0, 0.0, 0.0], [64, 512, 512]),
            ([1.0, 1.0, 1.0], [940, 512, 512]),
            ([1.0, 0.0, 0.0], [250, 409, 960]),
            ([0.0, 1.0, 0.0], [691, 167, 105]),
            ([0.0, 0.0, 1.0], [127, 960, 471]),
            ([0.75, 0.75, 0.75], [721, 512, 512]),
        ] {
            let pic = picture(2, 2, |_, _| rgb);
            let got = [
                convert_luma(&p_for(2, 2), &pic, 1, 1),
                convert_chroma(&p_for(2, 2), &pic, 0, 0)[0],
                convert_chroma(&p_for(2, 2), &pic, 0, 0)[1],
            ];
            assert_eq!(got, want, "{rgb:?}");
        }
    }

    fn p_for(w: u32, h: u32) -> ConvertParams {
        params(w, h)
    }

    #[test]
    fn grey_levels_are_exact_and_neutral() {
        // All 65536 grey codes, one per pixel.
        let rgba: Vec<u16> = (0..=65535u16).flat_map(|v| [v, v, v, 65535]).collect();
        let p = params(256, 256);
        let got = convert_420(&p, &rgba);
        for (v, &y) in got.y.iter().enumerate() {
            // round(64 + 876 v / 65535), halves up, in integers.
            let n = 2 * (64 * 65535 + 876 * v as u64) + 65535;
            assert_eq!(u64::from(y), n / (2 * 65535), "grey {v}");
        }
        assert!(got.cbcr.iter().all(|&c| c == 512));
    }

    #[test]
    fn ramps_and_noise_match_the_exact_reference() {
        let ramp = |w: u32, h: u32| {
            picture(w, h, |x, y| {
                let t = f64::from(x) / f64::from(w - 1);
                let s = f64::from(y) / f64::from(h - 1);
                [t, 1.0 - t, (t + s) / 2.0]
            })
        };
        let mut total = Mismatches::default();
        for (rgba, w, h) in [
            (ramp(1920, 4), 1920, 4),
            (ramp(4, 1080), 4, 1080),
            (noise(640, 360, 1), 640, 360),
        ] {
            let m = compare(&rgba, w, h, REC709);
            total.luma += m.luma;
            total.chroma += m.chroma;
            total.worst_tie_distance = total.worst_tie_distance.max(m.worst_tie_distance);
        }
        eprintln!("ramps and noise, codes off by one from exact rounding: {total:?}");
    }

    #[test]
    fn fully_saturated_edges() {
        let colors = [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 1.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
            [1.0, 0.0, 1.0],
        ];
        let (w, h) = (24, 18);
        for a in colors {
            for b in colors {
                // Vertical, horizontal and diagonal edges at even and odd positions.
                for edge in [7, 8] {
                    for pic in [
                        picture(w, h, |x, _| if x < edge { a } else { b }),
                        picture(w, h, |_, y| if y < edge { a } else { b }),
                        picture(w, h, |x, y| if x + y < 2 * edge { a } else { b }),
                    ] {
                        compare(&pic, w, h, REC709);
                        let got = convert_420(&params(w, h), &pic);
                        assert!(got.y.iter().all(|y| (64..=940).contains(y)));
                        assert!(got.cbcr.iter().all(|c| (64..=960).contains(c)));
                    }
                }
            }
        }
    }

    #[test]
    fn chroma_is_left_sited_and_centered_between_rows() {
        let (red, blue) = ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        let (r, b) = (ycbcr10(red), ycbcr10(blue));
        // Across: red up to column 8. Chroma column 4 sits on luma column 8 and filters
        // columns 7, 8 and 9 with 1/4, 1/2, 1/4: three quarters red. Center-sited chroma
        // (between columns 8 and 9) would mix evenly. This is the fc-ffmpeg writer's own
        // siting test.
        let pic = picture(32, 8, |x, _| if x <= 8 { red } else { blue });
        let p = params(32, 8);
        let cr = convert_chroma(&p, &pic, 4, 1)[1];
        assert_eq!(cr, round(0.75 * r[2] + 0.25 * b[2]));
        assert_eq!(convert_chroma(&p, &pic, 3, 1)[1], round(r[2]));
        assert_eq!(convert_chroma(&p, &pic, 5, 1)[1], round(b[2]));

        // Down: red rows 0 to 5. Chroma row 2 sits between rows 4 and 5 and filters rows
        // 3 to 6 with 1/8, 3/8, 3/8, 1/8: seven eighths red. Row 3 filters rows 5 to 8.
        let pic = picture(8, 16, |_, y| if y <= 5 { red } else { blue });
        let p = params(8, 16);
        assert_eq!(convert_chroma(&p, &pic, 1, 1)[1], round(r[2]));
        assert_eq!(
            convert_chroma(&p, &pic, 1, 2)[1],
            round((7.0 * r[2] + b[2]) / 8.0)
        );
        assert_eq!(
            convert_chroma(&p, &pic, 1, 3)[1],
            round((r[2] + 7.0 * b[2]) / 8.0)
        );
        assert_eq!(convert_chroma(&p, &pic, 1, 4)[1], round(b[2]));
    }

    #[test]
    fn single_pixel_chroma_impulses() {
        // One red pixel on grey: chroma moves only at the samples whose taps reach it, in
        // proportion to the tap weights; luma changes at that pixel only.
        let (w, h) = (15, 11);
        let grey = [0.5; 3];
        let red_cr = ycbcr10([1.0, 0.0, 0.0])[2];
        let wx = |d: i64| match d {
            -1 | 1 => 1.0,
            0 => 2.0,
            _ => 0.0,
        };
        let wy = |d: i64| match d {
            -1 | 2 => 1.0,
            0 | 1 => 3.0,
            _ => 0.0,
        };
        let p = params(w, h);
        for (x0, y0) in [(6, 4), (7, 4), (6, 5), (7, 5), (0, 0), (14, 10), (14, 0)] {
            let pic = picture(w, h, |x, y| {
                if (x, y) == (x0, y0) {
                    [1.0, 0.0, 0.0]
                } else {
                    grey
                }
            });
            let got = convert_420(&p, &pic);
            let grey_y = convert_luma(&params(1, 1), &picture(1, 1, |_, _| grey), 0, 0);
            for y in 0..h {
                for x in 0..w {
                    let want = if (x, y) == (x0, y0) { 250 } else { grey_y };
                    assert_eq!(got.luma_at(x, y), want);
                }
            }
            let (cw, ch) = got.chroma_size();
            for j in 0..ch {
                for i in 0..cw {
                    // Taps beyond the edge land on the edge pixel.
                    let mut weight = 0.0;
                    for dy in -1..=2 {
                        for dx in -1..=1 {
                            let x = (2 * i64::from(i) + dx).clamp(0, i64::from(w) - 1);
                            let y = (2 * i64::from(j) + dy).clamp(0, i64::from(h) - 1);
                            if (x, y) == (i64::from(x0), i64::from(y0)) {
                                weight += wx(dx) * wy(dy);
                            }
                        }
                    }
                    let want = round(512.0 + weight / 32.0 * (red_cr - 512.0));
                    assert_eq!(got.chroma_at(i, j)[1], want, "impulse {x0},{y0} at {i},{j}");
                }
            }
            compare(&pic, w, h, REC709);
        }
    }

    #[test]
    fn odd_sizes() {
        for (w, h) in [(1, 1), (1, 2), (2, 1), (3, 3), (5, 4), (4, 5), (1919, 1079)] {
            let pic = picture(w, h, |x, y| {
                let t = f64::from(x) / f64::from(w.max(2) - 1);
                let s = f64::from(y) / f64::from(h.max(2) - 1);
                [t, s, (1.0 - t) * s]
            });
            let p = params(w, h);
            assert_eq!(p.luma_size(), (w, h));
            assert_eq!(p.chroma_size(), (w.div_ceil(2), h.div_ceil(2)));
            let got = convert_420(&p, &pic);
            assert_eq!(got.cbcr.len(), 2 * (w.div_ceil(2) * h.div_ceil(2)) as usize);
            compare(&pic, w, h, REC709);
        }
        // The last chroma column of 1919 sits on the last pixel, column 1918, and repeats
        // it for column 1919: three quarters of that pixel, nothing from column 1916.
        let (w, h) = (1919, 6);
        let red_cr = ycbcr10([1.0, 0.0, 0.0])[2];
        let pic = picture(
            w,
            h,
            |x, _| if x == 1918 { [1.0, 0.0, 0.0] } else { [0.5; 3] },
        );
        let p = params(w, h);
        assert_eq!(
            convert_chroma(&p, &pic, 959, 1)[1],
            round(512.0 + 0.75 * (red_cr - 512.0))
        );
        assert_eq!(convert_chroma(&p, &pic, 958, 1)[1], 512);
    }

    #[test]
    fn odd_chroma_matches_explicit_padding_to_even_size() {
        for (w, h) in [(1u32, 1u32), (17, 10), (16, 11), (17, 11)] {
            let rgba = noise(w, h, 37);
            let (pw, ph) = (w.next_multiple_of(2), h.next_multiple_of(2));
            let mut padded = Vec::new();
            for y in 0..ph {
                for x in 0..pw {
                    let k = 4 * (y.min(h - 1) * w + x.min(w - 1)) as usize;
                    padded.extend_from_slice(&rgba[k..k + 4]);
                }
            }
            let odd = convert_420(&params(w, h), &rgba);
            let even = convert_420(&params(pw, ph), &padded);
            assert_eq!(odd.chroma_size(), even.chroma_size());
            assert_eq!(odd.cbcr, even.cbcr, "{w}x{h}");
        }
    }

    #[test]
    fn letterbox_and_pillarbox_bars_stay_black() {
        // The renderer clears around the fitted picture to black. Bars convert to exactly
        // 64 and 512, except the one chroma row or column whose taps reach the picture.
        let mut rng = Rng(3);
        let mut colors = || [rng.unit(), rng.unit(), rng.unit()];
        let (w, h) = (1920, 1080);
        let mut pic = picture(w, h, |_, _| [0.0; 3]);
        for y in 140..940 {
            for x in 0..w {
                let k = 4 * (y * w + x) as usize;
                pic[k..k + 3].copy_from_slice(&colors().map(code16));
            }
        }
        let got = convert_420(&params(w, h), &pic);
        for y in (0..140).chain(940..h) {
            assert!((0..w).all(|x| got.luma_at(x, y) == 64), "row {y}");
        }
        let neutral = |j: u32| (0..w / 2).all(|i| got.chroma_at(i, j) == [512, 512]);
        assert!((0..=68).chain(471..540).all(neutral));
        assert!(!neutral(69) && !neutral(470));
        compare(&pic, w, h, REC709);

        // Pillarbox at an odd size: picture columns 240 to 1679.
        let (w, h) = (1919, 1079);
        let mut pic = picture(w, h, |_, _| [0.0; 3]);
        for y in 0..h {
            for x in 240..1680 {
                let k = 4 * (y * w + x) as usize;
                pic[k..k + 3].copy_from_slice(&colors().map(code16));
            }
        }
        let got = convert_420(&params(w, h), &pic);
        for x in (0..240).chain(1680..w) {
            assert!((0..h).all(|y| got.luma_at(x, y) == 64), "column {x}");
        }
        let (cw, ch) = got.chroma_size();
        let neutral = |i: u32| (0..ch).all(|j| got.chroma_at(i, j) == [512, 512]);
        assert!((0..=119).chain(841..cw).all(neutral));
        assert!(!neutral(120) && !neutral(840));
        compare(&pic, w, h, REC709);
    }

    #[test]
    fn other_formats_are_data() {
        // Range, matrix and depth only change the parameters.
        for format in all_formats() {
            let p = ConvertParams::new(2, 2, format).unwrap();
            let l = format.range.levels(format.depth);
            let white = picture(2, 2, |_, _| [1.0; 3]);
            let black = picture(2, 2, |_, _| [0.0; 3]);
            let zero = l.chroma_zero as u16;
            assert_eq!(
                convert_luma(&p, &white, 0, 0),
                (l.luma_zero + l.luma_span) as u16
            );
            assert_eq!(convert_luma(&p, &black, 0, 0), l.luma_zero as u16);
            assert_eq!(convert_chroma(&p, &white, 0, 0), [zero; 2]);
            compare(
                &noise(33, 17, u64::from(format.depth.bits())),
                33,
                17,
                format,
            );
        }
        let rec2020 = YuvFormat {
            matrix: YuvMatrix::Bt2020Ncl,
            ..REC709
        };
        let p = ConvertParams::new(2, 2, rec2020).unwrap();
        let red = picture(2, 2, |_, _| [1.0, 0.0, 0.0]);
        // 64 + 876 * 0.2627 = 294.1; Cr is the top of the range for every matrix.
        assert_eq!(convert_luma(&p, &red, 0, 0), 294);
        assert_eq!(convert_chroma(&p, &red, 0, 0)[1], 960);
    }

    #[test]
    fn full_range_chroma_rounds_the_lower_endpoint_up() {
        for format in all_formats().into_iter().filter(|f| f.range == Range::Full) {
            let p = ConvertParams::new(3, 5, format).unwrap();
            for (rgb, channel) in [([1.0, 1.0, 0.0], 0), ([0.0, 1.0, 1.0], 1)] {
                let rgba = picture(3, 5, |_, _| rgb);
                let exact = reference_chroma(&rgba, 3, 5, &format, 1, 2)[channel];
                assert!((exact - 0.5).abs() < 1e-9);
                for pic in [convert_420(&p, &rgba), reference_420(&rgba, 3, 5, &format)] {
                    for pair in pic.cbcr.as_chunks::<2>().0 {
                        assert_eq!(pair[channel], 1, "{format:?} {rgb:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_empty_and_huge_pictures() {
        assert_eq!(
            ConvertParams::new(0, 10, REC709),
            Err(ConvertError::EmptyPicture)
        );
        assert_eq!(
            ConvertParams::new(10, 0, REC709),
            Err(ConvertError::EmptyPicture)
        );
        assert!(matches!(
            ConvertParams::new(MAX_CONVERT_SIZE + 1, 10, REC709),
            Err(ConvertError::TooLarge { .. })
        ));
        assert!(ConvertParams::new(MAX_CONVERT_SIZE, 1, REC709).is_ok());
    }
}
