//! When a picture is due in a file whose timestamps can't say exactly.
//!
//! A file counts time in ticks. Matroska's are milliseconds, MPEG transport streams' and many
//! MP4s' 1/90000 s, and at 24000/1001 frames per second a picture is due every 41.708 of the
//! former: its timestamp is rounded, up to a tick early or late. Asked for the last picture
//! stamped at or before each frame's time, such a file repeats a picture whenever the next one
//! was rounded up, and then skips that one.
//!
//! [`RoundedTimes`] knows when the pictures were due before rounding. A time that close to one
//! asks for the picture due then, whichever way its timestamp went. All in exact time: no
//! other time changes, and streams whose timestamps are right, or that follow no constant rate,
//! have no `RoundedTimes`.

use fc_core::{FrameRate, Rational, RationalError, Time, TimeBase};
use fc_media::{StreamDescription, StreamKind};

/// Pictures must be at least this many units apart, so that times within a unit of one can't
/// reach the next.
const MIN_UNITS: Rational = Rational::from_int(4);

/// How close the average rate must be to the nominal one for a stream of unknown length to
/// count as constant: less than one part in this many apart. (24 and 24000/1001 are exactly
/// that far apart.)
const CONSTANT: Rational = Rational::from_int(1000);

/// When the pictures of a constant-rate stream are due, for a stream whose timestamps are
/// rounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundedTimes {
    /// What timestamps are rounded to.
    unit: Time,
    rate: FrameRate,
    /// Timestamp of the first picture (rounded too).
    first: Time,
}

impl RoundedTimes {
    /// For the video stream `stream` describes: `None` when its ticks hold its frame rate
    /// exactly, when it doesn't keep a constant rate, and when its rate is unknown.
    pub fn of(stream: &StreamDescription) -> Option<RoundedTimes> {
        let StreamKind::Video(video) = &stream.kind else {
            return None;
        };
        let rate = video.nominal_rate?;
        let tick = Time::from_seconds(stream.time_base.as_rational());
        let exact = per(rate, tick)?.den() == 1;
        if exact || !is_constant(rate, video.average_rate?, stream.frame_count) {
            return None;
        }
        // A file remade from one that counts milliseconds, without encoding it again, keeps
        // them in its own finer ticks (an MP4 made from a Matroska recording: 1/16000 s).
        let ms = Time::from_ticks(1, TimeBase::new(1, 1000));
        let ticks = ms.seconds().checked_div(tick.seconds()).ok()?;
        let units = [(ticks.den() == 1).then_some(ms), Some(tick)];
        let unit = units
            .into_iter()
            .flatten()
            .find(|unit| per(rate, *unit).is_some_and(|n| n >= MIN_UNITS))?;
        Some(RoundedTimes {
            unit,
            rate,
            first: stream.start.unwrap_or(Time::ZERO),
        })
    }

    /// The time to ask for the picture a clip playing at `speed` shows at media time `t`: `t`,
    /// or when a picture is due within a unit of `t`, the latest its timestamp can be. A first
    /// timestamp and a picture's are each rounded by up to half a unit (or both down by less
    /// than one), so they are never more than a unit out of step.
    ///
    /// Only in real time does a clip step from picture to picture. At another speed it samples
    /// the file, and gets the timestamps as they are.
    pub fn time_for(&self, t: Time, speed: Rational) -> Time {
        if speed != Rational::ONE {
            return t;
        }
        // Only times far beyond any file can't be represented; they are asked for as they are.
        self.latest_stamp(t).map_or(t, |stamp| t.max(stamp))
    }

    /// The latest timestamp of the last picture due by a unit after `t`.
    fn latest_stamp(&self, t: Time) -> Result<Time, RationalError> {
        let since = t.checked_add(self.unit)?.checked_sub(self.first)?;
        let index = since.checked_scale(self.rate.as_rational())?.seconds();
        let index = Rational::from_int(index.floor());
        let due = self.rate.frame_duration().checked_scale(index)?;
        self.first.checked_add(due)?.checked_add(self.unit)
    }
}

/// How many `unit`s apart pictures at `rate` are.
fn per(rate: FrameRate, unit: Time) -> Option<Rational> {
    let period = rate.frame_duration().seconds();
    period.checked_div(unit.seconds()).ok()
}

/// Whether `frames` pictures at `average` keep the constant rate `nominal`: they last as long,
/// to within two pictures. (The average comes from the stream's length, which may leave out the
/// last picture's and is rounded itself.)
fn is_constant(nominal: FrameRate, average: FrameRate, frames: Option<u64>) -> bool {
    let (nominal, average) = (nominal.as_rational(), average.as_rational());
    let check = || {
        let apart = average.checked_sub(nominal).ok()?.abs();
        if apart.checked_mul(CONSTANT).ok()? < nominal {
            return Some(true);
        }
        let frames = Rational::from_int(i64::try_from(frames?).ok()?);
        let pictures = apart.checked_mul(frames).ok()?.checked_div(average).ok()?;
        Some(pictures < Rational::from_int(2))
    };
    check().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use fc_core::Rounding;
    use fc_media::SourceDescription;

    use super::*;
    use crate::test_support::{video_desc, video_info_mut};

    const FILM: FrameRate = FrameRate::FPS_24;

    fn ntsc_film() -> FrameRate {
        FrameRate::new(24000, 1001)
    }

    fn ntsc_60() -> FrameRate {
        FrameRate::new(60000, 1001)
    }

    fn described(rate: FrameRate, tick: i64) -> SourceDescription {
        let mut d = video_desc(1920, 1080, Some(1000), rate);
        d.streams[0].time_base = TimeBase::new(1, tick);
        d
    }

    fn of(d: &SourceDescription) -> Option<RoundedTimes> {
        RoundedTimes::of(&d.streams[0])
    }

    #[test]
    fn only_constant_rates_that_ticks_cannot_hold_are_rounded() {
        for (rate, tick) in [
            (ntsc_film(), 1000),
            (FILM, 1000),
            (ntsc_film(), 90_000),
            (ntsc_60(), 90_000),
            (FrameRate::new(120_000, 1001), 1000),
        ] {
            assert!(of(&described(rate, tick)).is_some(), "{rate:?} in 1/{tick}");
        }
        for (rate, tick) in [
            (ntsc_film(), 24_000),
            (FILM, 24),
            (FILM, 12_288),
            (FrameRate::FPS_25, 1000),
            (FrameRate::FPS_30, 600),
            (FrameRate::FPS_30, 90_000),
            (FrameRate::new(30_000, 1001), 90_000),
            // Too coarse to tell pictures apart.
            (FILM, 90),
            (FrameRate::new(1001, 1), 1000),
        ] {
            assert_eq!(of(&described(rate, tick)), None, "{rate:?} in 1/{tick}");
        }
    }

    #[test]
    fn a_variable_or_unknown_rate_is_never_rounded() {
        let with = |nominal, average, frames| {
            let mut d = described(ntsc_film(), 1000);
            d.streams[0].frame_count = frames;
            let video = video_info_mut(&mut d);
            (video.nominal_rate, video.average_rate) = (nominal, average);
            of(&d)
        };
        let film = Some(ntsc_film());
        for frames in [None, Some(240), Some(100_000)] {
            assert!(with(film, film, frames).is_some());
            // Frames over a duration in milliseconds.
            assert!(with(film, Some(FrameRate::new(240_000, 10_010)), frames).is_some());
            // Phones and screen recorders.
            assert!(with(film, Some(FrameRate::new(235, 10)), frames).is_none());
            assert!(with(film, None, frames).is_none());
            assert!(with(None, film, frames).is_none());
        }
        // The duration leaves out the last picture's: what FFmpeg reports for such an MP4.
        let short = Some(FrameRate::new(15_000, 623));
        assert!(with(film, short, Some(240)).is_some());
        assert!(with(film, short, None).is_none());
        assert!(with(film, short, Some(2400)).is_none());
        assert!(with(film, Some(FILM), None).is_none());
    }

    /// A remade file keeps the milliseconds its timestamps were rounded to.
    #[test]
    fn milliseconds_in_finer_ticks_are_allowed_for() {
        let unit = |rate, tick| of(&described(rate, tick)).unwrap().unit;
        let ms = Time::from_ticks(1, TimeBase::new(1, 1000));
        assert_eq!(unit(ntsc_film(), 1000), ms);
        assert_eq!(unit(ntsc_film(), 16_000), ms);
        assert_eq!(unit(FrameRate::FPS_60, 16_000), ms);
        assert_eq!(unit(ntsc_60(), 90_000), ms);
        // No whole number of ticks, or pictures too close together.
        let tick = |n| Time::from_ticks(1, TimeBase::new(1, n));
        assert_eq!(unit(FILM, 12_800), tick(12_800));
        assert_eq!(unit(FrameRate::new(480_000, 1001), 90_000), tick(90_000));
    }

    #[test]
    fn times_away_from_a_picture_stay_as_they_are() {
        let ms = |n: i64| Time::from_ticks(n, TimeBase::new(1, 1000));
        let times = of(&described(ntsc_film(), 1000)).unwrap();
        for k in [0, 1, 7, 100, 86_400 * 24] {
            let due = ntsc_film().time_of_frame(k);
            let late = due + ms(1);
            for near in [
                due - ms(1),
                due,
                late - Time::from_ticks(1, TimeBase::new(1, 9000)),
            ] {
                assert_eq!(times.time_for(near, Rational::ONE), late, "picture {k}");
                assert_eq!(times.time_for(near, Rational::new(1, 2)), near);
            }
            for far in [late, due + ms(20), due + ms(40)] {
                assert_eq!(times.time_for(far, Rational::ONE), far, "picture {k}");
            }
        }
    }

    #[test]
    fn times_beyond_any_file_are_asked_for_as_they_are() {
        let times = of(&described(ntsc_60(), 90_000)).unwrap();
        for t in [i64::MAX, i64::MAX - 1, i64::MIN + 1] {
            let t = Time::from_seconds(Rational::from_int(t));
            assert_eq!(times.time_for(t, Rational::ONE), t);
        }
    }

    /// Whichever way timestamps are rounded, wherever the stream starts: each picture's frame
    /// asks for that picture.
    #[test]
    fn every_picture_is_found_at_its_time() {
        // Rounded to the file's ticks, or to milliseconds before.
        for (rate, tick, rounded_to) in [
            (ntsc_film(), 1000, 1000),
            (FILM, 1000, 1000),
            (ntsc_60(), 90_000, 90_000),
            (ntsc_60(), 90_000, 1000),
            (FrameRate::FPS_60, 16_000, 1000),
            (FILM, 12_800, 12_800),
        ] {
            let base = TimeBase::new(1, rounded_to);
            for rounding in [Rounding::Nearest, Rounding::Down] {
                // B-frames start a stream some pictures in.
                for start in [0, 1, 2, 5] {
                    let stamp = |n: i64| {
                        Time::from_ticks(
                            rate.time_of_frame(start + n).to_ticks(base, rounding),
                            base,
                        )
                    };
                    let mut d = described(rate, tick);
                    d.streams[0].start = Some(stamp(0));
                    let times = of(&d).unwrap();
                    for n in 0..3000 {
                        let asked = times.time_for(stamp(0) + rate.time_of_frame(n), Rational::ONE);
                        assert!(
                            stamp(n) <= asked && asked < stamp(n + 1),
                            "picture {n} of {rate:?} in 1/{tick} from {start}, {rounding:?}"
                        );
                        // The picture's own timestamp asks for it too.
                        let asked = times.time_for(stamp(n), Rational::ONE);
                        assert!(stamp(n) <= asked && asked < stamp(n + 1));
                    }
                }
            }
        }
    }
}
