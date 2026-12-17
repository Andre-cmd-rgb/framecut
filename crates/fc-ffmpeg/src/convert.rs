//! Conversions from FFmpeg values to `fc-core` and `fc-media` types.

use std::ffi::CStr;
use std::os::raw::c_char;

use fc_core::{FrameRate, Rational, Time, TimeBase};
use fc_media::{
    ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, MatrixCoefficients, PixelLayout,
    TransferCharacteristic,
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

pub fn ts(value: i64, base: TimeBase) -> Option<Time> {
    (value != NOPTS).then(|| Time::from_ticks(value, base))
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
