//! FFmpeg's C enums and codecs, by number.
//!
//! In C an enum field is an integer and can hold any value: decoders store numbers from the
//! bitstream in some (ProRes copies its header's color bytes), and a library newer than these
//! bindings knows codecs and formats they don't. Reading such a field as the bindings' enum
//! would be undefined behavior, so enum fields of FFmpeg's structures are read as numbers
//! and compared as numbers. Where FFmpeg wants an enum back, only a number known to be a
//! variant becomes one (see [`crate::convert::pix_fmt`]), or its tables are searched by
//! number instead.

use std::os::raw::c_int;
use std::ptr;

use ffmpeg_next::ffi;

use crate::convert::cstr;

/// Reads a C enum field as its number.
///
/// # Safety
///
/// `field` points to a live enum field.
pub unsafe fn read_enum<E>(field: *const E) -> i32 {
    const { assert!(size_of::<E>() == 4) };
    // SAFETY: per the contract, 4 readable bytes (checked), aligned as the enum is.
    unsafe { field.cast::<i32>().read() }
}

/// Writes a number into a C enum field.
///
/// # Safety
///
/// `field` points to a live, writable enum field.
pub unsafe fn write_enum<E>(field: *mut E, value: i32) {
    const { assert!(size_of::<E>() == 4) };
    // SAFETY: per the contract, 4 writable bytes (checked), aligned as the enum is.
    unsafe { field.cast::<i32>().write(value) }
}

/// A stream's codec id.
///
/// # Safety
///
/// `par` points to live codec parameters.
pub unsafe fn codec_id(par: *const ffi::AVCodecParameters) -> i32 {
    // SAFETY: per the contract.
    unsafe { read_enum(ptr::addr_of!((*par).codec_id)) }
}

/// The codec id of a decoder or encoder.
pub fn context_codec_id(ctx: &ffi::AVCodecContext) -> i32 {
    // SAFETY: a live context.
    unsafe { read_enum(ptr::addr_of!(ctx.codec_id)) }
}

/// A stream's type: [`VIDEO`] or one of the others.
///
/// # Safety
///
/// `par` points to live codec parameters.
pub unsafe fn media_type(par: *const ffi::AVCodecParameters) -> i32 {
    // SAFETY: per the contract.
    unsafe { read_enum(ptr::addr_of!((*par).codec_type)) }
}

pub const VIDEO: i32 = ffi::AVMediaType::AVMEDIA_TYPE_VIDEO as i32;
pub const AUDIO: i32 = ffi::AVMediaType::AVMEDIA_TYPE_AUDIO as i32;
pub const DATA: i32 = ffi::AVMediaType::AVMEDIA_TYPE_DATA as i32;
pub const SUBTITLE: i32 = ffi::AVMediaType::AVMEDIA_TYPE_SUBTITLE as i32;
pub const ATTACHMENT: i32 = ffi::AVMediaType::AVMEDIA_TYPE_ATTACHMENT as i32;

/// The codecs of the library that `keep` accepts, in FFmpeg's order of preference.
fn codecs(keep: impl Fn(&ffi::AVCodec) -> bool) -> impl Iterator<Item = &'static ffi::AVCodec> {
    let mut iter = ptr::null_mut();
    std::iter::from_fn(move || {
        loop {
            // SAFETY: walks libavcodec's static codec list until null.
            let codec = unsafe { ffi::av_codec_iterate(&mut iter).as_ref() }?;
            if keep(codec) {
                return Some(codec);
            }
        }
    })
}

/// The decoders for a codec id.
pub fn decoders(id: i32) -> impl Iterator<Item = &'static ffi::AVCodec> {
    codecs(move |c| {
        // SAFETY: an entry of the static codec list.
        unsafe { read_enum(ptr::addr_of!(c.id)) == id && ffi::av_codec_is_decoder(c) != 0 }
    })
}

/// `avcodec_find_decoder`: the first decoder for a codec id, an experimental one only if
/// there is no other.
pub fn find_decoder(id: i32) -> Option<&'static ffi::AVCodec> {
    let experimental = |c: &ffi::AVCodec| c.capabilities & EXPERIMENTAL != 0;
    decoders(id)
        .find(|c| !experimental(c))
        .or_else(|| decoders(id).next())
}

const EXPERIMENTAL: c_int = ffi::AV_CODEC_CAP_EXPERIMENTAL as c_int;

/// FFmpeg's description of a codec id, if it has one.
fn descriptor(id: i32) -> Option<*const ffi::AVCodecDescriptor> {
    let mut d = ptr::null();
    loop {
        // SAFETY: walks libavcodec's static descriptor table, starting from null, until null.
        d = unsafe { ffi::avcodec_descriptor_next(d) };
        if d.is_null() {
            return None;
        }
        // SAFETY: an entry of that table.
        if unsafe { read_enum(ptr::addr_of!((*d).id)) } == id {
            return Some(d);
        }
    }
}

/// Whether every picture of a codec stands alone, so that none is reordered.
pub fn is_intra_only(id: i32) -> bool {
    // SAFETY: an entry of the static table.
    descriptor(id).is_some_and(|d| unsafe { (*d).props } & ffi::AV_CODEC_PROP_INTRA_ONLY != 0)
}

/// How many bits a sample of the codec takes, if it is uncompressed sound.
pub fn bits_per_sample(id: i32) -> Option<i64> {
    use ffi::AVCodecID as C;
    const PCM: [C; 14] = [
        C::AV_CODEC_ID_PCM_S16LE,
        C::AV_CODEC_ID_PCM_S16BE,
        C::AV_CODEC_ID_PCM_S24LE,
        C::AV_CODEC_ID_PCM_S24BE,
        C::AV_CODEC_ID_PCM_S32LE,
        C::AV_CODEC_ID_PCM_S32BE,
        C::AV_CODEC_ID_PCM_F32LE,
        C::AV_CODEC_ID_PCM_F32BE,
        C::AV_CODEC_ID_PCM_F64LE,
        C::AV_CODEC_ID_PCM_F64BE,
        C::AV_CODEC_ID_PCM_S8,
        C::AV_CODEC_ID_PCM_U8,
        C::AV_CODEC_ID_PCM_ALAW,
        C::AV_CODEC_ID_PCM_MULAW,
    ];
    let codec = PCM.into_iter().find(|&c| c as i32 == id)?;
    // SAFETY: a table lookup.
    Some(unsafe { ffi::av_get_exact_bits_per_sample(codec) }.into())
}

/// `avcodec_get_name`: the codec's name, whatever the number.
pub fn codec_name(id: i32) -> String {
    if id == ffi::AVCodecID::AV_CODEC_ID_NONE as i32 {
        return "none".into();
    }
    let name = match descriptor(id) {
        // SAFETY: an entry of the static table; names are static strings.
        Some(d) => unsafe { (*d).name },
        None => find_decoder(id).map_or(ptr::null(), |c| c.name),
    };
    cstr(name).unwrap_or_else(|| "unknown_codec".into())
}

/// `avcodec_profile_name`: the name of a codec's profile, if FFmpeg has one.
pub fn profile_name(id: i32, profile: c_int) -> Option<String> {
    if profile == ffi::AV_PROFILE_UNKNOWN {
        return None;
    }
    // SAFETY: an entry of the static table. Its profiles, if any, end with an unknown one.
    unsafe {
        let mut p = (*descriptor(id)?).profiles;
        while !p.is_null() && (*p).profile != ffi::AV_PROFILE_UNKNOWN {
            if (*p).profile == profile {
                return cstr((*p).name);
            }
            p = p.add(1);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffi::AVCodecID as Id;

    const KNOWN: [Id; 8] = [
        Id::AV_CODEC_ID_NONE,
        Id::AV_CODEC_ID_H264,
        Id::AV_CODEC_ID_HEVC,
        Id::AV_CODEC_ID_PRORES,
        Id::AV_CODEC_ID_AAC,
        Id::AV_CODEC_ID_PCM_S24LE,
        Id::AV_CODEC_ID_VC1,
        Id::AV_CODEC_ID_TTF,
    ];

    #[test]
    fn searches_by_number_agree_with_ffmpegs_own() {
        for id in KNOWN {
            // SAFETY: lookups by a variant, returning static data or null.
            unsafe {
                let found = find_decoder(id as i32).map_or(ptr::null(), ptr::from_ref);
                assert_eq!(found, ffi::avcodec_find_decoder(id), "{id:?}");
                assert_eq!(
                    codec_name(id as i32),
                    cstr(ffi::avcodec_get_name(id)).unwrap()
                );
                for profile in -200..300 {
                    assert_eq!(
                        profile_name(id as i32, profile),
                        cstr(ffi::avcodec_profile_name(id, profile)),
                        "{id:?} {profile}"
                    );
                }
            }
        }
        assert!(find_decoder(Id::AV_CODEC_ID_H264 as i32).is_some());
    }

    #[test]
    fn numbers_nobody_knows_find_nothing() {
        for id in [-1, i32::MIN, i32::MAX, 0x7654_3210] {
            assert!(find_decoder(id).is_none());
            assert_eq!(codec_name(id), "unknown_codec");
            assert_eq!(profile_name(id, 1), None);
        }
    }
}
