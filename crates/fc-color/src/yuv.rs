//! Y′CbCr ("YUV") code values to non-linear R′G′B′ and back.
//!
//! Two separate steps, so a shader can mirror each one:
//!
//! 1. **Range:** integer-scale code values (for example 10-bit `940`) to normalized Y′ in
//!    `[0, 1]` and Pb/Pr in `[-0.5, 0.5]` ([`codes_to_ypbpr`], [`CodeLevels`]).
//! 2. **Matrix:** Y′PbPr to R′G′B′ with the BT.601, BT.709 or BT.2020 non-constant-luminance
//!    coefficients ([`ypbpr_to_rgb`], [`YuvMatrix::ypbpr_to_rgb_matrix`]).
//!
//! Values outside the nominal range (super-whites, sub-blacks, out-of-gamut chroma) pass
//! through unclipped, so highlight headroom survives until a later step decides what to do.
//!
//! Sources: ITU-R BT.601-7, BT.709-6 and BT.2020-2 (luma coefficients and limited-range
//! quantization), ITU-R BT.2100-2 and ITU-T H.273 (full-range quantization).

use serde::{Deserialize, Serialize};

use crate::Mat3;

/// The luma coefficients that define the Y′CbCr matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YuvMatrix {
    /// ITU-R BT.601 (also SMPTE 170M and BT.470 System B/G): Kr = 0.299, Kb = 0.114.
    Bt601,
    /// ITU-R BT.709: Kr = 0.2126, Kb = 0.0722.
    Bt709,
    /// ITU-R BT.2020 non-constant luminance: Kr = 0.2627, Kb = 0.0593.
    Bt2020Ncl,
}

impl YuvMatrix {
    /// `(Kr, Kb)`; Kg is `1 − Kr − Kb`.
    pub const fn coefficients(self) -> (f64, f64) {
        match self {
            YuvMatrix::Bt601 => (0.299, 0.114),
            YuvMatrix::Bt709 => (0.2126, 0.0722),
            YuvMatrix::Bt2020Ncl => (0.2627, 0.0593),
        }
    }

    /// Parses a container or codec tag, using FFmpeg / H.273 names such as `bt709`,
    /// `bt2020nc`, `smpte170m` or `bt470bg`. Returns `None` for unknown or unsupported tags
    /// (including BT.2020 constant luminance).
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag.trim().to_ascii_lowercase().as_str() {
            "bt601" | "smpte170m" | "bt470bg" => Some(YuvMatrix::Bt601),
            "bt709" => Some(YuvMatrix::Bt709),
            "bt2020nc" | "bt2020ncl" | "bt2020_ncl" => Some(YuvMatrix::Bt2020Ncl),
            _ => None,
        }
    }

    /// The matrix from R′G′B′ to Y′PbPr.
    pub fn rgb_to_ypbpr_matrix(self) -> Mat3 {
        let (kr, kb) = self.coefficients();
        let kg = 1.0 - kr - kb;
        let cb = 2.0 * (1.0 - kb);
        let cr = 2.0 * (1.0 - kr);
        Mat3([
            [kr, kg, kb],
            [-kr / cb, -kg / cb, 0.5],
            [0.5, -kg / cr, -kb / cr],
        ])
    }

    /// The matrix from Y′PbPr to R′G′B′ (what a decode shader multiplies by).
    pub fn ypbpr_to_rgb_matrix(self) -> Mat3 {
        let (kr, kb) = self.coefficients();
        let kg = 1.0 - kr - kb;
        Mat3([
            [1.0, 0.0, 2.0 * (1.0 - kr)],
            [
                1.0,
                -2.0 * kb * (1.0 - kb) / kg,
                -2.0 * kr * (1.0 - kr) / kg,
            ],
            [1.0, 2.0 * (1.0 - kb), 0.0],
        ])
    }
}

/// Quantization range of the code values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Range {
    /// "TV" / "video" / "MPEG" range: 10-bit Y′ 64–940, Cb/Cr 64–960.
    Limited,
    /// "PC" / "JPEG" range: 10-bit Y′ 0–1023, Cb/Cr centered on 512 (H.273 full range).
    Full,
}

impl Range {
    /// Parses a container tag: `tv`, `mpeg`, `limited`, `pc`, `jpeg` or `full`.
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag.trim().to_ascii_lowercase().as_str() {
            "tv" | "mpeg" | "limited" => Some(Range::Limited),
            "pc" | "jpeg" | "full" => Some(Range::Full),
            _ => None,
        }
    }

    /// The code levels for this range at the given bit depth.
    pub fn levels(self, depth: BitDepth) -> CodeLevels {
        let n = depth.bits();
        match self {
            Range::Limited => {
                let s = f64::from(1u32 << (n - 8));
                CodeLevels {
                    luma_zero: 16.0 * s,
                    luma_span: 219.0 * s,
                    chroma_zero: 128.0 * s,
                    chroma_span: 224.0 * s,
                }
            }
            Range::Full => {
                let max = depth.max_code();
                CodeLevels {
                    luma_zero: 0.0,
                    luma_span: max,
                    chroma_zero: f64::from(1u32 << (n - 1)),
                    chroma_span: max,
                }
            }
        }
    }
}

/// Bits per code value, 8 to 16.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BitDepth(u8);

impl BitDepth {
    /// 8 bits per component.
    pub const EIGHT: BitDepth = BitDepth(8);
    /// 10 bits per component.
    pub const TEN: BitDepth = BitDepth(10);
    /// 12 bits per component.
    pub const TWELVE: BitDepth = BitDepth(12);

    /// A bit depth from 8 to 16, or `None`.
    pub const fn new(bits: u8) -> Option<Self> {
        if bits >= 8 && bits <= 16 {
            Some(BitDepth(bits))
        } else {
            None
        }
    }

    /// The number of bits.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// The largest code value, `2^bits − 1`.
    pub fn max_code(self) -> f64 {
        f64::from((1u32 << self.0) - 1)
    }
}

/// How code values map to normalized signals:
/// `Y′ = (D − luma_zero) / luma_span` and `Pb = (D − chroma_zero) / chroma_span`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CodeLevels {
    /// Code value of black (Y′ = 0).
    pub luma_zero: f64,
    /// Code distance from black to nominal white (Y′ = 1).
    pub luma_span: f64,
    /// Code value of neutral chroma (Pb = Pr = 0).
    pub chroma_zero: f64,
    /// Code distance for a chroma swing of 1 (Pb from −0.5 to +0.5).
    pub chroma_span: f64,
}

/// Matrix, range and bit depth of a Y′CbCr signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct YuvFormat {
    /// Luma coefficients.
    pub matrix: YuvMatrix,
    /// Quantization range.
    pub range: Range,
    /// Bits per code value.
    pub depth: BitDepth,
}

/// Step 1: Y′CbCr code values (integer scale, may be fractional after chroma upsampling)
/// to normalized `[Y′, Pb, Pr]`.
pub fn codes_to_ypbpr(codes: [f64; 3], range: Range, depth: BitDepth) -> [f64; 3] {
    let l = range.levels(depth);
    [
        (codes[0] - l.luma_zero) / l.luma_span,
        (codes[1] - l.chroma_zero) / l.chroma_span,
        (codes[2] - l.chroma_zero) / l.chroma_span,
    ]
}

/// Inverse of [`codes_to_ypbpr`]: normalized `[Y′, Pb, Pr]` to unrounded code values.
pub fn ypbpr_to_codes(ypbpr: [f64; 3], range: Range, depth: BitDepth) -> [f64; 3] {
    let l = range.levels(depth);
    [
        ypbpr[0] * l.luma_span + l.luma_zero,
        ypbpr[1] * l.chroma_span + l.chroma_zero,
        ypbpr[2] * l.chroma_span + l.chroma_zero,
    ]
}

/// Step 2: normalized `[Y′, Pb, Pr]` to non-linear `[R′, G′, B′]`.
pub fn ypbpr_to_rgb(ypbpr: [f64; 3], matrix: YuvMatrix) -> [f64; 3] {
    let (kr, kb) = matrix.coefficients();
    let kg = 1.0 - kr - kb;
    let [y, pb, pr] = ypbpr;
    let r = y + 2.0 * (1.0 - kr) * pr;
    let b = y + 2.0 * (1.0 - kb) * pb;
    let g = (y - kr * r - kb * b) / kg;
    [r, g, b]
}

/// Inverse of [`ypbpr_to_rgb`].
pub fn rgb_to_ypbpr(rgb: [f64; 3], matrix: YuvMatrix) -> [f64; 3] {
    let (kr, kb) = matrix.coefficients();
    let kg = 1.0 - kr - kb;
    let [r, g, b] = rgb;
    let y = kr * r + kg * g + kb * b;
    [
        y,
        (b - y) / (2.0 * (1.0 - kb)),
        (r - y) / (2.0 * (1.0 - kr)),
    ]
}

/// Steps 1 and 2: Y′CbCr code values to non-linear R′G′B′ in `[0, 1]` (nominal).
pub fn yuv_codes_to_rgb(codes: [f64; 3], format: &YuvFormat) -> [f64; 3] {
    ypbpr_to_rgb(
        codes_to_ypbpr(codes, format.range, format.depth),
        format.matrix,
    )
}

/// Inverse of [`yuv_codes_to_rgb`]: non-linear R′G′B′ to unrounded code values.
pub fn rgb_to_yuv_codes(rgb: [f64; 3], format: &YuvFormat) -> [f64; 3] {
    ypbpr_to_codes(rgb_to_ypbpr(rgb, format.matrix), format.range, format.depth)
}

/// Rounds code values to integers (half away from zero) and clamps them to
/// `0..=2^bits − 1`.
pub fn quantize_codes(codes: [f64; 3], depth: BitDepth) -> [u16; 3] {
    let max = depth.max_code();
    // Clamped to 0..=65535 first, so the cast cannot truncate. NaN casts to 0.
    codes.map(|c| c.round().clamp(0.0, max) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_MATRICES: [YuvMatrix; 3] = [YuvMatrix::Bt601, YuvMatrix::Bt709, YuvMatrix::Bt2020Ncl];

    fn format(matrix: YuvMatrix, range: Range, depth: BitDepth) -> YuvFormat {
        YuvFormat {
            matrix,
            range,
            depth,
        }
    }

    fn assert_close(a: [f64; 3], b: [f64; 3], tol: f64) {
        for i in 0..3 {
            assert!((a[i] - b[i]).abs() <= tol, "{a:?} vs {b:?} (tol {tol})");
        }
    }

    #[test]
    fn limited_range_reference_levels() {
        // (depth, black, white, neutral chroma, chroma min, chroma max)
        let cases = [
            (BitDepth::EIGHT, 16.0, 235.0, 128.0, 16.0, 240.0),
            (BitDepth::TEN, 64.0, 940.0, 512.0, 64.0, 960.0),
            (BitDepth::TWELVE, 256.0, 3760.0, 2048.0, 256.0, 3840.0),
        ];
        for (depth, black, white, neutral, cmin, cmax) in cases {
            let to = |c| codes_to_ypbpr(c, Range::Limited, depth);
            assert_eq!(to([white, neutral, neutral]), [1.0, 0.0, 0.0]);
            assert_eq!(to([black, neutral, neutral]), [0.0, 0.0, 0.0]);
            assert_eq!(to([black, cmin, cmax]), [0.0, -0.5, 0.5]);
            for m in ALL_MATRICES {
                let f = format(m, Range::Limited, depth);
                assert_eq!(
                    yuv_codes_to_rgb([white, neutral, neutral], &f),
                    [1.0, 1.0, 1.0]
                );
                assert_eq!(
                    yuv_codes_to_rgb([black, neutral, neutral], &f),
                    [0.0, 0.0, 0.0]
                );
                assert_eq!(
                    quantize_codes(rgb_to_yuv_codes([1.0, 1.0, 1.0], &f), depth),
                    [white as u16, neutral as u16, neutral as u16]
                );
            }
        }
    }

    #[test]
    fn full_range_reference_levels() {
        let cases = [
            (BitDepth::EIGHT, 255.0, 128.0),
            (BitDepth::TEN, 1023.0, 512.0),
            (BitDepth::TWELVE, 4095.0, 2048.0),
        ];
        for (depth, white, neutral) in cases {
            let to = |c| codes_to_ypbpr(c, Range::Full, depth);
            assert_eq!(to([white, neutral, neutral]), [1.0, 0.0, 0.0]);
            assert_eq!(to([0.0, neutral, neutral]), [0.0, 0.0, 0.0]);
            let f = format(YuvMatrix::Bt709, Range::Full, depth);
            assert_eq!(
                quantize_codes(rgb_to_yuv_codes([1.0, 1.0, 1.0], &f), depth),
                [white as u16, neutral as u16, neutral as u16]
            );
        }
    }

    #[test]
    fn published_100_percent_red() {
        // 100% red, limited range. BT.601 8-bit (81, 90, 240) and BT.709 8-bit (63, 102, 240)
        // are the classic color-bar values; BT.709 10-bit is (250, 409, 960).
        let red = [1.0, 0.0, 0.0];
        let f601 = format(YuvMatrix::Bt601, Range::Limited, BitDepth::EIGHT);
        let f709 = format(YuvMatrix::Bt709, Range::Limited, BitDepth::EIGHT);
        let f709_10 = format(YuvMatrix::Bt709, Range::Limited, BitDepth::TEN);
        assert_eq!(
            quantize_codes(rgb_to_yuv_codes(red, &f601), BitDepth::EIGHT),
            [81, 90, 240]
        );
        assert_eq!(
            quantize_codes(rgb_to_yuv_codes(red, &f709), BitDepth::EIGHT),
            [63, 102, 240]
        );
        assert_eq!(
            quantize_codes(rgb_to_yuv_codes(red, &f709_10), BitDepth::TEN),
            [250, 409, 960]
        );
    }

    #[test]
    fn luma_rows_are_the_published_coefficients() {
        let published = [
            (YuvMatrix::Bt601, [0.299, 0.587, 0.114]),
            (YuvMatrix::Bt709, [0.2126, 0.7152, 0.0722]),
            (YuvMatrix::Bt2020Ncl, [0.2627, 0.6780, 0.0593]),
        ];
        for (m, row) in published {
            assert_close(m.rgb_to_ypbpr_matrix().rows()[0], row, 1e-15);
        }
    }

    #[test]
    fn matrices_agree_with_formulas_and_invert() {
        let samples = [
            [0.1, 0.5, 0.9],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.3, -0.05, 1.2],
        ];
        for m in ALL_MATRICES {
            let fwd = m.rgb_to_ypbpr_matrix();
            let inv = m.ypbpr_to_rgb_matrix();
            assert!((inv * fwd).max_abs_diff(&Mat3::IDENTITY) < 1e-15);
            assert!(fwd.inverse().unwrap().max_abs_diff(&inv) < 1e-14);
            for rgb in samples {
                let ypbpr = rgb_to_ypbpr(rgb, m);
                assert_close(fwd.apply(rgb), ypbpr, 1e-15);
                assert_close(inv.apply(ypbpr), ypbpr_to_rgb(ypbpr, m), 1e-15);
                assert_close(ypbpr_to_rgb(ypbpr, m), rgb, 1e-15);
            }
        }
    }

    #[test]
    fn code_round_trip_every_format() {
        let samples = [
            [0.0, 0.0, 0.0],
            [0.18, 0.5, 0.7],
            [1.0, 0.0, 1.0],
            [1.05, 0.98, -0.02],
        ];
        for m in ALL_MATRICES {
            for range in [Range::Limited, Range::Full] {
                for depth in [BitDepth::EIGHT, BitDepth::TEN, BitDepth::TWELVE] {
                    let f = format(m, range, depth);
                    for rgb in samples {
                        let codes = rgb_to_yuv_codes(rgb, &f);
                        assert_close(yuv_codes_to_rgb(codes, &f), rgb, 1e-12);
                        // Quantized code triples map back to themselves.
                        let q = quantize_codes(codes, depth).map(f64::from);
                        let back = rgb_to_yuv_codes(yuv_codes_to_rgb(q, &f), &f);
                        assert_close(back, q, 1e-9);
                    }
                }
            }
        }
    }

    #[test]
    fn super_white_is_not_clipped() {
        let f = format(YuvMatrix::Bt709, Range::Limited, BitDepth::TEN);
        let rgb = yuv_codes_to_rgb([1019.0, 512.0, 512.0], &f);
        assert!(rgb[0] > 1.09);
        assert_close(rgb, [rgb[0]; 3], 1e-15);
    }

    #[test]
    fn tags_parse() {
        assert_eq!(YuvMatrix::from_tag("bt2020nc"), Some(YuvMatrix::Bt2020Ncl));
        assert_eq!(YuvMatrix::from_tag("BT709"), Some(YuvMatrix::Bt709));
        assert_eq!(YuvMatrix::from_tag("smpte170m"), Some(YuvMatrix::Bt601));
        assert_eq!(YuvMatrix::from_tag("bt2020c"), None);
        assert_eq!(Range::from_tag("tv"), Some(Range::Limited));
        assert_eq!(Range::from_tag("pc"), Some(Range::Full));
        assert_eq!(Range::from_tag("unknown"), None);
        assert_eq!(BitDepth::new(7), None);
        assert_eq!(BitDepth::new(10), Some(BitDepth::TEN));
    }
}
