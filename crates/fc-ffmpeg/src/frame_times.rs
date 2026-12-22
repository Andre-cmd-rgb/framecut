//! The presentation time of every picture of a stream, without decoding.
//!
//! Many files hold them all in their index, read when the file is opened: that is used when
//! it provably gives the pictures' times. Otherwise every packet of the stream is read (its
//! data too, which containers have no way to skip), so that can take a while for a long file.

use std::path::Path;
use std::sync::Arc;

use fc_core::{Rounding, Time};
use fc_media::{DecodeControl, FrameTimes, MediaError};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::Ref as _;

use crate::convert::NOPTS;
use crate::times::{open_stream, stream_times};
use crate::video::{Armed, Interrupt};
use crate::{av_err, discard_other_streams, ff_err, io_failure, raw, read_packet};

pub(crate) fn frame_times(
    path: &Path,
    stream: u32,
    control: &DecodeControl,
) -> Result<FrameTimes, MediaError> {
    control.check()?;
    // Cancelling also ends the reads under way: a slow drive takes its time over opening a
    // file, too, and whoever cancels wants the drive for another one.
    let interrupt = Arc::new(Interrupt::default());
    let _armed = Armed::new(&interrupt, control);
    // Whatever an interrupted read is reported as, being cancelled is why.
    read(path, stream, control, Interrupt::callback(&interrupt))
        .map_err(|e| control.check().err().unwrap_or(e))
}

fn read(
    path: &Path,
    stream: u32,
    control: &DecodeControl,
    interrupt: ffi::AVIOInterruptCB,
) -> Result<FrameTimes, MediaError> {
    let span = stream_times(path, stream, Some(interrupt))?;
    control.check()?;
    let (mut input, base) = open_stream(path, stream, Some(interrupt))?;
    let index = stream as usize;
    let tick = |t: Time| t.to_ticks(base, Rounding::Nearest);
    let intra_only = is_intra_only(&input, index);
    let indexed = index_ticks(&mut input, index)
        .and_then(|ticks| shown_at(ticks, intra_only, tick(span.first), tick(span.last)));
    let (ticks, last_duration) = match indexed {
        Some(ticks) => (ticks, span.last_duration.map(tick)),
        None => from_packets(&mut input, index, control)?,
    };
    FrameTimes::new(base, ticks, last_duration)
        .ok_or_else(|| ff_err("frame times", "the stream has no usable timestamps"))
}

/// The entries of the container's index for a stream, if they list its every picture (some
/// containers index keyframes only; only those that count their pictures tell).
fn index_ticks(input: &mut Input, stream: usize) -> Option<Vec<i64>> {
    // SAFETY: a stream of an open input, which nothing else uses meanwhile. Each entry is
    // copied before the next call.
    unsafe {
        let st = *(*input.as_mut_ptr()).streams.add(stream);
        let count = ffi::avformat_index_get_entries_count(st);
        if count < 1 || i64::from(count) != (*st).nb_frames {
            return None;
        }
        let mut ticks = Vec::with_capacity(usize::try_from(count).ok()?);
        for i in 0..count {
            let entry = ffi::avformat_index_get_entry(st, i).as_ref()?;
            if entry.flags() & ffi::AVINDEX_DISCARD_FRAME == 0 {
                ticks.push(Some(entry.timestamp).filter(|t| *t != NOPTS)?);
            }
        }
        Some(ticks)
    }
}

/// Whether the stream's codec only has intra pictures, which are never reordered.
fn is_intra_only(input: &Input, stream: usize) -> bool {
    input.stream(stream).is_some_and(|st| {
        // SAFETY: parameters of a stream of an open input.
        raw::is_intra_only(unsafe { raw::codec_id(st.parameters().as_ptr()) })
    })
}

/// When pictures are shown, given their `index` entries and the `first` and `last` time one
/// is shown, or `None` if that doesn't follow for certain. An index holds decoding times.
/// Those are the presentation times where decoding keeps the order (`intra_only`). With
/// reordering, evenly spaced entries still give them when the pictures fill the stream from
/// its first to its last at that same spacing.
fn shown_at(index: Vec<i64>, intra_only: bool, first: i64, last: i64) -> Option<Vec<i64>> {
    if !index.windows(2).all(|w| w[0] < w[1]) {
        return None;
    }
    let (start, end) = (*index.first()?, *index.last()?);
    if intra_only && (start, end) == (first, last) {
        return Some(index);
    }
    let step = index.get(1)? - start;
    let steps = i64::try_from(index.len() - 1).ok()?;
    let even = index.windows(2).all(|w| w[1] - w[0] == step);
    (even && last.checked_sub(first)? == steps.checked_mul(step)?)
        .then(|| (0..=steps).map(|i| first + i * step).collect())
}

/// Reads every packet of the stream: the times of the pictures shown, in decoding order, and
/// the duration of the one shown last.
fn from_packets(
    input: &mut Input,
    stream: usize,
    control: &DecodeControl,
) -> Result<(Vec<i64>, Option<i64>), MediaError> {
    discard_other_streams(input, stream);
    let mut packet = ffmpeg_next::Packet::empty();
    let mut ticks = Vec::new();
    let mut last: Option<(i64, i64)> = None;
    loop {
        control.check()?;
        let read = read_packet(&mut packet, input);
        if let Some(code) = io_failure(input) {
            return Err(ff_err("read packet", av_err(code)));
        }
        match read {
            Ok(()) => {}
            Err(ffmpeg_next::Error::Eof) => break,
            Err(e) => return Err(ff_err("read packet", e)),
        }
        if packet.stream() != stream {
            continue;
        }
        // SAFETY: a packet just read, owned by `packet`.
        let p = unsafe { &*packet.as_ptr() };
        let pts = if p.pts != NOPTS { p.pts } else { p.dts };
        if pts == NOPTS || p.flags & ffi::AV_PKT_FLAG_DISCARD != 0 {
            continue;
        }
        ticks.push(pts);
        if last.is_none_or(|(l, _)| pts > l) {
            last = Some((pts, p.duration));
        }
    }
    // An interrupted read can look like the end of the file.
    control.check()?;
    Ok((ticks, last.map(|(_, d)| d).filter(|d| *d > 0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_counts_only_when_it_says_when_pictures_are_shown() {
        // Variable rate, no reordering.
        let uneven = vec![0, 33, 100, 133];
        assert_eq!(shown_at(uneven.clone(), true, 0, 133), Some(uneven.clone()));
        // The same entries with reordering: when each picture is shown can't be told.
        assert_eq!(shown_at(uneven.clone(), false, 0, 133), None);
        // The stream starts or ends elsewhere than the index says.
        assert_eq!(shown_at(uneven.clone(), true, 33, 133), None);
        assert_eq!(shown_at(uneven, true, 0, 166), None);
        // Constant rate with reordering: decoding starts two pictures early.
        assert_eq!(
            shown_at(vec![-80, -40, 0, 40], false, 0, 120),
            Some(vec![0, 40, 80, 120])
        );
        // Evenly decoded, but the pictures shown don't fill the stream evenly.
        assert_eq!(shown_at(vec![-80, -40, 0, 40], false, 0, 160), None);
        // Damaged: times that stand still.
        assert_eq!(shown_at(vec![0, 0, 40], true, 0, 40), None);
        assert_eq!(shown_at(vec![], true, 0, 0), None);
        assert_eq!(shown_at(vec![5], true, 5, 5), Some(vec![5]));
    }
}
