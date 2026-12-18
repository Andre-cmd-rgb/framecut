//! Video decoding sessions.

use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fc_core::{Rounding, Time, TimeBase};
use fc_media::{
    DecodeCounters, DecodePath, DecodePreferences, FrameData, HardwarePreference, MediaError, Rect,
    VideoFrame, VideoSession, VideoSessionInfo,
};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::{Mut as _, Ref as _};

use crate::convert::{self, NOPTS, cstr};
use crate::frames::{FfmpegCpuFrame, FfmpegHwFrame, OwnedFrame};
use crate::hw::{self, DeviceKey, FormatKey, HwDevice, HwDeviceKind};
use crate::{
    AVERROR_EAGAIN, PROVIDER, av_err, discard_other_streams, ff_err, open_input_for_decoding,
    read_packet,
};

/// Damaged packets or frames skipped in a row before decoding gives up. A truncated file or a
/// few corrupt frames shouldn't stop playback or an export; a file that is all damage should.
const MAX_SKIPPED: u32 = 32;

/// Extra seeks to an earlier keyframe when a seek lands after its target (see
/// [`FfmpegVideoSession::next_frame`]).
const MAX_SEEK_RETRIES: u32 = 3;

const REJECTED: &str = "the GPU decoder rejected this stream (profile or chroma format)";

struct Decoder {
    // Owns the AVCodecContext.
    inner: ffmpeg_next::decoder::Video,
    hw: Option<HwDevice>,
    /// Hardware frames are handed out as GPU surfaces (else copied to CPU memory).
    gpu_frames: bool,
    threads: u16,
    /// The stream format, when known, for remembering hardware rejections.
    format: Option<FormatKey>,
}

impl Decoder {
    fn ptr(&mut self) -> *mut ffi::AVCodecContext {
        // SAFETY: the context lives as long as `inner`.
        unsafe { self.inner.as_mut_ptr() }
    }
}

/// Decodes one video stream in presentation order, with exact seeking.
pub struct FfmpegVideoSession {
    path: PathBuf,
    input: Input,
    stream: usize,
    tb: TimeBase,
    decoder: Decoder,
    prefs: DecodePreferences,
    info: VideoSessionInfo,
    verified: bool,
    draining: bool,
    seek_target: Option<Time>,
    pending: Option<VideoFrame>,
    packet: ffmpeg_next::Packet,
    /// Parameter sets of a newly switched-in source, sent with its first packet.
    new_extradata: Option<Vec<u8>>,
    /// Packets sent and pictures received so far, for traces.
    counters: DecodeCounters,
}

impl std::fmt::Debug for FfmpegVideoSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegVideoSession")
            .field("path", &self.path)
            .field("info", &self.info)
            .finish()
    }
}

fn software_threads(prefs: &DecodePreferences) -> u16 {
    // 0 lets FFmpeg pick, which is "all logical CPUs"; the power profile always passes a bound.
    prefs.max_threads
}

/// The stream's format as hardware decoders see it, without decoding a frame. MOV and MP4
/// headers often leave the pixel layout and profile out (they come from parameter sets), so
/// a single-threaded software decoder is opened on the parameters and asked: HEVC reads its
/// parameter sets when it opens. `None` when the layout or profile stays unknown until the
/// first frame (H.264, for one); such formats are not remembered, so one file's rejection
/// can't stand for another's.
fn format_key(
    params: &ffmpeg_next::codec::Parameters,
    codec: *const ffi::AVCodec,
) -> Option<FormatKey> {
    // SAFETY: parameters of a stream of an open input.
    let par = unsafe { &*params.as_ptr() };
    let mut key = FormatKey::of(par);
    if key.format == ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32
        || key.profile == ffi::AV_PROFILE_UNKNOWN
    {
        let mut ctx = ffmpeg_next::codec::context::Context::from_parameters(params.clone()).ok()?;
        // SAFETY: a fresh context opened with one thread, read, then freed by its wrapper.
        unsafe {
            let raw = ctx.as_mut_ptr();
            (*raw).thread_count = 1;
            if ffi::avcodec_open2(raw, codec, ptr::null_mut()) < 0 {
                return None;
            }
            if (*raw).pix_fmt != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                key.format = (*raw).pix_fmt as i32;
            }
            if (*raw).profile != ffi::AV_PROFILE_UNKNOWN {
                key.profile = (*raw).profile;
            }
        }
    }
    (key.format != ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32
        && key.profile != ffi::AV_PROFILE_UNKNOWN)
        .then_some(key)
}

fn open_decoder(
    input: &Input,
    stream: usize,
    prefs: &DecodePreferences,
    try_hw: bool,
) -> Result<(Decoder, Option<String>), MediaError> {
    let st = input
        .stream(stream)
        .ok_or_else(|| MediaError::Unsupported(format!("stream {stream} missing")))?;
    let params = st.parameters();
    let mut ctx = ffmpeg_next::codec::context::Context::from_parameters(params.clone())
        .map_err(|e| ff_err("decoder context", e))?;
    // SAFETY: valid, unopened context.
    let raw = unsafe { ctx.as_mut_ptr() };
    // SAFETY: as above. Decoders need the stream time base to compute frame durations and to
    // shift timestamps for skipped samples or frames.
    unsafe { (*raw).pkt_timebase = st.time_base().into() };
    // SAFETY: lookup by the context's codec id.
    let codec = unsafe { ffi::avcodec_find_decoder((*raw).codec_id) };
    if codec.is_null() {
        // SAFETY: name lookup accepts any codec id.
        let name = cstr(unsafe { ffi::avcodec_get_name((*raw).codec_id) }).unwrap_or_default();
        return Err(MediaError::Unsupported(format!("no decoder for {name}")));
    }

    let mut hw = None;
    let mut gpu_frames = false;
    let mut reason = None;
    let mut format = None;
    if try_hw {
        // With the renderer's device, only that device's kind: frames from another device
        // type couldn't be drawn.
        let renderer_api = prefs.device.as_deref().map(|d| d.api());
        let supported: Vec<HwDeviceKind> = HwDeviceKind::PREFERENCE
            .into_iter()
            .filter(|k| hw::codec_supports(codec, *k))
            .filter(|k| renderer_api.is_none() || k.shared_api() == renderer_api)
            .collect();
        if supported.is_empty() {
            reason = Some("decoder has no hardware configuration".to_string());
        } else {
            format = format_key(&params, codec);
        }
        // Devices that already turned this format down in this process are not asked again.
        let candidates: Vec<HwDeviceKind> = supported
            .into_iter()
            .filter(|k| {
                let known_bad =
                    format.is_some_and(|f| hw::was_rejected(DeviceKey::for_prefs(*k, prefs), f));
                if known_bad {
                    reason.get_or_insert_with(|| {
                        format!("{REJECTED} (known from an earlier session)")
                    });
                }
                !known_bad
            })
            .collect();
        for kind in candidates {
            if let Some((dev, gpu)) = decode_device(kind, prefs, format, &mut reason) {
                // SAFETY: the context is not open yet; we hand it its own device reference.
                unsafe {
                    (*raw).hw_device_ctx = ffi::av_buffer_ref(dev.buf);
                    (*raw).get_format = Some(hw::get_format);
                    (*raw).opaque = hw::opaque_for(kind);
                    // Fixed-size surface pools must cover the frames the consumer holds.
                    // Copied frames give their surface back at once.
                    (*raw).extra_hw_frames = if gpu { prefs.frames_held as i32 } else { 0 };
                }
                hw = Some(dev);
                gpu_frames = gpu;
                break;
            }
            // The most preferred device's reason explains the most.
            reason.get_or_insert_with(|| format!("{} device unavailable", kind.name()));
        }
    }

    // Hardware decoding needs no CPU decode threads; extra frame threads would only hold more
    // GPU surfaces and add latency.
    let threads = if hw.is_some() {
        1
    } else {
        software_threads(prefs)
    };
    ctx.set_threading(ffmpeg_next::codec::threading::Config {
        kind: ffmpeg_next::codec::threading::Type::Frame,
        count: threads as usize,
    });
    let inner = ctx
        .decoder()
        .video()
        .map_err(|e| ff_err("open decoder", e))?;
    Ok((
        Decoder {
            inner,
            hw,
            gpu_frames,
            threads,
            format,
        },
        reason,
    ))
}

/// Whether a decoder's hardware frames may be handed out as GPU surfaces: only when they live
/// on the consumer's own device, or the consumer named none. A renderer handed another
/// device's textures makes views of them, which the driver doesn't support (undefined
/// behavior: heap corruption in practice).
fn frames_may_stay_on_gpu(
    keep_on_gpu: bool,
    consumer_device: bool,
    on_consumer_device: bool,
) -> bool {
    keep_on_gpu && (!consumer_device || on_consumer_device)
}

/// The device to decode `kind` on, and whether its frames stay on the GPU.
///
/// With a consumer (renderer) device, that device when decoders can use it. When they can't
/// (it was made without video support, for one), a device of the decoder's own with every
/// frame copied to CPU memory, and `reason` says why; `None` (software) when there is no such
/// device or it is known to turn this format down.
fn decode_device(
    kind: HwDeviceKind,
    prefs: &DecodePreferences,
    format: Option<FormatKey>,
    reason: &mut Option<String>,
) -> Option<(HwDevice, bool)> {
    let Some(consumer) = prefs.device.as_deref() else {
        return HwDevice::open(kind)
            .map(|d| (d, frames_may_stay_on_gpu(prefs.keep_on_gpu, false, false)));
    };
    let why = match HwDevice::shared(consumer) {
        Ok(dev) if dev.kind == kind => {
            return Some((dev, frames_may_stay_on_gpu(prefs.keep_on_gpu, true, true)));
        }
        Ok(dev) => format!(
            "the renderer's device decodes with {}, not {}",
            dev.kind.name(),
            kind.name()
        ),
        Err(why) => why,
    };
    log_unshared_once(&why);
    let own = HwDevice::open(kind).filter(|d| !format.is_some_and(|f| hw::was_rejected(d.key, f)));
    *reason = Some(match &own {
        Some(_) => format!("{why}; decoding on a separate device, frames copied to memory"),
        None => format!("{why}; decoding in software"),
    });
    own.map(|d| (d, frames_may_stay_on_gpu(prefs.keep_on_gpu, true, false)))
}

/// Says once per process that hardware decoders can't use the renderer's device.
fn log_unshared_once(why: &str) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "framecut: hardware decoders can't use the renderer's GPU device ({why}); \
             they decode on a separate device with frames copied to memory, or in software"
        );
    }
}

impl FfmpegVideoSession {
    pub fn open(
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<FfmpegVideoSession, MediaError> {
        let mut input = open_input_for_decoding(path)?;
        let index = stream as usize;
        let st = input
            .stream(index)
            .ok_or_else(|| MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            })?;
        if st.parameters().medium() != ffmpeg_next::media::Type::Video {
            return Err(MediaError::Unsupported(format!(
                "stream {stream} is not video"
            )));
        }
        let tb = convert::time_base(st.time_base().into())
            .ok_or_else(|| MediaError::Unsupported("stream has no time base".into()))?;
        discard_other_streams(&mut input, index);

        let try_hw = prefs.hardware != HardwarePreference::Avoid;
        let (decoder, reason) = open_decoder(&input, index, prefs, try_hw)?;
        if prefs.hardware == HardwarePreference::Require && decoder.hw.is_none() {
            return Err(MediaError::PathUnavailable {
                path: "hardware decode",
                reason: reason.unwrap_or_else(|| "no device".into()),
            });
        }
        let info = session_info(&decoder, prefs.keep_on_gpu, reason);
        Ok(FfmpegVideoSession {
            path: path.to_path_buf(),
            input,
            stream: index,
            tb,
            decoder,
            prefs: prefs.clone(),
            info,
            verified: false,
            draining: false,
            seek_target: None,
            pending: None,
            packet: ffmpeg_next::Packet::empty(),
            new_extradata: None,
            counters: DecodeCounters::default(),
        })
    }

    /// Receives one decoded frame, reading packets as needed. `None` at end of stream.
    fn receive(&mut self) -> Result<Option<OwnedFrame>, MediaError> {
        let frame = OwnedFrame::alloc();
        let mut skipped = 0;
        loop {
            // SAFETY: valid open decoder and frame.
            let r = unsafe { ffi::avcodec_receive_frame(self.decoder.ptr(), frame.0) };
            if r == 0 {
                self.counters.frames += 1;
                return Ok(Some(frame));
            }
            if r == ffi::AVERROR_EOF {
                return Ok(None);
            }
            if r == ffi::AVERROR_INVALIDDATA && skipped < MAX_SKIPPED {
                // A damaged frame (frame threads report it here): go on with the next.
                skipped += 1;
                continue;
            }
            if r != AVERROR_EAGAIN {
                return Err(ff_err("decode", av_err(r)));
            }
            if self.draining {
                return Ok(None);
            }
            // Feed the next packet of our stream.
            loop {
                match read_packet(&mut self.packet, &mut self.input) {
                    Ok(()) => {
                        if self.packet.stream() != self.stream {
                            continue;
                        }
                        if let Some(data) = self.new_extradata.take() {
                            // SAFETY: side data of exactly `data.len()` bytes, owned by the packet.
                            unsafe {
                                let sd = ffi::av_packet_new_side_data(
                                    self.packet.as_mut_ptr(),
                                    ffi::AVPacketSideDataType::AV_PKT_DATA_NEW_EXTRADATA,
                                    data.len(),
                                );
                                if !sd.is_null() {
                                    std::ptr::copy_nonoverlapping(data.as_ptr(), sd, data.len());
                                }
                            }
                        }
                        // SAFETY: valid decoder and packet.
                        let s = unsafe {
                            ffi::avcodec_send_packet(self.decoder.ptr(), self.packet.as_ptr())
                        };
                        if s == ffi::AVERROR_INVALIDDATA && skipped < MAX_SKIPPED {
                            // A damaged packet: skip it.
                            skipped += 1;
                            continue;
                        }
                        if s < 0 && s != AVERROR_EAGAIN {
                            return Err(ff_err("send packet", av_err(s)));
                        }
                        if s >= 0 {
                            self.counters.packets += 1;
                        }
                        break;
                    }
                    Err(ffmpeg_next::Error::Eof) => {
                        // SAFETY: a null packet starts draining.
                        unsafe { ffi::avcodec_send_packet(self.decoder.ptr(), ptr::null()) };
                        self.draining = true;
                        break;
                    }
                    Err(e) => return Err(ff_err("read packet", e)),
                }
            }
        }
    }

    /// Next decoded frame as a `VideoFrame`, checking the decode path on the first frame.
    fn decode_one(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        let Some(frame) = self.receive()? else {
            return Ok(None);
        };
        let hw_kind = HwDeviceKind::from_pixel_format(frame.get().format);

        if !self.verified {
            self.verified = true;
            if let (Some(dev), None) = (&self.decoder.hw, hw_kind) {
                // The device opened but this stream decoded in software (for example HEVC
                // 4:2:2 on a GPU without that profile). Remember that for this device, then
                // reopen with proper software threads.
                if let Some(format) = self.decoder.format {
                    hw::remember_rejected(dev.key, format);
                }
                if self.prefs.hardware == HardwarePreference::Require {
                    return Err(MediaError::PathUnavailable {
                        path: "hardware decode",
                        reason: REJECTED.into(),
                    });
                }
                let resume = convert::time(best_ts(frame.get()), self.tb)?;
                self.reopen_software(REJECTED)?;
                // Decode again in software from the same place. Inside a seek, the caller's
                // loop goes on looking for its target. Otherwise the caller asked for exactly
                // this frame: make it the target and let `next_frame` find it, which also
                // clears the target. (Returning the first frame after the seek left the target
                // set, and the next call went back and returned that frame again.)
                return match self.seek_target {
                    Some(target) => {
                        self.seek(target)?;
                        self.decode_one()
                    }
                    None => {
                        self.seek(resume)?;
                        self.next_frame()
                    }
                };
            }
        }
        Ok(Some(self.to_video_frame(frame, hw_kind)?))
    }

    fn reopen_software(&mut self, reason: &str) -> Result<(), MediaError> {
        let (decoder, _) = open_decoder(&self.input, self.stream, &self.prefs, false)?;
        self.decoder = decoder;
        self.info = session_info(&self.decoder, false, Some(reason.to_string()));
        self.verified = true;
        Ok(())
    }

    fn to_video_frame(
        &self,
        frame: OwnedFrame,
        hw_kind: Option<HwDeviceKind>,
    ) -> Result<VideoFrame, MediaError> {
        let f = frame.get();
        let pts = convert::time(best_ts(f), self.tb)?;
        let duration = (f.duration > 0)
            .then(|| Time::checked_from_ticks(f.duration, self.tb).ok())
            .flatten();
        let (width, height) = (f.width.max(0) as u32, f.height.max(0) as u32);
        // SAFETY: a live frame; its color fields are read as numbers, not as enums.
        let color = unsafe { convert::frame_color_tags(frame.0) };

        let (layout, data) = match hw_kind {
            Some(kind) if self.decoder.gpu_frames => {
                if f.hw_frames_ctx.is_null() {
                    return Err(ff_err("hardware frame", "no frames context"));
                }
                // SAFETY: hardware frames carry a frames context describing the software layout.
                let sw = unsafe {
                    (*((*f.hw_frames_ctx).data as *const ffi::AVHWFramesContext)).sw_format
                };
                (
                    convert::pixel_layout(sw),
                    FrameData::Gpu(Arc::new(FfmpegHwFrame::new(frame, kind))),
                )
            }
            Some(_) => {
                let cpu = OwnedFrame::alloc();
                // SAFETY: download into a fresh frame, then copy timing and color properties.
                let r = unsafe { ffi::av_hwframe_transfer_data(cpu.0, frame.0, 0) };
                if r < 0 {
                    return Err(ff_err("download hardware frame", av_err(r)));
                }
                // SAFETY: both frames are valid.
                let r = unsafe { ffi::av_frame_copy_props(cpu.0, frame.0) };
                if r < 0 {
                    return Err(ff_err("download hardware frame", av_err(r)));
                }
                (
                    convert::pixel_layout(convert::pix_fmt(cpu.get().format)),
                    FrameData::Cpu(Arc::new(FfmpegCpuFrame::new(cpu))),
                )
            }
            None => (
                convert::pixel_layout(convert::pix_fmt(f.format)),
                FrameData::Cpu(Arc::new(FfmpegCpuFrame::new(frame))),
            ),
        };
        Ok(VideoFrame {
            stream: self.stream as u32,
            pts,
            duration,
            width,
            height,
            visible: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            layout,
            color,
            data,
        })
    }

    /// Moves the demuxer to the keyframe at or before `ticks` and empties the decoder.
    fn seek_ticks(&mut self, ticks: i64) -> Result<(), MediaError> {
        // SAFETY: valid format context and stream index.
        let r = unsafe {
            ffi::av_seek_frame(
                self.input.as_mut_ptr(),
                self.stream as i32,
                ticks,
                ffi::AVSEEK_FLAG_BACKWARD,
            )
        };
        if r < 0 {
            return Err(ff_err("seek", av_err(r)));
        }
        // SAFETY: valid decoder.
        unsafe { ffi::avcodec_flush_buffers(self.decoder.ptr()) };
        self.draining = false;
        self.pending = None;
        Ok(())
    }
}

fn best_ts(f: &ffi::AVFrame) -> i64 {
    if f.best_effort_timestamp != NOPTS {
        f.best_effort_timestamp
    } else if f.pts != NOPTS {
        f.pts
    } else {
        0
    }
}

fn session_info(
    decoder: &Decoder,
    keep_on_gpu: bool,
    fallback_reason: Option<String>,
) -> VideoSessionInfo {
    // SAFETY: the codec pointer of an open context is valid.
    let name = unsafe {
        let ctx = decoder.inner.as_ptr();
        cstr((*(*ctx).codec).name).unwrap_or_default()
    };
    let path = match &decoder.hw {
        Some(dev) => DecodePath::Hardware {
            device: dev.kind.name().to_string(),
            gpu_frames: decoder.gpu_frames,
        },
        None => DecodePath::Software {
            threads: decoder.threads,
        },
    };
    // The reason explains a path other than the one asked for: software, or frames copied to
    // memory although the consumer wanted them on the GPU.
    let as_asked = decoder.hw.is_some() && decoder.gpu_frames == keep_on_gpu;
    VideoSessionInfo {
        provider: PROVIDER,
        decoder: name,
        path,
        fallback_reason: if as_asked { None } else { fallback_reason },
    }
}

impl VideoSession for FfmpegVideoSession {
    fn switch_source(&mut self, path: &Path, stream: u32) -> Result<bool, MediaError> {
        let mut input = open_input_for_decoding(path)?;
        let index = stream as usize;
        let st = input
            .stream(index)
            .ok_or_else(|| MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            })?;
        let Some(tb) = convert::time_base(st.time_base().into()) else {
            return Ok(false);
        };
        let params = st.parameters();
        // SAFETY: parameters of an open input and the decoder's open context.
        let (compatible, extradata) = unsafe {
            let par = &*params.as_ptr();
            let ctx = &*self.decoder.inner.as_ptr();
            // The new stream's profile and layout, which MOV headers often leave out.
            let (profile, format) = if par.codec_id == ctx.codec_id {
                format_key(&params, ctx.codec)
                    .map_or((par.profile, par.format), |k| (k.profile, k.format))
            } else {
                (par.profile, par.format)
            };
            // A hardware context reports its surface format; the stream's layout is in
            // `sw_pix_fmt` then. A different layout would need another surface pool (or
            // isn't decodable on the GPU at all), so it takes a new decoder.
            let layout = if ctx.sw_pix_fmt != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                ctx.sw_pix_fmt
            } else {
                ctx.pix_fmt
            } as i32;
            let unknown = |v: i32, none: i32| v == none;
            let none_fmt = ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32;
            let same = par.codec_type == ffi::AVMediaType::AVMEDIA_TYPE_VIDEO
                && par.codec_id == ctx.codec_id
                && par.width == ctx.width
                && par.height == ctx.height
                && (unknown(profile, ffi::AV_PROFILE_UNKNOWN)
                    || unknown(ctx.profile, ffi::AV_PROFILE_UNKNOWN)
                    || profile == ctx.profile)
                && (unknown(format, none_fmt) || unknown(layout, none_fmt) || format == layout);
            let bytes = |p: *const u8, n: i32| -> &[u8] {
                if p.is_null() || n <= 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(p, n as usize)
                }
            };
            let new = bytes(par.extradata, par.extradata_size);
            let old = bytes(ctx.extradata, ctx.extradata_size);
            (same, (new != old && !new.is_empty()).then(|| new.to_vec()))
        };
        if !compatible {
            return Ok(false);
        }
        discard_other_streams(&mut input, index);
        self.input = input;
        self.stream = index;
        self.tb = tb;
        self.path = path.to_path_buf();
        self.new_extradata = extradata;
        let (num, den) = (tb.as_rational().num(), tb.as_rational().den());
        // SAFETY: valid open decoder; drops references to the old stream's frames. The time
        // base came from an AVRational, so it fits.
        unsafe {
            ffi::avcodec_flush_buffers(self.decoder.ptr());
            (*self.decoder.ptr()).pkt_timebase = ffi::AVRational {
                num: num as i32,
                den: den as i32,
            };
        }
        self.draining = false;
        self.pending = None;
        self.seek_target = None;
        Ok(true)
    }

    fn info(&self) -> &VideoSessionInfo {
        &self.info
    }

    fn counters(&self) -> DecodeCounters {
        self.counters
    }

    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.seek_ticks(time.to_ticks(self.tb, Rounding::Down))?;
        self.seek_target = Some(time);
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if let Some(target) = self.seek_target {
            let mut last: Option<VideoFrame> = None;
            // The earliest first frame a seek has landed on, and how often it went back.
            let mut landed: Option<Time> = None;
            let mut retries = 0;
            loop {
                match self.decode_one()? {
                    None => {
                        self.seek_target = None;
                        return Ok(last);
                    }
                    Some(frame) if frame.pts <= target => last = Some(frame),
                    Some(frame) => {
                        // The seek landed on a keyframe shown after the target. Demuxers seek
                        // by decode time, and with B-frames a keyframe is shown later than it
                        // is decoded, so the frame on screen at the target is in the group
                        // before: go back one keyframe and decode forward again. At the start
                        // of the stream the seek lands on the same frame, which is then the
                        // right one.
                        if last.is_none()
                            && retries < MAX_SEEK_RETRIES
                            && landed.is_none_or(|l| frame.pts < l)
                        {
                            retries += 1;
                            landed = Some(frame.pts);
                            let before = frame.pts.to_ticks(self.tb, Rounding::Down) - 1;
                            self.seek_ticks(before)?;
                            continue;
                        }
                        self.seek_target = None;
                        return Ok(match last {
                            Some(l) => {
                                self.pending = Some(frame);
                                Some(l)
                            }
                            // Target is before the first frame: show the first frame.
                            None => Some(frame),
                        });
                    }
                }
            }
        }
        if let Some(f) = self.pending.take() {
            return Ok(Some(f));
        }
        self.decode_one()
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use fc_media::{GpuApi, GpuDevice};

    use super::*;

    #[test]
    fn frames_stay_on_the_gpu_only_on_the_consumers_device() {
        // keep_on_gpu, consumer named a device, decoded on that device.
        assert!(
            frames_may_stay_on_gpu(true, false, false),
            "no consumer device: any is fine"
        );
        assert!(
            frames_may_stay_on_gpu(true, true, true),
            "zero copy on the renderer's device"
        );
        assert!(
            !frames_may_stay_on_gpu(true, true, false),
            "another device's textures must never reach the renderer"
        );
        assert!(!frames_may_stay_on_gpu(false, true, true));
        assert!(!frames_may_stay_on_gpu(false, false, false));
    }

    /// A renderer device decoders can't share (as one without video support).
    #[derive(Debug)]
    struct Unshareable;

    // SAFETY: a null handle, which providers never call into.
    unsafe impl GpuDevice for Unshareable {
        fn api(&self) -> GpuApi {
            GpuApi::D3D11
        }
        fn native_handle(&self) -> *mut c_void {
            ptr::null_mut()
        }
    }

    #[test]
    fn a_renderer_device_decoders_cant_use_gets_cpu_frames() {
        // The run-time value first: tests run from a prebuilt archive (scripts/run-tests.sh)
        // get this checkout, while env! holds the build machine's path.
        let path = Path::new(
            &std::env::var_os("CARGO_MANIFEST_DIR")
                .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into()),
        )
        .join("../../media/iphone/Proxy/A001_06150832_C075.mov");
        if !path.exists() {
            return eprintln!("skipping: {} not present", path.display());
        }
        crate::init();
        let prefs = DecodePreferences {
            device: Some(Arc::new(Unshareable)),
            max_threads: 2,
            ..Default::default()
        };
        let mut s = FfmpegVideoSession::open(&path, 0, &prefs).unwrap();
        let info = s.info().clone();
        eprintln!("{info:?}");
        // Hardware with copies on a GPU machine, software elsewhere; never GPU frames.
        assert!(
            !matches!(
                info.path,
                DecodePath::Hardware {
                    gpu_frames: true,
                    ..
                }
            ),
            "{info:?}"
        );
        let reason = info.fallback_reason.unwrap_or_default();
        assert!(reason.contains("no native handle"), "{reason}");
        for _ in 0..5 {
            assert!(!s.next_frame().unwrap().unwrap().is_gpu());
        }
    }

    fn all_pts(s: &mut FfmpegVideoSession) -> Vec<Time> {
        let mut pts = Vec::new();
        while let Some(f) = s.next_frame().unwrap() {
            pts.push(f.pts);
        }
        pts
    }

    /// C075's original is HEVC 4:2:2, which GPUs without that profile turn down only after
    /// their decoder opened: the session finds out on the first frame and starts again in
    /// software. Every path must deliver exactly the software sequence: the cold rejection,
    /// the remembered one, and both with a seek as the first request.
    #[test]
    fn a_hardware_rejection_delivers_every_frame_once() {
        // The run-time value first, as above.
        let path = Path::new(
            &std::env::var_os("CARGO_MANIFEST_DIR")
                .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into()),
        )
        .join("../../media/iphone/A001_06150832_C075.mov");
        if !path.exists() {
            return eprintln!("skipping: {} not present", path.display());
        }
        crate::init();
        let open = |hardware| {
            let prefs = DecodePreferences {
                hardware,
                max_threads: 8,
                keep_on_gpu: false,
                ..Default::default()
            };
            FfmpegVideoSession::open(&path, 0, &prefs).unwrap()
        };
        let reference = all_pts(&mut open(HardwarePreference::Avoid));
        assert_eq!(reference.len(), 166);

        for cold in [true, false] {
            if cold {
                hw::forget_own_device_rejections();
            }
            let mut s = open(HardwarePreference::Prefer);
            let pts = all_pts(&mut s);
            eprintln!("cold {cold}: {:?}, {} frames", s.info(), pts.len());
            assert_eq!(pts, reference, "cold {cold}");
        }
        let target = reference[100];
        for cold in [true, false] {
            if cold {
                hw::forget_own_device_rejections();
            }
            let mut s = open(HardwarePreference::Prefer);
            s.seek(target).unwrap();
            assert_eq!(all_pts(&mut s), reference[100..], "seek, cold {cold}");
            // And back to the start on the same session.
            s.seek(reference[0]).unwrap();
            assert_eq!(all_pts(&mut s), reference, "seek back, cold {cold}");
        }
    }
}
