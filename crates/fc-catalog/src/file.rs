//! What the catalog records about a file on disk: its size and modified time (the cache
//! key), its [`SourceIdentity`] (for checking and relinking) and the probe result.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fc_core::Time;
use fc_media::{SourceDescription, StreamDescription, VideoStreamInfo};
use serde::{Deserialize, Serialize};

use crate::identity::SourceIdentity;
use crate::pairing::FrameSpan;

/// A file time as seconds and nanoseconds since the Unix epoch (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FileTime {
    pub secs: i64,
    pub nanos: u32,
}

impl FileTime {
    pub fn from_system(t: SystemTime) -> FileTime {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => FileTime {
                secs: d.as_secs() as i64,
                nanos: d.subsec_nanos(),
            },
            Err(before) => {
                let d = before.duration();
                let (secs, nanos) = (d.as_secs() as i64, d.subsec_nanos());
                if nanos == 0 {
                    FileTime { secs: -secs, nanos }
                } else {
                    FileTime {
                        secs: -secs - 1,
                        nanos: 1_000_000_000 - nanos,
                    }
                }
            }
        }
    }
}

impl From<FileTime> for SystemTime {
    fn from(t: FileTime) -> SystemTime {
        let secs = Duration::from_secs(t.secs.unsigned_abs());
        let start = if t.secs < 0 {
            UNIX_EPOCH.checked_sub(secs)
        } else {
            UNIX_EPOCH.checked_add(secs)
        };
        let time = start.and_then(|s| s.checked_add(Duration::from_nanos(t.nanos.into())));
        // Only a damaged cache holds a time the system has no word for.
        time.unwrap_or(UNIX_EPOCH)
    }
}

/// Size and modified time: if either changes, cached results for the file are stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub modified: Option<FileTime>,
}

impl FileStamp {
    pub fn from_metadata(meta: &std::fs::Metadata) -> FileStamp {
        FileStamp {
            size: meta.len(),
            modified: meta.modified().ok().map(FileTime::from_system),
        }
    }

    pub fn read(path: &Path) -> std::io::Result<FileStamp> {
        let meta = std::fs::metadata(path)?;
        Ok(FileStamp::from_metadata(&meta))
    }
}

/// One probed file: the provider's description plus what the catalog measured itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceFile {
    /// The provider's probe. `description.path` is the file's absolute path.
    pub description: SourceDescription,
    pub stamp: FileStamp,
    /// Taken for originals, so they can be checked when a project reopens and found again
    /// when they move. `None` for proxies, and for a file whose content could not be read.
    #[serde(default)]
    pub identity: Option<SourceIdentity>,
    /// Decoded first and last video frame times, once measured.
    pub frame_span: Option<FrameSpan>,
}

impl SourceFile {
    pub fn path(&self) -> &Path {
        &self.description.path
    }

    pub fn identity(&self) -> Option<&SourceIdentity> {
        self.identity.as_ref()
    }

    /// The file name, lossily converted for display and matching.
    pub fn file_name(&self) -> String {
        file_name_of(self.path())
    }

    /// The first video stream.
    pub fn video(&self) -> Option<(&StreamDescription, &VideoStreamInfo)> {
        self.description.video()
    }

    /// How long clips of this file may be, from source time zero (the video stream's first
    /// presentation time).
    ///
    /// The video stream's declared duration, else the container's. When the catalog has
    /// measured where the video's pictures are ([`SourceFile::frame_span`]) and the declared
    /// length disagrees with them by more than a frame (a container duration that includes a
    /// longer audio tail, common in Matroska, whose video streams declare no duration of
    /// their own), the pictures bound it instead: the last one's time plus a frame at the
    /// stream's average rate, so a clip never runs past the last picture.
    ///
    /// A file that was cut off is as long as what is left of it.
    pub fn duration(&self) -> Option<Time> {
        let declared = self.declared_duration();
        let length = match (declared, self.picture_duration()) {
            (Some(d), Some((pictures, frame)))
                if d >= pictures - frame && d <= pictures + frame =>
            {
                Some(d)
            }
            (_, Some((pictures, _))) => Some(pictures),
            (_, None) => declared,
        };
        match self.kept() {
            Some(kept) => Some(length.map_or(kept, |l| l.min(kept))),
            None => length,
        }
    }

    /// How long the file says it is.
    pub fn declared_duration(&self) -> Option<Time> {
        self.video()
            .and_then(|(s, _)| s.duration)
            .or(self.description.duration)
    }

    /// How much of the file is there, from source time zero, if it was cut off: up to where
    /// its picture ends or, without one, its sound. Sound may still be missing before.
    pub fn kept(&self) -> Option<Time> {
        let picture = self.video().map(|(s, _)| s);
        let main = picture.or_else(|| self.description.audio().map(|(s, _)| s))?;
        Some((main.cut_off? - main.start.unwrap_or_default()).max(Time::ZERO))
    }

    /// From source time zero to the end of the last picture, by the measured span, and the
    /// frame length used for the last picture.
    fn picture_duration(&self) -> Option<(Time, Time)> {
        let span = self.frame_span?;
        let (stream, video) = self.video()?;
        let frame = video.average_rate.or(video.nominal_rate)?.frame_duration();
        let end = span.last + frame - stream.start.unwrap_or(Time::ZERO);
        (end > Time::ZERO).then_some((end, frame))
    }
}

pub(crate) fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The absolute form of `path`, without resolving links.
pub(crate) fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use fc_core::{FrameRate, Rational};

    use crate::test_support::video_desc;

    fn secs(num: i64, den: i64) -> Time {
        Time::from_seconds(Rational::new(num, den))
    }

    /// 48 pictures at 24 fps (two seconds), with `span` measured.
    fn file(span: Option<FrameSpan>) -> SourceFile {
        SourceFile {
            description: video_desc(64, 36, 48, FrameRate::FPS_24),
            stamp: FileStamp {
                size: 0,
                modified: None,
            },
            identity: None,
            frame_span: span,
        }
    }

    fn span(first: Time, last: Time) -> Option<FrameSpan> {
        Some(FrameSpan { first, last })
    }

    #[test]
    fn a_file_that_was_cut_off_is_as_long_as_what_is_left() {
        let two = secs(2, 1);
        let mut f = file(None);
        assert_eq!((f.duration(), f.kept()), (Some(two), None));
        f.description.streams[0].cut_off = Some(secs(5, 4));
        assert_eq!(f.kept(), Some(secs(5, 4)));
        assert_eq!(f.duration(), Some(secs(5, 4)));
        assert_eq!(f.declared_duration(), Some(two));
        // Its pictures were measured, whatever they said.
        f.frame_span = span(Time::ZERO, secs(47, 24));
        assert_eq!(f.duration(), Some(secs(5, 4)));
        // From the first picture on, which may not be at zero.
        f.description.streams[0].start = Some(secs(1, 4));
        assert_eq!(f.kept(), Some(secs(1, 1)));
        f.description.streams[0].cut_off = Some(Time::ZERO);
        assert_eq!(f.duration(), Some(Time::ZERO), "nothing is left");
    }

    #[test]
    fn clips_end_at_the_last_picture_when_the_container_runs_longer() {
        let last = secs(47, 24);
        // Like Matroska: the video declares no duration, the container's includes a longer
        // audio tail.
        let mut f = file(None);
        f.description.streams[0].duration = None;
        f.description.duration = Some(secs(5, 1));
        assert_eq!(
            f.duration(),
            Some(secs(5, 1)),
            "unmeasured: the container's"
        );
        f.frame_span = span(Time::ZERO, last);
        assert_eq!(
            f.duration(),
            Some(secs(2, 1)),
            "to the end of the last picture"
        );
        // A video stream declaring too much is bounded the same way.
        f.description.streams[0].duration = Some(secs(3, 1));
        assert_eq!(f.duration(), Some(secs(2, 1)));
        // Source time zero is the stream's first presentation time.
        let start = secs(1, 2);
        f.description.streams[0].start = Some(start);
        f.frame_span = span(start, start + last);
        assert_eq!(f.duration(), Some(secs(2, 1)));
        // Without a rate the last picture's length is unknown: the declared length stays.
        crate::test_support::info_mut(&mut f.description).average_rate = None;
        crate::test_support::info_mut(&mut f.description).nominal_rate = None;
        assert_eq!(f.duration(), Some(secs(3, 1)));
    }

    #[test]
    fn declared_durations_that_agree_with_the_pictures_stay() {
        let two = secs(2, 1);
        assert_eq!(file(None).duration(), Some(two));
        assert_eq!(file(span(Time::ZERO, secs(47, 24))).duration(), Some(two));
        // Within a frame either way (time bases and edit lists round them apart).
        for declared in [secs(47, 24), two - secs(1, 480), two + secs(1, 24)] {
            let mut f = file(span(Time::ZERO, secs(47, 24)));
            f.description.streams[0].duration = Some(declared);
            assert_eq!(f.duration(), Some(declared));
        }
        // No video: the container's.
        let mut f = file(span(Time::ZERO, secs(47, 24)));
        f.description.streams.clear();
        assert_eq!(f.duration(), Some(two));
    }

    #[test]
    fn file_time_handles_times_before_the_epoch() {
        let t = UNIX_EPOCH + Duration::new(1_781_000_000, 700);
        assert_eq!(
            FileTime::from_system(t),
            FileTime {
                secs: 1_781_000_000,
                nanos: 700
            }
        );
        let before = UNIX_EPOCH - Duration::new(2, 250_000_000);
        assert_eq!(
            FileTime::from_system(before),
            FileTime {
                secs: -3,
                nanos: 750_000_000
            }
        );
        for time in [t, before] {
            assert_eq!(SystemTime::from(FileTime::from_system(time)), time);
        }
    }
}
