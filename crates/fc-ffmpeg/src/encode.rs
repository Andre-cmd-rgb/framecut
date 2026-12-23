//! Video encoder candidates, their settings and verification.
//!
//! Each codec has a fixed preference list: hardware encoders first (AMD AMF, NVIDIA NVENC,
//! Intel Quick Sync, then Media Foundation's hardware encoders), then software encoders that
//! keep the build LGPL-compatible. A candidate counts as available only after it opened
//! with the exact settings and encoded a test picture: hardware encoders often open fine
//! and fail on the first frame (Media Foundation's HEVC encoder does on some drivers).
//! Results are cached per process, keyed by encoder and settings. Checks run one at a time
//! (drivers can deadlock when two encoders initialize together) on a worker thread with a
//! time limit, so a stuck driver costs its encoder, not the caller; while a check is stuck,
//! other hardware encoders are skipped rather than started beside it.

use std::collections::HashMap;
use std::ffi::CString;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use fc_media::{
    ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, EncodePreferences, EncoderCheck,
    EncoderInfo, EncoderProbe, HardwarePreference, MatrixCoefficients, ProResProfile, RateControl,
    TransferCharacteristic, VideoCodec, VideoEncoding,
};
use ffmpeg_next::ffi;
use ffmpeg_next::ffi::AVPixelFormat as Pix;

use crate::convert::{self, cstr};
use crate::frames::OwnedFrame;
use crate::{PROVIDER, av_err, log};

/// Encoder families that need their own options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    Amf,
    Nvenc,
    Qsv,
    MediaFoundation,
    OpenH264,
    Kvazaar,
    ProResKs,
    SvtAv1,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidate {
    pub name: &'static str,
    pub hardware: bool,
    pub family: Family,
}

const fn hw(name: &'static str, family: Family) -> Candidate {
    Candidate {
        name,
        hardware: true,
        family,
    }
}

const fn sw(name: &'static str, family: Family) -> Candidate {
    Candidate {
        name,
        hardware: false,
        family,
    }
}

/// Preference order per codec. Software HEVC and H.264 encoders under the GPL (x265, x264)
/// are deliberately absent.
pub(crate) fn candidates(codec: VideoCodec) -> &'static [Candidate] {
    use Family::*;
    const H264: &[Candidate] = &[
        hw("h264_amf", Amf),
        hw("h264_nvenc", Nvenc),
        hw("h264_qsv", Qsv),
        hw("h264_mf", MediaFoundation),
        sw("libopenh264", OpenH264),
    ];
    const HEVC: &[Candidate] = &[
        hw("hevc_amf", Amf),
        hw("hevc_nvenc", Nvenc),
        hw("hevc_qsv", Qsv),
        hw("hevc_mf", MediaFoundation),
        sw("libkvazaar", Kvazaar),
    ];
    const PRORES: &[Candidate] = &[sw("prores_ks", ProResKs)];
    const AV1: &[Candidate] = &[
        hw("av1_amf", Amf),
        hw("av1_nvenc", Nvenc),
        hw("av1_qsv", Qsv),
        hw("av1_mf", MediaFoundation),
        sw("libsvtav1", SvtAv1),
    ];
    match codec {
        VideoCodec::H264 => H264,
        VideoCodec::Hevc => HEVC,
        VideoCodec::ProRes(_) => PRORES,
        VideoCodec::Av1 => AV1,
    }
}

/// Input layouts for a bit depth and chroma format, best first: semi-planar layouts suit
/// hardware encoders, planar ones software encoders.
fn wanted_formats(bit_depth: u8, chroma: ChromaSubsampling) -> &'static [Pix] {
    match (bit_depth, chroma) {
        (8, ChromaSubsampling::Cs420) => &[Pix::AV_PIX_FMT_NV12, Pix::AV_PIX_FMT_YUV420P],
        (10, ChromaSubsampling::Cs420) => &[Pix::AV_PIX_FMT_P010LE, Pix::AV_PIX_FMT_YUV420P10LE],
        (8, ChromaSubsampling::Cs422) => &[Pix::AV_PIX_FMT_YUV422P, Pix::AV_PIX_FMT_NV16],
        (10, ChromaSubsampling::Cs422) => &[Pix::AV_PIX_FMT_YUV422P10LE, Pix::AV_PIX_FMT_P210LE],
        (8, ChromaSubsampling::Cs444) => &[Pix::AV_PIX_FMT_YUV444P],
        (10, ChromaSubsampling::Cs444) => &[Pix::AV_PIX_FMT_YUV444P10LE],
        _ => &[],
    }
}

pub(crate) fn pix_name(p: Pix) -> String {
    // SAFETY: name lookup accepts any value.
    cstr(unsafe { ffi::av_get_pix_fmt_name(p) }).unwrap_or_else(|| format!("pixfmt{}", p as i32))
}

/// The numbers of the pixel formats, color ranges, ... the encoder accepts, or `None` when it
/// doesn't say.
fn supported(codec: *const ffi::AVCodec, what: ffi::AVCodecConfig) -> Option<Vec<i32>> {
    let mut out: *const std::ffi::c_void = ptr::null();
    let mut n = 0;
    // SAFETY: querying a valid codec without a context; FFmpeg owns the returned array.
    let r =
        unsafe { ffi::avcodec_get_supported_config(ptr::null(), codec, what, 0, &mut out, &mut n) };
    if r < 0 || out.is_null() {
        return None;
    }
    // SAFETY: `n` values of a C enum (what is asked for here is one), read as the integers
    // they are.
    Some(unsafe { std::slice::from_raw_parts(out as *const i32, n.max(0) as usize) }.to_vec())
}

/// Pixel formats the encoder accepts, or `None` when it doesn't say.
fn supported_formats(codec: *const ffi::AVCodec) -> Option<Vec<Pix>> {
    let formats = supported(codec, ffi::AVCodecConfig::AV_CODEC_CONFIG_PIX_FORMAT)?;
    Some(formats.into_iter().map(convert::pix_fmt).collect())
}

/// The input layout to feed `codec` for this bit depth and chroma format.
pub(crate) fn pick_format(
    codec: *const ffi::AVCodec,
    video: &VideoEncoding,
) -> Result<Pix, String> {
    let wanted = wanted_formats(video.bit_depth, video.chroma);
    if wanted.is_empty() {
        return Err(format!(
            "{}-bit {:?} is not supported",
            video.bit_depth, video.chroma
        ));
    }
    match supported_formats(codec) {
        None => Ok(wanted[0]),
        Some(list) => wanted
            .iter()
            .copied()
            .find(|w| list.contains(w))
            .ok_or_else(|| {
                format!(
                    "takes no {}-bit {} input (it offers {})",
                    video.bit_depth,
                    match video.chroma {
                        ChromaSubsampling::Cs420 => "4:2:0",
                        ChromaSubsampling::Cs422 => "4:2:2",
                        ChromaSubsampling::Cs444 => "4:4:4",
                        ChromaSubsampling::None => "RGB",
                    },
                    list.iter()
                        .map(|p| pix_name(*p))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
    }
}

pub(crate) fn primaries(c: &ColorPrimaries) -> ffi::AVColorPrimaries {
    use ffi::AVColorPrimaries as P;
    match c {
        ColorPrimaries::Bt709 => P::AVCOL_PRI_BT709,
        ColorPrimaries::Bt601 => P::AVCOL_PRI_SMPTE170M,
        ColorPrimaries::Bt2020 => P::AVCOL_PRI_BT2020,
        ColorPrimaries::DciP3 => P::AVCOL_PRI_SMPTE431,
        ColorPrimaries::DisplayP3 => P::AVCOL_PRI_SMPTE432,
        ColorPrimaries::Unknown | ColorPrimaries::Other(_) => P::AVCOL_PRI_UNSPECIFIED,
    }
}

pub(crate) fn transfer(c: &TransferCharacteristic) -> ffi::AVColorTransferCharacteristic {
    use ffi::AVColorTransferCharacteristic as T;
    match c {
        TransferCharacteristic::Bt709 => T::AVCOL_TRC_BT709,
        TransferCharacteristic::Srgb => T::AVCOL_TRC_IEC61966_2_1,
        TransferCharacteristic::Linear => T::AVCOL_TRC_LINEAR,
        TransferCharacteristic::Pq => T::AVCOL_TRC_SMPTE2084,
        TransferCharacteristic::Hlg => T::AVCOL_TRC_ARIB_STD_B67,
        TransferCharacteristic::Unknown | TransferCharacteristic::Other(_) => {
            T::AVCOL_TRC_UNSPECIFIED
        }
    }
}

pub(crate) fn matrix(c: &MatrixCoefficients) -> ffi::AVColorSpace {
    use ffi::AVColorSpace as S;
    match c {
        MatrixCoefficients::Bt709 => S::AVCOL_SPC_BT709,
        MatrixCoefficients::Bt601 => S::AVCOL_SPC_SMPTE170M,
        MatrixCoefficients::Bt2020Ncl => S::AVCOL_SPC_BT2020_NCL,
        MatrixCoefficients::Bt2020Cl => S::AVCOL_SPC_BT2020_CL,
        MatrixCoefficients::Rgb => S::AVCOL_SPC_RGB,
        MatrixCoefficients::Unknown | MatrixCoefficients::Other(_) => S::AVCOL_SPC_UNSPECIFIED,
    }
}

pub(crate) fn range(c: ColorRange) -> ffi::AVColorRange {
    match c {
        ColorRange::Limited => ffi::AVColorRange::AVCOL_RANGE_MPEG,
        ColorRange::Full => ffi::AVColorRange::AVCOL_RANGE_JPEG,
        ColorRange::Unknown => ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED,
    }
}

/// `swscale` coefficient table for the tagged matrix, BT.709 for streams without a tag, which
/// is how players show those. `None` for what isn't one matrix on display values (constant
/// luminance) or not known: converting with another one would show wrong colors.
pub(crate) fn sws_matrix(c: &ColorTags) -> Option<i32> {
    match c.matrix {
        MatrixCoefficients::Bt709 | MatrixCoefficients::Unknown => Some(ffi::SWS_CS_ITU709),
        MatrixCoefficients::Bt601 => Some(ffi::SWS_CS_SMPTE170M),
        MatrixCoefficients::Bt2020Ncl => Some(ffi::SWS_CS_BT2020),
        MatrixCoefficients::Bt2020Cl | MatrixCoefficients::Rgb | MatrixCoefficients::Other(_) => {
            None
        }
    }
}

/// An owned, possibly open, codec context.
pub(crate) struct CodecCtx(pub *mut ffi::AVCodecContext);

// SAFETY: owned exclusively by one writer.
unsafe impl Send for CodecCtx {}

impl Drop for CodecCtx {
    fn drop(&mut self) {
        // SAFETY: we own the context.
        unsafe { ffi::avcodec_free_context(&mut self.0) };
    }
}

/// An owned options dictionary.
pub(crate) struct Dict(pub *mut ffi::AVDictionary);

impl Dict {
    pub fn new() -> Dict {
        Dict(ptr::null_mut())
    }

    pub fn set(&mut self, key: &str, value: &str) {
        let (k, v) = (CString::new(key).unwrap(), CString::new(value).unwrap());
        // SAFETY: valid NUL-terminated strings; FFmpeg copies them.
        unsafe { ffi::av_dict_set(&mut self.0, k.as_ptr(), v.as_ptr(), 0) };
    }
}

impl Drop for Dict {
    fn drop(&mut self) {
        // SAFETY: we own the dictionary.
        unsafe { ffi::av_dict_free(&mut self.0) };
    }
}

/// An owned packet.
pub(crate) struct Packet(pub *mut ffi::AVPacket);

impl Packet {
    pub fn alloc() -> Packet {
        // SAFETY: plain allocation.
        let p = unsafe { ffi::av_packet_alloc() };
        assert!(!p.is_null(), "out of memory allocating a packet");
        Packet(p)
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: we own the packet.
        unsafe { ffi::av_packet_free(&mut self.0) };
    }
}

/// `message`, followed by the reason FFmpeg logged meanwhile, if it adds anything.
fn with_reason(message: String, logged: &[String]) -> String {
    match log::explain(logged) {
        Some(reason) if !message.contains(reason) => format!("{message} ({reason})"),
        _ => message,
    }
}

/// An open encoder and the options it was opened with.
pub(crate) struct OpenEncoder {
    pub ctx: CodecCtx,
    pub pix: Pix,
    /// Options set beyond the codec context's fields, in the order they were set.
    pub options: Vec<(String, String)>,
    /// Options the encoder didn't take (unknown to it, or not applicable).
    pub unused: Vec<(String, String)>,
}

/// Framecut's options for an encoder family (FFmpeg's names).
fn family_options(cand: &Candidate, video: &VideoEncoding) -> Vec<(&'static str, String)> {
    let vbr = matches!(video.rate, RateControl::Vbr { .. });
    let mut o: Vec<(&'static str, String)> = Vec::new();
    let mut set = |k: &'static str, v: &str| o.push((k, v.to_string()));
    match cand.family {
        Family::Amf => {
            set("usage", "transcoding");
            set("quality", "quality");
            if vbr {
                set("rc", "vbr_peak");
            }
            // Never leave out a picture to keep the bitrate: a movie needs every one.
            let h264 = video.codec == VideoCodec::H264;
            set(if h264 { "frame_skipping" } else { "skip_frame" }, "0");
        }
        Family::Nvenc => {
            set("preset", "p5");
            set("tune", "hq");
            if vbr {
                set("rc", "vbr");
            }
        }
        Family::Qsv => {
            set("preset", "medium");
        }
        Family::MediaFoundation => {
            // Hardware only: Windows' software MFTs are slower than our software encoders
            // and would hide that the GPU path failed.
            set("hw_encoding", "1");
            // By default some (Qualcomm's) encode at a variable frame rate and leave out
            // pictures. For this scenario they keep them all.
            set("scenario", "camera_record");
            if vbr {
                set("rate_control", "pc_vbr");
            }
        }
        Family::OpenH264 => {
            set("rc_mode", "bitrate");
        }
        Family::Kvazaar => {}
        Family::ProResKs => {
            if let VideoCodec::ProRes(p) = video.codec {
                set(
                    "profile",
                    match p {
                        ProResProfile::Proxy => "proxy",
                        ProResProfile::Lt => "lt",
                        ProResProfile::Standard => "standard",
                        ProResProfile::Hq => "hq",
                    },
                );
            }
            // Apple's vendor code, which some players check.
            set("vendor", "apl0");
        }
        Family::SvtAv1 => {
            set("preset", "8");
        }
    }
    o
}

/// The entries of `dict`, in order.
fn dict_entries(dict: &Dict) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut e: *const ffi::AVDictionaryEntry = ptr::null();
    loop {
        // SAFETY: iterating a valid (possibly empty) dictionary from the previous entry; an
        // empty key with IGNORE_SUFFIX matches every entry.
        e = unsafe { ffi::av_dict_get(dict.0, c"".as_ptr(), e, ffi::AV_DICT_IGNORE_SUFFIX) };
        if e.is_null() {
            return out;
        }
        // SAFETY: entries hold NUL-terminated key and value.
        let (k, v) = unsafe { (cstr((*e).key), cstr((*e).value)) };
        out.push((k.unwrap_or_default(), v.unwrap_or_default()));
    }
}

/// Opens `cand` with the settings of `video`. `threads` bounds software encoder threads.
/// `extra` options (FFmpeg's names) are set after Framecut's own and override them.
pub(crate) fn open_encoder(
    cand: &Candidate,
    video: &VideoEncoding,
    threads: u16,
    global_header: bool,
    extra: &[(String, String)],
) -> Result<OpenEncoder, String> {
    let name = CString::new(cand.name).unwrap();
    // SAFETY: lookup by name.
    let codec = unsafe { ffi::avcodec_find_encoder_by_name(name.as_ptr()) };
    if codec.is_null() {
        return Err("not in this FFmpeg build".into());
    }
    if video.width == 0
        || video.height == 0
        || !video.width.is_multiple_of(2)
        || !video.height.is_multiple_of(2)
    {
        return Err(format!(
            "size {}x{} must be even and non-zero",
            video.width, video.height
        ));
    }
    let pix = pick_format(codec, video)?;
    // ProRes has no place to say that a picture uses the full range, and players take it for
    // the limited one.
    if video.color.range == ColorRange::Full
        && let Some(ranges) = supported(codec, ffi::AVCodecConfig::AV_CODEC_CONFIG_COLOR_RANGE)
        && !ranges.contains(&(range(ColorRange::Full) as i32))
    {
        return Err("takes no full-range pictures".into());
    }
    // SAFETY: allocation; null is checked.
    let ctx = CodecCtx(unsafe { ffi::avcodec_alloc_context3(codec) });
    if ctx.0.is_null() {
        return Err("out of memory".into());
    }
    let rate = video.frame_rate.as_rational();
    let (Ok(rate_num), Ok(rate_den)) = (i32::try_from(rate.num()), i32::try_from(rate.den()))
    else {
        return Err(format!("no encoder counts {rate} frames per second"));
    };
    let mut opts = Dict::new();
    // SAFETY: configuring a fresh, unopened context.
    unsafe {
        let c = &mut *ctx.0;
        c.width = video.width as i32;
        c.height = video.height as i32;
        c.pix_fmt = pix;
        c.time_base = ffi::AVRational {
            num: rate_den,
            den: rate_num,
        };
        c.framerate = ffi::AVRational {
            num: rate_num,
            den: rate_den,
        };
        c.sample_aspect_ratio = ffi::AVRational { num: 1, den: 1 };
        c.color_primaries = primaries(&video.color.primaries);
        c.color_trc = transfer(&video.color.transfer);
        c.colorspace = matrix(&video.color.matrix);
        c.color_range = range(video.color.range);
        // H.264, HEVC and ProRes site subsampled chroma with the left luma sample.
        c.chroma_sample_location = ffi::AVChromaLocation::AVCHROMA_LOC_LEFT;
        if video.keyframe_interval > 0 {
            c.gop_size = i32::try_from(video.keyframe_interval).unwrap_or(i32::MAX);
        }
        if let RateControl::Vbr {
            average_bps,
            peak_bps,
        } = video.rate
        {
            c.bit_rate = average_bps as i64;
            c.rc_max_rate = peak_bps as i64;
            c.rc_buffer_size = peak_bps.min(i32::MAX as u64) as i32;
        }
        c.thread_count = if cand.hardware {
            1
        } else {
            threads.max(1) as i32
        };
        if global_header {
            c.flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
        }
        match video.codec {
            VideoCodec::H264 if cand.family != Family::OpenH264 => {
                c.profile = ffi::AV_PROFILE_H264_HIGH;
            }
            VideoCodec::Hevc => {
                c.profile = if video.bit_depth > 8 {
                    ffi::AV_PROFILE_HEVC_MAIN_10
                } else {
                    ffi::AV_PROFILE_HEVC_MAIN
                };
            }
            _ => {}
        }
    }
    let mut options: Vec<(String, String)> = family_options(cand, video)
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    for (k, v) in extra {
        match options.iter_mut().find(|(key, _)| key == k) {
            Some(o) => o.1 = v.clone(),
            None => options.push((k.clone(), v.clone())),
        }
    }
    for (k, v) in &options {
        opts.set(k, v);
    }
    // SAFETY: opening a configured context; options left in `opts` were not recognized.
    let (r, logged) = log::capture(|| unsafe { ffi::avcodec_open2(ctx.0, codec, &mut opts.0) });
    if r < 0 {
        return Err(with_reason(
            format!("could not open: {}", av_err(r)),
            &logged,
        ));
    }
    let unused = dict_entries(&opts);
    Ok(OpenEncoder {
        ctx,
        pix,
        options,
        unused,
    })
}

/// Opens the candidate and encodes one black picture.
fn verify(cand: &Candidate, video: &VideoEncoding) -> Result<(), String> {
    let OpenEncoder { ctx, pix, .. } = open_encoder(cand, video, 1, true, &[])?;
    let frame = OwnedFrame::alloc();
    let pkt = Packet::alloc();
    // SAFETY: a fresh frame sized for the encoder; filled black before sending.
    unsafe {
        let f = &mut *frame.0;
        f.width = video.width as i32;
        f.height = video.height as i32;
        f.format = pix as i32;
        f.pts = 0;
        f.color_range = range(video.color.range);
        let r = ffi::av_frame_get_buffer(frame.0, 0);
        if r < 0 {
            return Err(format!("test picture: {}", av_err(r)));
        }
        let lines: [isize; 4] = std::array::from_fn(|i| f.linesize[i] as isize);
        let r = ffi::av_image_fill_black(
            f.data.as_ptr(),
            lines.as_ptr(),
            pix,
            ffi::AVColorRange::AVCOL_RANGE_MPEG,
            f.width,
            f.height,
        );
        if r < 0 {
            return Err(format!("test picture: {}", av_err(r)));
        }
        let r = ffi::avcodec_send_frame(ctx.0, frame.0);
        if r < 0 {
            return Err(format!("test encode failed: {}", av_err(r)));
        }
        let r = ffi::avcodec_send_frame(ctx.0, ptr::null());
        if r < 0 {
            return Err(format!("test encode failed: {}", av_err(r)));
        }
        let mut packets = 0;
        loop {
            let r = ffi::avcodec_receive_packet(ctx.0, pkt.0);
            if r == 0 {
                packets += 1;
                ffi::av_packet_unref(pkt.0);
                continue;
            }
            if r == ffi::AVERROR_EOF {
                return if packets > 0 {
                    Ok(())
                } else {
                    Err("test encode produced no data".into())
                };
            }
            return Err(format!("test encode failed: {}", av_err(r)));
        }
    }
}

/// What decides whether an encoder works with some settings: the codec, picture size and
/// rate, bit depth, chroma, full range and kind of rate control. Bitrates, keyframe spacing
/// and the other color tags don't, so changing them doesn't cost another test encode. (If an
/// encoder did reject a bitrate, opening the writer would still fail with that encoder's
/// message.)
fn probe_key(video: &VideoEncoding) -> VideoEncoding {
    VideoEncoding {
        color: ColorTags {
            range: match video.color.range {
                ColorRange::Full => ColorRange::Full,
                ColorRange::Limited | ColorRange::Unknown => ColorRange::Unknown,
            },
            ..ColorTags::UNKNOWN
        },
        rate: match video.rate {
            RateControl::Vbr { .. } => RateControl::Vbr {
                average_bps: 0,
                peak_bps: 0,
            },
            other => other,
        },
        keyframe_interval: 0,
        ..video.clone()
    }
}

/// The longest one candidate may take to open and encode its test picture. A driver call that
/// never returns (two hardware encoders initializing at once hung a machine without a GPU
/// for over an hour) then makes that encoder unavailable instead of freezing whoever asked.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(30);

type ProbeKey = (&'static str, VideoEncoding);

/// Verdicts so far. The lock is held while a candidate is checked, so this process never
/// checks two at once (some drivers deadlock when two encoders initialize together), and a
/// caller that waited finds the verdict instead of checking again.
fn verdicts() -> &'static Mutex<HashMap<ProbeKey, Result<(), String>>> {
    static VERDICTS: OnceLock<Mutex<HashMap<ProbeKey, Result<(), String>>>> = OnceLock::new();
    VERDICTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Verifies a candidate once per process and settings (see [`probe_key`]), one at a time, on
/// a worker thread, giving up after [`VERIFY_TIMEOUT`]. Hardware encoders that aren't present
/// log their failures; those messages end up in the result instead of on stderr.
fn verified(cand: &'static Candidate, video: &VideoEncoding) -> Result<(), String> {
    let settings = video.clone();
    verified_with(
        (cand.name, probe_key(video)),
        cand.hardware,
        VERIFY_TIMEOUT,
        move || {
            let (result, logged) = log::capture(|| verify(cand, &settings));
            result.map_err(|e| with_reason(e, &logged))
        },
    )
}

/// Checks that ran out of time and are still running: their threads are stuck, most likely
/// in a driver, which may hold the driver's locks.
static STUCK: AtomicUsize = AtomicUsize::new(0);

/// The verdict for `key`: remembered, or from `check` run under the verdicts' lock within
/// `timeout`. While an earlier check is stuck, a hardware encoder (`hardware`) is unavailable
/// at once, whatever its verdict, and nothing is remembered: starting another encoder in a
/// driver that hangs is what makes drivers deadlock (the export's writer opens the chosen
/// encoder right after, without a time limit), and every unchecked candidate would wait out
/// its time limit. Hardware encoders are back once the stuck check has returned.
fn verified_with(
    key: ProbeKey,
    hardware: bool,
    timeout: Duration,
    check: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let mut verdicts = verdicts().lock().unwrap_or_else(|e| e.into_inner());
    if hardware && STUCK.load(Ordering::SeqCst) > 0 {
        return Err("skipped: an earlier test encode is still stuck in the driver".into());
    }
    if let Some(known) = verdicts.get(&key) {
        return known.clone();
    }
    let result = within(timeout, check);
    verdicts.insert(key, result.clone());
    result
}

/// Runs `check` on its own thread and waits at most `timeout` for it. A check still running
/// then keeps its thread (nothing can stop a call stuck in a driver), counts as failed and
/// counts in [`STUCK`] until it returns.
fn within(
    timeout: Duration,
    check: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    const RUNNING: u8 = 0;
    const DONE: u8 = 1;
    const ABANDONED: u8 = 2;
    let state = Arc::new(AtomicU8::new(RUNNING));
    let worker_state = state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("framecut-encoder-check".into())
        .spawn(move || {
            // Counted as stuck until it ends, even if `check` panics.
            struct Ends(Arc<AtomicU8>);
            impl Drop for Ends {
                fn drop(&mut self) {
                    if self.0.swap(DONE, Ordering::SeqCst) == ABANDONED {
                        STUCK.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }
            let _ends = Ends(worker_state);
            let _ = tx.send(check());
        })
        .map_err(|e| format!("could not start the test encode: {e}"))?;
    match rx.recv_timeout(timeout) {
        Ok(result) => {
            let _ = worker.join();
            result
        }
        Err(RecvTimeoutError::Timeout) => {
            // Counted before it is marked, so the worker never takes away a count not added.
            STUCK.fetch_add(1, Ordering::SeqCst);
            if state.swap(ABANDONED, Ordering::SeqCst) == RUNNING {
                return Err(format!(
                    "the test encode did not finish within {} s",
                    timeout.as_secs_f64()
                ));
            }
            // It finished just now: not stuck after all.
            STUCK.fetch_sub(1, Ordering::SeqCst);
            let _ = worker.join();
            rx.try_recv()
                .unwrap_or_else(|_| Err("the test encode crashed".into()))
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = worker.join();
            Err("the test encode crashed".into())
        }
    }
}

/// Candidates for `video` in preference order, checked against `prefs`, up to and including
/// the first that works. Candidates after it are not opened.
pub(crate) fn probe(video: &VideoEncoding, prefs: &EncodePreferences) -> EncoderProbe {
    let mut probe = EncoderProbe::default();
    for cand in candidates(video.codec) {
        if probe.is_available() {
            break;
        }
        let result = if prefs.excluded.iter().any(|e| e == cand.name) {
            Err("excluded".to_string())
        } else if cand.hardware && prefs.hardware == HardwarePreference::Avoid {
            Err("skipped: software encoding requested".to_string())
        } else if !cand.hardware && prefs.hardware == HardwarePreference::Require {
            Err("skipped: hardware encoding required".to_string())
        } else {
            verified(cand, video)
        };
        probe.tried.push(EncoderCheck {
            encoder: EncoderInfo {
                provider: PROVIDER,
                name: cand.name.to_string(),
                hardware: cand.hardware,
            },
            result,
        });
    }
    probe
}

/// The first verified candidate for `video`.
pub(crate) fn choose(
    video: &VideoEncoding,
    prefs: &EncodePreferences,
) -> Result<&'static Candidate, String> {
    let probe = probe(video, prefs);
    match probe.chosen() {
        Some(info) => Ok(candidates(video.codec)
            .iter()
            .find(|c| c.name == info.name)
            .expect("candidate")),
        None => Err(probe.unavailable_reason()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use fc_core::FrameRate;

    use crate::testutil::{Clip, Encoder};

    /// A key no real candidate uses.
    fn key(name: &'static str) -> ProbeKey {
        let video = VideoEncoding {
            codec: VideoCodec::H264,
            width: 64,
            height: 64,
            frame_rate: FrameRate::FPS_24,
            bit_depth: 8,
            chroma: ChromaSubsampling::Cs420,
            color: ColorTags::UNKNOWN,
            rate: RateControl::CodecDefined,
            keyframe_interval: 0,
        };
        (name, video)
    }

    /// The writer needs a packet for every picture, and finds out at the end.
    #[test]
    fn hardware_encoders_are_told_to_keep_every_picture() {
        let options = |codec, name: &str| {
            let cand = candidates(codec).iter().find(|c| c.name == name).unwrap();
            let video = VideoEncoding {
                codec,
                ..Clip::new(Encoder::H264).encoding()
            };
            family_options(cand, &video)
        };
        for (codec, name, option, value) in [
            (VideoCodec::H264, "h264_amf", "frame_skipping", "0"),
            (VideoCodec::Hevc, "hevc_amf", "skip_frame", "0"),
            (VideoCodec::Av1, "av1_amf", "skip_frame", "0"),
            (VideoCodec::H264, "h264_mf", "scenario", "camera_record"),
            (VideoCodec::Hevc, "hevc_mf", "scenario", "camera_record"),
        ] {
            let set = options(codec, name);
            assert!(set.contains(&(option, value.into())), "{name}: {set:?}");
        }
    }

    #[test]
    fn checks_run_one_at_a_time_and_once() {
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let check = || {
            let now = RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
            MOST.fetch_max(now, Ordering::SeqCst);
            RUNS.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        };
        // Four callers at once, two of them asking about the same encoder.
        let names = [
            "test-serial-a",
            "test-serial-b",
            "test-serial-c",
            "test-serial-a",
        ];
        std::thread::scope(|s| {
            for name in names {
                s.spawn(move || verified_with(key(name), false, Duration::from_secs(10), check));
            }
        });
        assert_eq!(MOST.load(Ordering::SeqCst), 1, "two checks ran at once");
        assert_eq!(RUNS.load(Ordering::SeqCst), 3, "each encoder checked once");
        // Remembered: a later caller doesn't run its check.
        let again = verified_with(key("test-serial-b"), false, Duration::from_secs(10), || {
            panic!("checked again")
        });
        assert_eq!(again, Ok(()));
    }

    #[test]
    fn a_check_that_hangs_fails_after_the_timeout() {
        let wait = Duration::from_secs(10);
        let known = verified_with(key("test-hw-known"), true, wait, || Ok(()));
        assert_eq!(known, Ok(()));

        let started = Instant::now();
        let r = verified_with(key("test-hang"), true, Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_secs(2));
            Ok(())
        });
        let err = r.unwrap_err();
        assert!(err.contains("did not finish within 0.1 s"), "{err}");
        assert!(started.elapsed() < Duration::from_millis(1500));

        // While it is stuck no hardware encoder starts in the driver beside it, not even one
        // that worked before (the writer would open it next, without a time limit), and
        // nobody waits out a time limit; software encoders are still checked.
        let started = Instant::now();
        for name in ["test-hang", "test-hw-known", "test-hw-later"] {
            let skipped = verified_with(key(name), true, wait, || {
                panic!("a hardware check ran beside a stuck one")
            });
            assert!(skipped.unwrap_err().contains("stuck"), "{name}");
        }
        let software = verified_with(key("test-sw-later"), false, wait, || Ok(()));
        assert_eq!(software, Ok(()));
        assert!(started.elapsed() < Duration::from_millis(500));

        // Once the stuck check returns, hardware encoders are back: the verdicts stand (the
        // one that hung isn't checked again) and the skipped one is checked now.
        let deadline = Instant::now() + wait;
        while STUCK.load(Ordering::SeqCst) > 0 {
            assert!(Instant::now() < deadline, "the stuck check never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
        let again = verified_with(key("test-hang"), true, wait, || panic!("checked again"));
        assert_eq!(again, Err(err));
        assert_eq!(
            verified_with(key("test-hw-known"), true, wait, || Ok(())),
            Ok(())
        );
        assert_eq!(
            verified_with(key("test-hw-later"), true, wait, || Ok(())),
            Ok(())
        );

        // A check that panics fails instead of taking the caller down, and isn't stuck.
        let crashed = verified_with(key("test-crash"), true, wait, || panic!("driver bug"));
        assert!(crashed.unwrap_err().contains("crashed"));
        assert_eq!(STUCK.load(Ordering::SeqCst), 0);
    }
}
