//! A CPU mirror of `fs_main` in `grade.wgsl`, in `f32` like the GPU.
//!
//! It takes code values instead of sampling textures. Tests compare it with the `fc-color`
//! reference; GPU backends compare rendered pixels with it.

use fc_color::{Interpolation, Lut3d};

use crate::ShaderParams;
use crate::params::idx;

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

fn mul3(m: &[[f32; 4]], v: [f32; 3]) -> [f32; 3] {
    [0, 1, 2].map(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

/// Shades one pixel from its code values, without dither.
pub fn shade(params: &ShaderParams, codes: [f32; 3], lut: Option<&Lut3d>) -> [f32; 3] {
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

    let display = mul3(&p[idx::OUT..idx::OUT + 3], w).map(|v| v.clamp(0.0, 1.0));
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fc_color::pipeline::{
        apply_exposure, apply_look, apply_white_balance, decode_yuv, linearize, output_transform,
        to_working,
    };
    use fc_color::{
        BitDepth, InputProfile, Look, OutputTransform, ProfileRegistry, Range, YuvMatrix,
        rgb_to_rgb_matrix,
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

    /// The `fc-color` reference for the same grade.
    fn reference(color: &ColorSetup, grade: &GradeSettings, codes: [f64; 3]) -> [f64; 3] {
        let m = rgb_to_rgb_matrix(&color.space, &fc_color::WORKING_SPACE).unwrap();
        let w = to_working(
            linearize(decode_yuv(codes, &color.yuv), &color.transfer),
            &m,
        );
        let w = apply_exposure(w, grade.exposure_stops);
        let w = apply_white_balance(w, white_balance_gains(grade.temperature, grade.tint));
        let w = apply_look(w, &grade.look);
        output_transform(w, &OutputTransform::rec709())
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
                    (960, 540),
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
            (960, 540),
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
            (960, 540),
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
            (960, 540),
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
