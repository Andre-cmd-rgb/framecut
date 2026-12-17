//! A decode session that answers "which frame shows at time t", decoding sequentially when
//! time moves forward and seeking only on jumps.

use std::path::PathBuf;
use std::sync::Arc;

use fc_core::{Rational, Time};
use fc_media::{DecodePath, MediaError, VideoFrame, VideoSession};

/// How far ahead a forward jump may be before seeking beats decoding through.
const MAX_DECODE_THROUGH: Rational = Rational::from_int(2);

pub(crate) struct Cursor {
    pub path: PathBuf,
    /// The decode path for traces, e.g. `hw:d3d11va` or `sw:8`. A switch keeps the decoder, so
    /// it keeps the label too.
    pub label: Arc<str>,
    session: Box<dyn VideoSession>,
    current: Option<VideoFrame>,
    next: Option<VideoFrame>,
    at_end: bool,
    /// Frames decoded since the last call, for traces.
    pub decoded: u32,
    pub seeks: u32,
}

impl std::fmt::Debug for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cursor")
            .field("path", &self.path)
            .field("info", self.session.info())
            .finish()
    }
}

impl Cursor {
    pub fn new(path: PathBuf, session: Box<dyn VideoSession>) -> Cursor {
        let label = match &session.info().path {
            DecodePath::Hardware { device, .. } => format!("hw:{device}"),
            DecodePath::Software { threads } => format!("sw:{threads}"),
        };
        Cursor {
            path,
            label: Arc::from(label),
            session,
            current: None,
            next: None,
            at_end: false,
            decoded: 0,
            seeks: 0,
        }
    }

    fn pull(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if self.at_end {
            return Ok(None);
        }
        let f = self.session.next_frame()?;
        if f.is_none() {
            self.at_end = true;
        } else {
            self.decoded += 1;
        }
        Ok(f)
    }

    fn seek(&mut self, t: Time) -> Result<(), MediaError> {
        self.session.seek(t)?;
        self.seeks += 1;
        self.at_end = false;
        self.current = self.pull()?;
        self.next = self.pull()?;
        Ok(())
    }

    /// The frame displayed at media time `t`: the last frame whose pts is at or before `t`
    /// (or the first frame if `t` is before it, or the last frame past the end).
    ///
    /// After an error the cursor forgets its position, so the next call seeks instead of
    /// answering with the frame it held when decoding failed.
    pub fn frame_at(&mut self, t: Time) -> Result<Option<VideoFrame>, MediaError> {
        let result = self.advance(t);
        if result.is_err() {
            self.current = None;
            self.next = None;
        }
        result
    }

    fn advance(&mut self, t: Time) -> Result<Option<VideoFrame>, MediaError> {
        let jump = match &self.current {
            None => true,
            Some(cur) => t < cur.pts || (t - cur.pts).seconds() > MAX_DECODE_THROUGH,
        };
        if jump {
            self.seek(t)?;
        }
        while let Some(next) = &self.next {
            if next.pts > t {
                break;
            }
            self.current = self.next.take();
            self.next = self.pull()?;
        }
        Ok(self.current.clone())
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
        self.at_end = false;
        Ok(true)
    }
}
