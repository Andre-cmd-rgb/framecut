//! Writing MP4 and MOV files: RGB to Y′CbCr conversion, video and AAC encoding, muxing.
//!
//! Pictures arrive as 16-bit RGBA. `swscale` converts them to the encoder's layout with the
//! tagged matrix (BT.709 for SDR delivery) and range, computing chroma for every pixel and
//! filtering it down to left-sited 4:2:0 or 4:2:2, the siting H.264, HEVC and ProRes
//! assume. The stream and the container carry the same color tags.

use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Instant;

use fc_core::{Rational, Rounding, Time, TimeBase};
use fc_media::{
    AudioCodec, ChromaSubsampling, Container, EncodePreferences, EncoderInfo, MediaError,
    MediaWriter, Rgba16Picture, VideoCodec, VideoEncoding, WriteSummary, WriterInfo, WriterSpec,
    WriterTimes,
};
use ffmpeg_next::ffi;

use crate::convert;
use crate::encode::{self, CodecCtx, Dict, Packet, pix_name};
use crate::frames::OwnedFrame;
use crate::gain::GainPool;
use crate::{AVERROR_EAGAIN, PROVIDER, av_err, c_path, ff_err};

/// Most pictures kept for the encoder at once. Encoders hold on to the pictures they were
/// given (frame threads, look-ahead), so the writer converts into a picture they don't use;
/// beyond this many it waits by copying instead of growing.
const MAX_PICTURES: usize = 16;

/// The most the index of an MP4 or MOV file takes for one packet, in bytes: its size (4), place
/// (8), chunk (12), duration (8), delay (8), whether it can be sought to (4 and 4) and what
/// depends on it (1).
const INDEX_ENTRY: i64 = 49;

/// The most the rest of the index takes, besides the encoders' headers: a few descriptions,
/// about 2 KB.
const INDEX_REST: i64 = 64 << 10;

/// How much a file opened for a number of pictures takes.
#[derive(Debug, Clone, Copy)]
struct Room {
    pictures: u64,
    /// Samples per channel: as long as the pictures, and at most an encoder frame more.
    sound: u64,
    /// Bytes for the index, if they can be kept free at the front.
    index: Option<i32>,
}

impl Room {
    fn new(pictures: u64, v: &VideoEncoding, audio: Option<&AudioOut>, headers: i64) -> Room {
        let count = i64::try_from(pictures).ok();
        let (mut sound, mut packets) = (0, count);
        if let Some(a) = audio {
            let samples = count.and_then(|n| {
                let end = Time::from_ticks(1, v.frame_rate.as_time_base())
                    .checked_scale(Rational::from_int(n))
                    .ok()?;
                convert::ticks(end, a.tb, Rounding::Up)
            });
            let frame = a.frame_size as i64;
            sound = samples.map_or(u64::MAX, |s| (s + frame) as u64);
            // The encoder starts with a frame of its own and may end with one.
            packets = packets
                .zip(samples)
                .and_then(|(p, s)| p.checked_add(s / frame + 4));
        }
        let index = packets
            .and_then(|p| {
                p.checked_mul(INDEX_ENTRY)?
                    .checked_add(INDEX_REST + headers)
            })
            .and_then(|bytes| i32::try_from(bytes).ok());
        Room {
            pictures,
            sound,
            index,
        }
    }
}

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

/// How every picture handed to the encoder is described.
#[derive(Clone, Copy)]
struct PictureFormat {
    width: i32,
    height: i32,
    pix: ffi::AVPixelFormat,
    range: ffi::AVColorRange,
    primaries: ffi::AVColorPrimaries,
    transfer: ffi::AVColorTransferCharacteristic,
    matrix: ffi::AVColorSpace,
}

impl PictureFormat {
    /// A new picture buffer in this format, tagged like the stream.
    fn alloc(&self) -> Result<OwnedFrame, MediaError> {
        let frame = OwnedFrame::alloc();
        // SAFETY: a fresh frame, described and then given buffers.
        unsafe {
            let f = &mut *frame.0;
            f.width = self.width;
            f.height = self.height;
            f.format = self.pix as i32;
            f.color_range = self.range;
            f.color_primaries = self.primaries;
            f.color_trc = self.transfer;
            f.colorspace = self.matrix;
            f.chroma_location = ffi::AVChromaLocation::AVCHROMA_LOC_LEFT;
            // Shown for one frame period (the encoder's time base is the frame rate).
            f.duration = 1;
            let r = ffi::av_frame_get_buffer(frame.0, 0);
            if r < 0 {
                return Err(err("picture buffer", r));
            }
        }
        Ok(frame)
    }
}

struct VideoOut {
    enc: CodecCtx,
    stream: i32,
    sws: Scaler,
    format: PictureFormat,
    /// Picture buffers; the encoder may still hold some of them.
    pictures: Vec<OwnedFrame>,
    tb: TimeBase,
    width: u32,
    height: u32,
    last_pts: Option<i64>,
    /// The picture scaled by [`GAIN_CORRECTION`].
    scratch: Vec<u16>,
    /// Threads that scale pictures, started with the first RGB picture.
    gain: Option<GainPool>,
    /// Threads that convert pictures; `sws` and `gain` are made for them.
    threads: u16,
    encoding: VideoEncoding,
    coefficients: i32,
}

/// Index of a picture buffer in `pictures` the encoder no longer holds, to convert the next
/// picture into. The encoder keeps references to pictures it hasn't finished with (frame
/// threads, look-ahead); writing into one of those would need a copy of the whole picture
/// first, so another buffer is used, up to [`MAX_PICTURES`].
fn free_picture(
    pictures: &mut Vec<OwnedFrame>,
    format: &PictureFormat,
) -> Result<usize, MediaError> {
    // SAFETY: valid frames.
    let free =
        (0..pictures.len()).find(|&i| unsafe { ffi::av_frame_is_writable(pictures[i].0) } != 0);
    match free {
        Some(i) => Ok(i),
        None if pictures.len() < MAX_PICTURES => {
            pictures.push(format.alloc()?);
            Ok(pictures.len() - 1)
        }
        None => {
            // SAFETY: valid frame; copies it away from the encoder's reference.
            let r = unsafe { ffi::av_frame_make_writable(pictures[0].0) };
            if r < 0 {
                return Err(err("picture buffer", r));
            }
            Ok(0)
        }
    }
}

/// From 16-bit RGB, `swscale` builds limited-range Y′CbCr in a 16-bit intermediate whose
/// offset is right (16·256) but whose gain is scaled to the full 16-bit code range
/// (219·65535/255 instead of 219·256), then shifts down to the output depth. White lands at
/// 943 instead of 940 at 10 bits (236 instead of 235 at 8) and chroma gains are 0.4% too
/// large. Scaling the RGB input by 65280/65535 gives exact BT.709 code values: the
/// conversion is linear and the offsets are already right. Full range goes through the same
/// intermediate and then expands it, so it needs the same correction (without it mid-gray
/// lands 0.5% high and white clips). Checked in the unit tests below.
/// 65280/65535 in 1/65536 units.
const GAIN_CORRECTION: u32 = (65280u64 * 65536 / 65535) as u32;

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
            // A failed start can leave a reference to `src` (and so to `pixels`) behind.
            ffi::sws_frame_end(sws.0);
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

struct AudioOut {
    enc: CodecCtx,
    stream: i32,
    /// One sample.
    tb: TimeBase,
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
    /// Packets of pictures written so far, one per picture.
    video_packets: u64,
    room: Option<Room>,
    /// The first failure after which the file can't be complete. Nothing is written after it
    /// and [`MediaWriter::finish`] fails: it would close a file that lacks a part.
    failed: Option<String>,
    /// Where writing pictures and sound took its time so far.
    times: WriterTimes,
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

/// The failure `code` of the file at `path`, with the kinds a person can do something about.
fn file_error(path: &Path, code: i32) -> MediaError {
    use ffmpeg_next::util::error::{EACCES, EFBIG, ENOSPC};
    use std::io::ErrorKind;
    let kind = match code {
        c if c == ffi::AVERROR(ENOSPC) => ErrorKind::StorageFull,
        c if c == ffi::AVERROR(EFBIG) => ErrorKind::FileTooLarge,
        c if c == ffi::AVERROR(EACCES) => ErrorKind::PermissionDenied,
        _ => ErrorKind::Other,
    };
    MediaError::Io {
        path: path.to_path_buf(),
        source: std::io::Error::new(kind, av_err(code)),
    }
}

/// The muxer failed with `code` during `context`: the file's own failure, when there is one.
fn mux_error(out: &Output, path: &Path, context: &str, code: i32) -> MediaError {
    // SAFETY: an open muxer; `pb` is null or its I/O context.
    match unsafe { (*out.0).pb.as_ref() } {
        Some(pb) if pb.error < 0 => file_error(path, pb.error),
        _ => err(context, code),
    }
}

/// Conversion to `pix` with the matrix `coefficients`, one of `swscale`'s tables. The pictures
/// don't depend on `threads`.
fn scaler(
    v: &VideoEncoding,
    pix: ffi::AVPixelFormat,
    coefficients: i32,
    threads: u16,
) -> Result<Scaler, MediaError> {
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
        let table = ffi::sws_getCoefficients(coefficients);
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
        let (options, malformed) = crate::encoder_options_from_env();
        FfmpegWriter::create_with(path, spec, prefs, &options, &malformed)
    }

    /// [`FfmpegWriter::create`] with the encoder options of the environment: the ones to set
    /// and the entries that were no options.
    fn create_with(
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
        encoder_options: &[(String, String)],
        malformed: &[String],
    ) -> Result<FfmpegWriter, MediaError> {
        let v = &spec.video;
        let Some(coefficients) = encode::sws_matrix(&v.color) else {
            return Err(MediaError::Unsupported(format!(
                "converting pictures with the matrix {:?}",
                v.color.matrix
            )));
        };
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
        let c_path = c_path(path)?;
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

        let opened =
            encode::open_encoder(cand, v, threads, global, encoder_options).map_err(|reason| {
                MediaError::PathUnavailable {
                    path: "video encoder",
                    reason: format!("{}: {reason}", cand.name),
                }
            })?;
        let encode::OpenEncoder {
            ctx: venc,
            pix,
            options,
            unused,
        } = opened;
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
        let headers = [Some(&venc), audio.as_ref().map(|a| &a.enc)];
        // SAFETY: open encoders.
        let headers = headers
            .into_iter()
            .flatten()
            .map(|c| unsafe { (*c.0).extradata_size });
        let headers = headers.map(i64::from).sum();
        let room = prefs
            .pictures
            .map(|n| Room::new(n, v, audio.as_ref(), headers));

        let sws = scaler(v, pix, coefficients, threads)?;
        let format = PictureFormat {
            width: v.width as i32,
            height: v.height as i32,
            pix,
            range: encode::range(v.color.range),
            primaries: encode::primaries(&v.color.primaries),
            transfer: encode::transfer(&v.color.transfer),
            matrix: encode::matrix(&v.color.matrix),
        };
        let first_picture = format.alloc()?;

        // SAFETY: a table lookup for the muxer and codec set above.
        let holds = unsafe {
            ffi::avformat_query_codec((*oc).oformat, (*venc.0).codec_id, ffi::FF_COMPLIANCE_NORMAL)
        };
        if holds == 0 {
            return Err(MediaError::Unsupported(format!(
                "{} in {} files",
                v.codec,
                match spec.container {
                    Container::Mp4 => "MP4",
                    Container::Mov => "MOV",
                }
            )));
        }

        // SAFETY: opening the file into the muxer's I/O context, then writing the header.
        unsafe {
            let r = ffi::avio_open(&mut (*oc).pb, c_path.as_ptr(), ffi::AVIO_FLAG_WRITE);
            if r < 0 {
                return Err(file_error(path, r));
            }
            let mut opts = Dict::new();
            match room.and_then(|r| r.index) {
                Some(bytes) if spec.fast_start => opts.set("moov_size", &bytes.to_string()),
                None if spec.fast_start => opts.set("movflags", "+faststart"),
                _ => {}
            }
            let r = ffi::avformat_write_header(oc, &mut opts.0);
            if r < 0 {
                return Err(mux_error(&out, path, "write header", r));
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
            encoder_options: options,
            warnings: unused
                .iter()
                .map(|(k, v)| format!("{} did not use the option {k}={v}", cand.name))
                .chain(malformed.iter().map(|e| {
                    format!(
                        "ignored {e} in {}: not KEY=VALUE",
                        crate::ENCODER_OPTIONS_ENV
                    )
                }))
                .collect(),
        };
        Ok(FfmpegWriter {
            video: VideoOut {
                enc: venc,
                stream: vstream,
                sws,
                format,
                pictures: vec![first_picture],
                tb: v.frame_rate.as_time_base(),
                width: v.width,
                height: v.height,
                last_pts: None,
                scratch: Vec::new(),
                gain: None,
                threads,
                encoding: v.clone(),
                coefficients,
            },
            audio,
            pkt: Packet::alloc(),
            out,
            path: path.to_path_buf(),
            info,
            summary: WriteSummary::default(),
            video_packets: 0,
            room,
            failed: None,
            times: WriterTimes::default(),
        })
    }

    /// Moves every packet the encoder has ready into the muxer. For video, the time spent
    /// taking packets and writing them is added to `drain` and `mux`.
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
                let t = Instant::now();
                let r = ffi::avcodec_receive_packet(enc, self.pkt.0);
                if !audio {
                    self.times.drain += t.elapsed();
                }
                if r == AVERROR_EAGAIN || r == ffi::AVERROR_EOF {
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
                if !audio && (*self.pkt.0).duration <= 0 {
                    // Encoders with a delay (B-frames, hardware queues) don't always carry
                    // picture durations through. The muxer times every sample but the last
                    // from the next one's timestamp; the last one needs this, or the file
                    // ends a frame early. The time base is one frame.
                    (*self.pkt.0).duration = 1;
                }
                let st = *(*self.out.0).streams.add(stream as usize);
                ffi::av_packet_rescale_ts(self.pkt.0, (*enc).time_base, (*st).time_base);
                (*self.pkt.0).stream_index = stream;
                let t = Instant::now();
                let r = ffi::av_interleaved_write_frame(self.out.0, self.pkt.0);
                if !audio {
                    self.times.mux += t.elapsed();
                }
                if r < 0 {
                    return Err(mux_error(&self.out, &self.path, "write packet", r));
                }
                self.video_packets += u64::from(!audio);
            }
        }
    }

    /// Fails when writing has failed before.
    fn unbroken(&self) -> Result<(), MediaError> {
        match &self.failed {
            None => Ok(()),
            Some(why) => Err(ff_err("the file is incomplete", why)),
        }
    }

    /// `result` of writing something, remembered when it failed.
    fn wrote(&mut self, result: Result<(), MediaError>) -> Result<(), MediaError> {
        if let Err(e) = &result {
            self.failed = Some(e.to_string());
        }
        result
    }

    /// Converts and encodes a picture whose size was checked, shown from `ticks`.
    fn encode_picture(&mut self, ticks: i64, pixels: &[u16]) -> Result<(), MediaError> {
        let v = &mut self.video;
        // Finding a free picture copies one away from the encoder when all are held.
        let t = Instant::now();
        let i = free_picture(&mut v.pictures, &v.format)?;
        let threads = v.threads;
        v.gain.get_or_insert_with(|| GainPool::new(threads)).apply(
            pixels,
            &mut v.scratch,
            GAIN_CORRECTION,
        );
        let pixels = &v.scratch[..];
        let t1 = Instant::now();
        self.times.prepare += t1 - t;
        let frame = &v.pictures[i];
        scale_into(&v.sws, pixels, v.width, v.height, frame)?;
        let t2 = Instant::now();
        self.times.convert += t2 - t1;
        // SAFETY: a converted frame for an open encoder, which takes its own reference.
        unsafe {
            (*frame.0).pts = ticks;
            let r = ffi::avcodec_send_frame(v.enc.0, frame.0);
            self.times.submit += t2.elapsed();
            if r < 0 {
                return Err(err("encode video", r));
            }
        }
        self.summary.video_frames += 1;
        self.drain(false)
    }

    /// Encodes every whole encoder frame of the audio queue.
    fn encode_queued_audio(&mut self) -> Result<(), MediaError> {
        while let Some(a) = &self.audio
            && a.fifo.len() >= a.frame_size * a.channels
        {
            let n = a.frame_size;
            self.encode_audio(n)?;
        }
        Ok(())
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
        // Without noise shaping over time (TNS): FFmpeg 9.1's gets some moments of high tones
        // and voices badly wrong, and attacks are as clean without it (short blocks keep
        // the noise off what comes before them).
        let r = ffi::av_opt_set_int(c.priv_data, c"aac_tns".as_ptr(), 0, 0);
        if r < 0 {
            return Err(err("set up AAC encoder", r));
        }
        // At a bit rate held on average (ABR), not in every moment: what differs between left
        // and right (rooms, stereo music) is otherwise dropped where it is soft, however many
        // bits there are.
        let r = ffi::av_opt_set(c.priv_data, c"aac_rc".as_ptr(), c"abr".as_ptr(), 0);
        if r < 0 {
            return Err(err("set up AAC encoder", r));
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
            tb: TimeBase::new(1, a.format.sample_rate.max(1).into()),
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
        self.unbroken()?;
        let v = &self.video;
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
        let ticks = convert::ticks(pts, v.tb, Rounding::Nearest)
            .filter(|&t| t >= 0)
            .ok_or_else(|| {
                MediaError::Unsupported(format!("video time {pts} is not in the file"))
            })?;
        if v.last_pts.is_some_and(|last| ticks <= last) {
            return Err(MediaError::Unsupported(format!(
                "video time {pts} does not advance by a frame"
            )));
        }
        if let Some(room) = self.room
            && self.summary.video_frames >= room.pictures
        {
            return Err(MediaError::Unsupported(format!(
                "the file was opened for {} pictures",
                room.pictures
            )));
        }
        let pixels = &picture.pixels[..row * v.height as usize];
        self.video.last_pts = Some(ticks);
        let result = self.encode_picture(ticks, pixels);
        self.wrote(result)
    }

    fn write_audio(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        self.unbroken()?;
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
        let total = self.summary.audio_frames + (samples.len() / a.channels) as u64;
        if self.room.is_some_and(|r| total > r.sound) {
            return Err(MediaError::Unsupported(
                "sound longer than the pictures the file was opened for".into(),
            ));
        }
        a.fifo.extend_from_slice(samples);
        self.summary.audio_frames = total;
        let t = Instant::now();
        let result = self.encode_queued_audio();
        self.times.audio += t.elapsed();
        self.wrote(result)
    }

    fn set_threads(&mut self, threads: u16) {
        let v = &mut self.video;
        let threads = threads.max(1);
        if threads == v.threads {
            return;
        }
        // One can't be made only when memory is out: then the one there is goes on.
        if let Ok(sws) = scaler(&v.encoding, v.format.pix, v.coefficients, threads) {
            v.sws = sws;
            // Its threads start with the next picture.
            v.gain = None;
            v.threads = threads;
        }
    }

    fn finish(mut self: Box<Self>) -> Result<WriteSummary, MediaError> {
        self.unbroken()?;
        // Flushing is timed by the caller as a whole.
        self.summary.times = self.times;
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
        // Encoders may leave out pictures to keep their bitrate, unless told not to.
        let (given, written) = (self.summary.video_frames, self.video_packets);
        if written != given {
            return Err(ff_err(
                "encode video",
                format!(
                    "{} made {written} pictures of {given}",
                    self.info.video_encoder.name
                ),
            ));
        }
        // SAFETY: the header was written; the trailer completes the file (and with fast start
        // moves the index to the front, unless it has its room there), then the file is closed.
        unsafe {
            let r = ffi::av_write_trailer(self.out.0);
            if r < 0 {
                return Err(mux_error(&self.out, &self.path, "write trailer", r));
            }
            let r = ffi::avio_closep(&mut (*self.out.0).pb);
            if r < 0 {
                return Err(file_error(&self.path, r));
            }
        }
        let file = std::fs::metadata(&self.path).map_err(|source| MediaError::Io {
            path: self.path.clone(),
            source,
        })?;
        self.summary.bytes = file.len();
        Ok(self.summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_media::{AudioEncoding, AudioFormat, ColorTags, HardwarePreference, RateControl};

    use crate::testutil::TempFile;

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
        GainPool::new(2).apply(pixels, &mut scratch, GAIN_CORRECTION);
        let pixels = &scratch[..];
        // Two threads, so slice boundaries are exercised as in the writer.
        let coefficients = encode::sws_matrix(&v.color).unwrap();
        let sws = scaler(v, pix, coefficients, 2).unwrap();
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

    #[test]
    fn white_lands_on_nominal_peak_without_clipping() {
        // The gain correction maps input white (65535) to exactly 940 at 10 bits: the top of
        // the nominal range, so nothing in range clips, and the input format can't carry
        // super-whites. One code below white stays one step below.
        let s = spec(64, 16, 10, ChromaSubsampling::Cs420);
        for (v, want) in [
            (65535u16, 940.0),
            (65535 - 64, 939.0),
            (0, 64.0),
            (64, 65.0),
        ] {
            let pic: Vec<u16> = (0..64 * 16).flat_map(|_| [v, v, v, 65535]).collect();
            let f = convert(&s, ffi::AVPixelFormat::AV_PIX_FMT_P010LE, &pic);
            let y = sample(&f, 0, 20, 6);
            let want_y = 64.0 + 876.0 * f64::from(v) / 65535.0;
            assert!((y - want_y).abs() <= 0.5, "input {v}: Y {y}, want {want_y}");
            assert!(
                (y - want).abs() <= 0.5,
                "input {v}: Y {y}, want about {want}"
            );
            assert_eq!(sample(&f, 1, 20, 6), 512.0, "neutral chroma for {v}");
        }
    }

    #[test]
    fn full_range_reaches_both_ends() {
        // Full range: Y' = 1023·Y, Cb = 512 + 1023·Pb (BT.709 equations, H.273 range 1).
        let full10 = |rgb: [f64; 3]| {
            let y = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
            [
                1023.0 * y,
                (512.0 + 1023.0 * (rgb[2] - y) / 1.8556).min(1023.0),
                (512.0 + 1023.0 * (rgb[0] - y) / 1.5748).min(1023.0),
            ]
        };
        let mut s = spec(64, 16, 10, ChromaSubsampling::Cs420);
        s.video.color.range = fc_media::ColorRange::Full;
        for rgb in [
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [0.5, 0.5, 0.5],
            [0.8, 0.7, 0.1],
            [0.25, 0.5, 0.75],
        ] {
            let f = convert(
                &s,
                ffi::AVPixelFormat::AV_PIX_FMT_P010LE,
                &picture(64, 16, |_| rgb),
            );
            let got = [
                sample(&f, 0, 20, 6),
                sample(&f, 1, 20, 6),
                sample(&f, 1, 21, 6),
            ];
            let want = full10(rgb);
            for c in 0..3 {
                assert!(
                    (got[c] - want[c]).abs() <= 1.0,
                    "full range {rgb:?}: got {got:?}, want {want:?}"
                );
            }
        }
    }

    #[test]
    fn other_matrices_convert_with_their_own_weights() {
        use fc_media::MatrixCoefficients as M;
        for (matrix, kr, kb) in [(M::Bt601, 0.299, 0.114), (M::Bt2020Ncl, 0.2627, 0.0593)] {
            let mut s = spec(64, 16, 10, ChromaSubsampling::Cs420);
            s.video.color.matrix = matrix.clone();
            for rgb in [[1.0, 1.0, 1.0], [0.8, 0.7, 0.1], [0.0, 0.0, 1.0]] {
                let y = kr * rgb[0] + (1.0 - kr - kb) * rgb[1] + kb * rgb[2];
                let want = [
                    64.0 + 876.0 * y,
                    512.0 + 896.0 * (rgb[2] - y) / (2.0 * (1.0 - kb)),
                    512.0 + 896.0 * (rgb[0] - y) / (2.0 * (1.0 - kr)),
                ];
                let p010 = ffi::AVPixelFormat::AV_PIX_FMT_P010LE;
                let f = convert(&s, p010, &picture(64, 16, |_| rgb));
                let got = [(0, 20), (1, 20), (1, 21)].map(|(plane, i)| sample(&f, plane, i, 6));
                for c in 0..3 {
                    assert!(
                        (got[c] - want[c]).abs() <= 1.0,
                        "{matrix:?} {rgb:?}: got {got:?}, want {want:?}"
                    );
                }
            }
        }
    }

    /// A small H.264 file with sound, or `None` (with a note) without the encoder.
    fn open(name: &str, options: &[(&str, &str)]) -> Option<(TempFile, Box<FfmpegWriter>)> {
        crate::init();
        let mut s = spec(64, 64, 8, ChromaSubsampling::Cs420);
        s.video.codec = VideoCodec::H264;
        s.video.rate = RateControl::Vbr {
            average_bps: 10_000,
            peak_bps: 20_000,
        };
        s.audio = Some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: AudioFormat::STEREO_48K,
            bitrate: 128_000,
        });
        let prefs = EncodePreferences {
            hardware: HardwarePreference::Avoid,
            ..Default::default()
        };
        let options: Vec<(String, String)> = options
            .iter()
            .map(|&(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let file = TempFile::new(name);
        match FfmpegWriter::create_with(&file, &s, &prefs, &options, &[]) {
            Ok(w) => Some((file, Box::new(w))),
            Err(MediaError::PathUnavailable { reason, .. }) => {
                eprintln!("skipping: {reason}");
                None
            }
            Err(e) => panic!("{e}"),
        }
    }

    /// Writes picture `n`: noise, which takes many bits.
    fn write_noise(w: &mut FfmpegWriter, n: i64) -> Result<(), MediaError> {
        let mut state = n as u32 * 77 + 1;
        let pixels: Vec<u16> = (0..64 * 64 * 4)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u16
            })
            .collect();
        let picture = Rgba16Picture {
            width: 64,
            height: 64,
            pixels: &pixels,
        };
        w.write_video(FrameRate::FPS_24.time_of_frame(n), picture)
    }

    /// The threads pictures are converted with change nothing in the file.
    #[test]
    fn the_file_is_the_same_whatever_threads_converted_its_pictures() {
        let written = |threads: &[u16]| {
            let (file, mut w) = open("threads.mp4", &[])?;
            for n in 0..24 {
                if let Some(&threads) = threads.get(n as usize / 4) {
                    w.set_threads(threads);
                    assert_eq!(w.video.threads, threads.max(1));
                }
                write_noise(&mut w, n).unwrap();
            }
            w.write_audio(&[0.1; 2 * 48_000]).unwrap();
            w.finish().unwrap();
            Some(std::fs::read(&*file).unwrap())
        };
        assert!(written(&[]) == written(&[3, 1, 7, 7, 0, 2]));
    }

    #[test]
    fn a_file_that_lacks_something_is_never_finished() {
        let Some((_file, mut w)) = open("lacks-sound.mp4", &[]) else {
            return;
        };
        write_noise(&mut w, 0).unwrap();
        w.write_audio(&[0.1; 2048]).unwrap();
        // The encoder refuses these samples, and only these.
        let first = w
            .write_audio(&[f32::NAN; 2 * 4096])
            .unwrap_err()
            .to_string();
        assert!(first.contains("encode audio"), "{first}");
        for later in [
            w.write_audio(&[0.1; 2048]).unwrap_err(),
            write_noise(&mut w, 1).unwrap_err(),
            w.finish().unwrap_err(),
        ] {
            assert!(later.to_string().contains(&first), "{later}");
        }
    }

    #[test]
    fn pictures_an_encoder_leaves_out_are_missed() {
        let skips = [("allow_skip_frames", "1"), ("rc_mode", "bitrate")];
        let Some((_file, mut w)) = open("skips.mp4", &skips) else {
            return;
        };
        for n in 0..48 {
            write_noise(&mut w, n).unwrap();
        }
        let e = w.finish().unwrap_err().to_string();
        assert!(e.contains("pictures of 48"), "{e}");
    }

    #[test]
    fn a_full_disk_says_so() {
        let Some((_file, mut w)) = open("full.mp4", &[]) else {
            return;
        };
        write_noise(&mut w, 0).unwrap();
        // SAFETY: our open file; what FFmpeg notes when a write fails.
        unsafe {
            let full = ffi::AVERROR(ffmpeg_next::util::error::ENOSPC);
            (*(*w.out.0).pb).error = full;
        }
        // Pictures wait for the sound that belongs before them.
        let e = (1..48)
            .find_map(|n| {
                let sound = w.write_audio(&[0.1; 2 * 2000]);
                sound.and_then(|()| write_noise(&mut w, n)).err()
            })
            .expect("the disk is full");
        let MediaError::Io { source, .. } = &e else {
            panic!("{e}");
        };
        assert_eq!(source.kind(), std::io::ErrorKind::StorageFull);
        assert!(w.finish().is_err());
    }

    #[test]
    fn a_file_that_is_gone_is_an_error() {
        let Some((file, mut w)) = open("gone.mp4", &[]) else {
            return;
        };
        write_noise(&mut w, 0).unwrap();
        // Windows doesn't let go of open files.
        if std::fs::remove_file(&*file).is_ok() {
            let e = w.finish().unwrap_err();
            assert!(matches!(e, MediaError::Io { .. }), "{e}");
        }
    }
}
