//! Decode sessions for export: one per source file, decoding forward, seeking only on jumps.

use std::path::{Path, PathBuf};

use fc_core::{Rational, Time};
use fc_media::{
    DecodePath, DecodePreferences, MediaError, ProviderRegistry, VideoFrame, VideoSession,
};

/// How far ahead a jump may be before seeking beats decoding through.
const MAX_DECODE_THROUGH: Rational = Rational::from_int(2);

/// How much longer than its own duration the time until the next picture may be before
/// pictures count as missing, in quarters: variable frame rates and timestamp rounding
/// stretch an interval a little, 3:2 pulldown by half (one picture of every two shown for
/// three fields, rounded either way in the stream's time base), a lost picture doubles it.
const MAX_STRETCH_QUARTERS: i64 = 7;

fn secs(t: Time) -> String {
    format!("{:.3} s", t.as_secs_f64())
}

/// Why a picture at `pts` showing for `len` (its duration), followed by one at `next` (`None`
/// at the end of the stream), doesn't belong at source time `t`, if it doesn't. Exporting it
/// there would hold a picture over time it doesn't cover: pictures are missing (damaged or
/// skipped by the decoder), or the source ends before the clip does, or starts after it.
/// Without a known `len` nothing can be told.
pub(crate) fn coverage_gap(
    pts: Time,
    len: Option<Time>,
    next: Option<Time>,
    t: Time,
) -> Option<String> {
    let len = len.filter(|l| *l > Time::ZERO)?;
    if t < pts {
        // Before the first picture, by more than a picture: the source starts later.
        return (pts - t > len).then(|| format!("the source's first picture is at {}", secs(pts)));
    }
    let end = pts + len;
    if t < end {
        return None;
    }
    match next {
        Some(next)
            if (next - pts).seconds() * Rational::from_int(4)
                <= len.seconds() * Rational::from_int(MAX_STRETCH_QUARTERS) =>
        {
            None
        }
        Some(next) => Some(format!(
            "the pictures between {} and {} are missing (damaged or unreadable)",
            secs(end),
            secs(next)
        )),
        // The last picture may stand for one more picture's time, as the first may before
        // the start: the stream duration that bounds a clip and the end of the last picture
        // are rounded apart (time bases, edit lists), so a clip's last frame can start just
        // past it. Longer is a frozen tail.
        None if t < end + len => None,
        None => Some(format!("the source's pictures end at {}", secs(end))),
    }
}

pub(crate) struct Cursor {
    pub path: PathBuf,
    session: Box<dyn VideoSession>,
    current: Option<VideoFrame>,
    next: Option<VideoFrame>,
    at_end: bool,
    last_use: u64,
    /// Time between the last two pictures passed, for a picture whose duration is unknown.
    last_interval: Option<Time>,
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
        self.last_interval = None;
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
            if let Some(cur) = &self.current {
                self.last_interval = Some(next.pts - cur.pts).filter(|i| *i > Time::ZERO);
            }
            self.current = self.next.take();
            self.next = self.pull()?;
        }
        Ok(self.current.clone())
    }

    /// Why the picture [`Cursor::frame_at`] just returned for `t` doesn't belong there, if it
    /// doesn't (see [`coverage_gap`]). Its duration comes from the stream, or else from the
    /// interval before it.
    pub fn gap_at(&self, t: Time) -> Option<String> {
        let cur = self.current.as_ref()?;
        let len = cur
            .duration
            .filter(|d| *d > Time::ZERO)
            .or(self.last_interval);
        coverage_gap(cur.pts, len, self.next.as_ref().map(|n| n.pts), t)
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
            last_interval: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Source time in 1/30 s frames.
    fn f(n: i64) -> Time {
        Time::from_seconds(Rational::new(n, 30))
    }

    #[test]
    fn a_picture_covers_its_own_interval_only() {
        let len = Some(f(1));
        // Inside the picture, and up to the next one when they follow each other.
        assert_eq!(coverage_gap(f(10), len, Some(f(11)), f(10)), None);
        assert_eq!(
            coverage_gap(
                f(10),
                len,
                Some(f(11)),
                f(11) - Time::from_seconds(Rational::new(1, 1000))
            ),
            None
        );
        // A small stretch (variable frame rate, rounding) is fine.
        let stretched = f(11) + Time::from_seconds(Rational::new(1, 120));
        assert_eq!(coverage_gap(f(10), len, Some(stretched), f(11)), None);

        // 3:2 pulldown: every other picture shown for half as long again, its time rounded
        // up in a 90 kHz time base (4505 ticks after a 3003-tick picture).
        let tick = |n: i64| Time::from_seconds(Rational::new(n, 90_000));
        assert_eq!(
            coverage_gap(tick(0), Some(tick(3003)), Some(tick(4505)), tick(4000)),
            None
        );
        // A lost picture: the one before it would be held in its place.
        let gap = coverage_gap(f(10), len, Some(f(12)), f(11)).unwrap();
        assert!(gap.contains("missing") && gap.contains("0.367 s"), "{gap}");
        // The source ends before the clip: the last picture would freeze. Up to one more
        // picture's time is rounding between the stream's duration and its last picture.
        assert_eq!(coverage_gap(f(10), len, None, f(10)), None);
        assert_eq!(coverage_gap(f(10), len, None, f(11)), None);
        let end = coverage_gap(f(10), len, None, f(12)).unwrap();
        assert!(end.contains("end at 0.367 s"), "{end}");
        // The source starts after the clip: more than a picture before the first one.
        assert_eq!(coverage_gap(f(10), len, Some(f(11)), f(9)), None);
        let start = coverage_gap(f(10), len, Some(f(11)), f(8)).unwrap();
        assert!(start.contains("first picture"), "{start}");

        // Without a duration nothing can be told.
        assert_eq!(coverage_gap(f(10), None, None, f(40)), None);
        assert_eq!(coverage_gap(f(10), Some(Time::ZERO), None, f(40)), None);
    }
}
