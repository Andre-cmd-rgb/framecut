//! Whether pictures missing between two others were ever in the file.
//!
//! Cutting a file without encoding ends it after some packet, and pictures are stored in the
//! order they are decoded: the last ones there are shown after some that would have come next.
//! Trimming tools, messengers and phones leave such holes near the end of a file, and in the
//! middle of joined ones. Nothing is damaged, and every player holds the picture before.

use std::path::Path;

use fc_core::{Rounding, Time};
use fc_media::MediaError;
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::Ref as _;

use crate::convert::{self, NOPTS};
use crate::damage::complete_index;
use crate::times::{open_stream, places_before, seek_back};
use crate::{av_err, discard_other_streams, ff_err, io_failure, read_packet};

/// See [`fc_media::MediaProvider::is_gap`].
pub(crate) fn is_gap(
    path: &Path,
    stream: u32,
    after: Time,
    before: Time,
) -> Result<bool, MediaError> {
    let (mut input, base) = open_stream(path, stream, None)?;
    let index = stream as usize;
    discard_other_streams(&mut input, index);
    let tick = |t: Time| convert::ticks(t, base, Rounding::Nearest);
    let (Some(after), Some(before)) = (tick(after), tick(before)) else {
        return Ok(false);
    };
    // A container that lists its packets up front says which there are.
    let listed = complete_index(&input);
    for place in places_before(after, base) {
        seek_back(&mut input, index, place);
        match look(&mut input, index, after, before)? {
            Found::Nothing { cut } => return Ok(listed || cut),
            Found::Picture => return Ok(false),
            Found::Elsewhere => {}
        }
    }
    Ok(false)
}

/// What the packets from one place on say about the time between two pictures.
enum Found {
    /// No picture is there. After damage, containers are read on from wherever they make sense
    /// again, which leaves the same hole, but pictures go on without errors only from a
    /// keyframe then, and with the ones shown after it. A `cut` leaves out what comes after
    /// the later picture: that is no keyframe, or none shown after it follow.
    Nothing { cut: bool },
    /// The file has a picture there.
    Picture,
    /// The two pictures weren't both among the packets read.
    Elsewhere,
}

/// Reads packets of `stream` from a keyframe on until none can be shown before `before`.
fn look(input: &mut Input, stream: usize, after: i64, before: i64) -> Result<Found, MediaError> {
    let mut packet = ffmpeg_next::Packet::empty();
    let (mut started, mut first, mut last) = (false, false, false);
    let mut cut = true;
    // In the group of pictures of a keyframe shown at `before`.
    let mut in_group = false;
    loop {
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
        let keyframe = p.flags & ffi::AV_PKT_FLAG_KEY != 0;
        started |= keyframe;
        in_group &= !keyframe;
        let pts = if p.pts != NOPTS { p.pts } else { p.dts };
        let shown = pts != NOPTS && p.flags & ffi::AV_PKT_FLAG_DISCARD == 0;
        if started && shown {
            if after < pts && pts < before {
                return Ok(Found::Picture);
            }
            first |= pts == after;
            last |= pts == before;
            if pts == before && keyframe {
                in_group = true;
            } else if pts > before && in_group {
                (cut, in_group) = (false, false);
            }
        }
        // No picture is shown before it is decoded.
        if p.dts != NOPTS && p.dts >= before && !in_group {
            break;
        }
    }
    Ok(match first && last {
        true => Found::Nothing { cut },
        false => Found::Elsewhere,
    })
}
