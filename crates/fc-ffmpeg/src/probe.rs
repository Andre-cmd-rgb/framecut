//! Probing: container and stream metadata.
//!
//! A description is what `avformat_find_stream_info` leaves in the format context: that is the
//! reference ([`probe_full`]). It reads up to `probesize` (5 MB) of packets from the start of
//! the file and decodes some of them, which is most of a cold import's time.
//!
//! For MOV and MP4 files [`probe`] replays that function instead of running it. The demuxer's
//! sample index, built from the header, says which packets it would read before it stops (its
//! read order is replayed sample by sample); the decoders are opened with the options it uses;
//! only the first packets it would decode are read and decoded, everything else is skipped; the
//! decoders' parameters are copied back with its rules and the container timing is computed
//! with its formula. Whatever the replay can't reproduce with certainty falls back to the
//! reference: other containers, codecs outside a short list, a stream that needs more than one
//! packet, streams the demuxer discards (a chapter track), stream groups other than track
//! references, read orders the file layout and the replay disagree on, anything FFmpeg warns
//! about.
//! Both paths give identical descriptions; the tests compare them field by field. The replay
//! follows FFmpeg 9.1 (`libavformat/demux.c` and `mov.c`); update it with FFmpeg.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::io::{Read, Seek, SeekFrom};
use std::os::raw::c_int;
use std::path::Path;
use std::ptr;

use fc_core::{Rational, Time, TimeBase};
use fc_media::{
    AudioStreamInfo, MediaError, SourceDescription, StreamDescription, StreamKind, VideoStreamInfo,
};
use ffmpeg_next::ffi;

use crate::convert::{self, NOPTS, cstr};
use crate::raw::{self, read_enum, write_enum};
use crate::{AVERROR_EAGAIN, log, open_container, open_input, open_input_far};

/// Which path [`probe_with_mode`] took.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbePath {
    Fast,
    Fallback(&'static str),
}

pub fn probe(path: &Path, probed_by: String) -> Result<SourceDescription, MediaError> {
    match fast_probe(path) {
        Ok(input) => Ok(describe(&input, path, probed_by)),
        Err(_) => probe_full(path, probed_by),
    }
}

/// The reference: the description after `avformat_find_stream_info`.
pub(crate) fn probe_full(path: &Path, probed_by: String) -> Result<SourceDescription, MediaError> {
    let mut input = open_input(path)?;
    if has_unknown_pictures(&input) {
        // What is known of the rest is as good as it was.
        input = open_input_far(path).unwrap_or(input);
    }
    Ok(describe(&input, path, probed_by))
}

/// Whether `input` has pictures that can be decoded, of which nothing says how they are stored.
fn has_unknown_pictures(input: &ffmpeg_next::format::context::Input) -> bool {
    input.streams().any(|s| {
        let params = s.parameters();
        // SAFETY: a stream of an open input and its parameters.
        unsafe {
            let par = params.as_ptr();
            raw::media_type(par) == raw::VIDEO
                && (*s.as_ptr()).disposition & ffi::AV_DISPOSITION_ATTACHED_PIC == 0
                && convert::pix_fmt((*par).format) == ffi::AVPixelFormat::AV_PIX_FMT_NONE
                && raw::find_decoder(raw::codec_id(par)).is_some()
        }
    })
}

#[cfg(test)]
pub(crate) fn probe_with_mode(
    path: &Path,
    probed_by: String,
) -> Result<(SourceDescription, ProbePath), MediaError> {
    match fast_probe(path) {
        Ok(input) => Ok((describe(&input, path, probed_by), ProbePath::Fast)),
        Err(reason) => Ok((probe_full(path, probed_by)?, ProbePath::Fallback(reason))),
    }
}

/// The fast path's outcome: the value, or why the reference has to run instead.
type Replayed<T> = Result<T, &'static str>;

/// The container with its parameters as `avformat_find_stream_info` would leave them. Fails,
/// with the reason, whenever that can't be reproduced with certainty, including when the file
/// doesn't open (the reference then reports the error).
fn fast_probe(path: &Path) -> Replayed<ffmpeg_next::format::context::Input> {
    // Both paths read the header the same way, so its warnings matter only where they mean
    // something the replay doesn't model (an external track the demuxer won't read, say):
    // all but the known harmless ones fall back.
    let (opened, warnings) = log::capture(|| open_container(path));
    let mut input = opened.map_err(|_| "could not open")?;
    if !warnings.iter().all(|w| harmless_header_warning(w)) {
        return Err("FFmpeg warned while reading the header");
    }
    // During the replay any warning (a damaged packet, a profile the decoder doesn't know)
    // falls back.
    // SAFETY: an open input context, used on this thread only.
    let (replayed, warnings) = log::capture(|| unsafe { replay_stream_info(input.as_mut_ptr()) });
    replayed?;
    if !warnings.is_empty() {
        return Err("FFmpeg logged a warning");
    }
    Ok(input)
}

/// Header warnings that change nothing the replay depends on: the MOV demuxer skipping a
/// metadata item that isn't text (Blackmagic Camera writes some), which it does the same way
/// for the reference.
fn harmless_header_warning(line: &str) -> bool {
    line.starts_with("Skipping unhandled metadata ")
}

/// FFmpeg's MOV/MP4 demuxer, the only one whose read order is replayed.
const MOV_DEMUXER: &CStr = c"mov,mp4,m4a,3gp,3g2,mj2";

/// Video codecs whose decoders are replayed. HEVC needs no packet (its parameters come from
/// the `hvcC` header), H.264 and ProRes one each.
const VIDEO_CODECS: [ffi::AVCodecID; 3] = [
    ffi::AVCodecID::AV_CODEC_ID_H264,
    ffi::AVCodecID::AV_CODEC_ID_HEVC,
    ffi::AVCodecID::AV_CODEC_ID_PRORES,
];

/// Audio codecs whose decoders are replayed: AAC (one packet, the decoder has
/// `AV_CODEC_CAP_CHANNEL_CONF`) and PCM (no packet).
const AUDIO_CODECS: [ffi::AVCodecID; 11] = [
    ffi::AVCodecID::AV_CODEC_ID_AAC,
    ffi::AVCodecID::AV_CODEC_ID_PCM_S16LE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_S16BE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_S24LE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_S24BE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_S32LE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_S32BE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_F32LE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_F32BE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_F64LE,
    ffi::AVCodecID::AV_CODEC_ID_PCM_F64BE,
];

/// Decoders the replay may hand a packet, and whether they have
/// `FF_CODEC_CAP_SKIP_FRAME_FILL_PARAM` (internal to libavcodec, so listed here from FFmpeg
/// 9.1's sources): `try_decode_frame` sets `skip_frame` to `AVDISCARD_ALL` for those.
const PACKET_DECODERS: [(&CStr, bool); 4] = [
    (c"h264", false),
    (c"hevc", true),
    (c"prores", true),
    (c"aac", false),
];

/// What the replay knows about one stream.
struct Track {
    st: *mut ffi::AVStream,
    /// Audio or video: `avformat_find_stream_info` reads at least one packet of it.
    media: bool,
    /// Sample index entries (every sample of a non-fragmented MOV, from the header).
    entries: c_int,
    /// The stream's time base is `1/time_scale` (checked).
    time_scale: i64,
}

/// Index entry `idx` of `st`, copied.
///
/// # Safety
///
/// `st` is a stream of an open format context.
unsafe fn index_entry(st: *mut ffi::AVStream, idx: c_int) -> Replayed<(i64, i64, i64)> {
    // SAFETY: per the contract; FFmpeg bounds-checks `idx` and returns null outside.
    let e = unsafe { ffi::avformat_index_get_entry(st, idx) };
    if e.is_null() {
        return Err("sample index entry missing");
    }
    // SAFETY: a live entry of the stream's index.
    let e = unsafe { &*e };
    if e.timestamp == NOPTS || e.pos < 0 {
        return Err("sample index entry without time or position");
    }
    Ok((e.pos, e.timestamp, i64::from(e.size().max(0))))
}

/// Makes the format context look as `avformat_find_stream_info` would leave it, or says why
/// that can't be replayed for this file.
///
/// # Safety
///
/// `ic` is an open input format context, used on this thread only.
unsafe fn replay_stream_info(ic: *mut ffi::AVFormatContext) -> Replayed<()> {
    // SAFETY: `ic` is open; its streams, parameters and index entries are live and owned by it.
    unsafe {
        let iformat = (*ic).iformat;
        if iformat.is_null() || CStr::from_ptr((*iformat).name) != MOV_DEMUXER {
            return Err("not a MOV/MP4 container");
        }
        if (*ic).ctx_flags & ffi::AVFMTCTX_NOHEADER != 0
            || (*ic).nb_streams == 0
            || (*ic).nb_programs != 0
        {
            return Err("container layout not replayed");
        }
        if (*ic).pb.is_null() || (*(*ic).pb).seekable & ffi::AVIO_SEEKABLE_NORMAL == 0 {
            return Err("input not seekable");
        }
        if (*ic).probesize <= 0 {
            return Err("no probe size");
        }
        // A group that isn't a plain reference between tracks (timed metadata describing a
        // video track, say) means a layout the replay doesn't model: IAMF audio, whose
        // packets aren't the samples of the index, image grids, layered video.
        for i in 0..(*ic).nb_stream_groups as usize {
            let group = *(*ic).stream_groups.add(i);
            if read_enum(ptr::addr_of!((*group).type_))
                != ffi::AVStreamGroupParamsType::AV_STREAM_GROUP_PARAMS_TREF as i32
            {
                return Err("stream group not replayed");
            }
        }

        let tracks = tracks(ic)?;
        let reached = first_packets_read(ic, &tracks)?;
        let contexts = replay_decoders(ic, &tracks, &reached)?;

        // `avformat_find_stream_info` copies every stream's codec context back
        // (`parameters_from_context`).
        for (track, ctx) in tracks.iter().zip(&contexts) {
            parameters_from_context((*track.st).codecpar, ctx.0)?;
        }
        // `estimate_timings`: every stream has a start and a duration (checked), so
        // `fill_all_stream_timings` adds nothing to `update_stream_timings`, which is
        // idempotent.
        update_stream_timings(ic);
        Ok(())
    }
}

/// Checks every stream is one the replay handles and collects what it needs.
///
/// # Safety
///
/// `ic` is an open input format context.
unsafe fn tracks(ic: *mut ffi::AVFormatContext) -> Replayed<Vec<Track>> {
    // SAFETY: per the contract.
    unsafe {
        let mut tracks = Vec::with_capacity((*ic).nb_streams as usize);
        for i in 0..(*ic).nb_streams as usize {
            let st = *(*ic).streams.add(i);
            let par = (*st).codecpar;
            let tb = (*st).time_base;
            // The demuxer marks a chapter track, and a data track whose samples all have no
            // duration, to be discarded: it then skips their samples, which
            // `avformat_find_stream_info` never reads or counts. The replay counts every
            // sample it passes.
            if read_enum(ptr::addr_of!((*st).discard)) != ffi::AVDiscard::AVDISCARD_DEFAULT as i32 {
                return Err("stream discarded by the demuxer");
            }
            if tb.num != 1 || tb.den <= 0 {
                return Err("stream time base not 1/n");
            }
            if (*st).start_time == NOPTS || (*st).duration == NOPTS {
                return Err("stream without start or duration");
            }
            if (*st).disposition & ffi::AV_DISPOSITION_ATTACHED_PIC != 0 {
                return Err("attached picture");
            }
            let id = raw::codec_id(par);
            let media = match raw::media_type(par) {
                raw::VIDEO => {
                    if !VIDEO_CODECS.iter().any(|&c| c as i32 == id) {
                        return Err("video codec not replayed");
                    }
                    let (r, a) = ((*st).r_frame_rate, (*st).avg_frame_rate);
                    if r.num <= 0 || r.den <= 0 || a.num <= 0 || a.den <= 0 {
                        return Err("video stream without frame rates");
                    }
                    if id != ffi::AVCodecID::AV_CODEC_ID_PRORES as i32
                        && ((*par).extradata.is_null() || (*par).extradata_size <= 0)
                    {
                        return Err("video stream without decoder configuration");
                    }
                    true
                }
                raw::AUDIO => {
                    if !AUDIO_CODECS.iter().any(|&c| c as i32 == id) {
                        return Err("audio codec not replayed");
                    }
                    true
                }
                // Timecode and metadata tracks: nothing decodes them.
                raw::DATA => {
                    if raw::find_decoder(id).is_some() {
                        return Err("data stream with a decoder");
                    }
                    false
                }
                _ => return Err("stream type not replayed"),
            };
            let entries = ffi::avformat_index_get_entries_count(st);
            // A fragmented file has no samples in its header (`nb_frames` comes from `stts`).
            if media && (entries <= 0 || (*st).nb_frames <= 0) {
                return Err("no sample index in the header");
            }
            tracks.push(Track {
                st,
                media,
                entries: entries.max(0),
                time_scale: i64::from(tb.den),
            });
        }
        Ok(tracks)
    }
}

/// A sample's time in microseconds, as `mov_find_next_sample` computes it to order samples.
/// `av_rescale` returns `INT64_MIN` for a time that doesn't fit (a damaged or crafted index);
/// the demuxer then treats the sample as having no time, which isn't replayed.
fn sample_microseconds(timestamp: i64, time_scale: i64) -> Replayed<i64> {
    // SAFETY: plain arithmetic.
    let dts = unsafe { ffi::av_rescale(timestamp, ffi::AV_TIME_BASE as i64, time_scale) };
    if dts == NOPTS {
        return Err("sample time not representable");
    }
    Ok(dts)
}

/// `mov_find_next_sample`'s choice on a seekable file with `interleaved_read` (the default)
/// and every track in this file: whether a stream's next sample, at `pos` and `dts`
/// microseconds, is read before the best one so far (its position and time). Within a second
/// of it the earlier position wins, else the earlier time.
fn read_before(best: Option<(i64, i64)>, pos: i64, dts: i64) -> bool {
    const SECOND: u64 = ffi::AV_TIME_BASE as u64;
    let Some((best_pos, best_dts)) = best else {
        return true;
    };
    // C's `best_dts > dts ? best_dts - (uint64_t)dts : (uint64_t)dts - best_dts`.
    let diff = if best_dts > dts {
        (best_dts as u64).wrapping_sub(dts as u64)
    } else {
        (dts as u64).wrapping_sub(best_dts as u64)
    };
    (diff <= SECOND && pos < best_pos) || (diff > SECOND && dts < best_dts)
}

/// Whether `avformat_find_stream_info` reads each stream's first packet before it stops,
/// found by replaying its read loop over the sample index without reading anything.
///
/// The loop reads packets in the demuxer's order (`mov_find_next_sample`) until every
/// audio and video stream has one ("all info found", which can't happen before), until it has
/// read `probesize` bytes (checked before each read), or until a stream it reads spans
/// `max_analyze_duration`. The last one isn't replayed exactly: a stream spanning half of it
/// before every first packet is in makes the replay give up.
///
/// # Safety
///
/// `ic` is an open input format context and `tracks` its streams.
unsafe fn first_packets_read(
    ic: *mut ffi::AVFormatContext,
    tracks: &[Track],
) -> Replayed<Vec<bool>> {
    const SECOND: i64 = ffi::AV_TIME_BASE as i64;
    // SAFETY: per the contract.
    let (probesize, analyze) = unsafe { ((*ic).probesize, (*ic).max_analyze_duration) };
    // `max_stream_analyze_duration` for a MOV file.
    let limit = if analyze > 0 { analyze } else { 5 * SECOND };
    let microseconds = ffi::AVRational {
        num: 1,
        den: ffi::AV_TIME_BASE,
    };

    let mut next = vec![0 as c_int; tracks.len()];
    let mut reads = vec![0i64; tracks.len()];
    let mut first_ts = vec![0i64; tracks.len()];
    let mut reached = vec![false; tracks.len()];
    let mut read_size = 0i64;
    loop {
        if tracks.iter().zip(&reached).all(|(t, &r)| !t.media || r) || read_size >= probesize {
            return Ok(reached);
        }
        // `mov_find_next_sample`: the streams' next samples compared in stream order.
        let mut pick: Option<(usize, (i64, i64))> = None;
        for (i, t) in tracks.iter().enumerate() {
            if next[i] >= t.entries {
                continue;
            }
            // SAFETY: a stream of the open context.
            let (pos, ts, _) = unsafe { index_entry(t.st, next[i]) }?;
            let dts = sample_microseconds(ts, t.time_scale)?;
            if read_before(pick.map(|(_, best)| best), pos, dts) {
                pick = Some((i, (pos, dts)));
            }
        }
        // End of file before every first packet: can't happen with a sample in each stream.
        let Some((s, _)) = pick else {
            return Ok(reached);
        };
        // SAFETY: as above.
        let (_, ts, size) = unsafe { index_entry(tracks[s].st, next[s]) }?;
        next[s] += 1;
        if reads[s] == 0 {
            first_ts[s] = ts;
            reached[s] = true;
        } else if reads[s] > 1 {
            let span = sample_microseconds(ts.saturating_sub(first_ts[s]), tracks[s].time_scale)?;
            // SAFETY: a stream of the open context; plain arithmetic.
            let frames = unsafe {
                let rate = (*tracks[s].st).avg_frame_rate;
                if rate.num > 0 && rate.den > 0 {
                    let period = ffi::AVRational {
                        num: rate.den,
                        den: rate.num,
                    };
                    ffi::av_rescale_q(reads[s], period, microseconds)
                } else {
                    0
                }
            };
            if span.max(frames) >= limit / 2 {
                return Err("probe may stop at the analysis duration");
            }
        }
        read_size = read_size.saturating_add(size);
        reads[s] += 1;
    }
}

/// Whether `target`'s first packet comes before `probesize` bytes of other packets in file
/// order. The replayed read order follows file order within a second; this cross-check makes
/// a decision that depends on the replay of the ordering rule fall back instead.
///
/// # Safety
///
/// `tracks` are streams of an open format context.
unsafe fn first_packet_within_probe_by_position(
    tracks: &[Track],
    target: usize,
    probesize: i64,
) -> Replayed<bool> {
    // SAFETY: per the contract.
    let (first, _, _) = unsafe { index_entry(tracks[target].st, 0) }?;
    let mut bytes = 0i64;
    for (k, t) in tracks.iter().enumerate() {
        if k == target {
            continue;
        }
        for j in 0..t.entries {
            // SAFETY: per the contract.
            let (pos, _, size) = unsafe { index_entry(t.st, j) }?;
            if pos < first {
                bytes = bytes.saturating_add(size);
                if bytes >= probesize {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// An owned codec context.
struct CodecContext(*mut ffi::AVCodecContext);

impl Drop for CodecContext {
    fn drop(&mut self) {
        // SAFETY: allocated by `avcodec_alloc_context3`, freed once.
        unsafe { ffi::avcodec_free_context(&mut self.0) };
    }
}

/// An owned packet.
struct Packet(*mut ffi::AVPacket);

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: allocated by `av_packet_alloc`, freed once.
        unsafe { ffi::av_packet_free(&mut self.0) };
    }
}

/// An owned frame.
struct Frame(*mut ffi::AVFrame);

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: allocated by `av_frame_alloc`, freed once.
        unsafe { ffi::av_frame_free(&mut self.0) };
    }
}

/// `has_codec_parameters` for the replayed codecs, with a decoder found (`found_decoder >= 0`).
///
/// # Safety
///
/// `c` is a live codec context.
unsafe fn has_codec_parameters(c: *const ffi::AVCodecContext) -> bool {
    use ffi::AVCodecID as C;
    // SAFETY: per the contract.
    unsafe {
        let id = read_enum(ptr::addr_of!((*c).codec_id));
        let kind = read_enum(ptr::addr_of!((*c).codec_type));
        if id == C::AV_CODEC_ID_NONE as i32 && kind != raw::DATA {
            return false;
        }
        match kind {
            raw::AUDIO => {
                let determinable_frame_size = [
                    C::AV_CODEC_ID_MP1,
                    C::AV_CODEC_ID_MP2,
                    C::AV_CODEC_ID_MP3,
                    C::AV_CODEC_ID_CODEC2,
                ]
                .iter()
                .any(|&c| c as i32 == id);
                // DTS also needs a decoded frame; it isn't replayed.
                !((*c).frame_size == 0 && determinable_frame_size)
                    && read_enum(ptr::addr_of!((*c).sample_fmt))
                        != ffi::AVSampleFormat::AV_SAMPLE_FMT_NONE as i32
                    && (*c).sample_rate != 0
                    && (*c).ch_layout.nb_channels != 0
                    && id != C::AV_CODEC_ID_DTS as i32
            }
            raw::VIDEO => {
                (*c).width != 0
                    && read_enum(ptr::addr_of!((*c).pix_fmt))
                        != ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32
            }
            _ => true,
        }
    }
}

/// `find_probe_decoder`: FFmpeg's own H.264 decoder, else the registered decoder for the
/// codec, avoiding one that asks not to be used for probing.
fn find_probe_decoder(id: i32) -> *const ffi::AVCodec {
    let avoid = (ffi::AV_CODEC_CAP_AVOID_PROBING | ffi::AV_CODEC_CAP_EXPERIMENTAL) as c_int;
    if id == ffi::AVCodecID::AV_CODEC_ID_H264 as i32 {
        // SAFETY: a lookup in libavcodec's static codec list.
        return unsafe { ffi::avcodec_find_decoder_by_name(c"h264".as_ptr()) };
    }
    let Some(codec) = raw::find_decoder(id) else {
        return ptr::null();
    };
    if codec.capabilities & ffi::AV_CODEC_CAP_AVOID_PROBING as c_int == 0 {
        return codec;
    }
    raw::decoders(id)
        .find(|c| c.capabilities & avoid == 0)
        .unwrap_or(codec)
}

/// Opens the decoder the way `avformat_find_stream_info` does: one thread, no `lowres`.
///
/// # Safety
///
/// `c` is a live, unopened codec context.
unsafe fn open_like_probe(c: *mut ffi::AVCodecContext) -> Replayed<()> {
    // SAFETY: per the contract; the options dictionary is freed before returning.
    unsafe {
        let codec = find_probe_decoder(read_enum(ptr::addr_of!((*c).codec_id)));
        if codec.is_null() {
            return Err("no decoder");
        }
        let mut options = ptr::null_mut();
        ffi::av_dict_set(&mut options, c"threads".as_ptr(), c"1".as_ptr(), 0);
        ffi::av_dict_set(&mut options, c"lowres".as_ptr(), c"0".as_ptr(), 0);
        let r = ffi::avcodec_open2(c, codec, &mut options);
        ffi::av_dict_free(&mut options);
        if r < 0 {
            return Err("decoder failed to open");
        }
        Ok(())
    }
}

/// Replays `avformat_find_stream_info`'s codec contexts: opened when the stream's parameters
/// are incomplete or when its first packet is read, and given the first packet when its
/// `try_decode_frame` would decode it. Returns one context per stream, ready to copy back.
///
/// # Safety
///
/// `ic` is an open input format context, `tracks` its streams and `reached` from
/// [`first_packets_read`].
unsafe fn replay_decoders(
    ic: *mut ffi::AVFormatContext,
    tracks: &[Track],
    reached: &[bool],
) -> Replayed<Vec<CodecContext>> {
    // SAFETY: per the contract.
    unsafe {
        let probesize = (*ic).probesize;
        let mut contexts = Vec::with_capacity(tracks.len());
        let mut decode_first = vec![false; tracks.len()];
        for (i, t) in tracks.iter().enumerate() {
            let ctx = CodecContext(ffi::avcodec_alloc_context3(ptr::null()));
            if ctx.0.is_null() {
                return Err("out of memory");
            }
            if ffi::avcodec_parameters_to_context(ctx.0, (*t.st).codecpar) < 0 {
                return Err("codec parameters not copied");
            }
            // `avpriv_set_pts_info` sets this on the stream's internal context.
            (*ctx.0).pkt_timebase = (*t.st).time_base;
            if t.media {
                let opened_at_start = !has_codec_parameters(ctx.0);
                if opened_at_start {
                    open_like_probe(ctx.0)?;
                }
                // Whether the decision hangs on the first packet being read: it opens the
                // decoder or gets decoded.
                let reach_matters = if opened_at_start {
                    let decode = would_decode_first(ctx.0);
                    decode_first[i] = reached[i] && decode;
                    decode
                } else {
                    if reached[i] {
                        open_like_probe(ctx.0)?;
                        decode_first[i] = would_decode_first(ctx.0);
                    }
                    true
                };
                if reach_matters
                    && first_packet_within_probe_by_position(tracks, i, probesize)? != reached[i]
                {
                    return Err("probe read order uncertain");
                }
                if !reached[i] && !has_codec_parameters(ctx.0) {
                    return Err("stream left incomplete by the probe");
                }
            }
            contexts.push(ctx);
        }

        if decode_first.contains(&true) {
            decode_first_packets(ic, tracks, &contexts, &decode_first)?;
        }
        for (ctx, &decoded) in contexts.iter().zip(&decode_first) {
            if decoded && !has_codec_parameters(ctx.0) {
                return Err("stream needs more than one packet");
            }
        }
        Ok(contexts)
    }
}

/// Whether `try_decode_frame` decodes a stream's first packet: when the parameters are still
/// incomplete, for H.264 (it decodes until it has guessed the reorder delay) and for decoders
/// that configure their channels from the data.
///
/// # Safety
///
/// `c` is a live, open codec context.
unsafe fn would_decode_first(c: *const ffi::AVCodecContext) -> bool {
    // SAFETY: per the contract; an open context has its codec.
    unsafe {
        let channel_conf =
            (*(*c).codec).capabilities & ffi::AV_CODEC_CAP_CHANNEL_CONF as c_int != 0;
        !has_codec_parameters(c)
            || read_enum(ptr::addr_of!((*c).codec_id)) == ffi::AVCodecID::AV_CODEC_ID_H264 as i32
            || channel_conf
    }
}

/// Reads and decodes the first packet of each stream in `which`, skipping every other packet
/// without reading it (the demuxer seeks past discarded streams' samples).
///
/// # Safety
///
/// As for [`replay_decoders`]; `contexts` are open where `which` is set.
unsafe fn decode_first_packets(
    ic: *mut ffi::AVFormatContext,
    tracks: &[Track],
    contexts: &[CodecContext],
    which: &[bool],
) -> Replayed<()> {
    // SAFETY: per the contract.
    unsafe {
        let mut skip_frame = vec![false; tracks.len()];
        for (i, t) in tracks.iter().enumerate() {
            (*t.st).discard = if which[i] {
                let name = CStr::from_ptr((*(*contexts[i].0).codec).name);
                let Some(&(_, skip)) = PACKET_DECODERS.iter().find(|(n, _)| *n == name) else {
                    return Err("decoder not replayed");
                };
                skip_frame[i] = skip;
                ffi::AVDiscard::AVDISCARD_DEFAULT
            } else {
                ffi::AVDiscard::AVDISCARD_ALL
            };
        }

        let packet = Packet(ffi::av_packet_alloc());
        let frame = Frame(ffi::av_frame_alloc());
        if packet.0.is_null() || frame.0.is_null() {
            return Err("out of memory");
        }
        let mut pending = which.to_vec();
        // Only the wanted streams' packets come out; the bound guards against surprises.
        for _ in 0..4 * tracks.len() + 16 {
            if !pending.contains(&true) {
                return Ok(());
            }
            if ffi::av_read_frame(ic, packet.0) < 0 {
                return Err("first packet not read");
            }
            let s = usize::try_from((*packet.0).stream_index).unwrap_or(usize::MAX);
            if s < pending.len() && pending[s] {
                let (first, _, _) = index_entry(tracks[s].st, 0)?;
                if (*packet.0).pos != first {
                    ffi::av_packet_unref(packet.0);
                    return Err("first packet not where the index says");
                }
                decode_once(contexts[s].0, packet.0, frame.0, skip_frame[s]);
                pending[s] = false;
                (*tracks[s].st).discard = ffi::AVDiscard::AVDISCARD_ALL;
            }
            ffi::av_packet_unref(packet.0);
        }
        Err("first packets not found")
    }
}

/// One pass of `try_decode_frame`'s loop: send the packet, take one frame if there is one.
///
/// # Safety
///
/// `c` is an open decoder, `packet` and `frame` live.
unsafe fn decode_once(
    c: *mut ffi::AVCodecContext,
    packet: *const ffi::AVPacket,
    frame: *mut ffi::AVFrame,
    skip_frame: bool,
) {
    // SAFETY: per the contract.
    unsafe {
        let saved = (*c).skip_frame;
        if skip_frame {
            (*c).skip_frame = ffi::AVDiscard::AVDISCARD_ALL;
        }
        let r = ffi::avcodec_send_packet(c, packet);
        if r >= 0 || r == AVERROR_EAGAIN || r == ffi::AVERROR_EOF {
            ffi::avcodec_receive_frame(c, frame);
            ffi::av_frame_unref(frame);
        }
        (*c).skip_frame = saved;
    }
}

/// `parameters_from_context`: the codec context's parameters, except that color tags and the
/// chroma location the container states, and its channel layout when the context has none,
/// are kept.
///
/// # Safety
///
/// `par` and `c` are live.
unsafe fn parameters_from_context(
    par: *mut ffi::AVCodecParameters,
    c: *const ffi::AVCodecContext,
) -> Replayed<()> {
    // SAFETY: per the contract; the saved layout is uninitialized before returning.
    unsafe {
        let kept = [
            (
                read_enum(ptr::addr_of!((*par).color_range)),
                ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED as i32,
            ),
            (
                read_enum(ptr::addr_of!((*par).color_primaries)),
                ffi::AVColorPrimaries::AVCOL_PRI_UNSPECIFIED as i32,
            ),
            (
                read_enum(ptr::addr_of!((*par).color_trc)),
                ffi::AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED as i32,
            ),
            (
                read_enum(ptr::addr_of!((*par).color_space)),
                ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED as i32,
            ),
            (
                read_enum(ptr::addr_of!((*par).chroma_location)),
                ffi::AVChromaLocation::AVCHROMA_LOC_UNSPECIFIED as i32,
            ),
        ];
        let mut layout: ffi::AVChannelLayout = std::mem::zeroed();
        if ffi::av_channel_layout_copy(&mut layout, &(*par).ch_layout) < 0 {
            return Err("channel layout not copied");
        }
        let mut result = Ok(());
        if ffi::avcodec_parameters_from_context(par, c) < 0 {
            result = Err("codec parameters not copied back");
        } else {
            let fields: [*mut i32; 5] = [
                ptr::addr_of_mut!((*par).color_range).cast(),
                ptr::addr_of_mut!((*par).color_primaries).cast(),
                ptr::addr_of_mut!((*par).color_trc).cast(),
                ptr::addr_of_mut!((*par).color_space).cast(),
                ptr::addr_of_mut!((*par).chroma_location).cast(),
            ];
            for (field, (value, unspecified)) in fields.into_iter().zip(kept) {
                if value != unspecified {
                    write_enum(field, value);
                }
            }
            if layout.nb_channels > 0
                && (*par).ch_layout.nb_channels == 0
                && ffi::av_channel_layout_copy(&mut (*par).ch_layout, &layout) < 0
            {
                result = Err("channel layout not restored");
            }
        }
        ffi::av_channel_layout_uninit(&mut layout);
        result
    }
}

/// `update_stream_timings` without programs (checked absent): the container's start and
/// duration from its streams', text and data streams counting only within a second of the
/// others or when there are no others.
///
/// # Safety
///
/// `ic` is an open input format context whose streams have nonzero time bases.
unsafe fn update_stream_timings(ic: *mut ffi::AVFormatContext) {
    const SECOND: u64 = ffi::AV_TIME_BASE as u64;
    let q = ffi::AVRational {
        num: 1,
        den: ffi::AV_TIME_BASE,
    };
    // `av_rescale_q_rnd` with `AV_ROUND_NEAR_INF | AV_ROUND_PASS_MINMAX`.
    let rescale_pass_minmax = |a: i64, tb: ffi::AVRational| {
        if a == i64::MIN || a == i64::MAX {
            a
        } else {
            // SAFETY: plain arithmetic.
            unsafe { ffi::av_rescale_q(a, tb, q) }
        }
    };
    // SAFETY: per the contract.
    unsafe {
        let (mut start, mut start_text) = (i64::MAX, i64::MAX);
        let (mut end, mut end_text) = (i64::MIN, i64::MIN);
        let (mut duration, mut duration_text) = (i64::MIN, i64::MIN);
        for i in 0..(*ic).nb_streams as usize {
            let st = *(*ic).streams.add(i);
            let tb = (*st).time_base;
            let text = matches!(raw::media_type((*st).codecpar), raw::SUBTITLE | raw::DATA);
            if (*st).start_time != NOPTS && tb.den != 0 {
                let start1 = ffi::av_rescale_q((*st).start_time, tb, q);
                if text {
                    start_text = start_text.min(start1);
                } else {
                    start = start.min(start1);
                }
                let end1 = rescale_pass_minmax((*st).duration, tb);
                let fits = if end1 > 0 {
                    start1 <= i64::MAX - end1
                } else {
                    start1 >= i64::MIN - end1
                };
                if end1 != NOPTS && fits {
                    let end1 = end1 + start1;
                    if text {
                        end_text = end_text.max(end1);
                    } else {
                        end = end.max(end1);
                    }
                }
            }
            if (*st).duration != NOPTS {
                let duration1 = ffi::av_rescale_q((*st).duration, tb, q);
                if text {
                    duration_text = duration_text.max(duration1);
                } else {
                    duration = duration.max(duration1);
                }
            }
        }
        // The unsigned differences are C's `x - (uint64_t)y`.
        if start == i64::MAX
            || (start > start_text && (start as u64).wrapping_sub(start_text as u64) < SECOND)
        {
            start = start_text;
        }
        if end == i64::MIN
            || (end < end_text && (end_text as u64).wrapping_sub(end as u64) < SECOND)
        {
            end = end_text;
        }
        if duration == i64::MIN
            || (duration < duration_text
                && (duration_text as u64).wrapping_sub(duration as u64) < SECOND)
        {
            duration = duration_text;
        }
        if start != i64::MAX {
            (*ic).start_time = start;
            if end != i64::MIN
                && end >= start
                && (end as u64).wrapping_sub(start as u64) <= i64::MAX as u64
            {
                duration = duration.max(end.wrapping_sub(start));
            }
        }
        if duration != i64::MIN && duration > 0 && (*ic).duration == NOPTS {
            (*ic).duration = duration;
        }
    }
}

/// A metadata dictionary's entries. Metadata comes from the file and nothing makes it UTF-8,
/// so keys and values are read as C strings and converted lossily.
///
/// # Safety
///
/// `d` is null or a live dictionary.
unsafe fn tags(d: *const ffi::AVDictionary) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    let mut entry = ptr::null();
    loop {
        // SAFETY: iterating a live dictionary (null is an empty one) from its previous entry.
        entry = unsafe { ffi::av_dict_iterate(d, entry) };
        if entry.is_null() {
            return tags;
        }
        // SAFETY: a live entry; its strings are NUL-terminated or null.
        let (key, value) = unsafe { ((*entry).key, (*entry).value) };
        if let Some(key) = cstr(key) {
            tags.insert(key, cstr(value).unwrap_or_default());
        }
    }
}

/// Clockwise display rotation in degrees (0, 90, 180, 270) from the display matrix side data.
///
/// # Safety
///
/// `par` points to live codec parameters.
unsafe fn rotation(par: *const ffi::AVCodecParameters) -> u16 {
    // SAFETY: `coded_side_data` has `nb_coded_side_data` entries, owned by the parameters.
    let sd = unsafe {
        ffi::av_packet_side_data_get(
            (*par).coded_side_data,
            (*par).nb_coded_side_data,
            ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
        )
    };
    if sd.is_null() {
        return 0;
    }
    // SAFETY: a live side data entry.
    let sd = unsafe { &*sd };
    if sd.size < size_of::<[i32; 9]>() || sd.data.is_null() {
        return 0;
    }
    // SAFETY: display matrix side data holds nine i32 values (size checked).
    upright(unsafe { sd.data.cast::<[i32; 9]>().read_unaligned() })
}

/// The clockwise turn that puts a picture shown through `matrix` upright.
///
/// A phone that mirrors its front camera flips the picture in the matrix, left to right on the
/// screen. Mirrored pictures are shown as they were stored, but not upside down: the turn is
/// where the matrix leaves the picture's top (its second column), which such a flip doesn't
/// change. `av_display_rotation_get` goes by the picture's side, and calls a flip half a turn.
fn upright(matrix: [i32; 9]) -> u16 {
    let [a, b, _, c, d, ..] = matrix.map(i64::from);
    if a * d == b * c {
        return 0;
    }
    let clockwise = (b as f64).atan2(d as f64).to_degrees().round() as i64;
    clockwise.rem_euclid(360) as u16 / 90 * 90
}

/// From when on `st` is missing because its file is only `size` bytes long. The sample index of
/// a MOV or MP4 file says where every sample should be.
///
/// # Safety
///
/// `st` is a stream of an open format context of the MOV demuxer.
unsafe fn samples_cut_off(st: *mut ffi::AVStream, size: i64, tb: TimeBase) -> Option<Time> {
    // SAFETY: per the contract.
    let entries = unsafe { ffi::avformat_index_get_entries_count(st) };
    let missing = (0..entries).filter_map(|i| {
        // SAFETY: per the contract.
        let (pos, time, len) = unsafe { index_entry(st, i) }.ok()?;
        (pos.saturating_add(len) > size).then_some(time)
    });
    convert::ts(missing.min()?, tb)
}

/// How many bytes of sound the WAV file `f` holds, if it says that there are more. FFmpeg takes
/// such a file for whole, or for as long as it should be, depending on what else its header says.
///
/// Only the sound counts: a chunk with pictures or notes that is cut off behind it takes nothing
/// away, and neither does a file size that some program didn't update.
fn wav_cut_off(mut f: impl Read + Seek) -> std::io::Result<Option<u64>> {
    // Some programs miscount by a few bytes.
    const SLACK: u64 = 1024;
    // The sound is behind a handful of chunks; a file of nothing but empty ones ends the search.
    const CHUNKS: usize = 256;
    let size = f.seek(SeekFrom::End(0))?;
    f.seek(SeekFrom::Start(0))?;
    let mut head = [0; 12];
    f.read_exact(&mut head)?;
    // RF64 and BW64 are for more than 4 GB: the real sizes are in a chunk of their own.
    let large = matches!(&head[..4], b"RF64" | b"BW64");
    if !(large || head.starts_with(b"RIFF")) {
        return Ok(None);
    }
    let mut large_size = None;
    let mut at = head.len() as u64;
    for _ in 0..CHUNKS {
        let mut chunk = [0; 8];
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut chunk)?;
        at += chunk.len() as u64;
        let len = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        match &chunk[..4] {
            b"ds64" if large => {
                let mut sizes = [0; 16];
                f.read_exact(&mut sizes)?;
                let data = sizes.last_chunk().copied().unwrap_or_default();
                large_size = Some(u64::from_le_bytes(data));
            }
            b"data" => {
                // Numbers about as large as they can be say that the size isn't known, as when
                // a recording is sent through a pipe. So does none at all.
                let unknown = [0, i32::MAX as u32, u32::MAX];
                let claimed = match large_size {
                    Some(large) => large,
                    None if unknown.iter().any(|u| len.abs_diff(*u) <= 0x1_0000) => {
                        return Ok(None);
                    }
                    None => u64::from(len),
                };
                let there = size.saturating_sub(at);
                return Ok((claimed > there.saturating_add(SLACK)).then_some(there));
            }
            _ => {}
        }
        at += u64::from(len) + u64::from(len % 2);
    }
    Ok(None)
}

/// From when on the sound of the WAV file at `path` is missing, `st` being its stream.
///
/// # Safety
///
/// `st` is a stream of an open format context.
unsafe fn wav_sound_cut_off(path: &Path, st: *mut ffi::AVStream) -> Option<Time> {
    let there = match std::fs::File::open(path).and_then(wav_cut_off) {
        Ok(there) => i64::try_from(there?).ok()?,
        // The header ends with the file: FFmpeg has said what it makes of that.
        Err(e) => {
            ::log::debug!("{}: {e}", path.display());
            return None;
        }
    };
    // SAFETY: per the contract.
    let (bits, rate, block) = unsafe {
        let par = (*st).codecpar;
        ((*par).bit_rate, (*par).sample_rate, (*par).block_align)
    };
    if bits <= 0 || rate <= 0 {
        return None;
    }
    let whole = there - there % i64::from(block.max(1));
    let seconds = Rational::new(whole.checked_mul(8)?, bits);
    Some(Time::from_seconds(seconds))
}

/// Whether FFmpeg's MOV and MP4 demuxer reads `input`.
pub(crate) fn is_mov(input: &ffmpeg_next::format::context::Input) -> bool {
    // SAFETY: an open input, whose format is a static description with a name.
    let name = unsafe { cstr((*(*input.as_ptr()).iformat).name) };
    name.is_some_and(|n| n.as_bytes() == MOV_DEMUXER.to_bytes())
}

/// Whether the length FFmpeg gives `input` is the file's size divided by how much its first
/// packets take a second: songs that get louder, saved so (AAC on its own, MP3 without the
/// header that counts its packets), are off by any factor.
pub(crate) fn length_is_a_guess(input: &ffmpeg_next::format::context::Input) -> bool {
    use ffi::AVDurationEstimationMethod::AVFMT_DURATION_FROM_BITRATE;
    // SAFETY: an open input; the field is read as a number.
    let from = unsafe { read_enum(ptr::addr_of!((*input.as_ptr()).duration_estimation_method)) };
    from == AVFMT_DURATION_FROM_BITRATE as i32
}

/// Whether `container`, FFmpeg's name of a file's format, is one for photos, or the `brand` of an
/// MP4 file says so: HEIC and AVIF photos are such files (ISO/IEC 23008-12). Sequences of
/// pictures have brands of their own, and formats for moving ones are none of these.
fn is_photo(container: &str, brand: Option<&str>) -> bool {
    const PHOTOS: [&str; 7] = [
        "image2",
        "image2pipe",
        "jpeg_mpf",
        "ico",
        "alias_pix",
        "brender_pix",
        "fits",
    ];
    const BRANDS: [&str; 8] = [
        "heic", "heix", "heim", "heis", "mif1", "mif2", "avif", "avci",
    ];
    // One demuxer for each format: `png_pipe`, `tiff_pipe`.
    container.ends_with("_pipe")
        || PHOTOS.contains(&container)
        || brand.is_some_and(|b| BRANDS.contains(&b.trim_end()))
}

fn describe(
    input: &ffmpeg_next::format::context::Input,
    path: &Path,
    probed_by: String,
) -> SourceDescription {
    let container = input.format().name().to_string();
    // SAFETY: the format context is valid while `input` lives, and so is the file it reads.
    let size = unsafe {
        let pb = (*input.as_ptr()).pb;
        if pb.is_null() { 0 } else { ffi::avio_size(pb) }
    };
    let is_mov = is_mov(input);
    let is_wav = container == "wav";
    // SAFETY: the format context is valid while `input` lives.
    let raw_duration = unsafe { (*input.as_ptr()).duration };
    // A file that says nothing of how long it is is better known not to than taken at a guess.
    let guess = length_is_a_guess(input);
    let duration =
        convert::ts(raw_duration, TimeBase::new(1, ffi::AV_TIME_BASE as i64)).filter(|_| !guess);

    let mut streams = Vec::new();
    for stream in input.streams() {
        let Some(tb) = convert::time_base(stream.time_base().into()) else {
            continue;
        };
        let params = stream.parameters();
        // Read through the pointer, field by field: the color fields may hold numbers that
        // are no variant of their enums.
        // SAFETY: parameters stay valid while `input` lives.
        let par = unsafe { params.as_ptr() };
        // SAFETY: fields of live parameters.
        let (id, medium, profile, codec_tag) = unsafe {
            (
                raw::codec_id(par),
                raw::media_type(par),
                (*par).profile,
                (*par).codec_tag,
            )
        };
        let codec_tag = (codec_tag != 0).then(|| {
            let b = codec_tag.to_le_bytes();
            b.iter()
                .map(|&c| if c.is_ascii_graphic() { c as char } else { '?' })
                .collect::<String>()
        });

        // SAFETY: a field of a live stream.
        let disposition = unsafe { (*stream.as_ptr()).disposition };
        let kind = match medium {
            // The cover of an album or a movie: music with one has no picture to edit.
            raw::VIDEO if disposition & ffi::AV_DISPOSITION_ATTACHED_PIC != 0 => StreamKind::Data,
            // SAFETY: fields of live parameters; the enum fields are read as numbers. FFmpeg only
            // reads from the context and its stream, and takes no frame to be none.
            raw::VIDEO => unsafe {
                let pix = convert::pix_fmt((*par).format);
                // What the container says counts before what the codec does: files of codecs
                // that can't say it (ProRes) only have it there.
                let sar = ffi::av_guess_sample_aspect_ratio(
                    input.as_ptr().cast_mut(),
                    stream.as_ptr().cast_mut(),
                    std::ptr::null_mut(),
                );
                let sar = convert::rational(sar)
                    .filter(|r| r.is_positive())
                    .map(|r| (r.num() as u32, r.den() as u32));
                StreamKind::Video(VideoStreamInfo {
                    width: (*par).width.max(0) as u32,
                    height: (*par).height.max(0) as u32,
                    rotation: rotation(par),
                    nominal_rate: convert::frame_rate(stream.rate().into()),
                    average_rate: convert::frame_rate(stream.avg_frame_rate().into()),
                    pixel: convert::pixel_layout(pix),
                    color: convert::codecpar_color_tags(par),
                    sample_aspect_ratio: sar,
                })
            },
            // SAFETY: fields of live parameters; the layout description is written into a
            // buffer of the given size, NUL-terminated, and the sample format name lookup
            // accepts any variant.
            raw::AUDIO => unsafe {
                let fmt = convert::sample_fmt((*par).format);
                let mut layout_buf = [0 as std::os::raw::c_char; 64];
                let n = ffi::av_channel_layout_describe(
                    ptr::addr_of!((*par).ch_layout),
                    layout_buf.as_mut_ptr(),
                    layout_buf.len(),
                );
                StreamKind::Audio(AudioStreamInfo {
                    sample_rate: (*par).sample_rate.max(0) as u32,
                    channels: u16::try_from((*par).ch_layout.nb_channels.max(0))
                        .unwrap_or(u16::MAX),
                    channel_layout: (n > 0).then(|| cstr(layout_buf.as_ptr())).flatten(),
                    sample_format: cstr(ffi::av_get_sample_fmt_name(fmt)).unwrap_or_default(),
                })
            },
            raw::DATA | raw::ATTACHMENT | raw::SUBTITLE => StreamKind::Data,
            _ => StreamKind::Unknown,
        };

        let frames = stream.frames();
        let start = convert::ts(stream.start_time(), tb);
        let duration = convert::ts(stream.duration(), tb).filter(|d| *d > Time::ZERO && !guess);
        let cut_off = if is_mov && size > 0 {
            // SAFETY: a stream of the open MOV `input`.
            unsafe { samples_cut_off(stream.as_ptr().cast_mut(), size, tb) }
        } else if is_wav && matches!(kind, StreamKind::Audio(_)) {
            // SAFETY: a stream of the open `input`.
            unsafe { wav_sound_cut_off(path, stream.as_ptr().cast_mut()) }
        } else {
            // Half-copied files of other containers aren't noticed. MPEG-TS has no length to
            // compare with. Matroska may say how large it should be, but not where the pictures
            // stop, which takes reading the rest of the file. Neither freezes or fails: what is
            // left is as long as its pictures go, for FFmpeg or the catalog's measuring.
            None
        };
        streams.push(StreamDescription {
            index: stream.index() as u32,
            time_base: tb,
            start,
            duration,
            frame_count: (frames > 0).then_some(frames as u64),
            cut_off,
            codec: raw::codec_name(id),
            profile: raw::profile_name(id, profile),
            codec_tag,
            kind,
            // SAFETY: the stream's metadata, live while `input` lives.
            tags: unsafe { tags((*stream.as_ptr()).metadata) },
        });
    }

    // SAFETY: the container's metadata, live while `input` lives.
    let tags = unsafe { tags((*input.as_ptr()).metadata) };
    SourceDescription {
        path: path.to_path_buf(),
        photo: is_photo(&container, tags.get("major_brand").map(String::as_str)),
        container,
        duration,
        streams,
        tags,
        probed_by,
    }
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
