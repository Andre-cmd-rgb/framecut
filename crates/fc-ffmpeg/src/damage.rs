//! Finding damage while decoding, for sessions asked to report it
//! ([`fc_media::DamagePolicy::Report`]).
//!
//! FFmpeg says that data is damaged in several places, and a session puts them together:
//!
//! - packets flagged corrupt (the file ends inside one), and packets decoders refuse;
//! - frames flagged corrupt or with decode errors (H.264 and ProRes);
//! - slices HEVC's decoder skips. It says so only in its log: the frame comes out half
//!   decoded, or not at all, without a flag. (Asking it to fail instead, with
//!   `AV_EF_EXPLODE`, also refuses intact pictures whose metadata it can't parse.) Each
//!   packet carries a [`PacketTag`] through the decoder, which the log callback marks;
//! - pictures that never come out ([`PictureWatch`]);
//! - packets the container lists after the last one it could read ([`Reading`]).

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use fc_core::{Time, TimeBase};
use fc_media::{DamageKind, MediaError};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;

use crate::convert::{self, NOPTS};
use crate::raw;

/// Error codes that mean the data can't be decoded, as opposed to a failure of the machine
/// or of our own calls. FFmpeg's decoders mostly return `AVERROR_INVALIDDATA`; some paths of
/// the H.264 decoder return a bare -1, wrapped libraries `EINVAL`, the AAC and AC-3 decoders
/// their header parsers' own codes (`AAC_PARSE_ERROR_SYNC` = -0x1030c0a and so on), and a
/// flipped bit can ask for a feature the decoder doesn't have.
pub(crate) fn is_damage(code: i32) -> bool {
    const EINVAL: i32 = 22;
    let header_parser = matches!(code.wrapping_neg(), c if c & 0xff_ffff == 0x03_0c0a && (1..=7).contains(&(c >> 24)));
    header_parser
        || code == ffi::AVERROR_INVALIDDATA
        || code == -1
        || code == ffi::AVERROR(EINVAL)
        || code == ffi::AVERROR_PATCHWELCOME
}

/// Whether a packet has nothing for the decoder. Containers may hold samples of no bytes
/// (nothing new to show); FFmpeg's decoders refuse them, or take them for the end of the
/// stream.
pub(crate) fn is_empty(packet: &ffi::AVPacket) -> bool {
    packet.size <= 0 && (!packet.data.is_null() || packet.side_data_elems <= 0)
}

/// Whether the demuxer is finding the stream's packets by looking for frame headers (MP3
/// files, raw AAC) rather than being told by the container where they are. Bytes that belong
/// to no frame come out as packets then too: tags and padding, before the first frame or
/// after the last. Asked after reading a packet; at the end of the file FFmpeg has put its
/// parser away and this says no.
pub(crate) fn scans_for_packets(input: &Input, stream: usize) -> bool {
    // SAFETY: an open input and one of its streams; the parser, if any, lives with it.
    unsafe {
        let ctx = input.as_ptr();
        if stream >= (*ctx).nb_streams as usize {
            return false;
        }
        let parser = ffi::av_stream_get_parser(*(*ctx).streams.add(stream));
        !parser.is_null() && (*parser).flags & ffi::PARSER_FLAG_COMPLETE_FRAMES == 0
    }
}

/// Whether the demuxer loads a complete list of packets with the header (MOV and MP4).
/// Others add entries as they go, or list only some packets.
pub(crate) fn complete_index(input: &Input) -> bool {
    // SAFETY: an open input, whose format is a static description with a name.
    let name = unsafe { convert::cstr((*(*input.as_ptr()).iformat).name) };
    name.is_some_and(|n| n.split(',').any(|n| n == "mov"))
}

/// What a video decoder context's `opaque` points at while it decodes a packet. FFmpeg copies
/// the pointer to the worker thread that gets the packet, so callbacks on that thread can
/// tell which packet they are about. Every context of this crate with a non-null `opaque`
/// points at one that outlives it.
#[derive(Debug)]
pub(crate) struct PacketTag {
    /// The hardware pixel format wanted, for `hw::get_format` (`AV_PIX_FMT_NONE` without).
    pub hw_format: i32,
    /// The decoder skipped a slice of this packet.
    skipped_slice: AtomicBool,
}

impl PacketTag {
    pub fn new(hw_format: i32) -> PacketTag {
        PacketTag {
            hw_format,
            skipped_slice: AtomicBool::new(false),
        }
    }
}

/// How many tags a decoder opened with `threads` threads needs for the packets it holds.
pub(crate) fn tags_for(threads: u16) -> usize {
    /// FFmpeg starts at most this many threads on its own (`MAX_AUTO_THREADS`).
    const MAX_AUTO_THREADS: u16 = 16;
    usize::from(threads.max(MAX_AUTO_THREADS)) + 1
}

/// The start of what FFmpeg's HEVC decoder logs (as a warning, followed by the NAL unit's
/// type) when it skips a unit it can't decode.
pub(crate) const SKIPPED_NAL: &[u8] = b"Skipping invalid undecodable NALU: ";

/// Called by the log callback for a message that starts with [`SKIPPED_NAL`], on the decoding
/// thread. Marks the packet's tag when the unit was a slice of a picture; parameter sets and
/// metadata don't change what is shown.
///
/// # Safety
///
/// `avcl` is null or the context FFmpeg logged with.
pub(crate) unsafe fn note_skipped_nal(avcl: *const c_void, message: &str) {
    /// NAL unit types from here on carry no picture data (HEVC table 7-1).
    const FIRST_NON_PICTURE_TYPE: u32 = 32;
    let kind = std::str::from_utf8(SKIPPED_NAL)
        .ok()
        .and_then(|start| message.strip_prefix(start))
        .and_then(|rest| rest.trim().parse::<u32>().ok());
    if avcl.is_null() || kind.is_none_or(|k| k >= FIRST_NON_PICTURE_TYPE) {
        return;
    }
    // SAFETY: every context FFmpeg logs with starts with its class pointer; only a codec
    // context is read further, and its `opaque` is null or a live `PacketTag` (see there).
    unsafe {
        if *(avcl as *const *const ffi::AVClass) != ffi::avcodec_get_class() {
            return;
        }
        let tag = (*(avcl as *const ffi::AVCodecContext)).opaque as *const PacketTag;
        if !tag.is_null() {
            (*tag).skipped_slice.store(true, Ordering::Release);
        }
    }
}

/// Damage that was found and not reported yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    /// Stream ticks; `None` until a missing picture tells which packet it was.
    at: Option<i64>,
    kind: DamageKind,
    detail: String,
}

impl Found {
    pub fn error(self, stream: usize, tb: TimeBase) -> MediaError {
        MediaError::Damaged {
            stream: stream as u32,
            at: self
                .at
                .and_then(|t| convert::ts(t, tb))
                .unwrap_or(Time::ZERO),
            kind: self.kind,
            detail: self.detail,
        }
    }
}

#[derive(Debug)]
struct Sent {
    tag: usize,
    pts: Option<i64>,
    /// Whether an error here is damage. Before the first keyframe after opening or seeking,
    /// and in pictures shown before it, references may simply not be there.
    trusted: bool,
}

/// Pictures of one timestamp sent to the decoder and not returned yet.
#[derive(Debug, Default)]
struct Expected {
    count: u32,
    /// Shown before the keyframe last sent before them.
    leading: bool,
}

/// Follows a stream's packets into the decoder and its pictures out of it, and says what got
/// damaged on the way, in presentation order.
#[derive(Debug)]
pub(crate) struct PictureWatch {
    /// Frame threads return results in packet order, this many packets behind the last sent.
    behind: usize,
    /// The decoder can lose a picture without an error.
    silent_losses: bool,
    /// The last packets sent, as many as can still have an error to come, oldest first.
    recent: VecDeque<Sent>,
    next_tag: usize,
    /// Pictures to come, by timestamp. Hidden ones are left out.
    expected: BTreeMap<i64, Expected>,
    first_key: Option<i64>,
    last_key: Option<i64>,
    /// A picture came out since opening or seeking.
    shown: Option<i64>,
    /// Everything read was sent; errors can't be traced to a packet any more.
    draining: bool,
    found: Vec<Found>,
    /// An error before anything could be trusted, damage only if no picture ever follows and
    /// reading started at the start of the stream.
    doubtful: Option<Found>,
}

impl PictureWatch {
    /// For an open decoder.
    pub fn new(ctx: &ffi::AVCodecContext) -> PictureWatch {
        let behind = if ctx.active_thread_type & ffi::FF_THREAD_FRAME != 0 {
            (ctx.thread_count - 1).max(0) as usize
        } else {
            0
        };
        PictureWatch::with(
            behind,
            raw::context_codec_id(ctx) == ffi::AVCodecID::AV_CODEC_ID_HEVC as i32,
        )
    }

    fn with(behind: usize, silent_losses: bool) -> PictureWatch {
        PictureWatch {
            behind,
            silent_losses,
            recent: VecDeque::new(),
            next_tag: 0,
            expected: BTreeMap::new(),
            first_key: None,
            last_key: None,
            shown: None,
            draining: false,
            found: Vec::new(),
            doubtful: None,
        }
    }

    /// Forgets everything: the decoder was emptied, and decoding goes on elsewhere.
    pub fn reset(&mut self) {
        *self = PictureWatch::with(self.behind, self.silent_losses);
    }

    /// `packet` goes to the decoder next, carrying one of `tags`, whose index this returns.
    pub fn sending(&mut self, packet: &ffi::AVPacket, tags: &[PacketTag]) -> usize {
        let pts = [packet.pts, packet.dts].into_iter().find(|&t| t != NOPTS);
        if packet.flags & ffi::AV_PKT_FLAG_KEY != 0 {
            if self.first_key.is_none() {
                // Packets before the first keyframe are part of pictures whose start is gone.
                self.first_key = pts;
                self.expected.clear();
            }
            self.last_key = pts;
        }
        let before_key = |key: Option<i64>| key.zip(pts).is_some_and(|(k, p)| p < k);
        let trusted =
            (self.first_key.is_some() || self.shown.is_some()) && !before_key(self.first_key);
        if trusted
            && packet.flags & ffi::AV_PKT_FLAG_DISCARD == 0
            && let Some(p) = pts
        {
            let e = self.expected.entry(p).or_default();
            e.count += 1;
            e.leading = before_key(self.last_key);
        }
        let tag = self.next_tag % tags.len().max(1);
        self.next_tag += 1;
        if let Some(t) = tags.get(tag) {
            t.skipped_slice.store(false, Ordering::Release);
        }
        while self.recent.len() > self.behind {
            self.recent.pop_front();
        }
        self.recent.push_back(Sent { tag, pts, trusted });
        if packet.flags & ffi::AV_PKT_FLAG_CORRUPT != 0 {
            let at = self.recent.len() - 1;
            self.damaged_packet(at, "the file ends inside the packet".into());
        }
        tag
    }

    /// The decoder refused a packet: the one whose result was due.
    pub fn refused(&mut self, detail: String) {
        if self.draining {
            // The error may be about any packet that had no result yet.
            let mut pending = self.recent.iter().rev().take(self.behind.max(1));
            let trusted = pending.all(|s| s.trusted);
            let found = Found {
                at: (!trusted)
                    .then(|| self.recent.back().and_then(|s| s.pts))
                    .flatten(),
                kind: DamageKind::Undecodable,
                detail,
            };
            if trusted {
                self.add(found);
            } else {
                self.doubtful.get_or_insert(found);
            }
            return;
        }
        // Until every thread has a packet no result is due, so the error is about the
        // packet just handed over.
        let due = if self.recent.len() > self.behind {
            0
        } else {
            self.recent.len().saturating_sub(1)
        };
        self.damaged_packet(due, detail);
    }

    /// Collects what the log callback noted in `tags`. Called after every call into the
    /// decoder, so before the picture of a marked packet is looked at.
    pub fn collect(&mut self, tags: &[PacketTag]) {
        for i in 0..self.recent.len() {
            let marked = tags
                .get(self.recent[i].tag)
                .is_some_and(|t| t.skipped_slice.swap(false, Ordering::AcqRel));
            if marked {
                self.damaged_packet(i, "part of the picture was skipped".into());
            }
        }
    }

    fn damaged_packet(&mut self, i: usize, detail: String) {
        let Some(sent) = self.recent.get(i) else {
            return;
        };
        let trusted = sent.trusted;
        let found = Found {
            at: sent.pts,
            kind: DamageKind::Undecodable,
            detail,
        };
        if trusted {
            self.add(found);
        } else {
            self.doubtful.get_or_insert(found);
        }
    }

    /// One report per place: a packet cut short is usually refused too.
    pub fn add(&mut self, found: Found) {
        if found.at.is_none() || self.found.iter().all(|f| f.at != found.at) {
            self.found.push(found);
        }
    }

    /// Nothing is left to send.
    pub fn draining(&mut self) {
        self.draining = true;
    }

    /// The decoder returned `f`, which has a time. Damage to report before (or instead of)
    /// showing it.
    pub fn picture(&mut self, f: &ffi::AVFrame) -> Option<Found> {
        let pts = f.pts;
        if f.flags & ffi::AV_FRAME_FLAG_CORRUPT != 0 || f.decode_error_flags != 0 {
            self.add(Found {
                at: Some(pts),
                kind: DamageKind::Corrupt,
                detail: format!("decode error flags {:#x}", f.decode_error_flags),
            });
        }
        self.passed(Some(pts));
        self.shown = Some(pts);
        self.doubtful = None;
        self.take(Some(pts))
    }

    /// The decoder returned its last picture. Called again after each report until `None`.
    pub fn end(&mut self) -> Option<Found> {
        self.passed(None);
        self.take(None)
    }

    /// What was wrong with packets that may only have lacked the ones before them, if nothing
    /// was shown since. It is damage when there are none before.
    pub fn doubt(&mut self) -> Option<Found> {
        self.doubtful.take().filter(|_| self.shown.is_none())
    }

    /// Every picture before `pts` (all of them at the end) had its turn. One that didn't
    /// come out is lost: its time belongs to an error whose packet isn't known, or, when
    /// there was no error, the loss itself is the damage.
    fn passed(&mut self, pts: Option<i64>) {
        let later = pts.map_or_else(BTreeMap::new, |p| self.expected.split_off(&p));
        let lost = std::mem::replace(&mut self.expected, later);
        if let Some(p) = pts
            && let Some(e) = self.expected.get_mut(&p)
        {
            e.count = e.count.saturating_sub(1);
            if e.count == 0 {
                self.expected.remove(&p);
            }
        }
        // An error whose packet isn't known is about the first lost picture nothing else
        // explains. When all of them are explained, it says again what is known already.
        let known: Vec<i64> = self.found.iter().filter_map(|f| f.at).collect();
        let mut unexplained = lost.keys().copied().filter(|t| !known.contains(t));
        let fallback = pts
            .is_none()
            .then_some(self.shown.or(self.first_key))
            .flatten();
        self.found.retain_mut(|f| {
            if f.at.is_some() {
                return true;
            }
            f.at = unexplained.next();
            if f.at.is_none() && lost.is_empty() {
                f.at = fallback;
                return true;
            }
            f.at.is_some()
        });
        // Pictures before the first one shown may be a decoder's way in after a seek (gradual
        // refresh), and leading ones are dropped where a stream was joined. Damaged pictures
        // take those that refer to them along, which needs no report of its own.
        if self.silent_losses
            && self.shown.is_some()
            && self.found.is_empty()
            && let Some((&at, _)) = lost.iter().find(|(_, e)| !e.leading)
        {
            self.found.push(Found {
                at: Some(at),
                kind: DamageKind::Missing,
                detail: "the decoder returned nothing for its packet".into(),
            });
        }
    }

    /// The earliest damage at or before `pts` (any at the end of the stream).
    fn take(&mut self, pts: Option<i64>) -> Option<Found> {
        let (i, _) = self
            .found
            .iter()
            .enumerate()
            .filter(|(_, f)| match (f.at, pts) {
                (Some(at), Some(p)) => at <= p,
                (None, Some(_)) => false,
                (_, None) => true,
            })
            .min_by_key(|(_, f)| f.at)?;
        Some(self.found.remove(i))
    }

    /// The earliest damage of any place, for a decoder that returns nothing but errors.
    pub fn give_up(&mut self) -> Option<Found> {
        let mut f = self.take(None)?;
        f.at = f.at.or(self.shown).or(self.first_key);
        Some(f)
    }
}

/// How far a stream was read, to tell a real end from data that stops too soon.
#[derive(Debug, Default)]
pub(crate) struct Reading {
    /// Decode time and place in the file of the last packet read, if it has them.
    last: Option<(i64, i64)>,
    /// Any packet was read since opening or seeking.
    any: bool,
    /// The latest end of a packet read, or where a seek went.
    reached: Option<i64>,
    /// The end was reported.
    reported: bool,
}

impl Reading {
    /// Reading goes on at `ticks` (the start of the stream when `None`).
    pub fn restart(&mut self, ticks: Option<i64>) {
        *self = Reading {
            reached: ticks,
            ..Default::default()
        };
    }

    pub fn note(&mut self, p: &ffi::AVPacket) {
        self.last = (p.dts != NOPTS).then_some((p.dts, p.pos));
        if let Some(t) = [p.pts, p.dts].into_iter().find(|&t| t != NOPTS) {
            let end = t.saturating_add(p.duration.max(0));
            // Where a seek went only counts until the first packet.
            self.reached = Some(match self.reached {
                Some(r) if self.any => r.max(end),
                _ => end,
            });
        }
        self.any = true;
    }

    /// The demuxer can't make sense of the file from here on.
    pub fn unreadable(&mut self, detail: String) -> Found {
        self.reported = true;
        Found {
            at: self.reached,
            kind: DamageKind::Undecodable,
            detail,
        }
    }

    /// After the demuxer said the file ends: whether its index lists a packet after the last
    /// one read. Reported once.
    pub fn cut_short(&mut self, input: &Input, stream: usize) -> Option<Found> {
        if self.reported {
            return None;
        }
        let (at, listed) = self.unread(input, stream)?;
        self.reported = true;
        Some(Found {
            at: Some(at),
            kind: DamageKind::EndsEarly,
            detail: format!("the file lists {listed} packets, and the last ones are missing"),
        })
    }

    fn unread(&self, input: &Input, stream: usize) -> Option<(i64, i32)> {
        // SAFETY: an open input and its streams; the entry is read before any other call.
        unsafe {
            let ctx = input.as_ptr();
            if !complete_index(input) || stream >= (*ctx).nb_streams as usize {
                return None;
            }
            let st = *(*ctx).streams.add(stream);
            let count = ffi::avformat_index_get_entries_count(st);
            let mut last = ptr::null();
            for i in (0..count).rev() {
                let e = ffi::avformat_index_get_entry(st, i);
                // Samples without data say nothing about where the data ends.
                if !e.is_null() && (*e).size() > 0 {
                    last = e;
                    break;
                }
            }
            if last.is_null() {
                return None;
            }
            let (ts, pos) = ((*last).timestamp, (*last).pos);
            let missing = match self.last {
                Some((read, at)) => read < ts && at != pos,
                // A packet without a decode time can't be compared.
                None => !self.any,
            };
            missing.then(|| (self.reached.unwrap_or(ts), count))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::OwnedFrame;

    fn packet(pts: i64, flags: i32) -> ffi::AVPacket {
        // SAFETY: a zeroed packet is a blank one; only plain fields are read.
        let mut p: ffi::AVPacket = unsafe { std::mem::zeroed() };
        (p.pts, p.dts, p.flags) = (pts, NOPTS, flags);
        p
    }

    fn picture(pts: i64) -> OwnedFrame {
        let f = OwnedFrame::alloc();
        // SAFETY: our own frame.
        unsafe { (*f.0).pts = pts };
        f
    }

    const KEY: i32 = ffi::AV_PKT_FLAG_KEY;

    #[test]
    fn decoder_errors_are_told_apart() {
        for damage in [
            ffi::AVERROR_INVALIDDATA,
            -1,
            ffi::AVERROR_PATCHWELCOME,
            -0x1030c0a,
            -0x3030c0a,
            -0x7030c0a,
        ] {
            assert!(is_damage(damage), "{damage:#x}");
        }
        // Out of memory, a failing device, a call at the wrong time, the end.
        for other in [
            ffi::AVERROR(12),
            ffi::AVERROR(5),
            ffi::AVERROR_BUG,
            ffi::AVERROR_EXTERNAL,
            ffi::AVERROR_EOF,
            -0x30c0a,
            i32::MIN,
        ] {
            assert!(!is_damage(other), "{other:#x}");
        }
    }

    fn tags(w: &PictureWatch) -> Vec<PacketTag> {
        (0..w.behind + 2).map(|_| PacketTag::new(-1)).collect()
    }

    /// Damage found when the picture at `pts` comes out, as (time, kind).
    fn shows(w: &mut PictureWatch, pts: i64) -> Option<(Option<i64>, DamageKind)> {
        w.picture(picture(pts).get()).map(|f| (f.at, f.kind))
    }

    #[test]
    fn an_error_is_reported_in_place_of_its_picture() {
        // Two frame threads: a result comes with the packet after its own.
        let mut w = PictureWatch::with(1, false);
        let t = tags(&w);
        // Decode order 0 3 1 2 6, where 1 is refused.
        w.sending(&packet(0, KEY), &t);
        w.sending(&packet(3, 0), &t);
        w.sending(&packet(1, 0), &t);
        w.sending(&packet(2, 0), &t);
        w.refused("no".into());
        assert_eq!(shows(&mut w, 0), None, "shown before the damage");
        let two = shows(&mut w, 2);
        assert_eq!(two, Some((Some(1), DamageKind::Undecodable)));
        assert_eq!(shows(&mut w, 3), None, "reported once");
        assert_eq!(w.end(), None);
    }

    #[test]
    fn an_error_while_draining_belongs_to_the_picture_that_is_missing() {
        let mut w = PictureWatch::with(3, false);
        let t = tags(&w);
        for i in 0..4 {
            w.sending(&packet(i, if i == 0 { KEY } else { 0 }), &t);
        }
        w.draining();
        assert_eq!(shows(&mut w, 0), None);
        w.refused("no".into());
        assert_eq!(shows(&mut w, 1), None, "not this one");
        assert_eq!(shows(&mut w, 3), Some((Some(2), DamageKind::Undecodable)));
        assert_eq!(w.end(), None);
        // The last packet is cut short, and refused only while draining: one report.
        w.reset();
        w.sending(&packet(0, KEY), &t);
        w.sending(&packet(1, ffi::AV_PKT_FLAG_CORRUPT), &t);
        w.draining();
        w.refused("no".into());
        assert_eq!(shows(&mut w, 0), None);
        assert_eq!(w.end().map(|f| f.at), Some(Some(1)));
        assert_eq!(w.end(), None);
        // The very last picture: nothing comes after it but the end.
        w.reset();
        w.sending(&packet(0, KEY), &t);
        w.sending(&packet(1, 0), &t);
        w.draining();
        assert_eq!(shows(&mut w, 0), None);
        w.refused("no".into());
        assert_eq!(w.end().map(|f| f.at), Some(Some(1)));
        assert_eq!(w.end(), None);
    }

    #[test]
    fn a_picture_that_never_comes_out_is_damage_where_decoders_dont_say() {
        for silent in [true, false] {
            let mut w = PictureWatch::with(0, silent);
            let t = tags(&w);
            for i in 0..5 {
                w.sending(&packet(i, if i == 0 { KEY } else { 0 }), &t);
            }
            assert_eq!(shows(&mut w, 0), None);
            assert_eq!(shows(&mut w, 1), None);
            let found = shows(&mut w, 3);
            // Other decoders report an error with it; without one a stream of fields, say,
            // simply has two packets for each picture.
            assert_eq!(found, silent.then_some((Some(2), DamageKind::Missing)));
            let end = w.end().map(|f| (f.at, f.kind));
            assert_eq!(end, silent.then_some((Some(4), DamageKind::Missing)));
            assert_eq!(w.end(), None);
        }
    }

    #[test]
    fn pictures_without_their_references_are_not_damage() {
        let mut w = PictureWatch::with(0, true);
        let t = tags(&w);
        // Reading starts inside a group of pictures: refused until the first keyframe. Then
        // the pictures shown before that keyframe need the group before it.
        w.sending(&packet(5, 0), &t);
        w.refused("no reference".into());
        w.sending(&packet(9, KEY), &t);
        w.sending(&packet(7, 0), &t);
        w.refused("no reference".into());
        w.sending(&packet(8, 0), &t);
        w.sending(&packet(10, 0), &t);
        assert_eq!(shows(&mut w, 9), None);
        assert_eq!(shows(&mut w, 10), None);
        // Hidden pictures (before an edit list's start) never come out; duplicate times do.
        w.sending(&packet(11, ffi::AV_PKT_FLAG_DISCARD), &t);
        w.sending(&packet(12, 0), &t);
        w.sending(&packet(12, 0), &t);
        assert_eq!(shows(&mut w, 12), None);
        assert_eq!(shows(&mut w, 12), None);
        // Leading pictures of a later keyframe that were dropped without an error, where a
        // stream was joined.
        w.sending(&packet(16, KEY), &t);
        w.sending(&packet(14, 0), &t);
        assert_eq!(shows(&mut w, 16), None);
        assert_eq!(w.end(), None);
    }

    #[test]
    fn a_stream_of_nothing_but_errors_is_damaged() {
        let mut w = PictureWatch::with(0, false);
        let t = tags(&w);
        w.sending(&packet(5, 0), &t);
        w.refused("no".into());
        assert_eq!(w.end(), None, "it may lack what came before");
        assert_eq!(w.doubt().map(|f| f.at), Some(Some(5)));
        assert_eq!(w.doubt(), None);
        w.reset();
        w.sending(&packet(6, KEY), &t);
        w.refused("no".into());
        assert_eq!(w.give_up().map(|f| f.at), Some(Some(6)));
        // Refused only while draining: a packet of either kind.
        let mut w = PictureWatch::with(3, false);
        let t = tags(&w);
        w.sending(&packet(5, 0), &t);
        w.sending(&packet(7, KEY), &t);
        w.draining();
        w.refused("no reference".into());
        assert_eq!(shows(&mut w, 7), None);
        assert_eq!((w.end(), w.doubt()), (None, None));
    }

    #[test]
    fn flagged_packets_and_pictures_are_damage() {
        let mut w = PictureWatch::with(0, false);
        let t = tags(&w);
        w.sending(&packet(0, KEY), &t);
        w.sending(&packet(1, ffi::AV_PKT_FLAG_CORRUPT), &t);
        w.refused("and refused as well".into());
        assert_eq!(shows(&mut w, 0), None);
        // A picture made of it anyway comes after the report, once.
        assert_eq!(shows(&mut w, 1), Some((Some(1), DamageKind::Undecodable)));
        let f = picture(2);
        // SAFETY: our own frame.
        unsafe { (*f.0).decode_error_flags = 8 };
        assert_eq!(
            w.picture(f.get()).map(|f| (f.at, f.kind)),
            Some((Some(2), DamageKind::Corrupt))
        );
        // A skipped slice, noted in the tag of its packet.
        let tag = w.sending(&packet(3, 0), &t);
        t[tag].skipped_slice.store(true, Ordering::Release);
        w.collect(&t);
        assert_eq!(shows(&mut w, 3), Some((Some(3), DamageKind::Undecodable)));
        assert_eq!(w.end(), None);
    }

    #[test]
    fn only_skipped_slices_mark_a_packet() {
        crate::init();
        let tag = PacketTag::new(-1);
        // SAFETY: a fresh codec context, freed below; the tag outlives it.
        unsafe {
            let mut ctx = ffi::avcodec_alloc_context3(ptr::null());
            (*ctx).opaque = &tag as *const PacketTag as *mut c_void;
            let log = |kind: i32| {
                ffi::av_log(
                    ctx as *mut c_void,
                    ffi::AV_LOG_WARNING,
                    c"Skipping invalid undecodable NALU: %d\n".as_ptr(),
                    kind,
                )
            };
            // A parameter set, metadata.
            log(33);
            log(39);
            assert!(!tag.skipped_slice.load(Ordering::Acquire));
            log(1);
            assert!(tag.skipped_slice.swap(false, Ordering::AcqRel));
            // Another kind of context is left alone.
            let input = ffi::avformat_alloc_context();
            note_skipped_nal(
                input as *const c_void,
                "Skipping invalid undecodable NALU: 1",
            );
            note_skipped_nal(ptr::null(), "Skipping invalid undecodable NALU: 1");
            ffi::avformat_free_context(input);
            assert!(!tag.skipped_slice.load(Ordering::Acquire));
            ffi::avcodec_free_context(&mut ctx);
        }
    }
}
