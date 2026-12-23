//! What the catalog records about a file on disk: its size and modified time (the cache
//! key), its [`SourceIdentity`] (for checking and relinking) and the probe result.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fc_core::{FrameRate, Rational, Time};
use fc_media::{SourceDescription, StreamDescription, StreamKind, StreamTimes, VideoStreamInfo};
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

    /// Only of files: opening what else can have a file's name may never return (a named pipe).
    pub fn read(path: &Path) -> std::io::Result<FileStamp> {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            let kind = std::io::ErrorKind::InvalidInput;
            return Err(std::io::Error::new(kind, "it is not a file"));
        }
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
    /// The first and last times of the pictures, or of the sound of a file without any, once
    /// measured.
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

    /// What clips of this file go by: its pictures, or its sound if it has none.
    pub(crate) fn main_stream(&self) -> Option<&StreamDescription> {
        let sound = || self.description.audio().map(|(s, _)| s);
        self.video().map(|(s, _)| s).or_else(sound)
    }

    /// How long clips of this file may be, from source time zero (the video stream's first
    /// presentation time).
    ///
    /// Up to the end of the last picture, once the catalog has measured where the video's
    /// pictures are ([`SourceFile::frame_span`]). What the file says of itself is only used
    /// until then and for files without pictures: a file cut without encoding holds pictures
    /// past the end it declares or stops before it, and a container's duration may include a
    /// longer sound track. Sound that comes without a length is as long as was measured.
    ///
    /// A file that was cut off is as long as what is left of it.
    pub fn duration(&self) -> Option<Time> {
        let length = (self.picture_duration())
            .or_else(|| self.declared_duration())
            .or_else(|| self.sound_duration());
        match self.kept() {
            Some(kept) => Some(length.map_or(kept, |l| l.min(kept))),
            None => length,
        }
    }

    /// Takes over where the pictures, or the sound of a file without any, were found to start
    /// and end. A file they end early in was cut off there, which the probe of some containers
    /// can't tell.
    pub(crate) fn measured(&mut self, times: StreamTimes) {
        self.frame_span = Some(times.into());
        let main = self.main_stream().map(|s| s.index);
        let is_main = |s: &&mut StreamDescription| Some(s.index) == main;
        if times.cut_off
            && let Some(stream) = self.description.streams.iter_mut().find(is_main)
        {
            let usual = match &stream.kind {
                StreamKind::Video(video) => video.average_rate.or(video.nominal_rate),
                _ => None,
            };
            let length = times.last_length(usual.map(FrameRate::frame_duration));
            let end = times.last + length.unwrap_or(Time::ZERO);
            stream.cut_off.get_or_insert(end);
        }
    }

    /// Leaves out the pictures or the sound that clips would go by, as nothing of it is there.
    /// False, and nothing changes, if the file has no other.
    pub(crate) fn leave_out_empty(&mut self) -> bool {
        let Some(main) = self.main_stream().map(|s| s.index) else {
            return false;
        };
        let mut rest = self.clone();
        for stream in &mut rest.description.streams {
            if stream.index == main {
                stream.kind = StreamKind::Data;
            }
        }
        let has_other = rest.main_stream().is_some();
        if has_other {
            *self = rest;
        }
        has_other
    }

    /// Whether what was measured ends a second or more before the file says that it does, as in
    /// one that was copied up to its first sound, or nothing could be measured.
    pub(crate) fn stops_early(&self) -> bool {
        let there = self.picture_duration().or_else(|| self.sound_duration());
        there.is_none_or(|there| {
            let said = self.description.duration;
            said.is_some_and(|said| said >= there + Time::from_secs_int(1))
        })
    }

    /// How long the file says it is.
    pub fn declared_duration(&self) -> Option<Time> {
        self.video()
            .and_then(|(s, _)| s.duration)
            .or(self.description.duration)
    }

    /// How much of the file is there, from source time zero, if it was cut off: up to where
    /// its picture or its sound ends, whichever comes first. Files store the two in turns, a
    /// second or so of each, so one of them ends earlier; a clip that went on would lose its
    /// sound, or freeze.
    pub fn kept(&self) -> Option<Time> {
        let end = self.description.complete_until()?;
        let main = self.main_stream()?;
        Some((end - main.start.unwrap_or_default()).max(Time::ZERO))
    }

    /// From source time zero to the end of a file's sound, by the measured span.
    fn sound_duration(&self) -> Option<Time> {
        let span = self.frame_span.filter(|_| self.video().is_none())?;
        let start = self.main_stream()?.start.unwrap_or(Time::ZERO);
        let end = span.last - start + span.last_duration.unwrap_or(Time::ZERO);
        (end > Time::ZERO).then_some(end)
    }

    /// From source time zero to the end of the last picture, by the measured span.
    fn picture_duration(&self) -> Option<Time> {
        let span = self.frame_span?;
        let (stream, video) = self.video()?;
        let rate = video.average_rate.or(video.nominal_rate);
        let usual = rate.map(FrameRate::frame_duration);
        let length = span.last_length(usual)?;
        let start = stream.start.unwrap_or(Time::ZERO);
        let last = span.last - start;
        let end = last + length;
        // The stream may end while the last picture is on screen, as a still cut short does,
        // but not before it could be seen.
        let usual = usual.map_or(length, |usual| usual.min(length));
        let end = match stream.duration {
            Some(declared) if StreamTimes::is_seen(declared - last, usual) => end.min(declared),
            _ => end,
        };
        let end = rate.and_then(|r| whole_frames(end, r)).unwrap_or(end);
        (end > Time::ZERO).then_some(end)
    }
}

/// The end of the frames of `rate` that `end` is a little short of: files round their
/// timestamps, so that a number of pictures can measure less than as many frames, and the
/// timeline, which counts whole ones, would leave out the last.
fn whole_frames(end: Time, rate: FrameRate) -> Option<Time> {
    let rate = ntsc(rate).unwrap_or(rate);
    let frames = end.seconds().checked_mul(rate.as_rational()).ok()?;
    let whole = Rational::from_int(frames.round());
    let short = whole.checked_sub(frames).ok()?;
    if !short.is_positive() || short > Rational::new(1, 4) {
        return None;
    }
    whole
        .checked_div(rate.as_rational())
        .ok()
        .map(Time::from_seconds)
}

/// The rate `rate` is a rounded form of, if it is one of a multiple of 1000/1001 frames per
/// second: Matroska's 59.94 is read as 19001/317, whose frames are a little shorter.
fn ntsc(rate: FrameRate) -> Option<FrameRate> {
    let step = Rational::new(1000, 1001);
    let steps = rate.as_rational().checked_div(step).ok()?;
    let whole = Rational::from_int(steps.round());
    let off = if whole > steps {
        whole - steps
    } else {
        steps - whole
    };
    (off <= Rational::new(1, 100_000))
        .then(|| FrameRate::try_from(whole * step).ok())
        .flatten()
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

    use fc_core::{Rounding, TimeBase};

    use crate::test_support::{video_desc, with_sound};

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
        Some(FrameSpan {
            first,
            last,
            last_duration: None,
        })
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
    fn a_file_that_was_cut_off_ends_with_its_picture_or_sound_whichever_is_first() {
        let mut f = file(span(Time::ZERO, secs(47, 24)));
        f.description = with_sound(f.description);
        f.description.streams[0].start = Some(secs(1, 4));
        f.description.streams[1].start = Some(secs(1, 4));
        let mut kept = |picture, sound| {
            f.description.streams[0].cut_off = picture;
            f.description.streams[1].cut_off = sound;
            f.kept()
        };
        assert_eq!(kept(Some(secs(5, 4)), Some(secs(3, 4))), Some(secs(1, 2)));
        assert_eq!(kept(Some(secs(3, 4)), Some(secs(5, 4))), Some(secs(1, 2)));
        assert_eq!(kept(None, Some(secs(3, 4))), Some(secs(1, 2)));
        // Without any sound, its pictures are all there is.
        assert_eq!(kept(Some(secs(5, 4)), Some(secs(1, 4))), Some(secs(1, 1)));
        assert_eq!(kept(None, Some(secs(1, 4))), None);
    }

    #[test]
    fn clips_end_with_the_last_picture_whatever_the_file_declares() {
        let last = secs(47, 24);
        let two = Some(secs(2, 1));
        // Like Matroska: the video declares no duration, the container's includes a longer
        // audio tail.
        let mut f = file(None);
        f.description.streams[0].duration = None;
        f.description.duration = Some(secs(5, 1));
        let declared = Some(secs(5, 1));
        assert_eq!(f.duration(), declared, "unmeasured: the container's");
        f.frame_span = span(Time::ZERO, last);
        assert_eq!(f.duration(), two, "to the end of the last picture");
        // A video stream declaring too much is bounded the same way, by however little; one
        // cut without encoding declares too little.
        for declared in [secs(3, 1), secs(49, 24), secs(481, 240), secs(45, 24)] {
            f.description.streams[0].duration = Some(declared);
            assert_eq!(f.duration(), two, "{declared} declared");
        }
        // Source time zero is the stream's first presentation time.
        let start = secs(1, 2);
        f.description.streams[0].start = Some(start);
        f.frame_span = span(start, start + last);
        assert_eq!(f.duration(), two);
        // Without a rate the last picture's length is unknown: the declared length stays.
        let info = crate::test_support::info_mut(&mut f.description);
        (info.average_rate, info.nominal_rate) = (None, None);
        assert_eq!(f.duration(), Some(secs(45, 24)));
        // No video: the container's.
        f.description.streams.clear();
        assert_eq!(f.duration(), declared);
    }

    #[test]
    fn the_last_picture_is_shown_as_long_as_the_file_says() {
        let last = secs(47, 24);
        let length = |shown: Time, declared: Time| {
            let mut f = file(span(Time::ZERO, last));
            f.frame_span.as_mut().unwrap().last_duration = Some(shown);
            f.description.streams[0].duration = Some(declared);
            f.duration().unwrap()
        };
        // A still at the end, all of it or up to where the stream ends.
        assert_eq!(length(secs(3, 1), last + secs(3, 1)), last + secs(3, 1));
        assert_eq!(length(secs(3, 1), secs(4, 1)), secs(4, 1));
        // Writers that don't know say next to nothing: it still gets its frame.
        assert_eq!(length(secs(1, 90_000), last + secs(1, 90_000)), secs(2, 1));
        assert_eq!(length(Time::ZERO, last), secs(2, 1));
    }

    #[test]
    fn a_file_whose_pictures_end_early_was_cut_off_there() {
        // It says two seconds.
        let mut f = file(None);
        assert_eq!(f.duration(), Some(secs(2, 1)));
        let mut times = StreamTimes {
            first: Time::ZERO,
            last: secs(23, 24),
            last_duration: None,
            cut_off: true,
        };
        f.measured(times);
        assert_eq!(f.description.cut_off(), Some(secs(1, 1)));
        assert_eq!(
            (f.kept(), f.duration()),
            (Some(secs(1, 1)), Some(secs(1, 1)))
        );
        // What the probe found counts.
        f.description.streams[0].cut_off = Some(secs(1, 2));
        f.measured(times);
        assert_eq!(f.kept(), Some(secs(1, 2)));
        let mut whole = file(None);
        times.cut_off = false;
        whole.measured(times);
        assert_eq!(whole.description.cut_off(), None);
    }

    #[test]
    fn a_slide_show_ends_with_its_last_slide() {
        // Three pictures in ten seconds, the last for one frame of 25 fps, as writers of slide
        // shows and screen recordings leave them.
        let (last, shown) = (secs(10, 1), secs(1, 25));
        let mut f = file(span(Time::ZERO, last));
        f.frame_span.as_mut().unwrap().last_duration = Some(shown);
        f.description.streams[0].duration = Some(last + shown);
        crate::test_support::info_mut(&mut f.description).average_rate =
            Some(FrameRate::new(75, 251));
        assert_eq!(f.duration(), Some(last + shown));
        // MOV files say how long the next picture in decoding order took to come.
        f.frame_span.as_mut().unwrap().last_duration = Some(secs(5, 1));
        assert_eq!(f.duration(), Some(last + shown));
    }

    #[test]
    fn rounded_timestamps_cost_no_frame() {
        // Milliseconds, as in Matroska.
        for (rate, pictures) in [(30, 1), (30, 2), (30, 61), (60, 7), (120, 11)] {
            let rate = FrameRate::new(rate, 1);
            let ms = TimeBase::new(1, 1000);
            let round = |t: Time| Time::from_ticks(t.to_ticks(ms, Rounding::Nearest), ms);
            let mut f = file(span(Time::ZERO, round(rate.time_of_frame(pictures - 1))));
            f.frame_span.as_mut().unwrap().last_duration = Some(round(rate.frame_duration()));
            f.description.streams[0].duration = None;
            crate::test_support::info_mut(&mut f.description).average_rate = Some(rate);
            let frames = rate.frame_at(f.duration().unwrap(), Rounding::Down);
            assert_eq!(frames, pictures, "{rate:?}");
        }
        // Its rate is rounded, too.
        let ntsc = FrameRate::new(60_000, 1001);
        let mut f = file(span(Time::ZERO, secs(767, 1000)));
        f.frame_span.as_mut().unwrap().last_duration = Some(secs(17, 1000));
        f.description.streams[0].duration = None;
        crate::test_support::info_mut(&mut f.description).average_rate =
            Some(FrameRate::new(19_001, 317));
        assert_eq!(f.duration(), Some(ntsc.time_of_frame(47)));
        // Too far off to be rounding: variable rates end anywhere.
        let mut f = file(span(Time::ZERO, secs(377, 200)));
        f.description.streams[0].duration = None;
        assert_eq!(f.duration(), Some(secs(377, 200) + secs(1, 24)));
        // A damaged file can say anything.
        let far = secs(i64::MAX / 4, 1);
        f.frame_span = span(Time::ZERO, far);
        assert!(f.duration() >= Some(far));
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
