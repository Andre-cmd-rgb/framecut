//! Video decoding sessions.
//!
//! Decoding can be cancelled through a [`DecodeControl`]: between packet reads, sends and
//! receives, through the preroll to a seek target and its backward retries, and inside
//! blocking reads through FFmpeg's I/O interrupt callback. Cancelling loses nothing: the
//! session remembers where it stopped (the preroll's progress, a seek still to be made, an
//! input to reopen after an interrupted read) and goes on from there with the next call.

use std::ffi::{c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use fc_core::{Rational, Rounding, Time, TimeBase};
use fc_media::{
    DamagePolicy, DecodeControl, DecodeCounters, DecodePath, DecodePreferences, FrameData,
    HardwarePreference, MediaError, Rect, VideoFrame, VideoSession, VideoSessionInfo,
};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::{Mut as _, Ref as _};

use crate::convert::{self, NOPTS, cstr};
use crate::damage::{self, PacketTag, PictureWatch, Reading};
use crate::frames::{FfmpegCpuFrame, FfmpegHwFrame, OwnedFrame};
use crate::hw::{self, DeviceKey, FormatKey, HwDevice, HwDeviceKind};
use crate::{
    AVERROR_EAGAIN, PROVIDER, av_err, discard_other_streams, ff_err, open_input_for_decoding_with,
    read_packet,
};

/// What FFmpeg's I/O interrupt callback checks during a cancellable call: the generation
/// counter of that call's control and the value it must keep. Owned by whoever opens the
/// inputs, at a stable address (boxed) that outlives them; only atomics are read.
#[derive(Debug, Default)]
pub(crate) struct Interrupt {
    /// Null outside cancellable calls.
    generation: AtomicPtr<AtomicU64>,
    expected: AtomicU64,
}

impl Interrupt {
    pub(crate) fn callback(&self) -> ffi::AVIOInterruptCB {
        ffi::AVIOInterruptCB {
            callback: Some(interrupted),
            opaque: self as *const Interrupt as *mut c_void,
        }
    }
}

/// FFmpeg's I/O interrupt callback: non-zero once the call in progress is cancelled. FFmpeg
/// calls it on the thread doing the I/O.
unsafe extern "C" fn interrupted(opaque: *mut c_void) -> c_int {
    // SAFETY: `opaque` is the session's boxed `Interrupt`, which outlives its inputs.
    let i = unsafe { &*(opaque as *const Interrupt) };
    let generation = i.generation.load(Ordering::Acquire);
    if generation.is_null() {
        return 0;
    }
    // SAFETY: set only while a call holds the control, and so its counter, alive.
    let now = unsafe { (*generation).load(Ordering::Acquire) };
    c_int::from(now != i.expected.load(Ordering::Acquire))
}

/// Lets `control` interrupt FFmpeg's I/O until dropped.
pub(crate) struct Armed(*const Interrupt);

impl Armed {
    pub(crate) fn new(interrupt: &Interrupt, control: &DecodeControl) -> Armed {
        if let Some((generation, expected)) = control.watch() {
            interrupt.expected.store(expected, Ordering::Release);
            interrupt.generation.store(
                generation as *const AtomicU64 as *mut AtomicU64,
                Ordering::Release,
            );
        }
        Armed(interrupt)
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        // SAFETY: the session's boxed `Interrupt`, alive for the call that armed it.
        unsafe {
            (*self.0)
                .generation
                .store(ptr::null_mut(), Ordering::Release)
        };
    }
}

/// How far the preroll to a seek target got, kept across a cancelled call.
#[derive(Debug, Default)]
struct Preroll {
    /// The last frame at or before the target so far.
    last: Option<VideoFrame>,
    /// The earliest first frame a seek landed on, and how often it went back (see
    /// [`FfmpegVideoSession::next_frame`]).
    landed: Option<Time>,
    retries: u32,
}

/// Damaged packets or frames skipped in a row before decoding gives up. A truncated file or a
/// few corrupt frames shouldn't stop playback or an export; a file that is all damage should.
const MAX_SKIPPED: u32 = 32;

/// Extra seeks to an earlier keyframe when a seek lands after its target (see
/// [`FfmpegVideoSession::next_frame`]).
const MAX_SEEK_RETRIES: u32 = 3;

/// How far ahead of a seek cut short a new target may be for the seek to go on toward it
/// rather than start over: as far as the engine's cursor decodes through rather than seek.
const GO_ON_AHEAD: Rational = Rational::from_int(2);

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
    /// What the context's `opaque` points at, so declared after it (it is dropped first).
    /// More than the packets the decoder's threads can hold.
    tags: Box<[PacketTag]>,
}

impl Decoder {
    fn ptr(&mut self) -> *mut ffi::AVCodecContext {
        // SAFETY: the context lives as long as `inner`.
        unsafe { self.inner.as_mut_ptr() }
    }

    /// Points the context's `opaque` at tag `i`, for the packet sent next.
    fn tag_packets(&mut self, i: usize) {
        if let Some(tag) = self.tags.get(i) {
            let tag = tag as *const PacketTag as *mut c_void;
            // SAFETY: an open context; the tags outlive it.
            unsafe { (*self.ptr()).opaque = tag };
        }
    }
}

/// What a session that reports damage keeps track of.
struct Strict {
    pictures: PictureWatch,
    reading: Reading,
}

impl Strict {
    fn new(decoder: &mut Decoder) -> Strict {
        Strict {
            // SAFETY: an open context.
            pictures: PictureWatch::new(unsafe { &*decoder.ptr() }),
            reading: Reading::default(),
        }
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
    /// Progress toward `seek_target`.
    preroll: Preroll,
    pending: Option<VideoFrame>,
    packet: ffmpeg_next::Packet,
    /// Parameter sets of a newly switched-in source, sent with its first packet.
    new_extradata: Option<Vec<u8>>,
    /// Packets sent and pictures received so far, for traces.
    counters: DecodeCounters,
    /// Where the demuxer must be moved (stream ticks) before decoding on: a seek asked for,
    /// or one a cancellation cut short.
    reposition: Option<i64>,
    /// A read was interrupted half way: the input is reopened before decoding on.
    broken: bool,
    /// The last frame returned, and frames at or before `skip_through` are not returned
    /// again (after the input was reopened in the middle of sequential reading).
    last_pts: Option<Time>,
    skip_through: Option<Time>,
    /// With [`DamagePolicy::Report`]: finds damage. A picture that came out after some is
    /// `held` while the damage is reported.
    strict: Option<Strict>,
    held: Option<OwnedFrame>,
    /// Declared after `input`, which closes first: its I/O may call the interrupt callback.
    interrupt: Box<Interrupt>,
    /// Tests: cancel through this counter after so many more decoded pictures.
    #[cfg(test)]
    cancel_after: Option<(u32, Arc<AtomicU64>)>,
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
    let mut hw_format = ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32;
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
                    hw_format = kind.pixel_format() as i32;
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
    let tags: Box<[PacketTag]> = (0..damage::tags_for(threads))
        .map(|_| PacketTag::new(hw_format))
        .collect();
    // SAFETY: the context is not open yet. The tags outlive it: it is dropped before them,
    // here when opening fails and in the `Decoder` otherwise.
    unsafe { (*raw).opaque = &raw const tags[0] as *mut c_void };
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
            tags,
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
        ::log::warn!(
            "hardware decoders can't use the renderer's GPU device ({why}); \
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
        let interrupt = Box::new(Interrupt::default());
        let mut input = open_input_for_decoding_with(path, Some(interrupt.callback()))?;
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
        let (mut decoder, reason) = open_decoder(&input, index, prefs, try_hw)?;
        if prefs.hardware == HardwarePreference::Require && decoder.hw.is_none() {
            return Err(MediaError::PathUnavailable {
                path: "hardware decode",
                reason: reason.unwrap_or_else(|| "no device".into()),
            });
        }
        let info = session_info(&decoder, prefs.keep_on_gpu, reason);
        let strict = (prefs.damage == DamagePolicy::Report).then(|| Strict::new(&mut decoder));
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
            preroll: Preroll::default(),
            pending: None,
            packet: ffmpeg_next::Packet::empty(),
            new_extradata: None,
            counters: DecodeCounters::default(),
            reposition: None,
            broken: false,
            last_pts: None,
            skip_through: None,
            strict,
            held: None,
            interrupt,
            #[cfg(test)]
            cancel_after: None,
        })
    }

    /// Receives one decoded frame, reading packets as needed. `None` at end of stream.
    ///
    /// Stops with [`MediaError::Cancelled`] before reading a packet once `control` is
    /// cancelled, holding nothing: the next call goes on. A read interrupted half way marks
    /// the input broken (see [`FfmpegVideoSession::restore`]).
    ///
    /// Damaged packets and frames are skipped. With [`DamagePolicy::Report`] they are
    /// reported once every picture shown before them was returned.
    fn receive(&mut self, control: &DecodeControl) -> Result<Option<OwnedFrame>, MediaError> {
        if let Some(frame) = self.held.take() {
            return Ok(Some(frame));
        }
        let frame = OwnedFrame::alloc();
        let mut skipped = 0;
        loop {
            // SAFETY: valid open decoder and frame.
            let r = unsafe { ffi::avcodec_receive_frame(self.decoder.ptr(), frame.0) };
            self.collect_tags();
            if r == 0 {
                self.counters.frames += 1;
                #[cfg(test)]
                self.count_down();
                let found = self
                    .strict
                    .as_mut()
                    .and_then(|s| s.pictures.picture(frame.get()));
                if let Some(found) = found {
                    self.held = Some(frame);
                    return Err(found.error(self.stream, self.tb));
                }
                return Ok(Some(frame));
            }
            if r == ffi::AVERROR_EOF || (r == AVERROR_EAGAIN && self.draining) {
                return match self.strict.as_mut().and_then(|s| s.pictures.end()) {
                    Some(found) => Err(found.error(self.stream, self.tb)),
                    None => Ok(None),
                };
            }
            if r != AVERROR_EAGAIN {
                // Frame threads report a damaged packet here.
                self.skip_damage("decode", r, &mut skipped)?;
                continue;
            }
            // Feed the next packet of our stream. Stopping before a read holds nothing back:
            // every packet read was sent.
            loop {
                control.check()?;
                let read = {
                    let _armed = Armed::new(&self.interrupt, control);
                    read_packet(&mut self.packet, &mut self.input)
                };
                match read {
                    Ok(()) => {
                        if self.packet.stream() != self.stream {
                            continue;
                        }
                        // SAFETY: the packet just read.
                        let empty = {
                            let packet = unsafe { &*self.packet.as_ptr() };
                            if let Some(s) = &mut self.strict {
                                s.reading.note(packet);
                            }
                            damage::is_empty(packet)
                        };
                        if empty {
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
                        if let Some(s) = &mut self.strict {
                            // SAFETY: the packet just read.
                            let packet = unsafe { &*self.packet.as_ptr() };
                            let tag = s.pictures.sending(packet, &self.decoder.tags);
                            self.decoder.tag_packets(tag);
                        }
                        // SAFETY: valid decoder and packet.
                        let s = unsafe {
                            ffi::avcodec_send_packet(self.decoder.ptr(), self.packet.as_ptr())
                        };
                        self.collect_tags();
                        if s < 0 && s != AVERROR_EAGAIN {
                            self.skip_damage("send packet", s, &mut skipped)?;
                            continue;
                        }
                        if s >= 0 {
                            self.counters.packets += 1;
                        }
                        break;
                    }
                    Err(ffmpeg_next::Error::Exit) if control.is_cancelled() => {
                        // Interrupted inside the read: where the demuxer stands is unknown.
                        self.mark_broken();
                        return Err(MediaError::Cancelled);
                    }
                    Err(e) => {
                        let ends = e == ffmpeg_next::Error::Eof;
                        let Some(s) = &mut self.strict else {
                            if ends {
                                self.drain();
                                break;
                            }
                            return Err(ff_err("read packet", e));
                        };
                        if ends {
                            if let Some(found) = s.reading.cut_short(&self.input, self.stream) {
                                s.pictures.add(found);
                            }
                        } else if e == ffmpeg_next::Error::InvalidData {
                            // The container itself is damaged here: everything read before
                            // is shown first.
                            s.pictures.add(s.reading.unreadable(e.to_string()));
                        } else {
                            return Err(ff_err("read packet", e));
                        }
                        self.drain();
                        break;
                    }
                }
            }
        }
    }

    /// Nothing is left to send: the decoder gives out what it still holds.
    fn drain(&mut self) {
        // SAFETY: valid decoder; a null packet starts draining.
        unsafe { ffi::avcodec_send_packet(self.decoder.ptr(), ptr::null()) };
        self.draining = true;
        if let Some(s) = &mut self.strict {
            s.pictures.draining();
        }
    }

    /// After a call into the decoder: which packets it skipped slices of.
    fn collect_tags(&mut self) {
        if let Some(s) = &mut self.strict {
            s.pictures.collect(&self.decoder.tags);
        }
    }

    /// The decoder returned `code` for a packet. Damage is skipped (and noted, where it is to
    /// be reported), unless it goes on and on; everything else is an error.
    fn skip_damage(&mut self, what: &str, code: i32, skipped: &mut u32) -> Result<(), MediaError> {
        if !damage::is_damage(code) {
            return Err(ff_err(what, av_err(code)));
        }
        *skipped += 1;
        if let Some(s) = &mut self.strict {
            s.pictures.refused(av_err(code));
        }
        if *skipped <= MAX_SKIPPED {
            return Ok(());
        }
        Err(
            match self.strict.as_mut().and_then(|s| s.pictures.give_up()) {
                Some(found) => found.error(self.stream, self.tb),
                None => ff_err(what, av_err(code)),
            },
        )
    }

    /// Empties the decoder: decoding goes on somewhere else (at `ticks`, if known).
    fn flush(&mut self, ticks: Option<i64>) {
        // SAFETY: valid decoder.
        unsafe { ffi::avcodec_flush_buffers(self.decoder.ptr()) };
        self.draining = false;
        self.held = None;
        if let Some(s) = &mut self.strict {
            s.pictures.reset();
            s.reading.restart(ticks);
        }
    }

    /// The input is in an unknown state (a read or seek interrupted half way): reopen it
    /// before decoding on, and find the place again. Within a seek, the seek starts over;
    /// after sequential reading, the frame after the last one returned is found by seeking
    /// to that frame and not returning it again.
    fn mark_broken(&mut self) {
        self.broken = true;
        if self.reposition.is_some() {
            return;
        }
        if self.seek_target.is_none()
            && let Some(last) = self.last_pts
        {
            self.seek_target = Some(last);
            self.skip_through = Some(last);
        }
        self.preroll = Preroll::default();
        self.pending = None;
        self.reposition = Some(match self.seek_target {
            Some(t) => t.to_ticks(self.tb, Rounding::Down),
            None => self.stream_start(),
        });
    }

    /// The stream's first timestamp, in its ticks (0 when unknown).
    fn stream_start(&self) -> i64 {
        self.input
            .stream(self.stream)
            .map(|s| s.start_time())
            .filter(|&t| t != NOPTS)
            .unwrap_or(0)
    }

    /// Brings the demuxer where decoding must go on: reopens a broken input, then makes the
    /// seek asked for or cut short. Cancellable; what isn't done yet stays to do.
    fn restore(&mut self, control: &DecodeControl) -> Result<(), MediaError> {
        if self.broken {
            control.check()?;
            let callback = self.interrupt.callback();
            let opened = {
                let _armed = Armed::new(&self.interrupt, control);
                open_input_for_decoding_with(&self.path, Some(callback))
            };
            let mut input = match opened {
                Ok(i) => i,
                Err(_) if control.is_cancelled() => return Err(MediaError::Cancelled),
                Err(e) => return Err(e),
            };
            discard_other_streams(&mut input, self.stream);
            self.input = input;
            self.broken = false;
            // The decoder held packets of the closed input.
            self.flush(None);
        }
        if let Some(ticks) = self.reposition {
            self.seek_ticks(ticks, control)?;
            self.reposition = None;
        }
        Ok(())
    }

    /// Next decoded frame as a `VideoFrame`, checking the decode path on the first frame.
    fn decode_one(&mut self, control: &DecodeControl) -> Result<Option<VideoFrame>, MediaError> {
        let Some(frame) = self.receive(control)? else {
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
                drop(frame);
                self.reopen_software(REJECTED)?;
                // Decode again in software from the same place. Inside a seek, the caller's
                // loop goes on looking for its original target. Otherwise the caller asked for
                // exactly this frame: make it the target and let `next_frame` find it, which
                // also clears the target. (Returning the first frame after the seek left the
                // target set, and the next call went back and returned that frame again.)
                // The new seek is state, so a cancellation from here on is picked up again by
                // the next call; it never counts as a rejection.
                let inside_seek = self.seek_target.is_some();
                self.start_seek(self.seek_target.unwrap_or(resume));
                self.restore(control)?;
                return if inside_seek {
                    self.decode_one(control)
                } else {
                    self.next_inner(control)
                };
            }
        }
        Ok(Some(self.to_video_frame(frame, hw_kind)?))
    }

    fn reopen_software(&mut self, reason: &str) -> Result<(), MediaError> {
        let (mut decoder, _) = open_decoder(&self.input, self.stream, &self.prefs, false)?;
        self.strict = self.strict.is_some().then(|| Strict::new(&mut decoder));
        self.held = None;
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
    /// Callers keep the seek in `reposition` until this succeeds, so a cancelled one is made
    /// by the next call.
    fn seek_ticks(&mut self, ticks: i64, control: &DecodeControl) -> Result<(), MediaError> {
        control.check()?;
        let r = {
            let _armed = Armed::new(&self.interrupt, control);
            // SAFETY: valid format context and stream index.
            unsafe {
                ffi::av_seek_frame(
                    self.input.as_mut_ptr(),
                    self.stream as i32,
                    ticks,
                    ffi::AVSEEK_FLAG_BACKWARD,
                )
            }
        };
        if r < 0 {
            if control.is_cancelled() {
                // Interrupted inside the seek: the input may be half way somewhere.
                self.broken = true;
                return Err(MediaError::Cancelled);
            }
            return Err(ff_err("seek", av_err(r)));
        }
        self.flush(Some(ticks));
        self.pending = None;
        Ok(())
    }

    /// Turns a seek cut short toward `time` instead of starting over, and says whether it did:
    /// the same target; or, once the demuxer is placed and decoding forward, a target ahead
    /// of the old one by at most [`GO_ON_AHEAD`] (frames up to it are still to come), or
    /// behind it but not passed yet (no frame after it decoded). A keyframe that turns out
    /// to be shown after the new target is handled as for any seek.
    fn go_on_toward(&mut self, time: Time) -> bool {
        let Some(old) = self.seek_target else {
            return false;
        };
        if self.skip_through.is_some() {
            return false;
        }
        if time == old {
            return true;
        }
        if self.broken || self.reposition.is_some() {
            // Nothing decoded yet that a new seek wouldn't decode too.
            return false;
        }
        let reachable = if time > old {
            (time - old).seconds() <= GO_ON_AHEAD
        } else {
            self.preroll.last.as_ref().is_none_or(|l| l.pts <= time)
        };
        if reachable {
            self.seek_target = Some(time);
        }
        reachable
    }

    /// Starts a seek to `time`: the frame displayed then comes next. The demuxer moves at the
    /// next [`FfmpegVideoSession::restore`].
    fn start_seek(&mut self, time: Time) {
        self.seek_target = Some(time);
        self.preroll = Preroll::default();
        self.skip_through = None;
        self.pending = None;
        self.reposition = Some(time.to_ticks(self.tb, Rounding::Down));
    }

    /// The next frame, without the bookkeeping of [`VideoSession::next_frame_with`].
    fn next_inner(&mut self, control: &DecodeControl) -> Result<Option<VideoFrame>, MediaError> {
        self.restore(control)?;
        if let Some(target) = self.seek_target {
            loop {
                match self.decode_one(control)? {
                    None => {
                        self.seek_target = None;
                        return Ok(std::mem::take(&mut self.preroll).last);
                    }
                    Some(frame) if frame.pts <= target => self.preroll.last = Some(frame),
                    Some(frame) => {
                        // The seek landed on a keyframe shown after the target. Demuxers seek
                        // by decode time, and with B-frames a keyframe is shown later than it
                        // is decoded, so the frame on screen at the target is in the group
                        // before: go back one keyframe and decode forward again. At the start
                        // of the stream the seek lands on the same frame, which is then the
                        // right one.
                        let p = &mut self.preroll;
                        if p.last.is_none()
                            && p.retries < MAX_SEEK_RETRIES
                            && p.landed.is_none_or(|l| frame.pts < l)
                        {
                            p.retries += 1;
                            p.landed = Some(frame.pts);
                            // Kept until made: a cancelled seek is made by the next call.
                            let before = frame.pts.to_ticks(self.tb, Rounding::Down) - 1;
                            self.reposition = Some(before);
                            self.restore(control)?;
                            continue;
                        }
                        self.seek_target = None;
                        return Ok(match std::mem::take(&mut self.preroll).last {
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
        self.decode_one(control)
    }

    /// Tests: counts a decoded picture toward a planned cancellation.
    #[cfg(test)]
    fn count_down(&mut self) {
        if let Some((n, generation)) = &mut self.cancel_after {
            *n = n.saturating_sub(1);
            if *n == 0 {
                generation.fetch_add(1, Ordering::AcqRel);
                self.cancel_after = None;
            }
        }
    }
}

pub(crate) fn best_ts(f: &ffi::AVFrame) -> i64 {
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
        let mut input = open_input_for_decoding_with(path, Some(self.interrupt.callback()))?;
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
        // Drops references to the old stream's frames.
        self.flush(None);
        // SAFETY: valid open decoder. The time base came from an AVRational, so it fits.
        unsafe {
            (*self.decoder.ptr()).pkt_timebase = ffi::AVRational {
                num: num as i32,
                den: den as i32,
            };
        }
        self.pending = None;
        self.seek_target = None;
        self.preroll = Preroll::default();
        self.reposition = None;
        self.broken = false;
        self.last_pts = None;
        self.skip_through = None;
        Ok(true)
    }

    fn info(&self) -> &VideoSessionInfo {
        &self.info
    }

    fn counters(&self) -> DecodeCounters {
        self.counters
    }

    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.seek_with(time, &DecodeControl::none())
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        self.next_frame_with(&DecodeControl::none())
    }

    /// A seek whose frame hasn't been returned yet (one a cancellation cut short) goes on
    /// with its preroll toward the new time when that can still find it exactly (see
    /// [`FfmpegVideoSession::go_on_toward`]): dragging keeps the decoding it already did.
    fn seek_with(&mut self, time: Time, control: &DecodeControl) -> Result<(), MediaError> {
        control.check()?;
        if !self.go_on_toward(time) {
            self.start_seek(time);
        }
        self.restore(control)
    }

    fn next_frame_with(
        &mut self,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        loop {
            let result = self.next_inner(control);
            match &result {
                // Found again after the input was reopened: already returned.
                Ok(Some(f)) if self.skip_through.is_some_and(|s| f.pts <= s) => {
                    self.skip_through = None;
                    continue;
                }
                Ok(Some(f)) => {
                    self.last_pts = Some(f.pts);
                    self.skip_through = None;
                }
                Ok(None) => self.skip_through = None,
                // Both leave a seek where it stands; the next call goes on with it.
                Err(e) if e.is_cancelled() || e.is_damage() => {}
                // A failed seek doesn't linger: seeking again starts over.
                Err(_) => {
                    self.seek_target = None;
                    self.preroll = Preroll::default();
                    self.skip_through = None;
                }
            }
            return result;
        }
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

    /// A test file under `media/iphone`, if this machine has the footage.
    fn media(name: &str) -> Option<PathBuf> {
        // The run-time value first, as below.
        let path = Path::new(
            &std::env::var_os("CARGO_MANIFEST_DIR")
                .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into()),
        )
        .join("../../media/iphone")
        .join(name);
        if !path.exists() {
            eprintln!("skipping: {} not present", path.display());
        }
        path.exists().then_some(path)
    }

    fn open_as(path: &Path, hardware: HardwarePreference) -> FfmpegVideoSession {
        crate::init();
        let prefs = DecodePreferences {
            hardware,
            max_threads: 4,
            keep_on_gpu: false,
            ..Default::default()
        };
        FfmpegVideoSession::open(path, 0, &prefs).unwrap()
    }

    /// A control the session cancels itself after `frames` more decoded pictures.
    fn cancelled_after(s: &mut FfmpegVideoSession, frames: u32) -> DecodeControl {
        let generation = Arc::new(AtomicU64::new(0));
        s.cancel_after = Some((frames, Arc::clone(&generation)));
        DecodeControl::current(&generation)
    }

    const PROXY: &str = "Proxy/A001_06150834_C076.mov";

    /// Seeks cut short again and again, at every point of the preroll (and through the
    /// rejection of hardware decoding and the reopen in software), still land exactly, and
    /// the frames after follow in order.
    #[test]
    fn cancelled_seeks_go_on_and_land_exactly() {
        for (name, hardware) in [
            (PROXY, HardwarePreference::Avoid),
            (PROXY, HardwarePreference::Prefer),
            ("A001_06150832_C075.mov", HardwarePreference::Prefer),
        ] {
            let Some(path) = media(name) else { continue };
            let reference = all_pts(&mut open_as(&path, HardwarePreference::Avoid));
            for k in [5, 47, 100, reference.len() - 2] {
                let target = reference[k];
                hw::forget_own_device_rejections();
                let mut s = open_as(&path, hardware);
                s.seek(target).unwrap();
                let mut cuts = 0;
                let frame = loop {
                    let control = cancelled_after(&mut s, 1 + cuts);
                    match s.next_frame_with(&control) {
                        Ok(f) => break f.unwrap(),
                        Err(e) => {
                            assert!(e.is_cancelled(), "{e}");
                            cuts += 1;
                            // As a cursor does after a cancelled read: seek again.
                            if cuts % 2 == 0 {
                                s.seek_with(target, &DecodeControl::none()).unwrap();
                            }
                        }
                    }
                };
                assert_eq!(frame.pts, target, "{name} frame {k}, cut {cuts} times");
                let rest: Vec<Time> = (0..3)
                    .map_while(|_| s.next_frame().unwrap())
                    .map(|f| f.pts)
                    .collect();
                let end = (k + 4).min(reference.len());
                assert_eq!(rest, reference[k + 1..end], "{name} after frame {k}");
            }
        }
    }

    /// A seek cut short goes on toward a nearby new target (ahead, or behind but not passed)
    /// instead of starting over, and still lands exactly.
    #[test]
    fn a_seek_cut_short_goes_on_toward_a_nearby_target() {
        for (name, hardware, many) in [
            (PROXY, HardwarePreference::Avoid, true),
            (PROXY, HardwarePreference::Prefer, true),
            ("A001_06150832_C075.mov", HardwarePreference::Prefer, false),
        ] {
            let Some(path) = media(name) else { continue };
            let reference = all_pts(&mut open_as(&path, HardwarePreference::Avoid));
            let n = reference.len();
            let pairs: &[(usize, usize)] = if many {
                &[
                    (100, 103),
                    (100, 130),
                    (100, 98),
                    (60, 59),
                    (5, 80),
                    (n - 10, n - 2),
                ]
            } else {
                &[(100, 104), (100, 97)]
            };
            for &(a, b) in pairs {
                for cut in [1, 3, 6] {
                    hw::forget_own_device_rejections();
                    let mut s = open_as(&path, hardware);
                    s.seek(reference[a]).unwrap();
                    let control = cancelled_after(&mut s, cut);
                    if let Err(e) = s.next_frame_with(&control) {
                        assert!(e.is_cancelled(), "{e}");
                    }
                    s.seek(reference[b]).unwrap();
                    let what = format!("{name} {a} -> {b}, cut after {cut}");
                    assert_eq!(s.next_frame().unwrap().unwrap().pts, reference[b], "{what}");
                    let after = s.next_frame().unwrap().unwrap().pts;
                    assert_eq!(after, reference[b + 1], "{what}");
                }
            }
        }
    }

    #[test]
    fn cancelled_sequential_reads_lose_no_frame() {
        let Some(path) = media(PROXY) else { return };
        let reference = all_pts(&mut open_as(&path, HardwarePreference::Avoid));
        for hardware in [HardwarePreference::Avoid, HardwarePreference::Prefer] {
            let mut s = open_as(&path, hardware);
            let (mut got, mut n) = (Vec::new(), 0);
            loop {
                n += 1;
                let control = cancelled_after(&mut s, 1 + n % 4);
                match s.next_frame_with(&control) {
                    Ok(Some(f)) => got.push(f.pts),
                    Ok(None) => break,
                    Err(e) => assert!(e.is_cancelled(), "{e}"),
                }
            }
            assert_eq!(got, reference, "{hardware:?}");
        }
    }

    /// A read the interrupt callback stops half way leaves the input in an unknown state: it
    /// is reopened, and reading goes on from the same frame (sequentially and within a seek).
    #[test]
    fn interrupted_reads_reopen_the_input_and_go_on() {
        let Some(path) = media(PROXY) else { return };
        let reference = all_pts(&mut open_as(&path, HardwarePreference::Avoid));
        let mut s = open_as(&path, HardwarePreference::Avoid);
        // The callback stops the read once a cancelled control is armed (the first reads
        // may come from the input's buffer without asking it).
        let generation = Arc::new(AtomicU64::new(0));
        let control = DecodeControl::current(&generation);
        generation.fetch_add(1, Ordering::AcqRel);
        let mut stopped = false;
        for _ in 0..10_000 {
            let read = {
                let _armed = Armed::new(&s.interrupt, &control);
                read_packet(&mut s.packet, &mut s.input)
            };
            match read {
                Ok(()) => continue,
                Err(ffmpeg_next::Error::Exit) => {
                    stopped = true;
                    break;
                }
                Err(e) => panic!("{e}"),
            }
        }
        assert!(stopped, "the interrupt callback never stopped a read");
        s.mark_broken();
        let mut got = Vec::new();
        for i in 0.. {
            if i % 37 == 5 {
                s.mark_broken();
            }
            match s.next_frame().unwrap() {
                Some(f) => got.push(f.pts),
                None => break,
            }
        }
        assert_eq!(got, reference);
        s.seek(reference[200]).unwrap();
        s.mark_broken();
        assert_eq!(s.next_frame().unwrap().unwrap().pts, reference[200]);
        assert_eq!(s.next_frame().unwrap().unwrap().pts, reference[201]);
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
