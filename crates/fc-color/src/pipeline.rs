//! The reference order of operations, one public function per step.
//!
//! ```text
//! Y′CbCr codes ─▶ decode_yuv ─▶ linearize ─▶ to_working ─▶ apply_exposure
//!   ─▶ apply_white_balance ─▶ output_transform ─▶ display R′G′B′
//! ```
//!
//! 1. [`decode_yuv`]: code values to non-linear R′G′B′ (matrix and range).
//! 2. [`linearize`]: the input profile's transfer curve, to scene light.
//! 3. [`to_working`]: the profile's primaries to the working space (scene-linear,
//!    Rec.2020 primaries, D65). Nothing is clipped, so highlights keep their headroom.
//! 4. [`apply_exposure`] then [`apply_white_balance`]: simple gains for now.
//! 5. [`output_transform`]: working space to a Rec.709 display signal.
//!
//! A shader pipeline mirrors these one by one and is tested against
//! [`ReferencePipeline::process`]. Creative LUTs and other looks are not part of this
//! reference yet; per the plan, a Rec.709 creative LUT applies after step 5.

use crate::primaries::{RgbSpace, rgb_to_rgb_matrix};
use crate::profile::{InputProfile, ProfileError};
use crate::transfer::TransferCurve;
use crate::yuv::{YuvFormat, yuv_codes_to_rgb};
use crate::{Mat3, WORKING_SPACE};

/// Step 1: Y′CbCr code values to non-linear R′G′B′ in the source's encoding.
pub fn decode_yuv(codes: [f64; 3], format: &YuvFormat) -> [f64; 3] {
    yuv_codes_to_rgb(codes, format)
}

/// Step 2: non-linear R′G′B′ to linear light with the input profile's curve.
pub fn linearize(rgb: [f64; 3], transfer: &TransferCurve) -> [f64; 3] {
    transfer.to_linear_rgb(rgb)
}

/// Step 3: linear RGB in the profile's primaries to the working space, using
/// [`InputProfile::to_working_matrix`].
pub fn to_working(rgb: [f64; 3], to_working: &Mat3) -> [f64; 3] {
    to_working.apply(rgb)
}

/// Step 4a: exposure in stops; each stop doubles linear light.
pub fn apply_exposure(rgb: [f64; 3], stops: f64) -> [f64; 3] {
    let gain = stops.exp2();
    rgb.map(|v| v * gain)
}

/// Step 4b: white balance as per-channel gains in the working space.
pub fn apply_white_balance(rgb: [f64; 3], gains: [f64; 3]) -> [f64; 3] {
    [rgb[0] * gains[0], rgb[1] * gains[1], rgb[2] * gains[2]]
}

/// Step 5: working space to an output display signal: matrix to the output primaries, clip
/// to `[0, 1]`, then encode.
pub fn output_transform(rgb: [f64; 3], output: &OutputTransform) -> [f64; 3] {
    let display = output.from_working.apply(rgb).map(|v| v.clamp(0.0, 1.0));
    output.encoding.from_linear_rgb(display)
}

/// Grade parameters used by the reference pipeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grade {
    /// Exposure in stops (0 = unchanged).
    pub exposure_stops: f64,
    /// White balance gains for working-space R, G, B (1 = unchanged).
    pub white_balance: [f64; 3],
}

impl Grade {
    /// No change.
    pub const NEUTRAL: Grade = Grade {
        exposure_stops: 0.0,
        white_balance: [1.0; 3],
    };
}

impl Default for Grade {
    fn default() -> Self {
        Grade::NEUTRAL
    }
}

/// How working-space light becomes an output signal.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputTransform {
    /// Working space to output primaries.
    pub from_working: Mat3,
    /// Encoding applied after clipping to `[0, 1]`.
    pub encoding: TransferCurve,
}

impl OutputTransform {
    /// Rec.709 video: Rec.709 primaries, hard clip, BT.709 OETF. A neutral Rec.709 source
    /// passes through unchanged, and Apple Log looks like a Rec.709 camera's output of the
    /// same scene, without highlight roll-off.
    pub fn rec709() -> Self {
        OutputTransform {
            from_working: rgb_to_rgb_matrix(&WORKING_SPACE, &RgbSpace::REC709)
                .expect("Rec.2020 and Rec.709 are valid spaces"),
            encoding: TransferCurve::Rec709,
        }
    }
}

/// The reference pipeline for one source, with its matrices prepared.
#[derive(Debug, Clone, PartialEq)]
pub struct ReferencePipeline {
    /// Y′CbCr decoding (step 1).
    pub yuv: YuvFormat,
    /// Input profile curve (step 2).
    pub transfer: TransferCurve,
    /// Input profile primaries to working space (step 3).
    pub to_working: Mat3,
    /// Exposure and white balance (step 4).
    pub grade: Grade,
    /// Display transform (step 5).
    pub output: OutputTransform,
}

impl ReferencePipeline {
    /// Prepares the pipeline for a source decoded with `yuv` through `profile`.
    pub fn new(
        profile: &InputProfile,
        yuv: YuvFormat,
        grade: Grade,
        output: OutputTransform,
    ) -> Result<Self, ProfileError> {
        Ok(ReferencePipeline {
            yuv,
            transfer: profile.transfer.clone(),
            to_working: profile.to_working_matrix()?,
            grade,
            output,
        })
    }

    /// Scene-linear working-space RGB for one pixel's code values (steps 1 to 4).
    pub fn to_graded_working(&self, codes: [f64; 3]) -> [f64; 3] {
        let rgb = decode_yuv(codes, &self.yuv);
        let linear = linearize(rgb, &self.transfer);
        let working = to_working(linear, &self.to_working);
        let exposed = apply_exposure(working, self.grade.exposure_stops);
        apply_white_balance(exposed, self.grade.white_balance)
    }

    /// The output signal for one pixel's code values (steps 1 to 5).
    pub fn process(&self, codes: [f64; 3]) -> [f64; 3] {
        output_transform(self.to_graded_working(codes), &self.output)
    }
}

/// Luma weights of the working space (Rec.2020), used by saturation.
pub const WORKING_LUMA: [f64; 3] = [0.2627, 0.6780, 0.0593];

/// Primary look controls applied in the working space after exposure and white balance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    /// Contrast as a power around `pivot` in scene-linear light (1 = unchanged).
    pub contrast: f64,
    /// Scene-linear pivot that contrast leaves unchanged (18% grey by default).
    pub pivot: f64,
    /// Saturation around working-space luma (1 = unchanged, 0 = monochrome).
    pub saturation: f64,
}

impl Look {
    pub const NEUTRAL: Look = Look {
        contrast: 1.0,
        pivot: 0.18,
        saturation: 1.0,
    };
}

impl Default for Look {
    fn default() -> Self {
        Look::NEUTRAL
    }
}

/// Step 4c: contrast then saturation in the working space. Negative light (out of gamut)
/// keeps its sign through contrast so nothing flips.
pub fn apply_look(rgb: [f64; 3], look: &Look) -> [f64; 3] {
    let contrasted = if look.contrast == 1.0 {
        rgb
    } else {
        rgb.map(|v| v.signum() * look.pivot * (v.abs() / look.pivot).powf(look.contrast))
    };
    if look.saturation == 1.0 {
        return contrasted;
    }
    let y = contrasted[0] * WORKING_LUMA[0]
        + contrasted[1] * WORKING_LUMA[1]
        + contrasted[2] * WORKING_LUMA[2];
    contrasted.map(|v| y + (v - y) * look.saturation)
}

#[cfg(test)]
mod look_tests {
    use super::*;

    #[test]
    fn neutral_look_is_identity() {
        let rgb = [0.3, 0.18, 0.02];
        assert_eq!(apply_look(rgb, &Look::NEUTRAL), rgb);
    }

    #[test]
    fn contrast_keeps_pivot_and_saturation_keeps_grey() {
        let look = Look {
            contrast: 1.5,
            pivot: 0.18,
            saturation: 0.0,
        };
        let grey = apply_look([0.18; 3], &look);
        for v in grey {
            assert!((v - 0.18).abs() < 1e-12);
        }
        let mono = apply_look([0.5, 0.1, 0.05], &look);
        assert!((mono[0] - mono[1]).abs() < 1e-12 && (mono[1] - mono[2]).abs() < 1e-12);
        let up = apply_look([0.36; 3], &Look { saturation: 1.0, ..look });
        assert!((up[0] - 0.18 * 2f64.powf(1.5)).abs() < 1e-12);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::ProfileRegistry;
    use crate::transfer::{AppleLog, rec709_oetf};
    use crate::yuv::{BitDepth, Range, YuvMatrix, rgb_to_yuv_codes};

    fn assert_close(a: [f64; 3], b: [f64; 3], tol: f64) {
        for i in 0..3 {
            assert!((a[i] - b[i]).abs() <= tol, "{a:?} vs {b:?} (tol {tol:e})");
        }
    }

    fn pipeline(id: &str, grade: Grade) -> ReferencePipeline {
        let registry = ProfileRegistry::with_builtins();
        let profile = registry.get(id).unwrap();
        let yuv = profile.yuv_format(None, None, BitDepth::TEN);
        ReferencePipeline::new(profile, yuv, grade, OutputTransform::rec709()).unwrap()
    }

    /// 10-bit limited-range codes for a neutral Apple Log signal value.
    fn apple_log_grey_codes(reflectance: f64) -> [f64; 3] {
        let p = AppleLog::PUBLISHED.encode(reflectance);
        [64.0 + 876.0 * p, 512.0, 512.0]
    }

    #[test]
    fn rec709_white_and_black_pass_through() {
        let p = pipeline("rec709", Grade::NEUTRAL);
        assert_close(p.process([940.0, 512.0, 512.0]), [1.0; 3], 1e-14);
        assert_close(p.process([64.0, 512.0, 512.0]), [0.0; 3], 1e-14);
    }

    #[test]
    fn rec709_source_is_unchanged_by_a_neutral_grade() {
        let p = pipeline("rec709", Grade::NEUTRAL);
        let format = YuvFormat {
            matrix: YuvMatrix::Bt709,
            range: Range::Limited,
            depth: BitDepth::TEN,
        };
        for rgb in [
            [0.2, 0.5, 0.8],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.05, 0.9, 0.4],
        ] {
            let codes = rgb_to_yuv_codes(rgb, &format);
            assert_close(p.process(codes), rgb, 1e-12);
        }
    }

    #[test]
    fn apple_log_grey_card_lands_on_rec709_grey() {
        let p = pipeline("apple-log", Grade::NEUTRAL);
        let working = p.to_graded_working(apple_log_grey_codes(0.18));
        assert_close(working, [0.18; 3], 1e-12);
        assert_close(
            p.process(apple_log_grey_codes(0.18)),
            [rec709_oetf(0.18); 3],
            1e-12,
        );
    }

    #[test]
    fn highlights_keep_headroom_until_the_output_transform() {
        let p = pipeline("apple-log", Grade::NEUTRAL);
        let codes = apple_log_grey_codes(4.0);
        assert_close(p.to_graded_working(codes), [4.0; 3], 1e-12);
        assert_close(p.process(codes), [1.0; 3], 1e-15);
        // Two stops down brings it back inside the display range.
        let darker = pipeline(
            "apple-log",
            Grade {
                exposure_stops: -2.0,
                ..Grade::NEUTRAL
            },
        );
        assert_close(darker.process(codes), [rec709_oetf(1.0); 3], 1e-12);
    }

    #[test]
    fn exposure_doubles_linear_light_per_stop() {
        let p = pipeline(
            "apple-log",
            Grade {
                exposure_stops: 1.0,
                ..Grade::NEUTRAL
            },
        );
        assert_close(
            p.process(apple_log_grey_codes(0.18)),
            [rec709_oetf(0.36); 3],
            1e-12,
        );
    }

    #[test]
    fn white_balance_gains_apply_in_the_working_space() {
        let grade = Grade {
            exposure_stops: 0.5,
            white_balance: [1.1, 1.0, 0.8],
        };
        let p = pipeline("apple-log", grade);
        let codes = [600.0, 480.0, 530.0];
        // The pipeline equals the steps chained by hand, in the documented order.
        let rgb = decode_yuv(codes, &p.yuv);
        let linear = linearize(rgb, &p.transfer);
        let working = to_working(linear, &p.to_working);
        let graded = apply_white_balance(apply_exposure(working, 0.5), [1.1, 1.0, 0.8]);
        assert_eq!(p.to_graded_working(codes), graded);
        assert_eq!(
            p.process(codes),
            output_transform(graded, &OutputTransform::rec709())
        );
        let neutral = pipeline("apple-log", Grade::NEUTRAL).to_graded_working(codes);
        let gain = 0.5f64.exp2();
        assert_close(
            graded,
            [
                neutral[0] * gain * 1.1,
                neutral[1] * gain,
                neutral[2] * gain * 0.8,
            ],
            1e-15,
        );
    }

    #[test]
    fn rec709_profile_maps_into_the_working_space() {
        let p = pipeline("rec709", Grade::NEUTRAL);
        // Pure Rec.709 red becomes the first column of the BT.2087 matrix.
        let red_codes = rgb_to_yuv_codes([1.0, 0.0, 0.0], &p.yuv);
        let working = p.to_graded_working(red_codes);
        assert_close(working, [0.6274, 0.0691, 0.0164], 5.000_1e-5);
    }
}
