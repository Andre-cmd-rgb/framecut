//! A video stream's first and last presentation times, from packet timestamps.
//!
//! No decoding: the first group of pictures gives the earliest picture shown (with B-frames
//! that need not be the first packet), and the group after the last keyframe gives the
//! latest. Packets the container marks to be dropped (frames before an edit list's start,
//! for example) don't count. Only the selected stream is read, so even a large original costs
//! two short reads.

use std::path::Path;

use fc_core::{Time, TimeBase};
use fc_media::{MediaError, StreamTimes};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::Ref as _;

use crate::convert::{self, NOPTS};
use crate::raw;
use crate::{
    av_err, discard_other_streams, ff_err, io_failure, open_input_for_decoding_with, read_packet,
};

/// What one pass over packets found.
#[derive(Debug, Default)]
struct Span {
    first: Option<i64>,
    /// Latest pts and that packet's duration.
    last: Option<(i64, i64)>,
}

impl Span {
    fn add(&mut self, pts: i64, duration: i64) {
        self.first = Some(self.first.map_or(pts, |f| f.min(pts)));
        if self.last.is_none_or(|(l, _)| pts > l) {
            self.last = Some((pts, duration));
        }
    }
}

/// Reads packets of `stream` until the end of the file, or (with `one_group`) until the
/// keyframe that ends the first group holding a picture that is shown (groups an edit list
/// drops entirely don't count), so that group is complete.
fn scan(input: &mut Input, stream: usize, one_group: bool) -> Result<Span, MediaError> {
    let mut packet = ffmpeg_next::Packet::empty();
    let mut span = Span::default();
    let mut keyframes = 0;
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
        // SAFETY: a packet just read, owned by `packet`.
        let p = unsafe { &*packet.as_ptr() };
        let pts = if p.pts != NOPTS { p.pts } else { p.dts };
        let shown = pts != NOPTS && p.flags & ffi::AV_PKT_FLAG_DISCARD == 0;
        if p.flags & ffi::AV_PKT_FLAG_KEY != 0 {
            keyframes += 1;
            if one_group && keyframes > 1 {
                // The next group starts here; it can still be the latest picture.
                if shown && span.last.is_none_or(|(l, _)| pts > l) {
                    span.last = Some((pts, p.duration));
                }
                return Ok(span);
            }
        }
        if shown {
            span.add(pts, p.duration);
        }
    }
}

/// Opens `path` to read packets of video stream `stream`, with the stream's time base.
/// `interrupt` can stop its reads (see [`crate::open_container_with`]).
pub(crate) fn open_stream(
    path: &Path,
    stream: u32,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<(Input, TimeBase), MediaError> {
    let input = open_input_for_decoding_with(path, interrupt)?;
    let st = input
        .stream(stream as usize)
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
    let tb: TimeBase = convert::time_base(st.time_base().into())
        .ok_or_else(|| MediaError::Unsupported("stream has no time base".into()))?;
    Ok((input, tb))
}

pub(crate) fn stream_times(
    path: &Path,
    stream: u32,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<StreamTimes, MediaError> {
    let (mut input, tb) = open_stream(path, stream, interrupt)?;
    let index = stream as usize;
    let (start, duration) = input
        .stream(index)
        .map_or((NOPTS, 0), |st| (st.start_time(), st.duration()));
    discard_other_streams(&mut input, index);

    let head = scan(&mut input, index, true)?;
    let first = head
        .first
        .ok_or_else(|| ff_err("stream times", "the stream has no timestamped packets"))?;

    // The last keyframe at or before the declared end (or the end of any stream when the
    // container declares none), then everything after it.
    let end = match (start, duration) {
        (s, d) if s != NOPTS && d > 0 => s.saturating_add(d),
        // Far past any end, with room for demuxers that shift the target.
        _ => i64::MAX / 4,
    };
    // SAFETY: valid format context and stream index. If the container can't seek, reading
    // simply goes on from the second group to the end.
    unsafe {
        ffi::av_seek_frame(
            input.as_mut_ptr(),
            index as i32,
            end,
            ffi::AVSEEK_FLAG_BACKWARD,
        )
    };
    let tail = scan(&mut input, index, false)?;
    let (last, last_duration) = match (head.last, tail.last) {
        (Some(h), Some(t)) => {
            if t.0 >= h.0 {
                t
            } else {
                h
            }
        }
        (Some(x), None) | (None, Some(x)) => x,
        (None, None) => (first, 0),
    };
    let time = |ticks| convert::time(ticks, tb);
    Ok(StreamTimes {
        first: time(first)?,
        last: time(last)?,
        last_duration: (last_duration > 0)
            .then(|| Time::checked_from_ticks(last_duration, tb).ok())
            .flatten(),
    })
}
