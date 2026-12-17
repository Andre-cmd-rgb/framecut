//! Writing MP4 and MOV files: RGB to Y′CbCr conversion, video and AAC encoding, muxing.
//!
//! Pictures arrive as 16-bit RGBA. `swscale` converts them to the encoder's layout with the
//! tagged matrix (BT.709 for SDR delivery) and range, computing chroma for every pixel and
//! filtering it down to left-sited 4:2:0 or 4:2:2, the siting H.264, HEVC and ProRes
//! assume. The stream and the container carry the same color tags.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;

use fc_core::{Rounding, Time, TimeBase};
use fc_media::{
    AudioCodec, ChromaSubsampling, Container, EncodePreferences, EncoderInfo, MediaError,
    MediaWriter, Rgba16Picture, VideoCodec, WriteSummary, WriterInfo, WriterSpec,
};
use ffmpeg_next::ffi;

use crate::encode::{self, CodecCtx, Dict, av_err, pix_name};
use crate::frames::OwnedFrame;
use crate::{PROVIDER, ff_err};

const EAGAIN: i32 = 11;

/// The muxer context and its file.
struct Output(*mut ffi::AVFormatContext);

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: we own the context; the file is closed before the context is freed.
        unsafe {
            if !(*self.0).pb.is_null() {
                ffi::avio_closep(&mut (*self.0).pb);
            }
            ffi::avformat_free_context(self.0);
        }
    }
}

struct Scaler(*mut ffi::SwsContext);

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: we own the context.
        unsafe { ffi::sws_freeContext(self.0) };
    }
}

struct Packet(*mut ffi::AVPacket);

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: we own the packet.
        unsafe { ffi::av_packet_free(&mut self.0) };
    }
}

struct VideoOut {
    enc: CodecCtx,
    stream: i32,
    sws: Scaler,
    frame: OwnedFrame,
    tb: TimeBase,
    width: u32,
    height: u32,
    last_pts: Option<i64>,
    /// Input gain correction in 1/65536 units, see [`gain_correction`].
    gain: Option<u32>,
    /// Corrected copy of the picture when `gain` is set.
    scratch: Vec<u16>,
    threads: u16,
}

/// From 16-bit RGB, `swscale` builds limited-range Y′CbCr in a 16-bit intermediate whose
/// offset is right (16·256) but whose gain is scaled to the full 16-bit code range
/// (219·65535/255 instead of 219·256), then shifts down to the output depth. White lands at
/// 943 instead of 940 at 10 bits (236 instead of 235 at 8) and chroma gains are 0.4% too
/// large. Scaling the RGB input by 65280/65535 gives exact BT.709 code values: the
/// conversion is linear and the offsets are already right. Checked in the unit tests below.
fn gain_correction(range: fc_media::ColorRange) -> Option<u32> {
    if range == fc_media::ColorRange::Full {
        return None;
    }
    Some((65280u64 * 65536 / 65535) as u32)
}

unsafe extern "C" fn borrowed(_: *mut std::ffi::c_void, _: *mut u8) {}

/// Converts `pixels` (16-bit RGBA, `width * 4` values per row) into `dst` through the slice
/// API, which runs on the context's threads; plain `sws_scale` would use only one.
fn scale_into(
    sws: &Scaler,
    pixels: &[u16],
    width: u32,
    height: u32,
    dst: &OwnedFrame,
) -> Result<(), MediaError> {
    let src = OwnedFrame::alloc();
    // SAFETY: `src` borrows `pixels` for the duration of this call through a buffer reference
    // whose free callback does nothing, so swscale takes a reference instead of a copy; the
    // reference is dropped with `src` before `pixels` can go away.
    unsafe {
        let s = &mut *src.0;
        s.width = width as i32;
        s.height = height as i32;
        s.format = ffi::AVPixelFormat::AV_PIX_FMT_RGBA64LE as i32;
        s.data[0] = pixels.as_ptr() as *mut u8;
        s.linesize[0] = (width * 8) as i32;
        s.buf[0] = ffi::av_buffer_create(
            s.data[0],
            pixels.len() * 2,
            Some(borrowed),
            ptr::null_mut(),
            ffi::AV_BUFFER_FLAG_READONLY,
        );
        if s.buf[0].is_null() {
            return Err(ff_err("color conversion", "out of memory"));
        }
        let r = ffi::sws_frame_start(sws.0, dst.0, src.0);
        if r < 0 {
            return Err(err("color conversion", r));
        }
        let mut r = ffi::sws_send_slice(sws.0, 0, height);
        if r >= 0 {
            r = ffi::sws_receive_slice(sws.0, 0, height);
        }
        ffi::sws_frame_end(sws.0);
        if r < 0 {
            return Err(err("color conversion", r));
        }
    }
    Ok(())
}

/// `dst = src * gain / 65536`, rounded, on up to `threads` threads.
fn apply_gain(src: &[u16], dst: &mut Vec<u16>, gain: u32, threads: u16) {
    dst.resize(src.len(), 0);
    let parts = (threads.clamp(1, 8) as usize).min(src.len() / 65536 + 1);
    let chunk = src.len().div_ceil(parts).next_multiple_of(4);
    std::thread::scope(|s| {
        for (d, s_) in dst.chunks_mut(chunk).zip(src.chunks(chunk)) {
            s.spawn(move || {
                for (o, &i) in d.iter_mut().zip(s_) {
                    *o = ((u32::from(i) * gain + 32768) >> 16) as u16;
                }
            });
        }
    });
}

struct AudioOut {
    enc: CodecCtx,
    stream: i32,
    channels: usize,
    frame_size: usize,
    small_last_frame: bool,
    /// Interleaved samples waiting for a full encoder frame.
    fifo: Vec<f32>,
    next_pts: i64,
}

/// Writes one file. Field order matters for drop: encoders and frames before the muxer.
pub(crate) struct FfmpegWriter {
    video: VideoOut,
    audio: Option<AudioOut>,
    pkt: Packet,
    out: Output,
    path: PathBuf,
    info: WriterInfo,
    summary: WriteSummary,
}

// SAFETY: every FFmpeg object here is owned exclusively by this writer and used from one
// thread at a time.
unsafe impl Send for FfmpegWriter {}

impl std::fmt::Debug for FfmpegWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegWriter")
            .field("path", &self.path)
            .field("info", &self.info)
            .finish()
    }
}

fn err(context: &str, code: i32) -> MediaError {
    ff_err(context, av_err(code))
}

fn scaler(spec: &WriterSpec, pix: ffi::AVPixelFormat, threads: u16) -> Result<Scaler, MediaError> {
    let v = &spec.video;
    // SAFETY: allocate, configure the public fields, then initialize.
    unsafe {
        let s = Scaler(ffi::sws_alloc_context());
        if s.0.is_null() {
            return Err(ff_err("color conversion", "out of memory"));
        }
        let c = &mut *s.0;
        c.src_w = v.width as i32;
        c.src_h = v.height as i32;
        c.dst_w = v.width as i32;
        c.dst_h = v.height as i32;
        c.src_format = ffi::AVPixelFormat::AV_PIX_FMT_RGBA64LE as i32;
        c.dst_format = pix as i32;
        // Chroma from every pixel, then a bilinear (1-2-1) filter centered on the chroma
        // sample position; no luma scaling happens, so luma passes through unfiltered.
        c.flags = ffi::SwsFlags::SWS_BILINEAR as u32
            | ffi::SwsFlags::SWS_FULL_CHR_H_INP as u32
            | ffi::SwsFlags::SWS_ACCURATE_RND as u32;
        c.threads = threads as i32;
        c.src_range = 1;
        c.dst_range = i32::from(v.color.range == fc_media::ColorRange::Full);
        // Left-sited chroma: horizontally on the even luma sample; for 4:2:0 vertically
        // halfway between the two rows. Units are 1/256 of a luma sample.
        c.dst_h_chr_pos = 0;
        c.dst_v_chr_pos = if v.chroma == ChromaSubsampling::Cs420 {
            128
        } else {
            0
        };
        let r = ffi::sws_init_context(s.0, ptr::null_mut(), ptr::null_mut());
        if r < 0 {
            return Err(err("color conversion", r));
        }
        let table = ffi::sws_getCoefficients(encode::sws_matrix(&v.color));
        let r =
            ffi::sws_setColorspaceDetails(s.0, table, 1, table, c.dst_range, 0, 1 << 16, 1 << 16);
        if r < 0 {
            return Err(err("color conversion matrix", r));
        }
        Ok(s)
    }
}

impl FfmpegWriter {
    pub fn create(
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
    ) -> Result<FfmpegWriter, MediaError> {
        let v = &spec.video;
        let cand = encode::choose(v, prefs).map_err(|reason| MediaError::PathUnavailable {
            path: "video encoder",
            reason: format!(
                "no working {} encoder for {}x{} {}-bit {:?}: {reason}",
                v.codec, v.width, v.height, v.bit_depth, v.chroma
            ),
        })?;
        let threads = match prefs.max_threads {
            0 => std::thread::available_parallelism()
                .map_or(4, |n| n.get())
                .min(u16::MAX as usize) as u16,
            n => n,
        };
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| MediaError::Unsupported(format!("path with NUL: {}", path.display())))?;
        let format_name = match spec.container {
            Container::Mp4 => c"mp4",
            Container::Mov => c"mov",
        };
        let mut oc = ptr::null_mut();
        // SAFETY: out-parameter allocation of a muxer context.
        let r = unsafe {
            ffi::avformat_alloc_output_context2(
                &mut oc,
                ptr::null(),
                format_name.as_ptr(),
                c_path.as_ptr(),
            )
        };
        if r < 0 || oc.is_null() {
            return Err(err("output format", r));
        }
        let out = Output(oc);
        // SAFETY: the output format is set by the allocation above.
        let global = unsafe { (*(*oc).oformat).flags & ffi::AVFMT_GLOBALHEADER != 0 };

        let (venc, pix) = encode::open_encoder(cand, v, threads, global).map_err(|reason| {
            MediaError::PathUnavailable {
                path: "video encoder",
                reason: format!("{}: {reason}", cand.name),
            }
        })?;
        // SAFETY: a new stream on our muxer, described by the open encoder.
        let vstream = unsafe {
            let st = ffi::avformat_new_stream(oc, ptr::null());
            if st.is_null() {
                return Err(ff_err("video stream", "out of memory"));
            }
            let r = ffi::avcodec_parameters_from_context((*st).codecpar, venc.0);
            if r < 0 {
                return Err(err("video stream", r));
            }
            (*st).time_base = (*venc.0).time_base;
            (*st).avg_frame_rate = (*venc.0).framerate;
            if v.codec == VideoCodec::Hevc {
                // `hvc1` (parameter sets in the sample description only) is what Apple
                // players require; FFmpeg's default `hev1` doesn't play there.
                (*(*st).codecpar).codec_tag = u32::from_le_bytes(*b"hvc1");
            }
            (*st).index
        };

        let audio = match &spec.audio {
            None => None,
            Some(a) => Some(open_audio(oc, a, global)?),
        };

        let sws = scaler(spec, pix, threads)?;
        let frame = OwnedFrame::alloc();
        // SAFETY: a frame buffer in the encoder's layout, tagged like the stream.
        unsafe {
            let f = &mut *frame.0;
            f.width = v.width as i32;
            f.height = v.height as i32;
            f.format = pix as i32;
            f.color_range = encode::range(v.color.range);
            f.color_primaries = encode::primaries(&v.color.primaries);
            f.color_trc = encode::transfer(&v.color.transfer);
            f.colorspace = encode::matrix(&v.color.matrix);
            f.chroma_location = ffi::AVChromaLocation::AVCHROMA_LOC_LEFT;
            let r = ffi::av_frame_get_buffer(frame.0, 0);
            if r < 0 {
                return Err(err("picture buffer", r));
            }
        }

        // SAFETY: opening the file into the muxer's I/O context, then writing the header.
        unsafe {
            let r = ffi::avio_open(&mut (*oc).pb, c_path.as_ptr(), ffi::AVIO_FLAG_WRITE);
            if r < 0 {
                return Err(MediaError::Io {
                    path: path.to_path_buf(),
                    source: std::io::Error::other(av_err(r)),
                });
            }
            let mut opts = Dict::new();
            if spec.fast_start {
                opts.set("movflags", "+faststart");
            }
            let r = ffi::avformat_write_header(oc, &mut opts.0);
            if r < 0 {
                return Err(err("write header", r));
            }
        }

        let info = WriterInfo {
            video_encoder: EncoderInfo {
                provider: PROVIDER,
                name: cand.name.to_string(),
                hardware: cand.hardware,
            },
            pixel_format: pix_name(pix),
            audio_encoder: audio.as_ref().map(|_| "aac".to_string()),
            threads,
        };
        Ok(FfmpegWriter {
            video: VideoOut {
                enc: venc,
                stream: vstream,
                sws,
                frame,
                tb: v.frame_rate.as_time_base(),
                width: v.width,
                height: v.height,
                last_pts: None,
                gain: gain_correction(v.color.range),
                scratch: Vec::new(),
                threads,
            },
            audio,
            // SAFETY: plain allocation.
            pkt: Packet(unsafe { ffi::av_packet_alloc() }),
            out,
            path: path.to_path_buf(),
            info,
            summary: WriteSummary::default(),
        })
    }

    /// Moves every packet the encoder has ready into the muxer.
    fn drain(&mut self, audio: bool) -> Result<(), MediaError> {
        let (enc, stream) = if audio {
            let a = self.audio.as_ref().expect("audio stream");
            (a.enc.0, a.stream)
        } else {
            (self.video.enc.0, self.video.stream)
        };
        loop {
            // SAFETY: valid encoder, packet and muxer; the muxer takes the packet's data.
            unsafe {
                let r = ffi::avcodec_receive_packet(enc, self.pkt.0);
                if r == -EAGAIN || r == ffi::AVERROR_EOF {
                    return Ok(());
                }
                if r < 0 {
                    return Err(err(
                        if audio {
                            "encode audio"
                        } else {
                            "encode video"
                        },
                        r,
                    ));
                }
                let st = *(*self.out.0).streams.add(stream as usize);
                ffi::av_packet_rescale_ts(self.pkt.0, (*enc).time_base, (*st).time_base);
                (*self.pkt.0).stream_index = stream;
                let r = ffi::av_interleaved_write_frame(self.out.0, self.pkt.0);
                if r < 0 {
                    return Err(err("write packet", r));
                }
            }
        }
    }

    /// Encodes `n` samples per channel from the front of the audio queue.
    fn encode_audio(&mut self, n: usize) -> Result<(), MediaError> {
        let a = self.audio.as_mut().expect("audio stream");
        let frame = OwnedFrame::alloc();
        // SAFETY: a planar float frame of `n` samples per channel, filled from the queue.
        unsafe {
            let f = &mut *frame.0;
            let enc = &*a.enc.0;
            f.nb_samples = n as i32;
            f.format = enc.sample_fmt as i32;
            f.sample_rate = enc.sample_rate;
            let r = ffi::av_channel_layout_copy(&mut f.ch_layout, &enc.ch_layout);
            if r < 0 {
                return Err(err("audio frame", r));
            }
            let r = ffi::av_frame_get_buffer(frame.0, 0);
            if r < 0 {
                return Err(err("audio frame", r));
            }
            let take = n.min(a.fifo.len() / a.channels);
            for c in 0..a.channels {
                let dst = std::slice::from_raw_parts_mut(*f.extended_data.add(c) as *mut f32, n);
                for (i, d) in dst.iter_mut().enumerate() {
                    *d = if i < take {
                        a.fifo[i * a.channels + c]
                    } else {
                        0.0
                    };
                }
            }
            a.fifo.drain(..take * a.channels);
            f.pts = a.next_pts;
            a.next_pts += n as i64;
            let r = ffi::avcodec_send_frame(a.enc.0, frame.0);
            if r < 0 {
                return Err(err("encode audio", r));
            }
        }
        self.drain(true)
    }
}

fn open_audio(
    oc: *mut ffi::AVFormatContext,
    a: &fc_media::AudioEncoding,
    global: bool,
) -> Result<AudioOut, MediaError> {
    let AudioCodec::Aac = a.codec;
    // SAFETY: FFmpeg's native AAC encoder (LGPL), configured for planar float input.
    unsafe {
        let codec = ffi::avcodec_find_encoder(ffi::AVCodecID::AV_CODEC_ID_AAC);
        if codec.is_null() {
            return Err(MediaError::PathUnavailable {
                path: "audio encoder",
                reason: "no AAC encoder in this FFmpeg build".into(),
            });
        }
        let enc = CodecCtx(ffi::avcodec_alloc_context3(codec));
        if enc.0.is_null() {
            return Err(ff_err("audio encoder", "out of memory"));
        }
        let c = &mut *enc.0;
        c.sample_fmt = ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
        c.sample_rate = a.format.sample_rate as i32;
        ffi::av_channel_layout_default(&mut c.ch_layout, a.format.channels as i32);
        c.bit_rate = a.bitrate as i64;
        c.time_base = ffi::AVRational {
            num: 1,
            den: a.format.sample_rate as i32,
        };
        if global {
            c.flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
        }
        let r = ffi::avcodec_open2(enc.0, codec, ptr::null_mut());
        if r < 0 {
            return Err(err("open AAC encoder", r));
        }
        let st = ffi::avformat_new_stream(oc, ptr::null());
        if st.is_null() {
            return Err(ff_err("audio stream", "out of memory"));
        }
        let r = ffi::avcodec_parameters_from_context((*st).codecpar, enc.0);
        if r < 0 {
            return Err(err("audio stream", r));
        }
        (*st).time_base = c.time_base;
        let frame_size = if c.frame_size > 0 {
            c.frame_size as usize
        } else {
            1024
        };
        Ok(AudioOut {
            stream: (*st).index,
            channels: a.format.channels.max(1) as usize,
            frame_size,
            small_last_frame: (*codec).capabilities as u32 & ffi::AV_CODEC_CAP_SMALL_LAST_FRAME
                != 0,
            fifo: Vec::with_capacity(frame_size * 8),
            next_pts: 0,
            enc,
        })
    }
}

impl MediaWriter for FfmpegWriter {
    fn info(&self) -> &WriterInfo {
        &self.info
    }

    fn write_video(&mut self, pts: Time, picture: Rgba16Picture<'_>) -> Result<(), MediaError> {
        let v = &mut self.video;
        if picture.width != v.width || picture.height != v.height {
            return Err(MediaError::Unsupported(format!(
                "picture is {}x{}, the stream is {}x{}",
                picture.width, picture.height, v.width, v.height
            )));
        }
        let row = v.width as usize * 4;
        if picture.pixels.len() < row * v.height as usize {
            return Err(MediaError::Unsupported(
                "picture has fewer pixels than its size".into(),
            ));
        }
        let ticks = pts.to_ticks(v.tb, Rounding::Nearest);
        if v.last_pts.is_some_and(|last| ticks <= last) {
            return Err(MediaError::Unsupported(format!(
                "video time {pts} does not advance by a frame"
            )));
        }
        v.last_pts = Some(ticks);
        let pixels = &picture.pixels[..row * v.height as usize];
        let pixels = match v.gain {
            Some(gain) => {
                apply_gain(pixels, &mut v.scratch, gain, v.threads);
                &v.scratch[..]
            }
            None => pixels,
        };
        // The encoder may still reference the previous picture.
        // SAFETY: valid frame.
        let r = unsafe { ffi::av_frame_make_writable(v.frame.0) };
        if r < 0 {
            return Err(err("picture buffer", r));
        }
        scale_into(&v.sws, pixels, v.width, v.height, &v.frame)?;
        // SAFETY: a converted frame for an open encoder.
        unsafe {
            (*v.frame.0).pts = ticks;
            let r = ffi::avcodec_send_frame(v.enc.0, v.frame.0);
            if r < 0 {
                return Err(err("encode video", r));
            }
        }
        self.summary.video_frames += 1;
        self.drain(false)
    }

    fn write_audio(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        let Some(a) = self.audio.as_mut() else {
            return Err(MediaError::Unsupported(
                "this file has no audio stream".into(),
            ));
        };
        if !samples.len().is_multiple_of(a.channels) {
            return Err(MediaError::Unsupported(
                "audio samples are not whole frames".into(),
            ));
        }
        a.fifo.extend_from_slice(samples);
        self.summary.audio_frames += (samples.len() / a.channels) as u64;
        loop {
            let a = self.audio.as_ref().expect("audio stream");
            if a.fifo.len() < a.frame_size * a.channels {
                return Ok(());
            }
            let n = a.frame_size;
            self.encode_audio(n)?;
        }
    }

    fn finish(mut self: Box<Self>) -> Result<WriteSummary, MediaError> {
        if let Some((left, small, frame_size)) = self
            .audio
            .as_ref()
            .map(|a| (a.fifo.len() / a.channels, a.small_last_frame, a.frame_size))
        {
            if left > 0 {
                // A short last frame keeps the exact duration; encoders that can't take one
                // get silence to fill it.
                self.encode_audio(if small { left } else { frame_size })?;
            }
            let enc = self.audio.as_ref().expect("audio stream").enc.0;
            // SAFETY: a null frame starts draining.
            let r = unsafe { ffi::avcodec_send_frame(enc, ptr::null()) };
            if r < 0 {
                return Err(err("flush audio", r));
            }
            self.drain(true)?;
        }
        // SAFETY: a null frame starts draining.
        let r = unsafe { ffi::avcodec_send_frame(self.video.enc.0, ptr::null()) };
        if r < 0 {
            return Err(err("flush video", r));
        }
        self.drain(false)?;
        // SAFETY: the header was written; the trailer completes the file (and with fast start
        // moves the index to the front), then the file is closed.
        unsafe {
            let r = ffi::av_write_trailer(self.out.0);
            if r < 0 {
                return Err(err("write trailer", r));
            }
            let r = ffi::avio_closep(&mut (*self.out.0).pb);
            if r < 0 {
                return Err(err("close file", r));
            }
        }
        self.summary.bytes = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        Ok(self.summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_media::{ColorTags, RateControl, VideoEncoding};

    fn spec(w: u32, h: u32, depth: u8, chroma: ChromaSubsampling) -> WriterSpec {
        WriterSpec {
            container: Container::Mp4,
            video: VideoEncoding {
                codec: VideoCodec::Hevc,
                width: w,
                height: h,
                frame_rate: FrameRate::FPS_24,
                bit_depth: depth,
                chroma,
                color: ColorTags {
                    matrix: fc_media::MatrixCoefficients::Bt709,
                    primaries: fc_media::ColorPrimaries::Bt709,
                    transfer: fc_media::TransferCharacteristic::Bt709,
                    range: fc_media::ColorRange::Limited,
                },
                rate: RateControl::CodecDefined,
                keyframe_interval: 0,
            },
            audio: None,
            fast_start: false,
        }
    }

    /// Converts `pixels` as the writer does and returns the frame.
    fn convert(spec: &WriterSpec, pix: ffi::AVPixelFormat, pixels: &[u16]) -> OwnedFrame {
        let v = &spec.video;
        let mut scratch = Vec::new();
        let pixels = match gain_correction(v.color.range) {
            Some(g) => {
                apply_gain(pixels, &mut scratch, g, 2);
                &scratch[..]
            }
            None => pixels,
        };
        // Two threads, so slice boundaries are exercised as in the writer.
        let sws = scaler(spec, pix, 2).unwrap();
        let frame = OwnedFrame::alloc();
        // SAFETY: a frame sized for the conversion.
        unsafe {
            let f = &mut *frame.0;
            f.width = v.width as i32;
            f.height = v.height as i32;
            f.format = pix as i32;
            assert!(ffi::av_frame_get_buffer(frame.0, 0) >= 0);
        }
        scale_into(&sws, pixels, v.width, v.height, &frame).unwrap();
        frame
    }

    fn sample(frame: &OwnedFrame, plane: usize, index: usize, shift: u32) -> f64 {
        let f = frame.get();
        // SAFETY: reading inside row 0 of a plane.
        let v = unsafe { *(f.data[plane] as *const u16).add(index) };
        (v >> shift) as f64
    }

    /// BT.709 limited-range 10-bit code values for display RGB.
    fn ycbcr10(rgb: [f64; 3]) -> [f64; 3] {
        let y = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
        [
            64.0 + 876.0 * y,
            512.0 + 896.0 * (rgb[2] - y) / 1.8556,
            512.0 + 896.0 * (rgb[0] - y) / 1.5748,
        ]
    }

    fn picture(w: u32, h: u32, color: impl Fn(u32) -> [f64; 3]) -> Vec<u16> {
        (0..h)
            .flat_map(|_| {
                (0..w).flat_map(|x| {
                    let c = color(x).map(|v| (v * 65535.0).round() as u16);
                    [c[0], c[1], c[2], 65535]
                })
            })
            .collect::<Vec<_>>()
    }

    #[test]
    fn flat_colors_convert_with_bt709_limited_range() {
        for rgb in [
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [0.8, 0.7, 0.1],
            [0.25, 0.5, 0.75],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
        ] {
            let pic = picture(64, 16, |_| rgb);
            let want = ycbcr10(rgb);
            // P010: 10 bits in the high bits; chroma interleaved Cb, Cr.
            let f = convert(
                &spec(64, 16, 10, ChromaSubsampling::Cs420),
                ffi::AVPixelFormat::AV_PIX_FMT_P010LE,
                &pic,
            );
            let got = [
                sample(&f, 0, 20, 6),
                sample(&f, 1, 20, 6),
                sample(&f, 1, 21, 6),
            ];
            for c in 0..3 {
                assert!(
                    (got[c] - want[c]).abs() <= 0.6,
                    "P010 {rgb:?}: got {got:?}, want {want:?}"
                );
            }
            // Planar 4:2:2, 10 bits in the low bits.
            let f = convert(
                &spec(64, 16, 10, ChromaSubsampling::Cs422),
                ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE,
                &pic,
            );
            let got = [
                sample(&f, 0, 20, 0),
                sample(&f, 1, 10, 0),
                sample(&f, 2, 10, 0),
            ];
            for c in 0..3 {
                assert!(
                    (got[c] - want[c]).abs() <= 0.6,
                    "4:2:2 {rgb:?}: got {got:?}, want {want:?}"
                );
            }
            // NV12: 8 bits, chroma interleaved.
            let f = convert(
                &spec(64, 16, 8, ChromaSubsampling::Cs420),
                ffi::AVPixelFormat::AV_PIX_FMT_NV12,
                &pic,
            );
            let fr = f.get();
            // SAFETY: reading row 0 of each plane.
            let got = unsafe {
                [
                    *fr.data[0].add(20) as f64,
                    *fr.data[1].add(20) as f64,
                    *fr.data[1].add(21) as f64,
                ]
            };
            for c in 0..3 {
                let w8 = want[c] / 4.0;
                assert!(
                    (got[c] - w8).abs() <= 0.6,
                    "NV12 {rgb:?}: got {got:?}, want {:?}",
                    want.map(|v| v / 4.0)
                );
            }
        }
    }

    #[test]
    fn chroma_is_left_sited() {
        // Red up to column 8, blue from column 9. Left-sited chroma at luma column 8 filters
        // columns 7, 8 and 9 with weights 1/4, 1/2, 1/4: three quarters red, one quarter blue.
        // Center-sited chroma would give an even mix.
        let red = [1.0, 0.0, 0.0];
        let blue = [0.0, 0.0, 1.0];
        for (pix, depth, chroma, planar) in [
            (
                ffi::AVPixelFormat::AV_PIX_FMT_P010LE,
                10,
                ChromaSubsampling::Cs420,
                false,
            ),
            (
                ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE,
                10,
                ChromaSubsampling::Cs422,
                true,
            ),
        ] {
            let s = spec(32, 8, depth, chroma);
            let f = convert(
                &s,
                pix,
                &picture(32, 8, |x| if x <= 8 { red } else { blue }),
            );
            let (r, b) = (ycbcr10(red), ycbcr10(blue));
            let want_cr = 0.75 * r[2] + 0.25 * b[2];
            let got_cr = if planar {
                sample(&f, 2, 4, 0)
            } else {
                sample(&f, 1, 4 * 2 + 1, 6)
            };
            assert!(
                (got_cr - want_cr).abs() <= 1.0,
                "{pix:?}: Cr {got_cr}, want {want_cr}"
            );
        }
    }
}
