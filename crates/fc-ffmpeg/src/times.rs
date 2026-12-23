//! A stream's first and last presentation times, from packet timestamps.
//!
//! No decoding: the first group of pictures gives the earliest picture shown (with B-frames
//! that need not be the first packet), and the group after the last keyframe gives the
//! latest (which need not be the last packet). Packets the container marks to be dropped
//! (frames before an edit list's start, for example) don't count. Only the selected stream is
//! read, so even a large original costs two short reads. Every packet of sound stands alone. A
//! few kinds of compressed sound files don't say where in them a time is, so that all of one is
//! read.

use std::path::Path;

use fc_core::{FrameRate, Rational, Rounding, Time, TimeBase};
use fc_media::{DamageKind, MediaError, StreamTimes};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::Ref as _;

use crate::convert::{self, NOPTS};
use crate::damage::complete_index;
use crate::raw;
use crate::{
    av_err, discard_other_streams, ff_err, io_failure, open_input_for_decoding_with, read_packet,
};

/// Of streams saved without a container, and of half-copied MXF files whose pictures are stored
/// out of order: the index that says when they are shown wasn't copied.
const NO_TIMES: &str = "it doesn't say when its pictures are shown. If it wasn't copied \
                        completely, copy it again; otherwise convert it to MOV or MP4";

/// What one pass over packets found.
#[derive(Debug, Default)]
struct Span {
    first: Option<i64>,
    /// Latest pts and that packet's duration.
    last: Option<(i64, i64)>,
    /// A whole picture was shown of a group read from its keyframe on.
    group: bool,
    /// There was a packet, whether it says when it is shown or not.
    any: bool,
}

impl Span {
    /// The picture a half-copied file ends in the middle of (not `whole`) isn't its last:
    /// nobody could use it.
    fn add(&mut self, pts: i64, duration: i64, whole: bool) {
        self.first = Some(self.first.map_or(pts, |f| f.min(pts)));
        if whole && self.last.is_none_or(|(l, _)| pts > l) {
            self.last = Some((pts, duration));
        }
    }
}

/// The one of two pictures (pts and duration) shown later.
fn later(a: Option<(i64, i64)>, b: Option<(i64, i64)>) -> Option<(i64, i64)> {
    [a, b].into_iter().flatten().max_by_key(|(pts, _)| *pts)
}

/// Reads packets of `stream` until the end of the file, or (with `one_group`) until the
/// earliest picture shown is known: at the keyframe that ends the first group holding one
/// (groups an edit list drops entirely don't count), or sooner where decoding times are known.
fn scan(input: &mut Input, stream: usize, one_group: bool) -> Result<Span, MediaError> {
    // Elsewhere they may be made up from the others.
    let has_decoding_times = complete_index(input);
    let uncompressed = Uncompressed::of(input, stream);
    let mut packet = ffmpeg_next::Packet::empty();
    let mut span = Span::default();
    let mut keyframes = 0;
    let mut started = false;
    loop {
        if span.first.is_none() {
            // Nothing shown yet: the group that counts starts at a later keyframe.
            keyframes = 0;
        }
        let read = read_packet(&mut packet, input);
        if let Some(code) = io_failure(input) {
            return Err(ff_err("read packet", av_err(code)));
        }
        match read {
            Ok(()) => {}
            Err(ffmpeg_next::Error::Eof) => return Ok(span),
            Err(e) => return Err(ff_err("read packet", e)),
        }
        if packet.stream() != stream {
            continue;
        }
        span.any = true;
        // SAFETY: a packet just read, owned by `packet`.
        let p = unsafe { &*packet.as_ptr() };
        let pts = if p.pts != NOPTS { p.pts } else { p.dts };
        let shown = pts != NOPTS && p.flags & ffi::AV_PKT_FLAG_DISCARD == 0;
        // What is there of a packet of uncompressed sound can be heard.
        let (whole, duration) = match uncompressed {
            _ if p.flags & ffi::AV_PKT_FLAG_CORRUPT == 0 => (true, p.duration),
            Some(sound) => (true, sound.ticks(p.size.into()).unwrap_or(0)),
            None => (false, p.duration),
        };
        if p.flags & ffi::AV_PKT_FLAG_KEY != 0 {
            started = true;
            keyframes += 1;
            if one_group && keyframes > 1 {
                // The next group starts here; it can still be the latest picture.
                if shown && whole && span.last.is_none_or(|(l, _)| pts > l) {
                    span.last = Some((pts, duration));
                }
                return Ok(span);
            }
        }
        if shown {
            span.add(pts, duration, whole);
            span.group |= started && whole;
        }
        // No picture is shown before it is decoded.
        if one_group
            && has_decoding_times
            && p.dts != NOPTS
            && span.first.is_some_and(|first| p.dts >= first)
        {
            return Ok(span);
        }
    }
}

/// Opens `path` to read packets of video stream `stream` only, with the stream's time base.
/// `interrupt` can stop its reads (see [`crate::open_container_with`]).
pub(crate) fn open_stream(
    path: &Path,
    stream: u32,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<(Input, TimeBase), MediaError> {
    match open_played(path, stream, interrupt)? {
        (input, tb, raw::VIDEO) => Ok((input, tb)),
        _ => Err(MediaError::Unsupported(format!(
            "stream {stream} is not video"
        ))),
    }
}

/// [`open_stream`] for a stream of pictures or sound, and which of the two it is.
fn open_played(
    path: &Path,
    stream: u32,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<(Input, TimeBase, i32), MediaError> {
    let mut input = open_input_for_decoding_with(path, interrupt)?;
    let st = input
        .stream(stream as usize)
        .ok_or_else(|| MediaError::NoSuchStream {
            file: path.into(),
            index: stream,
        })?;
    let params = st.parameters();
    // SAFETY: parameters of a stream of an open input.
    let medium = unsafe { raw::media_type(params.as_ptr()) };
    if !matches!(medium, raw::VIDEO | raw::AUDIO) {
        return Err(MediaError::Unsupported(format!(
            "stream {stream} is neither video nor audio"
        )));
    }
    let tb: TimeBase = convert::time_base(st.time_base().into())
        .ok_or_else(|| MediaError::Unsupported("stream has no time base".into()))?;
    discard_other_streams(&mut input, stream as usize);
    Ok((input, tb, medium))
}

/// Where to seek to read on from the keyframe before `ticks`, one after the other until there
/// is one: containers without an index land seeks anywhere, and ones with an index can go by
/// decoding times. The last is the start of the file.
pub(crate) fn places_before(ticks: i64, base: TimeBase) -> impl Iterator<Item = i64> {
    let earlier = move |seconds| {
        let back = Time::from_seconds(Rational::from_int(seconds));
        convert::ticks(back, base, Rounding::Up).map(|back| ticks.saturating_sub(back))
    };
    [0, 1, 8, 64]
        .into_iter()
        .filter_map(earlier)
        .chain([i64::MIN / 4])
}

/// Seeks `input`, which reads `stream` of `path`, to `ticks` or to a place before it. If the
/// container can't, that is the start of the file, by opening it again: a failed seek leaves
/// some demuxers counting the pictures from where they are.
pub(crate) fn seek_back(
    input: &mut Input,
    path: &Path,
    stream: u32,
    ticks: i64,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<(), MediaError> {
    // SAFETY: valid format context and stream index.
    let r = unsafe {
        ffi::av_seek_frame(
            input.as_mut_ptr(),
            stream as i32,
            ticks,
            ffi::AVSEEK_FLAG_BACKWARD,
        )
    };
    if let Some(code) = io_failure(input) {
        return Err(ff_err("seek", av_err(code)));
    }
    if r < 0 {
        *input = open_played(path, stream, interrupt)?.0;
    }
    Ok(())
}

pub(crate) fn stream_times(
    path: &Path,
    stream: u32,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<StreamTimes, MediaError> {
    let (mut input, tb, medium) = open_played(path, stream, interrupt)?;
    let index = stream as usize;
    let (start, duration) = input
        .stream(index)
        .map_or((NOPTS, 0), |st| (st.start_time(), st.duration()));

    let head = scan(&mut input, index, true)?;
    let first = head.first.ok_or_else(|| match head.any {
        true => ff_err("stream times", NO_TIMES),
        // The header was copied, or not even that.
        false => MediaError::Damaged {
            stream,
            at: Time::ZERO,
            kind: DamageKind::EndsEarly,
            detail: "nothing of the stream is there".into(),
        },
    })?;

    // The last keyframe at or before the declared end (or the end of any stream when the
    // container declares none), then everything after it.
    let end = match (start, duration) {
        (s, d) if s != NOPTS && d > 0 => s.saturating_add(d),
        // Far past any end, with room for demuxers that shift the target.
        _ => (Uncompressed::of(&input, index).and_then(|sound| sound.end(&input)))
            .unwrap_or(i64::MAX / 4),
    };
    // Whatever comes before a keyframe is shown before it, so reading from one gives the last
    // picture, unless an edit list drops all that is there.
    seek_back(&mut input, path, stream, end, interrupt)?;
    let mut tail = scan(&mut input, index, false)?;
    let mut latest = later(head.last, tail.last);
    let from = tail.last.map_or(end, |(t, _)| t);
    for place in places_before(from, tb).skip(1) {
        if tail.group {
            break;
        }
        seek_back(&mut input, path, stream, place, interrupt)?;
        tail = scan(&mut input, index, false)?;
        latest = later(latest, tail.last);
    }
    let (last, last_duration) = latest.unwrap_or((first, 0));
    let time = |ticks| convert::time(ticks, tb);
    let mut times = StreamTimes {
        first: time(first)?,
        last: time(last)?,
        last_duration: (last_duration > 0)
            .then(|| Time::checked_from_ticks(last_duration, tb).ok())
            .flatten(),
        cut_off: false,
    };
    if medium == raw::AUDIO {
        if let Some(length) = times.last_duration
            && let Some(said) = said_length(&input, index, tb)
        {
            let from = match start {
                NOPTS => times.first,
                start => time(start)?,
            };
            let ends = times.last.checked_add(length).ok();
            times.cut_off = (ends.zip(from.checked_add(said).ok()))
                .is_some_and(|(end, declared)| StreamTimes::is_cut_off(end, length, declared));
        }
    } else if duration > 0 && start != NOPTS && is_mxf(&input) {
        let usual = input
            .stream(index)
            .and_then(|st| convert::frame_rate(st.avg_frame_rate().into()));
        let length = times.last_length(usual.map(FrameRate::frame_duration));
        let declared = time(end)?;
        let ends_early = length.is_some_and(|length| {
            (times.last.checked_add(length))
                .is_ok_and(|last_end| StreamTimes::is_cut_off(last_end, length, declared))
        });
        times.cut_off = ends_early && !has_mxf_end(&mut input)?;
    }
    Ok(times)
}

/// Sound that isn't compressed: its size says how long it lasts.
#[derive(Clone, Copy)]
struct Uncompressed {
    bits_per_second: i64,
    tb: TimeBase,
}

impl Uncompressed {
    fn of(input: &Input, stream: usize) -> Option<Uncompressed> {
        let st = input.stream(stream)?;
        let params = st.parameters();
        // SAFETY: parameters of a stream of an open input.
        let (id, rate, channels) = unsafe {
            let par = params.as_ptr();
            (
                raw::codec_id(par),
                (*par).sample_rate,
                (*par).ch_layout.nb_channels,
            )
        };
        let sample = raw::bits_per_sample(id)? * i64::from(channels);
        Some(Uncompressed {
            bits_per_second: sample.checked_mul(rate.into()).filter(|n| *n > 0)?,
            tb: convert::time_base(st.time_base().into())?,
        })
    }

    /// How many ticks `bytes` of it last.
    fn ticks(self, bytes: i64) -> Option<i64> {
        let seconds = Rational::new(bytes.checked_mul(8)?, self.bits_per_second);
        convert::ticks(Time::from_seconds(seconds), self.tb, Rounding::Down)
    }

    /// Where it ends at the latest: there is no more of it than `input` is large. Recorders
    /// that write into a pipe, and CAF and W64 files, don't say how long it is, and are the
    /// largest there are.
    fn end(self, input: &Input) -> Option<i64> {
        // SAFETY: an open input; `pb` is null or its I/O context.
        let size = unsafe {
            let pb = (*input.as_ptr()).pb;
            if pb.is_null() { 0 } else { ffi::avio_size(pb) }
        };
        self.ticks(size).filter(|end| *end > 0)
    }
}

/// How long a file says the sound `index` is that it holds and nothing else, where that is of
/// use to tell whether some is missing. Not so for MOV and MP4 files, as [`is_mxf`] has it, nor
/// if it is FFmpeg that guesses it.
fn said_length(input: &Input, index: usize, tb: TimeBase) -> Option<Time> {
    if crate::probe::is_mov(input) || crate::probe::length_is_a_guess(input) {
        return None;
    }
    let length = |ticks: i64, tb| convert::ts(ticks, tb).filter(|l| *l > Time::ZERO);
    if let Some(said) = length(input.stream(index)?.duration(), tb) {
        return Some(said);
    }
    // SAFETY: parameters of streams of an open input.
    let medium = |s: ffmpeg_next::Stream| unsafe { raw::media_type(s.parameters().as_ptr()) };
    let played = |m: &i32| matches!(*m, raw::VIDEO | raw::AUDIO);
    let alone = input.streams().map(medium).filter(played).count() == 1;
    // SAFETY: an open input.
    let whole = unsafe { (*input.as_ptr()).duration };
    alone
        .then(|| length(whole, TimeBase::new(1, i64::from(ffi::AV_TIME_BASE))))
        .flatten()
}

/// Whether a file is MXF, which says how long each stream is and lists its pictures in parts.
/// Of the other containers that say so, MOV and MP4, the probe finds what is missing by their
/// index. What fragments of a movie declare is no use here: it counts from the first picture
/// decoded, which can be long before the first one shown, or from the start of a longer
/// recording they are a part of.
fn is_mxf(input: &Input) -> bool {
    // SAFETY: an open input, whose format is a static description with a name.
    let name = unsafe { convert::cstr((*(*input.as_ptr()).iformat).name) };
    name.as_deref() == Some("mxf")
}

/// Whether an MXF file ends as whole ones do, with the list of its parts and the size of that
/// (SMPTE ST 377-1, "random index pack"; a few writers leave it out). Then nothing is missing,
/// whatever the file says. Moves the reading place.
fn has_mxf_end(input: &mut Input) -> Result<bool, MediaError> {
    const KEY: [u8; 16] = [
        0x06, 0x0e, 0x2b, 0x34, 0x02, 0x05, 0x01, 0x01, 0x0d, 0x01, 0x02, 0x01, 0x01, 0x11, 0x01,
        0x00,
    ];
    const SEEK_SET: i32 = 0;
    let mut key = [0; KEY.len()];
    // SAFETY: an open input, whose demuxer reads from `pb`; `key` holds what is read.
    unsafe {
        let pb = (*input.as_mut_ptr()).pb;
        let size = ffi::avio_size(pb);
        ffi::avio_seek(pb, size.saturating_sub(4), SEEK_SET);
        let list = i64::from(ffi::avio_rb32(pb));
        ffi::avio_seek(pb, size.saturating_sub(list), SEEK_SET);
        ffi::avio_read(pb, key.as_mut_ptr(), key.len() as i32);
    }
    match io_failure(input) {
        Some(code) => Err(ff_err("read the end", av_err(code))),
        None => Ok(key == KEY),
    }
}

#[cfg(test)]
mod tests {
    use crate::testutil::{Clip, Encoder, at, edit};

    /// Files trimmed without encoding hide the pictures after their end behind an edit list.
    /// Every picture of ProRes is a keyframe, so what is hidden starts with one.
    #[test]
    fn pictures_an_edit_list_hides_are_not_the_last() {
        for (encoder, shown) in [(Encoder::ProRes, 40), (Encoder::H264, 36)] {
            let Some(f) = Clip::new(encoder).write(&format!("ends-early-{encoder:?}")) else {
                continue;
            };
            edit(&f, |b| {
                // One edit, its length in the ticks of the file.
                let list = b.windows(4).position(|w| w == b"elst").unwrap();
                assert_eq!(b[list + 8..list + 16], [0, 0, 0, 1, 0, 0, 18, 192]);
                b[list + 12..list + 16].copy_from_slice(&(shown as u32 * 100).to_be_bytes());
            });
            let times = super::stream_times(&f, 0, None).unwrap();
            assert_eq!(
                (times.first, times.last),
                (at(0), at(shown - 1)),
                "{encoder:?}"
            );
            assert_eq!(times.last_duration, Some(at(1)));
        }
    }
}
