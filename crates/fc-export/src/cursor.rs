//! Decode sessions for export: one per source file, decoding forward, seeking only on jumps.

use std::path::{Path, PathBuf};

use fc_core::{Rational, Time};
use fc_media::{
    DecodePath, DecodePreferences, MediaError, ProviderRegistry, VideoFrame, VideoSession,
};

/// How far ahead a jump may be before seeking beats decoding through.
const MAX_DECODE_THROUGH: Rational = Rational::from_int(2);

pub(crate) struct Cursor {
    pub path: PathBuf,
    session: Box<dyn VideoSession>,
    current: Option<VideoFrame>,
    next: Option<VideoFrame>,
    at_end: bool,
    last_use: u64,
}

impl Cursor {
    fn pull(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if self.at_end {
            return Ok(None);
        }
        let f = self.session.next_frame()?;
        self.at_end = f.is_none();
        Ok(f)
    }

    fn seek(&mut self, t: Time) -> Result<(), MediaError> {
        self.session.seek(t)?;
        self.at_end = false;
        self.current = self.pull()?;
        self.next = self.pull()?;
        Ok(())
    }

    /// The frame displayed at media time `t`: the last frame whose pts is at or before `t`
    /// (the first frame before the start, the last frame past the end).
    pub fn frame_at(&mut self, t: Time) -> Result<Option<VideoFrame>, MediaError> {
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

    /// How this session decodes, for reports.
    pub fn describe(&self) -> String {
        let info = self.session.info();
        let path = match &info.path {
            DecodePath::Hardware { device, gpu_frames } => {
                format!(
                    "{} on {device}{}",
                    info.decoder,
                    if *gpu_frames { " (GPU frames)" } else { "" }
                )
            }
            DecodePath::Software { threads } => {
                format!("{} in software, {threads} threads", info.decoder)
            }
        };
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match &info.fallback_reason {
            Some(r) => format!("{name}: {path} ({r})"),
            None => format!("{name}: {path}"),
        }
    }
}

/// Open sessions, least recently used closed first. Export walks the timeline forward, so
/// two sessions cover a cut and its neighbor without holding every 4K decoder's memory.
pub(crate) struct Sources {
    open: Vec<Cursor>,
    max_open: usize,
    tick: u64,
    /// Every session opened, described, for the report.
    pub used: Vec<String>,
}

impl Sources {
    pub fn new(max_open: usize) -> Sources {
        Sources {
            open: Vec::new(),
            max_open: max_open.max(1),
            tick: 0,
            used: Vec::new(),
        }
    }

    pub fn get(
        &mut self,
        providers: &ProviderRegistry,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<&mut Cursor, MediaError> {
        self.tick += 1;
        if let Some(i) = self.open.iter().position(|c| c.path == path) {
            self.open[i].last_use = self.tick;
            return Ok(&mut self.open[i]);
        }
        if self.open.len() >= self.max_open {
            let oldest = (0..self.open.len())
                .min_by_key(|&i| self.open[i].last_use)
                .expect("open session");
            self.open.swap_remove(oldest);
        }
        let session = providers.open_video(path, stream, prefs)?;
        self.open.push(Cursor {
            path: path.to_path_buf(),
            session,
            current: None,
            next: None,
            at_end: false,
            last_use: self.tick,
        });
        let cursor = self.open.last_mut().expect("just pushed");
        Ok(cursor)
    }

    /// Records how a session decodes, once its first frame has verified the path.
    pub fn note(&mut self, path: &Path) {
        if let Some(c) = self.open.iter().find(|c| c.path == path) {
            let d = c.describe();
            if !self.used.contains(&d) {
                self.used.push(d);
            }
        }
    }
}
