//! A decode session that answers "which frame shows at time t", decoding sequentially when
//! time moves forward and seeking only on jumps.

use std::path::PathBuf;
use std::sync::Arc;

use fc_core::{Rational, Time};
use fc_media::{
    DecodeControl, DecodeCounters, DecodePath, MediaError, VideoFrame, VideoSession,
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
    /// The decode path `label` names; a session may change it (hardware turned down).
    path_shown: DecodePath,
    current: Option<VideoFrame>,
    next: Option<VideoFrame>,
    /// `next` hasn't been read yet (a cancelled read): read it before using it.
    need_next: bool,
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
        let label = label_of(&session.info().path);
        let counted = session.counters();
        Cursor {
            path,
            label,
            path_shown: session.info().path.clone(),
            session,
            current: None,
            next: None,
            need_next: false,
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
        let f = self.session.next_frame_with(control)?;
        if f.is_none() {
            self.at_end = true;
        } else {
            self.returned += 1;
        }
        Ok(f)
    }

    fn seek(&mut self, t: Time, control: &DecodeControl) -> Result<(), MediaError> {
        control.check()?;
        self.current = None;
        self.next = None;
        self.need_next = false;
        self.session.seek_with(t, control)?;
        self.seeks += 1;
        self.at_end = false;
        self.current = self.pull(control)?;
        self.need_next = true;
        self.next = self.pull(control)?;
        self.need_next = false;
        Ok(())
    }

    /// The frame displayed at media time `t`: the last frame whose pts is at or before `t`
    /// (or the first frame if `t` is before it, or the last frame past the end).
    ///
    /// After an error the cursor forgets its position, so the next call seeks instead of
    /// answering with the frame it held when decoding failed.
    ///
    /// Stops with [`MediaError::Cancelled`] once `control` is cancelled, keeping what it
    /// decoded: the next call goes on from there.
    ///
    /// Decoding forward, `passed` gets every frame gone past, with the time of the one after it.
    pub fn frame_at_with(
        &mut self,
        t: Time,
        control: &DecodeControl,
        passed: &mut dyn FnMut(VideoFrame, Time),
    ) -> Result<Option<VideoFrame>, MediaError> {
        let result = self.advance(t, control, passed);
        if self.session.info().path != self.path_shown {
            // The session changed how it decodes (hardware turned the stream down).
            self.path_shown = self.session.info().path.clone();
            self.label = label_of(&self.path_shown);
        }
        if result.as_ref().is_err_and(|e| !e.is_cancelled()) {
            self.current = None;
            self.next = None;
            self.need_next = false;
        }
        result
    }

    fn advance(
        &mut self,
        t: Time,
        control: &DecodeControl,
        passed: &mut dyn FnMut(VideoFrame, Time),
    ) -> Result<Option<VideoFrame>, MediaError> {
        let jump = match &self.current {
            None => true,
            Some(cur) => t < cur.pts || (t - cur.pts).seconds() > MAX_DECODE_THROUGH,
        };
        if jump {
            self.seek(t, control)?;
        }
        loop {
            if self.need_next {
                self.next = self.pull(control)?;
                self.need_next = false;
            }
            let next = match &self.next {
                Some(next) if next.pts <= t => next.pts,
                _ => break,
            };
            // A consistent pair at every point a cancellation can stop this.
            let before = std::mem::replace(&mut self.current, self.next.take());
            self.need_next = true;
            if let Some(before) = before {
                passed(before, next);
            }
        }
        Ok(self.current.clone())
    }

    /// How the session decodes.
    pub fn info(&self) -> &VideoSessionInfo {
        self.session.info()
    }

    /// The presentation time of the frame after the current one: with the current frame's,
    /// the bracket the last answer came from. `None` past the last frame (or before any).
    pub fn next_pts(&self) -> Option<Time> {
        self.next.as_ref().map(|f| f.pts)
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
        self.current = None;
        self.next = None;
        self.need_next = false;
        self.at_end = false;
        Ok(true)
    }
}
