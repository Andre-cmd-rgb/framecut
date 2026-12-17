//! Video decoding sessions.

use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

use fc_core::{Rounding, Time, TimeBase};
use fc_media::{
    DecodePath, DecodePreferences, FrameData, HardwarePreference, MediaError, Rect, VideoFrame,
    VideoSession, VideoSessionInfo,
};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::{Mut as _, Ref as _};

use crate::convert::{self, NOPTS, cstr};
use crate::frames::{FfmpegCpuFrame, FfmpegHwFrame, OwnedFrame};
use crate::hw::{self, HwDevice, HwDeviceKind};
use crate::{PROVIDER, ff_err, open_input_for_decoding};

fn averror(e: i32) -> i32 {
    -e
}

const EAGAIN: i32 = 11;

fn av_error_string(code: i32) -> String {
    let mut buf = [0 as std::os::raw::c_char; 128];
    // SAFETY: buffer and length match.
    unsafe { ffi::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    cstr(buf.as_ptr()).unwrap_or_else(|| format!("error {code}"))
}

struct Decoder {
    // Owns the AVCodecContext.
    inner: ffmpeg_next::decoder::Video,
    hw: Option<HwDevice>,
    threads: u16,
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
    let mut ctx = ffmpeg_next::codec::context::Context::from_parameters(params)
        .map_err(|e| ff_err("decoder context", e))?;
    // SAFETY: valid context.
    let raw = unsafe { ctx.as_mut_ptr() };
    // Decoders need the stream time base to compute frame durations and to shift timestamps
    // for skipped samples or frames.
    unsafe { (*raw).pkt_timebase = st.time_base().into() };
    let codec = unsafe { ffi::avcodec_find_decoder((*raw).codec_id) };
    if codec.is_null() {
        let name = cstr(unsafe { ffi::avcodec_get_name((*raw).codec_id) }).unwrap_or_default();
        return Err(MediaError::Unsupported(format!("no decoder for {name}")));
    }

    let mut hw = None;
    let mut reason = None;
    if try_hw {
        let candidates: Vec<HwDeviceKind> = HwDeviceKind::PREFERENCE
            .into_iter()
            .filter(|k| hw::codec_supports(codec, *k))
            .collect();
        if candidates.is_empty() {
            reason = Some("decoder has no hardware configuration".to_string());
        }
        // The renderer's own device first, so frames need no copy.
        let shared = prefs
            .device
            .as_deref()
            .and_then(HwDevice::from_shared)
            .filter(|d| candidates.contains(&d.kind));
        let mut shared = shared;
        for kind in candidates {
            let dev = match shared.take() {
                Some(d) if d.kind == kind => Some(d),
                other => {
                    shared = other;
                    HwDevice::open(kind)
                }
            };
            if let Some(dev) = dev {
                // SAFETY: the context is not open yet; we hand it its own device reference.
                unsafe {
                    (*raw).hw_device_ctx = ffi::av_buffer_ref(dev.buf);
                    (*raw).get_format = Some(hw::get_format);
                    (*raw).opaque = hw::opaque_for(kind);
                    // Fixed-size surface pools must cover the frames the consumer holds.
                    (*raw).extra_hw_frames = prefs.frames_held as i32;
                }
                hw = Some(dev);
                break;
            }
            reason = Some(format!("{} device unavailable", kind.name()));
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
    Ok((Decoder { inner, hw, threads }, reason))
}

impl FfmpegVideoSession {
    pub fn open(
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<FfmpegVideoSession, MediaError> {
        let input = open_input_for_decoding(path)?;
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
        })
    }

    /// Receives one decoded frame, reading packets as needed. `None` at end of stream.
    fn receive(&mut self) -> Result<Option<OwnedFrame>, MediaError> {
        loop {
            let frame = OwnedFrame::alloc();
            // SAFETY: valid open decoder and frame.
            let r = unsafe { ffi::avcodec_receive_frame(self.decoder.ptr(), frame.0) };
            if r == 0 {
                return Ok(Some(frame));
            }
            if r == ffi::AVERROR_EOF {
                return Ok(None);
            }
            if r != averror(EAGAIN) {
                return Err(ff_err("decode", av_error_string(r)));
            }
            if self.draining {
                return Ok(None);
            }
            // Feed the next packet of our stream.
            loop {
                match self.packet.read(&mut self.input) {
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
                        if s < 0 && s != averror(EAGAIN) {
                            return Err(ff_err("send packet", av_error_string(s)));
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
            if self.decoder.hw.is_some() && hw_kind.is_none() {
                // The device opened but this stream decoded in software (for example HEVC
                // 4:2:2 on a GPU without that profile). Reopen with proper software threads.
                if self.prefs.hardware == HardwarePreference::Require {
                    return Err(MediaError::PathUnavailable {
                        path: "hardware decode",
                        reason: "the GPU decoder rejected this stream".into(),
                    });
                }
                let resume = Time::from_ticks(best_ts(frame.get()), self.tb);
                self.reopen_software(
                    "the GPU decoder rejected this stream (profile or chroma format)",
                )?;
                self.seek(self.seek_target.unwrap_or(resume))?;
                return self.decode_one();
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
        let pts = Time::from_ticks(best_ts(f), self.tb);
        let duration = (f.duration > 0).then(|| Time::from_ticks(f.duration, self.tb));
        let (width, height) = (f.width.max(0) as u32, f.height.max(0) as u32);
        let color =
            convert::color_tags(f.colorspace, f.color_primaries, f.color_trc, f.color_range);

        let (layout, data) = match hw_kind {
            Some(kind) if self.prefs.keep_on_gpu => {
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
                    return Err(ff_err("download hardware frame", av_error_string(r)));
                }
                unsafe { ffi::av_frame_copy_props(cpu.0, frame.0) };
                // SAFETY: transfer set a valid software pixel format.
                let fmt =
                    unsafe { std::mem::transmute::<i32, ffi::AVPixelFormat>(cpu.get().format) };
                (
                    convert::pixel_layout(fmt),
                    FrameData::Cpu(Arc::new(FfmpegCpuFrame::new(cpu))),
                )
            }
            None => {
                // SAFETY: decoded software frames have a valid pixel format.
                let fmt = unsafe { std::mem::transmute::<i32, ffi::AVPixelFormat>(f.format) };
                (
                    convert::pixel_layout(fmt),
                    FrameData::Cpu(Arc::new(FfmpegCpuFrame::new(frame))),
                )
            }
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
            gpu_frames: keep_on_gpu,
        },
        None => DecodePath::Software {
            threads: decoder.threads,
        },
    };
    VideoSessionInfo {
        provider: PROVIDER,
        decoder: name,
        path,
        fallback_reason: if decoder.hw.is_some() {
            None
        } else {
            fallback_reason
        },
    }
}

impl VideoSession for FfmpegVideoSession {
    fn switch_source(&mut self, path: &Path, stream: u32) -> Result<bool, MediaError> {
        let input = open_input_for_decoding(path)?;
        let index = stream as usize;
        let st = input.stream(index).ok_or_else(|| MediaError::NoSuchStream { file: path.into(), index: stream })?;
        let Some(tb) = convert::time_base(st.time_base().into()) else { return Ok(false) };
        // SAFETY: parameters of an open input and the decoder's open context.
        let (compatible, extradata) = unsafe {
            let par = &*st.parameters().as_ptr();
            let ctx = &*self.decoder.inner.as_ptr();
            let same = par.codec_type == ffi::AVMediaType::AVMEDIA_TYPE_VIDEO
                && par.codec_id == ctx.codec_id
                && par.width == ctx.width
                && par.height == ctx.height
                && (par.profile == ffi::AV_PROFILE_UNKNOWN || ctx.profile == ffi::AV_PROFILE_UNKNOWN || par.profile == ctx.profile);
            let new: &[u8] = if par.extradata.is_null() { &[] } else { std::slice::from_raw_parts(par.extradata, par.extradata_size.max(0) as usize) };
            let old: &[u8] = if ctx.extradata.is_null() { &[] } else { std::slice::from_raw_parts(ctx.extradata, ctx.extradata_size.max(0) as usize) };
            (same, (new != old && !new.is_empty()).then(|| new.to_vec()))
        };
        if !compatible {
            return Ok(false);
        }
        drop(st);
        self.input = input;
        self.stream = index;
        self.tb = tb;
        self.path = path.to_path_buf();
        self.new_extradata = extradata;
        // SAFETY: valid open decoder; drops references to the old stream's frames.
        unsafe {
            ffi::avcodec_flush_buffers(self.decoder.ptr());
            (*self.decoder.ptr()).pkt_timebase = ffi::AVRational { num: tb.as_rational().num() as i32, den: tb.as_rational().den() as i32 };
        }
        self.draining = false;
        self.pending = None;
        self.seek_target = None;
        Ok(true)
    }

    fn info(&self) -> &VideoSessionInfo {
        &self.info
    }

    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        let ts = time.to_ticks(self.tb, Rounding::Down);
        // SAFETY: valid format context and stream index.
        let r = unsafe {
            ffi::av_seek_frame(
                self.input.as_mut_ptr(),
                self.stream as i32,
                ts,
                ffi::AVSEEK_FLAG_BACKWARD,
            )
        };
        if r < 0 {
            return Err(ff_err("seek", av_error_string(r)));
        }
        // SAFETY: valid decoder.
        unsafe { ffi::avcodec_flush_buffers(self.decoder.ptr()) };
        self.draining = false;
        self.pending = None;
        self.seek_target = Some(time);
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if let Some(target) = self.seek_target {
            let mut last: Option<VideoFrame> = None;
            loop {
                match self.decode_one()? {
                    None => {
                        self.seek_target = None;
                        return Ok(last);
                    }
                    Some(frame) if frame.pts <= target => last = Some(frame),
                    Some(frame) => {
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
