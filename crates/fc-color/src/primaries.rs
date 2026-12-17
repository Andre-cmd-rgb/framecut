//! RGB primaries, white points and the matrices between RGB spaces and CIE XYZ.
//!
//! Matrices are computed from xy chromaticities (SMPTE RP 177 method), not copied from
//! tables, so a profile with custom primaries gets the same treatment as the built-ins.
//! When two spaces have different white points, [`rgb_to_rgb_matrix`] adapts with the
//! linear Bradford transform.

use serde::{Deserialize, Serialize};

use crate::Mat3;

/// A CIE 1931 xy chromaticity.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chromaticity {
    /// CIE x.
    pub x: f64,
    /// CIE y.
    pub y: f64,
}

impl Chromaticity {
    /// A chromaticity from x and y.
    pub const fn new(x: f64, y: f64) -> Self {
        Chromaticity { x, y }
    }

    /// CIE XYZ with luminance Y = 1.
    pub fn to_xyz(self) -> [f64; 3] {
        [self.x / self.y, 1.0, (1.0 - self.x - self.y) / self.y]
    }
}

/// CIE standard illuminant D65 as used by Rec.709, Rec.2020, sRGB and P3-D65.
pub const D65: Chromaticity = Chromaticity::new(0.3127, 0.3290);

/// The chromaticities of the red, green and blue primaries.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Primaries {
    /// Red primary.
    pub red: Chromaticity,
    /// Green primary.
    pub green: Chromaticity,
    /// Blue primary.
    pub blue: Chromaticity,
}

impl Primaries {
    /// ITU-R BT.709 (also sRGB).
    pub const REC709: Primaries = Primaries {
        red: Chromaticity::new(0.640, 0.330),
        green: Chromaticity::new(0.300, 0.600),
        blue: Chromaticity::new(0.150, 0.060),
    };
    /// ITU-R BT.2020 (also BT.2100). Apple Log uses these.
    pub const REC2020: Primaries = Primaries {
        red: Chromaticity::new(0.708, 0.292),
        green: Chromaticity::new(0.170, 0.797),
        blue: Chromaticity::new(0.131, 0.046),
    };
    /// DCI-P3 primaries (SMPTE RP 431-2). Pair with [`D65`] for Display P3 / P3-D65.
    pub const P3: Primaries = Primaries {
        red: Chromaticity::new(0.680, 0.320),
        green: Chromaticity::new(0.265, 0.690),
        blue: Chromaticity::new(0.150, 0.060),
    };
}

/// Primaries plus white point: everything needed to relate linear RGB to XYZ.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RgbSpace {
    /// RGB primaries.
    pub primaries: Primaries,
    /// White point (RGB 1, 1, 1).
    pub white: Chromaticity,
}

impl RgbSpace {
    /// Rec.709 / sRGB primaries with D65.
    pub const REC709: RgbSpace = RgbSpace {
        primaries: Primaries::REC709,
        white: D65,
    };
    /// Rec.2020 primaries with D65. Also Framecut's working space ([`crate::WORKING_SPACE`]).
    pub const REC2020: RgbSpace = RgbSpace {
        primaries: Primaries::REC2020,
        white: D65,
    };
    /// DCI-P3 primaries with D65 (P3-D65, Display P3 gamut).
    pub const P3_D65: RgbSpace = RgbSpace {
        primaries: Primaries::P3,
        white: D65,
    };

    /// The linear RGB to XYZ matrix (white maps to Y = 1), or `None` if the space is
    /// degenerate: primaries (nearly) collinear, or the white point not strictly inside the
    /// primaries' triangle.
    pub fn rgb_to_xyz(&self) -> Option<Mat3> {
        let p = &self.primaries;
        let xyz = |c: Chromaticity| [c.x, c.y, 1.0 - c.x - c.y];
        // Columns are the unscaled primaries; scale each so that RGB (1, 1, 1) lands on white.
        let unscaled = Mat3::from_columns([xyz(p.red), xyz(p.green), xyz(p.blue)]);
        // This determinant is twice the signed area of the xy triangle (Rec.709: 0.11).
        if unscaled.determinant().abs() < 1e-9 || self.white.y == 0.0 {
            return None;
        }
        let scale = unscaled.inverse()?.apply(self.white.to_xyz());
        if !scale.iter().all(|s| s.is_finite() && *s > 0.0) {
            return None;
        }
        Some(unscaled * Mat3::diagonal(scale))
    }

    /// The XYZ to linear RGB matrix.
    pub fn xyz_to_rgb(&self) -> Option<Mat3> {
        self.rgb_to_xyz()?.inverse()
    }
}

/// Bradford cone response matrix (Lam 1985), as used by ICC and most color software.
const BRADFORD: Mat3 = Mat3([
    [0.8951, 0.2664, -0.1614],
    [-0.7502, 1.7135, 0.0367],
    [0.0389, -0.0685, 1.0296],
]);

/// Linear Bradford chromatic adaptation in XYZ from one white point to another.
pub fn bradford_adaptation(from: Chromaticity, to: Chromaticity) -> Mat3 {
    if from == to {
        return Mat3::IDENTITY;
    }
    let src = BRADFORD.apply(from.to_xyz());
    let dst = BRADFORD.apply(to.to_xyz());
    let gains = Mat3::diagonal([dst[0] / src[0], dst[1] / src[1], dst[2] / src[2]]);
    // BRADFORD is a fixed, well-conditioned matrix, so the inverse always exists.
    let inverse = BRADFORD.inverse().unwrap_or(Mat3::IDENTITY);
    inverse * gains * BRADFORD
}

/// The matrix from linear RGB in `src` to linear RGB in `dst`, adapting the white point
/// with Bradford when they differ. `None` if either space is degenerate.
pub fn rgb_to_rgb_matrix(src: &RgbSpace, dst: &RgbSpace) -> Option<Mat3> {
    if src == dst {
        return Some(Mat3::IDENTITY);
    }
    let adapt = bradford_adaptation(src.white, dst.white);
    Some(dst.xyz_to_rgb()? * adapt * src.rgb_to_xyz()?)
}

/// Primaries that profiles and container tags can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedPrimaries {
    /// [`Primaries::REC709`].
    Rec709,
    /// [`Primaries::REC2020`].
    Rec2020,
    /// [`Primaries::P3`].
    P3,
}

impl NamedPrimaries {
    /// The chromaticities.
    pub const fn primaries(self) -> Primaries {
        match self {
            NamedPrimaries::Rec709 => Primaries::REC709,
            NamedPrimaries::Rec2020 => Primaries::REC2020,
            NamedPrimaries::P3 => Primaries::P3,
        }
    }

    /// Parses a container tag using FFmpeg / H.273 names (`bt709`, `bt2020`, `smpte432`,
    /// `smpte431`). `smpte431` (DCI white) and `smpte432` (D65) share the P3 primaries.
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag.trim().to_ascii_lowercase().as_str() {
            "bt709" | "rec709" => Some(NamedPrimaries::Rec709),
            "bt2020" | "rec2020" => Some(NamedPrimaries::Rec2020),
            "smpte432" | "smpte431" | "p3" => Some(NamedPrimaries::P3),
            _ => None,
        }
    }
}

/// Primaries in a profile file: a name such as `"rec2020"` or explicit chromaticities.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrimariesSpec {
    /// A built-in set.
    Named(NamedPrimaries),
    /// Explicit xy chromaticities.
    Custom(Primaries),
}

impl PrimariesSpec {
    /// The chromaticities.
    pub const fn resolve(&self) -> Primaries {
        match self {
            PrimariesSpec::Named(n) => n.primaries(),
            PrimariesSpec::Custom(p) => *p,
        }
    }
}

/// White points that profiles can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedWhite {
    /// [`D65`].
    D65,
}

/// A white point in a profile file: a name such as `"d65"` or explicit `{ "x", "y" }`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WhiteSpec {
    /// A built-in white point.
    Named(NamedWhite),
    /// Explicit xy chromaticity.
    Custom(Chromaticity),
}

impl WhiteSpec {
    /// The chromaticity.
    pub const fn resolve(&self) -> Chromaticity {
        match self {
            WhiteSpec::Named(NamedWhite::D65) => D65,
            WhiteSpec::Custom(c) => *c,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_matrix(actual: Mat3, expected: [[f64; 3]; 3], tol: f64, what: &str) {
        let diff = actual.max_abs_diff(&Mat3(expected));
        assert!(
            diff <= tol,
            "{what}: max diff {diff:e} > {tol:e}\n{actual:?}"
        );
    }

    fn convert(src: &RgbSpace, dst: &RgbSpace) -> Mat3 {
        rgb_to_rgb_matrix(src, dst).expect("valid spaces")
    }

    // Values as printed in the standards, rounded to 4 decimals: compare at 5e-5.
    const ROUNDED: f64 = 5.000_1e-5;
    // Full-precision values from colour-science 0.4 (same xy inputs): compare at 1e-6.
    const PRECISE: f64 = 1e-6;

    #[test]
    fn rgb_to_xyz_matches_published_matrices() {
        // IEC 61966-2-1 (sRGB), section 5.2.
        let srgb = [
            [0.4124, 0.3576, 0.1805],
            [0.2126, 0.7152, 0.0722],
            [0.0193, 0.1192, 0.9505],
        ];
        assert_matrix(
            RgbSpace::REC709.rgb_to_xyz().unwrap(),
            srgb,
            ROUNDED,
            "sRGB IEC",
        );
        let rec709 = [
            [
                0.412_390_799_265_960,
                0.357_584_339_383_878,
                0.180_480_788_401_834,
            ],
            [
                0.212_639_005_871_510,
                0.715_168_678_767_756,
                0.072_192_315_360_734,
            ],
            [
                0.019_330_818_715_592,
                0.119_194_779_794_626,
                0.950_532_152_249_661,
            ],
        ];
        assert_matrix(
            RgbSpace::REC709.rgb_to_xyz().unwrap(),
            rec709,
            PRECISE,
            "Rec.709",
        );

        let rec2020 = [
            [
                0.636_958_048_301_291,
                0.144_616_903_586_208,
                0.168_880_975_164_172,
            ],
            [
                0.262_700_212_011_267,
                0.677_998_071_518_871,
                0.059_301_716_469_862,
            ],
            [0.0, 0.028_072_693_049_087, 1.060_985_057_710_791],
        ];
        assert_matrix(
            RgbSpace::REC2020.rgb_to_xyz().unwrap(),
            rec2020,
            PRECISE,
            "Rec.2020",
        );

        // SMPTE EG 432-1 (P3-D65).
        let p3_eg432 = [
            [0.4866, 0.2657, 0.1982],
            [0.2290, 0.6917, 0.0793],
            [0.0, 0.0451, 1.0439],
        ];
        assert_matrix(
            RgbSpace::P3_D65.rgb_to_xyz().unwrap(),
            p3_eg432,
            ROUNDED,
            "P3 EG 432-1",
        );
        let p3 = [
            [
                0.486_570_948_648_216,
                0.265_667_693_169_093,
                0.198_217_285_234_362,
            ],
            [
                0.228_974_564_069_749,
                0.691_738_521_836_506,
                0.079_286_914_093_745,
            ],
            [0.0, 0.045_113_381_858_903, 1.043_944_368_900_976],
        ];
        assert_matrix(
            RgbSpace::P3_D65.rgb_to_xyz().unwrap(),
            p3,
            PRECISE,
            "P3-D65",
        );
    }

    #[test]
    fn luminance_row_matches_yuv_coefficients() {
        // The Y row of RGB→XYZ gives the luma coefficients that BT.709 and BT.2020 publish.
        let y709 = RgbSpace::REC709.rgb_to_xyz().unwrap().rows()[1];
        let y2020 = RgbSpace::REC2020.rgb_to_xyz().unwrap().rows()[1];
        for (a, b) in y709.iter().zip([0.2126, 0.7152, 0.0722]) {
            assert!((a - b).abs() < 5.000_1e-5);
        }
        for (a, b) in y2020.iter().zip([0.2627, 0.6780, 0.0593]) {
            assert!((a - b).abs() < 5.000_1e-5);
        }
    }

    #[test]
    fn rgb_to_rgb_matches_published_matrices() {
        // ITU-R BT.2087-0, section 2 (Rec.709 to Rec.2020).
        let bt2087 = [
            [0.6274, 0.3293, 0.0433],
            [0.0691, 0.9195, 0.0114],
            [0.0164, 0.0880, 0.8956],
        ];
        let m = convert(&RgbSpace::REC709, &RgbSpace::REC2020);
        assert_matrix(m, bt2087, ROUNDED, "709→2020 BT.2087");
        let precise = [
            [
                0.627_403_895_934_699,
                0.329_283_038_377_884,
                0.043_313_065_687_417,
            ],
            [
                0.069_097_289_358_232,
                0.919_540_395_075_459,
                0.011_362_315_566_309,
            ],
            [
                0.016_391_438_875_150,
                0.088_013_307_877_226,
                0.895_595_253_247_624,
            ],
        ];
        assert_matrix(m, precise, PRECISE, "709→2020");

        // ITU-R BT.2407-0, section 2 (Rec.2020 to Rec.709).
        let bt2407 = [
            [1.6605, -0.5876, -0.0728],
            [-0.1246, 1.1329, -0.0083],
            [-0.0182, -0.1006, 1.1187],
        ];
        let m = convert(&RgbSpace::REC2020, &RgbSpace::REC709);
        assert_matrix(m, bt2407, ROUNDED, "2020→709 BT.2407");
        let precise = [
            [
                1.660_491_002_108_435,
                -0.587_641_138_788_550,
                -0.072_849_863_319_885,
            ],
            [
                -0.124_550_474_521_591,
                1.132_899_897_125_96,
                -0.008_349_422_604_369,
            ],
            [
                -0.018_150_763_354_905,
                -0.100_578_898_008_007,
                1.118_729_661_362_913,
            ],
        ];
        assert_matrix(m, precise, PRECISE, "2020→709");

        let p3_to_709 = [
            [1.224_940_176_280_561, -0.224_940_176_280_561, 0.0],
            [-0.042_056_954_709_688, 1.042_056_954_709_688, 0.0],
            [
                -0.019_637_554_590_334,
                -0.078_636_045_550_632,
                1.098_273_600_140_966,
            ],
        ];
        let m = convert(&RgbSpace::P3_D65, &RgbSpace::REC709);
        assert_matrix(m, p3_to_709, PRECISE, "P3-D65→709");

        let rec2020_to_p3 = [
            [
                1.343_578_252_584_332,
                -0.282_179_932_754_877,
                -0.061_398_319_829_455,
            ],
            [
                -0.065_297_481_053_670,
                1.075_787_835_693_816,
                -0.010_490_354_640_146,
            ],
            [
                0.002_821_787_497_444,
                -0.019_598_494_045_906,
                1.016_776_706_548_462,
            ],
        ];
        let m = convert(&RgbSpace::REC2020, &RgbSpace::P3_D65);
        assert_matrix(m, rec2020_to_p3, PRECISE, "2020→P3-D65");
    }

    #[test]
    fn conversions_preserve_white_and_invert() {
        let spaces = [RgbSpace::REC709, RgbSpace::REC2020, RgbSpace::P3_D65];
        for a in &spaces {
            let to_xyz = a.rgb_to_xyz().unwrap();
            let white = to_xyz.apply([1.0, 1.0, 1.0]);
            let expected = D65.to_xyz();
            for i in 0..3 {
                assert!((white[i] - expected[i]).abs() < 1e-15);
            }
            for b in &spaces {
                let ab = convert(a, b);
                let ba = convert(b, a);
                assert!((ab * ba).max_abs_diff(&Mat3::IDENTITY) < 1e-14);
                let w = ab.apply([1.0, 1.0, 1.0]);
                assert!(w.iter().all(|v| (v - 1.0).abs() < 1e-14), "{w:?}");
            }
        }
    }

    #[test]
    fn bradford_maps_white_to_white() {
        let from = Chromaticity::new(0.314, 0.351); // DCI white
        let m = bradford_adaptation(from, D65);
        let out = m.apply(from.to_xyz());
        let expected = D65.to_xyz();
        for i in 0..3 {
            assert!((out[i] - expected[i]).abs() < 1e-14);
        }
        assert_eq!(bradford_adaptation(D65, D65), Mat3::IDENTITY);
    }

    #[test]
    fn degenerate_primaries_are_rejected() {
        let collinear = RgbSpace {
            primaries: Primaries {
                red: Chromaticity::new(0.1, 0.1),
                green: Chromaticity::new(0.2, 0.2),
                blue: Chromaticity::new(0.3, 0.3),
            },
            white: D65,
        };
        assert_eq!(collinear.rgb_to_xyz(), None);
        let white_outside = RgbSpace {
            primaries: Primaries::REC709,
            white: Chromaticity::new(0.1, 0.8),
        };
        assert_eq!(white_outside.rgb_to_xyz(), None);
    }

    #[test]
    fn specs_parse_from_json() {
        let named: PrimariesSpec = serde_json::from_str("\"rec2020\"").unwrap();
        assert_eq!(named.resolve(), Primaries::REC2020);
        let custom: PrimariesSpec = serde_json::from_str(
            r#"{"red":{"x":0.64,"y":0.33},"green":{"x":0.3,"y":0.6},"blue":{"x":0.15,"y":0.06}}"#,
        )
        .unwrap();
        assert_eq!(custom.resolve(), Primaries::REC709);
        let white: WhiteSpec = serde_json::from_str("\"d65\"").unwrap();
        assert_eq!(white.resolve(), D65);
        let white: WhiteSpec = serde_json::from_str(r#"{"x":0.3127,"y":0.329}"#).unwrap();
        assert_eq!(white.resolve(), D65);
        assert_eq!(
            NamedPrimaries::from_tag("bt2020"),
            Some(NamedPrimaries::Rec2020)
        );
        assert_eq!(NamedPrimaries::from_tag("unknown"), None);
    }
}
