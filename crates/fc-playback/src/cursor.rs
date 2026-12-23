//! A decode session that answers "which frame shows at time t", decoding sequentially when
//! time moves forward and seeking only on jumps.

use std::path::PathBuf;
use std::sync::Arc;

use fc_core::{Rational, Time};
use fc_media::{
    DecodeControl, DecodeCounters, DecodePath, Keyframes, MediaError, VideoFrame, VideoSession,
    VideoSessionInfo,
};

/// How far ahead a forward jump may be before seeking beats decoding through.
const MAX_DECODE_THROUGH: Rational = Rational::from_int(2);

/// What a cursor did since its stats were last taken, for traces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CursorStats {
    /// Frames the session returned.
    pub returned: u32,
    /// Pictures the decoder produced, including preroll the session never returned. At least
    /// `returned` (providers that don't count report what was returned).
    pub frames: u32,
    /// Packets sent to the decoder (0 when the provider doesn't count).
    pub packets: u32,
    pub seeks: u32,
}

pub(crate) struct Cursor {
    pub path: PathBuf,
    /// The decode path for traces, e.g. `hw:d3d11va` or `sw:8`. A switch keeps the decoder, so
    /// it keeps the label too.
    pub label: Arc<str>,
    session: Box<dyn VideoSession>,
    /// How the session decoded the last frame read, shared with the pictures it gives. A
    /// session may change it (hardware turned down).
    info: Arc<VideoSessionInfo>,
    current: Option<VideoFrame>,
    /// The time sought when that found `current`, a later picture: there is none before it, so
    /// it is the answer from here on.
    sought: Option<Time>,
    next: Option<VideoFrame>,
    /// `next` hasn't been read yet (a cancelled read): read it before using it.
    need_next: bool,
    /// Reading `next` failed while `current` still answered: reported once a later time needs
    /// what comes after `current`, so damage nothing shows hurts nobody.
    next_error: Option<MediaError>,
    at_end: bool,
    /// Frames returned and seeks since [`Cursor::take_stats`], and the session's counters then.
    returned: u32,
    seeks: u32,
    counted: DecodeCounters,
}

impl std::fmt::Debug for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cursor")
            .field("path", &self.path)
            .field("info", self.session.info())
            .finish()
    }
}

fn label_of(path: &DecodePath) -> Arc<str> {
    Arc::from(match path {
        DecodePath::Hardware { device, .. } => format!("hw:{device}"),
        DecodePath::Software { threads } => format!("sw:{threads}"),
    })
}

impl Cursor {
    pub fn new(path: PathBuf, session: Box<dyn VideoSession>) -> Cursor {
        let info = Arc::new(session.info().clone());
        let label = label_of(&info.path);
        let counted = session.counters();
        Cursor {
            path,
            label,
            session,
            info,
            current: None,
            sought: None,
            next: None,
            need_next: false,
            next_error: None,
            at_end: false,
            returned: 0,
            seeks: 0,
            counted,
        }
    }

    fn pull(&mut self, control: &DecodeControl) -> Result<Option<VideoFrame>, MediaError> {
        if self.at_end {
            return Ok(None);
        }
        let read = self.session.next_frame_with(control);
        self.look_at_path();
        let f = read?;
        if f.is_none() {
            self.at_end = true;
        } else {
            self.returned += 1;
        }
        Ok(f)
    }

    fn seek(&mut self, t: Time, control: &DecodeControl) -> Result<(), MediaError> {
        control.check()?;
        self.forget();
        self.session.seek_with(t, control)?;
        self.seeks += 1;
        self.at_end = false;
        self.current = self.pull(control)?;
        self.sought = Some(t);
        self.need_next = true;
        Ok(())
    }

    /// Forgets the position: the next answer needs a seek.
    fn forget(&mut self) {
        self.current = None;
        self.sought = None;
        self.next = None;
        self.need_next = false;
        self.next_error = None;
    }

    /// Whether `t` is inside the current frame's own duration (or before the first frame), so
    /// whatever comes after it can't be what shows at `t`. Unknown without a duration.
    fn within_current(&self, t: Time) -> bool {
        let end = self.current.as_ref().and_then(VideoFrame::end);
        end.is_some_and(|end| t < end)
    }

    /// Whether `t` is before the current frame and that is the answer all the same: a seek to
    /// `t` or before found nothing earlier.
    fn before_first(&self, t: Time) -> bool {
        let current = self.current.as_ref();
        current.is_some_and(|c| t < c.pts) && self.sought.is_some_and(|sought| sought <= t)
    }

    /// Whether the last answer is known to be the answer at `t` too, without reading on.
    pub fn still_shows(&self, t: Time) -> bool {
        if self.current.as_ref().is_none_or(|c| t < c.pts) {
            return self.before_first(t);
        }
        match &self.next {
            Some(next) => t < next.pts,
            None if self.next_error.is_some() => self.within_current(t),
            None => !self.need_next,
        }
    }

    /// The frame displayed at media time `t`: the last frame whose pts is at or before `t`
    /// (or the first frame if `t` is before it, or the last frame past the end).
    ///
    /// Knowing that means reading the frame after it too. If only that one can't be read, the
    /// frame is still the answer for its own duration, and the error comes with the first `t`
    /// past it.
    ///
    /// After an error the cursor forgets its position, so the next call seeks instead of
    /// answering with the frame it held when decoding failed.
    ///
    /// Stops with [`MediaError::Cancelled`] once `control` is cancelled, keeping what it
    /// decoded: the next call goes on from there.
    ///
    /// Decoding forward, `passed` gets every frame gone past, with the time of the one after it
    /// and how the session decodes.
    pub fn frame_at_with(
        &mut self,
        t: Time,
        control: &DecodeControl,
        passed: &mut dyn FnMut(VideoFrame, Time, &Arc<VideoSessionInfo>),
    ) -> Result<Option<VideoFrame>, MediaError> {
        let result = self.advance(t, control, passed);
        if result.as_ref().is_err_and(|e| !e.is_cancelled()) {
            self.forget();
        }
        result
    }

    /// The session may have changed how it decodes (hardware turned the stream down).
    fn look_at_path(&mut self) {
        if self.session.info() != &*self.info {
            self.info = Arc::new(self.session.info().clone());
            self.label = label_of(&self.info.path);
        }
    }

    /// How much there is to decode from here to `t` without a seek; `None` when it takes one.
    pub fn ahead(&self, t: Time) -> Option<Time> {
        if self.before_first(t) {
            return Some(Time::ZERO);
        }
        let ahead = t - self.current.as_ref()?.pts;
        (!ahead.is_negative() && ahead.seconds() <= MAX_DECODE_THROUGH).then_some(ahead)
    }

    /// About when the keyframes around `t` show, if the session knows
    /// ([`VideoSession::keyframes_around`]).
    pub fn keyframes_around(&self, t: Time) -> Option<Keyframes> {
        self.session.keyframes_around(t)
    }

    /// The keyframe nearest to `near`, decoded alone ([`VideoSession::keyframe_with`]): not an
    /// answer to what shows at any time. The cursor forgets its position, which the decoder
    /// left.
    pub fn keyframe_with(
        &mut self,
        near: Time,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        self.forget();
        let result = self.session.keyframe_with(near, control);
        self.look_at_path();
        if matches!(result, Ok(Some(_))) {
            self.returned += 1;
        }
        result
    }

    fn advance(
        &mut self,
        t: Time,
        control: &DecodeControl,
        passed: &mut dyn FnMut(VideoFrame, Time, &Arc<VideoSessionInfo>),
    ) -> Result<Option<VideoFrame>, MediaError> {
        if self.ahead(t).is_none() {
            self.seek(t, control)?;
        }
        if self.next_error.is_some() {
            if self.within_current(t) {
                return Ok(self.current.clone());
            }
            return Err(self.next_error.take().expect("checked above"));
        }
        loop {
            if self.need_next {
                match self.pull(control) {
                    Ok(next) => self.next = next,
                    Err(e) if !e.is_cancelled() && self.within_current(t) => {
                        self.next_error = Some(e);
                        break;
                    }
                    Err(e) => return Err(e),
                }
                self.need_next = false;
            }
            let next = match &self.next {
                Some(next) if next.pts <= t => next.pts,
                _ => break,
            };
            // A consistent pair at every point a cancellation can stop this.
            let before = std::mem::replace(&mut self.current, self.next.take());
            self.sought = None;
            self.need_next = true;
            if let Some(before) = before {
                passed(before, next, &self.info);
            }
        }
        Ok(self.current.clone())
    }

    /// How the session decodes.
    pub fn info(&self) -> &Arc<VideoSessionInfo> {
        &self.info
    }

    /// The presentation time of the frame after the current one: with the current frame's,
    /// the bracket the last answer came from. `None` past the last frame (or before any), and
    /// when the frame after it can't be read.
    pub fn next_pts(&self) -> Option<Time> {
        self.next.as_ref().map(|f| f.pts)
    }

    /// How long the current frame shows, as far as it is known.
    pub fn interval(&self) -> Option<Time> {
        let current = self.current.as_ref()?;
        let next = self.next_pts().or_else(|| current.end())?;
        Some(next - current.pts).filter(|d| *d > Time::ZERO)
    }

    /// How far it has read: to the frame after the current one, or to the current one's end when
    /// there is none.
    pub fn read_to(&self) -> Option<Time> {
        self.next_pts().or_else(|| self.current.as_ref()?.end())
    }

    /// When the current frame stops showing: at the next one, or after its own duration when
    /// the next one can't be read. `None` for the last frame, which stays.
    pub fn shows_until(&self) -> Option<Time> {
        match &self.next_error {
            Some(_) => self.current.as_ref().and_then(VideoFrame::end),
            None => self.next_pts(),
        }
    }

    /// What the cursor did since the last call, for traces.
    pub fn take_stats(&mut self) -> CursorStats {
        let now = self.session.counters();
        let delta = |a: u64, b: u64| u32::try_from(a.saturating_sub(b)).unwrap_or(u32::MAX);
        let stats = CursorStats {
            returned: self.returned,
            frames: delta(now.frames, self.counted.frames).max(self.returned),
            packets: delta(now.packets, self.counted.packets),
            seeks: self.seeks,
        };
        self.counted = now;
        self.returned = 0;
        self.seeks = 0;
        stats
    }
}

impl Cursor {
    /// Reuses this cursor's decoder for another file of the same format. Returns whether it
    /// switched; on `false` nothing changed.
    pub fn switch(&mut self, path: &std::path::Path, stream: u32) -> Result<bool, MediaError> {
        if !self.session.switch_source(path, stream)? {
            return Ok(false);
        }
        self.path = path.to_path_buf();
        self.forget();
        self.at_end = false;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{FrameRate, Rounding};
    use fc_media::{ChromaSubsampling, ColorTags, CpuPlanes, FrameData, PixelLayout, Rect};

    const RATE: FrameRate = FrameRate::FPS_24;

    fn f(n: i64) -> Time {
        RATE.time_of_frame(n)
    }

    #[derive(Debug)]
    struct NoPlanes;
    impl CpuPlanes for NoPlanes {
        fn plane_count(&self) -> usize {
            0
        }
        fn plane(&self, _: usize) -> &[u8] {
            &[]
        }
        fn stride(&self, _: usize) -> usize {
            0
        }
    }

    /// 24 pictures, some of which can't be read.
    #[derive(Debug)]
    struct Damaged {
        info: VideoSessionInfo,
        bad: Vec<i64>,
        /// Whether pictures say how long they show.
        timed: bool,
        at: i64,
    }

    impl VideoSession for Damaged {
        fn info(&self) -> &VideoSessionInfo {
            &self.info
        }
        fn seek(&mut self, time: Time) -> Result<(), MediaError> {
            self.at = RATE.frame_at(time, Rounding::Down);
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
            let n = self.at;
            self.at += 1;
            if self.bad.contains(&n) {
                return Err(MediaError::Unsupported(format!("picture {n}")));
            }
            Ok((n < 24).then(|| VideoFrame {
                stream: 0,
                pts: f(n),
                duration: self.timed.then(|| f(1)),
                width: 1,
                height: 1,
                visible: Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                layout: PixelLayout {
                    format: "test".into(),
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Cs420,
                    planar: true,
                    alpha: false,
                },
                color: ColorTags::UNKNOWN,
                data: FrameData::Cpu(Arc::new(NoPlanes)),
            }))
        }
    }

    fn cursor(bad: &[i64], timed: bool) -> Cursor {
        let session = Damaged {
            info: VideoSessionInfo {
                provider: "test",
                decoder: "fake".into(),
                path: DecodePath::Software { threads: 1 },
                fallback_reason: None,
            },
            bad: bad.to_vec(),
            timed,
            at: 0,
        };
        Cursor::new("damaged.mov".into(), Box::new(session))
    }

    fn at(c: &mut Cursor, t: Time) -> Result<Time, String> {
        match c.frame_at_with(t, &DecodeControl::none(), &mut |_, _, _| {}) {
            Ok(frame) => Ok(frame.expect("a picture").pts),
            Err(e) => Err(e.to_string()),
        }
    }

    #[test]
    fn a_picture_shows_for_its_time_when_the_next_cannot_be_read() {
        let mut c = cursor(&[6], true);
        for n in 3..6 {
            assert_eq!(at(&mut c, f(n)), Ok(f(n)));
        }
        let late = f(6) - Time::from_seconds(Rational::new(1, 1000));
        assert!(c.still_shows(late) && !c.still_shows(f(6)));
        assert_eq!(at(&mut c, late), Ok(f(5)), "still its time");
        assert!(at(&mut c, f(6)).unwrap_err().contains("picture 6"));
        // Then it knows no position: neither the old picture nor a skip over the damage.
        assert_eq!(at(&mut c, f(5)), Ok(f(5)));
        assert!(at(&mut c, f(7)).unwrap_err().contains("picture 6"));
        assert_eq!(at(&mut c, f(7)), Ok(f(7)), "a seek past it");

        // The same right after a seek.
        let mut c = cursor(&[6], true);
        assert_eq!(at(&mut c, f(5)), Ok(f(5)));
        assert!(at(&mut c, f(6)).unwrap_err().contains("picture 6"));
    }

    #[test]
    fn a_picture_of_unknown_length_does_not_hide_an_error() {
        let mut c = cursor(&[6], false);
        assert_eq!(at(&mut c, f(4)), Ok(f(4)));
        assert!(at(&mut c, f(5)).unwrap_err().contains("picture 6"));
    }
}
