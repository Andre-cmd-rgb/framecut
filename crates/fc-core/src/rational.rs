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
/// The `checked_*` operations are exact or refuse. The operators `+ - * /` are exact wherever
/// the result fits in 64 bits, as every time of a real project does. A fraction too fine for
/// that (from times with huge, unrelated denominators, in a damaged file say) becomes the
/// nearest one that fits, at most 2^-37 off for results below 2^26. They panic only for a
/// result beyond the range of `i64` and for a division by zero.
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

/// [`gcd_u128`] for the values nearly all times have: one division, then shifts and
/// subtractions, where every step of Euclid's algorithm would divide.
const fn gcd_u64(a: u64, b: u64) -> u64 {
    if b == 0 {
        return a;
    }
    let (mut a, mut b) = (a % b, b);
    if a == 0 {
        return b;
    }
    let twos = (a | b).trailing_zeros();
    a >>= a.trailing_zeros();
    loop {
        b >>= b.trailing_zeros();
        if a > b {
            (a, b) = (b, a);
        }
        b -= a;
        if b == 0 {
            return a << twos;
        }
    }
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
        let negative = (num < 0) != (den < 0);
        let (num, den) = (num.unsigned_abs(), den.unsigned_abs());
        let (num, den) = match (u64::try_from(num), u64::try_from(den)) {
            (Ok(n), Ok(d)) => {
                let g = gcd_u64(n, d);
                (n / g, d / g)
            }
            _ => {
                let g = gcd_u128(num, den);
                match (u64::try_from(num / g), u64::try_from(den / g)) {
                    (Ok(n), Ok(d)) => (n, d),
                    _ => return Err(RationalError::Overflow),
                }
            }
        };
        // A numerator of `i64::MIN` is refused with the others: its magnitude doesn't fit.
        match (i64::try_from(num), i64::try_from(den)) {
            (Ok(n), Ok(den)) => Ok(Rational {
                num: if negative { -n } else { n },
                den,
            }),
            _ => Err(RationalError::Overflow),
        }
    }

    /// `num / den`, exactly or, if that is too fine for 64 bits, the nearest fraction with a
    /// power of two below the line and at most 62 bits above it.
    fn nearest(num: i128, den: i128) -> Result<Rational, RationalError> {
        match Rational::from_i128(num, den) {
            Err(RationalError::Overflow) => {}
            exact => return exact,
        }
        let (n, d) = (num.unsigned_abs(), den.unsigned_abs());
        let (mut value, mut rest) = (n / d, n % d);
        let bits = 62_u32.saturating_sub(u128::BITS - value.leading_zeros());
        // Long division, a bit at a time. The remainder is below `d`, itself at most 2^127, so
        // doubling it fits.
        for _ in 0..bits {
            rest *= 2;
            value = value * 2 + u128::from(rest >= d);
            rest %= d;
        }
        value += u128::from(rest >= d - rest);
        let value = i128::try_from(value).map_err(|_| RationalError::Overflow)?;
        let negative = (num < 0) != (den < 0);
        Rational::from_i128(if negative { -value } else { value }, 1 << bits)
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
        let (num, den) = self.sum(rhs);
        Rational::from_i128(num, den)
    }

    pub fn checked_sub(self, rhs: Rational) -> Result<Rational, RationalError> {
        self.checked_add(-rhs)
    }

    pub fn checked_mul(self, rhs: Rational) -> Result<Rational, RationalError> {
        let (num, den) = self.product(rhs);
        Rational::from_i128(num, den)
    }

    pub fn checked_div(self, rhs: Rational) -> Result<Rational, RationalError> {
        let (num, den) = self.quotient(rhs);
        Rational::from_i128(num, den)
    }

    // Results before reducing. They always fit: the product of two parts is below 2^126.

    fn sum(self, rhs: Rational) -> (i128, i128) {
        if self.den == rhs.den {
            return (self.num as i128 + rhs.num as i128, self.den as i128);
        }
        (
            self.num as i128 * rhs.den as i128 + rhs.num as i128 * self.den as i128,
            self.den as i128 * rhs.den as i128,
        )
    }

    fn product(self, rhs: Rational) -> (i128, i128) {
        (
            self.num as i128 * rhs.num as i128,
            self.den as i128 * rhs.den as i128,
        )
    }

    fn quotient(self, rhs: Rational) -> (i128, i128) {
        (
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
    div_rem(num, den).0
}

/// The quotient rounded towards negative infinity and the remainder, which is not negative.
/// Values that fit 64 bits, as nearly all do, take the processor's own division. `den` must be
/// positive.
fn div_rem(num: i128, den: i128) -> (i128, i128) {
    match (i64::try_from(num), i64::try_from(den)) {
        (Ok(n), Ok(d)) => (n.div_euclid(d).into(), n.rem_euclid(d).into()),
        _ => (num.div_euclid(den), num.rem_euclid(den)),
    }
}

/// `num / den` rounded towards positive infinity. `den` must be positive.
pub(crate) fn ceil_div(num: i128, den: i128) -> i128 {
    -floor_div(-num, den)
}

/// `num / den` rounded to the nearest integer, halves away from zero. `den` must be positive.
/// Compares the remainder with the rest of the divisor, so nothing is doubled and overflows.
pub(crate) fn round_div(num: i128, den: i128) -> i128 {
    let (q, r) = div_rem(num, den);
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
        if self.den == other.den {
            return self.num.cmp(&other.num);
        }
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
    ($trait:ident, $method:ident, $parts:expr) => {
        impl $trait for Rational {
            type Output = Rational;
            #[track_caller]
            fn $method(self, rhs: Rational) -> Rational {
                let (num, den) = $parts(self, rhs);
                match Rational::nearest(num, den) {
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

impl_op!(Add, add, Rational::sum);
impl_op!(Sub, sub, |a: Rational, b: Rational| a.sum(-b));
impl_op!(Mul, mul, Rational::product);
impl_op!(Div, div, Rational::quotient);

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

    /// The operators give the nearest fraction that fits where the exact one is too fine, and
    /// panic only beyond the range of `i64`.
    #[test]
    fn operators_round_fractions_too_fine_for_64_bits() {
        let (a, b) = (Rational::new(1, i64::MAX), Rational::new(1, i64::MAX - 1));
        assert_eq!(a.checked_add(b), Err(RationalError::Overflow));
        // Twice a step of 2^-63 is one of 2^-62.
        assert_eq!(a + b, Rational::new(1, 1 << 62));
        assert_eq!(a - b, Rational::ZERO);
        // Two hours and a bit, over unrelated denominators.
        let x = Rational::new(7200 * 1_000_000_007 + 1, 1_000_000_007);
        let y = Rational::new(1, 998_244_353 * 3);
        assert!(x.checked_add(y).is_err());
        assert!(x + y > x && x - y < x);
        assert!((x + y - x - y).abs() <= Rational::new(1, 1 << 47));
        assert_eq!(-x - y, -(x + y));

        let big = Rational::from_int(i64::MAX);
        assert_eq!(big - a, big);
        for beyond in [
            || Rational::from_int(i64::MAX) + Rational::ONE,
            || Rational::from_int(i64::MAX) * Rational::new(3, 2),
            || Rational::ONE / Rational::ZERO,
        ] {
            assert!(std::panic::catch_unwind(beyond).is_err());
        }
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
        assert_eq!(
            Rational::new(-1, 1).checked_sub(low),
            Ok(Rational::new(i64::MAX - 1, 1))
        );
        let min = std::hint::black_box(i64::MIN);
        assert!(std::panic::catch_unwind(|| Rational::from_int(min)).is_err());
    }

    /// The quick paths (64-bit values, equal denominators) give what plain 128-bit arithmetic
    /// gives, on small times, ones at the edges of 64 bits and everything between.
    #[test]
    fn quick_paths_agree_with_wide_arithmetic() {
        // What `from_i128` is: Euclid's algorithm on 128 bits.
        let reduced = |num: i128, den: i128| {
            let g = gcd_u128(num.unsigned_abs(), den.unsigned_abs()).max(1) as i128;
            let sign = if den < 0 { -1 } else { 1 };
            let (n, d) = (sign * (num / g), sign * (den / g));
            match (i64::try_from(n), i64::try_from(d)) {
                (Ok(num), Ok(den)) if num != i64::MIN => Ok(Rational { num, den }),
                _ => Err(RationalError::Overflow),
            }
        };
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = |bits: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> (64 - bits)) as i64
        };
        let edges = [1, 2, 24, 1001, 24_000, 48_000, i64::MAX - 1, i64::MAX];
        let mut values: Vec<Rational> = edges
            .iter()
            .flat_map(|&n| edges.map(|d| Rational::new(n, d)))
            .flat_map(|r| [r, -r])
            .collect();
        values.push(Rational::ZERO);
        for i in 0..400 {
            let (n, d) = (random(1 + i % 63), random(1 + (i * 7) % 63).max(1));
            values.push(Rational::new(if i % 3 == 0 { -n } else { n }, d));
            // Pairs with one denominator, as frames of one rate have.
            values.push(Rational::new(random(40), 24_000));
        }
        for (i, &a) in values.iter().enumerate() {
            for &b in values.iter().skip(i % 7).step_by(7) {
                let [an, ad, bn, bd] = [a.num, a.den, b.num, b.den].map(i128::from);
                assert_eq!(a.checked_add(b), reduced(an * bd + bn * ad, ad * bd));
                assert_eq!(a.checked_sub(b), reduced(an * bd - bn * ad, ad * bd));
                assert_eq!(a.checked_mul(b), reduced(an * bn, ad * bd));
                if !b.is_zero() {
                    assert_eq!(a.checked_div(b), reduced(an * bd, ad * bn));
                }
                assert_eq!(a.cmp(&b), (an * bd).cmp(&(bn * ad)), "{a} {b}");
                let (num, den) = (an * bd, ad * bd);
                assert_eq!(floor_div(num, den), num.div_euclid(den));
                assert_eq!(ceil_div(num, den), -((-num).div_euclid(den)));
                let twice = (2 * num.unsigned_abs().min(u128::MAX / 4) + den as u128)
                    .checked_div(2 * den as u128)
                    .unwrap() as i128;
                if num.unsigned_abs() < u128::MAX / 8 {
                    assert_eq!(round_div(num, den), twice * num.signum());
                }
            }
        }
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
