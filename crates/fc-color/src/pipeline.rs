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
//! 4. [`apply_exposure`] then [`apply_white_balance`]: simple gains. [`apply_look`]
//!    (contrast and saturation) follows them; [`ReferencePipeline`] leaves it out.
//! 5. [`output_transform`]: working space to a Rec.709 display signal, with a highlight
//!    [`Shoulder`] for sources whose signal holds more than diffuse white.
//! 6. Viewer only, [`rec709_to_srgb_display`]: the Rec.709 signal as its reference display
//!    shows it, re-encoded for an sRGB desktop monitor. Export stops at step 5.
//!
//! A shader pipeline mirrors these one by one and is tested against these functions.
//! Creative LUTs are not part of this reference; per the plan, a Rec.709 creative LUT
//! applies after step 5 (and before step 6).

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
/// negative light to 0, roll highlights off with the shoulder (if any), clip to 1, then
/// encode.
pub fn output_transform(rgb: [f64; 3], output: &OutputTransform) -> [f64; 3] {
    let display = output.from_working.apply(rgb).map(|v| {
        let v = v.max(0.0);
        let v = output.shoulder.map_or(v, |s| s.apply(v));
        v.min(1.0)
    });
    output.encoding.from_linear_rgb(display)
}

/// Step 6, for the on-screen viewer: a Rec.709 video signal (values clipped to `[0, 1]`) as
/// a BT.1886 reference display (gamma 2.4, zero black) shows it, re-encoded with the sRGB
/// curve for a desktop monitor.
///
/// Rec.709 video is graded for that 2.4 display. Sent unchanged to an sRGB monitor, whose
/// curve is lower and nearly linear near black, it looks milky: 2% reflectance shows about
/// 2.8 times too bright and 18% grey 1.2 times. Export keeps the step-5 signal.
pub fn rec709_to_srgb_display(rgb: [f64; 3]) -> [f64; 3] {
    rgb.map(|v| {
        crate::transfer::srgb_inverse_eotf(
            crate::transfer::Bt1886::REFERENCE.eotf(v.clamp(0.0, 1.0)),
        )
    })
}

/// A highlight roll-off in display-linear light, applied per channel.
///
/// Light up to `knee` passes unchanged. Above it, a rational curve bends smoothly (same
/// value and slope at the knee) so that scene light `white` lands exactly on display 1.0:
///
/// ```text
/// f(x) = x                              for x ≤ knee
/// f(x) = knee + a · d / (a + d)         for x > knee, d = x − knee,
///        a = (1 − knee)(white − knee) / (white − 1)
/// ```
///
/// Light above `white` clips at 1, where the curve's slope is already close to 0 (0.0012 for
/// Apple Log), so the clip is not visible as an edge. With `white` infinite the curve
/// approaches 1 without reaching it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shoulder {
    /// Display-linear light where the roll-off starts, in `(0, 1)`.
    pub knee: f64,
    /// Scene light that maps to display 1.0; above 1.
    pub white: f64,
}

impl Shoulder {
    /// Knee of the neutral Rec.709 view: 0.6 display-linear, about 79% Rec.709 signal. 18%
    /// grey is untouched; 100% diffuse white shows at about 90% signal.
    pub const VIEW_KNEE: f64 = 0.6;

    /// The curve's scale `a` (see the type docs); the shader receives it precomputed.
    pub fn scale(&self) -> f64 {
        if self.white.is_infinite() {
            1.0 - self.knee
        } else {
            (1.0 - self.knee) * (self.white - self.knee) / (self.white - 1.0)
        }
    }

    /// Applies the roll-off to one display-linear value.
    pub fn apply(&self, x: f64) -> f64 {
        if x <= self.knee {
            return x;
        }
        let a = self.scale();
        // `a − a² / (a + d)` equals `a · d / (a + d)` and stays finite for infinite `d`.
        self.knee + a - a * a / (a + (x - self.knee))
    }

    /// The neutral view's shoulder for a source decoded with `transfer`: one whose nominal
    /// peak signal (1.0) decodes above diffuse white, as camera log curves do, gets a
    /// roll-off that brings that peak to display white. Display-referred curves (Rec.709,
    /// sRGB, BT.1886, linear) peak at 1.0 and get none, so such sources pass through the
    /// neutral view unchanged.
    pub fn for_source(transfer: &TransferCurve) -> Option<Shoulder> {
        let peak = transfer.to_linear(1.0);
        (peak.is_finite() && peak > 1.0 + 1e-6).then_some(Shoulder {
            knee: Shoulder::VIEW_KNEE,
            white: peak,
        })
    }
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
    /// Highlight roll-off before the clip to `[0, 1]`; `None` clips hard.
    pub shoulder: Option<Shoulder>,
    /// Encoding applied after clipping to `[0, 1]`.
    pub encoding: TransferCurve,
}

impl OutputTransform {
    /// Rec.709 video with a hard clip: Rec.709 primaries, BT.709 OETF. A neutral Rec.709
    /// source passes through unchanged. Prefer [`OutputTransform::rec709_view`], which
    /// also handles sources with highlight headroom.
    pub fn rec709() -> Self {
        OutputTransform {
            from_working: rgb_to_rgb_matrix(&WORKING_SPACE, &RgbSpace::REC709)
                .expect("Rec.2020 and Rec.709 are valid spaces"),
            shoulder: None,
            encoding: TransferCurve::Rec709,
        }
    }

    /// The neutral Rec.709 view of a source decoded with `transfer`, as the viewer and
    /// export draw it: [`OutputTransform::rec709`] plus [`Shoulder::for_source`]. A Rec.709
    /// source passes through unchanged; Apple Log looks like a Rec.709 camera's output of
    /// the same scene, with a knee that keeps its highlights instead of clipping them at
    /// diffuse white.
    pub fn rec709_view(transfer: &TransferCurve) -> Self {
        OutputTransform {
            shoulder: Shoulder::for_source(transfer),
            ..OutputTransform::rec709()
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
    /// No change.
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
        let up = apply_look(
            [0.36; 3],
            &Look {
                saturation: 1.0,
                ..look
            },
        );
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
        let output = OutputTransform::rec709_view(&profile.transfer);
        ReferencePipeline::new(profile, yuv, grade, output).unwrap()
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
        // The shoulder keeps 4.0 below white instead of clipping it.
        let shoulder = p.output.shoulder.expect("Apple Log has a shoulder");
        let shown = p.process(codes);
        assert_close(shown, [rec709_oetf(shoulder.apply(4.0)); 3], 1e-12);
        assert!(shown[0] > 0.98 && shown[0] < 0.995, "{shown:?}");
        // The top of the Apple Log signal (P = 1) is display white.
        assert_close(p.process([940.0, 512.0, 512.0]), [1.0; 3], 1e-12);
        // Two stops down brings 4.0 to diffuse white, inside the shoulder.
        let darker = pipeline(
            "apple-log",
            Grade {
                exposure_stops: -2.0,
                ..Grade::NEUTRAL
            },
        );
        assert_close(
            darker.process(codes),
            [rec709_oetf(shoulder.apply(1.0)); 3],
            1e-12,
        );
        // A hard-clip output shows both 4.0 and 1.0 as white.
        let hard = ReferencePipeline {
            output: OutputTransform::rec709(),
            ..p.clone()
        };
        assert_close(hard.process(codes), [1.0; 3], 1e-15);
    }

    #[test]
    fn shoulder_is_smooth_monotonic_and_reaches_white_at_the_source_peak() {
        let peak = AppleLog::PUBLISHED.decode(1.0);
        let s = Shoulder::for_source(&TransferCurve::AppleLog(AppleLog::PUBLISHED)).unwrap();
        assert_eq!(s.white, peak);
        assert!((s.apply(peak) - 1.0).abs() < 1e-15);
        // Identity below the knee, same value and slope at it.
        for x in [0.0, 0.18, 0.5, s.knee] {
            assert_eq!(s.apply(x), x);
        }
        let h = 1e-7;
        let slope = (s.apply(s.knee + h) - s.knee) / h;
        assert!((slope - 1.0).abs() < 1e-6, "{slope}");
        // Monotonic, below 1 until the peak, and nearly flat there.
        let mut last = s.knee;
        for i in 1..=10_000 {
            let x = s.knee + (peak - s.knee) * i as f64 / 10_000.0;
            let y = s.apply(x);
            assert!(y > last && y <= 1.0 + 1e-15, "{x}: {y}");
            last = y;
        }
        let end_slope = (s.apply(peak) - s.apply(peak - h)) / h;
        assert!(end_slope > 0.0 && end_slope < 0.002, "{end_slope}");
        // Diffuse white shows at about 90% Rec.709 signal; grey is untouched.
        let white = rec709_oetf(s.apply(1.0));
        assert!((white - 0.897).abs() < 1e-3, "{white}");
        // Without a finite white point the curve approaches 1 and never overflows.
        let open = Shoulder {
            knee: 0.6,
            white: f64::INFINITY,
        };
        assert!(open.apply(1e6) < 1.0 && open.apply(f64::INFINITY) == 1.0);
    }

    #[test]
    fn srgb_viewer_shows_rec709_as_its_reference_display_does() {
        use crate::transfer::srgb_eotf;
        // The monitor's light equals the BT.1886 display's light for every signal.
        for i in 0..=1000 {
            let s = i as f64 / 1000.0;
            let shown = srgb_eotf(rec709_to_srgb_display([s; 3])[0]);
            assert!((shown - s.powf(2.4)).abs() < 1e-12, "{s}: {shown}");
        }
        // Black, white and out-of-range signals.
        assert_close(
            rec709_to_srgb_display([0.0, 1.0, -0.1]),
            [0.0, 1.0, 0.0],
            1e-15,
        );
        assert!((rec709_to_srgb_display([1.2; 3])[0] - 1.0).abs() < 1e-15);
        // Grey (Rec.709 0.409) is sent darker than the raw signal: 0.376.
        let grey = rec709_to_srgb_display([rec709_oetf(0.18); 3])[0];
        assert!((grey - 0.376).abs() < 1e-3, "{grey}");
    }

    #[test]
    fn display_referred_sources_get_no_shoulder() {
        use crate::transfer::Bt1886;
        for curve in [
            TransferCurve::Linear,
            TransferCurve::Rec709,
            TransferCurve::Srgb,
            TransferCurve::Bt1886(Bt1886 {
                gamma: 2.4,
                black: 0.001,
            }),
        ] {
            assert_eq!(Shoulder::for_source(&curve), None, "{curve:?}");
            assert_eq!(
                OutputTransform::rec709_view(&curve),
                OutputTransform::rec709()
            );
        }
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
        assert_eq!(p.process(codes), output_transform(graded, &p.output));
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
