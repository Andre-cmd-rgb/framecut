//! Transfer functions: non-linear signal ↔ linear light, each with an exact inverse.
//!
//! Every curve family has a pair of free functions (or methods on its parameter struct) that
//! a shader mirrors one to one. [`TransferCurve`] is the serializable choice of family plus
//! parameters that input profiles store.
//!
//! Naming: `to_linear` / `decode` go from the encoded signal to linear light, and
//! `from_linear` / `encode` go back. For camera curves (Rec.709 OETF, Apple Log, log
//! families) "linear" means scene light, where 0.18 is an 18% grey card and 1.0 a perfect
//! diffuse white. For display curves (BT.1886, sRGB) it means display light relative to
//! peak white.
//!
//! PQ and HLG are recognized in metadata ([`TaggedTransfer`]) but deliberately not
//! converted yet: sources that use them are flagged as unhandled.

use serde::{Deserialize, Serialize};
use thiserror::Error;

// ---------------------------------------------------------------------------------------
// Rec.709
// ---------------------------------------------------------------------------------------

/// BT.709-6 OETF constants (item 1.2): `V = 1.099 L^0.45 − 0.099` for `L ≥ 0.018`,
/// otherwise `V = 4.5 L`.
const REC709_ALPHA: f64 = 1.099;
const REC709_OFFSET: f64 = 0.099;
const REC709_BETA: f64 = 0.018;
const REC709_SLOPE: f64 = 4.5;
const REC709_EXPONENT: f64 = 0.45;

/// ITU-R BT.709 OETF: scene light to signal.
///
/// The linear segment also covers negative values, so out-of-gamut colors invert cleanly.
pub fn rec709_oetf(l: f64) -> f64 {
    if l < REC709_BETA {
        REC709_SLOPE * l
    } else {
        REC709_ALPHA * l.powf(REC709_EXPONENT) - REC709_OFFSET
    }
}

/// Inverse of [`rec709_oetf`]: signal to scene light.
///
/// The published constants leave a jump at the breakpoint: `rec709_oetf` never produces
/// signals in `[0.081, 0.081248)`. Light → signal → light is exact everywhere; signal →
/// light → signal is exact everywhere except in that unreachable sliver.
pub fn rec709_inverse_oetf(v: f64) -> f64 {
    if v < REC709_SLOPE * REC709_BETA {
        v / REC709_SLOPE
    } else {
        ((v + REC709_OFFSET) / REC709_ALPHA).powf(1.0 / REC709_EXPONENT)
    }
}

// ---------------------------------------------------------------------------------------
// sRGB
// ---------------------------------------------------------------------------------------

/// IEC 61966-2-1 constants: `V = 1.055 L^(1/2.4) − 0.055` for `L > 0.0031308`,
/// otherwise `V = 12.92 L`.
const SRGB_ALPHA: f64 = 1.055;
const SRGB_OFFSET: f64 = 0.055;
const SRGB_BREAK: f64 = 0.003_130_8;
const SRGB_SLOPE: f64 = 12.92;
const SRGB_GAMMA: f64 = 2.4;

/// sRGB EOTF (IEC 61966-2-1): signal to display light.
///
/// The decode breakpoint is `12.92 × 0.0031308` (0.040449936) rather than the rounded
/// 0.04045 so that signal → light → signal is exact everywhere. The published constants
/// overlap by 2.9e-8 at the breakpoint, so light → signal → light differs by at most 2.2e-9
/// in light for `L` just above 0.0031308, and is exact elsewhere.
pub fn srgb_eotf(v: f64) -> f64 {
    if v <= SRGB_SLOPE * SRGB_BREAK {
        v / SRGB_SLOPE
    } else {
        ((v + SRGB_OFFSET) / SRGB_ALPHA).powf(SRGB_GAMMA)
    }
}

/// Inverse of [`srgb_eotf`]: display light to signal.
pub fn srgb_inverse_eotf(l: f64) -> f64 {
    if l <= SRGB_BREAK {
        SRGB_SLOPE * l
    } else {
        SRGB_ALPHA * l.powf(1.0 / SRGB_GAMMA) - SRGB_OFFSET
    }
}

// ---------------------------------------------------------------------------------------
// BT.1886
// ---------------------------------------------------------------------------------------

/// ITU-R BT.1886 reference display EOTF: `L = a · max(V + b, 0)^γ`, with luminance
/// normalized so that peak white is 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Bt1886 {
    /// Exponent; BT.1886 specifies 2.4.
    pub gamma: f64,
    /// Black luminance relative to white (`Lb / Lw`); 0 gives a pure 2.4 power law.
    pub black: f64,
}

impl Default for Bt1886 {
    fn default() -> Self {
        Bt1886::REFERENCE
    }
}

impl Bt1886 {
    /// Gamma 2.4 with zero black level, the usual grading reference.
    pub const REFERENCE: Bt1886 = Bt1886 {
        gamma: 2.4,
        black: 0.0,
    };

    /// `(a, b)` from BT.1886 Annex 1 with `Lw = 1`.
    fn gain_offset(&self) -> (f64, f64) {
        let lb = self.black.powf(1.0 / self.gamma);
        let span = 1.0 - lb;
        (span.powf(self.gamma), lb / span)
    }

    /// Signal to display light. Signals below black clamp to the black level.
    pub fn eotf(&self, v: f64) -> f64 {
        let (a, b) = self.gain_offset();
        a * (v + b).max(0.0).powf(self.gamma)
    }

    /// Display light to signal. Light below zero clamps to zero.
    pub fn inverse_eotf(&self, l: f64) -> f64 {
        let (a, b) = self.gain_offset();
        (l.max(0.0) / a).powf(1.0 / self.gamma) - b
    }

    fn validate(&self) -> Result<(), CurveError> {
        finite("gamma", self.gamma)?;
        finite("black", self.black)?;
        if self.gamma <= 0.0 {
            return Err(CurveError::Invalid("bt1886 gamma must be positive"));
        }
        if !(0.0..1.0).contains(&self.black) {
            return Err(CurveError::Invalid("bt1886 black must be in [0, 1)"));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Apple Log
// ---------------------------------------------------------------------------------------

/// Apple Log: a log2 curve with a quadratic toe, from scene reflectance `R` to encoded
/// value `P`.
///
/// ```text
/// P = γ · log2(R + β) + δ     for R ≥ Rt
/// P = c · (R − R0)²           for R0 ≤ R < Rt
/// P = 0                       for R < R0
/// ```
///
/// Source: Apple Inc., *Apple Log Profile White Paper* (2023),
/// <https://developer.apple.com/download/all/?q=Apple%20log%20profile> (Apple Account
/// sign-in). The constants in [`AppleLog::PUBLISHED`] are cross-checked against the ACES
/// IDT Apple ships
/// (<https://github.com/ampas/aces-dev/blob/528c78fe2c0f4e7eb322581e98aba05de79466cb/transforms/ctl/idt/vendorSupplied/apple/IDT.Apple.AppleLog_BT2020.ctl>)
/// and colour-science's implementation, whose doctest maps 0.18 to 0.4882724585.
///
/// `P` is the normalized signal after the Y′CbCr matrix and range expansion, so the file's
/// range tag decides its code values. The paper quotes code values on the full 0–1023
/// scale of `P` (18% grey is 500). iPhone files are captured in video-range pixel formats
/// and tagged limited range, so in the file `P = 0` is 10-bit code 64, 18% grey is code
/// 492 and `P = 1` (reflectance 12.0) is code 940. The camera also writes super-whites
/// above 940 (`P > 1`); they decode on the log segment, up to reflectance 25.9 at code
/// 1023. `tests/apple_log.rs` checks this curve against the paper over every 10-bit code,
/// and `testdata/apple-log.md` records the sources and what real footage shows.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppleLog {
    /// Reflectance where the toe reaches zero (`R0`).
    pub r0: f64,
    /// Breakpoint between toe and log segment (`Rt`).
    pub rt: f64,
    /// Toe scale (`c`).
    pub c: f64,
    /// Log offset (`β`).
    pub beta: f64,
    /// Log slope (`γ`).
    pub gamma: f64,
    /// Log offset in the encoded domain (`δ`).
    pub delta: f64,
}

impl AppleLog {
    /// The constants from Apple's white paper.
    pub const PUBLISHED: AppleLog = AppleLog {
        r0: -0.056_410_88,
        rt: 0.01,
        c: 47.287_112_36,
        beta: 0.009_640_52,
        gamma: 0.085_504_79,
        delta: 0.693_369_45,
    };

    /// Encoded value at the breakpoint, `Pt = c · (Rt − R0)²`, as Apple and ACES define it.
    pub fn encoded_break(&self) -> f64 {
        self.c * (self.rt - self.r0).powi(2)
    }

    /// Scene reflectance to encoded value.
    pub fn encode(&self, r: f64) -> f64 {
        if r >= self.rt {
            self.gamma * (r + self.beta).log2() + self.delta
        } else if r >= self.r0 {
            self.c * (r - self.r0).powi(2)
        } else {
            0.0
        }
    }

    /// Encoded value to scene reflectance. Values below 0 decode to `R0`.
    ///
    /// The rounded constants leave a 2.7e-9 jump at `Rt`, so reflectance → encoded →
    /// reflectance is exact for every `R ≥ R0`, and encoded → reflectance → encoded is
    /// exact except for `P` within 2.7e-9 above [`AppleLog::encoded_break`].
    pub fn decode(&self, p: f64) -> f64 {
        if p >= self.encoded_break() {
            ((p - self.delta) / self.gamma).exp2() - self.beta
        } else if p >= 0.0 {
            (p / self.c).sqrt() + self.r0
        } else {
            self.r0
        }
    }

    fn validate(&self) -> Result<(), CurveError> {
        for (name, value) in [
            ("r0", self.r0),
            ("rt", self.rt),
            ("c", self.c),
            ("beta", self.beta),
            ("gamma", self.gamma),
            ("delta", self.delta),
        ] {
            finite(name, value)?;
        }
        if self.c <= 0.0 || self.gamma <= 0.0 {
            return Err(CurveError::Invalid(
                "apple_log c and gamma must be positive",
            ));
        }
        if self.rt <= self.r0 || self.rt + self.beta <= 0.0 {
            return Err(CurveError::Invalid(
                "apple_log needs r0 < rt and rt + beta > 0",
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Generic log with a linear toe
// ---------------------------------------------------------------------------------------

/// A log10 curve with a linear toe, in the parameterization ARRI uses for LogC3:
///
/// ```text
/// V = c · log10(a · L + b) + d    for L > cut
/// V = e · L + f                   for L ≤ cut
/// ```
///
/// Many camera curves fit this form with the right constants (for example Sony S-Log3,
/// Panasonic V-Log, ARRI LogC3, Fujifilm F-Log), so supporting one of them should only
/// need a profile file. Verify each new profile against the manufacturer's reference
/// patches.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogLinearToe {
    /// Linear breakpoint.
    pub cut: f64,
    /// Linear scale inside the log.
    pub a: f64,
    /// Linear offset inside the log.
    pub b: f64,
    /// Log slope.
    pub c: f64,
    /// Encoded offset of the log segment.
    pub d: f64,
    /// Toe slope.
    pub e: f64,
    /// Toe offset.
    pub f: f64,
}

impl LogLinearToe {
    /// Encoded value at the breakpoint (end of the toe).
    pub fn encoded_break(&self) -> f64 {
        self.e * self.cut + self.f
    }

    /// Scene light to encoded value.
    pub fn encode(&self, l: f64) -> f64 {
        if l > self.cut {
            self.c * (self.a * l + self.b).log10() + self.d
        } else {
            self.e * l + self.f
        }
    }

    /// Encoded value to scene light.
    pub fn decode(&self, v: f64) -> f64 {
        if v > self.encoded_break() {
            (10f64.powf((v - self.d) / self.c) - self.b) / self.a
        } else {
            (v - self.f) / self.e
        }
    }

    fn validate(&self) -> Result<(), CurveError> {
        for (name, value) in [
            ("cut", self.cut),
            ("a", self.a),
            ("b", self.b),
            ("c", self.c),
            ("d", self.d),
            ("e", self.e),
            ("f", self.f),
        ] {
            finite(name, value)?;
        }
        if self.a <= 0.0 || self.c <= 0.0 || self.e <= 0.0 {
            return Err(CurveError::Invalid(
                "log_linear_toe a, c and e must be positive",
            ));
        }
        if self.a * self.cut + self.b <= 0.0 {
            return Err(CurveError::Invalid("log_linear_toe needs a · cut + b > 0"));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// 1D table
// ---------------------------------------------------------------------------------------

/// A sampled decode curve: `values[i]` is the linear light for the encoded value
/// `i / (len − 1)`. Linear interpolation between samples, linear extrapolation beyond the
/// ends. Values must be strictly increasing, which makes the inverse exact too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferTable {
    /// Linear light at evenly spaced encoded values from 0 to 1.
    pub values: Vec<f64>,
}

impl TransferTable {
    fn segments(&self) -> usize {
        self.values.len() - 1
    }

    /// Encoded value to linear light. NaN for a table with fewer than 2 values (which
    /// validation rejects).
    pub fn decode(&self, v: f64) -> f64 {
        if self.values.len() < 2 {
            return f64::NAN;
        }
        let n = self.segments();
        let t = v * n as f64;
        // The float-to-int cast saturates (NaN gives 0), so the index is always in range.
        let i = (t.floor().max(0.0) as usize).min(n - 1);
        let (lo, hi) = (self.values[i], self.values[i + 1]);
        lo + (t - i as f64) * (hi - lo)
    }

    /// Linear light to encoded value. NaN for a table with fewer than 2 values.
    pub fn encode(&self, l: f64) -> f64 {
        if self.values.len() < 2 {
            return f64::NAN;
        }
        let n = self.segments();
        // Segment i spans values[i]..values[i + 1]; pick the first one whose end is ≥ l,
        // clamped to the first and last segment for extrapolation.
        let i = self.values[1..n].partition_point(|&end| end < l);
        let (lo, hi) = (self.values[i], self.values[i + 1]);
        (i as f64 + (l - lo) / (hi - lo)) / n as f64
    }

    fn validate(&self) -> Result<(), CurveError> {
        if self.values.len() < 2 {
            return Err(CurveError::Invalid("table needs at least 2 values"));
        }
        if self.values.iter().any(|v| !v.is_finite()) {
            return Err(CurveError::NonFinite("values"));
        }
        if self.values.windows(2).any(|w| w[1] <= w[0]) {
            return Err(CurveError::Invalid(
                "table values must be strictly increasing",
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Curve choice
// ---------------------------------------------------------------------------------------

/// A transfer curve family plus its parameters, as stored in input profiles.
///
/// Serialized with a `family` tag, for example `{"family": "rec709"}` or
/// `{"family": "apple_log", "r0": -0.05641088, ...}`. Adding a family means adding a variant,
/// its CPU reference here, a shader function and reference patches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "family", rename_all = "snake_case")]
pub enum TransferCurve {
    /// Already linear.
    Linear,
    /// ITU-R BT.709 OETF ([`rec709_oetf`]). Decoding gives scene light.
    Rec709,
    /// sRGB ([`srgb_eotf`]). Decoding gives display light.
    Srgb,
    /// ITU-R BT.1886 display EOTF. Decoding gives display light.
    Bt1886(Bt1886),
    /// Apple Log ([`AppleLog`]). Decoding gives scene light.
    AppleLog(AppleLog),
    /// Log10 with a linear toe ([`LogLinearToe`]). Decoding gives scene light.
    LogLinearToe(LogLinearToe),
    /// A sampled decode curve ([`TransferTable`]).
    Table(TransferTable),
}

impl TransferCurve {
    /// Encoded signal to linear light.
    pub fn to_linear(&self, v: f64) -> f64 {
        match self {
            TransferCurve::Linear => v,
            TransferCurve::Rec709 => rec709_inverse_oetf(v),
            TransferCurve::Srgb => srgb_eotf(v),
            TransferCurve::Bt1886(p) => p.eotf(v),
            TransferCurve::AppleLog(p) => p.decode(v),
            TransferCurve::LogLinearToe(p) => p.decode(v),
            TransferCurve::Table(t) => t.decode(v),
        }
    }

    /// Linear light to encoded signal.
    pub fn from_linear(&self, l: f64) -> f64 {
        match self {
            TransferCurve::Linear => l,
            TransferCurve::Rec709 => rec709_oetf(l),
            TransferCurve::Srgb => srgb_inverse_eotf(l),
            TransferCurve::Bt1886(p) => p.inverse_eotf(l),
            TransferCurve::AppleLog(p) => p.encode(l),
            TransferCurve::LogLinearToe(p) => p.encode(l),
            TransferCurve::Table(t) => t.encode(l),
        }
    }

    /// Applies [`TransferCurve::to_linear`] to each channel.
    pub fn to_linear_rgb(&self, rgb: [f64; 3]) -> [f64; 3] {
        rgb.map(|v| self.to_linear(v))
    }

    /// Applies [`TransferCurve::from_linear`] to each channel.
    pub fn from_linear_rgb(&self, rgb: [f64; 3]) -> [f64; 3] {
        rgb.map(|l| self.from_linear(l))
    }

    /// Checks that the parameters are finite and the curve is invertible.
    pub fn validate(&self) -> Result<(), CurveError> {
        match self {
            TransferCurve::Linear | TransferCurve::Rec709 | TransferCurve::Srgb => Ok(()),
            TransferCurve::Bt1886(p) => p.validate(),
            TransferCurve::AppleLog(p) => p.validate(),
            TransferCurve::LogLinearToe(p) => p.validate(),
            TransferCurve::Table(t) => t.validate(),
        }
    }
}

/// Why a curve's parameters were rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CurveError {
    /// A parameter is NaN or infinite.
    #[error("transfer parameter `{0}` must be finite")]
    NonFinite(&'static str),
    /// Parameters are finite but describe an unusable curve.
    #[error("{0}")]
    Invalid(&'static str),
}

fn finite(name: &'static str, value: f64) -> Result<(), CurveError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(CurveError::NonFinite(name))
    }
}

// ---------------------------------------------------------------------------------------
// Metadata tags
// ---------------------------------------------------------------------------------------

/// HDR transfers that Framecut recognizes but does not convert yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnhandledTransfer {
    /// SMPTE ST 2084 perceptual quantizer (HDR10, Dolby Vision).
    Pq,
    /// ARIB STD-B67 / ITU-R BT.2100 hybrid log-gamma.
    Hlg,
}

/// What a container's transfer tag says about the source.
#[derive(Debug, Clone, PartialEq)]
pub enum TaggedTransfer {
    /// A transfer this crate can decode.
    Handled(TransferCurve),
    /// A recognized HDR transfer that is not supported yet: flag the source as unhandled.
    Unhandled(UnhandledTransfer),
    /// Missing, unspecified or unrecognized: suggest a profile from other hints.
    Unknown,
}

impl TaggedTransfer {
    /// Classifies a transfer tag using FFmpeg / H.273 names (`bt709`, `smpte2084`,
    /// `arib-std-b67`, `iec61966-2-1`, `unknown`, ...). `None` means no tag.
    pub fn from_tag(tag: Option<&str>) -> Self {
        let Some(tag) = tag else {
            return TaggedTransfer::Unknown;
        };
        match tag.trim().to_ascii_lowercase().as_str() {
            // BT.601, BT.709 and BT.2020 SDR share the same OETF (BT.2020 12-bit uses
            // slightly more precise constants; the difference is below 3e-4).
            "bt709" | "smpte170m" | "bt601" | "bt2020-10" | "bt2020_10bit" | "bt2020-12"
            | "bt2020_12bit" => TaggedTransfer::Handled(TransferCurve::Rec709),
            "iec61966-2-1" | "iec61966_2_1" | "srgb" => {
                TaggedTransfer::Handled(TransferCurve::Srgb)
            }
            "linear" => TaggedTransfer::Handled(TransferCurve::Linear),
            "smpte2084" | "pq" => TaggedTransfer::Unhandled(UnhandledTransfer::Pq),
            "arib-std-b67" | "hlg" => TaggedTransfer::Unhandled(UnhandledTransfer::Hlg),
            _ => TaggedTransfer::Unknown,
        }
    }

    /// The unhandled HDR transfer, if this is one.
    pub fn unhandled(&self) -> Option<UnhandledTransfer> {
        match self {
            TaggedTransfer::Unhandled(u) => Some(*u),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Evenly spaced samples from `lo` to `hi` inclusive.
    fn sweep(lo: f64, hi: f64, n: usize) -> impl Iterator<Item = f64> {
        (0..=n).map(move |i| lo + (hi - lo) * i as f64 / n as f64)
    }

    fn rel_close(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol * b.abs().max(1e-3)
    }

    #[test]
    fn rec709_round_trips() {
        for l in sweep(-0.1, 4.0, 20_000) {
            let back = rec709_inverse_oetf(rec709_oetf(l));
            assert!(rel_close(back, l, 1e-14), "L {l}: {back}");
        }
        let gap = rec709_oetf(REC709_BETA);
        for v in sweep(-0.1, 1.2, 20_000).filter(|v| !(0.081..gap).contains(v)) {
            let back = rec709_oetf(rec709_inverse_oetf(v));
            assert!(rel_close(back, v, 1e-14), "V {v}: {back}");
        }
    }

    #[test]
    fn rec709_reference_points() {
        assert_eq!(rec709_oetf(0.0), 0.0);
        assert!((rec709_oetf(1.0) - 1.0).abs() < 1e-15);
        // 18% grey encodes to 0.409 (about 40.9% / 10-bit code 422 in limited range).
        assert!((rec709_oetf(0.18) - 0.409_007_728_864_150_4).abs() < 1e-12);
        assert_eq!(rec709_oetf(0.01), 0.045);
        let gap = rec709_oetf(REC709_BETA) - REC709_SLOPE * REC709_BETA;
        assert!(gap > 0.0 && gap < 2.5e-4, "documented jump: {gap}");
    }

    #[test]
    fn srgb_round_trips() {
        for v in sweep(-0.1, 1.2, 20_000) {
            let back = srgb_inverse_eotf(srgb_eotf(v));
            assert!(rel_close(back, v, 1e-14), "V {v}: {back}");
        }
        for l in sweep(-0.1, 2.0, 20_000) {
            let back = srgb_eotf(srgb_inverse_eotf(l));
            let tol = if (SRGB_BREAK..SRGB_BREAK + 3e-9).contains(&l) {
                2.3e-9
            } else {
                1e-14
            };
            assert!((back - l).abs() <= tol * l.abs().max(1e-3), "L {l}: {back}");
        }
        // The documented overlap just above the breakpoint stays within 2.3e-9.
        let l = SRGB_BREAK + 1e-9;
        assert!((srgb_eotf(srgb_inverse_eotf(l)) - l).abs() < 2.3e-9);
    }

    #[test]
    fn srgb_reference_points() {
        assert_eq!(srgb_eotf(0.0), 0.0);
        assert!((srgb_eotf(1.0) - 1.0).abs() < 1e-15);
        // Mid-grey: signal 0.5 is 21.4% display light.
        assert!((srgb_eotf(0.5) - 0.214_041_140_482_232_6).abs() < 1e-12);
        assert!((srgb_inverse_eotf(0.18) - 0.461_356_129_500_441_9).abs() < 1e-12);
    }

    #[test]
    fn bt1886_reference_and_round_trip() {
        let p = Bt1886::REFERENCE;
        assert_eq!(p.eotf(0.0), 0.0);
        assert_eq!(p.eotf(1.0), 1.0);
        assert!((p.eotf(0.5) - 0.5f64.powf(2.4)).abs() < 1e-16);
        let raised = Bt1886 {
            gamma: 2.4,
            black: 0.001,
        };
        assert!((raised.eotf(0.0) - 0.001).abs() < 1e-15);
        assert!((raised.eotf(1.0) - 1.0).abs() < 1e-15);
        for curve in [p, raised] {
            for v in sweep(0.0, 1.2, 10_000) {
                let back = curve.inverse_eotf(curve.eotf(v));
                assert!((back - v).abs() < 1e-14, "V {v}: {back}");
            }
        }
    }

    #[test]
    fn apple_log_reference_points() {
        let p = AppleLog::PUBLISHED;
        // 18% grey (colour-science doctest: 0.4882724585...).
        assert!((p.encode(0.18) - 0.488_272_458_526_867_6).abs() < 1e-12);
        assert!((p.decode(0.488_272_458_526_867_6) - 0.18).abs() < 1e-12);
        // Derived from the published formula: R0 encodes to 0, black (R = 0) to 0.1505,
        // and the top of the signal (P = 1) holds reflectance 12.0, about 6 stops over grey.
        assert_eq!(p.encode(p.r0), 0.0);
        assert_eq!(p.encode(-1.0), 0.0);
        assert!((p.encode(0.0) - 0.150_476_452_300_912_5).abs() < 1e-12);
        assert!((p.decode(1.0) - 12.000_002_102_815_7).abs() < 1e-9);
        assert_eq!(p.decode(-0.5), p.r0);
    }

    #[test]
    fn apple_log_is_continuous_at_the_breakpoint() {
        let p = AppleLog::PUBLISHED;
        let toe = p.c * (p.rt - p.r0).powi(2);
        let log = p.gamma * (p.rt + p.beta).log2() + p.delta;
        assert!((toe - log).abs() < 3e-9, "value jump {:e}", toe - log);
        // The slopes match too (C1), to the precision of the 8-digit constants.
        let toe_slope = 2.0 * p.c * (p.rt - p.r0);
        let log_slope = p.gamma / ((p.rt + p.beta) * std::f64::consts::LN_2);
        assert!((toe_slope - log_slope).abs() / log_slope < 1e-7);
        // Decoding just either side of the break lands just either side of Rt.
        let pt = p.encoded_break();
        assert!((p.decode(pt) - p.rt).abs() < 1e-9);
        assert!((p.decode(pt - 1e-12) - p.rt).abs() < 1e-9);
    }

    #[test]
    fn apple_log_round_trips() {
        let p = AppleLog::PUBLISHED;
        for r in sweep(p.r0, 12.0, 50_000) {
            let back = p.decode(p.encode(r));
            assert!(
                (back - r).abs() <= 1e-13 * r.abs().max(1.0),
                "R {r}: {back}"
            );
        }
        let pt = p.encoded_break();
        for v in sweep(0.0, 1.1, 50_000).filter(|v| !(pt..pt + 3e-9).contains(v)) {
            let back = p.encode(p.decode(v));
            assert!((back - v).abs() < 1e-13, "P {v}: {back}");
        }
    }

    #[test]
    fn s_log3_fits_log_linear_toe() {
        // Sony's S-Log3 (Technical Summary for S-Gamut3.Cine/S-Log3) rewritten in this
        // family. Reference code values: 0% → 95, 18% → 420, 90% → 598 (10-bit, /1023).
        let s = 261.5 / 1023.0;
        let curve = LogLinearToe {
            cut: 0.011_25,
            a: 1.0,
            b: 0.01,
            c: s,
            d: (420.0 - 261.5 * 0.19f64.log10()) / 1023.0,
            e: (171.210_294_692_9 - 95.0) / 0.011_25 / 1023.0,
            f: 95.0 / 1023.0,
        };
        curve.validate().unwrap();
        assert!((curve.encode(0.0) * 1023.0 - 95.0).abs() < 1e-9);
        assert!((curve.encode(0.18) * 1023.0 - 420.0).abs() < 1e-9);
        assert_eq!((curve.encode(0.9) * 1023.0).round(), 598.0);
        // Continuous at the cut to the precision of Sony's constant.
        let jump =
            curve.c * (curve.a * curve.cut + curve.b).log10() + curve.d - curve.encoded_break();
        assert!(jump.abs() < 1e-9, "{jump:e}");
        for l in sweep(-0.01, 30.0, 20_000) {
            assert!((curve.decode(curve.encode(l)) - l).abs() < 1e-12 * l.abs().max(1.0));
        }
    }

    #[test]
    fn table_is_exact_inverse() {
        let t = TransferTable {
            values: vec![-0.01, 0.0, 0.05, 0.18, 0.5, 1.0, 4.0],
        };
        t.validate().unwrap();
        let n = (t.values.len() - 1) as f64;
        for (i, &v) in t.values.iter().enumerate() {
            assert_eq!(t.decode(i as f64 / n), v);
        }
        for v in sweep(-0.2, 1.2, 10_000) {
            let back = t.encode(t.decode(v));
            assert!((back - v).abs() < 1e-14, "V {v}: {back}");
        }
        for l in sweep(-0.5, 6.0, 10_000) {
            let back = t.decode(t.encode(l));
            assert!((back - l).abs() < 1e-13, "L {l}: {back}");
        }
        assert!(
            TransferTable {
                values: vec![0.0, 0.5, 0.5]
            }
            .validate()
            .is_err()
        );
        assert!(TransferTable { values: vec![0.0] }.validate().is_err());
        // Unvalidated tables (built in code or deserialized directly) must not panic.
        for values in [vec![], vec![0.5]] {
            let t = TransferTable { values };
            assert!(t.decode(0.5).is_nan() && t.encode(0.5).is_nan());
        }
    }

    #[test]
    fn curves_serialize_with_family_tag() {
        let json = r#"{"family":"apple_log","r0":-0.05641088,"rt":0.01,"c":47.28711236,"beta":0.00964052,"gamma":0.08550479,"delta":0.69336945}"#;
        let curve: TransferCurve = serde_json::from_str(json).unwrap();
        assert_eq!(curve, TransferCurve::AppleLog(AppleLog::PUBLISHED));
        let back: TransferCurve =
            serde_json::from_str(&serde_json::to_string(&curve).unwrap()).unwrap();
        assert_eq!(back, curve);

        let rec709: TransferCurve = serde_json::from_str(r#"{"family":"rec709"}"#).unwrap();
        assert_eq!(rec709, TransferCurve::Rec709);
        let bt1886: TransferCurve = serde_json::from_str(r#"{"family":"bt1886"}"#).unwrap();
        assert_eq!(bt1886, TransferCurve::Bt1886(Bt1886::REFERENCE));
        let table: TransferCurve =
            serde_json::from_str(r#"{"family":"table","values":[0,0.5,1]}"#).unwrap();
        assert_eq!(table.to_linear(0.25), 0.25);

        // Typos in parameter names are errors, not silent defaults.
        let typo = r#"{"family":"apple_log","r0":-0.05641088,"rt":0.01,"c":47.28711236,"beta":0.00964052,"gama":0.08550479,"delta":0.69336945}"#;
        assert!(serde_json::from_str::<TransferCurve>(typo).is_err());
        assert!(
            serde_json::from_str::<TransferCurve>(r#"{"family":"bt1886","gamm":2.2}"#).is_err()
        );
        assert!(serde_json::from_str::<TransferCurve>(r#"{"family":"s_log9"}"#).is_err());
    }

    #[test]
    fn transfer_tags_classify() {
        let h = |t: &str| TaggedTransfer::from_tag(Some(t));
        assert_eq!(h("bt709"), TaggedTransfer::Handled(TransferCurve::Rec709));
        assert_eq!(
            h("iec61966-2-1"),
            TaggedTransfer::Handled(TransferCurve::Srgb)
        );
        assert_eq!(
            h("smpte2084"),
            TaggedTransfer::Unhandled(UnhandledTransfer::Pq)
        );
        assert_eq!(
            h("arib-std-b67"),
            TaggedTransfer::Unhandled(UnhandledTransfer::Hlg)
        );
        assert_eq!(h("unknown"), TaggedTransfer::Unknown);
        assert_eq!(TaggedTransfer::from_tag(None), TaggedTransfer::Unknown);
        assert_eq!(h("ARIB-STD-B67").unhandled(), Some(UnhandledTransfer::Hlg));
        assert_eq!(h("bt709").unhandled(), None);
    }
}
