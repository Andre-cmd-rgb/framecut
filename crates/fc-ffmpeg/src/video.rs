//! Video decoding sessions.
//!
//! Decoding can be cancelled through a [`DecodeControl`]: between packet reads, sends and
//! receives, through the preroll to a seek target and its backward retries, and inside
//! blocking reads through FFmpeg's I/O interrupt callback. Cancelling loses nothing: the
//! session remembers where it stopped (the preroll's progress, a seek still to be made, a
//! packet not sent yet) and goes on from there with the next call.
//!
//! An interrupted or failed read leaves the demuxer in an unknown state, and FFmpeg doesn't
//! always say that it was interrupted: the call may return half a packet, the end of the file
//! or invalid data. So whatever a call returned that the callback stopped is thrown away, the
//! input is reopened, and the place is found again ([`FfmpegVideoSession::lose_place`]).

use std::ffi::{c_int, c_void};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use fc_core::{Rational, Rounding, Time, TimeBase};
use fc_media::{
    DamageKind, DamagePolicy, DecodeControl, DecodeCounters, DecodePath, DecodePreferences,
    DeviceLoss, Fallback, FallbackCause, FrameData, HardwarePreference, Keyframes, MediaError,
    Rect, VideoFrame, VideoSession, VideoSessionInfo,
};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::{Mut as _, Ref as _};

use crate::convert::{self, NOPTS, RawColor, cstr};
use crate::damage::{self, PacketTag, PictureWatch, Reading};
use crate::frames::{FfmpegCpuFrame, FfmpegHwFrame, OwnedFrame};
use crate::hw::{self, DeviceKey, FormatKey, HwDevice, HwDeviceKind};
use crate::raw::{self, read_enum};
use crate::{
    AVERROR_EAGAIN, PROVIDER, av_err, decoder_for, discard_other_streams, ff_err, io_failure,
    open_input_for_decoding_with, read_packet,
};

/// What FFmpeg's I/O interrupt callback checks during a cancellable call: the generation
/// counter of that call's control and the value it must keep. Shared by whoever opens the
/// inputs and, through a raw pointer, the inputs, which it must outlive; only atomics are
/// read.
#[derive(Debug, Default)]
pub(crate) struct Interrupt {
    /// Null outside cancellable calls.
    generation: AtomicPtr<AtomicU64>,
    expected: AtomicU64,
    /// The callback stopped I/O since it was last armed.
    fired: AtomicBool,
    /// Tests: cancel through the armed counter at this check from now (1 is the next).
    #[cfg(test)]
    cancel_at: std::sync::atomic::AtomicU32,
}

impl Interrupt {
    /// The callback for an input that `this` outlives.
    pub(crate) fn callback(this: &Arc<Interrupt>) -> ffi::AVIOInterruptCB {
        ffi::AVIOInterruptCB {
            callback: Some(interrupted),
            opaque: Arc::as_ptr(this) as *mut c_void,
        }
    }
}

/// FFmpeg's I/O interrupt callback: non-zero once the call in progress is cancelled. FFmpeg
/// calls it on the thread doing the I/O.
unsafe extern "C" fn interrupted(opaque: *mut c_void) -> c_int {
    // SAFETY: `opaque` is the session's shared `Interrupt`, which outlives its inputs.
    let i = unsafe { &*(opaque as *const Interrupt) };
    let generation = i.generation.load(Ordering::Acquire);
    if generation.is_null() {
        return 0;
    }
    #[cfg(test)]
    if i.cancel_at.load(Ordering::Acquire) > 0 && i.cancel_at.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: as below.
        unsafe { (*generation).fetch_add(1, Ordering::AcqRel) };
    }
    // SAFETY: set only while a call holds the control, and so its counter, alive.
    let now = unsafe { (*generation).load(Ordering::Acquire) };
    let stop = now != i.expected.load(Ordering::Acquire);
    if stop {
        i.fired.store(true, Ordering::Release);
    }
    c_int::from(stop)
}

/// Lets `control` interrupt FFmpeg's I/O until dropped. Borrows both, so that neither the
/// callback's state nor the counter it reads can go away meanwhile.
pub(crate) struct Armed<'a> {
    interrupt: &'a Interrupt,
    _control: PhantomData<&'a DecodeControl>,
}

impl<'a> Armed<'a> {
    pub(crate) fn new(interrupt: &'a Interrupt, control: &'a DecodeControl) -> Armed<'a> {
        interrupt.fired.store(false, Ordering::Release);
        if let Some((generation, expected)) = control.watch() {
            interrupt.expected.store(expected, Ordering::Release);
            interrupt.generation.store(
                generation as *const AtomicU64 as *mut AtomicU64,
                Ordering::Release,
            );
        }
        Armed {
            interrupt,
            _control: PhantomData,
        }
    }

    /// Whether I/O was stopped, so that whatever the call returned means nothing.
    fn fired(&self) -> bool {
        self.interrupt.fired.load(Ordering::Acquire)
    }
}

impl Drop for Armed<'_> {
    fn drop(&mut self) {
        self.interrupt
            .generation
            .store(ptr::null_mut(), Ordering::Release);
    }
}

/// What decoding forward from a keyframe looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goal {
    /// The frame displayed at this time: the last one at or before it (or the first of all).
    At(Time),
    /// The frame after the last one returned, when the place in the stream was lost.
    After(Place),
}

/// The last frame returned: its time, and how many frames of that time were passed with it
/// ([`Place::ALL`] when it was the last of them). Two frames may share a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    pts: Time,
    passed: u32,
}

impl Place {
    const ALL: u32 = u32::MAX;

    /// The place after a frame at `pts` follows this one.
    fn next(this: Option<Place>, pts: Time) -> Place {
        let passed = match this {
            Some(p) if p.pts == pts => p.passed.saturating_add(1),
            _ => 1,
        };
        Place { pts, passed }
    }
}

impl Goal {
    fn time(self) -> Time {
        match self {
            Goal::At(t) => t,
            Goal::After(p) => p.pts,
        }
    }

    /// Whether decoding that starts with a frame at `t` starts too late to reach the goal.
    /// To count frames of one time, decoding must start before the first of them.
    fn is_late(self, t: Time) -> bool {
        match self {
            Goal::At(target) => t > target,
            Goal::After(p) => t >= p.pts,
        }
    }
}

/// The first packet a seek landed on.
#[derive(Debug, Clone, Copy)]
struct Landing {
    pts: Option<Time>,
    /// The earlier of its times, in stream ticks.
    ticks: Option<i64>,
}

/// A seek whose frame wasn't returned yet, kept across cancelled calls.
#[derive(Debug)]
struct Seek {
    goal: Goal,
    /// Where the demuxer was sent last (stream ticks), and what it landed on, once known.
    asked: i64,
    landing: Option<Landing>,
    /// The earliest landing so far, how often the seek went back from one, and how many of
    /// the last times it didn't land any earlier.
    earliest: Option<i64>,
    tries: u32,
    stuck: u32,
    /// Decoding starts where a newly opened file does: nothing comes before.
    from_start: bool,
    /// Frames decoded since the landing, and the last one at or before [`Goal::At`]'s time.
    decoded: bool,
    last: Option<VideoFrame>,
    /// Frames of [`Goal::After`]'s time seen since the landing.
    seen: u32,
}

impl Seek {
    fn new(goal: Goal, tb: TimeBase) -> Seek {
        Seek {
            goal,
            asked: convert::seek_ticks(goal.time(), tb),
            landing: None,
            earliest: None,
            tries: 0,
            stuck: 0,
            from_start: false,
            decoded: false,
            last: None,
            seen: 0,
        }
    }
}

/// What was read from the file and not used yet.
#[derive(Debug, Default)]
enum Ahead {
    #[default]
    Nothing,
    /// The session's packet, to be sent to the decoder.
    Packet,
    End,
    /// The container itself is damaged here.
    Unreadable(String),
}

/// Damaged packets or frames skipped in a row before decoding gives up. A truncated file or a
/// few corrupt frames shouldn't stop playback or an export; a file that is all damage should.
const MAX_SKIPPED: u32 = 32;

/// Seeks toward an earlier keyframe that may land no earlier than the one before, before the
/// file is opened again to get to its start. (Seeks in MPEG-TS never land on a first packet
/// without a decode time.)
const MAX_STUCK_SEEKS: u32 = 3;

/// How much further back than where the last one landed the second of them goes (the first
/// goes just before it); each one after goes twice as far. Some demuxers shift the time asked
/// for (MOV, by the longest delay between decoding and showing a picture), and some don't
/// land on keyframes at all (MPEG-TS).
const FURTHER_BACK: Rational = Rational::from_int(1);

/// How far ahead of a seek cut short a new target may be for the seek to go on toward it
/// rather than start over: as far as the engine's cursor decodes through rather than seek.
const GO_ON_AHEAD: Rational = Rational::from_int(2);

const REJECTED: &str = "the GPU decoder rejected this stream (profile or chroma format)";
const REFUSED: &str = "the GPU decoder failed on a picture";

/// The largest picture decoded: 16384x8192, more than any camera's. A damaged header can ask
/// for one that fills the memory several times over.
const MAX_PIXELS: i64 = 16384 * 8192;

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
    /// The seek being made, until its frame is returned.
    seek: Option<Seek>,
    pending: Option<VideoFrame>,
    packet: ffmpeg_next::Packet,
    ahead: Ahead,
    /// The parameter sets (codec extradata) the decoder was given last: when it was opened,
    /// or with a packet.
    extradata: Vec<u8>,
    /// Others the input goes on with (a newly opened one, or where the file changes them),
    /// to be sent with the next packet.
    new_extradata: Option<Vec<u8>>,
    /// What the container says about color. Decoders keep it for streams that say nothing.
    container_color: RawColor,
    /// Packets sent and pictures received so far, for traces.
    counters: DecodeCounters,
    /// Where the demuxer must be moved (stream ticks) before decoding on: a seek asked for,
    /// or one a cancellation cut short.
    reposition: Option<i64>,
    /// A read was interrupted or failed: the input is reopened before decoding on.
    broken: bool,
    /// Decoding goes on from the very start of the file, where only opening it again goes,
    /// unless a seek comes first.
    rewind: bool,
    /// How long after its entry's time in the container's index a keyframe is shown (stream
    /// ticks): the longest of those a seek landed on. The first of a file is shown sooner than
    /// those of open groups, which are decoded before pictures shown earlier.
    key_shift: Option<i64>,
    /// The time of the stream's first packet, as in [`Landing::ticks`], once a seek had to
    /// start there.
    start: Option<i64>,
    /// Where a picture without any time belongs: after the one before it.
    after: Option<i64>,
    /// There was none before it since the last seek: only decoding from further back tells.
    untimed: bool,
    /// Decoding gave up on packets that may only lack the ones before them, which a seek
    /// passed over.
    gave_up: bool,
    /// The last frame returned, to go on after it when the place in the stream is lost.
    place: Option<Place>,
    /// With [`DamagePolicy::Report`]: finds damage. A picture that came out after some is
    /// `held` while the damage is reported.
    strict: Option<Strict>,
    held: Option<OwnedFrame>,
    /// Declared after `input`, which closes first: its I/O may call the interrupt callback.
    interrupt: Arc<Interrupt>,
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
    const NONE: i32 = ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32;
    // SAFETY: parameters of a stream of an open input.
    let par = unsafe { &*params.as_ptr() };
    let mut key = FormatKey::of(par);
    if key.format == NONE || key.profile == ffi::AV_PROFILE_UNKNOWN {
        let mut ctx = ffmpeg_next::codec::context::Context::from_parameters(params.clone()).ok()?;
        // SAFETY: a fresh context opened with one thread, read, then freed by its wrapper.
        unsafe {
            let raw = ctx.as_mut_ptr();
            (*raw).thread_count = 1;
            if ffi::avcodec_open2(raw, codec, ptr::null_mut()) < 0 {
                return None;
            }
            let format = read_enum(ptr::addr_of!((*raw).pix_fmt));
            if format != NONE {
                key.format = format;
            }
            if (*raw).profile != ffi::AV_PROFILE_UNKNOWN {
                key.profile = (*raw).profile;
            }
        }
    }
    (key.format != NONE && key.profile != ffi::AV_PROFILE_UNKNOWN).then_some(key)
}

fn open_decoder(
    input: &Input,
    stream: usize,
    prefs: &DecodePreferences,
    try_hw: bool,
) -> Result<(Decoder, Option<Fallback>), MediaError> {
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
    // SAFETY: parameters of a stream of an open input.
    let decoder = decoder_for(unsafe { raw::codec_id(params.as_ptr()) })?;
    // SAFETY: a codec of libavcodec's static list.
    let codec = unsafe { decoder.as_ptr() };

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
            reason = Some(Fallback::new(
                FallbackCause::Format,
                "decoder has no hardware configuration",
            ));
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
                        Fallback::new(
                            FallbackCause::Format,
                            format!("{REJECTED} (known from an earlier session)"),
                        )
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
            reason.get_or_insert_with(|| {
                Fallback::new(
                    FallbackCause::NoDevice,
                    format!("{} device unavailable", kind.name()),
                )
            });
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
    // SAFETY: as above. Without the flag, pictures keep up to 63 columns at the left that the
    // stream hides, so that rows start where processors like them to.
    unsafe {
        (*raw).max_pixels = MAX_PIXELS;
        (*raw).flags |= ffi::AV_CODEC_FLAG_UNALIGNED as i32;
    }
    ctx.set_threading(ffmpeg_next::codec::threading::Config {
        kind: ffmpeg_next::codec::threading::Type::Frame,
        count: threads as usize,
    });
    let inner = ctx
        .decoder()
        .open_as(decoder)
        .and_then(|d| d.video())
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
    reason: &mut Option<Fallback>,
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
    let instead = match &own {
        Some(_) => "decoding on a separate device, frames copied to memory",
        None => "decoding in software",
    };
    *reason = Some(Fallback::new(
        FallbackCause::NotShared,
        format!("{why}; {instead}"),
    ));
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
        let interrupt = Arc::new(Interrupt::default());
        let mut input = open_input_for_decoding_with(path, Some(Interrupt::callback(&interrupt)))?;
        let index = stream as usize;
        let st = input
            .stream(index)
            .ok_or_else(|| MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            })?;
        let params = st.parameters();
        // SAFETY: parameters of a stream of an open input.
        if unsafe { raw::media_type(params.as_ptr()) } != raw::VIDEO {
            return Err(MediaError::Unsupported(format!(
                "stream {stream} is not video"
            )));
        }
        let tb = convert::time_base(st.time_base().into())
            .ok_or_else(|| MediaError::Unsupported("stream has no time base".into()))?;
        // SAFETY: as above.
        let (sets, container_color) = unsafe {
            let par = &*params.as_ptr();
            (extradata(par).to_vec(), convert::codecpar_color(par))
        };
        discard_other_streams(&mut input, index);

        let try_hw = prefs.hardware != HardwarePreference::Avoid;
        let (mut decoder, reason) = open_decoder(&input, index, prefs, try_hw)?;
        if prefs.hardware == HardwarePreference::Require && decoder.hw.is_none() {
            return Err(MediaError::PathUnavailable {
                path: "hardware decode",
                reason: reason.map_or_else(|| "no device".into(), |r| r.detail),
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
            seek: None,
            pending: None,
            packet: ffmpeg_next::Packet::empty(),
            ahead: Ahead::Nothing,
            extradata: sets,
            new_extradata: None,
            container_color,
            counters: DecodeCounters::default(),
            reposition: None,
            broken: false,
            rewind: false,
            key_shift: None,
            start: None,
            after: None,
            untimed: false,
            gave_up: false,
            place: None,
            strict,
            held: None,
            interrupt,
            #[cfg(test)]
            cancel_after: None,
        })
    }

    /// Reads the next packet of our stream into `ahead`, unless something is there already.
    ///
    /// Stops with [`MediaError::Cancelled`] before a read once `control` is cancelled. When a
    /// read is interrupted half way, or fails, the place in the stream is lost.
    fn read(&mut self, control: &DecodeControl) -> Result<(), MediaError> {
        while matches!(self.ahead, Ahead::Nothing) {
            control.check()?;
            let (read, fired) = {
                let armed = Armed::new(&self.interrupt, control);
                let read = read_packet(&mut self.packet, &mut self.input);
                (read, armed.fired())
            };
            if fired {
                self.lose_place();
                return Err(MediaError::Cancelled);
            }
            if let Some(code) = io_failure(&mut self.input) {
                self.lose_place();
                return Err(ff_err("read packet", av_err(code)));
            }
            self.ahead = match read {
                Ok(()) if self.packet.stream() != self.stream => continue,
                Ok(()) => {
                    // SAFETY: the packet just read.
                    let packet = unsafe { &*self.packet.as_ptr() };
                    if let Some(s) = &mut self.strict {
                        s.reading.note(packet);
                    }
                    if let Some(sets) = packet_extradata(&self.packet) {
                        // The demuxer says so once, and this packet may never be sent.
                        self.new_extradata = Some(sets.to_vec());
                    }
                    if damage::is_empty(packet) {
                        continue;
                    }
                    Ahead::Packet
                }
                Err(ffmpeg_next::Error::Eof) => Ahead::End,
                Err(e @ ffmpeg_next::Error::InvalidData) => Ahead::Unreadable(e.to_string()),
                Err(e) => {
                    self.lose_place();
                    return Err(ff_err("read packet", e));
                }
            };
        }
        Ok(())
    }

    /// Whether the open decoder would decode a stream of its own codec and format as one
    /// opened for it does, given what decoders keep: parameter sets, and what the container
    /// said about color and the order of pictures.
    fn takes(&self, par: &ffi::AVCodecParameters, color: RawColor) -> bool {
        use ffi::AVCodecID as Id;
        // SAFETY: the open decoder's context.
        let ctx = unsafe { &*self.decoder.inner.as_ptr() };
        let new = extradata(par);
        // SAFETY: live parameters.
        let id = unsafe { raw::codec_id(par) };
        let one_of = |ids: &[Id]| ids.iter().any(|&i| i as i32 == id);
        let same_sets = new == self.extradata;
        // Of the decoders FFmpeg has, these take new parameter sets with a packet. Without
        // any, the stream's packets may not even be framed like the last one's.
        let takes_sets = one_of(&[Id::AV_CODEC_ID_H264, Id::AV_CODEC_ID_HEVC]);
        if !same_sets && (!takes_sets || new.is_empty()) {
            return false;
        }
        // H.264 needn't say how many pictures it reorders; the decoder then starts from the
        // container's word and drops pictures until it knows better.
        if par.video_delay > ctx.has_b_frames {
            return false;
        }
        // These say what their colors are with every keyframe, even that they are unknown.
        // Other decoders keep the container's tags, or the last stream's, for a stream that
        // says nothing, and there is no way to take them back (each decoding thread has its
        // own). Then both must come out the same: the same containers' tags, with streams
        // that say the same, or that say what the container does.
        let says = one_of(&[
            Id::AV_CODEC_ID_HEVC,
            Id::AV_CODEC_ID_PRORES,
            Id::AV_CODEC_ID_AV1,
        ]);
        // SAFETY: as above.
        let kept = unsafe { convert::context_color(ctx) };
        says || color == self.container_color
            && (same_sets && !new.is_empty() || self.place.is_some() && kept == color)
    }

    /// The parameter sets in the input's header.
    fn header_parameter_sets(&self) -> Vec<u8> {
        self.input.stream(self.stream).map_or(Vec::new(), |st| {
            let params = st.parameters();
            // SAFETY: parameters of a stream of an open input.
            extradata(unsafe { &*params.as_ptr() }).to_vec()
        })
    }

    /// After opening an input: sends its parameter sets with the next packet, if the decoder
    /// was given others last.
    fn renew_parameter_sets(&mut self) {
        let sets = self.header_parameter_sets();
        self.new_extradata = (sets != self.extradata && !sets.is_empty()).then_some(sets);
    }

    /// Sends the packet in `ahead`, which stays there while the decoder takes no more.
    fn send(&mut self, skipped: &mut u32) -> Result<(), MediaError> {
        if let Some(data) = &self.new_extradata
            && packet_extradata(&self.packet).is_none()
        {
            // SAFETY: side data of exactly `data.len()` bytes, owned by the packet.
            unsafe {
                let sd = ffi::av_packet_new_side_data(
                    self.packet.as_mut_ptr(),
                    ffi::AVPacketSideDataType::AV_PKT_DATA_NEW_EXTRADATA,
                    data.len(),
                );
                if sd.is_null() {
                    return Err(ff_err("send packet", "out of memory"));
                }
                ptr::copy_nonoverlapping(data.as_ptr(), sd, data.len());
            }
        }
        if let Some(s) = &mut self.strict {
            // SAFETY: a packet read before.
            let packet = unsafe { &*self.packet.as_ptr() };
            let tag = s.pictures.sending(packet, &self.decoder.tags);
            self.decoder.tag_packets(tag);
        }
        // SAFETY: valid decoder and packet.
        let r = unsafe { ffi::avcodec_send_packet(self.decoder.ptr(), self.packet.as_ptr()) };
        self.collect_tags();
        if r == AVERROR_EAGAIN {
            // It had no frame to give either, which FFmpeg rules out.
            return Err(ff_err("send packet", "the decoder takes and gives nothing"));
        }
        // Any other error is about decoding: the packet was taken.
        self.ahead = Ahead::Nothing;
        if let Some(sent) = self.new_extradata.take() {
            self.extradata = sent;
        }
        if r < 0 {
            return self.skip_damage("send packet", r, skipped);
        }
        self.counters.packets += 1;
        Ok(())
    }

    /// Receives one decoded frame, reading packets as needed. `None` at end of stream.
    ///
    /// Stops with [`MediaError::Cancelled`] once `control` is cancelled (see
    /// [`FfmpegVideoSession::read`]); the next call goes on.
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
                let ticks = best_ts(frame.get()).or(self.after);
                self.untimed |= ticks.is_none();
                let ticks = ticks.unwrap_or(0);
                self.after = Some(ticks.saturating_add(frame.get().duration.max(1)));
                // SAFETY: our own frame.
                unsafe { (*frame.0).pts = ticks };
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
            control.check()?;
            self.read(control)?;
            match std::mem::take(&mut self.ahead) {
                Ahead::Nothing => {}
                Ahead::Packet => {
                    self.ahead = Ahead::Packet;
                    self.send(&mut skipped)?;
                }
                Ahead::End => {
                    if let Some(s) = &mut self.strict
                        && let Some(found) = s.reading.cut_short(&self.input, self.stream)
                    {
                        s.pictures.add(found);
                    }
                    self.drain();
                }
                Ahead::Unreadable(why) => {
                    let Some(s) = &mut self.strict else {
                        return Err(ff_err("read packet", why));
                    };
                    // Everything read before is shown first.
                    s.pictures.add(s.reading.unreadable(why));
                    self.drain();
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
        if let Some(loss) = self.lost_device() {
            // Hardware decoders fail with the codes damaged packets have.
            self.lose_place();
            return Err(ff_err(what, loss));
        }
        if !damage::is_damage(code) {
            self.lose_place();
            return Err(ff_err(what, av_err(code)));
        }
        *skipped += 1;
        if let Some(s) = &mut self.strict {
            s.pictures.refused(av_err(code));
        }
        if *skipped <= MAX_SKIPPED {
            return Ok(());
        }
        let pictures = self.strict.as_mut().map(|s| &mut s.pictures);
        let found = match pictures {
            Some(p) => p.give_up().or_else(|| {
                self.gave_up = true;
                p.doubt()
            }),
            None => {
                self.gave_up = true;
                None
            }
        };
        Err(match found {
            Some(found) => found.error(self.stream, self.tb),
            None => ff_err(what, av_err(code)),
        })
    }

    /// Why the consumer's device stopped working, when pictures are decoded in hardware.
    fn lost_device(&self) -> Option<DeviceLoss> {
        self.decoder.hw.as_ref()?;
        self.prefs.device.as_deref()?.lost()
    }

    /// Empties the decoder: decoding goes on somewhere else (at `ticks`, if known).
    fn flush(&mut self, ticks: Option<i64>) {
        // SAFETY: valid decoder.
        unsafe { ffi::avcodec_flush_buffers(self.decoder.ptr()) };
        self.draining = false;
        self.held = None;
        self.pending = None;
        (self.after, self.untimed) = (None, false);
        self.ahead = Ahead::Nothing;
        if let Some(s) = &mut self.strict {
            s.pictures.reset();
            s.reading.restart(ticks);
        }
    }

    /// The input is in an unknown state (a read or seek interrupted half way, or failed): it
    /// is reopened before decoding on, and the place found again.
    fn lose_place(&mut self) {
        self.broken = true;
        self.start_over();
    }

    /// Decodes again what was decoded for nothing: a seek starts over; after sequential
    /// reading, the frame after the last one returned is found again; before any frame, the
    /// file is opened again, which is the one way to its very start in every container.
    fn start_over(&mut self) {
        let goal = match (&self.seek, self.place) {
            (Some(s), _) => s.goal,
            (None, Some(place)) => Goal::After(place),
            (None, None) => {
                self.rewind = true;
                return;
            }
        };
        self.start_seek(goal);
    }

    /// Brings the demuxer where decoding must go on: reopens a broken input, then makes the
    /// seek asked for or cut short, and makes sure that it landed early enough. Cancellable;
    /// what isn't done yet stays to do, also after an error.
    fn restore(&mut self, control: &DecodeControl) -> Result<(), MediaError> {
        loop {
            if self.broken || self.rewind {
                self.reopen(control)?;
            }
            if let Some(ticks) = self.reposition {
                if !self.seek_ticks(ticks, control)? {
                    // Some containers can't seek to before their first packet, and some
                    // files can't be sought in at all.
                    self.go_to_start();
                    continue;
                }
                self.reposition = None;
            }
            let Some(Seek {
                goal,
                landing: None,
                ..
            }) = self.seek
            else {
                return Ok(());
            };
            // The first packet tells where the seek landed. Demuxers look for the target
            // among decode times, or among keyframes by when they are decoded, and with
            // B-frames a keyframe is decoded well before it is shown.
            self.read(control)?;
            let mut landing = Landing {
                pts: None,
                ticks: None,
            };
            if let Ahead::Packet = self.ahead {
                // SAFETY: the packet just read.
                let p = unsafe { &*self.packet.as_ptr() };
                landing.pts = convert::ts(p.pts, self.tb);
                landing.ticks = [p.pts, p.dts].into_iter().filter(|&t| t != NOPTS).min();
                self.landed_on_key();
            }
            let late = landing.pts.is_some_and(|t| goal.is_late(t));
            if let Some(s) = &mut self.seek {
                s.landing = Some(landing);
                if s.from_start {
                    self.start = landing.ticks;
                }
            }
            if !late || !self.go_back() {
                return Ok(());
            }
        }
    }

    /// Opens the file again after its input broke.
    fn reopen(&mut self, control: &DecodeControl) -> Result<(), MediaError> {
        control.check()?;
        let callback = Interrupt::callback(&self.interrupt);
        let (opened, fired) = {
            let armed = Armed::new(&self.interrupt, control);
            let opened = open_input_for_decoding_with(&self.path, Some(callback));
            (opened, armed.fired())
        };
        if fired {
            // Even one that opened may have only part of its index.
            return Err(MediaError::Cancelled);
        }
        let mut input = opened?;
        let same = input.stream(self.stream).is_some_and(|st| {
            // SAFETY: parameters of a stream of an open input, and the open decoder.
            let same_codec = unsafe {
                raw::codec_id(st.parameters().as_ptr())
                    == raw::context_codec_id(&*self.decoder.inner.as_ptr())
            };
            same_codec && convert::time_base(st.time_base().into()) == Some(self.tb)
        });
        if !same {
            return Err(ff_err(
                &format!("reopen {}", self.path.display()),
                "the file changed",
            ));
        }
        discard_other_streams(&mut input, self.stream);
        self.input = input;
        self.broken = false;
        self.rewind = false;
        // The decoder held packets of the closed input.
        self.flush(None);
        self.renew_parameter_sets();
        Ok(())
    }

    /// The seek landed too late for its goal: plans one that lands on an earlier keyframe,
    /// unless this one is the first of the stream.
    fn go_back(&mut self) -> bool {
        let start = self.first_indexed().or(self.start);
        let further = Time::from_seconds(FURTHER_BACK).to_ticks(self.tb, Rounding::Up);
        let Some(s) = self.seek.as_mut().filter(|s| !s.from_start) else {
            return false;
        };
        let Some(landing) = s.landing else {
            return false;
        };
        let at_start = |t: i64| start.is_some_and(|first| t <= first);
        s.stuck = match (landing.ticks, s.earliest) {
            (Some(t), _) if at_start(t) => return false,
            (Some(t), None) => {
                s.earliest = Some(t);
                0
            }
            (Some(t), Some(e)) if t < e => {
                s.earliest = Some(t);
                0
            }
            _ => s.stuck + 1,
        };
        if s.stuck >= MAX_STUCK_SEEKS {
            self.go_to_start();
            return true;
        }
        let back = match s.tries {
            0 => 1,
            n => further.saturating_mul(1 << (n - 1).min(16)),
        };
        s.tries = s.tries.saturating_add(1);
        s.asked = landing
            .ticks
            .map_or(s.asked, |t| t.min(s.asked))
            .saturating_sub(back);
        self.reposition = Some(s.asked);
        (s.landing, s.decoded, s.last, s.seen) = (None, false, None, 0);
        true
    }

    /// Makes the seek decode from the very start of the stream, where opening the file goes.
    fn go_to_start(&mut self) {
        if let Some(s) = &mut self.seek {
            s.from_start = true;
            (s.landing, s.decoded, s.last, s.seen) = (None, false, None, 0);
        }
        self.reposition = None;
        self.broken = true;
    }

    /// The decode time of the stream's first packet, if the container lists them all.
    fn first_indexed(&self) -> Option<i64> {
        // SAFETY: an open input and its stream; the entry is read before any other call.
        unsafe {
            let ctx = self.input.as_ptr();
            if !damage::complete_index(&self.input) || self.stream >= (*ctx).nb_streams as usize {
                return None;
            }
            let st = *(*ctx).streams.add(self.stream);
            let first = ffi::avformat_index_get_entry(st, 0);
            (!first.is_null()).then(|| (*first).timestamp)
        }
    }

    /// Next decoded frame as a `VideoFrame`, checking the decode path on the first frame.
    fn decode_one(&mut self, control: &DecodeControl) -> Result<Option<VideoFrame>, MediaError> {
        loop {
            let frame = match self.receive(control) {
                Err(MediaError::Damaged { kind, .. })
                    if kind != DamageKind::EndsEarly
                        && self.decoder.hw.is_some()
                        && self.prefs.hardware == HardwarePreference::Prefer =>
                {
                    // Or the device was too busy, or failed: a software decoder says whether
                    // it is the file.
                    self.start_over();
                    self.reopen_software(Fallback::new(FallbackCause::Failed, REFUSED))?;
                    self.restore(control)?;
                    continue;
                }
                frame => frame?,
            };
            let Some(frame) = frame else {
                return Ok(None);
            };
            let Some(frame) = self.check_path(frame)? else {
                // What is left to do is state, so a cancellation or an error from here on is
                // picked up again by the next call.
                self.restore(control)?;
                continue;
            };
            return Ok(Some(self.to_video_frame(frame)?));
        }
    }

    /// Checks on the first frame that the stream is decoded the way it was opened for. `None`
    /// when the GPU turned it down and a software decoder took over, which has to decode it
    /// again from the same place.
    fn check_path(&mut self, frame: OwnedFrame) -> Result<Option<OwnedFrame>, MediaError> {
        if self.verified {
            return Ok(Some(frame));
        }
        let hw_kind = HwDeviceKind::from_pixel_format(frame.get().format);
        let (Some(dev), None) = (&self.decoder.hw, hw_kind) else {
            self.verified = true;
            return Ok(Some(frame));
        };
        if let Some(loss) = self.lost_device() {
            // It turns everything down; the next one may be at its address.
            drop(frame);
            self.start_over();
            return Err(ff_err("hardware decode", loss));
        }
        // The device opened but this stream decoded in software (for example HEVC 4:2:2 on a
        // GPU without that profile). Remember that for this device, then decode again in
        // software from the same place, with proper threads.
        if let Some(format) = self.decoder.format {
            hw::remember_rejected(dev.key, format);
        }
        drop(frame);
        self.start_over();
        if self.prefs.hardware == HardwarePreference::Require {
            return Err(MediaError::PathUnavailable {
                path: "hardware decode",
                reason: REJECTED.into(),
            });
        }
        self.reopen_software(Fallback::new(FallbackCause::Format, REJECTED))?;
        Ok(None)
    }

    fn reopen_software(&mut self, reason: Fallback) -> Result<(), MediaError> {
        let (mut decoder, _) = open_decoder(&self.input, self.stream, &self.prefs, false)?;
        // It starts with the parameter sets in the container's header, the input goes on from
        // the ones it brought last.
        let last = std::mem::take(&mut self.extradata);
        let last = self.new_extradata.take().unwrap_or(last);
        self.extradata = self.header_parameter_sets();
        self.new_extradata = (last != self.extradata).then_some(last);
        self.strict = self.strict.is_some().then(|| Strict::new(&mut decoder));
        self.held = None;
        self.ahead = Ahead::Nothing;
        self.decoder = decoder;
        self.info = session_info(&self.decoder, false, Some(reason));
        self.verified = true;
        Ok(())
    }

    fn to_video_frame(&self, frame: OwnedFrame) -> Result<VideoFrame, MediaError> {
        let f = frame.get();
        let hw_kind = HwDeviceKind::from_pixel_format(f.format);
        let pts = convert::time(f.pts, self.tb)?;
        let duration = (f.duration > 0)
            .then(|| Time::checked_from_ticks(f.duration, self.tb).ok())
            .flatten();
        let (width, height) = (f.width.max(0) as u32, f.height.max(0) as u32);
        let visible = visible(f);
        // SAFETY: a live frame; its color fields are read as numbers, not as enums.
        let color = unsafe { convert::frame_color_tags(frame.0) };

        let (layout, data) = match hw_kind {
            Some(kind) if self.decoder.gpu_frames => {
                if f.hw_frames_ctx.is_null() {
                    return Err(ff_err("hardware frame", "no frames context"));
                }
                // SAFETY: hardware frames carry a frames context describing the software layout.
                let sw = unsafe {
                    let frames = (*f.hw_frames_ctx).data as *const ffi::AVHWFramesContext;
                    read_enum(ptr::addr_of!((*frames).sw_format))
                };
                (
                    convert::pixel_layout(convert::pix_fmt(sw)),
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
                    FrameData::Cpu(Arc::new(FfmpegCpuFrame::new(cpu)?)),
                )
            }
            None => (
                convert::pixel_layout(convert::pix_fmt(f.format)),
                FrameData::Cpu(Arc::new(FfmpegCpuFrame::new(frame)?)),
            ),
        };
        Ok(VideoFrame {
            stream: self.stream as u32,
            pts,
            duration,
            width,
            height,
            visible,
            layout,
            color,
            data,
        })
    }

    /// Moves the demuxer to the keyframe at or before `ticks` and empties the decoder, or says
    /// that the container can't go there. Callers keep the seek in `reposition` until this
    /// succeeds, so a cancelled one is made by the next call.
    fn seek_ticks(&mut self, ticks: i64, control: &DecodeControl) -> Result<bool, MediaError> {
        control.check()?;
        let (r, fired) = {
            let armed = Armed::new(&self.interrupt, control);
            // SAFETY: valid format context and stream index.
            let r = unsafe {
                ffi::av_seek_frame(
                    self.input.as_mut_ptr(),
                    self.stream as i32,
                    ticks,
                    ffi::AVSEEK_FLAG_BACKWARD,
                )
            };
            (r, armed.fired())
        };
        if fired {
            // Interrupted inside the seek: the input may be half way somewhere.
            self.broken = true;
            return Err(MediaError::Cancelled);
        }
        if let Some(code) = io_failure(&mut self.input) {
            self.broken = true;
            return Err(ff_err("seek", av_err(code)));
        }
        if r < 0 {
            return Ok(false);
        }
        self.flush(Some(ticks));
        Ok(true)
    }

    /// Turns a seek cut short toward `time` instead of starting over, and says whether it did:
    /// the same target; or, once the demuxer is placed and decoding forward, a target ahead
    /// of the old one by at most [`GO_ON_AHEAD`] (frames up to it are still to come), or
    /// behind it when the frame shown then is known to be the last one decoded or still to
    /// come.
    fn go_on_toward(&mut self, time: Time) -> bool {
        let Some(s) = &mut self.seek else {
            return false;
        };
        let Goal::At(old) = s.goal else {
            return false;
        };
        if time == old {
            return true;
        }
        let Some(landing) = s.landing else {
            // Nothing decoded yet that a new seek wouldn't decode too.
            return false;
        };
        let reachable = if time > old {
            (time - old).seconds() <= GO_ON_AHEAD
        } else {
            match &s.last {
                Some(l) => l.pts <= time,
                None => landing.pts.is_some_and(|t| t <= time),
            }
        };
        if reachable {
            s.goal = Goal::At(time);
        }
        reachable
    }

    /// Starts a seek to `goal`, whose frame comes next. The demuxer moves at the next
    /// [`FfmpegVideoSession::restore`].
    fn start_seek(&mut self, goal: Goal) {
        let seek = Seek::new(goal, self.tb);
        self.reposition = Some(seek.asked);
        self.seek = Some(seek);
        self.pending = None;
        self.rewind = false;
    }

    // -- keyframes alone -------------------------------------------------------------------

    /// The index entry of a keyframe that isn't hidden by an edit list: the last at or before
    /// `ticks`, or the first after. Its time is when the picture is decoded or shown, which
    /// differs between containers.
    fn key_entry(&self, ticks: i64, after: bool) -> Option<i64> {
        let (mut ticks, flags) = if after {
            (ticks.checked_add(1)?, 0)
        } else {
            (ticks, ffi::AVSEEK_FLAG_BACKWARD)
        };
        // SAFETY: an open input and its stream; the entry is read before any other call.
        unsafe {
            let ctx = self.input.as_ptr();
            // Where times may jump there is no index by time: FFmpeg lists the places it came
            // by while it looked for a time, whatever pictures they hold.
            let jumps = (*(*ctx).iformat).flags & ffi::AVFMT_TS_DISCONT != 0;
            if jumps || self.stream >= (*ctx).nb_streams as usize {
                return None;
            }
            let st = *(*ctx).streams.add(self.stream);
            loop {
                let entry = ffi::avformat_index_get_entry_from_timestamp(st, ticks, flags);
                let entry = entry.as_ref()?;
                if entry.flags() & ffi::AVINDEX_DISCARD_FRAME == 0 {
                    return Some(entry.timestamp);
                }
                if !after || entry.timestamp < ticks {
                    return None;
                }
                ticks = entry.timestamp.checked_add(1)?;
            }
        }
    }

    /// The entry a packet has in the index, if it is a keyframe with one, and when it is shown.
    fn key_of(&self, packet: &ffi::AVPacket) -> Option<(i64, i64)> {
        if packet.flags & ffi::AV_PKT_FLAG_KEY == 0 || packet.pts == NOPTS {
            return None;
        }
        let listed = |t: &i64| *t != NOPTS && self.key_entry(*t, false) == Some(*t);
        let entry = [packet.dts, packet.pts].into_iter().find(listed)?;
        Some((entry, packet.pts))
    }

    /// A seek landed on the packet in `ahead`: a keyframe tells how the index counts time.
    fn landed_on_key(&mut self) {
        // SAFETY: the packet just read.
        let packet = unsafe { &*self.packet.as_ptr() };
        if let Some((entry, shown)) = self.key_of(packet) {
            self.key_shift = self.key_shift.max(shown.checked_sub(entry));
        }
    }

    /// The entries of the keyframes around `time`.
    fn key_entries(&self, time: Time) -> [Option<i64>; 2] {
        let ticks = time.to_ticks(self.tb, Rounding::Down);
        let ticks = ticks.saturating_sub(self.key_shift.unwrap_or(0));
        [false, true].map(|after| self.key_entry(ticks, after))
    }

    /// About when the keyframe of an entry is shown.
    fn key_time(&self, entry: i64) -> Option<Time> {
        let shown = entry.checked_add(self.key_shift.unwrap_or(0))?;
        convert::ts(shown, self.tb)
    }

    /// Decodes the keyframe nearest to `near` and nothing else: its packet, and then the
    /// decoder is told that there are no more, so that it gives the picture out at once. The
    /// decoder and the demuxer are left somewhere else than they were.
    fn decode_key(
        &mut self,
        near: Time,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        let [before, after] = self.key_entries(near);
        let time = |entry: Option<i64>| entry.and_then(|e| self.key_time(e));
        let around = Keyframes {
            before: time(before),
            after: time(after),
        };
        let nearest = around.nearest(near);
        let entry = if nearest.is_some() && nearest == around.after {
            after
        } else {
            before
        };
        let Some(entry) = entry else {
            return Ok(None);
        };
        if self.broken {
            self.reopen(control)?;
        }
        // Demuxers find a keyframe by its time in the index or by about when it is shown, some
        // pictures later. Just before the next one, both find this one.
        let ask = match self.key_entry(entry, true) {
            Some(next) => next - 1,
            None => {
                let group = self
                    .key_entry(entry - 1, false)
                    .map_or(0, |last| entry - last);
                entry.saturating_add(group)
            }
        };
        loop {
            if !self.seek_ticks(ask, control)? {
                return Ok(None);
            }
            self.read(control)?;
            if !matches!(self.ahead, Ahead::Packet) {
                return Ok(None);
            }
            // SAFETY: the packet just read.
            if self.key_of(unsafe { &*self.packet.as_ptr() }).is_none() {
                // Not a keyframe, or one that doesn't say when it is shown.
                return Ok(None);
            }
            self.landed_on_key();
            self.send(&mut 0)?;
            if matches!(self.ahead, Ahead::Nothing) {
                self.drain();
            }
            let Some(frame) = self.receive(control)? else {
                // Damaged, or no picture without the ones before it.
                return Ok(None);
            };
            let whole = frame.get().flags & ffi::AV_FRAME_FLAG_CORRUPT == 0
                && frame.get().decode_error_flags == 0;
            match self.check_path(frame)? {
                Some(frame) if whole => return Ok(Some(self.to_video_frame(frame)?)),
                Some(_) => return Ok(None),
                // In software then.
                None => {}
            }
        }
    }

    /// The next frame. Whatever stops it (a cancellation, damage, an error), what it had
    /// left to do stays to do, and the next call goes on with it.
    fn advance(&mut self, control: &DecodeControl) -> Result<Option<VideoFrame>, MediaError> {
        self.restore(control)?;
        loop {
            let frame = match self.pending.take() {
                Some(f) => Some(f),
                None => match self.decode_one(control) {
                    Err(_) if std::mem::take(&mut self.gave_up) && self.landed_too_late() => {
                        self.restore(control)?;
                        continue;
                    }
                    frame => frame?,
                },
            };
            // Looked at only now: decoding may have started the seek over.
            let Some(s) = &mut self.seek else {
                match &frame {
                    Some(f) => self.place = Some(Place::next(self.place, f.pts)),
                    None => self.nothing_but_damage()?,
                }
                return Ok(frame);
            };
            if !s.decoded {
                // Damage may have taken what came before, or everything there was.
                let untimed = std::mem::take(&mut self.untimed);
                let late = untimed || frame.as_ref().is_none_or(|f| s.goal.is_late(f.pts));
                if late && self.go_back() {
                    self.restore(control)?;
                    continue;
                }
                if frame.is_none() {
                    self.nothing_but_damage()?;
                }
            }
            let Some(s) = &mut self.seek else { continue };
            s.decoded = true;
            match (s.goal, frame) {
                (Goal::At(target), Some(f)) if f.pts <= target => s.last = Some(f),
                (Goal::After(place), Some(f)) if f.pts < place.pts => {}
                (Goal::After(place), Some(f)) if f.pts == place.pts && s.seen < place.passed => {
                    s.seen += 1;
                }
                (_, frame) => {
                    let last = s.last.take();
                    self.seek = None;
                    self.pending = frame;
                    let Some(last) = last else {
                        // What comes next, or (before the first frame) the first.
                        continue;
                    };
                    self.place = Some(Place {
                        pts: last.pts,
                        passed: Place::ALL,
                    });
                    return Ok(Some(last));
                }
            }
        }
    }

    /// Nothing was decoded since a seek landed: goes back further, if there is more.
    fn landed_too_late(&mut self) -> bool {
        self.seek.as_ref().is_some_and(|s| !s.decoded) && self.go_back()
    }

    /// At the end of the stream: an error when there was damage and not one picture.
    fn nothing_but_damage(&mut self) -> Result<(), MediaError> {
        match self.strict.as_mut().and_then(|s| s.pictures.doubt()) {
            Some(found) => Err(found.error(self.stream, self.tb)),
            None => Ok(()),
        }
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

/// When a frame is shown, in stream ticks: its presentation time, or FFmpeg's guess where the
/// container has none. (The guess turns to decode times for good once two frames share a
/// time, so it isn't asked about frames that say.) `None` where neither knows.
fn best_ts(f: &ffi::AVFrame) -> Option<i64> {
    [f.pts, f.best_effort_timestamp]
        .into_iter()
        .find(|&t| t != NOPTS)
}

/// The part of a decoded picture that is to be seen. FFmpeg leaves out what a stream hides at
/// the edges, but of pictures in a graphics card's memory only the right and the bottom: where
/// such a one starts is up to who reads it (`av_frame_apply_cropping`).
pub(crate) fn visible(f: &ffi::AVFrame) -> Rect {
    let rest = |size: i32, from: usize| {
        let size = size.max(0) as u32;
        let from = u32::try_from(from).unwrap_or(size).min(size);
        (from, size - from)
    };
    let (x, width) = rest(f.width, f.crop_left);
    let (y, height) = rest(f.height, f.crop_top);
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// Whether a stream of this profile and pixel layout can be decoded by `ctx`, as far as is
/// known. A hardware context reports its surface format; the stream's layout is in
/// `sw_pix_fmt` then. A different layout would need another surface pool (or isn't decodable
/// on the GPU at all), so it takes a new decoder.
fn same_layout(ctx: &ffi::AVCodecContext, profile: i32, layout: i32) -> bool {
    const NONE: i32 = ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32;
    // SAFETY: fields of a live context.
    let (software, any) = unsafe {
        (
            read_enum(ptr::addr_of!(ctx.sw_pix_fmt)),
            read_enum(ptr::addr_of!(ctx.pix_fmt)),
        )
    };
    let old = if software != NONE { software } else { any };
    let same = |a: i32, b: i32, unknown: i32| a == b || a == unknown || b == unknown;
    same(profile, ctx.profile, ffi::AV_PROFILE_UNKNOWN) && same(layout, old, NONE)
}

/// A stream's parameter sets, as its container stores them.
fn extradata(par: &ffi::AVCodecParameters) -> &[u8] {
    match usize::try_from(par.extradata_size) {
        // SAFETY: FFmpeg keeps `extradata_size` bytes there.
        Ok(n) if n > 0 && !par.extradata.is_null() => unsafe {
            std::slice::from_raw_parts(par.extradata, n)
        },
        _ => &[],
    }
}

/// The parameter sets a packet brings for its decoder, if any.
fn packet_extradata(packet: &ffmpeg_next::Packet) -> Option<&[u8]> {
    let mut size = 0;
    // SAFETY: a live packet, which owns its side data; `size` is how much there is.
    unsafe {
        let data = ffi::av_packet_get_side_data(
            packet.as_ptr(),
            ffi::AVPacketSideDataType::AV_PKT_DATA_NEW_EXTRADATA,
            &mut size,
        );
        (!data.is_null() && size > 0).then(|| std::slice::from_raw_parts(data, size))
    }
}

fn session_info(
    decoder: &Decoder,
    keep_on_gpu: bool,
    fallback_reason: Option<Fallback>,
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
        let callback = Interrupt::callback(&self.interrupt);
        let mut input = open_input_for_decoding_with(path, Some(callback))?;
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
        let (par, ctx) = unsafe { (&*params.as_ptr(), &*self.decoder.inner.as_ptr()) };
        // SAFETY: as above.
        let (medium, id) = unsafe { (raw::media_type(par), raw::codec_id(par)) };
        if medium != raw::VIDEO || id != raw::context_codec_id(ctx) {
            return Ok(false);
        }
        // The new stream's profile and layout, which MOV headers often leave out.
        let format = format_key(&params, ctx.codec);
        let (profile, layout) = format.map_or((par.profile, par.format), |k| (k.profile, k.format));
        // SAFETY: as above.
        let color = unsafe { convert::codecpar_color(par) };
        if par.width != ctx.width
            || par.height != ctx.height
            || !same_layout(ctx, profile, layout)
            || !self.takes(par, color)
        {
            return Ok(false);
        }
        discard_other_streams(&mut input, index);
        self.input = input;
        self.stream = index;
        self.tb = tb;
        self.path = path.to_path_buf();
        let (num, den) = (tb.as_rational().num(), tb.as_rational().den());
        // Drops references to the old stream's frames.
        self.flush(None);
        self.renew_parameter_sets();
        self.container_color = color;
        // SAFETY: valid open decoder. The time base came from an AVRational, so it fits.
        unsafe {
            (*self.decoder.ptr()).pkt_timebase = ffi::AVRational {
                num: num as i32,
                den: den as i32,
            };
        }
        self.seek = None;
        self.reposition = None;
        self.broken = false;
        self.rewind = false;
        self.key_shift = None;
        self.start = None;
        self.place = None;
        // The device may turn down this stream although it took the last one.
        self.decoder.format = format;
        self.verified = self.decoder.hw.is_none();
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
            self.start_seek(Goal::At(time));
        }
        self.restore(control)
    }

    fn next_frame_with(
        &mut self,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        self.advance(control)
    }

    /// From the container's index. MOV and MP4 have it from the start, Matroska reads it with
    /// the first seek, and some have none. Sessions that report damage know none: a keyframe
    /// alone would hide what is wrong around it.
    fn keyframes_around(&self, time: Time) -> Option<Keyframes> {
        if self.strict.is_some() {
            return None;
        }
        let [before, after] = self.key_entries(time);
        let time = |entry: Option<i64>| entry.and_then(|e| self.key_time(e));
        let (before, after) = (time(before), time(after));
        (before.is_some() || after.is_some()).then_some(Keyframes { before, after })
    }

    fn keyframe_with(
        &mut self,
        near: Time,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        control.check()?;
        if self.strict.is_some() {
            return Ok(None);
        }
        let found = self.decode_key(near, control);
        // The next frame, or the seek cut short, is found again from here, however this ended.
        self.start_over();
        self.flush(None);
        found
    }
}

#[cfg(test)]
#[path = "cancel_tests.rs"]
mod cancel_tests;

#[cfg(test)]
#[path = "keyframe_tests.rs"]
mod keyframe_tests;

#[cfg(test)]
#[path = "switch_tests.rs"]
mod switch_tests;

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
        let reason = info.fallback_reason.expect("says why");
        assert_eq!(reason.cause, FallbackCause::NotShared);
        let reason = reason.detail;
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
        s.lose_place();
        let mut got = Vec::new();
        for i in 0.. {
            if i % 37 == 5 {
                s.lose_place();
            }
            match s.next_frame().unwrap() {
                Some(f) => got.push(f.pts),
                None => break,
            }
        }
        assert_eq!(got, reference);
        s.seek(reference[200]).unwrap();
        s.lose_place();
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
