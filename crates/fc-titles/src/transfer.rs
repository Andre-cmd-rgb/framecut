//! The Rec.709 display transfer (BT.1886, gamma 2.4, zero black level), computed with basic
//! IEEE arithmetic only.
//!
//! `f32::powf` calls the platform's math library, which may round differently on Windows,
//! macOS and Linux. These versions use only addition, multiplication, division and bit
//! manipulation, which IEEE 754 defines exactly, so titles quantize to the same pixels
//! everywhere.

use std::f64::consts::{LN_2, LOG2_E, SQRT_2};

const GAMMA: f64 = 2.4;

/// Linear light from a display-encoded value in `[0, 1]`.
pub(crate) fn decode(v: f32) -> f32 {
    if v <= 0.0 {
        0.0
    } else if v >= 1.0 {
        1.0
    } else {
        pow(f64::from(v), GAMMA) as f32
    }
}

/// The display-encoded value for linear light in `[0, 1]`.
pub(crate) fn encode(l: f32) -> f32 {
    if l <= 0.0 {
        0.0
    } else if l >= 1.0 {
        1.0
    } else {
        pow(f64::from(l), 1.0 / GAMMA) as f32
    }
}

/// `x^y` for `x` in `(0, 1]` and moderate `y`.
fn pow(x: f64, y: f64) -> f64 {
    exp2(y * log2(x))
}

fn log2(x: f64) -> f64 {
    debug_assert!(x > 0.0 && x.is_finite());
    let bits = x.to_bits();
    let exponent_bits = (bits >> 52) & 0x7ff;
    if exponent_bits == 0 {
        // Subnormal: scale into the normal range first.
        return log2(x * 18_014_398_509_481_984.0) - 54.0; // 2^54
    }
    let mut e = exponent_bits as i64 - 1023;
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000);
    if m > SQRT_2 {
        m *= 0.5;
        e += 1;
    }
    // ln(m) = 2 atanh(t) with t = (m - 1) / (m + 1), |t| <= 0.1716.
    let t = (m - 1.0) / (m + 1.0);
    let t2 = t * t;
    let mut series = 1.0 / 19.0;
    for k in [17.0, 15.0, 13.0, 11.0, 9.0, 7.0, 5.0, 3.0, 1.0] {
        series = series * t2 + 1.0 / k;
    }
    e as f64 + 2.0 * t * series * LOG2_E
}

fn exp2(z: f64) -> f64 {
    let z = z.clamp(-1020.0, 1020.0);
    let n = z.round();
    let r = (z - n) * LN_2; // |r| <= 0.347
    // Taylor series of e^r, evaluated from the smallest term.
    let mut sum = 1.0;
    for k in (1..=14).rev() {
        sum = 1.0 + sum * r / f64::from(k);
    }
    sum * f64::from_bits(((n as i64 + 1023) as u64) << 52)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_platform_pow() {
        for i in 1..=10_000 {
            let x = f64::from(i) / 10_000.0;
            for y in [GAMMA, 1.0 / GAMMA, 0.5, 3.0] {
                let ours = pow(x, y);
                let std = x.powf(y);
                assert!(
                    ((ours - std) / std).abs() < 1e-13,
                    "{x}^{y}: {ours} vs {std}"
                );
            }
        }
        assert!((pow(1e-300, 0.5) - 1e-150).abs() < 1e-162);
        assert!((pow(4e-320, 1.0 / GAMMA) - 4e-320f64.powf(1.0 / GAMMA)).abs() < 1e-145);
    }

    #[test]
    fn encode_inverts_decode() {
        assert_eq!(decode(0.0), 0.0);
        assert_eq!(decode(1.0), 1.0);
        assert_eq!(encode(0.0), 0.0);
        assert_eq!(encode(1.0), 1.0);
        for i in 0..=255 {
            let v = i as f32 / 255.0;
            assert!((encode(decode(v)) - v).abs() < 1e-6, "{v}");
        }
        assert!((decode(0.5) - 0.5f32.powf(2.4)).abs() < 1e-7);
    }
}
