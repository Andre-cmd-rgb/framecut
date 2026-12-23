//! Conversions from FFmpeg values to `fc-core` and `fc-media` types.

use std::ffi::CStr;
use std::os::raw::c_char;
use std::ptr;
use std::sync::OnceLock;

use fc_core::{FrameRate, Rational, Rounding, Time, TimeBase};
use fc_media::{
    ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, MatrixCoefficients, MediaError,
    PixelLayout, TransferCharacteristic,
};
use ffmpeg_next::ffi;

/// FFmpeg's "no timestamp" marker.
pub const NOPTS: i64 = i64::MIN;

pub fn cstr(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        // SAFETY: FFmpeg returns static NUL-terminated names.
        Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
    }
}

pub fn rational(r: ffi::AVRational) -> Option<Rational> {
    (r.den != 0).then(|| Rational::new(r.num as i64, r.den as i64))
}

pub fn time_base(r: ffi::AVRational) -> Option<TimeBase> {
    rational(r).and_then(|r| TimeBase::try_from(r).ok())
}

pub fn frame_rate(r: ffi::AVRational) -> Option<FrameRate> {
    rational(r).and_then(|r| FrameRate::try_from(r).ok())
}

/// The farthest times taken from a file and asked of a demuxer, in seconds or in ticks. A
/// project's times and what a demuxer shifts its own by still fit when they are added.
const FAR: i64 = i64::MAX / 4;

/// A timestamp read from a file, or `None` when it is missing or too large to work with
/// (damaged files can hold any value).
pub fn ts(value: i64, base: TimeBase) -> Option<Time> {
    (value != NOPTS).then(|| time(value, base).ok()).flatten()
}

/// A frame or sample timestamp, with an error for values too large to work with.
pub fn time(ticks: i64, base: TimeBase) -> Result<Time, MediaError> {
    let damaged = |why: &dyn std::fmt::Display| MediaError::Provider {
        provider: crate::PROVIDER,
        message: format!("damaged timestamp {ticks} in a time base of {base:?}: {why}"),
    };
    let time = Time::checked_from_ticks(ticks, base).map_err(|e| damaged(&e))?;
    if time.seconds().abs() > Rational::from_int(FAR) {
        return Err(damaged(&"too far from zero"));
    }
    Ok(time)
}

/// `time` in ticks of `base`, or `None` when there are too many to work with.
pub fn ticks(time: Time, base: TimeBase, rounding: Rounding) -> Option<i64> {
    let (t, b) = (time.seconds(), base.as_rational());
    let wide = |a: i64, b: i64| i128::from(a) * i128::from(b);
    let about = wide(t.num(), b.den()) / wide(t.den(), b.num());
    (about.unsigned_abs() < FAR.unsigned_abs().into()).then(|| time.to_ticks(base, rounding))
}

/// Where to seek for `time`: the tick at or before it. Past everything a file can hold (its
/// time base can be damaged, too), just very far.
pub fn seek_ticks(time: Time, base: TimeBase) -> i64 {
    let far = if time.is_negative() { -FAR } else { FAR };
    ticks(time, base, Rounding::Down).unwrap_or(far)
}

/// Every pixel format FFmpeg describes and these bindings know, indexed by number. The values
/// come from FFmpeg as the enum, so no number is ever reinterpreted as one.
fn pixel_formats() -> &'static [Option<ffi::AVPixelFormat>] {
    static TABLE: OnceLock<Vec<Option<ffi::AVPixelFormat>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = vec![None; ffi::AVPixelFormat::AV_PIX_FMT_NB as usize];
        // SAFETY: the first entry of FFmpeg's static descriptor table.
        let first = unsafe { ffi::av_pix_fmt_desc_next(ptr::null()) };
        let mut desc = first;
        while !desc.is_null() {
            // The table is in the order of the formats. A library newer than the bindings
            // has more of them at the end, which it can't be asked to return as the enum.
            let i = (desc as usize - first as usize) / size_of::<ffi::AVPixFmtDescriptor>();
            let Some(entry) = table.get_mut(i) else {
                break;
            };
            // SAFETY: an entry of that table, then the one after it.
            unsafe {
                *entry = Some(ffi::av_pix_fmt_desc_get_id(desc));
                desc = ffi::av_pix_fmt_desc_next(desc);
            }
        }
        table
    })
}

/// A pixel format number as the enum, without trusting it: numbers FFmpeg doesn't describe (a
/// damaged parameter, or a format newer than these bindings) become `AV_PIX_FMT_NONE`.
pub fn pix_fmt(value: i32) -> ffi::AVPixelFormat {
    usize::try_from(value)
        .ok()
        .and_then(|i| pixel_formats().get(i).copied().flatten())
        .unwrap_or(ffi::AVPixelFormat::AV_PIX_FMT_NONE)
}

/// `value` as one of `variants`, or `None`.
fn checked<E: Copy>(variants: &[E], value: i32, number: impl Fn(E) -> i32) -> Option<E> {
    variants.iter().copied().find(|&v| number(v) == value)
}

/// A sample format number as the enum; numbers that are no sample format become
/// `AV_SAMPLE_FMT_NONE`.
pub fn sample_fmt(value: i32) -> ffi::AVSampleFormat {
    use ffi::AVSampleFormat as F;
    const ALL: [F; 13] = [
        F::AV_SAMPLE_FMT_U8,
        F::AV_SAMPLE_FMT_S16,
        F::AV_SAMPLE_FMT_S32,
        F::AV_SAMPLE_FMT_FLT,
        F::AV_SAMPLE_FMT_DBL,
        F::AV_SAMPLE_FMT_U8P,
        F::AV_SAMPLE_FMT_S16P,
        F::AV_SAMPLE_FMT_S32P,
        F::AV_SAMPLE_FMT_FLTP,
        F::AV_SAMPLE_FMT_DBLP,
        F::AV_SAMPLE_FMT_S64,
        F::AV_SAMPLE_FMT_S64P,
        F::AV_SAMPLE_FMT_DSD,
    ];
    checked(&ALL, value, |f| f as i32).unwrap_or(F::AV_SAMPLE_FMT_NONE)
}

// The color enums' variants, for reading color tags as numbers. Their numbering has gaps
// (H.273 reserves values), so a number can't simply be range-checked.
const SPACES: [ffi::AVColorSpace; 18] = {
    use ffi::AVColorSpace as S;
    [
        S::AVCOL_SPC_RGB,
        S::AVCOL_SPC_BT709,
        S::AVCOL_SPC_UNSPECIFIED,
        S::AVCOL_SPC_RESERVED,
        S::AVCOL_SPC_FCC,
        S::AVCOL_SPC_BT470BG,
        S::AVCOL_SPC_SMPTE170M,
        S::AVCOL_SPC_SMPTE240M,
        S::AVCOL_SPC_YCGCO,
        S::AVCOL_SPC_BT2020_NCL,
        S::AVCOL_SPC_BT2020_CL,
        S::AVCOL_SPC_SMPTE2085,
        S::AVCOL_SPC_CHROMA_DERIVED_NCL,
        S::AVCOL_SPC_CHROMA_DERIVED_CL,
        S::AVCOL_SPC_ICTCP,
        S::AVCOL_SPC_IPT_C2,
        S::AVCOL_SPC_YCGCO_RE,
        S::AVCOL_SPC_YCGCO_RO,
    ]
};
const PRIMARIES: [ffi::AVColorPrimaries; 15] = {
    use ffi::AVColorPrimaries as P;
    [
        P::AVCOL_PRI_RESERVED0,
        P::AVCOL_PRI_BT709,
        P::AVCOL_PRI_UNSPECIFIED,
        P::AVCOL_PRI_RESERVED,
        P::AVCOL_PRI_BT470M,
        P::AVCOL_PRI_BT470BG,
        P::AVCOL_PRI_SMPTE170M,
        P::AVCOL_PRI_SMPTE240M,
        P::AVCOL_PRI_FILM,
        P::AVCOL_PRI_BT2020,
        P::AVCOL_PRI_SMPTE428,
        P::AVCOL_PRI_SMPTE431,
        P::AVCOL_PRI_SMPTE432,
        P::AVCOL_PRI_EBU3213,
        // V-Gamut.
        P::AVCOL_PRI_EXT_BASE,
    ]
};
const TRANSFERS: [ffi::AVColorTransferCharacteristic; 20] = {
    use ffi::AVColorTransferCharacteristic as T;
    [
        T::AVCOL_TRC_RESERVED0,
        T::AVCOL_TRC_BT709,
        T::AVCOL_TRC_UNSPECIFIED,
        T::AVCOL_TRC_RESERVED,
        T::AVCOL_TRC_GAMMA22,
        T::AVCOL_TRC_GAMMA28,
        T::AVCOL_TRC_SMPTE170M,
        T::AVCOL_TRC_SMPTE240M,
        T::AVCOL_TRC_LINEAR,
        T::AVCOL_TRC_LOG,
        T::AVCOL_TRC_LOG_SQRT,
        T::AVCOL_TRC_IEC61966_2_4,
        T::AVCOL_TRC_BT1361_ECG,
        T::AVCOL_TRC_IEC61966_2_1,
        T::AVCOL_TRC_BT2020_10,
        T::AVCOL_TRC_BT2020_12,
        T::AVCOL_TRC_SMPTE2084,
        T::AVCOL_TRC_SMPTE428,
        T::AVCOL_TRC_ARIB_STD_B67,
        // V-Log.
        T::AVCOL_TRC_EXT_BASE,
    ]
};
const RANGES: [ffi::AVColorRange; 3] = [
    ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED,
    ffi::AVColorRange::AVCOL_RANGE_MPEG,
    ffi::AVColorRange::AVCOL_RANGE_JPEG,
];

// Fields of these types are read as `i32` by `raw_color`.
const _: () = assert!(
    size_of::<ffi::AVColorSpace>() == 4
        && size_of::<ffi::AVColorPrimaries>() == 4
        && size_of::<ffi::AVColorTransferCharacteristic>() == 4
        && size_of::<ffi::AVColorRange>() == 4
);

/// Color tags as FFmpeg stores them: matrix, primaries, transfer and range, as plain numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawColor {
    pub space: i32,
    pub primaries: i32,
    pub transfer: i32,
    pub range: i32,
}

/// Reads the color fields behind `$at` (whose matrix field is `$space`) as numbers.
macro_rules! raw_color {
    ($at:expr, $space:ident) => {
        RawColor {
            space: ptr::addr_of!((*$at).$space).cast::<i32>().read(),
            primaries: ptr::addr_of!((*$at).color_primaries).cast::<i32>().read(),
            transfer: ptr::addr_of!((*$at).color_trc).cast::<i32>().read(),
            range: ptr::addr_of!((*$at).color_range).cast::<i32>().read(),
        }
    };
}

/// The color tags a decoder holds, for pictures that say nothing themselves.
///
/// # Safety
///
/// `ctx` points to a live codec context.
pub unsafe fn context_color(ctx: *const ffi::AVCodecContext) -> RawColor {
    // SAFETY: the fields are 4-byte integers in C (checked above) inside a live context.
    unsafe { raw_color!(ctx, colorspace) }
}

/// The color tags a container gives a stream.
///
/// # Safety
///
/// `par` points to live codec parameters.
pub unsafe fn codecpar_color(par: *const ffi::AVCodecParameters) -> RawColor {
    // SAFETY: the fields are 4-byte integers in C (checked above) inside live parameters.
    unsafe { raw_color!(par, color_space) }
}

/// The color tags of a decoded frame, read as plain numbers. Decoders store what the
/// bitstream says (ProRes copies its header bytes, for one), which need not be a variant of
/// the bindings' enums, and reading such a field as the enum would be undefined behavior.
///
/// # Safety
///
/// `frame` points to a live frame.
pub unsafe fn frame_color_tags(frame: *const ffi::AVFrame) -> ColorTags {
    // SAFETY: the fields are 4-byte integers in C (checked above) inside a live frame.
    let c = unsafe { raw_color!(frame, colorspace) };
    color_tags_raw(c.space, c.primaries, c.transfer, c.range)
}

pub fn pixel_layout(format: ffi::AVPixelFormat) -> PixelLayout {
    // SAFETY: descriptor lookup accepts any value and returns null for unknown formats.
    let desc = unsafe { ffi::av_pix_fmt_desc_get(format) };
    let name = cstr(unsafe { ffi::av_get_pix_fmt_name(format) })
        .unwrap_or_else(|| format!("pixfmt{}", format as i32));
    if desc.is_null() {
        return PixelLayout {
            format: name,
            bit_depth: 0,
            chroma: ChromaSubsampling::None,
            planar: false,
            alpha: false,
        };
    }
    // SAFETY: non-null descriptor from FFmpeg's static table.
    let d = unsafe { &*desc };
    let flags = d.flags;
    let rgb = flags & ffi::AV_PIX_FMT_FLAG_RGB as u64 != 0;
    let chroma = if rgb || d.nb_components < 3 {
        ChromaSubsampling::None
    } else {
        match (d.log2_chroma_w, d.log2_chroma_h) {
            (1, 1) => ChromaSubsampling::Cs420,
            (1, 0) => ChromaSubsampling::Cs422,
            (0, 0) => ChromaSubsampling::Cs444,
            _ => ChromaSubsampling::None,
        }
    };
    PixelLayout {
        format: name,
        bit_depth: d.comp[0].depth as u8,
        chroma,
        planar: flags & ffi::AV_PIX_FMT_FLAG_PLANAR as u64 != 0,
        alpha: flags & ffi::AV_PIX_FMT_FLAG_ALPHA as u64 != 0,
    }
}

/// The color tags of a stream's codec parameters, read as plain numbers like
/// [`frame_color_tags`]: demuxers store what the container says, which need not be a variant
/// of the bindings' enums.
///
/// # Safety
///
/// `par` points to live codec parameters.
pub unsafe fn codecpar_color_tags(par: *const ffi::AVCodecParameters) -> ColorTags {
    // SAFETY: the caller's live parameters.
    let c = unsafe { codecpar_color(par) };
    color_tags_raw(c.space, c.primaries, c.transfer, c.range)
}

/// Color tags from their numbers, without trusting them: numbers that are no variant of
/// FFmpeg's enums become `Other` with the number as the name (or `Unknown` for the range).
pub fn color_tags_raw(space: i32, primaries: i32, transfer: i32, range: i32) -> ColorTags {
    use ffi::AVColorPrimaries as P;
    use ffi::AVColorRange as R;
    use ffi::AVColorSpace as S;
    use ffi::AVColorTransferCharacteristic as T;

    let named = |name: *const c_char, number: i32| cstr(name).unwrap_or_else(|| number.to_string());

    ColorTags {
        matrix: match checked(&SPACES, space, |v| v as i32) {
            Some(S::AVCOL_SPC_BT709) => MatrixCoefficients::Bt709,
            Some(S::AVCOL_SPC_BT470BG | S::AVCOL_SPC_SMPTE170M) => MatrixCoefficients::Bt601,
            Some(S::AVCOL_SPC_BT2020_NCL) => MatrixCoefficients::Bt2020Ncl,
            Some(S::AVCOL_SPC_BT2020_CL) => MatrixCoefficients::Bt2020Cl,
            Some(S::AVCOL_SPC_RGB) => MatrixCoefficients::Rgb,
            Some(S::AVCOL_SPC_UNSPECIFIED) => MatrixCoefficients::Unknown,
            // SAFETY: name lookups accept any variant.
            Some(v) => {
                MatrixCoefficients::Other(named(unsafe { ffi::av_color_space_name(v) }, space))
            }
            None => MatrixCoefficients::Other(space.to_string()),
        },
        primaries: match checked(&PRIMARIES, primaries, |v| v as i32) {
            Some(P::AVCOL_PRI_BT709) => ColorPrimaries::Bt709,
            Some(P::AVCOL_PRI_BT470BG | P::AVCOL_PRI_SMPTE170M) => ColorPrimaries::Bt601,
            Some(P::AVCOL_PRI_BT2020) => ColorPrimaries::Bt2020,
            Some(P::AVCOL_PRI_SMPTE431) => ColorPrimaries::DciP3,
            Some(P::AVCOL_PRI_SMPTE432) => ColorPrimaries::DisplayP3,
            Some(P::AVCOL_PRI_UNSPECIFIED) => ColorPrimaries::Unknown,
            // SAFETY: as above.
            Some(v) => {
                ColorPrimaries::Other(named(unsafe { ffi::av_color_primaries_name(v) }, primaries))
            }
            None => ColorPrimaries::Other(primaries.to_string()),
        },
        transfer: match checked(&TRANSFERS, transfer, |v| v as i32) {
            Some(
                T::AVCOL_TRC_BT709
                | T::AVCOL_TRC_SMPTE170M
                | T::AVCOL_TRC_BT2020_10
                | T::AVCOL_TRC_BT2020_12,
            ) => TransferCharacteristic::Bt709,
            Some(T::AVCOL_TRC_IEC61966_2_1) => TransferCharacteristic::Srgb,
            Some(T::AVCOL_TRC_LINEAR) => TransferCharacteristic::Linear,
            Some(T::AVCOL_TRC_SMPTE2084) => TransferCharacteristic::Pq,
            Some(T::AVCOL_TRC_ARIB_STD_B67) => TransferCharacteristic::Hlg,
            Some(T::AVCOL_TRC_UNSPECIFIED) => TransferCharacteristic::Unknown,
            // SAFETY: as above.
            Some(v) => TransferCharacteristic::Other(named(
                unsafe { ffi::av_color_transfer_name(v) },
                transfer,
            )),
            None => TransferCharacteristic::Other(transfer.to_string()),
        },
        range: match checked(&RANGES, range, |v| v as i32) {
            Some(R::AVCOL_RANGE_MPEG) => ColorRange::Limited,
            Some(R::AVCOL_RANGE_JPEG) => ColorRange::Full,
            _ => ColorRange::Unknown,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_timestamps_are_refused_not_panics() {
        // 1001/30000: tick counts near i64::MAX overflow when scaled.
        let ntsc = TimeBase::new(1001, 30000);
        assert_eq!(ts(NOPTS, ntsc), None);
        assert_eq!(ts(i64::MAX - 7, ntsc), None);
        assert!(time(i64::MAX - 7, ntsc).is_err());
        assert_eq!(ts(30, ntsc), Some(Time::from_ticks(30, ntsc)));
        assert_eq!(time(-30, ntsc).unwrap(), Time::from_ticks(-30, ntsc));
        // One that fits by itself, but not with a clip's times added to it.
        let seconds = TimeBase::new(1, 1);
        for ticks in [i64::MAX, i64::MIN + 2] {
            assert!(ts(ticks, seconds).is_none() && time(ticks, seconds).is_err());
        }
    }

    #[test]
    fn times_too_far_for_a_time_base_are_very_far_not_panics() {
        let fine = TimeBase::new(1, i64::from(i32::MAX));
        let far = Time::from_secs_int(1 << 40);
        assert_eq!(ticks(far, fine, Rounding::Nearest), None);
        assert_eq!(seek_ticks(far, fine), i64::MAX / 4);
        assert_eq!(seek_ticks(Time::ZERO - far, fine), -(i64::MAX / 4));
        let film = TimeBase::new(1001, 24_000);
        for t in [Time::from_ticks(-7, film), Time::from_ticks(100_000, film)] {
            assert_eq!(seek_ticks(t, film), t.to_ticks(film, Rounding::Down));
        }
        let between = Time::from_seconds(Rational::new(-1, 100));
        assert_eq!(seek_ticks(between, film), -1);
    }

    #[test]
    fn unknown_format_numbers_become_none() {
        assert_eq!(pix_fmt(-1), ffi::AVPixelFormat::AV_PIX_FMT_NONE);
        assert_eq!(pix_fmt(i32::MAX), ffi::AVPixelFormat::AV_PIX_FMT_NONE);
        assert_eq!(pix_fmt(-5), ffi::AVPixelFormat::AV_PIX_FMT_NONE);
        assert_eq!(
            pix_fmt(ffi::AVPixelFormat::AV_PIX_FMT_P010LE as i32),
            ffi::AVPixelFormat::AV_PIX_FMT_P010LE
        );
        assert_eq!(sample_fmt(999), ffi::AVSampleFormat::AV_SAMPLE_FMT_NONE);
        assert_eq!(sample_fmt(-1), ffi::AVSampleFormat::AV_SAMPLE_FMT_NONE);
        assert_eq!(
            sample_fmt(ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP as i32),
            ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP
        );
    }

    #[test]
    fn every_known_format_number_converts() {
        // FFmpeg describes every pixel format up to NB, hardware ones included, so none is
        // lost by going through its descriptors.
        let nb = ffi::AVPixelFormat::AV_PIX_FMT_NB as i32;
        for v in 0..nb {
            assert_eq!(pix_fmt(v) as i32, v, "pixel format {v}");
        }
        assert_eq!(pix_fmt(nb), ffi::AVPixelFormat::AV_PIX_FMT_NONE);
        assert_eq!(
            pix_fmt(ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32),
            ffi::AVPixelFormat::AV_PIX_FMT_D3D11
        );
        for v in 0..ffi::AVSampleFormat::AV_SAMPLE_FMT_NB as i32 {
            assert_eq!(sample_fmt(v) as i32, v, "sample format {v}");
        }
    }

    #[test]
    fn color_numbers_outside_the_enums_are_kept_as_numbers() {
        // 15 and 300 are reserved primaries (gaps in the enum), 25 a reserved transfer, 99 no
        // matrix: a ProRes header or a damaged stream can carry any of them.
        let tags = color_tags_raw(99, 15, 25, 7);
        assert_eq!(tags.matrix, MatrixCoefficients::Other("99".into()));
        assert_eq!(tags.primaries, ColorPrimaries::Other("15".into()));
        assert_eq!(tags.transfer, TransferCharacteristic::Other("25".into()));
        assert_eq!(tags.range, ColorRange::Unknown);
        assert_eq!(
            color_tags_raw(-1, 300, -7, -1).primaries,
            ColorPrimaries::Other("300".into())
        );
        // Known values map as before, with FFmpeg's names for the ones without a variant here.
        let bt709 = color_tags_raw(1, 1, 1, 1);
        assert_eq!(bt709.matrix, MatrixCoefficients::Bt709);
        assert_eq!(bt709.primaries, ColorPrimaries::Bt709);
        assert_eq!(bt709.transfer, TransferCharacteristic::Bt709);
        assert_eq!(bt709.range, ColorRange::Limited);
        let other = color_tags_raw(
            ffi::AVColorSpace::AVCOL_SPC_YCGCO as i32,
            ffi::AVColorPrimaries::AVCOL_PRI_FILM as i32,
            ffi::AVColorTransferCharacteristic::AVCOL_TRC_GAMMA22 as i32,
            ffi::AVColorRange::AVCOL_RANGE_JPEG as i32,
        );
        assert_eq!(other.matrix, MatrixCoefficients::Other("ycgco".into()));
        assert_eq!(other.primaries, ColorPrimaries::Other("film".into()));
        assert_eq!(
            other.transfer,
            TransferCharacteristic::Other("bt470m".into())
        );
        assert_eq!(other.range, ColorRange::Full);
        // The enums' own numbers map to the tags they name.
        let hlg = color_tags_raw(
            ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL as i32,
            ffi::AVColorPrimaries::AVCOL_PRI_BT2020 as i32,
            ffi::AVColorTransferCharacteristic::AVCOL_TRC_ARIB_STD_B67 as i32,
            ffi::AVColorRange::AVCOL_RANGE_MPEG as i32,
        );
        assert_eq!(hlg.matrix, MatrixCoefficients::Bt2020Ncl);
        assert_eq!(hlg.primaries, ColorPrimaries::Bt2020);
        assert_eq!(hlg.transfer, TransferCharacteristic::Hlg);
        assert_eq!(hlg.range, ColorRange::Limited);
    }

    #[test]
    fn frame_color_fields_are_read_as_numbers() {
        let frame = crate::frames::OwnedFrame::alloc();
        // SAFETY: writes plain integers into the fields of a frame we own, as a decoder
        // storing a bitstream's reserved value would.
        unsafe {
            ptr::addr_of_mut!((*frame.0).color_primaries)
                .cast::<i32>()
                .write(15);
            ptr::addr_of_mut!((*frame.0).color_trc)
                .cast::<i32>()
                .write(16);
        }
        // SAFETY: a live frame.
        let tags = unsafe { frame_color_tags(frame.0) };
        // The same through codec parameters, as a demuxer would store a container's tags.
        // SAFETY: fresh parameters, written as integers, read, then freed.
        unsafe {
            let mut par = ffi::avcodec_parameters_alloc();
            assert!(!par.is_null());
            ptr::addr_of_mut!((*par).color_primaries)
                .cast::<i32>()
                .write(21);
            ptr::addr_of_mut!((*par).color_space)
                .cast::<i32>()
                .write(ffi::AVColorSpace::AVCOL_SPC_BT709 as i32);
            let tags = codecpar_color_tags(par);
            assert_eq!(tags.primaries, ColorPrimaries::Other("21".into()));
            assert_eq!(tags.matrix, MatrixCoefficients::Bt709);
            ptr::addr_of_mut!((*par).color_primaries)
                .cast::<i32>()
                .write(2);
            ffi::avcodec_parameters_free(&mut par);
        }
        assert_eq!(tags.primaries, ColorPrimaries::Other("15".into()));
        assert_eq!(tags.transfer, TransferCharacteristic::Pq);
        // Put a valid value back before the frame is freed.
        // SAFETY: as above.
        unsafe {
            ptr::addr_of_mut!((*frame.0).color_primaries)
                .cast::<i32>()
                .write(2)
        };
    }
}
