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
    let mut in_order = false;
    for place in places_before(after, base) {
        seek_back(&mut input, index, place);
        match look(&mut input, index, after, before)? {
            Found::Picture => return Ok(false),
            // What the container listed up front is all there ever was.
            Found::Nothing(_) if lists_all_read(&input, index) => return Ok(true),
            Found::Nothing(Rest::GoesOn) => return Ok(false),
            Found::Nothing(Rest::Ends { reordered: true }) => return Ok(true),
            // Pictures shown in the order they are stored leave no hole where a file is cut.
            // The start of a group says too little of that: once more, from the one before.
            Found::Nothing(Rest::Ends { reordered: false }) if in_order => return Ok(false),
            Found::Nothing(Rest::Ends { reordered: false }) => in_order = true,
            Found::Elsewhere => {}
        }
    }
    Ok(false)
}

/// Whether the header listed every packet the demuxer knows of by now. It doesn't list those
/// of a fragmented file, where whole fragments can be lost: each says what is in it only.
fn lists_all_read(input: &Input, stream: usize) -> bool {
    // SAFETY: a stream of an open input. Only the header sets `nb_frames`, fragments add to
    // the index.
    unsafe {
        let st = *(*input.as_ptr()).streams.add(stream);
        let known = ffi::avformat_index_get_entries_count(st);
        complete_index(input) && i64::from(known) <= (*st).nb_frames
    }
}

/// What the packets from one place on say about the time between two pictures.
enum Found {
    /// No picture is there.
    Nothing(Rest),
    /// The file has a picture there.
    Picture,
    /// The two pictures weren't both among the packets read.
    Elsewhere,
}

/// What follows the later picture in its group, up to the next keyframe. A file cut without
/// encoding lacks the end of a group. Damage leaves holes anywhere, and decoders often don't
/// notice: nothing may refer to what is lost.
enum Rest {
    /// Pictures shown later, some of them maybe stored after the next keyframe, which another
    /// file joined to this one doesn't start with; or a damaged packet. What is missing was
    /// lost in the middle.
    GoesOn,
    /// Nothing but pictures shown earlier. `reordered`: the stream has such pictures at all.
    Ends { reordered: bool },
}

/// Reads packets of `stream` from a keyframe on until they answer.
fn look(input: &mut Input, stream: usize, after: i64, before: i64) -> Result<Found, MediaError> {
    let mut packet = ffmpeg_next::Packet::empty();
    // Elsewhere decoding times may be made up from the others.
    let has_decoding_times = complete_index(input);
    let (mut started, mut first) = (false, false);
    let (mut latest, mut reordered) = (i64::MIN, false);
    let mut damaged = false;
    // Keyframes shown after the later picture, which may still come after one of them.
    let mut keyframes_past = 0;
    // From the later picture on. `GoesOn` is final.
    let mut rest: Option<Rest> = None;
    // The keyframe after that, and whether the picture stored next was seen, too.
    let mut next_group = None;
    let mut decided = false;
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
        let pts = if p.pts != NOPTS { p.pts } else { p.dts };
        if let Some(keyframe) = next_group
            && !decided
        {
            if before < pts && pts < keyframe {
                rest = Some(Rest::GoesOn);
            }
            decided = true;
        }
        if p.flags & ffi::AV_PKT_FLAG_KEY != 0 {
            started = true;
            next_group = next_group.or(rest.is_some().then_some(pts));
            damaged &= next_group.is_some();
            keyframes_past += u32::from(pts > before);
        }
        let ended = next_group.is_some();
        damaged |= !ended && p.flags & ffi::AV_PKT_FLAG_CORRUPT != 0;
        let shown = pts != NOPTS && p.flags & ffi::AV_PKT_FLAG_DISCARD == 0;
        if started && shown {
            if after < pts && pts < before {
                return Ok(Found::Picture);
            }
            first |= pts == after;
            if p.pts != NOPTS && !ended {
                reordered |= pts < latest;
                latest = latest.max(pts);
            }
            if pts == before {
                rest.get_or_insert(Rest::Ends { reordered: false });
            } else if pts > before && !ended && rest.is_some() {
                rest = Some(Rest::GoesOn);
            }
        }
        decided |= matches!(rest, Some(Rest::GoesOn));
        let enough = match has_decoding_times {
            // No picture is shown before it is decoded.
            true => p.dts != NOPTS && p.dts >= before && (decided || rest.is_none()),
            false => decided || keyframes_past > 1,
        };
        if enough {
            break;
        }
    }
    Ok(match rest {
        Some(Rest::GoesOn) if first || !has_decoding_times => Found::Nothing(Rest::GoesOn),
        Some(Rest::Ends { .. }) if first && damaged => Found::Nothing(Rest::GoesOn),
        Some(Rest::Ends { .. }) if first => Found::Nothing(Rest::Ends { reordered }),
        _ => Found::Elsewhere,
    })
}
