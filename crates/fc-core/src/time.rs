//! Time, time bases and frame rates.
//!
//! [`Time`] is an exact number of seconds. Containers store timestamps as integer ticks in a
//! [`TimeBase`] (for example 1/480 s for the iPhone test clips, 1/48000 s for their audio).
//! A [`FrameRate`] maps between frame indices and times on a timeline.
//!
//! Source media is timed from presentation timestamps, never from frame counts times a
//! nominal rate: many camera files run slightly off their nominal rate.

use std::fmt;
use std::ops::{Add, AddAssign, Neg, Sub, SubAssign};

use serde::{Deserialize, Serialize};

use crate::Rational;

/// How to turn an exact value into an integer tick or frame index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    /// Towards negative infinity. Use to find the frame or tick that contains a time.
    Down,
    /// Towards positive infinity.
    Up,
    /// To the nearest integer, halves away from zero.
    Nearest,
}

impl Rounding {
    fn apply(self, value: Rational) -> i64 {
        match self {
            Rounding::Down => value.floor(),
            Rounding::Up => value.ceil(),
            Rounding::Nearest => value.round(),
        }
    }
}

/// An exact point in time or duration, in seconds.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Time(Rational);

impl Time {
    pub const ZERO: Time = Time(Rational::ZERO);

    pub const fn from_seconds(seconds: Rational) -> Time {
        Time(seconds)
    }

    pub fn from_secs_int(seconds: i64) -> Time {
        Time(Rational::from_int(seconds))
    }

    /// `ticks` counted in `base`.
    pub fn from_ticks(ticks: i64, base: TimeBase) -> Time {
        Time(Rational::from_int(ticks) * base.0)
    }

    pub const fn seconds(self) -> Rational {
        self.0
    }

    pub fn as_secs_f64(self) -> f64 {
        self.0.to_f64()
    }

    /// This time expressed as integer ticks of `base`.
    pub fn to_ticks(self, base: TimeBase, rounding: Rounding) -> i64 {
        rounding.apply(self.0 / base.0)
    }

    /// Scales a duration, for example by a clip speed.
    pub fn scale(self, factor: Rational) -> Time {
        Time(self.0 * factor)
    }

    pub fn is_negative(self) -> bool {
        self.0.is_negative()
    }

    pub fn min(self, other: Time) -> Time {
        Time(self.0.min(other.0))
    }

    pub fn max(self, other: Time) -> Time {
        Time(self.0.max(other.0))
    }
}

impl Add for Time {
    type Output = Time;
    fn add(self, rhs: Time) -> Time {
        Time(self.0 + rhs.0)
    }
}

impl AddAssign for Time {
    fn add_assign(&mut self, rhs: Time) {
        *self = *self + rhs;
    }
}

impl Sub for Time {
    type Output = Time;
    fn sub(self, rhs: Time) -> Time {
        Time(self.0 - rhs.0)
    }
}

impl SubAssign for Time {
    fn sub_assign(&mut self, rhs: Time) {
        *self = *self - rhs;
    }
}

impl Neg for Time {
    type Output = Time;
    fn neg(self) -> Time {
        Time(-self.0)
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.6}s", self.as_secs_f64())
    }
}

impl fmt::Debug for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Time({:?} = {:.6}s)", self.0, self.as_secs_f64())
    }
}

/// Seconds per tick, such as 1/480 or 1/48000. Always positive.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "Rational", into = "Rational")]
pub struct TimeBase(Rational);

impl TimeBase {
    /// Panics unless `num` and `den` are positive.
    #[track_caller]
    pub fn new(num: i64, den: i64) -> TimeBase {
        TimeBase::try_from(Rational::new(num, den)).expect("time base must be positive")
    }

    pub const fn as_rational(self) -> Rational {
        self.0
    }
}

impl TryFrom<Rational> for TimeBase {
    type Error = &'static str;
    fn try_from(r: Rational) -> Result<Self, Self::Error> {
        if r.is_positive() {
            Ok(TimeBase(r))
        } else {
            Err("time base must be positive")
        }
    }
}

impl From<TimeBase> for Rational {
    fn from(tb: TimeBase) -> Self {
        tb.0
    }
}

impl fmt::Debug for TimeBase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TimeBase({})", self.0)
    }
}

/// Frames per second, such as 24, 24000/1001 or 60. Always positive.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "Rational", into = "Rational")]
pub struct FrameRate(Rational);

impl FrameRate {
    pub const FPS_24: FrameRate = FrameRate(Rational::from_int(24));
    pub const FPS_25: FrameRate = FrameRate(Rational::from_int(25));
    pub const FPS_30: FrameRate = FrameRate(Rational::from_int(30));
    pub const FPS_60: FrameRate = FrameRate(Rational::from_int(60));

    /// Panics unless `num` and `den` are positive.
    #[track_caller]
    pub fn new(num: i64, den: i64) -> FrameRate {
        FrameRate::try_from(Rational::new(num, den)).expect("frame rate must be positive")
    }

    pub const fn as_rational(self) -> Rational {
        self.0
    }

    /// Duration of one frame.
    pub fn frame_duration(self) -> Time {
        Time(self.0.recip().expect("frame rate is positive"))
    }

    /// Start time of frame `index`.
    pub fn time_of_frame(self, index: i64) -> Time {
        Time(Rational::from_int(index) / self.0)
    }

    /// Index of the frame at `time`. [`Rounding::Down`] gives the frame whose interval
    /// contains `time`.
    pub fn frame_at(self, time: Time, rounding: Rounding) -> i64 {
        rounding.apply(time.0 * self.0)
    }

    /// The time base whose tick is one frame.
    pub fn as_time_base(self) -> TimeBase {
        TimeBase(self.0.recip().expect("frame rate is positive"))
    }

    pub fn as_f64(self) -> f64 {
        self.0.to_f64()
    }
}

impl TryFrom<Rational> for FrameRate {
    type Error = &'static str;
    fn try_from(r: Rational) -> Result<Self, Self::Error> {
        if r.is_positive() {
            Ok(FrameRate(r))
        } else {
            Err("frame rate must be positive")
        }
    }
}

impl From<FrameRate> for Rational {
    fn from(rate: FrameRate) -> Self {
        rate.0
    }
}

impl fmt::Debug for FrameRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FrameRate({} = {:.3} fps)", self.0, self.as_f64())
    }
}

impl fmt::Display for FrameRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.den() == 1 {
            write!(f, "{} fps", self.0.num())
        } else {
            write!(f, "{:.3} fps", self.as_f64())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_round_trip() {
        let video = TimeBase::new(1, 480);
        let audio = TimeBase::new(1, 48000);
        // Audio in the test clips starts at pts 800 in 1/48000.
        let audio_start = Time::from_ticks(800, audio);
        assert_eq!(audio_start, Time::from_seconds(Rational::new(1, 60)));
        assert_eq!(audio_start.to_ticks(video, Rounding::Down), 8);
        assert_eq!(
            Time::from_ticks(20, video).to_ticks(audio, Rounding::Nearest),
            2000
        );
    }

    #[test]
    fn frame_mapping_24_and_ntsc() {
        let r = FrameRate::FPS_24;
        assert_eq!(r.time_of_frame(24), Time::from_secs_int(1));
        assert_eq!(
            r.frame_at(Time::from_seconds(Rational::new(1, 25)), Rounding::Down),
            0
        );
        assert_eq!(
            r.frame_at(Time::from_seconds(Rational::new(1, 24)), Rounding::Down),
            1
        );

        let ntsc = FrameRate::new(24000, 1001);
        assert_eq!(ntsc.time_of_frame(24000), Time::from_secs_int(1001));
        // One hour in: exact, no drift.
        let hour = Time::from_secs_int(3600);
        let idx = ntsc.frame_at(hour, Rounding::Down);
        assert!(ntsc.time_of_frame(idx) <= hour && hour < ntsc.time_of_frame(idx + 1));
    }

    #[test]
    fn sixty_on_twenty_four() {
        // A 60 fps source on a 24 fps timeline at real speed: timeline frame n shows source
        // frame floor(n * 60 / 24).
        let timeline = FrameRate::FPS_24;
        let source = FrameRate::FPS_60;
        let picks: Vec<i64> = (0..5)
            .map(|n| source.frame_at(timeline.time_of_frame(n), Rounding::Down))
            .collect();
        assert_eq!(picks, vec![0, 2, 5, 7, 10]);
        // At 40% speed every source frame is shown exactly once.
        let slow = Rational::new(2, 5);
        let picks: Vec<i64> = (0..5)
            .map(|n| source.frame_at(timeline.time_of_frame(n).scale(slow), Rounding::Down))
            .collect();
        assert_eq!(picks, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn rejects_non_positive_rates() {
        assert!(FrameRate::try_from(Rational::ZERO).is_err());
        assert!(TimeBase::try_from(Rational::new(-1, 30)).is_err());
        assert!(serde_json::from_str::<FrameRate>("[0,1]").is_err());
        assert_eq!(
            serde_json::to_string(&FrameRate::new(30000, 1001)).unwrap(),
            "[30000,1001]"
        );
    }
}
