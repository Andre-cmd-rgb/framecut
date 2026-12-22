//! The mix kernel: adds slices of samples into one block, each with its own level over time,
//! then limits the sum once. Playback mixes its blocks with it and export its chunks, so
//! both hear the same thing.
//!
//! ```
//! use fc_audio::{Envelope, Mix, MixPart, Ramp};
//! use fc_core::{Rational, Time};
//! use fc_media::AudioFormat;
//!
//! let format = AudioFormat::STEREO_48K;
//! let outgoing = vec![0.5f32; 960 * 2];
//! let incoming = vec![0.25f32; 960 * 2];
//! let fade = Ramp { start: Time::ZERO, end: Time::from_seconds(Rational::new(1, 50)) };
//! let mut out = vec![0.0f32; 960 * 2];
//! let mut mix = Mix::new(&mut out, format, Time::ZERO)?;
//! // An equal-power crossfade over the block.
//! mix.add(&MixPart::new(&outgoing, Time::ZERO).envelope(Envelope { fall: Some(fade), ..Envelope::UNITY }))?;
//! mix.add(&MixPart::new(&incoming, Time::ZERO).envelope(Envelope { rise: Some(fade), ..Envelope::UNITY }))?;
//! let report = mix.finish();
//! assert_eq!(report.blocks_used, 2);
//! assert_eq!(out[0], 0.5); // all outgoing at the start of the fade
//! # Ok::<(), fc_audio::MixError>(())
//! ```
//!
//! # Exact placement
//!
//! Output frame `n` of a block starting at timeline time `start` plays at
//! `start + n / rate`. A part covers the output frames whose time lies in its heard range,
//! `range.start <= t < range.end`, so both bounds round up to the sample grid; at 48 kHz a
//! part starting at 800/48000 s starts on frame 800 exactly, and a cut between frames goes
//! to the first frame after it.
//!
//! Ramp positions are computed from the exact rational distance between the block and the
//! ramp, split into whole frames and a fraction once per part, so a frame gets bit for bit
//! the same gain however the timeline is cut into blocks.
//!
//! # Cost
//!
//! [`Mix::add`] allocates nothing. Over frames at a constant level it is one multiply-add
//! per sample, which the compiler vectorizes. Only frames inside a ramp evaluate the curve,
//! once per frame: a polynomial of a few multiply-adds.

use std::f64::consts::FRAC_PI_2;
use std::ops::Range;

use fc_core::Time;
use fc_media::AudioFormat;

use crate::mix::{MixError, MixReport, limit};

/// A level moving from silence to full over a timeline range along a quarter sine (so a
/// rise and a fall over the same range make an equal-power crossfade: their squared gains
/// sum to one). Before `start` the ramp is at 0, from `end` on at 1; a ramp of no length is
/// a step at its instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ramp {
    pub start: Time,
    pub end: Time,
}

impl Ramp {
    /// Where `time` lies along the ramp, from 0 to 1.
    pub fn position(&self, time: Time) -> f64 {
        if time >= self.end {
            return 1.0;
        }
        if time <= self.start {
            return 0.0;
        }
        match (
            time.checked_sub(self.start),
            self.end.checked_sub(self.start),
        ) {
            (Ok(done), Ok(length)) => done.seconds().checked_div(length.seconds()).map_or_else(
                |_| done.as_secs_f64() / length.as_secs_f64(),
                |p| p.to_f64(),
            ),
            _ => 0.5,
        }
    }
}

/// A part's level over time: its gain, times at most one rise from silence (a fade in, or
/// the incoming side of a transition) and one fall to silence (a fade out, or the outgoing
/// side). The same shape as the timeline's clip envelope, field for field.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Envelope {
    /// Linear gain: 1 leaves the samples unchanged.
    pub gain: f32,
    pub rise: Option<Ramp>,
    pub fall: Option<Ramp>,
}

impl Envelope {
    /// Unchanged samples.
    pub const UNITY: Envelope = Envelope::constant(1.0);

    /// A constant gain.
    pub const fn constant(gain: f32) -> Envelope {
        Envelope {
            gain,
            rise: None,
            fall: None,
        }
    }

    /// The factor on a sample at `time`: what [`Mix::add`] applies, to within one rounding
    /// of the result to `f32`.
    pub fn gain_at(&self, time: Time) -> f32 {
        let mut g = f64::from(self.gain);
        if let Some(r) = self.rise {
            g *= quarter_sine(r.position(time));
        }
        if let Some(r) = self.fall {
            g *= quarter_sine(1.0 - r.position(time));
        }
        g as f32
    }
}

const C1: f64 = FRAC_PI_2;
const C3: f64 = -C1 * FRAC_PI_2 * FRAC_PI_2 / 6.0;
const C5: f64 = -C3 * FRAC_PI_2 * FRAC_PI_2 / 20.0;
const C7: f64 = -C5 * FRAC_PI_2 * FRAC_PI_2 / 42.0;
const C9: f64 = -C7 * FRAC_PI_2 * FRAC_PI_2 / 72.0;
const C11: f64 = -C9 * FRAC_PI_2 * FRAC_PI_2 / 110.0;
const C13: f64 = -C11 * FRAC_PI_2 * FRAC_PI_2 / 156.0;

/// `sin(x * π/2)` for `x` in `0..=1`, to within 7e-10: the Taylor series to the 13th power,
/// which is exact at 0, rounds to exactly 1 in `f32` at 1, and gives the same result on
/// every platform. The curve of every ramp.
pub fn quarter_sine(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    let x2 = x * x;
    x * (C1 + x2 * (C3 + x2 * (C5 + x2 * (C7 + x2 * (C9 + x2 * (C11 + x2 * C13))))))
}

/// Samples to add to a [`Mix`].
#[derive(Debug, Clone)]
pub struct MixPart<'a> {
    /// Interleaved samples in the mix's format.
    pub samples: &'a [f32],
    /// Timeline time of the first frame of `samples`. It lands on the nearest output frame:
    /// exactly, for audio on the output's sample grid (decoded at the device rate, or
    /// resampled onto the grid first).
    pub start: Time,
    /// Where the part is heard, or `None` for wherever its samples are. Output frames
    /// outside it get nothing from the part; output frames inside it that `samples` doesn't
    /// reach get nothing either (a hole is silence).
    pub heard: Option<Range<Time>>,
    pub envelope: Envelope,
}

impl<'a> MixPart<'a> {
    /// `samples` from `start` at unity gain, heard wherever they are.
    pub fn new(samples: &'a [f32], start: Time) -> MixPart<'a> {
        MixPart {
            samples,
            start,
            heard: None,
            envelope: Envelope::UNITY,
        }
    }

    /// Heard only within `range`.
    pub fn heard(self, range: Range<Time>) -> MixPart<'a> {
        MixPart {
            heard: Some(range),
            ..self
        }
    }

    /// At the level `envelope`.
    pub fn envelope(self, envelope: Envelope) -> MixPart<'a> {
        MixPart { envelope, ..self }
    }
}

/// Keeps grid positions far from `i64`'s ends, so sums of a few never overflow.
const FAR: i128 = (i64::MAX / 4) as i128;

/// One block of mixed audio being built: parts add into it, then [`Mix::finish`] limits the
/// sum, exactly once. Allocates nothing.
#[derive(Debug)]
pub struct Mix<'a> {
    out: &'a mut [f32],
    format: AudioFormat,
    channels: usize,
    rate: i128,
    start: Time,
    frames: i64,
    parts: usize,
}

/// A ramp on one block's grid.
#[derive(Debug, Clone, Copy)]
struct GridRamp {
    /// First output frame inside the ramp (its start rounded up) and first after it.
    from: i64,
    to: i64,
    /// The ramp's start is `-(whole + fraction)` frames from frame 0: frame `n` is
    /// `whole + n + fraction` frames into the ramp. Kept apart so frames get the same
    /// position whichever block they are in.
    whole: i64,
    fraction: f64,
    /// One over the ramp's length in frames.
    inverse: f64,
}

impl GridRamp {
    fn position(&self, n: i64) -> f64 {
        ((self.whole + n) as f64 + self.fraction) * self.inverse
    }
}

/// How a factor behaves over a stretch of frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Silent,
    Moving,
    Full,
}

fn floor_div(num: i128, den: i128) -> i128 {
    num.div_euclid(den)
}

fn ceil_div(num: i128, den: i128) -> i128 {
    -(-num).div_euclid(den)
}

/// Nearest, halves away from zero (as [`fc_core::Rounding::Nearest`]). `den > 0`.
fn round_div(num: i128, den: i128) -> i128 {
    let (q, r) = (num.div_euclid(den), num.rem_euclid(den));
    match (2 * r).cmp(&den) {
        std::cmp::Ordering::Less => q,
        std::cmp::Ordering::Greater => q + 1,
        // Exactly `q + 1/2`: away from zero.
        std::cmp::Ordering::Equal => q + i128::from(q >= 0),
    }
}

/// The frame of `time` counted from `start` at `rate`, rounded up (`up`) or to the nearest
/// frame, kept within [`FAR`].
fn grid(start: Time, rate: i128, time: Time, up: bool) -> i64 {
    let Ok(d) = time.checked_sub(start) else {
        let far = if time > start { FAR } else { -FAR };
        return far as i64;
    };
    let (num, den) = (
        i128::from(d.seconds().num()) * rate,
        i128::from(d.seconds().den()),
    );
    let n = if up {
        ceil_div(num, den)
    } else {
        round_div(num, den)
    };
    n.clamp(-FAR, FAR) as i64
}

/// The frames heard in `range` of a block of `frames` frames that starts at `start` and plays
/// at `rate`: those whose time lies in the range, so both bounds round up. What [`Mix`]
/// mixes for a part heard there, for preparing its samples first.
pub fn frames_in(start: Time, rate: u32, frames: usize, range: &Range<Time>) -> Range<usize> {
    let at = |t| grid(start, i128::from(rate), t, true).clamp(0, frames as i64) as usize;
    let first = at(range.start);
    first..at(range.end).max(first)
}

impl<'a> Mix<'a> {
    /// A silent block in `out`: `out.len() / channels` interleaved frames in `format`, the
    /// first at timeline time `start`.
    pub fn new(out: &'a mut [f32], format: AudioFormat, start: Time) -> Result<Mix<'a>, MixError> {
        check_output(out, format)?;
        out.fill(0.0);
        let channels = usize::from(format.channels);
        Ok(Mix {
            frames: (out.len() / channels) as i64,
            out,
            format,
            channels,
            rate: i128::from(format.sample_rate),
            start,
            parts: 0,
        })
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Timeline time of the first frame.
    pub fn start(&self) -> Time {
        self.start
    }

    /// Frames in the block.
    pub fn frames(&self) -> usize {
        self.frames as usize
    }

    /// Parts that reached the block so far.
    pub fn parts(&self) -> usize {
        self.parts
    }

    /// The output frame of `time`, rounded up (`up`) or to the nearest frame, kept within
    /// [`FAR`].
    fn grid(&self, time: Time, up: bool) -> i64 {
        grid(self.start, self.rate, time, up)
    }

    fn ramp(&self, r: Ramp) -> GridRamp {
        let to = self.grid(r.end, true);
        let from = self.grid(r.start, true).min(to);
        let (whole, fraction) = match self.start.checked_sub(r.start) {
            Ok(d) => {
                let (num, den) = (
                    i128::from(d.seconds().num()) * self.rate,
                    i128::from(d.seconds().den()),
                );
                let whole = floor_div(num, den);
                let rest = num - whole * den;
                (whole.clamp(-FAR, FAR) as i64, rest as f64 / den as f64)
            }
            Err(_) => {
                let q = (self.start.as_secs_f64() - r.start.as_secs_f64()) * self.rate as f64;
                (q.floor() as i64, q - q.floor())
            }
        };
        let length = match r.end.checked_sub(r.start) {
            Ok(l) => (i128::from(l.seconds().num()) * self.rate) as f64 / l.seconds().den() as f64,
            Err(_) => (r.end.as_secs_f64() - r.start.as_secs_f64()) * self.rate as f64,
        };
        GridRamp {
            from,
            to,
            whole,
            fraction,
            inverse: if length > 0.0 { 1.0 / length } else { 0.0 },
        }
    }

    /// Adds `part` into the block at its level, frame by frame. Its frames outside the
    /// block, outside its heard range or where its envelope is silent add nothing.
    pub fn add(&mut self, part: &MixPart<'_>) -> Result<(), MixError> {
        let offset = self.grid(part.start, false);
        self.add_at(offset, part.samples, part.heard.as_ref(), part.envelope)
    }

    /// [`Mix::add`] for `samples` whose first frame is the block's frame `offset` (which may
    /// lie before the block or after it).
    pub fn add_at(
        &mut self,
        offset: i64,
        samples: &[f32],
        heard: Option<&Range<Time>>,
        env: Envelope,
    ) -> Result<(), MixError> {
        let channels = self.channels;
        if !samples.len().is_multiple_of(channels) {
            return Err(MixError::PartialFrame {
                len: samples.len(),
                channels: self.format.channels,
            });
        }
        let len = (samples.len() / channels) as i64;
        let mut lo = offset.max(0);
        let mut hi = offset.saturating_add(len).min(self.frames);
        if let Some(heard) = heard {
            lo = lo.max(self.grid(heard.start, true));
            hi = hi.min(self.grid(heard.end, true));
        }
        if lo >= hi {
            return Ok(());
        }
        self.parts += 1;

        let rise = env.rise.map(|r| self.ramp(r));
        let fall = env.fall.map(|r| self.ramp(r));
        // Stretches between the envelope's corners, where each factor is silent, moving
        // or full throughout.
        let mut cuts = [lo, hi, lo, lo, lo, lo];
        if let Some(r) = rise {
            (cuts[2], cuts[3]) = (r.from, r.to);
        }
        if let Some(f) = fall {
            (cuts[4], cuts[5]) = (f.from, f.to);
        }
        for c in &mut cuts {
            *c = (*c).clamp(lo, hi);
        }
        cuts.sort_unstable();
        let gain = env.gain;
        for w in cuts.windows(2) {
            let (a, b) = (w[0], w[1]);
            if a >= b {
                continue;
            }
            let rising = match rise {
                None => Level::Full,
                Some(r) if a < r.from => Level::Silent,
                Some(r) if a < r.to => Level::Moving,
                Some(_) => Level::Full,
            };
            let falling = match fall {
                None => Level::Full,
                Some(f) if a < f.from => Level::Full,
                Some(f) if a < f.to => Level::Moving,
                Some(_) => Level::Silent,
            };
            if rising == Level::Silent || falling == Level::Silent {
                continue;
            }
            let src = &samples[(a - offset) as usize * channels..(b - offset) as usize * channels];
            let dst = &mut self.out[a as usize * channels..b as usize * channels];
            if rising == Level::Full && falling == Level::Full {
                add_scaled(dst, src, gain);
            } else {
                let ramps = Ramps {
                    gain: f64::from(gain),
                    rise: rise.filter(|_| rising == Level::Moving),
                    fall: fall.filter(|_| falling == Level::Moving),
                };
                match channels {
                    1 => add_ramped::<1>(dst, src, a, &ramps),
                    2 => add_ramped::<2>(dst, src, a, &ramps),
                    _ => add_ramped_any(dst, src, channels, a, &ramps),
                }
            }
        }
        Ok(())
    }

    /// Finishes the block: the final stage ([`limit`]) runs over the sum, once.
    pub fn finish(self) -> MixReport {
        let limited = limit(self.out);
        MixReport {
            blocks_used: self.parts,
            limited_samples: limited.limited_samples,
            non_finite_samples: limited.non_finite_samples,
        }
    }
}

/// Checks that `out` holds whole frames of a valid format.
pub(crate) fn check_output(out: &[f32], format: AudioFormat) -> Result<(), MixError> {
    let channels = usize::from(format.channels);
    if channels == 0 || format.sample_rate == 0 || !out.len().is_multiple_of(channels) {
        return Err(MixError::PartialFrame {
            len: out.len(),
            channels: format.channels,
        });
    }
    Ok(())
}

fn add_scaled(dst: &mut [f32], src: &[f32], gain: f32) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d += s * gain;
    }
}

/// The level of frames inside a ramp.
struct Ramps {
    gain: f64,
    /// The ramps moving over these frames.
    rise: Option<GridRamp>,
    fall: Option<GridRamp>,
}

impl Ramps {
    fn at(&self, n: i64) -> f32 {
        let mut g = self.gain;
        if let Some(r) = &self.rise {
            g *= quarter_sine(r.position(n));
        }
        if let Some(f) = &self.fall {
            g *= quarter_sine(1.0 - f.position(n));
        }
        g as f32
    }
}

fn add_ramped<const C: usize>(dst: &mut [f32], src: &[f32], first: i64, ramps: &Ramps) {
    let (dst, _) = dst.as_chunks_mut::<C>();
    let (src, _) = src.as_chunks::<C>();
    for (i, (d, s)) in dst.iter_mut().zip(src).enumerate() {
        let g = ramps.at(first + i as i64);
        for (d, s) in d.iter_mut().zip(s) {
            *d += s * g;
        }
    }
}

fn add_ramped_any(dst: &mut [f32], src: &[f32], channels: usize, first: i64, ramps: &Ramps) {
    for (i, (d, s)) in dst
        .chunks_exact_mut(channels)
        .zip(src.chunks_exact(channels))
        .enumerate()
    {
        let g = ramps.at(first + i as i64);
        for (d, s) in d.iter_mut().zip(s) {
            *d += s * g;
        }
    }
}

#[cfg(test)]
mod tests;
