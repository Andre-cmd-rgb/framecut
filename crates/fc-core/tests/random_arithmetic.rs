//! Random arithmetic on times, time bases and frame rates against an exact 256-bit reference.
//!
//! `FRAMECUT_FUZZ=<n>` runs n times as many cases; a failure prints its case number and values.

use std::cmp::Ordering;
use std::ops::{Add, Div, Mul, Sub};
use std::panic::AssertUnwindSafe;

use fc_core::{FrameRate, Rational, RationalError, Rounding, Time, TimeBase};

/// xorshift64*: deterministic, no dependencies.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 16) % n
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }

    /// Any `i64`: often one real media uses, or beside a power of two or the limits.
    fn int(&mut self) -> i64 {
        const MEDIA: [i64; 12] = [
            1, 24, 25, 60, 480, 600, 1000, 1001, 24000, 48000, 60000, 90000,
        ];
        let n = match self.below(6) {
            0 => self.below(20) as i64,
            1 => self.pick(&MEDIA),
            2 => self.pick(&MEDIA).wrapping_mul(self.below(1 << 40) as i64),
            3 => (1_i64 << self.below(63)).wrapping_add(self.below(5) as i64 - 2),
            4 => i64::MAX - self.below(3) as i64,
            _ => self.next() as i64 >> self.below(63),
        };
        if self.below(2) == 0 {
            n
        } else {
            n.wrapping_neg()
        }
    }

    fn positive(&mut self) -> i64 {
        loop {
            if let Some(n) = self.int().checked_abs().filter(|n| *n > 0) {
                return n;
            }
        }
    }

    fn rational(&mut self) -> Rational {
        loop {
            if let Ok(r) = Rational::try_new(self.int(), self.positive()) {
                return r;
            }
        }
    }
}

/// How many cases a test runs.
fn cases(default: u64) -> u64 {
    let times = std::env::var("FRAMECUT_FUZZ").map_or(1, |v| v.parse().expect("a number"));
    default * times
}

/// `a * b` as (high, low) halves of a 256-bit number.
fn wide(a: u128, b: u128) -> (u128, u128) {
    let half = |n: u128| (n >> 64, n & u128::from(u64::MAX));
    let ((ah, al), (bh, bl)) = (half(a), half(b));
    let (mid1, mid2) = (half(ah * bl), half(al * bh));
    let (low_carry, low) = half(al * bl);
    let middle = half(low_carry + mid1.1 + mid2.1);
    (ah * bh + mid1.0 + mid2.0 + middle.0, (middle.1 << 64) | low)
}

/// `a.0 / a.1` compared with `b.0 / b.1`; denominators are positive.
fn compare(a: (i128, i128), b: (i128, i128)) -> Ordering {
    let left = wide(a.0.unsigned_abs(), b.1.unsigned_abs());
    let right = wide(b.0.unsigned_abs(), a.1.unsigned_abs());
    match (a.0.signum(), b.0.signum()) {
        (x, y) if x != y => x.cmp(&y),
        (-1, _) => right.cmp(&left),
        _ => left.cmp(&right),
    }
}

fn gcd(a: u128, b: u128) -> u128 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn parts(r: Rational) -> (i128, i128) {
    (r.num().into(), r.den().into())
}

/// `got` is exactly `num / den` in lowest terms, or refused because that does not fit.
fn check(got: Result<Rational, RationalError>, num: i128, den: i128, what: &str) {
    let (num, den) = if den < 0 { (-num, -den) } else { (num, den) };
    if den == 0 {
        assert_eq!(got, Err(RationalError::ZeroDenominator), "{what}");
        return;
    }
    let common = gcd(num.unsigned_abs(), den.unsigned_abs());
    let limit = i64::MAX as u128;
    let fits = num.unsigned_abs() / common <= limit && den.unsigned_abs() / common <= limit;
    match got {
        Ok(r) => {
            assert!(fits, "{what} gave {r}, which should not fit");
            assert!(r.den() > 0 && r.num() != i64::MIN, "{what} gave {r}");
            let (n, d) = parts(r);
            assert_eq!(gcd(n.unsigned_abs(), d.unsigned_abs()), 1, "{what}: {r}");
            assert_eq!(compare((n, d), (num, den)), Ordering::Equal, "{what}: {r}");
        }
        Err(e) => {
            assert_eq!(e, RationalError::Overflow, "{what}");
            assert!(!fits, "{what} was refused");
        }
    }
}

/// What an operator `gives` is `num / den`: exactly if that fits, and otherwise at most half a
/// step from it, a step being the finest power of two that leaves the numerator 62 bits. It
/// panics only where `num / den` is beyond `i64`, or no number.
fn check_operator(gives: impl FnOnce() -> Rational, num: i128, den: i128, what: &str) {
    let got = std::panic::catch_unwind(AssertUnwindSafe(gives));
    let whole = num.unsigned_abs().checked_div(den.unsigned_abs());
    let Some(whole) = whole.filter(|w| *w < i64::MAX as u128) else {
        // The last whole number may be reached or not, depending on the rounding.
        assert!(whole == Some(i64::MAX as u128) || got.is_err(), "{what}");
        return;
    };
    let got = got.unwrap_or_else(|_| panic!("{what} panicked"));
    let common = gcd(num.unsigned_abs(), den.unsigned_abs());
    let limit = i64::MAX as u128;
    if num.unsigned_abs() / common <= limit && den.unsigned_abs() / common <= limit {
        return check(Ok(got), num, den, what);
    }
    let (num, den) = if den < 0 { (-num, -den) } else { (num, den) };
    let half_steps = 1_i128 << (63 - (u128::BITS - whole.leading_zeros()).min(62));
    let (n, d) = parts(got);
    assert_eq!(half_steps % d, 0, "{what}: {got}");
    let middle = n * (half_steps / d);
    let low = compare((middle - 1, half_steps), (num, den));
    let high = compare((middle + 1, half_steps), (num, den));
    assert!(low.is_le() && high.is_ge(), "{what}: {got}");
}

#[test]
fn rational_arithmetic_is_exact_or_refused() {
    quietly(|| {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for case in 0..cases(60_000) {
            let (n, d) = (rng.int(), rng.int());
            check(
                Rational::try_new(n, d),
                n.into(),
                d.into(),
                &format!("{case}: {n}/{d}"),
            );

            let (a, b) = (rng.rational(), rng.rational());
            let ((an, ad), (bn, bd)) = (parts(a), parts(b));
            let what = |op: &str| format!("{case}: {a} {op} {b}");
            check(a.checked_add(b), an * bd + bn * ad, ad * bd, &what("+"));
            check(a.checked_sub(b), an * bd - bn * ad, ad * bd, &what("-"));
            check(a.checked_mul(b), an * bn, ad * bd, &what("*"));
            check(a.checked_div(b), an * bd, ad * bn, &what("/"));
            for (gives, num, den, op) in [
                (
                    Rational::add as fn(_, _) -> _,
                    an * bd + bn * ad,
                    ad * bd,
                    "+",
                ),
                (Rational::sub, an * bd - bn * ad, ad * bd, "-"),
                (Rational::mul, an * bn, ad * bd, "*"),
                (Rational::div, an * bd, ad * bn, "/"),
            ] {
                check_operator(|| gives(a, b), num, den, &format!("operator {}", what(op)));
            }
            if let Ok(sum) = a.checked_add(b) {
                assert_eq!(sum.checked_sub(b), Ok(a), "{}", what("+ then -"));
            }
            if let Some(back) = a.checked_mul(b).ok().filter(|_| !b.is_zero()) {
                assert_eq!(back.checked_div(b), Ok(a), "{}", what("* then /"));
            }
            if let Some(r) = a.recip() {
                assert_eq!(r.recip(), Some(a), "{}", what("recip"));
            }
            assert_eq!(-(-a), a);
            assert_eq!(a.abs(), if a.is_negative() { -a } else { a });

            let order = compare((an, ad), (bn, bd));
            assert_eq!(a.cmp(&b), order, "{}", what("cmp"));
            assert_eq!(b.cmp(&a), order.reverse(), "{}", what("cmp"));
            assert_eq!(a == b, order == Ordering::Equal, "{}", what("=="));
            assert_eq!((a.min(b) == a, a.max(b) == b), (a <= b, a <= b));
            if let Ok(difference) = a.checked_sub(b) {
                assert_eq!(difference.cmp(&Rational::ZERO), order, "{}", what("- sign"));
            }

            let f = a.to_f64();
            if a.is_zero() {
                assert_eq!(f, 0.0);
            } else {
                let error = f * a.den() as f64 / a.num() as f64 - 1.0;
                assert!(error.abs() < 1e-15, "{case}: {a} as {f}");
            }
            let saved = serde_json::to_string(&a).unwrap();
            assert_eq!(serde_json::from_str::<Rational>(&saved).unwrap(), a);
        }
    });
}

/// `n` is `num / den` (`den > 0`) rounded as `rounding` says, by definition.
fn is_rounded(n: i64, num: i128, den: i128, rounding: Rounding) -> bool {
    // Remainder num - n * den, which fits: n is within one of num / den.
    let rest = num - i128::from(n) * den;
    match rounding {
        Rounding::Down => (0..den).contains(&rest),
        Rounding::Up => (-den + 1..=0).contains(&rest),
        Rounding::Nearest => {
            let nearer = rest
                .unsigned_abs()
                .cmp(&(den.unsigned_abs() - rest.unsigned_abs()));
            match nearer {
                Ordering::Less => true,
                // Halves go away from zero.
                Ordering::Equal => (num > 0) == (rest < 0),
                Ordering::Greater => false,
            }
        }
    }
}

const ROUNDINGS: [Rounding; 3] = [Rounding::Down, Rounding::Up, Rounding::Nearest];

/// `f`'s result, or `None` if it panicked. Only for calls documented to panic.
fn caught<T>(f: impl FnOnce() -> T + std::panic::UnwindSafe) -> Option<T> {
    std::panic::catch_unwind(f).ok()
}

/// Runs `test` without printing the panics it catches.
fn quietly(test: impl FnOnce() + std::panic::UnwindSafe) {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|info| {
        // Refused conversions are expected; a failed check is not.
        let text = info.payload_as_str().unwrap_or_default();
        if !["does not fit in 64 bits", "denominator is zero"]
            .iter()
            .any(|expected| text.ends_with(expected))
        {
            eprintln!("{info}");
        }
    }));
    let result = std::panic::catch_unwind(test);
    std::panic::set_hook(hook);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn rounding_matches_its_definition_or_panics_when_it_cannot_fit() {
    quietly(|| {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for case in 0..cases(30_000) {
            let r = rng.rational();
            let (num, den) = parts(r);
            for (n, rounding) in [
                (r.floor(), Rounding::Down),
                (r.ceil(), Rounding::Up),
                (r.round(), Rounding::Nearest),
            ] {
                assert!(
                    is_rounded(n, num, den, rounding),
                    "{case}: {r} {rounding:?} {n}"
                );
            }

            let time = Time::from_seconds(r);
            let base = TimeBase::new(rng.positive(), rng.positive());
            let rate = FrameRate::from(Rate(base.as_rational()));
            let (bn, bd) = parts(base.as_rational());
            for rounding in ROUNDINGS {
                // time / base and time * rate, exactly.
                for (got, num, den, what) in [
                    (
                        caught(|| time.to_ticks(base, rounding)),
                        num * bd,
                        den * bn,
                        "ticks of",
                    ),
                    (
                        caught(|| rate.frame_at(time, rounding)),
                        num * bn,
                        den * bd,
                        "frames at",
                    ),
                ] {
                    match got {
                        Some(n) => assert!(
                            is_rounded(n, num, den, rounding),
                            "{case}: {r} s in {what} {base:?} {rounding:?}: {n}"
                        ),
                        None => {
                            let floor = num.div_euclid(den);
                            assert!(
                                i64::try_from(floor).is_err() || i64::try_from(floor + 1).is_err(),
                                "{case}: {r} s in {what} {base:?} refused, near {floor}"
                            );
                        }
                    }
                }
            }

            let ticks = rng.int();
            check(
                Time::checked_from_ticks(ticks, base).map(Time::seconds),
                i128::from(ticks) * bn,
                bd,
                &format!("{case}: {ticks} ticks of {base:?}"),
            );
            if let Ok(t) = Time::checked_from_ticks(ticks, base) {
                for rounding in ROUNDINGS {
                    assert_eq!(t.to_ticks(base, rounding), ticks, "{case}: {base:?}");
                }
            }
        }
    });
}

/// A frame rate from any positive fraction.
struct Rate(Rational);

impl From<Rate> for FrameRate {
    fn from(rate: Rate) -> FrameRate {
        FrameRate::try_from(rate.0).unwrap()
    }
}

/// Frame numbers and frame starts are inverse at every rate, frames tile time without gaps,
/// and any time falls in exactly one frame.
#[test]
fn frames_and_their_times_are_inverse() {
    let rates = [
        (24000, 1001),
        (24, 1),
        (25, 1),
        (30000, 1001),
        (30, 1),
        (50, 1),
        (60000, 1001),
        (60, 1),
        (120, 1),
        (1, 3),
        (19001, 317),
        (i64::from(i32::MAX), 1),
        (i64::from(i32::MAX), i64::from(i32::MAX) - 1),
    ];
    let mut rng = Rng(0x94D0_49BB_1331_11EB);
    for case in 0..cases(40_000) {
        let (n, d) = rng.pick(&rates);
        let rate = FrameRate::new(n, d);
        let index = rng.int() % (1 << 31);
        let start = rate.time_of_frame(index);
        for rounding in ROUNDINGS {
            assert_eq!(rate.frame_at(start, rounding), index, "{case}: {rate:?}");
        }
        assert_eq!(start, Time::from_ticks(index, rate.as_time_base()));
        let next = rate.time_of_frame(index + 1);
        assert_eq!(next - start, rate.frame_duration(), "{case}: {rate:?}");

        // A time from some media file, anywhere in the frame.
        let den = rng.pick(&[480, 600, 1000, 24000, 30000, 48000, 60000, 90000, 96000]);
        let time = Time::from_seconds(Rational::new(rng.int() % (1 << 40), den));
        let frame = rate.frame_at(time, Rounding::Down);
        assert!(
            rate.time_of_frame(frame) <= time && time < rate.time_of_frame(frame + 1),
            "{case}: {time:?} in frame {frame} of {rate:?}"
        );
        let after = rate.frame_at(time, Rounding::Up);
        assert_eq!(after, frame + i64::from(rate.time_of_frame(frame) != time));
        let nearest = rate.frame_at(time, Rounding::Nearest);
        let distance = |i: i64| (rate.time_of_frame(i) - time).seconds().abs();
        assert!(distance(nearest) <= distance(frame) && distance(nearest) <= distance(after));
    }
}

/// Saved times are any pair of integers: read exactly in lowest terms, or refused.
#[test]
fn saved_times_are_read_exactly_or_refused() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for case in 0..cases(20_000) {
        let (n, d) = (rng.int(), rng.int());
        let json = format!("[{n},{d}]");
        let read = |r: Result<Rational, serde_json::Error>| match r {
            Ok(r) => Ok(r),
            Err(_) if d == 0 => Err(RationalError::ZeroDenominator),
            Err(_) => Err(RationalError::Overflow),
        };
        let what = format!("{case}: {json}");
        let time = serde_json::from_str::<Time>(&json).map(Time::seconds);
        check(read(time), n.into(), d.into(), &what);
        for (rate, name) in [
            (
                serde_json::from_str::<FrameRate>(&json).map(Rational::from),
                "rate",
            ),
            (
                serde_json::from_str::<TimeBase>(&json).map(Rational::from),
                "base",
            ),
        ] {
            let valid = Rational::try_new(n, d).is_ok_and(Rational::is_positive);
            assert_eq!(rate.is_ok(), valid, "{what} as {name}");
        }
    }
}
