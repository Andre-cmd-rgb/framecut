//! Exact rational numbers for time arithmetic.
//!
//! Video timing mixes time bases such as 1/480, 1/48000 and 1001/60000. Floating point
//! drifts over long timelines, so all edit math uses exact fractions. Intermediate products
//! use `i128` and every result is reduced, so values stay small in practice.

use std::cmp::Ordering;
use std::fmt;
use std::ops::{Add, Div, Mul, Neg, Sub};

use serde::{Deserialize, Serialize};

/// A reduced fraction `num / den` with `den > 0`.
///
/// The numerator is never `i64::MIN`, so negation and `abs` never overflow.
///
/// Serialized as a two-element array `[num, den]`, which keeps saved projects readable.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "[i64; 2]", into = "[i64; 2]")]
pub struct Rational {
    num: i64,
    den: i64,
}

/// Error for fractions that cannot be represented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RationalError {
    ZeroDenominator,
    Overflow,
}

impl fmt::Display for RationalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RationalError::ZeroDenominator => f.write_str("denominator is zero"),
            RationalError::Overflow => f.write_str("rational value does not fit in 64 bits"),
        }
    }
}

impl std::error::Error for RationalError {}

const fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

impl Rational {
    pub const ZERO: Rational = Rational { num: 0, den: 1 };
    pub const ONE: Rational = Rational { num: 1, den: 1 };

    /// Builds a reduced fraction. Panics if `den` is zero or the reduced value overflows.
    /// Use [`Rational::try_new`] for untrusted input.
    #[track_caller]
    pub fn new(num: i64, den: i64) -> Rational {
        match Rational::try_new(num, den) {
            Ok(r) => r,
            Err(e) => panic!("invalid rational {num}/{den}: {e}"),
        }
    }

    pub fn try_new(num: i64, den: i64) -> Result<Rational, RationalError> {
        Rational::from_i128(num as i128, den as i128)
    }

    /// The integer `n`. Panics for `i64::MIN`, which has no positive counterpart.
    #[track_caller]
    pub const fn from_int(n: i64) -> Rational {
        assert!(n != i64::MIN, "i64::MIN is not a valid rational");
        Rational { num: n, den: 1 }
    }

    /// The reduced fraction `num / den`, from wide intermediate values.
    pub(crate) fn from_i128(num: i128, den: i128) -> Result<Rational, RationalError> {
        if den == 0 {
            return Err(RationalError::ZeroDenominator);
        }
        let (mut num, mut den) = (num, den);
        if den < 0 {
            num = -num;
            den = -den;
        }
        let g = gcd_u128(num.unsigned_abs(), den.unsigned_abs()).max(1) as i128;
        let (num, den) = (num / g, den / g);
        match (i64::try_from(num), i64::try_from(den)) {
            (Ok(num), Ok(den)) if num != i64::MIN => Ok(Rational { num, den }),
            _ => Err(RationalError::Overflow),
        }
    }

    pub const fn num(self) -> i64 {
        self.num
    }

    pub const fn den(self) -> i64 {
        self.den
    }

    pub const fn is_zero(self) -> bool {
        self.num == 0
    }

    pub const fn is_negative(self) -> bool {
        self.num < 0
    }

    pub const fn is_positive(self) -> bool {
        self.num > 0
    }

    pub fn abs(self) -> Rational {
        Rational {
            num: self.num.abs(),
            den: self.den,
        }
    }

    /// Reciprocal. Returns `None` for zero.
    pub fn recip(self) -> Option<Rational> {
        if self.num == 0 {
            None
        } else {
            Some(Rational::new(self.den, self.num))
        }
    }

    pub fn to_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    // The three roundings always fit in i64: with `den >= 1` the result is within one of a
    // value no larger in magnitude than `num`, and `num` is never `i64::MIN`.

    /// Largest integer `<= self`.
    pub fn floor(self) -> i64 {
        floor_div(self.num.into(), self.den.into()) as i64
    }

    /// Smallest integer `>= self`.
    pub fn ceil(self) -> i64 {
        ceil_div(self.num.into(), self.den.into()) as i64
    }

    /// Nearest integer, halves away from zero.
    pub fn round(self) -> i64 {
        round_div(self.num.into(), self.den.into()) as i64
    }

    pub fn checked_add(self, rhs: Rational) -> Result<Rational, RationalError> {
        Rational::from_i128(
            self.num as i128 * rhs.den as i128 + rhs.num as i128 * self.den as i128,
            self.den as i128 * rhs.den as i128,
        )
    }

    pub fn checked_sub(self, rhs: Rational) -> Result<Rational, RationalError> {
        Rational::from_i128(
            self.num as i128 * rhs.den as i128 - rhs.num as i128 * self.den as i128,
            self.den as i128 * rhs.den as i128,
        )
    }

    pub fn checked_mul(self, rhs: Rational) -> Result<Rational, RationalError> {
        Rational::from_i128(
            self.num as i128 * rhs.num as i128,
            self.den as i128 * rhs.den as i128,
        )
    }

    pub fn checked_div(self, rhs: Rational) -> Result<Rational, RationalError> {
        Rational::from_i128(
            self.num as i128 * rhs.den as i128,
            self.den as i128 * rhs.num as i128,
        )
    }

    pub fn min(self, other: Rational) -> Rational {
        if self <= other { self } else { other }
    }

    pub fn max(self, other: Rational) -> Rational {
        if self >= other { self } else { other }
    }
}

/// `num / den` rounded towards negative infinity. `den` must be positive.
pub(crate) fn floor_div(num: i128, den: i128) -> i128 {
    num.div_euclid(den)
}

/// `num / den` rounded towards positive infinity. `den` must be positive.
pub(crate) fn ceil_div(num: i128, den: i128) -> i128 {
    -((-num).div_euclid(den))
}

/// `num / den` rounded to the nearest integer, halves away from zero. `den` must be positive.
/// Compares the remainder with the rest of the divisor, so nothing is doubled and overflows.
pub(crate) fn round_div(num: i128, den: i128) -> i128 {
    let (q, r) = (num.div_euclid(den), num.rem_euclid(den));
    let up = match r.cmp(&(den - r)) {
        Ordering::Greater => true,
        Ordering::Equal => num >= 0,
        Ordering::Less => false,
    };
    q + i128::from(up)
}

impl Default for Rational {
    fn default() -> Self {
        Rational::ZERO
    }
}

impl From<i64> for Rational {
    fn from(n: i64) -> Self {
        Rational::from_int(n)
    }
}

impl TryFrom<[i64; 2]> for Rational {
    type Error = RationalError;
    fn try_from([num, den]: [i64; 2]) -> Result<Self, Self::Error> {
        Rational::try_new(num, den)
    }
}

impl From<Rational> for [i64; 2] {
    fn from(r: Rational) -> Self {
        [r.num, r.den]
    }
}

impl Ord for Rational {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.num as i128 * other.den as i128).cmp(&(other.num as i128 * self.den as i128))
    }
}

impl PartialOrd for Rational {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Neg for Rational {
    type Output = Rational;
    fn neg(self) -> Rational {
        Rational {
            num: -self.num,
            den: self.den,
        }
    }
}

macro_rules! impl_op {
    ($trait:ident, $method:ident, $checked:ident) => {
        impl $trait for Rational {
            type Output = Rational;
            #[track_caller]
            fn $method(self, rhs: Rational) -> Rational {
                match self.$checked(rhs) {
                    Ok(r) => r,
                    Err(e) => panic!(
                        "rational {} failed: {self} and {rhs}: {e}",
                        stringify!($method)
                    ),
                }
            }
        }
    };
}

impl_op!(Add, add, checked_add);
impl_op!(Sub, sub, checked_sub);
impl_op!(Mul, mul, checked_mul);
impl_op!(Div, div, checked_div);

impl fmt::Display for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.den == 1 {
            write!(f, "{}", self.num)
        } else {
            write!(f, "{}/{}", self.num, self.den)
        }
    }
}

impl fmt::Debug for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduces_and_normalizes_sign() {
        assert_eq!(Rational::new(2, 4), Rational::new(1, 2));
        assert_eq!(Rational::new(1, -2), Rational::new(-1, 2));
        assert_eq!(Rational::new(0, -5), Rational::ZERO);
        assert_eq!(Rational::new(-3, -6).den(), 2);
    }

    #[test]
    fn rejects_zero_denominator() {
        assert_eq!(Rational::try_new(1, 0), Err(RationalError::ZeroDenominator));
    }

    #[test]
    fn arithmetic_is_exact() {
        let ntsc = Rational::new(1001, 24000);
        let total = (0..24000).fold(Rational::ZERO, |acc, _| acc + ntsc);
        assert_eq!(total, Rational::from_int(1001));
        assert_eq!(
            Rational::new(1, 3) * Rational::new(3, 4),
            Rational::new(1, 4)
        );
        assert_eq!(
            Rational::new(1, 2) / Rational::new(1, 4),
            Rational::from_int(2)
        );
        assert_eq!(
            Rational::new(1, 2) - Rational::new(3, 4),
            Rational::new(-1, 4)
        );
    }

    #[test]
    fn ordering_across_denominators() {
        assert!(Rational::new(1001, 30000) > Rational::new(1, 30));
        assert!(Rational::new(-1, 3) < Rational::new(-1, 4));
        assert_eq!(
            Rational::new(2, 6).cmp(&Rational::new(1, 3)),
            Ordering::Equal
        );
    }

    #[test]
    fn floor_ceil_round() {
        let cases = [
            ((7, 2), 3, 4, 4),
            ((-7, 2), -4, -3, -4),
            ((5, 1), 5, 5, 5),
            ((1, 3), 0, 1, 0),
            ((-1, 3), -1, 0, 0),
            ((2, 3), 0, 1, 1),
        ];
        for ((n, d), floor, ceil, round) in cases {
            let r = Rational::new(n, d);
            assert_eq!(
                (r.floor(), r.ceil(), r.round()),
                (floor, ceil, round),
                "{r}"
            );
        }
    }

    #[test]
    fn overflow_is_reported() {
        let big = Rational::new(i64::MAX, 1);
        assert_eq!(
            big.checked_mul(Rational::from_int(2)),
            Err(RationalError::Overflow)
        );
    }

    #[test]
    fn i64_min_is_never_a_numerator() {
        // It has no positive counterpart, so negation and `abs` would overflow.
        assert_eq!(Rational::try_new(i64::MIN, 1), Err(RationalError::Overflow));
        assert_eq!(
            Rational::try_new(i64::MIN, 2),
            Ok(Rational::new(-(1 << 62), 1))
        );
        assert!(serde_json::from_str::<Rational>("[-9223372036854775808,1]").is_err());
        let low = Rational::new(i64::MIN + 1, 1);
        assert_eq!(low.checked_sub(Rational::ONE), Err(RationalError::Overflow));
        assert_eq!(-low, Rational::new(i64::MAX, 1));
        assert_eq!(low.abs(), Rational::new(i64::MAX, 1));
        // Subtraction does not negate first.
        assert_eq!(
            Rational::new(-1, 1).checked_sub(low),
            Ok(Rational::new(i64::MAX - 1, 1))
        );
        let min = std::hint::black_box(i64::MIN);
        assert!(std::panic::catch_unwind(|| Rational::from_int(min)).is_err());
    }

    #[test]
    fn rounding_extremes_do_not_overflow() {
        let max = Rational::new(i64::MAX, 1);
        assert_eq!(
            (max.floor(), max.ceil(), max.round()),
            (i64::MAX, i64::MAX, i64::MAX)
        );
        let min = -max;
        assert_eq!(
            (min.floor(), min.ceil(), min.round()),
            (-i64::MAX, -i64::MAX, -i64::MAX)
        );
        // i64::MAX / 2 is 2^62 - 1/2: exactly a half.
        let half = Rational::new(i64::MAX, 2);
        assert_eq!(
            (half.floor(), half.ceil(), half.round()),
            ((1 << 62) - 1, 1 << 62, 1 << 62)
        );
        assert_eq!((-half).round(), -(1 << 62));
        let tiny = Rational::new(1, i64::MAX);
        assert_eq!((tiny.floor(), tiny.ceil(), tiny.round()), (0, 1, 0));
        assert_eq!(
            ((-tiny).floor(), (-tiny).ceil(), (-tiny).round()),
            (-1, 0, 0)
        );
    }

    #[test]
    fn serializes_as_pair() {
        let r = Rational::new(24000, 1001);
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(json, "[24000,1001]");
        assert_eq!(serde_json::from_str::<Rational>(&json).unwrap(), r);
        assert!(serde_json::from_str::<Rational>("[1,0]").is_err());
    }
}
