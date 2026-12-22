//! Reading a source at another rate: sample-rate conversion and speed changes whose pitch
//! follows the speed, in one step.
//!
//! [`SourceMap`] says which source sample is heard at a timeline time, as exact fractions.
//! [`Stride`] is that map on one block's output frames, and [`Sinc`] computes the output: a
//! windowed-sinc filter, precomputed at [`PHASES`] positions between two source samples and
//! interpolated linearly between those.
//!
//! ```
//! use fc_audio::{Sinc, SourceMap};
//! use fc_core::{Rational, Time};
//!
//! // A 48 kHz source at double speed, from its first sample, on a 48 kHz output.
//! let map = SourceMap::new(Time::ZERO, Time::ZERO, Rational::from_int(2), 48_000);
//! let stride = map.stride(Time::ZERO, 48_000);
//! assert_eq!(stride.nearest(480), 960);
//! let sinc = Sinc::new(stride.ratio());
//! let source = vec![0.25f32; 4096];
//! let (mut row, mut out) = (vec![0.0; sinc.taps()], vec![0.0; 100]);
//! // Output frames 500..600 read the source around samples 1000..1200.
//! sinc.read(&source, 0, 1, &stride, 500, &mut row, &mut out);
//! assert!(out.iter().all(|s| (s - 0.25).abs() < 1e-6));
//! ```
//!
//! # Exactness
//!
//! An output sample depends only on the source and its own position in it: never on where a
//! block starts, how long it is or what was computed before. Positions are exact fractions
//! stepped with integers, so they don't drift however long the source is, blocks of any size
//! give the same samples bit for bit, and the two halves of a split clip join without a seam.
//!
//! # Quality
//!
//! 64 source samples per output sample at speeds up to 1 (more in proportion above, so the
//! filter also removes what would alias), with a Kaiser window: flat to about 0.92 of the
//! lower of the two Nyquist frequencies, −80 dB in the stop band. Every row of the table sums
//! to one, so a constant level stays exactly that level.

use std::f64::consts::PI;
use std::fmt;

use fc_core::{Rational, Time};

/// Source samples to each side of a position the filter spans, at speeds up to 1.
const HALF: usize = 32;

/// Precomputed filter positions between two source samples, at speeds up to 1. Linear
/// interpolation between two of them is off by less than −100 dB.
const PHASES: usize = 512;

/// The Kaiser window's shape: about 80 dB of attenuation in the stop band.
const BETA: f64 = 7.857;

/// The most source samples per output sample a [`Sinc`] filters for. Beyond it (a clip at 64
/// times its speed) nothing recognizable is left, and the work would grow without bound.
pub const MAX_RATIO: f64 = 64.0;

/// Positions are kept with denominators up to this, so a fraction converts to `f64` exactly
/// and its value never depends on how it was reached.
const MAX_DEN: i128 = 1 << 53;

/// The denominator used for positions with a larger one (only damaged or absurd times).
const COARSE_BITS: u32 = 40;

fn gcd(mut a: i128, mut b: i128) -> i128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.abs()
}

/// A reduced fraction with a positive denominator, wide enough for products of times, speeds
/// and sample rates.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Exact {
    num: i128,
    den: i128,
}

impl fmt::Debug for Exact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

impl Exact {
    /// `den > 0`.
    fn new(num: i128, den: i128) -> Exact {
        debug_assert!(den > 0);
        let g = gcd(num, den).max(1);
        Exact {
            num: num / g,
            den: den / g,
        }
    }

    /// `value * by`. Never overflows for a time (at most 63 bits each way) times a speed and
    /// a sample rate.
    fn of(value: Rational, by: Rational) -> Exact {
        Exact::new(
            i128::from(value.num()) * i128::from(by.num()),
            i128::from(value.den()) * i128::from(by.den()),
        )
    }

    fn over(self, by: i64) -> Exact {
        match self.den.checked_mul(i128::from(by)) {
            Some(den) => Exact::new(self.num, den),
            None => Exact::new(self.coarse() / i128::from(by), 1 << COARSE_BITS),
        }
    }

    fn times(self, by: Rational) -> Exact {
        let exact = self
            .num
            .checked_mul(i128::from(by.num()))
            .zip(self.den.checked_mul(i128::from(by.den())));
        match exact {
            Some((num, den)) => Exact::new(num, den),
            None => {
                let v = self.num as f64 / self.den as f64 * by.to_f64();
                Exact::new((v * (1u64 << COARSE_BITS) as f64) as i128, 1 << COARSE_BITS)
            }
        }
    }

    fn plus(self, other: Exact) -> Exact {
        let exact = (|| {
            let g = gcd(self.den, other.den);
            let (a, b) = (other.den / g, self.den / g);
            let num = self
                .num
                .checked_mul(a)?
                .checked_add(other.num.checked_mul(b)?)?;
            Some(Exact::new(num, self.den.checked_mul(a)?))
        })();
        exact.unwrap_or_else(|| {
            Exact::new(
                self.coarse().saturating_add(other.coarse()),
                1 << COARSE_BITS,
            )
        })
    }

    fn minus(self, other: Exact) -> Exact {
        self.plus(Exact {
            num: -other.num,
            den: other.den,
        })
    }

    /// This value in units of `2^-COARSE_BITS`, rounded down.
    fn coarse(self) -> i128 {
        let whole = self.num.div_euclid(self.den);
        let (mut rest, mut den) = (self.num.rem_euclid(self.den), self.den);
        while den >= 1 << 80 {
            (rest, den) = (rest >> 1, den >> 1);
        }
        whole
            .saturating_mul(1 << COARSE_BITS)
            .saturating_add((rest << COARSE_BITS) / den)
    }
}

/// Which source sample is heard at each timeline time, exactly: sample
/// `rate * time + offset`, where `rate` is source samples per timeline second (the sample rate
/// times the speed). Two pieces of a split clip have equal maps, wherever the split is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceMap {
    rate: Exact,
    offset: Exact,
}

impl SourceMap {
    /// The source, sampled at `sample_rate`, is heard from media time `source` at timeline
    /// time `timeline`, passing `speed` source seconds per timeline second.
    pub fn new(timeline: Time, source: Time, speed: Rational, sample_rate: u32) -> SourceMap {
        let rate = Exact::of(speed, Rational::from_int(i64::from(sample_rate)));
        let at = Exact::of(source.seconds(), Rational::from_int(i64::from(sample_rate)));
        SourceMap {
            rate,
            offset: at.minus(rate.times(timeline.seconds())),
        }
    }

    /// The map on the frames of a block that starts at timeline time `start` and plays at
    /// `output_rate`.
    pub fn stride(&self, start: Time, output_rate: u32) -> Stride {
        let at = self.rate.times(start.seconds()).plus(self.offset);
        let step = self.rate.over(i64::from(output_rate.max(1)));
        Stride::new(at, step)
    }

    /// Source samples per output sample at `output_rate`: 1 when the source's samples can be
    /// used as they are.
    pub fn ratio(&self, output_rate: u32) -> f64 {
        let step = self.rate.over(i64::from(output_rate.max(1)));
        step.num as f64 / step.den as f64
    }

    /// Whether the source advances exactly one sample per output sample at `output_rate`.
    pub fn is_unit(&self, output_rate: u32) -> bool {
        self.rate == Exact::new(i128::from(output_rate), 1)
    }

    /// Source samples `length` of timeline spans, rounded up.
    pub fn span(&self, length: Time) -> i64 {
        let n = self.rate.times(length.seconds());
        let up = -(-n.num).div_euclid(n.den);
        clamp(up)
    }
}

/// Keeps sample positions far from `i64`'s ends, so sums of a few never overflow.
fn clamp(position: i128) -> i64 {
    const FAR: i128 = (i64::MAX / 4) as i128;
    position.clamp(-FAR, FAR) as i64
}

/// Where a block's output frames read the source: frame `n` at source sample
/// `(at + n * step) / den`, exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stride {
    at: i128,
    step: i128,
    den: i128,
}

impl Stride {
    fn new(at: Exact, step: Exact) -> Stride {
        // Both over one denominator.
        let g = gcd(at.den, step.den);
        let exact = (|| {
            let den = at.den.checked_mul(step.den / g)?;
            (den <= MAX_DEN).then_some(Stride {
                at: at.num.checked_mul(step.den / g)?,
                step: step.num.checked_mul(at.den / g)?,
                den,
            })
        })();
        exact.unwrap_or_else(|| Stride {
            at: at.coarse(),
            step: step.coarse(),
            den: 1 << COARSE_BITS,
        })
    }

    /// Source samples per output frame.
    pub fn ratio(&self) -> f64 {
        self.step as f64 / self.den as f64
    }

    fn position(&self, n: i64) -> i128 {
        self.step
            .saturating_mul(i128::from(n))
            .saturating_add(self.at)
    }

    /// The source sample at or before output frame `n`'s position.
    pub fn floor(&self, n: i64) -> i64 {
        clamp(self.position(n).div_euclid(self.den))
    }

    /// The source sample nearest output frame `n`'s position (halves up, so frames one source
    /// sample apart always read samples one apart).
    pub fn nearest(&self, n: i64) -> i64 {
        clamp(
            self.position(n)
                .saturating_mul(2)
                .saturating_add(self.den)
                .div_euclid(2 * self.den),
        )
    }
}

/// The modified Bessel function of the first kind, order zero (for the Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let q = x * x / 4.0;
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..64 {
        term *= q / f64::from(k * k);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// A windowed-sinc filter for one ratio of source to output samples. Making one computes a
/// table of about 256 KiB; using it allocates nothing.
pub struct Sinc {
    half: usize,
    phases: usize,
    /// `phases + 1` rows of `2 * half` coefficients: row `p` for positions `p / phases` past a
    /// source sample, the first for the sample `half - 1` before it.
    table: Box<[f32]>,
}

impl fmt::Debug for Sinc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sinc")
            .field("taps", &self.taps())
            .field("phases", &self.phases)
            .finish()
    }
}

impl Sinc {
    /// A filter for `ratio` source samples per output sample (at most [`MAX_RATIO`]).
    pub fn new(ratio: f64) -> Sinc {
        // Reading slower than the source keeps everything it holds. Reading faster folds
        // whatever lies above the output's Nyquist frequency back into the audible range, so
        // the filter narrows by the ratio, which stretches it over more samples.
        let stretch = if ratio.is_finite() {
            ratio.clamp(1.0, MAX_RATIO)
        } else {
            1.0
        };
        let half = ((HALF as f64 * stretch).ceil() as usize).next_multiple_of(4);
        let phases = ((PHASES as f64 / stretch).ceil() as usize).max(8);
        let taps = 2 * half;
        let mut table = Vec::with_capacity((phases + 1) * taps);
        let edge = 1.0 / bessel_i0(BETA);
        let mut row = vec![0.0f64; taps];
        for p in 0..=phases {
            let phase = p as f64 / phases as f64;
            for (j, c) in row.iter_mut().enumerate() {
                // From the position to this tap's sample.
                let x = j as f64 - (half - 1) as f64 - phase;
                let w = x / half as f64;
                let s = PI * x / stretch;
                let sinc = if s.abs() < 1e-9 { 1.0 } else { s.sin() / s };
                let window = bessel_i0(BETA * (1.0 - w * w).max(0.0).sqrt()) * edge;
                *c = if w.abs() >= 1.0 { 0.0 } else { sinc * window };
            }
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|c| (c / sum) as f32));
        }
        Sinc {
            half,
            phases,
            table: table.into(),
        }
    }

    /// Source samples each output sample is computed from.
    pub fn taps(&self) -> usize {
        2 * self.half
    }

    /// The source samples needed for output frames `frames` along `stride`: from the first
    /// to before the last.
    pub fn needs(&self, stride: &Stride, frames: std::ops::Range<i64>) -> std::ops::Range<i64> {
        let half = self.half as i64;
        let first = stride.floor(frames.start) - (half - 1);
        let last = stride.floor(frames.end.max(frames.start + 1) - 1) + half;
        first..last + 1
    }

    /// Writes output frames `from..` along `stride` into `out` (interleaved, `channels` each)
    /// from `source` (interleaved the same way), whose first frame is source sample `first`.
    /// Samples outside `source` count as silence. `row` is scratch for [`Sinc::taps`]
    /// coefficients. Allocates nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn read(
        &self,
        source: &[f32],
        first: i64,
        channels: usize,
        stride: &Stride,
        from: i64,
        row: &mut [f32],
        out: &mut [f32],
    ) {
        let taps = self.taps();
        let row = &mut row[..taps];
        let channels = channels.max(1);
        let frames = (source.len() / channels) as i64;
        let den = stride.den;
        // The position as a whole sample and a remainder, stepped with integers.
        let at = stride.position(from);
        let (mut whole, mut rest) = (at.div_euclid(den), at.rem_euclid(den) as i64);
        let (step, step_rest) = (
            stride.step.div_euclid(den),
            stride.step.rem_euclid(den) as i64,
        );
        let den = den as i64;
        for out in out.chunks_exact_mut(channels) {
            self.coefficients(rest as f64 / den as f64, row);
            let start = clamp(whole) - (self.half as i64 - 1) - first;
            if start >= 0 && start + taps as i64 <= frames {
                let at = start as usize * channels;
                let window = &source[at..at + taps * channels];
                match channels {
                    1 => out[0] = dot(window, row),
                    2 => out.copy_from_slice(&dot_stereo(window, row)),
                    _ => dot_any(window, row, out),
                }
            } else {
                dot_partial(source, start, frames, row, out);
            }
            whole += step;
            rest += step_rest;
            if rest >= den {
                rest -= den;
                whole += 1;
            }
        }
    }

    /// The filter for a position `phase` (0 to 1) past a source sample.
    fn coefficients(&self, phase: f64, row: &mut [f32]) {
        let taps = row.len();
        let p = phase * self.phases as f64;
        let index = (p as usize).min(self.phases - 1);
        let f = (p - index as f64) as f32;
        let (a, b) = self.table[index * taps..(index + 2) * taps].split_at(taps);
        for ((c, a), b) in row.iter_mut().zip(a).zip(b) {
            *c = a + (b - a) * f;
        }
    }
}

/// Eight running sums, so the compiler can use vector instructions, in the same order on every
/// machine.
fn dot(samples: &[f32], coefficients: &[f32]) -> f32 {
    let (s, _) = samples.as_chunks::<8>();
    let (c, _) = coefficients.as_chunks::<8>();
    let mut sums = [0.0f32; 8];
    for (s, c) in s.iter().zip(c) {
        for ((sum, s), c) in sums.iter_mut().zip(s).zip(c) {
            *sum += s * c;
        }
    }
    let [a, b, c, d, e, f, g, h] = sums;
    ((a + e) + (b + f)) + ((c + g) + (d + h))
}

fn dot_stereo(samples: &[f32], coefficients: &[f32]) -> [f32; 2] {
    let (s, _) = samples.as_chunks::<8>();
    let (c, _) = coefficients.as_chunks::<4>();
    let mut sums = [0.0f32; 8];
    for (s, c) in s.iter().zip(c) {
        let c = [c[0], c[0], c[1], c[1], c[2], c[2], c[3], c[3]];
        for ((sum, s), c) in sums.iter_mut().zip(s).zip(&c) {
            *sum += s * c;
        }
    }
    [
        (sums[0] + sums[4]) + (sums[2] + sums[6]),
        (sums[1] + sums[5]) + (sums[3] + sums[7]),
    ]
}

fn dot_any(samples: &[f32], coefficients: &[f32], out: &mut [f32]) {
    out.fill(0.0);
    for (frame, c) in samples.chunks_exact(out.len()).zip(coefficients) {
        for (o, s) in out.iter_mut().zip(frame) {
            *o += s * c;
        }
    }
}

/// At the ends of what is there: frames of `samples` from `start` on, silence outside it.
#[cold]
fn dot_partial(samples: &[f32], start: i64, frames: i64, coefficients: &[f32], out: &mut [f32]) {
    out.fill(0.0);
    let channels = out.len();
    for (j, c) in coefficients.iter().enumerate() {
        let at = start + j as i64;
        if (0..frames).contains(&at) {
            let at = at as usize * channels;
            for (o, s) in out.iter_mut().zip(&samples[at..at + channels]) {
                *o += s * c;
            }
        }
    }
}

#[cfg(test)]
mod tests;
