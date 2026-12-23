//! Thumbnails: one decoded frame, averaged down on the CPU, converted to a Rec.709 display
//! signal through the clip's input profile, rotated for display and cached on disk.
//!
//! Decoding uses software with one thread: for a single small picture that is the cheapest
//! path, needs no GPU device and keeps the GPU free for playback. Workers reuse their open
//! decoder across consecutive clips of the same format via [`fc_media::VideoSession::switch_source`]
//! and drop it as soon as the queue empties.
//!
//! The picture is averaged row-by-row in code-value space before color conversion, so only
//! the output pixels go through color math. Color conversion uses `f32` arithmetic with
//! precomputed 1D lookup tables for the transfer curves, matching `fc_color`'s `f64`
//! [`ReferencePipeline`] within 1/255 per channel.
//!
//! [`Thumbnailer`] runs requests on a small pool with two priorities: visible requests (on
//! screen, or asked for explicitly) and background ones (clips not on screen). How many of
//! each run at once is [`Workers`]: at first what the power profile allows (offscreen
//! thumbnails only plugged in), then what the thumbnailer is given
//! ([`Thumbnailer::set_workers`]), which may be none. Requests that get no worker wait,
//! holding no thread.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};

use fc_color::pipeline::{Grade, OutputTransform, ReferencePipeline, rec709_to_srgb_display};
use fc_color::transfer::{AppleLog, TransferCurve, rec709_oetf};
use fc_color::yuv::yuv_codes_to_rgb;
use fc_color::{BitDepth, InputProfile, Mat3, Range, YuvFormat, YuvMatrix};
use fc_core::{MediaId, Time};
use fc_media::{
    ChromaSubsampling, ColorTags, CpuPlanes, DecodePreferences, FrameData, HardwarePreference,
    MediaError, ProviderRegistry, VideoFrame, VideoSession,
};
use fc_power::{PowerProfile, Workers};
use serde::Serialize;

use crate::cache::{key_bytes, providers_key, write_atomic_cached};
use crate::catalog::SourceRole;
use crate::error::CatalogError;
use crate::file::FileStamp;
use crate::hash::hex_digest;
use crate::pool::{WorkPool, panic_message};
use crate::qoi;
use crate::suggest::{yuv_matrix, yuv_range};

/// Version of the thumbnail cache. Bump when rendering changes. 2: the viewer's highlight
/// roll-off and sRGB monitor encoding (version 1 thumbnails clip and look milky).
pub const THUMBNAIL_FORMAT: u32 = 2;
/// Subfolder of the cache directory for thumbnails.
pub const THUMBNAIL_DIR: &str = "thumb-v2";

/// The box a thumbnail must fit in. Pictures keep their display aspect ratio and are never
/// enlarged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ThumbnailSize {
    pub max_width: u32,
    pub max_height: u32,
}

impl ThumbnailSize {
    /// A 16:9 cell, sharp at 1.5–2× display scaling in a compact media browser.
    pub const DEFAULT: ThumbnailSize = ThumbnailSize {
        max_width: 320,
        max_height: 180,
    };
}

impl Default for ThumbnailSize {
    fn default() -> Self {
        ThumbnailSize::DEFAULT
    }
}

/// Everything needed to render (or find in the cache) one thumbnail. Built by
/// [`crate::Catalog::thumbnail_spec`]; independent of the catalog afterwards.
#[derive(Debug, Clone, PartialEq)]
pub struct ThumbnailSpec {
    pub media: MediaId,
    pub role: SourceRole,
    pub path: PathBuf,
    pub stamp: FileStamp,
    pub stream: u32,
    /// Clockwise display rotation of the decoded picture.
    pub rotation: u16,
    pub sample_aspect_ratio: Option<(u32, u32)>,
    /// The stream's color tags; the decoded frame's own tags take precedence.
    pub tagged: ColorTags,
    /// The input profile to convert through. `None` shows the signal as decoded
    /// (unmanaged), as for sources with no matching profile.
    pub profile: Option<InputProfile>,
    /// The frame displayed at this time; `None` is the first frame.
    pub at: Option<Time>,
    pub size: ThumbnailSize,
}

impl ThumbnailSpec {
    /// The cache key: file identity, providers, frame, size, rotation and the full profile,
    /// so editing a profile or overriding it renders a new thumbnail.
    pub fn cache_key(&self, providers: &str) -> String {
        #[derive(Debug, Serialize)]
        struct Key<'a> {
            format: u32,
            providers: &'a str,
            path: &'a PathBuf,
            stamp: &'a FileStamp,
            stream: u32,
            rotation: u16,
            sar: Option<(u32, u32)>,
            tagged: &'a ColorTags,
            profile: Option<&'a InputProfile>,
            at: Option<Time>,
            size: ThumbnailSize,
        }
        let key = Key {
            format: THUMBNAIL_FORMAT,
            providers,
            path: &self.path,
            stamp: &self.stamp,
            stream: self.stream,
            rotation: self.rotation,
            sar: self.sample_aspect_ratio,
            tagged: &self.tagged,
            profile: self.profile.as_ref(),
            at: self.at,
            size: self.size,
        };
        hex_digest(&key_bytes(&key))
    }
}

/// How a thumbnail's colors were produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbnailColor {
    /// Converted through this input profile to Rec.709.
    Profile(String),
    /// No profile: the decoded signal shown as is.
    Unmanaged,
}

/// A small display-ready picture: RGBA8, rows top to bottom, already rotated. Values are the
/// neutral Rec.709 view re-encoded for an sRGB monitor, as the viewer draws it; show them as
/// they are.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub color: ThumbnailColor,
}

impl fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Thumbnail")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("color", &self.color)
            .finish_non_exhaustive()
    }
}

fn color_of(spec: &ThumbnailSpec) -> ThumbnailColor {
    spec.profile
        .as_ref()
        .map_or(ThumbnailColor::Unmanaged, |p| {
            ThumbnailColor::Profile(p.id.clone())
        })
}

/// Display size fitted into `size`, and the same size before rotation (what is rendered
/// before the final turn).
fn fitted_size(
    width: u32,
    height: u32,
    sar: Option<(u32, u32)>,
    rotation: u16,
    size: ThumbnailSize,
) -> ((u32, u32), (u32, u32)) {
    let (n, d) = sar.unwrap_or((1, 1));
    let w = f64::from(width) * f64::from(n.max(1)) / f64::from(d.max(1));
    let h = f64::from(height);
    let turned = rotation % 180 == 90;
    let (dw, dh) = if turned { (h, w) } else { (w, h) };
    let scale = (f64::from(size.max_width) / dw)
        .min(f64::from(size.max_height) / dh)
        .min(1.0);
    let out = (
        (dw * scale).round().max(1.0) as u32,
        (dh * scale).round().max(1.0) as u32,
    );
    let stored = if turned { (out.1, out.0) } else { out };
    (out, stored)
}

/// Reads Y′CbCr samples from CPU planes: planar (three planes) or semi-planar (luma plus
/// interleaved chroma), 8-bit or 16-bit little-endian containers.
struct Planes<'a> {
    y: (&'a [u8], usize),
    u: (&'a [u8], usize),
    v: (&'a [u8], usize),
    semi: bool,
    wide: bool,
    /// Right shift for samples stored in the high bits (semi-planar 10/12-bit).
    shift: u32,
    sx: u32,
    sy: u32,
}

impl<'a> Planes<'a> {
    fn new(frame: &VideoFrame, cpu: &'a dyn CpuPlanes) -> Result<Planes<'a>, CatalogError> {
        let layout = &frame.layout;
        let unsupported = || CatalogError::PixelLayout(layout.format.clone());
        let (sx, sy) = match layout.chroma {
            ChromaSubsampling::Cs420 => (1, 1),
            ChromaSubsampling::Cs422 => (1, 0),
            ChromaSubsampling::Cs444 => (0, 0),
            ChromaSubsampling::None => return Err(unsupported()),
        };
        let wide = match layout.bit_depth {
            8 => false,
            9..=16 => true,
            _ => return Err(unsupported()),
        };
        let plane = |i: usize| (cpu.plane(i), cpu.stride(i));
        let planes = match cpu.plane_count() {
            2 => Planes {
                y: plane(0),
                u: plane(1),
                v: plane(1),
                semi: true,
                wide,
                shift: if wide {
                    16 - u32::from(layout.bit_depth)
                } else {
                    0
                },
                sx,
                sy,
            },
            3 | 4 if layout.planar => Planes {
                y: plane(0),
                u: plane(1),
                v: plane(2),
                semi: false,
                wide,
                shift: 0,
                sx,
                sy,
            },
            _ => return Err(unsupported()),
        };
        // Every sample the averaging reads must be inside its plane, so a decoder handing
        // over a short buffer gives an error instead of a panic.
        let vis = frame.visible;
        let (right, bottom) = (
            u64::from(vis.x) + u64::from(vis.width),
            u64::from(vis.y) + u64::from(vis.height),
        );
        let bytes = if wide { 2 } else { 1 };
        let (cright, cbottom) = (right.div_ceil(1 << sx), bottom.div_ceil(1 << sy));
        let chroma_samples = if planes.semi { 2 } else { 1 };
        let fits = vis.width > 0
            && vis.height > 0
            && covers(planes.y, bottom, right * bytes)
            && covers(planes.u, cbottom, cright * chroma_samples * bytes)
            && covers(planes.v, cbottom, cright * chroma_samples * bytes);
        if !fits {
            return Err(CatalogError::PixelLayout(format!(
                "{} planes smaller than the visible picture",
                layout.format
            )));
        }
        Ok(planes)
    }

    /// Sum of samples `index` (in sample units, with `step` between consecutive ones) over
    /// columns `x0..x1` and rows `y0..y1` of a plane. Used by the `f64` reference path.
    fn sum(
        &self,
        plane: (&[u8], usize),
        xs: (usize, usize),
        ys: (usize, usize),
        step: usize,
        offset: usize,
    ) -> u64 {
        let (data, stride) = plane;
        let mut total = 0u64;
        for y in ys.0..ys.1 {
            let row = &data[y * stride..];
            if self.wide {
                for x in xs.0..xs.1 {
                    let i = (x * step + offset) * 2;
                    total += u64::from(u16::from_le_bytes([row[i], row[i + 1]]));
                }
            } else {
                for x in xs.0..xs.1 {
                    total += u64::from(row[x * step + offset]);
                }
            }
        }
        total
    }
}

/// Whether `rows` rows of `row_bytes` bytes each fit in a plane with the given stride.
fn covers((data, stride): (&[u8], usize), rows: u64, row_bytes: u64) -> bool {
    let stride = stride as u64;
    rows == 0
        || (row_bytes <= stride
            && (rows - 1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(row_bytes))
                .is_some_and(|n| n <= data.len() as u64))
}

// ---------------------------------------------------------------------------------------
// Fast f32 + 1D LUT color conversion (verified against `ReferencePipeline`)
// ---------------------------------------------------------------------------------------

const OUT_LUT_STEPS: usize = 4096;
const IN_LUT_MIN: f32 = -0.25;
const IN_LUT_MAX: f32 = 1.25;
const IN_LUT_SCALE: f32 = 4096.0;
const IN_LUT_STEPS: usize = 6144; // (1.25 - (-0.25)) * 4096; 0.0 and 1.0 land on exact indices.

type OutLut = [f32; OUT_LUT_STEPS + 1];
type InLutTable = [f32; IN_LUT_STEPS + 1];

fn linear_rec709_to_srgb_lut() -> &'static OutLut {
    static LUT: OnceLock<Box<OutLut>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = Box::new([0.0f32; OUT_LUT_STEPS + 1]);
        for (i, slot) in table.iter_mut().enumerate() {
            let l = i as f64 / OUT_LUT_STEPS as f64;
            let srgb = rec709_to_srgb_display([rec709_oetf(l); 3])[0];
            *slot = (srgb.clamp(0.0, 1.0) * 255.0) as f32;
        }
        table
    })
}

fn rec709_to_srgb_lut() -> &'static OutLut {
    static LUT: OnceLock<Box<OutLut>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = Box::new([0.0f32; OUT_LUT_STEPS + 1]);
        for (i, slot) in table.iter_mut().enumerate() {
            let v = i as f64 / OUT_LUT_STEPS as f64;
            let srgb = rec709_to_srgb_display([v; 3])[0];
            *slot = (srgb.clamp(0.0, 1.0) * 255.0) as f32;
        }
        table
    })
}

fn build_in_lut(curve: &TransferCurve) -> Box<InLutTable> {
    let mut table = Box::new([0.0f32; IN_LUT_STEPS + 1]);
    for (i, slot) in table.iter_mut().enumerate() {
        let v = f64::from(IN_LUT_MIN) + i as f64 / f64::from(IN_LUT_SCALE);
        *slot = curve.to_linear(v) as f32;
    }
    table
}

fn apple_log_published_lut() -> &'static InLutTable {
    static LUT: OnceLock<Box<InLutTable>> = OnceLock::new();
    LUT.get_or_init(|| build_in_lut(&TransferCurve::AppleLog(AppleLog::PUBLISHED)))
}

fn rec709_in_lut() -> &'static InLutTable {
    static LUT: OnceLock<Box<InLutTable>> = OnceLock::new();
    LUT.get_or_init(|| build_in_lut(&TransferCurve::Rec709))
}

fn srgb_in_lut() -> &'static InLutTable {
    static LUT: OnceLock<Box<InLutTable>> = OnceLock::new();
    LUT.get_or_init(|| build_in_lut(&TransferCurve::Srgb))
}

#[inline(always)]
fn sample_out_lut_u8(lut: &OutLut, v: f32) -> u8 {
    let v = if v > 0.0 { v.min(1.0) } else { 0.0 };
    let t = v * (OUT_LUT_STEPS as f32);
    let i = (t as usize).min(OUT_LUT_STEPS - 1);
    let frac = t - i as f32;
    let out = lut[i] + frac * (lut[i + 1] - lut[i]);
    (out + 0.5) as u8
}

#[inline(always)]
fn sample_in_lut(lut: &InLutTable, curve: &TransferCurve, v: f32) -> f32 {
    if (IN_LUT_MIN..=IN_LUT_MAX).contains(&v) {
        let t = (v - IN_LUT_MIN) * IN_LUT_SCALE;
        let i = (t as usize).min(IN_LUT_STEPS - 1);
        let frac = t - i as f32;
        lut[i] + frac * (lut[i + 1] - lut[i])
    } else {
        curve.to_linear(f64::from(v)) as f32
    }
}

#[derive(Clone, Copy)]
struct FastYuv {
    luma_zero: f32,
    inv_luma_span: f32,
    chroma_zero: f32,
    cr_r: f32,
    cb_g: f32,
    cr_g: f32,
    cb_b: f32,
}

impl FastYuv {
    fn new(format: &YuvFormat) -> FastYuv {
        let l = format.range.levels(format.depth);
        let (kr, kb) = format.matrix.coefficients();
        let kg = 1.0 - kr - kb;
        let inv_c = 1.0 / l.chroma_span;
        FastYuv {
            luma_zero: l.luma_zero as f32,
            inv_luma_span: (1.0 / l.luma_span) as f32,
            chroma_zero: l.chroma_zero as f32,
            cr_r: (2.0 * (1.0 - kr) * inv_c) as f32,
            cb_g: (-2.0 * kb * (1.0 - kb) / kg * inv_c) as f32,
            cr_g: (-2.0 * kr * (1.0 - kr) / kg * inv_c) as f32,
            cb_b: (2.0 * (1.0 - kb) * inv_c) as f32,
        }
    }

    #[inline(always)]
    fn to_rgb(self, y: f32, u: f32, v: f32) -> [f32; 3] {
        let yp = (y - self.luma_zero) * self.inv_luma_span;
        let cb = u - self.chroma_zero;
        let cr = v - self.chroma_zero;
        [
            yp + self.cr_r * cr,
            yp + self.cb_g * cb + self.cr_g * cr,
            yp + self.cb_b * cb,
        ]
    }
}

enum InputTransfer {
    Identity,
    Static(&'static InLutTable, TransferCurve),
    Owned(Box<InLutTable>, TransferCurve),
}

impl InputTransfer {
    fn for_curve(curve: &TransferCurve) -> InputTransfer {
        match curve {
            TransferCurve::Linear => InputTransfer::Identity,
            TransferCurve::Rec709 => InputTransfer::Static(rec709_in_lut(), TransferCurve::Rec709),
            TransferCurve::Srgb => InputTransfer::Static(srgb_in_lut(), TransferCurve::Srgb),
            TransferCurve::AppleLog(p) if *p == AppleLog::PUBLISHED => {
                InputTransfer::Static(apple_log_published_lut(), curve.clone())
            }
            other => InputTransfer::Owned(build_in_lut(other), other.clone()),
        }
    }

    #[inline(always)]
    fn to_linear(&self, v: f32) -> f32 {
        match self {
            InputTransfer::Identity => v,
            InputTransfer::Static(lut, curve) => sample_in_lut(lut, curve, v),
            InputTransfer::Owned(lut, curve) => sample_in_lut(lut, curve, v),
        }
    }
}

enum FastColorPath {
    /// Unmanaged or identity Rec.709 profile: Y′CbCr → R′G′B′ → Rec.709-to-sRGB display LUT.
    DirectRec709 {
        yuv: FastYuv,
        out_lut: &'static OutLut,
    },
    /// General managed profile: Y′CbCr → input transfer LUT → combined primaries matrix →
    /// optional highlight shoulder → linear-to-sRGB display LUT.
    Managed {
        yuv: FastYuv,
        input: InputTransfer,
        matrix: Option<[[f32; 3]; 3]>,
        /// `(knee, scale_a, scale_a * scale_a)`
        shoulder: Option<(f32, f32, f32)>,
        out_lut: &'static OutLut,
    },
}

impl FastColorPath {
    fn new(
        profile: Option<&InputProfile>,
        matrix: Option<YuvMatrix>,
        range: Option<Range>,
        depth: BitDepth,
    ) -> Result<FastColorPath, CatalogError> {
        let Some(profile) = profile else {
            let fmt = YuvFormat {
                matrix: matrix.unwrap_or(YuvMatrix::Bt709),
                range: range.unwrap_or(Range::Limited),
                depth,
            };
            return Ok(FastColorPath::DirectRec709 {
                yuv: FastYuv::new(&fmt),
                out_lut: rec709_to_srgb_lut(),
            });
        };
        let fmt = profile.yuv_format(matrix, range, depth);
        let yuv = FastYuv::new(&fmt);
        let to_working = profile.to_working_matrix()?;
        let output = OutputTransform::rec709_view(&profile.transfer);
        let combined = output.from_working * to_working;
        let is_identity = combined.max_abs_diff(&Mat3::IDENTITY) < 1e-6;
        let shoulder = output.shoulder.map(|s| {
            let knee = s.knee as f32;
            let a = s.scale() as f32;
            (knee, a, a * a)
        });
        if is_identity && shoulder.is_none() && profile.transfer == TransferCurve::Rec709 {
            return Ok(FastColorPath::DirectRec709 {
                yuv,
                out_lut: rec709_to_srgb_lut(),
            });
        }
        let mat = if is_identity {
            None
        } else {
            let r = combined.rows();
            Some([
                [r[0][0] as f32, r[0][1] as f32, r[0][2] as f32],
                [r[1][0] as f32, r[1][1] as f32, r[1][2] as f32],
                [r[2][0] as f32, r[2][1] as f32, r[2][2] as f32],
            ])
        };
        Ok(FastColorPath::Managed {
            yuv,
            input: InputTransfer::for_curve(&profile.transfer),
            matrix: mat,
            shoulder,
            out_lut: linear_rec709_to_srgb_lut(),
        })
    }

    #[inline(always)]
    fn rgba_u8(&self, y: f32, u: f32, v: f32) -> [u8; 4] {
        match self {
            FastColorPath::DirectRec709 { yuv, out_lut } => {
                let rgb = yuv.to_rgb(y, u, v);
                [
                    sample_out_lut_u8(out_lut, rgb[0]),
                    sample_out_lut_u8(out_lut, rgb[1]),
                    sample_out_lut_u8(out_lut, rgb[2]),
                    255,
                ]
            }
            FastColorPath::Managed {
                yuv,
                input,
                matrix,
                shoulder,
                out_lut,
            } => {
                let rgb = yuv.to_rgb(y, u, v);
                let lin = [
                    input.to_linear(rgb[0]),
                    input.to_linear(rgb[1]),
                    input.to_linear(rgb[2]),
                ];
                let disp = match matrix {
                    Some(m) => [
                        m[0][0] * lin[0] + m[0][1] * lin[1] + m[0][2] * lin[2],
                        m[1][0] * lin[0] + m[1][1] * lin[1] + m[1][2] * lin[2],
                        m[2][0] * lin[0] + m[2][1] * lin[1] + m[2][2] * lin[2],
                    ],
                    None => lin,
                };
                let encode = |mut c: f32| -> u8 {
                    if c <= 0.0 || c.is_nan() {
                        return 0;
                    }
                    if let Some((knee, a, a_sq)) = shoulder
                        && c > *knee
                    {
                        c = *knee + *a - *a_sq / (*a + (c - *knee));
                    }
                    sample_out_lut_u8(out_lut, c)
                };
                [encode(disp[0]), encode(disp[1]), encode(disp[2]), 255]
            }
        }
    }
}

/// Reusable scratch buffers for row-major box downscaling.
#[derive(Default)]
struct ScaleScratch {
    cols: Vec<(usize, usize)>,
    ccols: Vec<(usize, usize)>,
    col_inv_w: Vec<f32>,
    ccol_inv_w: Vec<f32>,
    y_sums: Vec<u64>,
    u_sums: Vec<u64>,
    v_sums: Vec<u64>,
}

fn fill_spans(out: &mut Vec<(usize, usize)>, n: u32, start: u32, len: u32) {
    out.clear();
    out.reserve(n as usize);
    for i in 0..n {
        let a = u64::from(start) + u64::from(i) * u64::from(len) / u64::from(n);
        let b = u64::from(start) + u64::from(i + 1) * u64::from(len) / u64::from(n);
        out.push((a as usize, b.max(a + 1) as usize));
    }
}

#[inline(always)]
fn chroma_span((a, b): (usize, usize), s: u32) -> (usize, usize) {
    let a2 = a >> s;
    let b2 = ((b + (1 << s) - 1) >> s).max(a2 + 1);
    (a2, b2)
}

fn accumulate_planar_rows(
    (data, stride): (&[u8], usize),
    wide: bool,
    cols: &[(usize, usize)],
    ys: (usize, usize),
    sums: &mut [u64],
) {
    sums.fill(0);
    if wide {
        for y in ys.0..ys.1 {
            let row = &data[y * stride..];
            for (acc, &(x0, x1)) in sums.iter_mut().zip(cols) {
                let slice = &row[x0 * 2..x1 * 2];
                if slice.len() <= 131_070 {
                    let mut s = 0u32;
                    for &pair in slice.as_chunks::<2>().0 {
                        s += u32::from(u16::from_le_bytes(pair));
                    }
                    *acc += u64::from(s);
                } else {
                    let mut s = 0u64;
                    for &pair in slice.as_chunks::<2>().0 {
                        s += u64::from(u16::from_le_bytes(pair));
                    }
                    *acc += s;
                }
            }
        }
    } else {
        for y in ys.0..ys.1 {
            let row = &data[y * stride..];
            for (acc, &(x0, x1)) in sums.iter_mut().zip(cols) {
                let mut s = 0u32;
                for &b in &row[x0..x1] {
                    s += u32::from(b);
                }
                *acc += u64::from(s);
            }
        }
    }
}

fn accumulate_semi_chroma_rows(
    (data, stride): (&[u8], usize),
    wide: bool,
    ccols: &[(usize, usize)],
    cys: (usize, usize),
    u_sums: &mut [u64],
    v_sums: &mut [u64],
) {
    u_sums.fill(0);
    v_sums.fill(0);
    if wide {
        for y in cys.0..cys.1 {
            let row = &data[y * stride..];
            for ((u_acc, v_acc), &(cx0, cx1)) in u_sums.iter_mut().zip(v_sums.iter_mut()).zip(ccols)
            {
                let slice = &row[cx0 * 4..cx1 * 4];
                if slice.len() <= 262_140 {
                    let (mut su, mut sv) = (0u32, 0u32);
                    for &quad in slice.as_chunks::<4>().0 {
                        su += u32::from(u16::from_le_bytes([quad[0], quad[1]]));
                        sv += u32::from(u16::from_le_bytes([quad[2], quad[3]]));
                    }
                    *u_acc += u64::from(su);
                    *v_acc += u64::from(sv);
                } else {
                    let (mut su, mut sv) = (0u64, 0u64);
                    for &quad in slice.as_chunks::<4>().0 {
                        su += u64::from(u16::from_le_bytes([quad[0], quad[1]]));
                        sv += u64::from(u16::from_le_bytes([quad[2], quad[3]]));
                    }
                    *u_acc += su;
                    *v_acc += sv;
                }
            }
        }
    } else {
        for y in cys.0..cys.1 {
            let row = &data[y * stride..];
            for ((u_acc, v_acc), &(cx0, cx1)) in u_sums.iter_mut().zip(v_sums.iter_mut()).zip(ccols)
            {
                let slice = &row[cx0 * 2..cx1 * 2];
                let (mut su, mut sv) = (0u32, 0u32);
                for &pair in slice.as_chunks::<2>().0 {
                    su += u32::from(pair[0]);
                    sv += u32::from(pair[1]);
                }
                *u_acc += u64::from(su);
                *v_acc += u64::from(sv);
            }
        }
    }
}

fn thumbnail_decode_prefs() -> DecodePreferences {
    DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 1,
        ..Default::default()
    }
}

/// A decoder kept open between clips, and the color tags of the stream it was opened or
/// switched for.
type ReusedSession = (Box<dyn VideoSession>, ColorTags);

fn decode_thumbnail_frame(
    spec: &ThumbnailSpec,
    registry: &ProviderRegistry,
    session_slot: &mut Option<ReusedSession>,
) -> Result<VideoFrame, CatalogError> {
    if let Some((session, tagged)) = session_slot.as_mut() {
        // A switched decoder keeps the first stream's container color tags and stamps them
        // on frames whose bitstream carries none, so only a stream tagged the same way may
        // continue on it; anything else opens a decoder of its own.
        let switched = *tagged == spec.tagged
            && session
                .switch_source(&spec.path, spec.stream)
                .unwrap_or(false);
        if switched {
            let sought = match spec.at {
                Some(at) => session.seek(at),
                None => Ok(()),
            };
            if sought.is_ok()
                && let Ok(Some(frame)) = session.next_frame()
            {
                return Ok(frame);
            }
        }
        *session_slot = None;
    }
    let prefs = thumbnail_decode_prefs();
    let mut session = registry.open_video(&spec.path, spec.stream, &prefs)?;
    if let Some(at) = spec.at {
        session.seek(at)?;
    }
    let frame = session.next_frame()?.ok_or_else(|| {
        MediaError::Unsupported(format!("{} has no video frames", spec.path.display()))
    })?;
    *session_slot = Some((session, spec.tagged.clone()));
    Ok(frame)
}

fn render_frame_fast(
    spec: &ThumbnailSpec,
    frame: &VideoFrame,
    scratch: &mut ScaleScratch,
) -> Result<Thumbnail, CatalogError> {
    let FrameData::Cpu(cpu) = &frame.data else {
        return Err(CatalogError::PixelLayout("GPU surface".into()));
    };
    let planes = Planes::new(frame, cpu.as_ref())?;
    let depth = BitDepth::new(frame.layout.bit_depth)
        .ok_or_else(|| CatalogError::PixelLayout(frame.layout.format.clone()))?;

    let matrix = yuv_matrix(&frame.color.matrix).or_else(|| yuv_matrix(&spec.tagged.matrix));
    let range = yuv_range(frame.color.range).or_else(|| yuv_range(spec.tagged.range));
    let color = FastColorPath::new(spec.profile.as_ref(), matrix, range, depth)?;

    let vis = frame.visible;
    let (display, (ow, oh)) = fitted_size(
        vis.width,
        vis.height,
        spec.sample_aspect_ratio,
        spec.rotation,
        spec.size,
    );
    let (ow_u, oh_u) = (ow as usize, oh as usize);
    let (dw_u, dh_u) = (display.0 as usize, display.1 as usize);

    fill_spans(&mut scratch.cols, ow, vis.x, vis.width);
    scratch.ccols.clear();
    scratch
        .ccols
        .extend(scratch.cols.iter().map(|&s| chroma_span(s, planes.sx)));
    scratch.col_inv_w.clear();
    scratch
        .col_inv_w
        .extend(scratch.cols.iter().map(|&(a, b)| 1.0f32 / (b - a) as f32));
    scratch.ccol_inv_w.clear();
    scratch
        .ccol_inv_w
        .extend(scratch.ccols.iter().map(|&(a, b)| 1.0f32 / (b - a) as f32));
    scratch.y_sums.resize(ow_u, 0);
    scratch.u_sums.resize(ow_u, 0);
    scratch.v_sums.resize(ow_u, 0);

    let inv_scale = 1.0f32 / (1u32 << planes.shift) as f32;
    let mut rgba = vec![0u8; dw_u * dh_u * 4];
    let rot = spec.rotation % 360;
    let mut last_cys: Option<(usize, usize)> = None;

    for oy in 0..oh {
        let y0 = u64::from(vis.y) + u64::from(oy) * u64::from(vis.height) / u64::from(oh);
        let y1 = u64::from(vis.y) + u64::from(oy + 1) * u64::from(vis.height) / u64::from(oh);
        let ys = (y0 as usize, y1.max(y0 + 1) as usize);
        let cys = chroma_span(ys, planes.sy);

        accumulate_planar_rows(
            planes.y,
            planes.wide,
            &scratch.cols,
            ys,
            &mut scratch.y_sums,
        );
        if last_cys != Some(cys) {
            if planes.semi {
                accumulate_semi_chroma_rows(
                    planes.u,
                    planes.wide,
                    &scratch.ccols,
                    cys,
                    &mut scratch.u_sums,
                    &mut scratch.v_sums,
                );
            } else {
                accumulate_planar_rows(
                    planes.u,
                    planes.wide,
                    &scratch.ccols,
                    cys,
                    &mut scratch.u_sums,
                );
                accumulate_planar_rows(
                    planes.v,
                    planes.wide,
                    &scratch.ccols,
                    cys,
                    &mut scratch.v_sums,
                );
            }
            last_cys = Some(cys);
        }

        let inv_y_rows = inv_scale / (ys.1 - ys.0) as f32;
        let inv_c_rows = inv_scale / (cys.1 - cys.0) as f32;
        let oy_u = oy as usize;

        match rot {
            90 => {
                let dx = oh_u - 1 - oy_u;
                for ox in 0..ow_u {
                    let y = scratch.y_sums[ox] as f32 * scratch.col_inv_w[ox] * inv_y_rows;
                    let u = scratch.u_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    let v = scratch.v_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    let dst = (ox * dw_u + dx) * 4;
                    rgba[dst..dst + 4].copy_from_slice(&color.rgba_u8(y, u, v));
                }
            }
            180 => {
                let dy = oh_u - 1 - oy_u;
                for ox in 0..ow_u {
                    let y = scratch.y_sums[ox] as f32 * scratch.col_inv_w[ox] * inv_y_rows;
                    let u = scratch.u_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    let v = scratch.v_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    let dst = (dy * dw_u + (ow_u - 1 - ox)) * 4;
                    rgba[dst..dst + 4].copy_from_slice(&color.rgba_u8(y, u, v));
                }
            }
            270 => {
                let dx = oy_u;
                for ox in 0..ow_u {
                    let y = scratch.y_sums[ox] as f32 * scratch.col_inv_w[ox] * inv_y_rows;
                    let u = scratch.u_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    let v = scratch.v_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    let dst = ((ow_u - 1 - ox) * dw_u + dx) * 4;
                    rgba[dst..dst + 4].copy_from_slice(&color.rgba_u8(y, u, v));
                }
            }
            _ => {
                let row_out = &mut rgba[oy_u * dw_u * 4..(oy_u + 1) * dw_u * 4];
                for (ox, px) in row_out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let y = scratch.y_sums[ox] as f32 * scratch.col_inv_w[ox] * inv_y_rows;
                    let u = scratch.u_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    let v = scratch.v_sums[ox] as f32 * scratch.ccol_inv_w[ox] * inv_c_rows;
                    *px = color.rgba_u8(y, u, v);
                }
            }
        }
    }

    Ok(Thumbnail {
        width: display.0,
        height: display.1,
        rgba,
        color: color_of(spec),
    })
}

/// Renders a thumbnail, without the cache. `cancelled` is checked after decoding.
pub fn render_thumbnail(
    spec: &ThumbnailSpec,
    registry: &ProviderRegistry,
    cancelled: &AtomicBool,
) -> Result<Thumbnail, CatalogError> {
    let mut session = None;
    let mut scratch = ScaleScratch::default();
    render_thumbnail_with_state(spec, registry, cancelled, &mut session, &mut scratch)
}

fn render_thumbnail_with_state(
    spec: &ThumbnailSpec,
    registry: &ProviderRegistry,
    cancelled: &AtomicBool,
    session_slot: &mut Option<ReusedSession>,
    scratch: &mut ScaleScratch,
) -> Result<Thumbnail, CatalogError> {
    let frame = decode_thumbnail_frame(spec, registry, session_slot)?;
    if cancelled.load(Ordering::Acquire) {
        return Err(CatalogError::Cancelled);
    }
    let thumb = render_frame_fast(spec, &frame, scratch)?;
    drop(frame);
    Ok(thumb)
}

// ---------------------------------------------------------------------------------------
// Exact f64 reference path (kept for accuracy verification tests)
// ---------------------------------------------------------------------------------------

enum ReferenceColorPath {
    Managed(Box<ReferencePipeline>),
    Unmanaged(YuvFormat),
}

impl ReferenceColorPath {
    fn rgb(&self, codes: [f64; 3]) -> [f64; 3] {
        match self {
            ReferenceColorPath::Managed(p) => rec709_to_srgb_display(p.process(codes)),
            ReferenceColorPath::Unmanaged(f) => rec709_to_srgb_display(yuv_codes_to_rgb(codes, f)),
        }
    }
}

/// Renders a thumbnail through `fc_color`'s exact `f64` [`ReferencePipeline`]. Kept so tests
/// can verify the fast path stays within 1/255 per channel on real footage.
pub fn render_thumbnail_reference(
    spec: &ThumbnailSpec,
    registry: &ProviderRegistry,
    cancelled: &AtomicBool,
) -> Result<Thumbnail, CatalogError> {
    let prefs = thumbnail_decode_prefs();
    let frame = {
        let mut session = registry.open_video(&spec.path, spec.stream, &prefs)?;
        if let Some(at) = spec.at {
            session.seek(at)?;
        }
        session.next_frame()?.ok_or_else(|| {
            MediaError::Unsupported(format!("{} has no video frames", spec.path.display()))
        })?
    };
    if cancelled.load(Ordering::Acquire) {
        return Err(CatalogError::Cancelled);
    }
    let FrameData::Cpu(cpu) = &frame.data else {
        return Err(CatalogError::PixelLayout("GPU surface".into()));
    };
    let planes = Planes::new(&frame, cpu.as_ref())?;
    let depth = BitDepth::new(frame.layout.bit_depth)
        .ok_or_else(|| CatalogError::PixelLayout(frame.layout.format.clone()))?;

    let matrix = yuv_matrix(&frame.color.matrix).or_else(|| yuv_matrix(&spec.tagged.matrix));
    let range = yuv_range(frame.color.range).or_else(|| yuv_range(spec.tagged.range));
    let color = match &spec.profile {
        Some(profile) => ReferenceColorPath::Managed(Box::new(ReferencePipeline::new(
            profile,
            profile.yuv_format(matrix, range, depth),
            Grade::NEUTRAL,
            OutputTransform::rec709_view(&profile.transfer),
        )?)),
        None => ReferenceColorPath::Unmanaged(YuvFormat {
            matrix: matrix.unwrap_or(YuvMatrix::Bt709),
            range: range.unwrap_or(Range::Limited),
            depth,
        }),
    };

    let vis = frame.visible;
    let (display, (ow, oh)) = fitted_size(
        vis.width,
        vis.height,
        spec.sample_aspect_ratio,
        spec.rotation,
        spec.size,
    );
    let mut cols = Vec::new();
    let mut rows = Vec::new();
    fill_spans(&mut cols, ow, vis.x, vis.width);
    fill_spans(&mut rows, oh, vis.y, vis.height);
    let (cstep, uoff, voff) = if planes.semi { (2, 0, 1) } else { (1, 0, 0) };
    let scale = f64::from(1u32 << planes.shift);

    let mut rgba = Vec::with_capacity(ow as usize * oh as usize * 4);
    for &ys in &rows {
        let cys = chroma_span(ys, planes.sy);
        for &xs in &cols {
            let cxs = chroma_span(xs, planes.sx);
            let n_luma = ((xs.1 - xs.0) * (ys.1 - ys.0)) as f64;
            let n_chroma = ((cxs.1 - cxs.0) * (cys.1 - cys.0)) as f64;
            let y = planes.sum(planes.y, xs, ys, 1, 0) as f64 / n_luma / scale;
            let u = planes.sum(planes.u, cxs, cys, cstep, uoff) as f64 / n_chroma / scale;
            let v = planes.sum(planes.v, cxs, cys, cstep, voff) as f64 / n_chroma / scale;
            let rgb = color.rgb([y, u, v]);
            rgba.extend(rgb.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8));
            rgba.push(255);
        }
    }
    drop(frame);
    let rgba = rotate_cw(&rgba, ow, oh, spec.rotation);
    Ok(Thumbnail {
        width: display.0,
        height: display.1,
        rgba,
        color: color_of(spec),
    })
}

/// Rotates an RGBA8 image clockwise by 0, 90, 180 or 270 degrees.
fn rotate_cw(rgba: &[u8], w: u32, h: u32, degrees: u16) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let px = |x: usize, y: usize| &rgba[(y * w + x) * 4..(y * w + x) * 4 + 4];
    let mut out = Vec::with_capacity(rgba.len());
    match degrees % 360 {
        90 => {
            // Output is h wide and w tall; output (x', y') comes from (y', h - 1 - x').
            for y2 in 0..w {
                for x2 in 0..h {
                    out.extend_from_slice(px(y2, h - 1 - x2));
                }
            }
        }
        180 => {
            for y2 in 0..h {
                for x2 in 0..w {
                    out.extend_from_slice(px(w - 1 - x2, h - 1 - y2));
                }
            }
        }
        270 => {
            for y2 in 0..w {
                for x2 in 0..h {
                    out.extend_from_slice(px(w - 1 - y2, x2));
                }
            }
        }
        _ => out.extend_from_slice(rgba),
    }
    out
}

/// Thumbnails on disk as QOI images, named by [`ThumbnailSpec::cache_key`].
#[derive(Debug, Clone)]
pub struct ThumbnailCache {
    dir: Option<PathBuf>,
    dir_created: Arc<AtomicBool>,
}

impl ThumbnailCache {
    pub fn new(cache_dir: &std::path::Path) -> ThumbnailCache {
        ThumbnailCache {
            dir: Some(cache_dir.join(THUMBNAIL_DIR)),
            dir_created: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn disabled() -> ThumbnailCache {
        ThumbnailCache {
            dir: None,
            dir_created: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn load(&self, key: &str, color: ThumbnailColor) -> Option<Thumbnail> {
        let bytes = std::fs::read(self.dir.as_ref()?.join(format!("{key}.qoi"))).ok()?;
        let (width, height, rgba) = qoi::decode_rgba(&bytes)?;
        Some(Thumbnail {
            width,
            height,
            rgba,
            color,
        })
    }

    pub fn store(&self, key: &str, thumb: &Thumbnail) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let bytes = qoi::encode_rgba(thumb.width, thumb.height, &thumb.rgba);
        write_atomic_cached(dir, &format!("{key}.qoi"), &bytes, &self.dir_created)
    }
}

/// How urgent a thumbnail request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbnailPriority {
    /// On screen, or requested by the user.
    Visible,
    /// Not on screen.
    Background,
}

impl ThumbnailPriority {
    fn lane(self) -> usize {
        match self {
            ThumbnailPriority::Visible => 0,
            ThumbnailPriority::Background => 1,
        }
    }
}

/// Results from a [`Thumbnailer`]. Cancelled requests produce no event.
#[derive(Debug, Clone)]
pub enum ThumbnailEvent {
    Ready {
        ticket: u64,
        media: MediaId,
        thumbnail: Arc<Thumbnail>,
        /// Read from the disk cache rather than decoded.
        cached: bool,
    },
    Failed {
        ticket: u64,
        media: MediaId,
        error: String,
    },
}

struct ThumbJob {
    ticket: u64,
    spec: ThumbnailSpec,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct ThumbWorkerState {
    session: Option<ReusedSession>,
    scratch: ScaleScratch,
}

struct ThumbShared {
    registry: ProviderRegistry,
    cache: ThumbnailCache,
    providers: String,
    events: Mutex<Sender<ThumbnailEvent>>,
}

impl ThumbShared {
    fn run(&self, job: ThumbJob, state: &mut ThumbWorkerState) {
        if job.cancelled.load(Ordering::Acquire) {
            return;
        }
        let key = job.spec.cache_key(&self.providers);
        let result = match self.cache.load(&key, color_of(&job.spec)) {
            Some(t) => Ok((t, true)),
            // A decoder that panics on a damaged file still answers the request.
            None => {
                let res = catch_unwind(AssertUnwindSafe(|| {
                    render_thumbnail_with_state(
                        &job.spec,
                        &self.registry,
                        &job.cancelled,
                        &mut state.session,
                        &mut state.scratch,
                    )
                }));
                match res {
                    Ok(r) => r.map(|t| {
                        // Another file may be at the path by now: its picture must not be
                        // found under this one's size and time once this one is back.
                        if FileStamp::read(&job.spec.path).is_ok_and(|s| s == job.spec.stamp) {
                            let _ = self.cache.store(&key, &t);
                        }
                        (t, false)
                    }),
                    Err(panic) => {
                        state.session = None;
                        Err(CatalogError::Internal(panic_message(panic.as_ref())))
                    }
                }
            }
        };
        if job.cancelled.load(Ordering::Acquire) {
            return;
        }
        let event = match result {
            Ok((thumbnail, cached)) => ThumbnailEvent::Ready {
                ticket: job.ticket,
                media: job.spec.media,
                thumbnail: Arc::new(thumbnail),
                cached,
            },
            Err(CatalogError::Cancelled) => return,
            Err(e) => ThumbnailEvent::Failed {
                ticket: job.ticket,
                media: job.spec.media,
                error: e.to_string(),
            },
        };
        let _ = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(event);
    }
}

/// A pending thumbnail request.
pub struct ThumbnailTicket {
    id: u64,
    cancelled: Arc<AtomicBool>,
    pool: WorkPool<ThumbJob, ThumbWorkerState>,
}

impl fmt::Debug for ThumbnailTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThumbnailTicket")
            .field("id", &self.id)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ThumbnailTicket {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Withdraws the request. A render already running finishes but reports nothing.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let id = self.id;
        self.pool.take_where(|j| j.ticket == id);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Moves a queued request to the front of another priority, for example when its clip
    /// scrolls into view.
    pub fn set_priority(&self, priority: ThumbnailPriority) {
        let id = self.id;
        self.pool.move_to_front(priority.lane(), |j| j.ticket == id);
    }
}

/// Renders thumbnails on a small pool, visible requests first.
pub struct Thumbnailer {
    pool: WorkPool<ThumbJob, ThumbWorkerState>,
    next_ticket: AtomicU64,
}

impl fmt::Debug for Thumbnailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Thumbnailer")
            .field("pool", &self.pool)
            .finish()
    }
}

impl Thumbnailer {
    /// A thumbnailer and the channel its results arrive on. `cache_dir` holds the thumbnail
    /// cache (see [`THUMBNAIL_DIR`]); `None` disables it.
    pub fn new(
        registry: ProviderRegistry,
        cache_dir: Option<&std::path::Path>,
        power: &PowerProfile,
    ) -> (Thumbnailer, Receiver<ThumbnailEvent>) {
        let (tx, rx) = channel();
        let shared = Arc::new(ThumbShared {
            providers: providers_key(&registry),
            registry,
            cache: cache_dir.map_or_else(ThumbnailCache::disabled, ThumbnailCache::new),
            events: Mutex::new(tx),
        });
        let pool = WorkPool::new_with_state(
            "thumbnails",
            2,
            move |job: ThumbJob, _, state: &mut ThumbWorkerState| shared.run(job, state),
        );
        let thumbnailer = Thumbnailer {
            pool,
            next_ticket: AtomicU64::new(1),
        };
        thumbnailer.set_workers(Workers::alone(power, power.background.thumbnails_offscreen));
        (thumbnailer, rx)
    }

    /// Queues a request. Its result arrives as a [`ThumbnailEvent`] with the ticket's id.
    pub fn request(&self, spec: ThumbnailSpec, priority: ThumbnailPriority) -> ThumbnailTicket {
        let id = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.pool.push(
            priority.lane(),
            ThumbJob {
                ticket: id,
                spec,
                cancelled: Arc::clone(&cancelled),
            },
            false,
        );
        ThumbnailTicket {
            id,
            cancelled,
            pool: self.pool.clone(),
        }
    }

    /// How many renders run at once from now on. Ones running already finish; requests that
    /// get no worker wait, holding no thread, until they do.
    pub fn set_workers(&self, workers: Workers) {
        let lanes = [workers.on_screen, workers.background].map(usize::from);
        self.pool.set_limits(lanes.iter().sum(), &lanes);
    }

    /// Calls `listener` with the workers the requests could use, now and whenever that
    /// changes, from whichever thread changed it: it must not wait or call the thumbnailer.
    pub fn on_demand(&self, listener: impl Fn(Workers) + Send + Sync + 'static) {
        self.pool.on_jobs(Workers::MOST.into(), move |jobs| {
            listener(Workers {
                on_screen: jobs[0] as u16,
                background: jobs[1] as u16,
            });
        });
    }

    /// Withdraws every queued background request, for example after a big scroll.
    pub fn cancel_background(&self) {
        for job in self.pool.take_lane(ThumbnailPriority::Background.lane()) {
            job.cancelled.store(true, Ordering::Release);
        }
    }

    /// Requests waiting, including ones that get no worker now.
    pub fn queued(&self) -> usize {
        self.pool.queued()
    }

    /// Blocks until nothing runnable is left (paused background requests stay queued).
    pub fn wait_idle(&self) {
        self.pool.wait_idle();
    }
}

impl Drop for Thumbnailer {
    fn drop(&mut self) {
        for job in self.pool.take_where(|_| true) {
            job.cancelled.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_color::ProfileRegistry;

    #[test]
    fn fits_keeping_aspect_and_rotation() {
        let size = ThumbnailSize::DEFAULT;
        assert_eq!(
            fitted_size(3840, 2160, None, 0, size),
            ((320, 180), (320, 180))
        );
        assert_eq!(
            fitted_size(1920, 1440, None, 0, size),
            ((240, 180), (240, 180))
        );
        // Portrait: displayed 2160x3840, rendered stored-side-up then turned.
        assert_eq!(
            fitted_size(3840, 2160, None, 90, size),
            ((101, 180), (180, 101))
        );
        // Anamorphic 2x squeeze displays twice as wide.
        assert_eq!(
            fitted_size(1440, 1080, Some((2, 1)), 0, size),
            ((320, 120), (320, 120))
        );
        // Never enlarged.
        assert_eq!(fitted_size(64, 36, None, 0, size), ((64, 36), (64, 36)));
    }

    #[test]
    fn rotation_moves_corners_clockwise() {
        // 2x1 image: red, green.
        let img = [255, 0, 0, 255, 0, 255, 0, 255];
        let r90 = rotate_cw(&img, 2, 1, 90);
        // Now 1 wide, 2 tall: red on top, green below.
        assert_eq!(r90, [255, 0, 0, 255, 0, 255, 0, 255]);
        let r180 = rotate_cw(&img, 2, 1, 180);
        assert_eq!(r180, [0, 255, 0, 255, 255, 0, 0, 255]);
        let r270 = rotate_cw(&img, 2, 1, 270);
        assert_eq!(r270, [0, 255, 0, 255, 255, 0, 0, 255]);
        // 2x2: top-left goes to top-right under 90°.
        let sq = [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4];
        let r = rotate_cw(&sq, 2, 2, 90);
        let firsts: Vec<u8> = r.chunks(4).map(|p| p[0]).collect();
        assert_eq!(firsts, [3, 1, 4, 2]);
        let r = rotate_cw(&sq, 2, 2, 270);
        let firsts: Vec<u8> = r.chunks(4).map(|p| p[0]).collect();
        assert_eq!(firsts, [2, 4, 1, 3]);
    }

    /// A session that counts switch attempts and never switches.
    #[derive(Debug)]
    struct Switches(
        Arc<std::sync::atomic::AtomicUsize>,
        fc_media::VideoSessionInfo,
    );

    impl VideoSession for Switches {
        fn info(&self) -> &fc_media::VideoSessionInfo {
            &self.1
        }
        fn seek(&mut self, _: Time) -> Result<(), MediaError> {
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
            Ok(None)
        }
        fn switch_source(&mut self, _: &std::path::Path, _: u32) -> Result<bool, MediaError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }
    }

    /// A kept decoder carries its first stream's container color tags, so it may only
    /// continue with a stream tagged the same way.
    #[test]
    fn decoders_are_reused_only_for_streams_tagged_alike() {
        use fc_media::{ColorPrimaries, ColorRange, MatrixCoefficients, TransferCharacteristic};
        let rec709 = ColorTags {
            matrix: MatrixCoefficients::Bt709,
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristic::Bt709,
            range: ColorRange::Limited,
        };
        let wide = ColorTags {
            matrix: MatrixCoefficients::Bt2020Ncl,
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferCharacteristic::Unknown,
            range: ColorRange::Limited,
        };
        let spec = |tagged: &ColorTags| ThumbnailSpec {
            media: MediaId(1),
            role: SourceRole::Proxy,
            path: PathBuf::from("/card/Proxy/C001.mov"),
            stamp: FileStamp {
                size: 1,
                modified: None,
            },
            stream: 0,
            rotation: 0,
            sample_aspect_ratio: None,
            tagged: tagged.clone(),
            profile: None,
            at: None,
            size: ThumbnailSize::DEFAULT,
        };
        // No providers: whatever is not switched fails to open, which is fine here.
        let registry = ProviderRegistry::new();
        for (next, tries) in [(&rec709, 1), (&wide, 0)] {
            let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let info = fc_media::VideoSessionInfo {
                provider: "test",
                decoder: "test".into(),
                path: fc_media::DecodePath::Software { threads: 1 },
                fallback_reason: None,
            };
            let mut slot: Option<ReusedSession> =
                Some((Box::new(Switches(Arc::clone(&count), info)), rec709.clone()));
            assert!(decode_thumbnail_frame(&spec(next), &registry, &mut slot).is_err());
            assert_eq!(count.load(Ordering::SeqCst), tries, "{next:?}");
            assert!(slot.is_none());
        }
    }

    #[test]
    fn fast_color_matches_reference_across_code_grid() {
        let profiles = ProfileRegistry::with_builtins();
        for profile_id in [Some("apple-log"), Some("rec709"), None] {
            let profile = profile_id.map(|id| profiles.get(id).unwrap());
            let depth = BitDepth::TEN;
            let fast = FastColorPath::new(profile, None, None, depth).unwrap();
            let ref_path = match profile {
                Some(p) => ReferenceColorPath::Managed(Box::new(
                    ReferencePipeline::new(
                        p,
                        p.yuv_format(None, None, depth),
                        Grade::NEUTRAL,
                        OutputTransform::rec709_view(&p.transfer),
                    )
                    .unwrap(),
                )),
                None => ReferenceColorPath::Unmanaged(YuvFormat {
                    matrix: YuvMatrix::Bt709,
                    range: Range::Limited,
                    depth,
                }),
            };
            let mut max_err = 0u8;
            for yi in (64..=940).step_by(29) {
                for ui in (64..=960).step_by(64) {
                    for vi in (64..=960).step_by(64) {
                        let ref_rgb = ref_path.rgb([yi as f64, ui as f64, vi as f64]);
                        let ref_u8 = ref_rgb.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8);
                        let fast_u8 = fast.rgba_u8(yi as f32, ui as f32, vi as f32);
                        for c in 0..3 {
                            max_err = max_err.max(ref_u8[c].abs_diff(fast_u8[c]));
                        }
                    }
                }
            }
            assert!(
                max_err <= 1,
                "profile {profile_id:?}: max channel error {max_err}/255 exceeds 1/255"
            );
        }
    }

    /// The fast path against the `f64` reference on every luma code (whole and halfway, as
    /// averaged pixels are), chroma from the neutral axis to past both ends, a dense grey
    /// ramp, limited and full range at 8, 10 and 12 bits, and every curve family a profile
    /// can name. Codes below black and above white (Apple Log's toe, super-whites above 940)
    /// are included.
    #[test]
    fn fast_color_matches_reference_on_full_code_grids() {
        use fc_color::transfer::{Bt1886, LogLinearToe, TransferTable};
        let builtins = ProfileRegistry::with_builtins();
        let apple = builtins.get("apple-log").unwrap().clone();
        let rec709 = builtins.get("rec709").unwrap().clone();
        let with = |base: &InputProfile, id: &str, transfer: TransferCurve| InputProfile {
            id: id.into(),
            transfer,
            ..base.clone()
        };
        let log_c = TransferCurve::LogLinearToe(LogLinearToe {
            cut: 0.010_591,
            a: 5.555_556,
            b: 0.052_272,
            c: 0.247_190,
            d: 0.385_537,
            e: 5.367_655,
            f: 0.092_809,
        });
        let table = TransferCurve::Table(TransferTable {
            values: (0..=32)
                .map(|i| (f64::from(i) / 32.0).powf(2.2) * 4.0)
                .collect(),
        });
        let mut profiles: Vec<Option<InputProfile>> = vec![None, Some(apple.clone())];
        profiles.push(Some(rec709.clone()));
        profiles.push(Some(with(&apple, "wide-linear", TransferCurve::Linear)));
        profiles.push(Some(with(&apple, "wide-srgb", TransferCurve::Srgb)));
        profiles.push(Some(with(
            &rec709,
            "lifted-1886",
            TransferCurve::Bt1886(Bt1886 {
                gamma: 2.4,
                black: 0.001,
            }),
        )));
        profiles.push(Some(with(&apple, "wide-logc", log_c.clone())));
        profiles.push(Some(with(&rec709, "709-logc", log_c)));
        profiles.push(Some(with(&apple, "wide-table", table)));
        profiles.push(Some(with(
            &rec709,
            "709-apple-log",
            TransferCurve::AppleLog(AppleLog::PUBLISHED),
        )));

        let mut worst = (0u8, String::new());
        let mut off_by_one = 0usize;
        let mut total = 0usize;
        for profile in &profiles {
            let matrices: &[YuvMatrix] = if profile.is_none() {
                &[YuvMatrix::Bt601, YuvMatrix::Bt709, YuvMatrix::Bt2020Ncl]
            } else {
                &[YuvMatrix::Bt2020Ncl]
            };
            for &matrix in matrices {
                for depth in [BitDepth::EIGHT, BitDepth::TEN, BitDepth::TWELVE] {
                    for range in [Range::Limited, Range::Full] {
                        let fast =
                            FastColorPath::new(profile.as_ref(), Some(matrix), Some(range), depth)
                                .unwrap();
                        let fmt = YuvFormat {
                            matrix,
                            range,
                            depth,
                        };
                        let reference = match profile {
                            Some(p) => ReferenceColorPath::Managed(Box::new(
                                ReferencePipeline::new(
                                    p,
                                    fmt,
                                    Grade::NEUTRAL,
                                    OutputTransform::rec709_view(&p.transfer),
                                )
                                .unwrap(),
                            )),
                            None => ReferenceColorPath::Unmanaged(fmt),
                        };
                        let max = depth.max_code();
                        let l = range.levels(depth);
                        let (z, s) = (l.chroma_zero, l.chroma_span);
                        let chroma = [
                            0.0,
                            z - s / 2.0,
                            z - s / 4.0,
                            z,
                            z + s / 4.0,
                            z + s / 2.0,
                            max,
                        ];
                        // Every code and the halfway point after it; 12-bit every eighth.
                        let step = if depth == BitDepth::TWELVE { 4.0 } else { 0.5 };
                        let mut check = |codes: [f64; 3]| {
                            let want = reference
                                .rgb(codes)
                                .map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8);
                            let got =
                                fast.rgba_u8(codes[0] as f32, codes[1] as f32, codes[2] as f32);
                            total += 1;
                            for c in 0..3 {
                                let e = want[c].abs_diff(got[c]);
                                off_by_one += usize::from(e == 1);
                                if e > worst.0 {
                                    worst = (
                                        e,
                                        format!(
                                            "{:?} {matrix:?} {}-bit {range:?} codes {codes:?}: \
                                             reference {want:?}, fast {got:?}",
                                            profile.as_ref().map(|p| &p.id),
                                            depth.bits()
                                        ),
                                    );
                                }
                            }
                        };
                        let mut y = 0.0;
                        while y <= max {
                            for &u in &chroma {
                                for &v in &chroma {
                                    check([y, u, v]);
                                }
                            }
                            y += step;
                        }
                        // The grey ramp, finely.
                        let mut y = 0.0;
                        while y <= max {
                            check([y, z, z]);
                            y += step / 8.0;
                        }
                    }
                }
            }
        }
        eprintln!(
            "{total} pixels, {off_by_one} channels off by one; worst {}: {}",
            worst.0, worst.1
        );
        assert!(worst.0 <= 1, "{}", worst.1);
    }
}
