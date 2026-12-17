//! Apple Log, checked against Apple's published definition and, when present, Apple's own
//! Apple Log → Rec.709 LUT. Sources and reference values: `testdata/apple-log.md`.
//!
//! The curve is written out again here from the white paper, independently of
//! `fc_color::transfer`, and compared with the built-in `apple-log` profile (its JSON
//! constants included) over every 10-bit code a limited-range file can hold.
//!
//! Apple's LUT needs an Apple Account to download, so it is never in the repository. Point
//! `FRAMECUT_APPLE_LOG_LUT` at the Apple Log → Rec.709 `.cube` from Apple's zip to run the
//! comparison; without it that test returns early, without failing.

use fc_color::pipeline::{apply_exposure, decode_yuv, linearize, output_transform, to_working};
use fc_color::transfer::rec709_oetf;
use fc_color::{
    BitDepth, CubeLut, Grade, InputProfile, Interpolation, Lut3d, Mat3, OutputTransform,
    ProfileRegistry, Range, ReferencePipeline, RgbSpace, Shoulder, TransferCurve, YuvFormat,
    YuvMatrix, rgb_to_rgb_matrix,
};

/// Apple Log as the white paper defines it, from scene reflectance `R` to the normalized
/// signal `P`.
mod paper {
    pub const R0: f64 = -0.05641088;
    pub const RT: f64 = 0.01;
    pub const C: f64 = 47.28711236;
    pub const BETA: f64 = 0.00964052;
    pub const GAMMA: f64 = 0.08550479;
    pub const DELTA: f64 = 0.69336945;

    /// `Pt = c · (Rt − R0)²`, where decoding switches from the toe to the log segment.
    pub fn pt() -> f64 {
        C * (RT - R0) * (RT - R0)
    }

    pub fn encode(r: f64) -> f64 {
        if r >= RT {
            GAMMA * (r + BETA).log2() + DELTA
        } else if r >= R0 {
            C * (r - R0) * (r - R0)
        } else {
            0.0
        }
    }

    pub fn decode(p: f64) -> f64 {
        if p >= pt() {
            2f64.powf((p - DELTA) / GAMMA) - BETA
        } else if p >= 0.0 {
            (p / C).sqrt() + R0
        } else {
            R0
        }
    }
}

/// 10-bit limited range ("video range"), the range iPhone Apple Log files are tagged with
/// and captured in: Y′ 64–940 is `P` 0–1, Cb/Cr 64–960 around 512.
const LIMITED: YuvFormat = YuvFormat {
    matrix: YuvMatrix::Bt2020Ncl,
    range: Range::Limited,
    depth: BitDepth::TEN,
};

fn apple_log() -> InputProfile {
    ProfileRegistry::with_builtins()
        .get("apple-log")
        .expect("apple-log is built in")
        .clone()
}

/// The neutral view (no grade, no look) of an Apple Log file tagged like the iPhone's.
fn view() -> ReferencePipeline {
    let profile = apple_log();
    let yuv = profile.yuv_format(
        Some(YuvMatrix::Bt2020Ncl),
        Some(Range::Limited),
        BitDepth::TEN,
    );
    assert_eq!(yuv, LIMITED);
    let output = OutputTransform::rec709_view(&profile.transfer);
    ReferencePipeline::new(&profile, yuv, Grade::NEUTRAL, output).unwrap()
}

fn rel_err(a: f64, b: f64) -> f64 {
    (a - b).abs() / b.abs().max(1e-9)
}

#[test]
fn decode_matches_the_paper_for_every_10_bit_code() {
    let profile = apple_log();
    let curve = &profile.transfer;
    // Every code a 10-bit file can hold, in sixteenths so the toe/log switch at
    // Pt ≈ 0.2086 (code 246.7) and black (R = 0, code 195.8) are covered closely: sub-blacks
    // below 64 decode to R0, super-whites above 940 continue the log segment.
    let view = view();
    let mut worst = 0.0f64;
    for i in 0..=1023 * 16 {
        let code = f64::from(i) / 16.0;
        let rgb = decode_yuv([code, 512.0, 512.0], &LIMITED);
        let p = (code - 64.0) / 876.0;
        for v in rgb {
            assert!((v - p).abs() < 1e-15, "code {code}: P {v} vs {p}");
        }
        let expected = paper::decode(p);
        for got in [
            curve.to_linear(p),
            view.to_graded_working([code, 512.0, 512.0])[1],
        ] {
            let err = rel_err(got, expected);
            worst = worst.max(err);
            assert!(
                err < 1e-6,
                "code {code} (P {p}): R {got} vs paper {expected}"
            );
        }
    }
    assert!(worst < 1e-12, "worst relative error {worst:e}");
    // Sub-blacks hold R0; the top code holds 25.9 times diffuse white, 7.17 stops over grey.
    assert_eq!(curve.to_linear(-64.0 / 876.0), paper::R0);
    let top = curve.to_linear((1023.0 - 64.0) / 876.0);
    assert!((top - 25.879).abs() < 1e-3, "{top}");

    // Encoding agrees too, across the negative toe, the break and past P = 1.
    for i in 0..=200_000 {
        let r = -0.1 + 30.0 * f64::from(i) / 200_000.0;
        let (got, expected) = (curve.from_linear(r), paper::encode(r));
        assert!(
            (got - expected).abs() <= 1e-6 * expected.abs().max(1e-6),
            "R {r}: {got} vs {expected}"
        );
    }
}

#[test]
fn toe_and_log_segments_meet_at_rt() {
    let curve = apple_log().transfer;
    // Value and slope match where the toe hands over to the log segment, to the precision
    // of the paper's eight-digit constants.
    let toe = paper::C * (paper::RT - paper::R0).powi(2);
    let log = paper::GAMMA * (paper::RT + paper::BETA).log2() + paper::DELTA;
    assert!(rel_err(toe, log) < 1e-6, "value: toe {toe} vs log {log}");
    let toe_slope = 2.0 * paper::C * (paper::RT - paper::R0);
    let log_slope = paper::GAMMA / ((paper::RT + paper::BETA) * std::f64::consts::LN_2);
    assert!(
        rel_err(toe_slope, log_slope) < 1e-6,
        "slope: {toe_slope} vs {log_slope}"
    );
    // Decoding is continuous across Pt within that precision.
    let pt = paper::pt();
    let below = curve.to_linear(pt - 1e-12);
    let above = curve.to_linear(pt);
    assert!(rel_err(below, paper::RT) < 1e-6 && rel_err(above, paper::RT) < 1e-6);

    // Encode then decode returns every reflectance from R0 to past the top code.
    for i in 0..=100_000 {
        let r = paper::R0 + (26.0 - paper::R0) * f64::from(i) / 100_000.0;
        let back = curve.to_linear(curve.from_linear(r));
        assert!(
            (back - r).abs() <= 1e-12 * r.abs().max(1.0),
            "R {r}: {back}"
        );
    }
    // And every 10-bit code survives decode then encode.
    for code in 0..=1023 {
        let p = (f64::from(code) - 64.0) / 876.0;
        let back = curve.from_linear(curve.to_linear(p));
        let expected = p.max(0.0);
        assert!(
            (back - expected).abs() < 1e-12,
            "code {code}: P {p} → {back}"
        );
    }
}

#[test]
fn paper_reference_points() {
    let curve = apple_log().transfer;
    // The paper states code values on the full 0–1023 scale of P: 18% grey is code 500.
    // 0%, 90% and 1200% follow from its formula; secondary sources quote them as P 0.150,
    // 0.682 and 1.0. 1200% reflectance is the top of the nominal signal.
    for (reflectance, paper_code, file_code) in [
        (0.0, 154.0, 196.0),
        (0.18, 500.0, 492.0),
        (0.90, 697.0, 661.0),
        (12.0, 1023.0, 940.0),
    ] {
        let p = curve.from_linear(reflectance);
        assert_eq!((p * 1023.0).round(), paper_code, "{reflectance}: P {p}");
        // In the file (limited range) the same signal sits at 64 + 876 · P.
        assert_eq!(
            (64.0 + 876.0 * p).round(),
            file_code,
            "{reflectance}: P {p}"
        );
        // The integer code decodes back to within 0.01 stop (0.03 near black, where the
        // toe is steep in stops but not in light).
        let decoded = view().to_graded_working([file_code, 512.0, 512.0]);
        let tol = if reflectance == 0.0 {
            2e-4
        } else {
            reflectance * (0.01f64.exp2() - 1.0)
        };
        for v in decoded {
            assert!(
                (v - reflectance).abs() < tol,
                "{file_code}: {v} vs {reflectance}"
            );
        }
    }
    let grey = curve.from_linear(0.18);
    assert!((grey - 0.488_272_458_5).abs() < 1e-10, "{grey}");
    // Grey is 6.06 stops below the top of the nominal signal and 7.17 below code 1023.
    let top = curve.to_linear(1.0);
    assert!(((top / 0.18).log2() - 6.06).abs() < 0.01);
}

#[test]
fn mid_grey_lands_on_rec709_mid_grey() {
    // An 18% grey card (Apple Log code 491.7) shows at the BT.709 OETF of 18%: 40.9%
    // signal, 10-bit limited code 422, 8-bit full-range 104.
    let view = view();
    let exact = 64.0 + 876.0 * apple_log().transfer.from_linear(0.18);
    let out = view.process([exact, 512.0, 512.0]);
    let expected = rec709_oetf(0.18);
    assert!((expected - 0.409).abs() < 1e-3);
    for v in out {
        assert!((v - expected).abs() < 1e-12, "{out:?} vs {expected}");
    }
    assert_eq!((64.0 + 876.0 * out[1]).round(), 422.0);
    assert_eq!((255.0 * out[1]).round(), 104.0);
    // The integer code a file holds, 492, lands within one output code of it.
    let stored = view.process([492.0, 512.0, 512.0]);
    assert!((876.0 * (stored[1] - expected)).abs() < 1.0, "{stored:?}");
}

/// ITU-R BT.2087-0 linear Rec.709 → Rec.2020, to the four decimals the standard prints.
const BT2087: [[f64; 3]; 3] = [
    [0.6274, 0.3293, 0.0433],
    [0.0691, 0.9195, 0.0114],
    [0.0164, 0.0880, 0.8956],
];

fn mul(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|r| m[r][0] * v[0] + m[r][1] * v[1] + m[r][2] * v[2])
}

/// What an iPhone would write for a scene color, using only spec constants: BT.2087 to
/// Rec.2020, the paper's curve, then BT.2020 non-constant-luminance Y′CbCr in 10-bit limited
/// range (BT.2020-2 table 5 and 6). Unrounded, so the comparison is limited by the
/// four-decimal matrix rather than code rounding.
fn iphone_codes(rec709_linear: [f64; 3]) -> [f64; 3] {
    let [r, g, b] = mul(&BT2087, rec709_linear).map(paper::encode);
    let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
    let cb = (b - y) / 1.8814;
    let cr = (r - y) / 1.4746;
    [64.0 + 876.0 * y, 512.0 + 896.0 * cb, 512.0 + 896.0 * cr]
}

#[test]
fn grey_ramp_and_colors_reach_rec709_from_spec_constants() {
    let p = view();
    let shoulder = p.output.shoulder.expect("Apple Log has a shoulder");
    // Grey from 6 stops under to 2.5 over 18%, across the toe, the log segment and the
    // shoulder's knee (display 0.6).
    for tenth in -60..=25 {
        let r = 0.18 * (f64::from(tenth) / 10.0).exp2();
        let out = p.process(iphone_codes([r; 3]));
        let expected = rec709_oetf(shoulder.apply(r));
        for v in out {
            assert!((v - expected).abs() < 2e-4, "R {r}: {out:?} vs {expected}");
        }
    }
    // Scene colors inside Rec.709 come out as their Rec.709 OETF: primaries and white
    // point, matrix and range all agree with the standards.
    for rgb in [
        [0.18, 0.0, 0.0],
        [0.0, 0.18, 0.0],
        [0.0, 0.0, 0.18],
        [0.30, 0.10, 0.05],
        [0.05, 0.20, 0.08],
        [0.04, 0.08, 0.35],
        [0.50, 0.45, 0.05],
        [0.02, 0.01, 0.005],
    ] {
        let out = p.process(iphone_codes(rgb));
        let expected = rgb.map(|v| rec709_oetf(shoulder.apply(v)));
        for c in 0..3 {
            assert!(
                (out[c] - expected[c]).abs() < 5e-4,
                "{rgb:?}: {out:?} vs {expected:?}"
            );
        }
    }
    // Rec.2020 green, outside Rec.709, clips its negative red and blue to 0 instead of
    // shifting hue or brightness: green stays where BT.2087's inverse puts it.
    let green2020 = p.process({
        let [r, g, b] = [0.0, 0.18, 0.0].map(paper::encode);
        let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
        [
            64.0 + 876.0 * y,
            512.0 + 896.0 * (b - y) / 1.8814,
            512.0 + 896.0 * (r - y) / 1.4746,
        ]
    });
    assert_eq!([green2020[0], green2020[2]], [0.0, 0.0]);
    assert!(
        (green2020[1] - rec709_oetf(1.1329 * 0.18)).abs() < 5e-4,
        "{green2020:?}"
    );
}

// ---------------------------------------------------------------------------------------
// Apple's LUT (optional)
// ---------------------------------------------------------------------------------------

fn apple_lut() -> Option<Lut3d> {
    let Some(path) = std::env::var_os("FRAMECUT_APPLE_LOG_LUT") else {
        eprintln!("skipping: FRAMECUT_APPLE_LOG_LUT is not set");
        return None;
    };
    let lut = CubeLut::load(std::path::Path::new(&path))
        .unwrap_or_else(|e| panic!("{}: {e}", path.to_string_lossy()));
    match lut {
        CubeLut::ThreeD(lut) => Some(lut),
        CubeLut::OneD(_) => panic!("expected Apple's 3D LUT, got a 1D LUT"),
    }
}

/// fc-color's view of a normalized Apple Log R′G′B′ signal, which is what a LUT receives.
/// The exposure and primaries are parameters only so the tests can build wrong readings.
struct SignalView {
    transfer: TransferCurve,
    to_working: Mat3,
    stops: f64,
    output: OutputTransform,
}

impl SignalView {
    fn neutral() -> Self {
        let profile = apple_log();
        SignalView {
            to_working: profile.to_working_matrix().unwrap(),
            output: OutputTransform::rec709_view(&profile.transfer),
            transfer: profile.transfer,
            stops: 0.0,
        }
    }

    fn apply(&self, rgb: [f64; 3]) -> [f64; 3] {
        let working = to_working(linearize(rgb, &self.transfer), &self.to_working);
        output_transform(apply_exposure(working, self.stops), &self.output)
    }

    fn as_lut(&self) -> Lut3d {
        Lut3d::from_fn(33, |rgb| self.apply(rgb)).unwrap()
    }
}

/// Rec.709 luma, hue angle (degrees) and chroma of a Rec.709 signal.
fn luma_hue_chroma(rgb: [f64; 3]) -> (f64, f64, f64) {
    let y = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
    let cb = (rgb[2] - y) / 1.8556;
    let cr = (rgb[0] - y) / 1.5748;
    (y, cr.atan2(cb).to_degrees(), cb.hypot(cr))
}

/// The scene reflectance whose neutral view has this signal, by bisection.
fn equivalent_reflectance(signal: f64, shoulder: Shoulder) -> f64 {
    let (mut lo, mut hi) = (1e-6f64, 12.0f64);
    for _ in 0..200 {
        let mid = (lo * hi).sqrt();
        if rec709_oetf(shoulder.apply(mid)) < signal {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo * hi).sqrt()
}

/// How an Apple Log → Rec.709 LUT differs from fc-color's neutral view.
#[derive(Debug)]
struct LutComparison {
    /// Largest channel spread of a grey input within 4 stops of 18%.
    grey_tint: f64,
    /// Whether the grey ramp from 6 stops under to 6 over only rises.
    monotonic: bool,
    /// Where the LUT puts 18% grey, as the exposure in stops fc-color's view would need.
    grey_offset_stops: f64,
    /// Rec.709 luma the LUT gives scene black (reflectance 0).
    black: f64,
    /// Largest hue difference over saturated scene colors, in degrees.
    hue_diff: f64,
    /// Smallest and largest saturation (chroma over luma) ratio, LUT over fc-color, so a
    /// brighter rendering alone doesn't count as more saturated.
    saturation_ratio: (f64, f64),
}

/// Saturated scene colors in linear Rec.709, all inside Rec.709 so fc-color shows them
/// without gamut clipping.
const COLORS: [[f64; 3]; 7] = [
    [0.18, 0.02, 0.02],
    [0.02, 0.18, 0.02],
    [0.02, 0.02, 0.18],
    [0.18, 0.18, 0.02],
    [0.02, 0.18, 0.18],
    [0.18, 0.02, 0.18],
    [0.30, 0.12, 0.06],
];

fn compare(lut: &Lut3d, print: bool) -> LutComparison {
    let ours = SignalView::neutral();
    let curve = &ours.transfer;
    let shoulder = ours.output.shoulder.unwrap();
    let lut_view = |rgb: [f64; 3]| lut.apply(rgb, Interpolation::Tetrahedral);
    let stops_of = |signal: f64| (equivalent_reflectance(signal, shoulder) / 0.18).log2();

    if print {
        println!("LUT size {}, domain {:?}", lut.size(), lut.domain());
        println!("stops  reflect  P        LUT R, G, B             fc-color  LUT as stops");
    }
    let (mut grey_tint, mut monotonic, mut last) = (0.0f64, true, f64::NEG_INFINITY);
    for half in -12..=12 {
        let stops = f64::from(half) / 2.0;
        let r = 0.18 * stops.exp2();
        let p = curve.from_linear(r);
        let a = lut_view([p; 3]);
        let (y, _, _) = luma_hue_chroma(a);
        if print {
            println!(
                "{stops:+5.1}  {r:7.4}  {p:.5}  {:.4} {:.4} {:.4}  {:.4}    {:+.2}",
                a[0],
                a[1],
                a[2],
                ours.apply([p; 3])[0],
                stops_of(y)
            );
        }
        if stops.abs() <= 4.0 {
            let max = a.iter().copied().fold(f64::MIN, f64::max);
            let min = a.iter().copied().fold(f64::MAX, f64::min);
            grey_tint = grey_tint.max(max - min);
        }
        monotonic &= y >= last - 1e-6;
        last = y;
    }

    let grey = luma_hue_chroma(lut_view([curve.from_linear(0.18); 3])).0;
    let grey_offset_stops = stops_of(grey);
    let black = luma_hue_chroma(lut_view([curve.from_linear(0.0); 3])).0;
    if print {
        println!(
            "18% grey: LUT {grey:.4} (10-bit limited {:.0}), fc-color {:.4} (422): {grey_offset_stops:+.2} stops",
            64.0 + 876.0 * grey,
            rec709_oetf(0.18)
        );
        println!("scene black: LUT {black:.4}, fc-color 0");
        println!("color (Rec.709 linear)   LUT Y  hue    chroma   fc-color Y  hue    chroma");
    }
    let (mut hue_diff, mut saturation_ratio) = (0.0f64, (f64::MAX, f64::MIN));
    for rgb in COLORS {
        let signal = mul(&BT2087, rgb).map(paper::encode);
        let (ay, ah, ac) = luma_hue_chroma(lut_view(signal));
        let (oy, oh, oc) = luma_hue_chroma(ours.apply(signal));
        if print {
            println!("{rgb:?}  {ay:.3}  {ah:6.1}  {ac:.3}    {oy:.3}  {oh:6.1}  {oc:.3}");
        }
        hue_diff = hue_diff.max(((ah - oh + 540.0).rem_euclid(360.0) - 180.0).abs());
        let ratio = (ac / ay) / (oc / oy);
        saturation_ratio = (saturation_ratio.0.min(ratio), saturation_ratio.1.max(ratio));
    }
    LutComparison {
        grey_tint,
        monotonic,
        grey_offset_stops,
        black,
        hue_diff,
        saturation_ratio,
    }
}

/// The differences that mean a reading error rather than a different rendering. A LUT
/// with its own tone curve and gamut mapping passes; a wrong input scale or range (grey a
/// stop or more away, lifted black) or wrong primaries (hues rotated, saturation below 70%
/// or above 160% of ours) do not.
fn reading_errors(c: &LutComparison) -> Vec<String> {
    let mut errors = Vec::new();
    if c.grey_tint >= 0.02 {
        errors.push(format!("grey is tinted by {:.3}", c.grey_tint));
    }
    if !c.monotonic {
        errors.push("the grey ramp is not monotonic".into());
    }
    if c.grey_offset_stops.abs() >= 1.0 {
        errors.push(format!(
            "18% grey is {:+.2} stops away",
            c.grey_offset_stops
        ));
    }
    if c.black >= 0.1 {
        errors.push(format!("scene black shows at {:.3}", c.black));
    }
    if c.hue_diff >= 20.0 {
        errors.push(format!("hues differ by up to {:.1}°", c.hue_diff));
    }
    if c.saturation_ratio.0 < 0.7 || c.saturation_ratio.1 > 1.6 {
        errors.push(format!(
            "saturation ratios span {:.2}–{:.2}",
            c.saturation_ratio.0, c.saturation_ratio.1
        ));
    }
    errors
}

/// Compares fc-color with Apple's LUT. Apple's LUT includes Apple's tone curve and gamut
/// mapping, so highlights and saturation are expected to differ; only reading errors fail
/// (see [`reading_errors`]). Run with `--nocapture` for the table.
#[test]
fn compare_with_apples_lut_when_present() {
    let Some(lut) = apple_lut() else {
        return;
    };
    let c = compare(&lut, true);
    println!("{c:#?}");
    let errors = reading_errors(&c);
    assert!(errors.is_empty(), "{errors:#?}");
}

#[test]
fn lut_comparison_catches_reading_errors() {
    // fc-color's own view, baked into a 33-point LUT, matches itself to within the
    // LUT's interpolation error (largest in the toe, where black sits).
    let c = compare(&SignalView::neutral().as_lut(), false);
    assert!(reading_errors(&c).is_empty(), "{c:#?}");
    assert!(
        c.grey_offset_stops.abs() < 0.02 && c.grey_tint < 1e-6 && c.black < 0.01,
        "{c:#?}"
    );
    assert!(
        c.hue_diff < 2.0 && (c.saturation_ratio.0 > 0.97 && c.saturation_ratio.1 < 1.03),
        "{c:#?}"
    );

    // A tone curve that brightens grey by 0.7 stops is a rendering choice, not an error.
    let brighter = SignalView {
        stops: 0.7,
        ..SignalView::neutral()
    };
    let c = compare(&brighter.as_lut(), false);
    assert!(reading_errors(&c).is_empty(), "{c:#?}");

    // A stop and a half of exposure (a wrong input scale) fails.
    let scaled = SignalView {
        stops: 1.5,
        ..SignalView::neutral()
    };
    let c = compare(&scaled.as_lut(), false);
    assert!(!reading_errors(&c).is_empty(), "{c:#?}");

    // So does a lifted black.
    let neutral = SignalView::neutral();
    let lifted = Lut3d::from_fn(33, |rgb| neutral.apply(rgb).map(|v| 0.12 + 0.88 * v)).unwrap();
    let c = compare(&lifted, false);
    assert!(!reading_errors(&c).is_empty(), "{c:#?}");

    // And Rec.2020 primaries read as Rec.709, which desaturates every color.
    let wrong_primaries = SignalView {
        to_working: rgb_to_rgb_matrix(&RgbSpace::REC709, &RgbSpace::REC2020).unwrap(),
        ..SignalView::neutral()
    };
    let c = compare(&wrong_primaries.as_lut(), false);
    println!("{c:#?}");
    assert!(!reading_errors(&c).is_empty(), "{c:#?}");
}
