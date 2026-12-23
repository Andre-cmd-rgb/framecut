//! Shader parameters, built from `fc-color` data.

use std::sync::Arc;

use fc_color::pipeline::WORKING_LUMA;
use fc_color::{
    BitDepth, InputProfile, Look, Lut3d, Mat3, Range, RgbSpace, Shoulder, TransferCurve,
    WORKING_SPACE, YuvFormat, YuvMatrix, rgb_to_rgb_matrix,
};

use crate::{PlaneSetup, UvTransform};

/// Number of `vec4<f32>` in the shader's `Params` struct.
pub const PARAM_VEC4S: usize = 27;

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
    pub const LUT_MIN: usize = 22;
    pub const LUT_MAX: usize = 23;
    pub const SHOULDER: usize = 24;
    pub const LUMA_BOX: usize = 25;
    pub const CHROMA_BOX: usize = 26;

    /// `(field name in grade.wgsl, index)` for every constant above, for the layout test.
    #[cfg(test)]
    pub const ALL: [(&str, usize); 19] = [
        ("fmt", LAYOUT),
        ("levels", LEVELS),
        ("yuv0", YUV),
        ("in_tf", IN_TF),
        ("in_tf2", IN_TF + 1),
        ("in0", IN),
        ("look", LOOK),
        ("out0", OUT),
        ("output", OUTPUT),
        ("log0", LOG),
        ("log_tf", LOG_TF),
        ("log_tf2", LOG_TF + 1),
        ("uv0", UV0),
        ("uv1", UV1),
        ("lut_min", LUT_MIN),
        ("lut_max", LUT_MAX),
        ("shoulder", SHOULDER),
        ("luma_box", LUMA_BOX),
        ("chroma_box", CHROMA_BOX),
    ];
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
    /// Rec.709 primaries and OETF: the SDR delivery signal, for export and for a viewer on
    /// a Rec.709 (BT.1886) display.
    Rec709,
    /// The Rec.709 picture as a BT.1886 reference display (gamma 2.4) shows it, re-encoded
    /// with the sRGB curve: the on-screen viewer on an SDR desktop monitor. Showing
    /// [`OutputEncoding::Rec709`] there lifts shadows (see
    /// [`fc_color::pipeline::rec709_to_srgb_display`]). Creative LUTs still see the
    /// Rec.709 signal.
    Rec709OnSrgbDisplay,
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

/// One step of a target of `bits` (1 to 16), the dither amplitude; 0 (off) for `None` or an
/// out-of-range depth.
pub(crate) fn dither_amplitude(bits: Option<u8>) -> f32 {
    match bits {
        Some(b @ 1..=16) => 1.0 / ((1u32 << b) - 1) as f32,
        _ => 0.0,
    }
}

/// The shader packing of a curve (see `tf_decode` in grade.wgsl).
pub(crate) fn curve(c: &TransferCurve) -> Result<([f32; 4], [f32; 4]), ParamsError> {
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

/// `v` if finite, otherwise `fallback`: a NaN or infinite grade value must not reach the
/// shader, where it would turn the whole picture into NaN.
fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() { v } else { fallback }
}

/// Builds the shader parameters for one source and grade.
///
/// The code levels follow the decoded frame's bit depth (`planes.bit_depth`), which is what
/// the shader reads; `color.yuv.depth` is only used if that depth is out of range.
///
/// `texture` is the allocated size of the luma texture, which may be larger than the picture
/// `uv` covers: nothing around that is ever read. It also positions chroma samples. Chroma is
/// assumed sited as H.264 and HEVC default to (chroma location "left"): 4:2:0 and 4:2:2 chroma
/// sits horizontally on the even luma columns, and 4:2:0 chroma vertically halfway between its
/// two luma rows.
///
/// `dither_bits` is the bit depth of the target the shader output is quantized to (1 to
/// 16); `None` or an out-of-range depth disables dither.
///
/// Non-finite exposure, temperature, tint, contrast or saturation count as neutral. A
/// negative contrast counts as 0 and a pivot that is not positive as 0.18.
pub fn build_params(
    planes: &PlaneSetup,
    color: &ColorSetup,
    grade: &GradeSettings,
    output: OutputEncoding,
    uv: UvTransform,
    texture: (u32, u32),
    dither_bits: Option<u8>,
) -> Result<ShaderParams, ParamsError> {
    let mut p = [[0.0f32; 4]; PARAM_VEC4S];

    let dither = dither_amplitude(dither_bits);
    p[idx::LAYOUT] = [
        planes.code_scale,
        planes.code_scale,
        planes.planes as f32,
        dither,
    ];
    let depth = BitDepth::new(planes.bit_depth).unwrap_or(color.yuv.depth);
    let l = color.yuv.range.levels(depth);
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
    let wb = white_balance_gains(
        finite_or(grade.temperature, 0.0),
        finite_or(grade.tint, 0.0),
    );
    let exposure = finite_or(grade.exposure_stops, 0.0).exp2();
    let graded = scaled(&to_working, wb.map(|g| g * exposure));
    p[idx::IN..idx::IN + 3].copy_from_slice(&rows(&graded));

    let lut_strength = grade
        .lut
        .as_ref()
        .map_or(0.0, |l| finite_or(l.strength, 0.0).clamp(0.0, 1.0));
    let pivot = finite_or(grade.look.pivot, 0.18);
    p[idx::LOOK] = [
        finite_or(grade.look.contrast, 1.0).max(0.0) as f32,
        if pivot > 0.0 { pivot } else { 0.18 } as f32,
        finite_or(grade.look.saturation, 1.0) as f32,
        lut_strength as f32,
    ];

    // The neutral view (fc_color::OutputTransform::rec709_view): Rec.709 primaries, a
    // highlight shoulder for sources with headroom, then the output curve.
    let from_working =
        rgb_to_rgb_matrix(&WORKING_SPACE, &RgbSpace::REC709).ok_or(ParamsError::DegenerateSpace)?;
    p[idx::OUT..idx::OUT + 3].copy_from_slice(&rows(&from_working));
    if let Some(s) = Shoulder::for_source(&color.transfer) {
        p[idx::SHOULDER] = [s.knee as f32, s.scale() as f32, 0.0, 0.0];
    }
    let (out_kind, on_srgb_display) = match output {
        OutputEncoding::Linear => (0.0, 0.0),
        OutputEncoding::Rec709 => (1.0, 0.0),
        OutputEncoding::Rec709OnSrgbDisplay => (1.0, 1.0),
        OutputEncoding::Srgb => (2.0, 0.0),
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
    p[idx::OUTPUT] = [out_kind, lut_mode, lut_size, on_srgb_display];

    if let Some(l) = &grade.lut {
        let d = l.lut.domain();
        p[idx::LUT_MIN] = [d.min[0] as f32, d.min[1] as f32, d.min[2] as f32, 0.0];
        p[idx::LUT_MAX] = [d.max[0] as f32, d.max[1] as f32, d.max[2] as f32, 0.0];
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
    let chroma_width = planes.plane_size(1, texture.0, texture.1).0;
    let off_x = if left_sited && chroma_width > 0 {
        0.25 / chroma_width as f32
    } else {
        0.0
    };
    p[idx::UV0] = [uv.a, uv.b, uv.tx, off_x];
    p[idx::UV1] = [uv.c, uv.d, uv.ty, 0.0];
    let columns = readable([uv.tx, uv.tx + uv.a + uv.b], texture.0, planes.chroma_div.0);
    let rows = readable([uv.ty, uv.ty + uv.c + uv.d], texture.1, planes.chroma_div.1);
    for (i, at) in [idx::LUMA_BOX, idx::CHROMA_BOX].into_iter().enumerate() {
        p[at] = [columns[i][0], rows[i][0], columns[i][1], rows[i][1]];
    }
    Ok(ShaderParams(p))
}

/// Along one axis of a texture of `size` texels: the first and last uv at which linear
/// filtering reads only texels of the picture between the uv `edges`, for luma and for chroma
/// (one texel for `div` of luma). At the texture's own edges the sampler does it.
fn readable(edges: [f32; 2], size: u32, div: u32) -> [[f32; 2]; 2] {
    let texel = |uv: f32| (f64::from(uv) * f64::from(size)).round().max(0.0) as u32;
    let (a, b) = (texel(edges[0]), texel(edges[1]));
    let (from, to) = (a.min(b), a.max(b).max(a.min(b) + 1));
    [1, div].map(|div| {
        let (from, to, size) = (from / div, to.div_ceil(div), size.div_ceil(div));
        let uv = |texels: f64| (texels / f64::from(size)) as f32;
        [
            if from == 0 {
                0.0
            } else {
                uv(f64::from(from) + 0.5)
            },
            if to >= size {
                1.0
            } else {
                uv(f64::from(to) - 0.5)
            },
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_shader_struct() {
        let wgsl = crate::GRADE_WGSL;
        let start = wgsl.find("struct Params {").unwrap();
        let end = start + wgsl[start..].find("};").unwrap();
        // Field names in declaration order; every field is a vec4<f32>.
        let fields: Vec<&str> = wgsl[start..end]
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (name, ty) = line.split_once(':')?;
                assert!(ty.trim_start().starts_with("vec4<f32>,"), "{line}");
                Some(name.trim())
            })
            .collect();
        assert_eq!(fields.len(), PARAM_VEC4S);
        for (name, index) in idx::ALL {
            assert_eq!(fields[index], name, "idx for `{name}`");
        }
        assert_eq!(std::mem::size_of::<ShaderParams>(), PARAM_VEC4S * 16);
    }

    fn setup_for(format: &str, chroma: fc_media::ChromaSubsampling) -> PlaneSetup {
        PlaneSetup::for_layout(&fc_media::PixelLayout {
            format: format.into(),
            bit_depth: 10,
            chroma,
            planar: true,
            alpha: false,
        })
        .unwrap()
    }

    fn chroma_offsets(planes: &PlaneSetup, texture: (u32, u32)) -> (f32, f32) {
        let color = ColorSetup::from_profile(
            fc_color::ProfileRegistry::with_builtins()
                .get("rec709")
                .unwrap(),
            None,
            None,
            BitDepth::TEN,
        );
        let p = build_params(
            planes,
            &color,
            &GradeSettings::default(),
            OutputEncoding::Rec709,
            UvTransform::new(0, (1.0, 1.0)),
            texture,
            None,
        )
        .unwrap();
        (p.0[idx::UV0][3], p.0[idx::UV1][3])
    }

    #[test]
    fn chroma_is_sampled_at_left_sited_positions() {
        use fc_media::ChromaSubsampling as Cs;
        // Luma column x (texel center (x + 0.5) / w) must read chroma sample x / 2, whose
        // texel center is (x / 2 + 0.5) / (w / 2), for 4:2:0 and 4:2:2.
        let w = 1920u32;
        for planes in [
            setup_for("p010le", Cs::Cs420),
            setup_for("yuv422p10le", Cs::Cs422),
        ] {
            let (ox, oy) = chroma_offsets(&planes, (w, 1080));
            assert_eq!(
                oy, 0.0,
                "4:2:0 chroma is centered vertically; 4:2:2 is not subsampled"
            );
            for x in [0u32, 2, 100, 1918] {
                let u = (x as f32 + 0.5) / w as f32;
                let chroma_texel = (u + ox) * (w / 2) as f32 - 0.5;
                assert!(
                    (chroma_texel - (x / 2) as f32).abs() < 1e-3,
                    "x {x}: {chroma_texel}"
                );
            }
        }
        // 4:4:4 has no offset.
        let full = setup_for("yuv444p10le", Cs::Cs444);
        assert_eq!(chroma_offsets(&full, (w, 1080)), (0.0, 0.0));
    }

    /// A decoder's surface is larger than its picture, and what lies around that is anything.
    #[test]
    fn no_texel_around_the_picture_is_read() {
        use fc_media::Rect;
        // The texels linear filtering reads at `uv` on an axis of `size`.
        let reads = |uv: f32, size: u32| {
            let at = (f64::from(uv) * f64::from(size) - 0.5).clamp(0.0, f64::from(size - 1));
            // Filters have some 8 bits of weight.
            let at = (at * 256.0).round() / 256.0;
            (at.floor() as u32, at.ceil() as u32)
        };
        let color = ColorSetup::from_profile(
            fc_color::ProfileRegistry::with_builtins()
                .get("rec709")
                .unwrap(),
            None,
            None,
            BitDepth::TEN,
        );
        let planes = setup_for("p010le", fc_media::ChromaSubsampling::Cs420);
        for ((x, y), (width, height), texture) in [
            ((0, 0), (1920, 1080), (1920, 1088)),
            ((0, 0), (3840, 2160), (3840, 2176)),
            ((0, 0), (1080, 1920), (1088, 1920)),
            ((0, 0), (1920, 1080), (1920, 1080)),
            ((0, 0), (853, 479), (896, 512)),
            ((8, 6), (640, 360), (704, 384)),
            ((3, 5), (1, 1), (16, 16)),
        ] {
            let visible = Rect {
                x,
                y,
                width,
                height,
            };
            for rotation in [0, 90, 180, 270] {
                let uv = crate::place(visible, texture, rotation, (1, 1), (1920, 1080)).uv;
                let grade = GradeSettings::default();
                let out = OutputEncoding::Rec709;
                let p = build_params(&planes, &color, &grade, out, uv, texture, None).unwrap();
                let chroma = planes.plane_size(1, texture.0, texture.1);
                for (at, div, size) in [(idx::LUMA_BOX, 1, texture), (idx::CHROMA_BOX, 2, chroma)] {
                    let b = p.0[at];
                    for (lo, hi, from, len, size) in [
                        (b[0], b[2], x, width, size.0),
                        (b[1], b[3], y, height, size.1),
                    ] {
                        let (first, last) = (from / div, (from + len - 1) / div);
                        assert!(lo <= hi, "{visible:?} in {texture:?}");
                        // The outermost texels whole, and nothing beyond them.
                        assert_eq!(
                            reads(lo, size),
                            (first, first),
                            "{visible:?} in {texture:?}"
                        );
                        assert_eq!(reads(hi, size), (last, last), "{visible:?} in {texture:?}");
                    }
                }
            }
        }
    }

    /// Without anything around the picture the limits are the texture's edges, where the sampler
    /// clamps anyway: such a picture reads exactly the texels it would without them.
    #[test]
    fn a_picture_that_fills_its_texture_is_not_limited() {
        use fc_media::ChromaSubsampling as Cs;
        let color = ColorSetup::from_profile(
            fc_color::ProfileRegistry::with_builtins()
                .get("rec709")
                .unwrap(),
            None,
            None,
            BitDepth::TEN,
        );
        let grade = GradeSettings::default();
        let setups = [
            setup_for("p010le", Cs::Cs420),
            setup_for("yuv422p10le", Cs::Cs422),
            setup_for("yuv444p10le", Cs::Cs444),
        ];
        let small = (1..=24).flat_map(|w| (1..=24).map(move |h| (w, h)));
        let large = (25..=8192).step_by(7).map(|w| (w, w * 9 / 16));
        for (width, height) in small.chain(large) {
            let whole = fc_media::Rect {
                x: 0,
                y: 0,
                width,
                height,
            };
            let size = (width, height);
            for rotation in [0, 90, 180, 270] {
                let uv = crate::place(whole, size, rotation, (1, 1), (1920, 1080)).uv;
                for planes in &setups {
                    let out = OutputEncoding::Rec709;
                    let p = build_params(planes, &color, &grade, out, uv, size, None).unwrap();
                    for at in [idx::LUMA_BOX, idx::CHROMA_BOX] {
                        assert_eq!(p.0[at], [0.0, 0.0, 1.0, 1.0], "{size:?} turned {rotation}");
                    }
                }
            }
        }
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
