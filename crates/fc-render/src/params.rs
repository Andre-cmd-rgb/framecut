//! Shader parameters, built from `fc-color` data.

use std::sync::Arc;

use fc_color::pipeline::WORKING_LUMA;
use fc_color::{
    BitDepth, InputProfile, Look, Lut3d, Mat3, Range, RgbSpace, TransferCurve, WORKING_SPACE,
    YuvFormat, YuvMatrix, rgb_to_rgb_matrix,
};

use crate::{PlaneSetup, UvTransform};

/// Number of `vec4<f32>` in the shader's `Params` struct.
pub const PARAM_VEC4S: usize = 23;

/// The shader's uniform block, laid out exactly like `Params` in `grade.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShaderParams(pub [[f32; 4]; PARAM_VEC4S]);

impl ShaderParams {
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: plain f32 array without padding.
        unsafe {
            std::slice::from_raw_parts(self.0.as_ptr() as *const u8, std::mem::size_of::<Self>())
        }
    }
}

// Indices into the `Params` struct.
pub(crate) mod idx {
    pub const LAYOUT: usize = 0;
    pub const LEVELS: usize = 1;
    pub const YUV: usize = 2;
    pub const IN_TF: usize = 5;
    pub const IN: usize = 7;
    pub const LOOK: usize = 10;
    pub const OUT: usize = 11;
    pub const OUTPUT: usize = 14;
    pub const LOG: usize = 15;
    pub const LOG_TF: usize = 18;
    pub const UV0: usize = 20;
    pub const UV1: usize = 21;
    pub const LUT_DOMAIN: usize = 22;
}

/// How a source is decoded: Y′CbCr format, input curve and primaries.
#[derive(Debug, Clone, PartialEq)]
pub struct ColorSetup {
    pub yuv: YuvFormat,
    pub transfer: TransferCurve,
    pub space: RgbSpace,
}

impl ColorSetup {
    /// From an input profile, preferring the source's own matrix and range tags.
    pub fn from_profile(
        profile: &InputProfile,
        tagged_matrix: Option<YuvMatrix>,
        tagged_range: Option<Range>,
        depth: BitDepth,
    ) -> ColorSetup {
        ColorSetup {
            yuv: profile.yuv_format(tagged_matrix, tagged_range, depth),
            transfer: profile.transfer.clone(),
            space: profile.space(),
        }
    }
}

/// Where a creative LUT reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LutInput {
    /// The neutral display signal (a Rec.709 look LUT).
    Display,
    /// The graded image re-encoded with the source's own curve and primaries (a camera
    /// log-to-display LUT such as Resolve exports). Its output replaces the neutral view.
    SourceLog,
}

#[derive(Debug, Clone)]
pub struct LutSetup {
    pub lut: Arc<Lut3d>,
    /// 0 = off, 1 = full.
    pub strength: f64,
    pub input: LutInput,
}

/// The grade a user dials in.
#[derive(Debug, Clone, Default)]
pub struct GradeSettings {
    pub exposure_stops: f64,
    /// Warmer (+) or cooler (−); ±1 shifts red and blue by half a stop each way.
    pub temperature: f64,
    /// Magenta (+) or green (−); ±1 shifts green by half a stop.
    pub tint: f64,
    pub look: Look,
    pub lut: Option<LutSetup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputEncoding {
    /// Rec.709 primaries and OETF: the SDR delivery and viewer default.
    Rec709,
    /// Rec.709 primaries with the sRGB curve.
    Srgb,
    /// Rec.709 primaries, linear light.
    Linear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamsError {
    /// The curve family has no shader implementation yet.
    UnsupportedCurve(&'static str),
    DegenerateSpace,
}

impl std::fmt::Display for ParamsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParamsError::UnsupportedCurve(c) => {
                write!(f, "the {c} curve is not supported on the GPU yet")
            }
            ParamsError::DegenerateSpace => f.write_str("degenerate color space"),
        }
    }
}

impl std::error::Error for ParamsError {}

/// White balance gains from temperature and tint, normalized so working-space luma stays put.
pub fn white_balance_gains(temperature: f64, tint: f64) -> [f64; 3] {
    let r = (temperature * 0.5).exp2();
    let b = (-temperature * 0.5).exp2();
    let g = (-tint * 0.5).exp2();
    let s = r * WORKING_LUMA[0] + g * WORKING_LUMA[1] + b * WORKING_LUMA[2];
    [r / s, g / s, b / s]
}

fn curve(c: &TransferCurve) -> Result<([f32; 4], [f32; 4]), ParamsError> {
    Ok(match c {
        TransferCurve::Linear => ([0.0; 4], [0.0; 4]),
        TransferCurve::Rec709 => ([1.0, 0.0, 0.0, 0.0], [0.0; 4]),
        TransferCurve::Srgb => ([2.0, 0.0, 0.0, 0.0], [0.0; 4]),
        TransferCurve::Bt1886(p) => {
            let lb = p.black.powf(1.0 / p.gamma);
            let span = 1.0 - lb;
            (
                [
                    3.0,
                    span.powf(p.gamma) as f32,
                    (lb / span) as f32,
                    p.gamma as f32,
                ],
                [0.0; 4],
            )
        }
        TransferCurve::AppleLog(p) => (
            [4.0, p.r0 as f32, p.c as f32, p.beta as f32],
            [
                p.gamma as f32,
                p.delta as f32,
                p.encoded_break() as f32,
                p.rt as f32,
            ],
        ),
        TransferCurve::LogLinearToe(p) => (
            [5.0, p.a as f32, p.b as f32, p.c as f32],
            [p.d as f32, p.e as f32, p.f as f32, p.encoded_break() as f32],
        ),
        TransferCurve::Table(_) => return Err(ParamsError::UnsupportedCurve("table")),
    })
}

fn rows(m: &Mat3) -> [[f32; 4]; 3] {
    m.0.map(|r| [r[0] as f32, r[1] as f32, r[2] as f32, 0.0])
}

fn scaled(m: &Mat3, gains: [f64; 3]) -> Mat3 {
    let mut out = m.0;
    for (row, g) in out.iter_mut().zip(gains) {
        for v in row.iter_mut() {
            *v *= g;
        }
    }
    Mat3(out)
}

/// Builds the shader parameters for one source and grade.
///
/// `chroma_texels` is the allocated size of the chroma texture, used to position chroma
/// samples: H.264 and HEVC put 4:2:0 and 4:2:2 chroma at the left luma sample.
pub fn build_params(
    planes: &PlaneSetup,
    color: &ColorSetup,
    grade: &GradeSettings,
    output: OutputEncoding,
    uv: UvTransform,
    chroma_texels: (u32, u32),
    dither_bits: Option<u8>,
) -> Result<ShaderParams, ParamsError> {
    let mut p = [[0.0f32; 4]; PARAM_VEC4S];

    p[idx::LAYOUT] = [
        planes.code_scale,
        planes.code_scale,
        planes.planes as f32,
        dither_bits.map_or(0.0, |b| 1.0 / ((1u32 << b) - 1) as f32),
    ];
    let l = color.yuv.range.levels(color.yuv.depth);
    p[idx::LEVELS] = [
        l.luma_zero as f32,
        l.luma_span as f32,
        l.chroma_zero as f32,
        l.chroma_span as f32,
    ];
    p[idx::YUV..idx::YUV + 3].copy_from_slice(&rows(&color.yuv.matrix.ypbpr_to_rgb_matrix()));

    let (k, k2) = curve(&color.transfer)?;
    p[idx::IN_TF] = k;
    p[idx::IN_TF + 1] = k2;

    let to_working =
        rgb_to_rgb_matrix(&color.space, &WORKING_SPACE).ok_or(ParamsError::DegenerateSpace)?;
    let wb = white_balance_gains(grade.temperature, grade.tint);
    let exposure = grade.exposure_stops.exp2();
    let graded = scaled(&to_working, wb.map(|g| g * exposure));
    p[idx::IN..idx::IN + 3].copy_from_slice(&rows(&graded));

    let lut_strength = grade
        .lut
        .as_ref()
        .map_or(0.0, |l| l.strength.clamp(0.0, 1.0));
    p[idx::LOOK] = [
        grade.look.contrast as f32,
        grade.look.pivot as f32,
        grade.look.saturation as f32,
        lut_strength as f32,
    ];

    let from_working =
        rgb_to_rgb_matrix(&WORKING_SPACE, &RgbSpace::REC709).ok_or(ParamsError::DegenerateSpace)?;
    p[idx::OUT..idx::OUT + 3].copy_from_slice(&rows(&from_working));
    let out_kind = match output {
        OutputEncoding::Linear => 0.0,
        OutputEncoding::Rec709 => 1.0,
        OutputEncoding::Srgb => 2.0,
    };
    let (lut_mode, lut_size) = match &grade.lut {
        Some(l) if lut_strength > 0.0 => (
            match l.input {
                LutInput::Display => 1.0,
                LutInput::SourceLog => 2.0,
            },
            l.lut.size() as f32,
        ),
        _ => (0.0, 0.0),
    };
    p[idx::OUTPUT] = [out_kind, lut_mode, lut_size, 0.0];

    if let Some(l) = &grade.lut {
        let d = l.lut.domain();
        p[idx::LUT_DOMAIN] = [d.min[0] as f32, d.max[0] as f32, 0.0, 0.0];
        if l.input == LutInput::SourceLog {
            let to_source = rgb_to_rgb_matrix(&WORKING_SPACE, &color.space)
                .ok_or(ParamsError::DegenerateSpace)?;
            p[idx::LOG..idx::LOG + 3].copy_from_slice(&rows(&to_source));
            let (k, k2) = curve(&color.transfer)?;
            p[idx::LOG_TF] = k;
            p[idx::LOG_TF + 1] = k2;
        }
    }

    let left_sited = planes.chroma_div.0 == 2;
    let off_x = if left_sited && chroma_texels.0 > 0 {
        0.25 / chroma_texels.0 as f32
    } else {
        0.0
    };
    p[idx::UV0] = [uv.a, uv.b, uv.tx, off_x];
    p[idx::UV1] = [uv.c, uv.d, uv.ty, 0.0];
    Ok(ShaderParams(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_shader_struct() {
        let wgsl = crate::GRADE_WGSL;
        let start = wgsl.find("struct Params {").unwrap();
        let end = start + wgsl[start..].find("};").unwrap();
        let fields = wgsl[start..end].matches("vec4<f32>").count();
        assert_eq!(fields, PARAM_VEC4S);
        assert_eq!(std::mem::size_of::<ShaderParams>(), PARAM_VEC4S * 16);
    }

    #[test]
    fn white_balance_keeps_luma() {
        for (t, n) in [(0.0, 0.0), (1.0, 0.0), (-0.7, 0.4)] {
            let g = white_balance_gains(t, n);
            let y: f64 = g.iter().zip(WORKING_LUMA).map(|(a, b)| a * b).sum();
            assert!((y - 1.0).abs() < 1e-12);
        }
        let warm = white_balance_gains(1.0, 0.0);
        assert!(warm[0] > warm[2]);
    }
}

/// Everything needed to draw one source: how it decodes, the grade, its display rotation
/// and the output encoding.
#[derive(Debug, Clone)]
pub struct RenderLook {
    pub color: ColorSetup,
    pub grade: GradeSettings,
    /// Clockwise display rotation of the source.
    pub rotation: u16,
    /// Sample (pixel) aspect ratio, width:height. `(1, 1)` for square pixels; anamorphic
    /// proxies such as 1920x1080 stored for a 4:3 picture use `(3, 4)`.
    pub pixel_aspect: (u32, u32),
    pub output: OutputEncoding,
}
