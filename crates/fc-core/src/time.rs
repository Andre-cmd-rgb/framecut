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
use crate::rational::{self, RationalError};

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
    /// Rounds `num / den` (`den > 0`), computed without reducing, so only a result that does
    /// not fit in an `i64` can fail.
    #[track_caller]
    fn apply(self, num: i128, den: i128, what: &str) -> i64 {
        let value = match self {
            Rounding::Down => rational::floor_div(num, den),
            Rounding::Up => rational::ceil_div(num, den),
            Rounding::Nearest => rational::round_div(num, den),
        };
        i64::try_from(value).unwrap_or_else(|_| panic!("{what} does not fit in 64 bits"))
    }
}

/// `a * b` as a wide integer.
fn wide(a: i64, b: i64) -> i128 {
    i128::from(a) * i128::from(b)
}

/// An exact point in time or duration, in seconds. Its operators and [`Time::scale`] are exact
/// or, only for a fraction too fine for 64 bits, the nearest time that fits, as [`Rational`]'s;
/// the `checked_*` operations refuse those.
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

    /// `ticks` counted in `base`. Panics if the time is not representable; use
    /// [`Time::checked_from_ticks`] for timestamps read from files.
    #[track_caller]
    pub fn from_ticks(ticks: i64, base: TimeBase) -> Time {
        match Time::checked_from_ticks(ticks, base) {
            Ok(t) => t,
            Err(e) => panic!("{ticks} ticks of {} s: {e}", base.0),
        }
    }

    /// `ticks` counted in `base`, or an error if the time is not representable.
    pub fn checked_from_ticks(ticks: i64, base: TimeBase) -> Result<Time, RationalError> {
        let b = base.0;
        Rational::from_i128(wide(ticks, b.num()), b.den().into()).map(Time)
    }

    pub const fn seconds(self) -> Rational {
        self.0
    }

    pub fn as_secs_f64(self) -> f64 {
        self.0.to_f64()
    }

    /// This time expressed as integer ticks of `base`. Panics only if the tick count does not
    /// fit in an `i64`.
    #[track_caller]
    pub fn to_ticks(self, base: TimeBase, rounding: Rounding) -> i64 {
        let (t, b) = (self.0, base.0);
        rounding.apply(wide(t.num(), b.den()), wide(t.den(), b.num()), "tick count")
    }

    /// Scales a duration, for example by a clip speed. Panics only beyond the range of `i64`.
    #[track_caller]
    pub fn scale(self, factor: Rational) -> Time {
        Time(self.0 * factor)
    }

    /// `self * factor`, or an error if that does not fit exactly.
    pub fn checked_scale(self, factor: Rational) -> Result<Time, RationalError> {
        self.0.checked_mul(factor).map(Time)
    }

    /// `self + rhs`, or an error if that does not fit exactly.
    pub fn checked_add(self, rhs: Time) -> Result<Time, RationalError> {
        self.0.checked_add(rhs.0).map(Time)
    }

    /// `self - rhs`, or an error if that does not fit exactly.
    pub fn checked_sub(self, rhs: Time) -> Result<Time, RationalError> {
        self.0.checked_sub(rhs.0).map(Time)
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
    /// Panics unless `num / den` is positive.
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

    /// Panics unless `num / den` is positive.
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

    /// Start time of frame `index`. Panics only if that time is not representable, which
    /// takes an index far beyond any real timeline.
    #[track_caller]
    pub fn time_of_frame(self, index: i64) -> Time {
        let r = self.0;
        match Rational::from_i128(wide(index, r.den()), r.num().into()) {
            Ok(t) => Time(t),
            Err(e) => panic!("frame {index} at {r} fps: {e}"),
        }
    }

    /// Index of the frame at `time`. [`Rounding::Down`] gives the frame whose interval
    /// contains `time`. Panics only if the index does not fit in an `i64`.
    #[track_caller]
    pub fn frame_at(self, time: Time, rounding: Rounding) -> i64 {
        let (t, r) = (time.0, self.0);
        rounding.apply(
            wide(t.num(), r.num()),
            wide(t.den(), r.den()),
            "frame index",
        )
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

    #[test]
    fn rounding_does_not_overflow_on_wide_intermediates() {
        // Reduced, these ratios need more than 64 bits on both sides, but the rounded
        // results are small.
        let m = i64::MAX;
        let t = Time::from_seconds(Rational::new(m, m - 1));
        let base = TimeBase::try_from(Rational::new(m - 2, m - 3)).unwrap();
        assert_eq!(t.to_ticks(base, Rounding::Down), 0);
        assert_eq!(t.to_ticks(base, Rounding::Up), 1);
        assert_eq!(t.to_ticks(base, Rounding::Nearest), 1);
        let ntsc = FrameRate::new(24000, 1001);
        assert_eq!(ntsc.frame_at(t, Rounding::Down), 23);
        assert_eq!(ntsc.frame_at(t, Rounding::Nearest), 24);
        assert_eq!(ntsc.frame_at(-t, Rounding::Down), -24);
        // Results that cannot fit still panic, with a message.
        let huge = Time::from_secs_int(m / 2);
        assert!(std::panic::catch_unwind(|| ntsc.frame_at(huge, Rounding::Down)).is_err());
    }

    #[test]
    fn ticks_from_files_are_checked() {
        let tb = TimeBase::new(1, 480);
        // FFmpeg's "no timestamp" value is i64::MIN; it is still a representable time here.
        let min = Time::from_ticks(i64::MIN, tb);
        assert_eq!(min.seconds(), Rational::new(-(1 << 58), 15));
        assert_eq!(min.to_ticks(tb, Rounding::Down), i64::MIN);
        let ntsc = TimeBase::new(1001, 24000);
        assert_eq!(
            Time::checked_from_ticks(i64::MAX, ntsc),
            Err(RationalError::Overflow)
        );
        assert_eq!(
            Time::checked_from_ticks(48, ntsc),
            Ok(Time::from_seconds(Rational::new(1001, 500)))
        );
    }

    #[test]
    fn checked_time_arithmetic() {
        let big = Time::from_secs_int(i64::MAX);
        let one = Time::from_secs_int(1);
        assert_eq!(big.checked_add(one), Err(RationalError::Overflow));
        assert_eq!((-big).checked_sub(one), Err(RationalError::Overflow));
        assert_eq!(big.checked_sub(one), Ok(Time::from_secs_int(i64::MAX - 1)));
        assert_eq!(
            big.checked_scale(Rational::from_int(2)),
            Err(RationalError::Overflow)
        );
        assert_eq!(
            one.checked_scale(Rational::new(2, 5)),
            Ok(Time::from_seconds(Rational::new(2, 5)))
        );
        assert_eq!(
            FrameRate::FPS_24.time_of_frame(-48),
            Time::from_secs_int(-2)
        );
    }
}
