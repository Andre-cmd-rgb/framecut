//! Audio decoding sessions, converted to the engine's mix format.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

use fc_core::{Rational, Rounding, Time, TimeBase};
use fc_media::{AudioBlock, AudioFormat, AudioSession, DamageKind, DamagePolicy, MediaError};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::Ref as _;

use crate::convert::{self, NOPTS};
use crate::damage::{self, Reading};
use crate::frames::OwnedFrame;
use crate::raw;
use crate::{
    AVERROR_EAGAIN, av_err, decoder_for, discard_other_streams, ff_err, io_failure,
    open_input_for_decoding, read_packet,
};

/// Output frames asked of the resampler per call when emptying it at the end of a stream.
const FLUSH_FRAMES: usize = 4096;

/// Samples decoded before a seek target, at least: transform codecs like AAC rebuild each
/// frame from its overlap with the one before, so the first frame after a jump is wrong.
/// Two frames of 1024 samples cover AAC; codecs with a declared pre-roll (Opus) use theirs.
const MIN_PREROLL_SAMPLES: i64 = 2048;

/// MP3 frames decoded before a seek target: a frame's data can start up to 511 bytes before
/// it, which at the lowest usual bit rates is several frames back.
const MP3_PREROLL_FRAMES: i64 = 10;

/// Opus samples (it always has 48 a millisecond) decoded before a seek target. A frame says how
/// much louder or quieter it is than the one before. After the 80 ms that files ask for, a tone
/// can still be off by a sixth, and by 1/14 of that with every 80 ms more.
const OPUS_PREROLL_SAMPLES: i64 = 4 * 3840;

/// How much further back, in seconds, a seek is made again that landed after its target, or where nothing
/// says when the sound is. Ogg pages, which carry the times, last a second.
const FURTHER_BACK: i64 = 2;

/// Damaged packets skipped in a row before decoding gives up: a few minutes of sound at the
/// usual packet sizes. Past that the file is not worth reading to its end.
const MAX_SKIPPED: u32 = 8192;

/// Packets read ahead to see whether the file ends inside them: more than one read of any
/// container holds.
const MAX_CUT: usize = 256;

/// How much earlier to seek, in seconds, when a container refuses to go where it was asked
/// (FLAC files can't be sought into their last frames).
const EARLIER: [i64; 3] = [1, 10, 100];

/// Sample rates sound is recorded at, from telephone lines to DSD. A damaged header can say
/// anything: one hertz would turn a packet into hours of sound, billions into a filter that
/// fills the memory.
const SAMPLE_RATES: std::ops::RangeInclusive<i32> = 1_000..=4_000_000;

/// Samples a frame may become: minutes at any rate, far more than a packet holds.
const MAX_BLOCK_FRAMES: usize = 1 << 24;

/// A resampler for one input layout, format and rate.
struct Resampler {
    ctx: *mut ffi::SwrContext,
    format: i32,
    rate: i32,
    layout: ffi::AVChannelLayout,
}

// SAFETY: owned exclusively by one session.
unsafe impl Send for Resampler {}

impl Drop for Resampler {
    fn drop(&mut self) {
        // SAFETY: we own the context and our copy of the layout.
        unsafe {
            ffi::swr_free(&mut self.ctx);
            ffi::av_channel_layout_uninit(&mut self.layout);
        }
    }
}

impl Resampler {
    /// Whether frames like `f` can go through this resampler. A stream may change its layout
    /// mid-way; feeding a resampler set up for more channels than a frame has would read past
    /// the frame's planes.
    fn accepts(&self, f: &ffi::AVFrame) -> bool {
        // SAFETY: both layouts are initialized.
        f.format == self.format
            && f.sample_rate == self.rate
            && unsafe { ffi::av_channel_layout_compare(&self.layout, &f.ch_layout) } == 0
    }
}

pub struct FfmpegAudioSession {
    path: PathBuf,
    input: Input,
    stream: usize,
    tb: TimeBase,
    decoder: ffmpeg_next::decoder::Audio,
    swr: Option<Resampler>,
    format: AudioFormat,
    packet: ffmpeg_next::Packet,
    draining: bool,
    seek_target: Option<Time>,
    /// A seek was made and nothing decoded yet, to see if it landed early enough.
    landed: bool,
    /// Decoding starts this long before a seek target.
    preroll: Time,
    /// Where the next block starts if its frame carries no timestamp: the end of the last
    /// block (or the stream start, or where a seek went).
    next_start: Time,
    /// Nothing was decoded or sought yet: the first frame is the stream's. Never with a codec
    /// whose frames differ in length, as those that follow don't start where [`on_grid`] says.
    first: bool,
    /// Where the stream's first frame ends, if its times are coarser than a sample.
    origin: Option<Time>,
    /// Samples of the longest frame so far: the first and the last can be cut.
    frame_length: i32,
    /// With [`DamagePolicy::Report`]: how far the stream was read.
    strict: Option<Reading>,
    /// The demuxer finds packets by scanning (see [`damage::scans_for_packets`]). What can't
    /// be decoded may then not be sound at all, so it is kept as `unsure` until sound follows
    /// it, which is `held` while the damage is told.
    scanned: bool,
    unsure: Option<MediaError>,
    held: Option<OwnedFrame>,
    /// Sound was decoded since opening or seeking.
    heard: bool,
    /// Bytes of the smallest piece of sound that can be decoded, where the container says.
    block: usize,
    /// Packets read ahead of `packet`.
    ahead: VecDeque<ffmpeg_next::Packet>,
    /// The file ends inside `packet`, or inside one of those read with it.
    cut: bool,
}

/// When a frame's first sample is, or `NOPTS`.
fn timestamp(f: &ffi::AVFrame) -> i64 {
    if f.best_effort_timestamp != NOPTS {
        f.best_effort_timestamp
    } else {
        f.pts
    }
}

/// Start of a block whose first decoded sample is at `at` (`None` when the frame doesn't
/// say), with `delay` output samples still inside the resampler from before it. Frames
/// without a timestamp continue where the previous block ended, `next`, so they don't all
/// pile up at one time.
fn block_start(at: Option<Time>, delay: i64, rate: u32, next: Time) -> Result<Time, MediaError> {
    let Some(at) = at else {
        return Ok(next);
    };
    // Samples still inside the resampler came before this frame's first one.
    at.checked_sub(Time::from_seconds(Rational::new(delay, i64::from(rate))))
        .map_err(|e| ff_err("audio time", e))
}

/// Where a frame starts that a container places at `at`, to within the `step` it counts in
/// (Matroska: a millisecond). Sound comes in frames of one length, one right after the other
/// from `origin` on, so it is where the nearest of them does. `None` when that is further away:
/// something is missing before it, or the frames differ in length.
fn on_grid(at: Time, origin: Time, frame: TimeBase, step: Time) -> Option<Time> {
    let n = convert::ticks(at.checked_sub(origin).ok()?, frame, Rounding::Nearest)?;
    let start = origin
        .checked_add(Time::checked_from_ticks(n, frame).ok()?)
        .ok()?;
    let off = at.checked_sub(start).ok()?;
    (off.max(-off) <= step).then_some(start)
}

impl std::fmt::Debug for FfmpegAudioSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegAudioSession")
            .field("stream", &self.stream)
            .field("format", &self.format)
            .finish()
    }
}

impl FfmpegAudioSession {
    pub fn open(
        path: &Path,
        stream: u32,
        format: AudioFormat,
        damage: DamagePolicy,
    ) -> Result<FfmpegAudioSession, MediaError> {
        if format.channels == 0 || format.sample_rate == 0 {
            return Err(MediaError::Unsupported(format!(
                "audio format {format:?} has no samples"
            )));
        }
        let mut input = open_input_for_decoding(path)?;
        let index = stream as usize;
        let st = input
            .stream(index)
            .ok_or_else(|| MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            })?;
        let params = st.parameters();
        // SAFETY: parameters of a stream of an open input.
        let par = unsafe { &*params.as_ptr() };
        // SAFETY: as above.
        let (medium, codec) = unsafe { (raw::media_type(par), raw::codec_id(par)) };
        if medium != raw::AUDIO {
            return Err(MediaError::Unsupported(format!(
                "stream {stream} is not audio"
            )));
        }
        let tb = convert::time_base(st.time_base().into())
            .ok_or_else(|| MediaError::Unsupported("stream has no time base".into()))?;
        let start = convert::ts(st.start_time(), tb).unwrap_or(Time::ZERO);
        let preroll = {
            let overlap = if codec == ffi::AVCodecID::AV_CODEC_ID_MP3 as i32 {
                // Containers that aren't MP3 files needn't say how long its frames are.
                MP3_PREROLL_FRAMES * i64::from(par.frame_size.max(1152))
            } else if codec == ffi::AVCodecID::AV_CODEC_ID_OPUS as i32 {
                OPUS_PREROLL_SAMPLES
            } else {
                2 * i64::from(par.frame_size)
            };
            let samples = i64::from(par.seek_preroll)
                .max(overlap)
                .max(MIN_PREROLL_SAMPLES);
            let rate = i64::from(par.sample_rate.max(1));
            Time::from_seconds(Rational::new(samples, rate))
        };
        let one_length = codec != ffi::AVCodecID::AV_CODEC_ID_VORBIS as i32;
        let block = par.block_align.max(1) as usize;
        let codec = decoder_for(codec)?;
        let mut ctx = ffmpeg_next::codec::context::Context::from_parameters(params.clone())
            .map_err(|e| ff_err("audio decoder context", e))?;
        // Without the packet time base, AAC priming samples are skipped but the timestamps
        // are not shifted, so audio would start 160 samples early on the test clips.
        // SAFETY: the context is not open yet.
        unsafe { (*ctx.as_mut_ptr()).pkt_timebase = st.time_base().into() };
        discard_other_streams(&mut input, index);
        let decoder = ctx
            .decoder()
            .open_as(codec)
            .and_then(|d| d.audio())
            .map_err(|e| ff_err("open audio decoder", e))?;
        Ok(FfmpegAudioSession {
            path: path.into(),
            input,
            stream: index,
            tb,
            decoder,
            swr: None,
            format,
            packet: ffmpeg_next::Packet::empty(),
            draining: false,
            seek_target: None,
            landed: false,
            preroll,
            next_start: start,
            first: one_length,
            origin: None,
            frame_length: 0,
            strict: (damage == DamagePolicy::Report).then(Reading::default),
            scanned: false,
            unsure: None,
            held: None,
            heard: false,
            block,
            ahead: VecDeque::new(),
            cut: false,
        })
    }

    /// The next decoded frame, reading packets as needed. `None` at the end of the stream.
    ///
    /// Damaged packets are skipped; with [`DamagePolicy::Report`] they are reported instead.
    /// Audio decoders finish a packet before they take the next, so an error comes right
    /// after the sound before it and belongs to the packet just sent.
    fn receive(&mut self) -> Result<Option<OwnedFrame>, MediaError> {
        if let Some(frame) = self.held.take() {
            return Ok(Some(frame));
        }
        let frame = OwnedFrame::alloc();
        let mut skipped = 0;
        loop {
            // SAFETY: valid decoder and frame.
            let r = unsafe { ffi::avcodec_receive_frame(self.decoder.as_mut_ptr(), frame.0) };
            if r == 0 {
                let f = frame.get();
                let flagged =
                    f.flags & ffi::AV_FRAME_FLAG_CORRUPT != 0 || f.decode_error_flags != 0;
                if flagged && self.strict.is_some() {
                    return Err(self.damaged(DamageKind::Corrupt, "marked by the decoder".into()));
                }
                // Whatever came before the first sound wasn't sound.
                let between = self.unsure.take().filter(|_| self.heard);
                self.heard = true;
                if let Some(e) = between {
                    self.held = Some(frame);
                    return Err(e);
                }
                return Ok(Some(frame));
            }
            if r == ffi::AVERROR_EOF || (r == AVERROR_EAGAIN && self.draining) {
                let cut = self
                    .strict
                    .as_mut()
                    .and_then(|s| s.cut_short(&self.input, self.stream));
                if let Some(found) = cut {
                    return Err(found.error(self.stream, self.tb));
                }
                // What follows the last sound isn't damage; a stream without any sound is.
                return match self.unsure.take() {
                    Some(e) if !self.heard && self.seek_target.is_none() => Err(e),
                    _ => Ok(None),
                };
            }
            if r != AVERROR_EAGAIN {
                self.skip_damage(r, &mut skipped)?;
                continue;
            }
            loop {
                match self.read()? {
                    Ok(()) => {
                        // SAFETY: the packet just read.
                        let packet = unsafe { &*self.packet.as_ptr() };
                        if let Some(s) = &mut self.strict {
                            s.note(packet);
                            self.scanned |= damage::scans_for_packets(&self.input, self.stream);
                        }
                        if damage::is_empty(packet) {
                            continue;
                        }
                        if self.strict.is_some() && self.packet.is_corrupt() && !self.is_last()? {
                            return Err(self.damaged(
                                DamageKind::Undecodable,
                                "the file ends inside the packet".into(),
                            ));
                        }
                        // SAFETY: valid decoder and packet.
                        let r = unsafe {
                            ffi::avcodec_send_packet(
                                self.decoder.as_mut_ptr(),
                                self.packet.as_ptr(),
                            )
                        };
                        if r < 0 && r != AVERROR_EAGAIN {
                            self.skip_damage(r, &mut skipped)?;
                            continue;
                        }
                        break;
                    }
                    Err(ffmpeg_next::Error::Eof) => {
                        // SAFETY: null packet starts draining.
                        unsafe { ffi::avcodec_send_packet(self.decoder.as_mut_ptr(), ptr::null()) };
                        self.draining = true;
                        break;
                    }
                    Err(e) => {
                        if e == ffmpeg_next::Error::InvalidData
                            && let Some(s) = &mut self.strict
                        {
                            // The container itself is damaged from here on.
                            self.draining = true;
                            let found = s.unreadable(e.to_string());
                            return Err(found.error(self.stream, self.tb));
                        }
                        return Err(ff_err("read audio packet", e));
                    }
                }
            }
        }
    }

    /// Reads the next packet of the stream into `packet`.
    fn read(&mut self) -> Result<Result<(), ffmpeg_next::Error>, MediaError> {
        if let Some(p) = self.ahead.pop_front() {
            self.packet = p;
            return Ok(Ok(()));
        }
        loop {
            let read = read_packet(&mut self.packet, &mut self.input);
            if let Some(code) = io_failure(&mut self.input) {
                return Err(ff_err("read audio packet", av_err(code)));
            }
            if read.is_err() || self.packet.stream() == self.stream {
                return Ok(read);
            }
        }
    }

    /// Whether `packet`, which was cut, and others cut with it are the last ones, in a
    /// container that doesn't say how many there should be. That is where a recording was
    /// stopped, or sound written without its length ends, and what is there is intact.
    fn is_last(&mut self) -> Result<bool, MediaError> {
        if self.cut || damage::complete_index(&self.input) {
            return Ok(self.cut);
        }
        let cut = std::mem::replace(&mut self.packet, ffmpeg_next::Packet::empty());
        let mut ahead = VecDeque::new();
        let read = loop {
            let read = self.read();
            if !matches!(read, Ok(Ok(()))) {
                break read;
            }
            let p = std::mem::replace(&mut self.packet, ffmpeg_next::Packet::empty());
            let more = !p.is_corrupt() || ahead.len() >= MAX_CUT;
            ahead.push_back(p);
            if more {
                break Ok(Ok(()));
            }
        };
        ahead.append(&mut self.ahead);
        (self.packet, self.ahead) = (cut, ahead);
        self.cut = read? == Err(ffmpeg_next::Error::Eof);
        Ok(self.cut)
    }

    /// The decoder returned `code` for the packet just sent. Damage is skipped (a moment of
    /// silence is better than losing the rest of the sound) or, where it is to be reported,
    /// returned; everything else is an error.
    fn skip_damage(&mut self, code: i32, skipped: &mut u32) -> Result<(), MediaError> {
        if !damage::is_damage(code) {
            return Err(ff_err("decode audio", av_err(code)));
        }
        *skipped += 1;
        if self.strict.is_some() {
            let error = self.damaged(DamageKind::Undecodable, av_err(code));
            // A few bytes after the last sample are no sound, either.
            let piece = self.cut || !self.packet.size().is_multiple_of(self.block);
            if !(self.scanned || piece) || *skipped > MAX_SKIPPED {
                return Err(error);
            }
            self.unsure.get_or_insert(error);
        }
        if *skipped > MAX_SKIPPED {
            return Err(ff_err("decode audio", av_err(code)));
        }
        Ok(())
    }

    /// Damage in the packet just read.
    fn damaged(&self, kind: DamageKind, detail: String) -> MediaError {
        let at = [self.packet.pts(), self.packet.dts()]
            .into_iter()
            .flatten()
            .find_map(|t| convert::ts(t, self.tb));
        MediaError::Damaged {
            stream: self.stream as u32,
            // Without a timestamp: after the sound before it.
            at: at.unwrap_or(self.next_start),
            kind,
            detail,
        }
    }

    /// The resampler for frames like `f`, created (or replaced, when the stream changed its
    /// layout, format or rate) as needed.
    fn resampler(&mut self, f: &ffi::AVFrame) -> Result<*mut ffi::SwrContext, MediaError> {
        if let Some(r) = self.swr.as_ref().filter(|r| r.accepts(f)) {
            return Ok(r.ctx);
        }
        if !SAMPLE_RATES.contains(&f.sample_rate) {
            return Err(ff_err(
                "audio resampler",
                format!("damaged sample rate {}", f.sample_rate),
            ));
        }
        self.swr = None;
        // SAFETY: zeroed is a valid empty layout; filled by av_channel_layout_default/copy.
        let mut out_layout: ffi::AVChannelLayout = unsafe { std::mem::zeroed() };
        let mut in_layout: ffi::AVChannelLayout = unsafe { std::mem::zeroed() };
        let mut swr = ptr::null_mut();
        // SAFETY: layouts and formats are valid; swr is an out-parameter.
        let r = unsafe {
            ffi::av_channel_layout_default(&mut out_layout, i32::from(self.format.channels));
            let mut r = ffi::av_channel_layout_copy(&mut in_layout, &f.ch_layout);
            if r >= 0 {
                r = ffi::swr_alloc_set_opts2(
                    &mut swr,
                    &out_layout,
                    ffi::AVSampleFormat::AV_SAMPLE_FMT_FLT,
                    self.format.sample_rate as i32,
                    &f.ch_layout,
                    convert::sample_fmt(f.format),
                    f.sample_rate,
                    0,
                    ptr::null_mut(),
                );
            }
            ffi::av_channel_layout_uninit(&mut out_layout);
            if r < 0 { r } else { ffi::swr_init(swr) }
        };
        // The resampler (and the layout copy) are freed by Resampler's drop from here on.
        let resampler = Resampler {
            ctx: swr,
            format: f.format,
            rate: f.sample_rate,
            layout: in_layout,
        };
        if r < 0 || swr.is_null() {
            return Err(ff_err("audio resampler", av_err(r)));
        }
        self.swr = Some(resampler);
        Ok(swr)
    }

    /// When `f`'s first sample is, if it says. Times coarser than a sample are made exact:
    /// decoding would otherwise start up to a step off after every seek, a little differently
    /// each time.
    fn frame_time(&mut self, f: &ffi::AVFrame) -> Result<Option<Time>, MediaError> {
        let first = std::mem::take(&mut self.first);
        let ts = timestamp(f);
        if ts == NOPTS {
            return Ok(None);
        }
        let at = convert::time(ts, self.tb)?;
        let step = Time::from_seconds(self.tb.as_rational());
        let sample = Rational::new(1, i64::from(f.sample_rate.max(1)));
        if step.seconds() <= sample || f.nb_samples <= 0 {
            return Ok(Some(at));
        }
        self.frame_length = self.frame_length.max(f.nb_samples);
        let length = |n: i32| TimeBase::new(n.into(), f.sample_rate.max(1).into());
        if first {
            let long = Time::from_ticks(1, length(f.nb_samples));
            self.origin = at.checked_add(long).ok();
        }
        let exact = |origin| on_grid(at, origin, length(self.frame_length), step);
        Ok(Some(self.origin.and_then(exact).unwrap_or(at)))
    }

    fn convert(&mut self, frame: &OwnedFrame) -> Result<AudioBlock, MediaError> {
        let f = frame.get();
        let swr = self.resampler(f)?;
        let ch = self.format.channels as usize;
        // SAFETY: valid resampler.
        let capacity = unsafe { ffi::swr_get_out_samples(swr, f.nb_samples) }.max(0) as usize;
        if capacity > MAX_BLOCK_FRAMES {
            return Err(ff_err(
                "audio resampler",
                format!("{} samples in one frame", f.nb_samples),
            ));
        }
        let mut out = vec![0f32; capacity * ch];
        let out_ptr = out.as_mut_ptr() as *mut u8;
        // SAFETY: valid resampler.
        let delay = unsafe { ffi::swr_get_delay(swr, i64::from(self.format.sample_rate)) };
        // SAFETY: the output buffer holds `capacity` frames; the input planes are the frame's,
        // in the layout the resampler was set up for.
        let n = unsafe {
            ffi::swr_convert(
                swr,
                &out_ptr,
                capacity as i32,
                f.extended_data as *const *const u8,
                f.nb_samples,
            )
        };
        if n < 0 {
            return Err(ff_err("resample", av_err(n)));
        }
        out.truncate(n as usize * ch);
        // Uncompressed sound has nothing else that shows its damage, and mixing would make it
        // silent.
        if self.strict.is_some() && !out.iter().all(|s| s.is_finite()) {
            let detail = "samples that are no numbers".into();
            return Err(self.damaged(DamageKind::Corrupt, detail));
        }
        let at = self.frame_time(f)?;
        let rate = self.format.sample_rate;
        let start = block_start(at, delay, rate, self.next_start)?;
        let frames = (out.len() / ch) as i64;
        self.next_start = start
            .checked_add(Time::from_seconds(Rational::new(frames, i64::from(rate))))
            .map_err(|e| ff_err("audio time", e))?;
        Ok(AudioBlock {
            stream: self.stream as u32,
            start,
            format: self.format,
            samples: Arc::from(out),
        })
    }

    /// At the end of the stream: the samples still inside the resampler (a rate converter
    /// holds back the last few for its filter), as a block right after the last one. Asks
    /// with no input until the resampler gives nothing more, as FFmpeg's contract says.
    /// `None` when it held nothing; the resampler is gone afterwards.
    fn flush(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        let Some(swr) = self.swr.take() else {
            return Ok(None);
        };
        let ch = self.format.channels as usize;
        let mut out: Vec<f32> = Vec::new();
        loop {
            let at = out.len();
            out.resize(at + FLUSH_FRAMES * ch, 0.0);
            let out_ptr = out[at..].as_mut_ptr() as *mut u8;
            // SAFETY: valid resampler; the output holds `FLUSH_FRAMES` frames; no input.
            let n =
                unsafe { ffi::swr_convert(swr.ctx, &out_ptr, FLUSH_FRAMES as i32, ptr::null(), 0) };
            if n < 0 {
                return Err(ff_err("resample", av_err(n)));
            }
            out.truncate(at + n as usize * ch);
            if n == 0 {
                break;
            }
        }
        if out.is_empty() {
            return Ok(None);
        }
        let rate = self.format.sample_rate;
        let start = self.next_start;
        let frames = (out.len() / ch) as i64;
        self.next_start = start
            .checked_add(Time::from_seconds(Rational::new(frames, i64::from(rate))))
            .map_err(|e| ff_err("audio time", e))?;
        Ok(Some(AudioBlock {
            stream: self.stream as u32,
            start,
            format: self.format,
            samples: Arc::from(out),
        }))
    }

    /// Goes to the start of the stream, by opening the file again, and says when that is.
    fn reopen(&mut self) -> Result<Time, MediaError> {
        let mut input = open_input_for_decoding(&self.path)?;
        let start = input.stream(self.stream).and_then(|st| {
            // SAFETY: parameters of a stream of an open input, and the open decoder.
            let same_codec = unsafe {
                raw::codec_id(st.parameters().as_ptr())
                    == raw::context_codec_id(&*self.decoder.as_ptr())
            };
            let same = same_codec && convert::time_base(st.time_base().into()) == Some(self.tb);
            same.then(|| convert::ts(st.start_time(), self.tb).unwrap_or(Time::ZERO))
        });
        let start = start.ok_or_else(|| {
            let what = format!("reopen {}", self.path.display());
            ff_err(&what, "the file changed")
        })?;
        discard_other_streams(&mut input, self.stream);
        self.input = input;
        Ok(start)
    }

    /// Goes to `from`, early enough that the frame holding `time` decodes correctly; the
    /// samples before `time` are dropped in `next_block`. That can be before zero, where
    /// priming samples are, but some demuxers refuse negative targets.
    fn seek_from(&mut self, time: Time, from: Time) -> Result<(), MediaError> {
        let earlier = EARLIER.map(|s| from.checked_sub(Time::from_secs_int(s)).unwrap_or(from));
        let targets = [from, from.max(Time::ZERO), time].into_iter();
        let targets = targets.chain(earlier.map(|t| t.max(Time::ZERO)));
        let seek = |input: &mut Input, t: Time| {
            // SAFETY: valid format context and stream index.
            unsafe {
                ffi::av_seek_frame(
                    input.as_mut_ptr(),
                    self.stream as i32,
                    convert::seek_ticks(t, self.tb),
                    ffi::AVSEEK_FLAG_BACKWARD,
                )
            }
        };
        let from = match targets.into_iter().find(|&t| seek(&mut self.input, t) >= 0) {
            Some(from) => from,
            // Half-copied MXF files can't be sought in: everything before `time` is read.
            None => self.reopen()?,
        };
        // SAFETY: valid decoder.
        unsafe { ffi::avcodec_flush_buffers(self.decoder.as_mut_ptr()) };
        self.swr = None;
        self.draining = false;
        self.first = false;
        self.seek_target = Some(time);
        (self.unsure, self.held, self.heard) = (None, None, false);
        (self.ahead, self.cut) = (VecDeque::new(), false);
        if let Some(s) = &mut self.strict {
            s.restart(Some(convert::seek_ticks(from, self.tb)));
        }
        // Every packet of an audio stream is a seek point, so decoding resumes at about
        // `from`; the best guess for a first frame without a timestamp.
        self.next_start = if time.is_negative() {
            from
        } else {
            from.max(Time::ZERO)
        };
        Ok(())
    }

    /// Whether `frame`, the first one after a seek, comes after what was asked for, or
    /// doesn't say when it comes.
    fn is_late(&self, frame: &ffi::AVFrame) -> bool {
        let ts = timestamp(frame);
        let late = |target| convert::ts(ts, self.tb).is_none_or(|t| t > target);
        self.seek_target.is_some_and(late)
    }
}

impl AudioSession for FfmpegAudioSession {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.seek_from(time, time.checked_sub(self.preroll).unwrap_or(time))?;
        self.landed = true;
        Ok(())
    }

    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        loop {
            let landed = std::mem::take(&mut self.landed);
            let frame = self.receive()?;
            if landed
                && let Some(target) = self.seek_target
                && frame.as_ref().is_none_or(|f| self.is_late(f.get()))
            {
                let from = target.checked_sub(self.preroll.max(Time::from_secs_int(FURTHER_BACK)));
                self.seek_from(target, from.unwrap_or(target))?;
                continue;
            }
            let mut block = match frame {
                Some(frame) => self.convert(&frame)?,
                None => match self.flush()? {
                    Some(tail) => tail,
                    None => return Ok(None),
                },
            };
            if block.samples.is_empty() {
                continue;
            }
            let Some(target) = self.seek_target else {
                return Ok(Some(block));
            };
            let rate = Rational::from_int(i64::from(self.format.sample_rate));
            // The block ends where the next one would start.
            if self.next_start <= target {
                continue;
            }
            // Trim the samples before the target.
            let too_far = |e| ff_err("audio time", e);
            let early = target.checked_sub(block.start).map_err(too_far)?;
            let skip = early.checked_scale(rate).map_err(too_far)?;
            let skip = skip.seconds().floor().clamp(0, block.frames() as i64);
            if skip > 0 {
                let ch = self.format.channels as usize;
                block.samples = Arc::from(&block.samples[skip as usize * ch..]);
                block.start = block
                    .start
                    .checked_add(Time::from_seconds(Rational::from_int(skip) / rate))
                    .map_err(too_far)?;
            }
            self.seek_target = None;
            return Ok(Some(block));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_without_timestamps_continue_from_the_last_block() {
        let at = |s: i64| Time::from_seconds(Rational::new(s, 48_000));
        let start = |s, delay, next| block_start(s, delay, 48_000, next);
        // A timestamped frame starts at its timestamp, minus what the resampler still held.
        assert_eq!(start(Some(at(4800)), 0, at(0)).unwrap(), at(4800));
        assert_eq!(start(Some(at(4800)), 32, at(0)).unwrap(), at(4768));
        // One without continues where the previous block ended, not at zero.
        assert_eq!(start(None, 0, at(5824)).unwrap(), at(5824));
        assert_eq!(start(None, 32, at(5824)).unwrap(), at(5824));
        // A damaged timestamp is an error, not a panic.
        assert!(convert::time(i64::MAX, TimeBase::new(1001, 48_000)).is_err());
    }

    #[test]
    fn frames_with_rounded_times_go_where_the_last_one_ended() {
        let samples = |s: i64| Time::from_seconds(Rational::new(s, 48_000));
        let ms = |n: i64| Time::from_ticks(n, TimeBase::new(1, 1000));
        let frame = TimeBase::new(1024, 48_000);
        let start = |at| on_grid(at, samples(1000), frame, ms(1));
        for n in [-1, 0, 1, 2, 3, 100_000] {
            let exact = samples(1000 + n * 1024);
            let rounded = ms(exact.to_ticks(TimeBase::new(1, 1000), Rounding::Nearest));
            assert_eq!(start(rounded), Some(exact), "frame {n}");
        }
        // After a hole, or where frames have other lengths, only the container knows.
        assert_eq!(start(samples(1000) + ms(30)), None);
    }

    /// Vorbis's frames differ in length, so they aren't where frames of one length would be:
    /// only the container's milliseconds say where they are.
    #[test]
    fn vorbis_in_matroska_is_where_the_container_says() {
        // Clicks over silence, which it codes in short and long frames.
        let clicks = |t: f64| {
            let since = t % 0.083;
            (since * 9_000.0).sin() * (-since * 600.0).exp()
        };
        let file = crate::testutil::sound_in(c"libvorbis", 0, c"matroska", "clicks.mka", clicks);
        let Some(file) = file else { return };
        let format = AudioFormat {
            channels: 1,
            ..AudioFormat::STEREO_48K
        };
        let mut s = FfmpegAudioSession::open(&file, 0, format, DamagePolicy::Report).unwrap();
        let samples = |n| Time::from_seconds(Rational::new(n, 48_000));
        let (mut n, mut lengths) = (0, std::collections::HashSet::new());
        while let Some(block) = s.next_block().unwrap() {
            let off = (block.start - samples(n)).as_secs_f64().abs();
            assert!(off < 0.000_51, "{:.2} ms off at sample {n}", off * 1000.0);
            lengths.insert(block.frames());
            n += block.frames() as i64;
        }
        assert!(n > 90_000 && lengths.len() > 2, "{n}: {lengths:?}");
    }

    /// Matroska counts milliseconds, which hold 48 samples: a clip was up to half of one off,
    /// by another amount after every seek.
    #[test]
    fn a_seek_in_matroska_lands_on_the_sample() {
        use crate::testutil::tone_in;
        // Frames of 85.33 ms, and of 20 ms after a first one that is cut to 13.5.
        for (encoder, frame, near) in [(c"flac", 4096, 0.0), (c"libopus", 0, 1e-3)] {
            let name = format!("rounded-{frame}.mka");
            let Some(file) = tone_in(encoder, frame, c"matroska", &name) else {
                continue;
            };
            let format = AudioFormat {
                channels: 1,
                ..AudioFormat::STEREO_48K
            };
            let mut s = FfmpegAudioSession::open(&file, 0, format, DamagePolicy::Report).unwrap();
            let first = s.next_block().unwrap().unwrap();
            assert_eq!(first.start, Time::ZERO, "{encoder:?}");
            let mut whole = first.samples.to_vec();
            whole.extend(read_all(&mut s).0);
            for n in (100..90_000).step_by(3_777) {
                let at = Time::from_seconds(Rational::new(n as i64, 48_000));
                s.seek(at).unwrap();
                let block = s.next_block().unwrap().unwrap();
                assert_eq!(block.start, at, "{encoder:?}: sample {n}");
                for (i, (a, b)) in block.samples.iter().zip(&whole[n..]).enumerate() {
                    assert!(
                        (a - b).abs() <= near,
                        "{encoder:?}: {a}, not {b}, {i} from {n}"
                    );
                }
            }
        }
    }

    /// Writes a WAV file of interleaved 32-bit float `samples`, then `extra` bytes of data:
    /// fewer than one sample frame, which the decoder refuses as a damaged packet.
    fn write_wav(path: &Path, rate: u32, channels: u16, samples: &[f32], extra: usize) {
        let data = samples.len() * 4 + extra;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&((36 + data + data % 2) as u32).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        b.extend_from_slice(&channels.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&rate.wrapping_mul(u32::from(channels) * 4).to_le_bytes());
        b.extend_from_slice(&(channels * 4).to_le_bytes());
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(data as u32).to_le_bytes());
        for s in samples {
            b.extend_from_slice(&s.to_le_bytes());
        }
        b.resize(b.len() + extra + data % 2, 0);
        std::fs::write(path, b).unwrap();
    }

    fn temp_wav(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("fc-ffmpeg-{name}-{}.wav", std::process::id()))
    }

    /// Every block until the end (or the first error), checking they follow each other.
    /// (Within a sample: when resampling, a block's start comes from its frame's timestamp,
    /// which falls between output samples.)
    fn read_all(s: &mut FfmpegAudioSession) -> (Vec<f32>, Result<(), MediaError>) {
        let mut out = Vec::new();
        let mut next: Option<Time> = None;
        loop {
            match s.next_block() {
                Ok(Some(b)) => {
                    if let Some(t) = next {
                        let gap = (b.start - t).as_secs_f64().abs();
                        assert!(
                            gap * f64::from(b.format.sample_rate) < 1.0,
                            "blocks follow each other: {} after {t}",
                            b.start
                        );
                    }
                    next = Some(
                        b.start
                            + Time::from_seconds(Rational::new(
                                b.frames() as i64,
                                i64::from(b.format.sample_rate),
                            )),
                    );
                    out.extend_from_slice(&b.samples);
                }
                Ok(None) => return (out, Ok(())),
                Err(e) => return (out, Err(e)),
            }
        }
    }

    #[test]
    fn samples_that_are_no_numbers_are_damage() {
        let at = 12_000;
        for damage in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut samples = vec![0.25; 2 * 48_000];
            samples[2 * at] = damage;
            let path = crate::testutil::TempFile::new(&format!("number-{damage}.wav"));
            write_wav(&path, 48_000, 2, &samples, 0);
            crate::init();
            let format = AudioFormat::STEREO_48K;
            let mut s = FfmpegAudioSession::open(&path, 0, format, DamagePolicy::Tolerate).unwrap();
            assert_eq!(read_all(&mut s).0.len(), samples.len(), "{damage}");
            let mut s = FfmpegAudioSession::open(&path, 0, format, DamagePolicy::Report).unwrap();
            let (before, result) = read_all(&mut s);
            assert!(before.iter().all(|&s| s == 0.25), "{damage}");
            let e = result.unwrap_err();
            let MediaError::Damaged {
                at: found, kind, ..
            } = &e
            else {
                panic!("{damage}: {e}");
            };
            assert_eq!(*kind, DamageKind::Corrupt);
            // The start of the packet it is in: right after what was returned.
            let frames = Rational::from_int(before.len() as i64 / 2);
            assert_eq!(
                *found,
                Time::from_seconds(frames / Rational::from_int(48_000))
            );
            assert!(before.len() <= 2 * at, "{damage}: {} samples", before.len());
        }
    }

    #[test]
    fn sample_rates_no_sound_has_are_refused() {
        for rate in [1, 999, 4_000_001, i32::MAX as u32] {
            let path = crate::testutil::TempFile::new(&format!("rate-{rate}.wav"));
            write_wav(&path, rate, 2, &[0.5; 8192], 0);
            crate::init();
            let format = AudioFormat::STEREO_48K;
            let opened = FfmpegAudioSession::open(&path, 0, format, DamagePolicy::Tolerate);
            let e = opened.and_then(|mut s| s.next_block()).unwrap_err();
            assert!(e.to_string().contains("sample rate"), "{rate}: {e}");
        }
    }

    #[test]
    fn resampling_keeps_the_last_samples() {
        crate::init();
        // One second at 44.1 kHz with a click on the first and the last sample.
        let n = 44_100;
        let mut samples = vec![0f32; n * 2];
        for i in [0, n - 1] {
            samples[i * 2] = 1.0;
            samples[i * 2 + 1] = 1.0;
        }
        let path = temp_wav("resample-tail");
        write_wav(&path, 44_100, 2, &samples, 0);
        let mut s =
            FfmpegAudioSession::open(&path, 0, AudioFormat::STEREO_48K, DamagePolicy::Report)
                .unwrap();
        let (out, end) = read_all(&mut s);
        let _ = std::fs::remove_file(&path);
        end.unwrap();
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        // Exactly one second at 48 kHz, give or take a sample of rounding.
        assert!(
            left.len().abs_diff(48_000) <= 1,
            "{} frames instead of 48000",
            left.len()
        );
        let peak = |range: std::ops::Range<usize>| {
            range
                .map(|i| (i, left[i].abs()))
                .fold((0, 0f32), |a, b| if b.1 > a.1 { b } else { a })
        };
        // The first click at output sample 0, the last at 44099 * 48000 / 44100 = 47998.9.
        let (at, v) = peak(0..16);
        assert!(at <= 1 && v > 0.5, "first click: {v} at {at}");
        let (at, v) = peak(left.len() - 16..left.len());
        assert!(
            (47_997..=47_999).contains(&at) && v > 0.5,
            "last click: {v} at {at}"
        );
        // Silence in between.
        let (at, v) = peak(64..left.len() - 64);
        assert!(v < 1e-3, "{v} at {at}");
        // Nothing more after the end.
        assert!(s.next_block().unwrap().is_none());
    }

    #[test]
    fn mp3_seeks_start_where_the_bits_do() {
        crate::init();
        // MPEG-1 layer III, 32 kbit/s, 44.1 kHz: 104 bytes a frame, whose data may start 511
        // bytes earlier.
        let mut frame = [0u8; 104];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x10, 0x00]);
        let path = crate::testutil::TempFile::new("bits.mp3");
        std::fs::write(&*path, frame.repeat(100)).unwrap();
        let format = AudioFormat::STEREO_48K;
        let s = FfmpegAudioSession::open(&path, 0, format, DamagePolicy::Report).unwrap();
        assert!(s.preroll >= Time::from_seconds(Rational::new(6 * 1152, 44_100)));
    }

    /// Recorders that are stopped, and programs that write to a pipe, leave WAV files without
    /// their real length, and others end with a few stray bytes. Every sample is there.
    #[test]
    fn where_uncompressed_sound_ends_is_not_damage() {
        crate::init();
        let samples: Vec<f32> = (0..20_001 * 2).map(|i| (i % 7) as f32 / 8.0).collect();
        let path = crate::testutil::TempFile::new("open-end.wav");
        let declared = samples.len() as u32 * 4;
        for (length, stray) in [
            (declared, 0),
            (declared + 3, 3),
            (0, 0),
            (0, 5),
            (u32::MAX, 0),
            (0x7fff_f000, 7),
        ] {
            write_wav(&path, 48_000, 2, &samples, stray);
            let mut bytes = std::fs::read(&*path).unwrap();
            bytes[40..44].copy_from_slice(&length.to_le_bytes());
            bytes.truncate(44 + declared as usize + stray);
            std::fs::write(&*path, bytes).unwrap();
            let format = AudioFormat::STEREO_48K;
            for policy in [DamagePolicy::Tolerate, DamagePolicy::Report] {
                let what = format!("{length:#x} declared, {stray} stray, {policy:?}");
                let mut s = FfmpegAudioSession::open(&path, 0, format, policy).unwrap();
                let (heard, end) = read_all(&mut s);
                assert!(end.is_ok(), "{what}: {end:?}");
                assert!(heard == samples, "{what}: {} samples", heard.len() / 2);
                s.seek(Time::from_seconds(Rational::new(19_900, 48_000)))
                    .unwrap();
                let (heard, end) = read_all(&mut s);
                assert!(end.is_ok(), "{what}, after a seek: {end:?}");
                assert!(heard == samples[19_900 * 2..], "{what}, after a seek");
            }
        }
    }
}
