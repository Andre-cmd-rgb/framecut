//! Conversions from FFmpeg values to `fc-core` and `fc-media` types.

use std::ffi::CStr;
use std::os::raw::c_char;

use fc_core::{FrameRate, Rational, Time, TimeBase};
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

/// A timestamp read from a file, or `None` when it is missing or too large to represent
/// (damaged files can hold any value).
pub fn ts(value: i64, base: TimeBase) -> Option<Time> {
    (value != NOPTS)
        .then(|| Time::checked_from_ticks(value, base).ok())
        .flatten()
}

/// A frame or sample timestamp, with an error for values too large to represent.
pub fn time(ticks: i64, base: TimeBase) -> Result<Time, MediaError> {
    Time::checked_from_ticks(ticks, base).map_err(|e| MediaError::Provider {
        provider: crate::PROVIDER,
        message: format!("damaged timestamp {ticks} in a time base of {base:?}: {e}"),
    })
}

/// A pixel format number as the enum, without trusting it: values outside the enum (a
/// damaged parameter, or a format newer than these bindings) become `AV_PIX_FMT_NONE`.
pub fn pix_fmt(value: i32) -> ffi::AVPixelFormat {
    if (-1..ffi::AVPixelFormat::AV_PIX_FMT_NB as i32).contains(&value) {
        // SAFETY: the enum has a variant for every value from -1 (NONE) up to NB.
        unsafe { std::mem::transmute::<i32, ffi::AVPixelFormat>(value) }
    } else {
        ffi::AVPixelFormat::AV_PIX_FMT_NONE
    }
}

/// A sample format number as the enum; values outside it become `AV_SAMPLE_FMT_NONE`.
pub fn sample_fmt(value: i32) -> ffi::AVSampleFormat {
    if (-1..ffi::AVSampleFormat::AV_SAMPLE_FMT_NB as i32).contains(&value) {
        // SAFETY: the enum has a variant for every value from -1 (NONE) up to NB.
        unsafe { std::mem::transmute::<i32, ffi::AVSampleFormat>(value) }
    } else {
        ffi::AVSampleFormat::AV_SAMPLE_FMT_NONE
    }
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

pub fn color_tags(
    space: ffi::AVColorSpace,
    primaries: ffi::AVColorPrimaries,
    transfer: ffi::AVColorTransferCharacteristic,
    range: ffi::AVColorRange,
) -> ColorTags {
    use ffi::AVColorPrimaries as P;
    use ffi::AVColorRange as R;
    use ffi::AVColorSpace as S;
    use ffi::AVColorTransferCharacteristic as T;

    // SAFETY: name lookups accept any enum value.
    let other_s = || {
        cstr(unsafe { ffi::av_color_space_name(space) })
            .unwrap_or_else(|| format!("{}", space as i32))
    };
    let other_p = || {
        cstr(unsafe { ffi::av_color_primaries_name(primaries) })
            .unwrap_or_else(|| format!("{}", primaries as i32))
    };
    let other_t = || {
        cstr(unsafe { ffi::av_color_transfer_name(transfer) })
            .unwrap_or_else(|| format!("{}", transfer as i32))
    };

    ColorTags {
        matrix: match space {
            S::AVCOL_SPC_BT709 => MatrixCoefficients::Bt709,
            S::AVCOL_SPC_BT470BG | S::AVCOL_SPC_SMPTE170M => MatrixCoefficients::Bt601,
            S::AVCOL_SPC_BT2020_NCL => MatrixCoefficients::Bt2020Ncl,
            S::AVCOL_SPC_BT2020_CL => MatrixCoefficients::Bt2020Cl,
            S::AVCOL_SPC_RGB => MatrixCoefficients::Rgb,
            S::AVCOL_SPC_UNSPECIFIED => MatrixCoefficients::Unknown,
            _ => MatrixCoefficients::Other(other_s()),
        },
        primaries: match primaries {
            P::AVCOL_PRI_BT709 => ColorPrimaries::Bt709,
            P::AVCOL_PRI_BT470BG | P::AVCOL_PRI_SMPTE170M => ColorPrimaries::Bt601,
            P::AVCOL_PRI_BT2020 => ColorPrimaries::Bt2020,
            P::AVCOL_PRI_SMPTE431 => ColorPrimaries::DciP3,
            P::AVCOL_PRI_SMPTE432 => ColorPrimaries::DisplayP3,
            P::AVCOL_PRI_UNSPECIFIED => ColorPrimaries::Unknown,
            _ => ColorPrimaries::Other(other_p()),
        },
        transfer: match transfer {
            T::AVCOL_TRC_BT709
            | T::AVCOL_TRC_SMPTE170M
            | T::AVCOL_TRC_BT2020_10
            | T::AVCOL_TRC_BT2020_12 => TransferCharacteristic::Bt709,
            T::AVCOL_TRC_IEC61966_2_1 => TransferCharacteristic::Srgb,
            T::AVCOL_TRC_LINEAR => TransferCharacteristic::Linear,
            T::AVCOL_TRC_SMPTE2084 => TransferCharacteristic::Pq,
            T::AVCOL_TRC_ARIB_STD_B67 => TransferCharacteristic::Hlg,
            T::AVCOL_TRC_UNSPECIFIED => TransferCharacteristic::Unknown,
            _ => TransferCharacteristic::Other(other_t()),
        },
        range: match range {
            R::AVCOL_RANGE_MPEG => ColorRange::Limited,
            R::AVCOL_RANGE_JPEG => ColorRange::Full,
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
        assert_eq!(
            sample_fmt(ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP as i32),
            ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP
        );
    }
}
