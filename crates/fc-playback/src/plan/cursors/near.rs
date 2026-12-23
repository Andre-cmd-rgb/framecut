//! Stand-ins for a fast drag: keyframes, decoded alone, instead of the exact pictures of
//! sources that decode slower than the playhead moves.
//!
//! How fast a stream decodes is measured whenever enough of it is decoded, and kept per kind of
//! stream, so the next file of the same camera is known at once.

use std::sync::Arc;
use std::time::Duration;

use fc_core::Time;
use fc_media::{DecodeControl, Keyframes, ProviderRegistry};

use super::{
    CursorPool, FramePool, History, Opened, PictureError, RunCursor, RunError, RunKey, Share,
    SlotReport, State,
};
use crate::plan::{
    FrameLease, Input, Layer, Picture, PictureKey, PictureState, Program, Request, Slot,
    SourceEntry, Sources,
};

/// Fewer pictures than this say little about how fast a stream decodes: the first one takes
/// longer, and with several threads the last ones come at once.
const ENOUGH: u32 = 8;

/// A picture that takes less than this is fast enough, however fast the playhead moves.
const FAST: Duration = Duration::from_millis(60);

/// Kinds of streams remembered at most.
const MAX_KINDS: usize = 16;

/// How fast one kind of stream decodes.
#[derive(Debug)]
struct Pace {
    decoder: String,
    path: Arc<str>,
    size: (u32, u32),
    /// Seconds of video decoded in a second.
    speed: f64,
}

/// What was measured, the kind measured last at the end.
#[derive(Debug, Default)]
pub(super) struct Paces(Vec<Pace>);

impl Paces {
    fn is_of(pace: &Pace, cursor: &RunCursor) -> bool {
        pace.decoder == cursor.info().decoder
            && pace.path == *cursor.label()
            // Nothing decoded yet: most likely it is like the last one.
            && cursor.size.is_none_or(|size| size == pace.size)
    }

    fn of(&self, cursor: &RunCursor) -> Option<f64> {
        let pace = self.0.iter().rev().find(|p| Paces::is_of(p, cursor))?;
        Some(pace.speed)
    }

    /// `cursor` decoded `frames` pictures in `took`.
    pub(super) fn note(&mut self, cursor: &RunCursor, frames: u32, took: Duration) {
        let (Some(size), Some(interval)) = (cursor.size, cursor.interval) else {
            return;
        };
        if frames < ENOUGH || took.is_zero() {
            return;
        }
        let speed = f64::from(frames) * interval.as_secs_f64() / took.as_secs_f64();
        let known = self.0.iter().position(|p| Paces::is_of(p, cursor));
        let mut pace = match known {
            Some(i) => self.0.remove(i),
            None => Pace {
                decoder: cursor.info().decoder.clone(),
                path: Arc::clone(cursor.label()),
                size,
                speed,
            },
        };
        pace.speed = (pace.speed + speed) / 2.0;
        if self.0.len() >= MAX_KINDS {
            self.0.remove(0);
        }
        self.0.push(pace);
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

impl RunCursor {
    /// The keyframe at about `at`, one of [`Cursor::keyframes_around`]: the one decoded last
    /// again, or decoded alone now.
    ///
    /// [`Cursor::keyframes_around`]: crate::cursor::Cursor::keyframes_around
    fn keyframe(
        &mut self,
        at: Time,
        frames: &mut FramePool,
        history: &mut History,
        share: Share,
        control: &DecodeControl,
        report: &mut SlotReport,
    ) -> Result<Option<(FrameLease, PictureKey)>, PictureError> {
        if let Some((known, lease, key)) = &self.key
            && *known == at
        {
            return Ok(Some((lease.clone(), *key)));
        }
        self.forget();
        share.make_room(0, frames, history);
        frames.sweep();
        if frames.leased_by(share.owner) + 2 > usize::from(share.held) {
            return Err(PictureError::Full);
        }
        let result = self.cursor.keyframe_with(at, control);
        self.cut_short = false;
        report.add(self.take_stats());
        let frame = match result {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(None),
            Err(e) if e.is_cancelled() => return Err(PictureError::Cancelled),
            Err(e) => return Err(PictureError::Decode(e)),
        };
        self.size = Some((frame.width, frame.height));
        let (lease, key) = frames.picture(frame, self.source, share.owner);
        self.key = Some((at, lease.clone(), key));
        Ok(Some((lease, key)))
    }

    /// The keyframes around `wanted`, and how fast the playhead may move over this source for
    /// its exact picture to keep up, when that takes long enough to be worth a stand-in.
    ///
    /// A picture takes half a group of decoding on average, or less where the decoder only has
    /// to read on, and it is as late as the playhead goes on meanwhile. A keyframe is a quarter
    /// of a group away on average, so exact pictures are nearer up to half the speed the stream
    /// decodes at, and at up to about twice that speed they come more often. In between is the
    /// speed itself; it counts as much more as there is less to decode. So a drag forward that
    /// the decoder almost keeps up with shows picture after picture until it has fallen back.
    ///
    /// Proxies are made to be fast enough, and keep showing exact pictures on a machine too
    /// busy to decode them so as well.
    fn slow(&self, source: &SourceEntry, wanted: Time, paces: &Paces) -> Option<(Keyframes, f64)> {
        if self.no_keyframes || source.resolved.is_proxy {
            return None;
        }
        let around = self.cursor.keyframes_around(wanted)?;
        let speed = paces.of(self)?;
        // How far apart they are here. At the ends there is only one: as far as from it to
        // `wanted` and on.
        let group = match (around.before, around.after) {
            (Some(before), Some(after)) => after - before,
            (Some(before), None) => (wanted - before) + (wanted - before),
            (None, Some(after)) => (after - wanted) + (after - wanted),
            (None, None) => return None,
        };
        let half = group.as_secs_f64() / 2.0;
        let ahead = self.cursor.ahead(wanted).map(Time::as_secs_f64);
        let work = ahead.map_or(half, |t| t.min(half));
        (work >= FAST.as_secs_f64() * speed).then(|| (around, speed * half / work))
    }
}

/// What a stand-in goes by besides the frame itself.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Around<'a> {
    /// The frame on screen, or the one about to be.
    pub shown: Option<&'a Slot>,
    /// Which way the playhead moves, if it is clear.
    pub forward: Option<bool>,
    pub program: &'a Program,
}

impl Around<'_> {
    /// The keyframe on screen that the playhead is coming to: anything before it would be a
    /// step back.
    fn coming_to(&self, request: &Request) -> Option<&Picture> {
        let (_, near) = picture_of(self.shown?, request)?;
        let p = near?;
        let ahead = p.actual_pts > request.wanted_pts;
        let behind = p.actual_pts < request.wanted_pts;
        self.forward
            .is_some_and(|forward| if forward { ahead } else { behind })
            .then_some(p)
    }
}

impl CursorPool {
    /// How fast the playhead may move, in timeline seconds per second, for the exact pictures
    /// `slot` still misses to keep up with it. `None` when they always do, or as far as
    /// anybody knows. Pictures in the history are filled in on the way, and with `open`
    /// decoders are opened for the others.
    pub(crate) fn keeps_up_to(
        &mut self,
        slot: &mut Slot,
        sources: &Sources,
        providers: &ProviderRegistry,
        control: &DecodeControl,
        open: bool,
        report: &mut SlotReport,
    ) -> Result<Option<f64>, RunError> {
        if open {
            let _ = self.reserve(slot);
        }
        // Seconds of decoding per second of timeline.
        let mut load = 0.0;
        for i in 0..slot.requests.len() {
            let request = slot.requests[i];
            let Some(source) = pending(slot, i).and_then(|r| sources.get(r.source?)) else {
                continue;
            };
            if let Some(picture) = self.kept(&request, source, i == 0, report) {
                slot.pictures[i] = PictureState::Ready(picture);
                continue;
            }
            let session = if open {
                self.session_on(&request, source, providers, control, report)?
            } else {
                let on = |s: &&super::Session| s.key.source == source.id && s.cursor.is_some();
                let mut open = self.sessions.iter().enumerate();
                open.find(|(_, s)| on(s)).map(|(i, _)| i)
            };
            let cursor = session.and_then(|s| self.sessions[s].cursor.as_ref());
            if let Some((_, limit)) =
                cursor.and_then(|c| c.slow(source, request.wanted_pts, &self.paces))
            {
                load += slot_speed(slot, i) / limit;
            }
        }
        Ok((load > 0.0).then(|| 1.0 / load))
    }

    /// Fills the pictures `slot` misses of slow sources with ones near them: the keyframe
    /// nearest to the time wanted, or the picture of the same shot on screen, when that is as
    /// near. Sources without usable keyframes stay as they are, and so do pictures from the
    /// history, unless they would be a step back from the keyframe on screen.
    ///
    /// Which keyframe is decided by what a person dragging expects to see, the shot under the
    /// playhead. One before the clip's in point leads up to it: the camera was running already.
    /// One at or after the out point is left out though it may be nearer: encoders start a group
    /// where the scene changes, so in a film cut into its shots that is the next shot.
    pub(crate) fn stand_in(
        &mut self,
        slot: &mut Slot,
        near: Around<'_>,
        sources: &Sources,
        providers: &ProviderRegistry,
        control: &DecodeControl,
        report: &mut SlotReport,
    ) -> Result<(), RunError> {
        let Around { shown, program, .. } = near;
        for i in 0..slot.requests.len() {
            let request = slot.requests[i];
            if let PictureState::Ready(_) = &slot.pictures[i]
                && let Some(p) = near.coming_to(&request)
            {
                stood_in(i, &request, p.clone(), slot, report);
                continue;
            }
            let Some(source) = pending(slot, i).and_then(|r| sources.get(r.source?)) else {
                continue;
            };
            let Some(s) = self.session_on(&request, source, providers, control, report)? else {
                continue;
            };
            let wanted = request.wanted_pts;
            let cursor = self.sessions[s].cursor.as_ref();
            let Some((mut around, _)) = cursor.and_then(|c| c.slow(source, wanted, &self.paces))
            else {
                continue;
            };
            let out = program.source_out(request.clip);
            let out = out.map(|t| source.media_time(t));
            // A dissolve goes on past the out point.
            let in_shot = |t: Time| t <= wanted || out.is_none_or(|out| t < out);
            let same_shot = shown.and_then(|shown| picture_of(shown, &request));
            // Twice, as the first keyframe read of a file may show later than was known before
            // (see `VideoSession::keyframes_around`), and so be the next shot's.
            for _ in 0..2 {
                around.after = around.after.filter(|&t| in_shot(t));
                let Some(nearest) = around.nearest(wanted) else {
                    break;
                };
                if let Some((p, _)) = same_shot
                    && apart(p.actual_pts, wanted) <= apart(nearest, wanted)
                {
                    stood_in(i, &request, p.clone(), slot, report);
                    break;
                }
                let keyframe = self.keyframe(s, source, nearest, i == 0, control, report)?;
                let Some(picture) = keyframe else {
                    break;
                };
                if in_shot(picture.actual_pts) {
                    stood_in(i, &request, picture, slot, report);
                    break;
                }
                let cursor = self.sessions[s].cursor.as_ref();
                let Some(known) = cursor.and_then(|c| c.cursor.keyframes_around(wanted)) else {
                    break;
                };
                around = known;
            }
        }
        Ok(())
    }

    fn keyframe(
        &mut self,
        session: usize,
        source: &SourceEntry,
        at: Time,
        first: bool,
        control: &DecodeControl,
        report: &mut SlotReport,
    ) -> Result<Option<Picture>, RunError> {
        let overhead = self.limits.held_per_run(0);
        let s = &mut self.sessions[session];
        let share = Share {
            owner: s.owner,
            held: s.held,
            overhead,
        };
        let Some(cursor) = s.cursor.as_mut() else {
            return Ok(None);
        };
        let (frames, history) = (&mut self.frames, &mut self.history);
        let answer = cursor.keyframe(at, frames, history, share, control, report);
        if first {
            report.label = Some(Arc::clone(cursor.label()));
        }
        match answer {
            Ok(Some((frame, key))) => Ok(Some(Picture {
                key,
                actual_pts: key.pts,
                frame,
                rotation: source.resolved.rotation,
                pixel_aspect: source.resolved.pixel_aspect,
                decoded: Arc::clone(cursor.info()),
            })),
            Err(PictureError::Cancelled) => Err(RunError::Cancelled),
            // Exactly then, now and from now on: that also finds out what is wrong, if
            // anything is.
            Ok(None) | Err(PictureError::Decode(_)) => {
                cursor.no_keyframes = true;
                Ok(None)
            }
            Err(PictureError::Full) => Ok(None),
        }
    }

    /// The session that decodes `request`, opened if there is none. `None` when it can't be:
    /// decoding the picture says why.
    fn session_on(
        &mut self,
        request: &Request,
        source: &SourceEntry,
        providers: &ProviderRegistry,
        control: &DecodeControl,
        report: &mut SlotReport,
    ) -> Result<Option<usize>, RunError> {
        let key = RunKey {
            run: request.run,
            source: source.id,
        };
        if self.failed(key).is_some() {
            return Ok(None);
        }
        if control.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        self.tick += 1;
        match self.session_for(key, source, providers) {
            Ok((i, decoder)) => {
                report.found(decoder);
                let s = &mut self.sessions[i];
                s.state = State::Active;
                s.last_use = self.tick;
                Ok(Some(i))
            }
            Err(Opened::Busy(e)) => Err(e),
            Err(Opened::Error(e)) => {
                self.strike(key, &e, 1);
                Ok(None)
            }
        }
    }
}

/// Request `i` of `slot`, while its picture is missing.
fn pending(slot: &Slot, i: usize) -> Option<&Request> {
    matches!(slot.pictures[i], PictureState::Pending).then(|| &slot.requests[i])
}

/// Source seconds per timeline second of request `i`.
fn slot_speed(slot: &Slot, i: usize) -> f64 {
    let sides = slot.layers.iter().flat_map(Layer::sides);
    let speeds = sides.filter_map(|side| match side.input {
        Input::File { picture, .. } if usize::from(picture.0) == i => Some(side.speed.to_f64()),
        _ => None,
    });
    speeds.fold(0.0, f64::max)
}

/// `picture` stands in for the one of request `i`.
fn stood_in(
    i: usize,
    request: &Request,
    picture: Picture,
    slot: &mut Slot,
    report: &mut SlotReport,
) {
    if i == 0 {
        report.target = Some(request.wanted_pts);
        report.near = Some(picture.actual_pts);
    }
    slot.pictures[i] = PictureState::Near(picture);
}

/// The picture `shown` has of the shot `request` is for, and again if it stands in for another.
fn picture_of<'a>(
    shown: &'a Slot,
    request: &Request,
) -> Option<(&'a Picture, Option<&'a Picture>)> {
    let mut pictures = shown.requests.iter().zip(&shown.pictures);
    let of_shot = |r: &Request| r.run == request.run && r.source == request.source;
    pictures.find_map(|(r, picture)| match picture {
        PictureState::Ready(p) if of_shot(r) => Some((p, None)),
        PictureState::Near(p) if of_shot(r) => Some((p, Some(p))),
        _ => None,
    })
}

fn apart(a: Time, b: Time) -> Time {
    if a > b { a - b } else { b - a }
}

#[cfg(test)]
mod tests {
    use fc_media::{DecodeCounters, MediaError, VideoFrame, VideoSession, VideoSessionInfo};

    use super::*;
    use crate::cursor::Cursor;
    use crate::plan::SourceId;
    use crate::plan::history::tests::{decoded, ms, picture};

    /// Keyframes are this many pictures apart.
    const GROUP: usize = 60;

    /// Pictures at any times.
    #[derive(Debug)]
    struct Session {
        info: VideoSessionInfo,
        pts: Vec<Time>,
        next: usize,
        target: Time,
        decoded: u64,
        /// Cancelled before this picture.
        stops_at: Option<usize>,
    }

    impl Session {
        fn showing(&self, time: Time) -> usize {
            self.pts.partition_point(|p| *p <= time).max(1) - 1
        }
    }

    impl VideoSession for Session {
        fn info(&self) -> &VideoSessionInfo {
            &self.info
        }
        fn counters(&self) -> DecodeCounters {
            DecodeCounters {
                packets: self.decoded,
                frames: self.decoded,
            }
        }
        fn seek(&mut self, time: Time) -> Result<(), MediaError> {
            if self.target != time {
                let n = self.showing(time);
                self.next = n - n % GROUP;
                self.target = time;
            }
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
            loop {
                if self.stops_at == Some(self.next) {
                    self.stops_at = None;
                    return Err(MediaError::Cancelled);
                }
                let Some(pts) = self.pts.get(self.next) else {
                    return Ok(None);
                };
                self.next += 1;
                self.decoded += 1;
                if self.next > self.showing(self.target) {
                    return Ok(Some(picture(*pts, 0)));
                }
            }
        }
        fn keyframes_around(&self, time: Time) -> Option<Keyframes> {
            let n = self.showing(time);
            let before = n - n % GROUP;
            Some(Keyframes {
                before: self.pts.get(before).copied(),
                after: self.pts.get(before + GROUP).copied(),
            })
        }
    }

    /// The speed measured decoding a file with `pts` from the keyframe before `to`, when every
    /// picture takes 10 ms. With `stops_at`, on the second try.
    fn speed(pts: Vec<Time>, to: Time, stops_at: Option<usize>) -> f64 {
        let session = Session {
            info: (*decoded()).clone(),
            pts,
            next: 0,
            target: ms(-1),
            decoded: 0,
            stops_at,
        };
        let cursor = Cursor::new("a.mov".into(), Box::new(session));
        let mut cursor = RunCursor::new(cursor, SourceId(1));
        let mut paces = Paces::default();
        for _ in 0..=usize::from(stops_at.is_some()) {
            let (_, stats) = cursor.frame_at(to, &DecodeControl::none(), &mut |_, _, _| {});
            let took = Duration::from_millis(10) * stats.frames;
            paces.note(&cursor, stats.frames, took);
        }
        paces.of(&cursor).unwrap()
    }

    /// Recordings of a screen keep a picture until something changes.
    #[test]
    fn speed_is_measured_over_all_pictures_not_by_the_last_one() {
        let close = |a: f64, b: f64| assert!((a / b - 1.0).abs() < 0.25, "{a}, not {b}");
        // 25 a second take 10 ms each.
        let steady: Vec<Time> = (0..100).map(|n| ms(n * 40)).collect();
        close(speed(steady.clone(), ms(1600), None), 4.0);
        close(speed(steady, ms(1600), Some(20)), 4.0);
        // Every tenth one stays for two seconds: 236 ms on average.
        let held: Vec<Time> = (0..100).map(|n| ms(n * 40 + n / 10 * 1960)).collect();
        for n in [38, 39, 40, 41] {
            close(speed(held.clone(), held[n], None), 23.6);
        }
    }
}
